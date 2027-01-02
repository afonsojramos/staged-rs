# Architecture

This document explains how `staged-core` and `staged-cli` work under the hood, why the engine avoids `git stash` and `git reset --hard`, and how partial-staging merges, concurrency, and cancellation stay safe.

## Two-crate split

`staged-rs` separates the execution engine from CLI concerns:

- **`staged-core`** owns Git inspection, backup and rollback, partial-staging hiding and 3-way merging, glob matching, task scheduling, argument chunking, and process-tree cancellation. It has zero external crate dependencies and uses standard library threads, with no C libraries and no async runtime.
- **`staged-cli`** owns argument parsing (`clap`), config discovery (JSON, YAML, TOML, `package.{json,yaml,yml}`, and an on-demand Node.js worker for JS/TS configs), signal bridging (`ctrlc`), and terminal output.

An embedder depends only on `staged-core`, implements `CommandResolver` and `EventSink`, and links the engine directly into its own binary.

## Git plumbing state machine

Every run executes six phases inside a per-worktree lock:

### 1. Per-worktree locking

Before inspecting Git state, a run acquires an exclusive OS file lock (`flock` on Unix, `LockFileEx` on Windows) on `<git-dir>/staged.lock` plus an in-process registry keyed by canonical `<git-dir>`. It waits up to 500 ms for another run that is about to end, and then fails.

- Because the lock lives in `<git-dir>` (which is unique per linked worktree), two worktrees of the same repository run concurrently without blocking each other.
- Because the kernel releases the file lock automatically on process exit or `SIGKILL`, a hard crash never leaves a stale lock behind.
- On filesystems without OS file locks (`ENOSYS`/`EOPNOTSUPP`), `staged-core` falls back to an `O_CREAT | O_EXCL` marker file and reports clear cleanup instructions if a crashed run left it behind.

### 2. Inspection and pure-resolver fast path

`git/inspect.rs` reads the Git index and working tree via `git status --porcelain=v1 -z`. `--diff` and `--diff-filter` take the list of files from `git diff --raw -z`, and `--all` takes it from `git ls-files -z`. Everything after that is the same: `staged` hides unstaged changes, stages fixes, and makes a backup when `RunOptions::backup` is `BackupMode::StashOnly` or `BackupMode::StashAndRevert`. The one exception is a file that has no staged change, and whose unstaged changes are not hidden. With `--diff` or `--all`, tasks can fix it, but `staged` does not stage it, and takes it out of the index again when a task ran `git add` on it.

- `git status`, the staged modes (`git diff --cached --raw`), and `HEAD` are read in parallel. `git status` lists untracked files only for `--hide-all`, because finding them walks every directory.
- Authoritative Git index modes filter out submodules (`160000`) and symlinks (`120000`), even when `core.symlinks=false` on Windows or when a symlink is deleted in the working tree (`AD`/`MD`).
- Every Git command of the engine sets `GIT_LITERAL_PATHSPECS=1` and `-c core.quotepath=false` so route paths such as `src/routes/[id]/page.tsx`, spaces, and non-ASCII filenames never trigger pathspec globbing or octal quoting.
- If `resolver.is_pure_for(&ctx)` returns `true` and zero tasks match the staged files, the session exits immediately before creating any backup or touching disk.
- If `resolver.is_pure_for(&ctx)` returns `false` (for example, when any staged file's closest config is a JS/TS file with dynamic functions), resolution waits until Phase 4 so unstaged edits are backed up and hidden first.

### 3. Isolated backup snapshots (`O` and `B`)

Instead of touching `refs/stash`, `staged-core` builds two tree objects using an isolated temporary `GIT_INDEX_FILE` inside `<git-dir>/staged-run-<id>/`:

1. **`O` (original index tree)**: `git write-tree` on the live index.
2. **`B` (original working-tree snapshot)**: copies the live index to `<run-dir>/backup.index`, updates it with every tracked working-tree modification and deletion (`git add -u`), and runs `git write-tree`. This includes files after `git add -N`, whose content is only on disk. With a sparse checkout it passes `--sparse`, because files outside the checkout can still be on disk with unstaged edits.

Both trees are built in parallel because they use separate index files. The ref is written, and anything is hidden, only after both succeed.

When `RunOptions::backup` enables backups (`BackupMode::StashOnly` or `BackupMode::StashAndRevert`), `staged-core` writes a stash-compatible merge commit (parent 1 = `HEAD`, parent 2 = `O`, tree = `B` when `HEAD` exists) and pins it at a private ref `refs/staged-backup/<id>`. When `BackupMode::None` (`--no-stash`) is passed and partially staged files still need hiding, `staged-core` builds `backup.index`, `O`, and `B` without writing any ref.

### 4. Hiding unstaged edits

When `RunOptions::hide` is `HideMode::PartiallyStaged`, `HideMode::Unstaged`, or `HideMode::All`, `GitSession` records the hidden state inside its `SessionPhase::BackedUp` phase before mutating the working tree, then runs:

```sh
git checkout-index -f -z --stdin
```

If `checkout-index` fails partway through, `abandon` observes the recorded hidden state and restores the pre-run state instead of deleting the backup.

### 5. Scheduling and execution

`scheduler.rs` runs the resolved tasks on a bounded `std::thread::scope` pool:

- A task has an `Access`. Tasks with `Writes` that match the same file run one after another, in declaration order. A task with `Reads` waits for every writer of its files and inputs, wherever it is declared. Writers never wait for readers, so there is no cycle. A `check` rule therefore sees the content that is committed.
- A `lint-staged` rule does not declare its access. `Access::guess` (`access.rs`) looks for the signs of a fixer in the command: options such as `--fix`, script names such as `format`, and known formatters. A match makes it a writer, so two fixers cannot overwrite each other's changes, which `lint-staged` allows. Everything else is `Unknown` and waits for nothing, because users split checks into rules to run them in parallel.
- Inside a single task, steps run sequentially; actions inside a nested array step (`["a", ["b", "c"], "d"]`) run concurrently.
- Commands whose arguments exceed `max_arg_length` (128 KiB on Unix, 4 KiB on Windows; `0` disables chunking) are chunked automatically. On Windows, `execute_command_spec` resolves the executable before chunking and accounts for `cmd.exe` shim expansion and batch metacharacter escaping when running `.cmd` or `.bat` shims.
- `git` commands always execute with `repo_root` as their working directory so repository-relative pathspecs match `lint-staged`, pinning inherited relative `GIT_DIR` and `GIT_WORK_TREE` values to absolute paths first.
- Each spawned process runs in its own Unix process group (`setpgid(0, 0)`) or Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), owned by the workspace-internal `staged_core::__private::ProcessTree`. `ProcessTree::collect_output` owns scoped `stdin`/`stdout`/`stderr` pipe threads, bounded output draining (16 MiB per stream, reported via `CommandOutput::truncated`), polling, and drop-before-join process-tree teardown for task commands, cancellable Git commands, the Windows signal shield, and CLI helpers. Cancellation or fail-fast abort fires registered `CancelToken::on_cancel` callbacks and kills the entire process tree, including grandchildren that inherited stdout/stderr pipes.
- `RunOptions::task_env` stores `(OsString, Option<OsString>)` overrides (`Some("")` sets an empty value, `None` unsets). Explicit `PATH` overrides are preserved beneath prepended `node_modules/.bin` entries and used to resolve bare executables both at spawn time and during cache program hashing.

### 6. Staging and batched parallel 3-way merge

After tasks finish, `staged-core` detects tracked files modified during the run and stages them with `git add`. It compares the working tree with the index, and the index with its tree from before the tasks, because many `lint-staged` configs run `git add` themselves. For more than 100 files it uses `git update-index`, because `git add` compares every path with every index entry. Sparse checkouts, and paths that a task replaced with a directory, always use `git add`. Hidden files fall into two cases:

- **Untouched hidden files**: Restored in one `GIT_INDEX_FILE=backup.index git checkout-index -f -z --stdin` call (and `AD`/`MD` worktree deletions re-applied).
- **Hidden files modified by tasks**: Merged via `merge_partial_files` in `crates/staged-core/src/git/merge.rs`:
  1. Two parallel `git ls-tree -z` calls (chunked to 64 paths) fetch pre-run modes for `O` and `B` to preserve executable bits (`100755`) and reject symlinks/submodules/typechanges.
  2. For a single file, two parallel `git cat-file --filters` calls extract `base` (`O`) and `theirs` (`B`) with `core.autocrlf` and smudge filters applied. For two or more files, two parallel `git checkout-index --prefix=<dir>/ -f -z --stdin` calls materialize all filtered `base` and `theirs` blobs at once.
  3. A bounded worker pool (up to 8 threads) runs `git merge-file -p <ours> <base> <theirs>` in parallel across all candidates, mapping exit code `0` to a clean merge and `1..=127` or binary `255` to a conflict.

If any file conflicts:

1. `staged-core` writes a neutral binary-safe diff (`git diff --no-ext-diff --no-color --binary`) from `O` to `B` for the conflicted paths before it changes the index or a file.
2. When the run reverts, `staged-core` rolls back and leaves the conflict patch at `<git-dir>/staged-unstaged.patch`.
3. Otherwise, `staged-core` stages the changes of the tasks, writes all clean merges back, restores the untouched hidden files, and reports the patch, which is next to the backup.

### How a run ends

`run.rs` has two parts. `Run::work` does everything up to the last task, and returns why it stopped. `Run::end` is the only place that ends a run. It decides what happens to the changes of the tasks, does it, and reports it. The Git session has one operation for each decision, and decides nothing itself:

- `settle` (`git/settle.rs`) keeps the changes. It stages them if it is told to, and merges the hidden edits back.
- `undo` (`git/rollback.rs`) restores everything from before the run.
- `abandon` (`git/session.rs`) is for errors and panics. It restores what is not restored yet.

A run reverts by default. It does not with `--no-revert` or `--no-stash`, which `--all` and `--diff` imply. It also does not with `--fail-on-changes`, unless `--revert` or `--check` is set.

| Why the run is over | When it reverts | When it does not |
| --- | --- | --- |
| No task had to run | Nothing changed | Nothing changed |
| All tasks passed | Changes are staged | Changes are staged |
| All tasks passed, but a hidden edit overlaps a change | Undone, and the edit is also in a patch | Changes are staged |
| All tasks passed, but they undid everything that was staged | The run fails, and nothing is staged | The run fails, and nothing is staged |
| All tasks passed, but `--fail-on-changes` refuses what they changed | Undone | Changes stay on disk |
| A task failed | Undone | Changes are staged. With `--fail-on-changes`, they stay on disk |
| The run was cancelled | Undone | Changes stay on disk |
| Code of the config failed before the tasks | Undone | Undone. With `--no-stash`, its changes stay on disk, except in files with hidden edits |
| Git dropped its index | Undone | Changes stay on disk |
| Any other error | Undone | Changes stay on disk, except in files with hidden edits |

"Staged" has three exceptions:

- In `git commit <paths>`, only changes to files that a rule matched are staged.
- With `--all` or `--diff`, a file with only unstaged changes that the tasks could see is not staged.
- With `--diff`, nothing is staged while the index has conflicts.

Hidden edits come back in every row. The exception is an edit that overlaps a change which stays on disk. The file then keeps the version of the task, and the edit is in a patch and in the backup. The run says where they are.

In a terminal, Ctrl+C goes to all processes of the foreground group: `staged`, the `git commit` that started it, and the Git commands of `staged`. (Tasks run in groups of their own, and `staged` ends them.) Before and during the tasks, a killed Git command only ends the run, and the rollback follows. After the tasks, the run needs its Git commands to put the files in order. So they then run in groups of their own too, and do not get the signal (`git/shield.rs` on Unix, and `git/shield_windows.rs` with `CREATE_NEW_PROCESS_GROUP` and a Job Object on Windows).

Then only `staged` can end a Git command that hangs, for example in a filter that waits for a server. Each command has 30 seconds after a signal. It cannot depend on more signals, because the first Ctrl+C ends `git commit`, and the shell gets the others. When `staged` runs without `git commit`, three signals shorten the time to one second. After the first command that had to be ended, the others get a fifth of the time.

Only the foreground group can read from the terminal. When a filter asks for a passphrase, the system stops its Git command, and `staged` notices that. It then runs this command and all later ones in its own group, where Ctrl+C reaches them.

In `git commit -a`, `git commit -i`, and `git commit <paths>`, Git's index is a temporary file with the name of a lock, such as `.git/index.lock`. Git deletes it at any moment when the commit is cancelled, and then another Git process can create a file with this name. A command that writes the index by name would bring a stale lock back, or replace the file of the other process. So:

- The commands of `staged` get a copy, and `staged` writes the result into the file that it has open (`edit_index` in `git/stage.rs`).
- When the tasks are over, nobody but Git replaces the file any more. From then on, `staged` keeps it open, and compares it with what is at the path (`is_there` in `git/session.rs`). Once it is gone, it stays gone. On Windows, `staged` only looks whether a file is there.
- In `git commit <paths>` there are two such files. If one is gone, the run fails, because Git would commit something else.

### Atomic rollback without `git reset --hard`

Rollback never invokes `git reset --hard`:

1. Restores the live index to `O` via `git read-tree --reset <O>`.
2. Finds the tracked files that differ from `B` with `GIT_INDEX_FILE=backup.index git diff --name-only`, restores only those with `git checkout-index -f -z --stdin`, and replays pre-run worktree deletions (`AD`/`MD`) and `git add -N` entries. Untracked files that tasks created stay.
3. Leaves `MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD`, and untracked files untouched.

`restore.rs` finds and restores the files, also when a task broke a Git filter, for example because it deleted the program of the filter:

- `checkout-index -f` deletes the old version of a file before it runs the filter for the new one. So files without a filter are restored first, because a filter can need them. For the others, Git first makes the content with `git cat-file --filters`, and writes the file only when that works.
- `git diff` needs the filter of a file to see whether the file changed. When it fails, Git compares the files without a filter with all filters turned off. Each file with a filter is compared by itself, after all others are back.
- A file stays as the tasks left it when Git still cannot tell whether it changed. Its filter can remove content on the way into Git, as `nbstripout` does with the output of a notebook. The backup does not have that content.
- What fails gets a second try at the end, because the rollback can bring back the filter itself.
- The error names everything that is not back, and the backup stays.

With `--no-revert` or `--no-stash`, an error only brings back the hidden edits. Other changes of the tasks stay.

### Recovery after a killed run

`SIGKILL` leaves the run directory and the backup ref behind. The hidden edits then exist only in the backup, and a task may have been writing to a file with visible unstaged edits. Before a run touches a file, it records the original index tree, the hidden paths, and the visible unstaged paths in `<run-dir>/state`. In `git commit -a` and `git commit <paths>`, it also records the staged paths, because Git throws the index of such a commit away when the run fails.

The next run holds the same worktree lock, so `staged` no longer runs for a leftover run directory. Its Git commands may still run. On Unix, each Git command that changes files or the index inherits the lock and keeps it held until it exits. The next run follows two rules (`interrupted.rs`):

- It restores a hidden edit only when the file still has exactly the staged content of the killed run. The index and `HEAD` may have moved on. It copies untracked files back from the vault without overwriting anything, and keeps the vault as long as the backup.
- It deletes a backup only when two runs in a row find every recorded edit on disk. Tasks can outlive the killed run and overwrite an edit after the first look.

Otherwise a task or the user changed the file, and only the user can decide which version counts. The run reports the backup (`Event::InterruptedRunFound`) and continues. A run whose rollback failed is handled the same way. It repeats the report on every run while a hidden edit is missing. When only edits that were on disk before have changed, it reports them once. The user dismisses a backup by deleting its ref.

One gap remains: a task that still writes after two more runs can overwrite an edit whose backup is gone.

## Skipping tasks that already passed

A run records the tasks that passed in `<git-dir>/staged-cache`, and a later run skips a task whose digest is recorded. A wrong skip lets a bad commit through, so the engine prefers to run a task when it is not sure. There are two kinds of digest.

### Tasks that declare their inputs

`cache/inputs.rs` handles tasks with `Reads` access and `inputs`. Their digest covers the content of the matched inputs and of the task's own files, plus the command, the program file, the `node_modules` install state, and a few environment variables.

- Tasks that write are never skipped. They can change files that nobody declared, such as generated code or the index, and a skip would leave those changes out.
- The scheduler computes the digest right before the task starts, because the writers that it waits for can change its files. It computes it again after the task, and records the pass only when both are equal.
- A writer can also change files that it did not match, which a check does not wait for. The scheduler therefore sets a check aside when its digest is recorded. When all other tasks are done, it computes the digest again, and skips or runs the check. Nothing waits for a check, so the order of the others stays the same, and no task runs twice.
- Before anything is hidden, the content on disk is not what the task will see. The decision waits until the files are hidden when a pattern can select one of them, also when it is missing on disk, or when an input is a link. In `run()`, `CachePlan` uses `CachePlanMode::ShortCircuit` to skip pre-hide `inputs` scans as soon as `all_cached()` is impossible (for example when a fixer must run), while `plan()` (`--dry-run`) evaluates every task. Otherwise a pure run in which every task is skipped exits before the backup; an impure run whose tasks all hit the cache skips the scheduler and execution `InputsCache` while retaining the pre-task baseline, resolver-mutation `change_policy` checks, and non-staging, keep-on-conflict settlement so concurrent saves are merged or kept intact alongside conflict recovery without staging edits no task made.
- Quiescent `inputs` checks serialize repository listing via a single-flight snapshot cache (`InputsCache::shared_snapshot`) gated by an `active_writers` counter (`begin_writer()`/`end_writer()`) inside the snapshot slot, so a parallel wave of readers shares one `git ls-files` pass and batched per-chunk SHA-256 cache (bypassed when only one `inputs` task exists) while never reusing or publishing snapshots while a writer is in flight. Execution starts with a fresh snapshot after backup and hiding so edits made during pre-task callbacks cannot poison task digests.
- `plan_order` compares names. A check whose input is a link to a file does not wait for the fixers of that file.
- Content is compared, not file times, so a branch switch and back does not matter.
- `inputs.rs` normalizes `(repo_root, dir)` lexically (and strips Windows verbatim prefixes), then splits every pattern into a fixed directory at the start and a glob below it, relative to the repository root (handling parent-of-repo configs cleanly without escaping or misclassifying sibling paths). The result depends only on the text of the pattern, because a file can be missing on disk while it is staged. A name such as `[id].ts` counts as a name and as a glob. On Windows and macOS, entries ignore case and exceptions do not. A pattern that cannot be split, such as `{a/b,c}/*.ts`, is an error, because a guess leads to a wrong skip.
- Git lists the tracked, untracked, and ignored files. It does not look into ignored directories, so the engine searches those that a pattern reaches. Listed entries are checked against pure pattern predicates first (`covers`, `reaches_into`, and name-only searches) so unrelated files never pay an `lstat` syscall while any potentially relevant file replaced with a symlink to a directory is still caught.
- With `ChangePolicy::FailOnUnstaged` or `ChangePolicy::FailOnAny`, passes count only when no tracked file (and under `FailOnAny`, no index entry) changed. `Run::end_with` records `inputs` results once `task_changes()` has run (reusing the computed diff without a second `git diff --name-only`) and skips recording on cancellation so rollback stays signal-shielded.
- When it is not certain which files a pattern selects (or when a task with `inputs` uses a `TaskAction::Callback`), there is no digest. The task runs, and `Event::InputsUnusable` says why.

### Tasks that do not

With `CacheMode::All` (`--cache`), `cache.rs` (store format `staged-cache 4`) also remembers the other tasks, by the state of the whole repository:

- The digest covers the index, the metadata of every visible file on disk, `HEAD`, all refs, the Git configuration, and `info/attributes`. It also covers the command, the program file, the `node_modules` install state, `PATH`, `NODE_ENV`, `NODE_OPTIONS`, `CI`, `RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`, `RUSTUP_TOOLCHAIN`, `VIRTUAL_ENV`, `PYTHONPATH`, `UV_PYTHON`, `GOFLAGS`, `GOEXPERIMENT`, `task_env`, and the argument limit.
- `git status` is not enough to find changed files. It does not report `assume-unchanged` files, or differences that a filter or `core.fileMode=false` hides. The digest therefore includes the size, times, and mode of files that Git calls unmodified.
- Tasks are skipped only when every task that has to run is a `Reads` task. Any other can change what a skipped task depends on.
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

## Finding configs (`staged-cli`)

`discovery.rs` decides which config applies to which file, and its module comment lists the deliberate differences to `lint-staged`. It has two steps:

1. `make_plan` runs before the run hides anything, and runs no code of the user. It lists and reads all files with the name of a config (`listing.rs`), and finds the closest one of each staged file. It adds every config that can have a pattern that starts with `../`.
2. `load` runs after the backup and after files are hidden, when the plan has a JavaScript config with code.

To run a JavaScript config takes longer than the rest of the run. So `js_text.rs` reads the text of each one, and accepts only what it understands completely:

- `data` parses a data-only config into typed `JsValue` entries, tagging constant-function return commands (`JsValue::ReturnedCommand`) so they do not receive appended file arguments. `config/js_validation.rs` validates those entries directly without serializing through JSON (while `config/static_formats.rs` parses JSON, YAML, TOML, and package manifests), and `make_plan` reads the file on disk without starting Node.js. `node_accepts` first checks that Node.js would load the file based on the extension and the `type` field of the closest `package.json`. `fuzz/configs.py` compares both with Node.js.
- `stays_inside` looks for a proof that no pattern of a config with code starts with `../`. A config without that proof runs, also when no staged file is close to it. When hiding changes a config, the proof does not count, because another version of the config runs.

## JavaScript configs (`staged-cli`)

For configs with code, `js_config.rs` starts one Node.js process, which loads all configs that a run needs, sends their raw runtime entries back to `config/js_validation.rs` for unified Rust validation (named-rule checks, brace normalization, `--check` selection, and warnings), and executes dynamic functions on demand.

- The process keeps its protocol apart from `console.log`, `process.stdout`, and `process.stdin`. It ignores what other programs write to the same pipe.
- A thread reads `stderr` all the time, so that large output cannot block Node.js.
- Requests have IDs, because several `{ title, task }` functions can run at the same time.
- Node.js and everything that it starts form a process tree (`ProcessTree`). When the run fails or is cancelled, `CommandResolver::finished` ends that tree before the rollback, so that nothing writes to a file that the rollback restored.
- When all tasks pass, `finished` waits until no code of a config runs any more. Programs that a config left running end then too. An error that nobody caught, for example in a promise that nothing waits for, fails the run. `lint-staged` does the same.
- Code of a config can change files while it loads. The engine compares every file that has visible unstaged changes before and after. When one is different, the run fails, and the rollback brings the changes back. With `--check`, any other tracked file that the code changed fails the run too.
- While Node.js works on a request, the pipe does not keep it alive. A config that waits for something that never happens therefore ends the process, and the run fails.
