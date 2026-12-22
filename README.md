<div align="center">

# staged-rs

**Fast, zero-C Rust engine and CLI for running tasks on Git staged files.**

Drop-in replacement for `lint-staged` 17 and embeddable native engine for [`vite-plus`](https://github.com/voidzero-dev/vite-plus) (`vp staged`).

<p>
  <a href="https://crates.io/crates/staged-core"><img src="https://img.shields.io/crates/v/staged-core.svg?label=staged-core" alt="staged-core on crates.io" /></a>
  <a href="https://crates.io/crates/staged-cli"><img src="https://img.shields.io/crates/v/staged-cli.svg?label=staged-cli" alt="staged-cli on crates.io" /></a>
  <a href="https://docs.rs/staged-core"><img src="https://img.shields.io/docsrs/staged-core" alt="staged-core docs" /></a>
  <a href="https://github.com/afonsojramos/staged-rs/actions/workflows/ci.yml"><img src="https://github.com/afonsojramos/staged-rs/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/afonsojramos/staged-rs/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT" /></a>
  <img src="https://img.shields.io/badge/staged--core%20deps-thiserror%20only-brightgreen.svg" alt="staged-core dependencies: thiserror only" />
</p>

<p>
  <a href="#quick-start">Quick start</a>
  &middot;
  <a href="#benchmarks">Benchmarks</a>
  &middot;
  <a href="#configuration">Configuration</a>
  &middot;
  <a href="#cli-reference">CLI reference</a>
  &middot;
  <a href="#embedding-staged-core">Library API</a>
  &middot;
  <a href="#how-it-works">How it works</a>
  &middot;
  <a href="docs/architecture.md">Architecture</a>
</p>

</div>

---

`staged-rs` splits staged-file task execution into two crates:

- **[`staged-core`](crates/staged-core/README.md)** is a pure-Rust library crate with a single dependency (`thiserror`). It has no async runtime, no `libgit2`, no C toolchain, and no config parser. Hosts such as `vite-plus` link it directly into an existing binary or N-API addon.
- **[`staged-cli`](crates/staged-cli/README.md)** is the standalone `staged` binary. It reads existing `lint-staged` and `staged` configs (JSON, TOML, YAML, `package.json`, `package.yaml`, and JS/TS modules on demand), discovers per-package configs in monorepos, and runs hooks without starting Node.js unless a JS or TS config is present.

## Quick start

### Requirements

- Git `2.32.0` or later on `PATH`
- Rust toolchain (managed via [`mise`](https://mise.jdx.dev/) and [`mr-boxington`](https://github.com/afonsojramos/mr-boxington) in this repository)
- Node.js only if you use `.js`, `.mjs`, `.cjs`, `.ts`, `.mts`, or `.cts` config files

### Install the standalone CLI

```sh
cargo install staged-cli
```

Or build from source:

```sh
git clone https://github.com/afonsojramos/staged-rs.git
cd staged-rs
cargo build --release -p staged-cli
```

The release binary (`target/release/staged`) is ~2.7 MB on Linux x86_64.

### Add a config and run

Create `.stagedrc.json` (or reuse an existing `.lintstagedrc.json`, `package.json`, or `lint-staged.config.mjs`):

```json
{
	"*.{ts,tsx,js,jsx}": ["oxlint --fix", "oxfmt"],
	"*.{json,md,yaml,yml}": "oxfmt"
}
```

Run it against your currently staged files:

```sh
staged
```

To run before every commit, invoke `staged` from your `pre-commit` hook:

```sh
#!/usr/bin/env sh
staged
```

## Benchmarks

These benchmarks measure the runner's own overhead, with tasks that do almost nothing. If your linters take seconds, they dominate the hook, and switching runners saves only this overhead.

### Standalone CLI: `staged` vs `lint-staged 17.7.0`

Each cell shows `staged`, then `lint-staged`, then the speedup:

| Scenario | 1,000-file repository | 50,000-file repository |
| --- | ---: | ---: |
| No rule matches | **4 ms** / 63 ms (**15x**) | **11 ms** / 64 ms (**6.0x**) |
| 1 staged file | **15 ms** / 93 ms (**6.2x**) | **49 ms** / 163 ms (**3.3x**) |
| 10 partially staged files | **19 ms** / 104 ms (**5.5x**) | **87 ms** / 209 ms (**2.4x**) |
| 100 partially staged files | **28 ms** / 118 ms (**4.3x**) | **94 ms** / 259 ms (**2.7x**) |
| 10 partially staged files, edited by `sed` and merged | **26 ms** / 107 ms (**4.1x**) | **110 ms** / 226 ms (**2.1x**) |
| 10 partially staged files, `.mjs` config | **40 ms** / 105 ms (**2.7x**) | **107 ms** / 208 ms (**1.9x**) |
| 10% of the files staged, rewritten by `sed` | **23 ms** / 106 ms (**4.6x**) | **277 ms** / 2,527 ms (**9.1x**) |

In a large repository, Git takes most of the time, because it reads or writes its whole index for each step. `lint-staged` pays the same price and adds the start of Node.js.

With [`--cache`](#skip-rules-that-already-passed), a retried commit takes **7 ms** in the 1,000-file repository and **51 ms** in the 50,000-file repository, however long the rules take. `lint-staged` runs every rule again.

The numbers are medians of 30 runs (1,000 files) or 20 runs (50,000 files, 7 in the last row). Runs alternate between the two tools, start from freshly staged files, and use an explicit `--config`. The machine runs Linux x86_64 with Git `2.56.1` and Node.js `v24.24.0`.

### Embedded in Vite+: `vp staged` (`staged-core` vs bundled `lint-staged`)

Measured in the 1,000-file repository with `hyperfine 2.0.0`, Node.js `v26.15.1`, and `staged-core` 0.1.0. Both columns run `vp staged` (`vite-plus@1.11.1`), which starts Node.js once to load `vite.config.ts` ([voidzero-dev/vite-plus#4003](https://github.com/voidzero-dev/vite-plus/pull/4003)):

| Scenario | `vp staged` (`staged-core`) | `vp staged` (`lint-staged`) | Speedup |
| --- | ---: | ---: | ---: |
| Zero-match fast exit (1 staged `.md`, rule `*.ts`) | **40.5 ms** | 60.3 ms | **1.5x** |
| 1 fully staged `.ts` file (no-op task) | **62.4 ms** | 95.4 ms | **1.5x** |
| 10 partially staged `.ts` files (no-op task) | **73.7 ms** | 110.9 ms | **1.5x** |
| 100 partially staged `.ts` files (no-op task) | **90.7 ms** | 128.1 ms | **1.4x** |
| 10 partially staged `.ts` files + formatter edit and 3-way merge | **84.0 ms** | 117.0 ms | **1.4x** |

### Peak memory (median RSS, 10 partially staged files, `staged-core` 0.1.0)

| Runner | Median peak RSS | vs baseline |
| --- | ---: | ---: |
| `staged` (static config) | **5.9 MiB** | **12.5x lower** than `lint-staged` |
| `staged` (dynamic JS config) | **57.7 MiB** | **1.3x lower** than `lint-staged` |
| `lint-staged 17.7.0` | 73.8 MiB | baseline |
| `vp staged` (native `staged-core`) | **83.9 MiB** | **6.0 MiB lower** than bundled |
| `vp staged` (bundled `lint-staged`) | 89.9 MiB | baseline |

### Reproducing benchmarks

Run the built-in Rust overhead benchmark. It covers no matching rule, 1 staged file, and 10 partially staged files, in temporary repositories with 1,000 and 50,000 files:

```sh
cargo run --release --example vs_lint_staged -p staged-core
```

## Configuration

`staged` discovers configs from each staged file's directory up to the Git repository root, matching `lint-staged` 17 monorepo behavior. Each config runs its commands with that config's directory as the working directory.

### Discovery order

Within each directory, `staged` checks these files in order:

1. `.stagedrc.json`, `staged.json`
2. `.stagedrc.toml`, `staged.toml`
3. `.stagedrc.yaml`, `.stagedrc.yml`, `staged.yaml`, `staged.yml`, `.stagedrc`
4. `.stagedrc.{mjs,mts,js,ts,cjs,cts}`, `staged.config.{mjs,mts,js,ts,cjs,cts}`
5. `.lintstagedrc.json`, `.lintstagedrc.yaml`, `.lintstagedrc.yml`, `.lintstagedrc`
6. `.lintstagedrc.{mjs,mts,js,ts,cjs,cts}`, `lint-staged.config.{mjs,mts,js,ts,cjs,cts}`
7. `package.json`, `package.yaml`, `package.yml` (`staged` key first, then `lint-staged`)

Static JSON, YAML, TOML, and manifest configs never spawn Node.js. A lightweight Node.js worker starts only when an active config file has a JS or TS extension.

### Rule formats

Commands in an array run sequentially. Nested arrays run their commands in parallel, matching `lint-staged` 17. Rules run in parallel, also when they match the same files, matching `lint-staged`. Put commands that write the same files in one rule's array, or pass `--serialize-overlapping` to run overlapping rules one after another in declaration order.

```json
{
	"*.ts": ["oxlint --fix", ["oxfmt", "tsc --noEmit"]],
	"*.md": "oxfmt"
}
```

Dynamic JS and TS configs support synchronous or async command functions and `{ title, task }` objects:

```js
// lint-staged.config.mjs
export default {
	'*.ts': (files) => `oxlint --fix ${files.join(' ')}`,
	'*.json': {
		title: 'Validate JSON',
		async task(files) {
			// runs in Node.js after unstaged changes are safely hidden
		},
	},
};
```

### Skip rules that already passed

Pass `--cache` in your `pre-commit` hook to skip the rules that passed in an earlier attempt at the same commit:

```sh
#!/usr/bin/env sh
staged --cache
```

A retry is the typical case, for example after a `commit-msg` hook rejected the message. With a static config, a retry that skips every rule takes [7 ms in a 1,000-file repository and 51 ms in a 50,000-file repository](#benchmarks), however long the rules take.

`staged` skips a rule only when all of these are the same as when it passed:

- The staged files, and every other file that the rule can see and Git does not ignore
- The branch, `HEAD`, all other refs, and the Git configuration
- The command and the program it starts
- The last installation in `node_modules`, at the root and next to each `package.json`
- `PATH`, `NODE_ENV`, `NODE_OPTIONS`, and `CI`

`staged` remembers a pass only when no file changed during the run. After a fix, the first retry therefore runs every rule again. It never skips JavaScript task functions, and it runs every rule in a repository that contains submodules or other repositories.

`staged` does not notice changes to the following inputs, so a pass counts for one day:

- Ignored files, including edits inside `node_modules`
- Files outside the repository, such as a global config, or a tool version that `rustup` or `mise` selects
- Other environment variables, and the network

Leave `--cache` off if your rules depend on such inputs. To check everything once, run `staged --no-cache`. When a rule fails there, `staged` forgets all recorded passes.

### Glob matching

`staged-core` includes a zero-dependency `picomatch`-compatible glob engine supporting:

- Negated patterns (`!*.min.js`)
- Extglobs (`!(a|b)`, `?(...)`, `*(...)`, `+(...)`, `@(...)`)
- Brace and numeric/alpha ranges (`*.{ts,tsx}`, `file{1..5}.js`)
- Character classes and POSIX classes (`[a-z]`, `[!0-9]`, `[[:alpha:]]`, `[[:digit:]]`, `[[:space:]]`)
- Single-value brace normalization with warnings (for example, `*.{ts}` to `*.ts`)
- Basename matching when a pattern contains no `/`
- Dotfile matching

## CLI reference

| Flag | Description |
| --- | --- |
| `-c, --config <PATH>` | Load an explicit JSON, YAML, TOML, JS, or TS config file. |
| `--cwd <DIR>` | Anchor glob patterns and relative paths in `<DIR>`. |
| `--repo-root <DIR>` | Override Git repository root detection. |
| `-a, --all` | Run tasks on all Git-tracked files instead of only staged files (conflicts with `--diff`). |
| `--allow-empty` | Allow tasks to revert all staged changes without failing. |
| `--color` / `--no-color` | Force or disable ANSI colors in child task output. |
| `-p, --concurrent <N\|BOOL>` | Concurrency limit (positive integer, `true`, or `false` for serial). Alias: `--concurrency`. |
| `--no-concurrent` | Run one task at a time (same as `--concurrent=false`). |
| `--cache` / `--no-cache` | Skip rules that already passed in [exactly this state](#skip-rules-that-already-passed) (default: disabled). |
| `--serialize-overlapping` | Run rules that match the same file one after another, in config order (default: in parallel). |
| `--continue-on-error` | Run all tasks to completion before rolling back on failure. |
| `-d, --debug` | Print per-phase and per-command timing trace. |
| `--diff <RANGE>` | Run on files from `git diff <RANGE>` (for example `origin/main...HEAD`) without touching the index. |
| `--diff-filter <FILTER>` | Override `git diff --diff-filter=ACMR` in staged or `--diff` mode. |
| `--fail-on-changes` | Exit with code `1` if tasks modify tracked files. |
| `--hide-partially-staged` / `--no-hide-partially-staged` | Hide unstaged hunks of partially staged files before running tasks (default: enabled). |
| `--hide-unstaged` | Hide all unstaged tracked changes before running tasks. |
| `--hide-all` | Hide all unstaged tracked changes and untracked files before running tasks. |
| `--no-stash` | Disable the backup ref and rollback on error (partially staged hunks are still hidden unless `--no-hide-partially-staged` is set). |
| `-q, --quiet` | Suppress progress output while keeping failures and `--verbose` output. |
| `-r, --relative` | Pass file paths relative to `--cwd` (or each monorepo config's directory) instead of absolute paths. |
| `--revert` / `--no-revert` | Roll back on error or conflict (default: enabled, or disabled under `--fail-on-changes`). |
| `-v, --verbose` | Show task stdout and stderr even when tasks succeed. |
| `--max-arg-length <BYTES>` | Override command-line argument chunking threshold (default: 128 KB Unix, 24 KB Windows). |

## Embedding `staged-core`

Add `staged-core` (`cargo add staged-core`) to run staged-file tasks directly from Rust without shelling out to Node.js or another CLI:

```rust
use staged_core::{
	CancelToken, CommandSpec, NoopEventSink, RunOptions, StaticRule, StaticRules,
};

let rules = StaticRules::new(vec![StaticRule::new(
	"*.rs",
	vec![CommandSpec::parse_command_string("rustfmt").unwrap()],
)]);

let options = RunOptions {
	cwd: std::env::current_dir()?,
	..RunOptions::default()
};

let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new())?;
```

To drive custom configs (such as JavaScript rules over N-API in `vite-plus`), implement [`CommandResolver`](crates/staged-core/src/resolver.rs) and [`EventSink`](crates/staged-core/src/events.rs). Pure resolvers (`is_pure_for() == true`) run before creating backups so zero-match commits exit with zero repository mutation. Impure resolvers run after unstaged changes are backed up and hidden.

See [`crates/staged-core/README.md`](crates/staged-core/README.md) for the full library guide.

## How it works

```mermaid
flowchart LR
    A["1. Lock & inspect index"] --> B{"Pure resolver<br/>matches 0 files?"}
    B -- Yes --> Z["Fast exit (~4 ms)"]
    B -- No --> C["2. Backup O & B<br/>(refs/staged-backup/&lt;id&gt;)"]
    C --> D["3. Hide unstaged hunks<br/>(checkout-index)"]
    D --> E["4. Run rules in parallel<br/>(or ordered by overlap)"]
    E --> F{"Tasks succeeded?"}
    F -- No --> R["Rollback via read-tree --reset<br/>(or keep changes with --no-revert)"]
    F -- Yes --> G["5. Stage fixes + batched<br/>parallel 3-way merge"]
    G --> H{"Clean merge?"}
    H -- Yes --> Done["Clean up backup &amp; exit 0"]
    H -- Conflict --> Patch["Write conflict patch &amp;<br/>rollback (or preserve)"]
```

<details>
<summary>Safety invariants and crash recovery</summary>

- **No `git stash` pollution**: Backups live in a private ref (`refs/staged-backup/<id>`) built from an isolated `GIT_INDEX_FILE`. Concurrent runs in sibling worktrees never collide with each other or with user stashes.
- **No `git reset --hard`**: Rollback uses `git read-tree --reset` and targeted `checkout-index` restores, so `MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD`, and untracked files survive intact.
- **Initial commits and hook indexes**: Works with unborn `HEAD` and honors the temporary `GIT_INDEX_FILE` Git passes during `git commit -a` and `git commit --only`.
- **Literal pathspecs**: Every internal Git command runs with `GIT_LITERAL_PATHSPECS=1` and `core.quotepath=false`, so filenames with brackets (`src/routes/[id]/page.tsx`), spaces, or non-ASCII characters work reliably.
- **Process-tree cancellation**: `SIGINT`, `SIGTERM`, and `SIGHUP` terminate the entire child process group (Unix `setpgid`/`killpg`) or Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) before rolling back.
- **Crash recovery**: If the process is killed with `SIGKILL`, the next run puts the hidden edits back. It leaves files alone that changed since, and prints where the backup is. The backup commit at `refs/staged-backup/<id>` also works with `git stash apply --index`.

</details>

See [`docs/architecture.md`](docs/architecture.md) for a full walkthrough of the Git state machine, batched 3-way merge, scheduler, and concurrency model.

## Workspace layout

```text
staged-rs/
├── crates/
│   ├── staged-core/     # Embeddable library (thiserror only, zero C deps)
│   └── staged-cli/      # Standalone `staged` CLI binary
├── docs/
│   └── architecture.md  # State machine, merge, and concurrency design
├── mise.toml            # Pinned Rust + mr-boxington (mbx 2.x) tasks
└── Cargo.toml           # Workspace manifest (Rust Edition 2024, resolver 3)
```

## Development

Toolchain and compilation caching are configured with `mise` and `mr-boxington` (`mbx` 2.x):

```sh
mise install
mise run check   # cargo fmt --check, cargo clippy -D warnings, cargo test --workspace
```

Individual tasks:

```sh
mise run fmt     # format workspace
mise run clippy  # pedantic clippy with -D warnings
mise run test    # run unit, Git torture, concurrency, CLI, and Windows tests
```

## License

Licensed under the [MIT License](LICENSE).
