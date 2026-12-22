# Architecture

This document explains how `staged-core` and `staged-cli` work under the hood, why the engine avoids `git stash` and `git reset --hard`, and how partial-staging merges, concurrency, and cancellation stay safe.

## Two-crate split

`staged-rs` separates the execution engine from CLI concerns:

- **`staged-core`** owns Git inspection, backup and rollback, partial-staging hiding and 3-way merging, glob matching, task scheduling, argument chunking, and process-tree cancellation. It depends only on `thiserror` and standard library threads, with no C libraries and no async runtime.
- **`staged-cli`** owns argument parsing (`clap`), config discovery (JSON, YAML, TOML, `package.{json,yaml,yml}`, and an on-demand Node.js worker for JS/TS configs), signal bridging (`ctrlc`), and terminal output.

Embedders such as `vite-plus` depend only on `staged-core`, implement `CommandResolver` and `EventSink`, and link the engine directly into their existing binary.

## Git plumbing state machine

Every run executes six phases inside a per-worktree lock:

### 1. Per-worktree locking

Before inspecting Git state, `GitSession` acquires an exclusive non-blocking OS file lock (`flock` on Unix, `LockFileEx` on Windows) on `<git-dir>/staged.lock` plus an in-process registry keyed by canonical `<git-dir>`.

- Because the lock lives in `<git-dir>` (which is unique per linked worktree), two worktrees of the same repository run concurrently without blocking each other.
- Because the kernel releases the file lock automatically on process exit or `SIGKILL`, a hard crash never leaves a stale lock behind.
- On filesystems without OS file locks (`ENOSYS`/`EOPNOTSUPP`), `staged-core` falls back to an `O_CREAT | O_EXCL` marker file and reports clear cleanup instructions if a crashed run left it behind.

### 2. Inspection and pure-resolver fast path

`inspect_repo_locked` reads the Git index and working tree via `git status --porcelain=v1 -z` (or `git diff --raw -z` in `--diff` / `--diff-filter` mode, or `git ls-files -z` in `--all` mode).

- `git status`, the staged modes (`git diff --cached --raw`), and `HEAD` are read in parallel. `git status` lists untracked files only for `--hide-all`, because finding them walks every directory.
- Authoritative Git index modes filter out submodules (`160000`) and symlinks (`120000`), even when `core.symlinks=false` on Windows or when a symlink is deleted in the working tree (`AD`/`MD`).
- Every internal Git command sets `GIT_LITERAL_PATHSPECS=1` and `-c core.quotepath=false` so route paths such as `src/routes/[id]/page.tsx`, spaces, and non-ASCII filenames never trigger pathspec globbing or octal quoting.
- If `resolver.is_pure_for(&ctx)` returns `true` and zero tasks match the staged files, the session exits immediately before creating any backup or touching disk.
- If `resolver.is_pure_for(&ctx)` returns `false` (for example, when any staged file's closest config is a JS/TS file with dynamic functions), resolution waits until Phase 4 so unstaged edits are backed up and hidden first.

### 3. Isolated backup snapshots (`O` and `B`)

Instead of touching `refs/stash`, `staged-core` builds two tree objects using an isolated temporary `GIT_INDEX_FILE` inside `<git-dir>/staged-run-<id>/`:

1. **`O` (original index tree)**: `git write-tree` on the live index.
2. **`B` (original working-tree snapshot)**: copies the live index to `<run-dir>/backup.index`, updates it with every tracked working-tree modification and deletion (`git add -u`), and runs `git write-tree`. With a sparse checkout it passes `--sparse`, because files outside the checkout can still be on disk with unstaged edits.

Both trees are built in parallel because they use separate index files. The ref is written, and anything is hidden, only after both succeed.

When `stash` is enabled, `staged-core` writes a stash-compatible merge commit (parent 1 = `HEAD`, parent 2 = `O`, tree = `B` when `HEAD` exists) and pins it at a private ref `refs/staged-backup/<id>`. When `--no-stash` is passed and partially staged files still need hiding, `staged-core` builds `backup.index`, `O`, and `B` without writing any ref.

### 4. Hiding unstaged edits

When `hide_partially_staged` or `hide_unstaged` is active, `staged-core` sets `self.hidden = true` before mutating the working tree, then runs:

```sh
git checkout-index -f -z --stdin
```

If `checkout-index` fails partway through, `Drop` still observes `self.hidden == true` and restores the pre-run state instead of deleting the backup.

### 5. Scheduling and execution

`scheduler.rs` runs the resolved tasks on a bounded `std::thread::scope` pool:

- By default every task runs in parallel, also when tasks match the same files. `lint-staged` does the same, and users split read-only checks into separate rules to get that parallelism. Tasks that write the same files belong in one rule's command list.
- With `RunOptions::serialize_overlapping` (`--serialize-overlapping`), the scheduler builds a directed acyclic graph in declaration order: if task B shares any matched file with an earlier task A, B waits for A. Tasks with disjoint file sets still run in parallel.
- Inside a single task, steps run sequentially; actions inside a nested array step (`["a", ["b", "c"], "d"]`) run concurrently.
- Commands whose arguments exceed `max_arg_length` (128 KB on Unix, 24 KB on Windows) are chunked automatically.
- `git` commands always execute with `repo_root` as their working directory so repository-relative pathspecs match `lint-staged`.
- Each spawned process runs in its own Unix process group (`setpgid(0, 0)`) or Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`). Cancellation or abort kills the entire process tree, including grandchildren that inherited stdout/stderr pipes.

### 6. Staging and batched parallel 3-way merge

After tasks finish, `staged-core` detects tracked files modified during the run and stages them with `git add`. For more than 100 files it uses `git update-index`, because `git add` compares every path with every index entry. Sparse checkouts, and paths that a task replaced with a directory, always use `git add`. Hidden files fall into two cases:

- **Untouched hidden files**: Restored in one `GIT_INDEX_FILE=backup.index git checkout-index -f -z --stdin` call (and `AD`/`MD` worktree deletions re-applied).
- **Hidden files modified by tasks**: Merged via `merge_partial_files` in `crates/staged-core/src/git/merge.rs`:
  1. Two parallel `git ls-tree -z` calls (chunked to 64 paths) fetch pre-run modes for `O` and `B` to preserve executable bits (`100755`) and reject symlinks/submodules/typechanges.
  2. For a single file, two parallel `git cat-file --filters` calls extract `base` (`O`) and `theirs` (`B`) with `core.autocrlf` and smudge filters applied. For two or more files, two parallel `git checkout-index --prefix=<dir>/ -f -z --stdin` calls materialize all filtered `base` and `theirs` blobs at once.
  3. A bounded worker pool (up to 8 threads) runs `git merge-file -p <ours> <base> <theirs>` in parallel across all candidates, mapping exit code `0` to a clean merge and `1..=127` or binary `255` to a conflict.

If any file conflicts:

1. `staged-core` writes a neutral binary-safe diff (`git diff --no-ext-diff --no-color --binary`) from `O` to `B` for the conflicted paths before modifying the index or clearing `self.hidden`.
2. When rollback is enabled (`stash && revert`), `staged-core` rolls back atomically and leaves the conflict patch at `<git-dir>/staged-unstaged.patch`.
3. When rollback is disabled (`--no-revert` or `--no-stash`), `staged-core` stages task fixes, writes all clean merges back, restores untouched unstaged files, and reports the saved conflict patch path.

### Atomic rollback without `git reset --hard`

Rollback never invokes `git reset --hard`:

1. Restores the live index to `O` via `git read-tree --reset <O>`.
2. Restores tracked working-tree contents to `B` via `GIT_INDEX_FILE=backup.index git checkout-index -a -f`, removes paths created during the run that were absent from `B`, and replays pre-run worktree deletions (`AD`/`MD`).
3. Leaves `MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD`, and untracked files untouched.

### Recovery after a killed run

`SIGKILL` leaves the run directory and the backup ref behind. The hidden edits then exist only in the backup, and a task may have been writing to a file with visible unstaged edits. Before a run touches a file, it records the original index tree, the hidden paths, and the visible unstaged paths in `<run-dir>/state`.

The next run holds the same worktree lock, so `staged` no longer runs for a leftover run directory. Its Git commands may still run. On Unix, each Git command that changes files or the index inherits the lock and keeps it held until it exits. The next run follows two rules (`interrupted.rs`):

- It restores a hidden edit only when the file still has exactly the staged content of the killed run. The index and `HEAD` may have moved on. It moves untracked files back from the vault without overwriting anything.
- It deletes a backup only when two runs in a row find every recorded edit on disk. Tasks can outlive the killed run and overwrite an edit after the first look.

Otherwise a task or the user changed the file, and only the user can decide which version counts. The run reports the backup (`Event::InterruptedRunFound`) and continues. It repeats the report on every run while a hidden edit is missing. When only edits that were on disk before have changed, it reports them once. The user dismisses a backup by deleting its ref.

One gap remains: a task that still writes after two more runs can overwrite an edit whose backup is gone.

## Skipping tasks that already passed

With `RunOptions::cache` (`--cache`), a run records the tasks that passed in `<git-dir>/staged-cache`, and a later run skips a task whose digest is recorded. A wrong skip lets a bad commit through, so `cache.rs` prefers to run a task when it is not sure:

- The digest covers the index, the metadata of every visible file on disk, `HEAD`, all refs, the Git configuration, and `info/attributes`. It also covers the command, the program file, the `node_modules` install state, `PATH`, `NODE_ENV`, `NODE_OPTIONS`, `CI`, `task_env`, and the argument limit.
- `git status` is not enough to find changed files. It does not report `assume-unchanged` files, or differences that a filter or `core.fileMode=false` hides. The digest therefore includes the size, times, and mode of files that Git calls unmodified.
- A pass is recorded only when a second digest after the tasks equals the first. A task that changes files, or runs next to one that does, saw content that the digest does not describe.
- Any change invalidates every task, not only the tasks that match the file. A type checker reads files that its rule does not match, and the engine cannot tell which.
- A failure removes an earlier pass for the same digest. A failure in a run without the cache removes all passes, because something that the digest misses must have changed.
- Host callbacks always run, because their code and captured state are not visible. Submodules and nested repositories turn the cache off, because Git does not list the files inside them.
- Entries expire after one day, which limits the effect of inputs that the digest misses, such as ignored files, files outside the repository, and the network.

When a pure resolver finds every task recorded, the run exits before it creates a backup or touches the working tree. Errors that only the backup would hit, such as a leftover `index.lock`, therefore do not appear.

## Hook `GIT_INDEX_FILE` handling

During `git commit -a` or `git commit --only <files>`, Git passes a temporary index in `GIT_INDEX_FILE` (such as `.git/index.lock` or `.git/next-index-*`).

- `staged-core` reads from and stages into the exact index Git provided.
- For `git commit --only <files>`, `staged-core` stages only matched files into Git's temporary commit index and also keeps the repository's default `.git/index` in sync so post-commit `git status` shows no stray diff.
- If Git deletes the temporary index mid-run, `staged-core` aborts without recreating it.

## On-demand JS/TS worker (`staged-cli`)

To keep static configs free of Node.js startup overhead while supporting `lint-staged` JS and TS configs:

- `MultiDirConfigResolver::is_pure_for` walks each staged file's ancestor directories up to `repo_root` using cached `stat` checks without parsing configs or spawning Node.js.
- Only when an active config has a `.js`, `.mjs`, `.cjs`, `.ts`, `.mts`, or `.cts` extension does `staged-cli` spawn a Node.js bridge (`js_config.rs`).
- The bridge isolates its JSON-RPC protocol channel from `console.log` and `process.stdout.write`, drains `stderr` on a background thread so large logs cannot deadlock pipe buffers, unwraps transpiled CJS `__esModule` default exports, and multiplexes concurrent `{ title, task }` callbacks by request ID with `CancelToken` polling.
