# staged-core

Embeddable, zero-C Rust library for running tasks on Git staged files.

`staged-core` implements the Git plumbing state machine, picomatch-compatible glob matching, parallel task scheduling, argument chunking, and process-tree cancellation behind a small library API with zero external crate dependencies.

## Design goals

- **Zero external dependencies**: `[dependencies]` is empty. No `thiserror`, no `tokio`, no `serde`, no `clap`, no `libgit2`, and no C build toolchain.
- **Config-agnostic**: Implement `CommandResolver` to feed rules from static files, Rust structs, or dynamic JavaScript functions (for example over N-API).
- **UI-agnostic**: Structured lifecycle events stream to a caller-supplied `EventSink` with no hardcoded terminal output.
- **Safe Git plumbing**: Uses `write-tree`, an isolated `GIT_INDEX_FILE`, `checkout-index`, batched parallel `git merge-file`, and `read-tree --reset` instead of `git stash` or `git reset --hard`.

## Usage

Add `staged-core` to your `Cargo.toml`, then call `staged_core::run`:

```rust
use staged_core::{
	CancelToken, CommandSpec, Event, RunOptions, RunStatus, StaticRule, StaticRules,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
	let rules = StaticRules::new(vec![StaticRule::new(
		"*.{ts,tsx}",
		vec![CommandSpec::parse_command_string("oxlint --fix").unwrap()],
	)]);

	let options = RunOptions::new(std::env::current_dir()?);
	let sink = |event: Event<'_>| {
		if let Event::CommandFinished {
			command, exit_code, ..
		} = event
		{
			eprintln!("{command}: exit {exit_code:?}");
		}
	};

	let outcome = staged_core::run(&options, &rules, &sink, &CancelToken::new())?;
	assert_eq!(outcome.status, RunStatus::Success);
	Ok(())
}
```

## Key types

| Type | Purpose |
| --- | --- |
| `run` / `plan` / `clear_cache` | Entry points to execute tasks safely inside a worktree lock, preview matched files and task order without running tasks or modifying the index or working tree, or delete the worktree's cache file. |
| `RunOptions` | Configures `cwd`, `repo_root`, `selection` (`FileSelection::staged`, `FileSelection::all`, `FileSelection::diff`), `backup` (`BackupMode`), `hide` (`HideMode`), `change_policy` (`ChangePolicy`), `allow_empty`, `continue_on_error`, `relative`, `concurrency`, `cache`, `max_arg_length`, and typed `task_env` (`Vec<(OsString, Option<OsString>)>`). Construct with `RunOptions::new` and chain `with_*`, `with_env`, and `without_env` builders. |
| `RunPlan` / `PlannedTask` / `CacheStatus` | Non-destructive, cancellable dry-run output returned by `plan(&options, resolver, &cancel)`, including matched files, dependency indices, commands, `cancelled`, `cache_unavailable`, and per-task cache status (`Hit`, `Recheck`, `PendingHide`, `Unusable(String)`, or `Miss`). |
| `CommandResolver` / `resolver_fn` | Extension point that maps staged files to `ResolvedTask` values (or wrap a closure with `resolver_fn` / `FnResolver::impure`). Override `is_pure()` or `is_pure_for()` to return `false` for side-effecting resolvers so they run only after unstaged edits are hidden. `started(repo_root, cancel)` is for resolvers that begin to read files early, and `finished()` is guaranteed to run before rollback or lock release whenever `started()` ran. `ResolveContext::new` builds a test context, including a `CancelToken`. |
| `StaticRules` / `StaticRule` | Built-in pure resolver for rules with sequential steps and nested parallel steps. `StaticRule::new` makes a `lint-staged` rule; `StaticRule::named` and `with_*` builders configure explicit `access` and `inputs`. |
| `ResolvedTask` / `Access` / `Inputs` | A task (construct with `ResolvedTask::new` or `ResolvedTask::with_access`, and chain `.with_inputs(...)`), whether it reads or writes its files (which decides what waits for what), and `Inputs` (`dir()`, `include_patterns()`, `exclude_patterns()`, `covers()`) declaring the files that decide the result of a read-only check. |
| `CacheMode` | Which tasks to skip because they already passed: none, those with inputs (the default), or all. |
| `TaskAction` / `TaskCallback` | Either `TaskAction::command(CommandSpec)` (spawned process) or `TaskAction::callback(title, Arc::new(|files, cancel| ...))` (in-process host callback; closures implement `TaskCallback` directly). |
| `FilePatterns` | Globs that select files, matched like `picomatch` does in `lint-staged`: `!pattern`, extglobs, brace expansion, and dotfiles. |
| `Event` / `EventSink` / `InterruptedBackup` | Non-exhaustive structured lifecycle events (`RepoInspected`, `BackupCreated`, `TaskQueued`, `CommandStarted`, `CommandFinished` with `chunk_index`/`chunk_total`/`truncated`, `CommandSkipped`, `TaskFinished` with `cancelled`, `MergeConflict`, `InterruptedRunFound`, `Completed`, and others) and `#[non_exhaustive]` `RollbackReason`. Closures `Fn(Event<'_>) + Send + Sync` implement `EventSink` directly. |
| `CancelToken` / `CancelGuard` | Thread-safe cancellation token wired to process-group and Windows Job Object teardown and passed to `run()`, `plan()`, resolvers, and callbacks. Register event-driven cancellation hooks with `CancelToken::on_cancel`, which also fires on sibling fail-fast abort inside `TaskCallback`. |
| `RunOutcome` / `TaskResult` / `CommandOutput` / `RecoveryInfo` | Final `#[non_exhaustive]` `RunStatus`, `duration`, `modified_files`, per-task `TaskResult` (`access`, `files`, `outputs` with `CommandOutput::truncated`), and typed recovery details (`patch_path`, `restored`, and `backup: Option<PreservedBackup>` with `BackupRef` command helpers) when a merge conflict occurs. |

## Requirements and stability

- Git `2.32.0` or later on `PATH`.
- Rust MSRV `1.89` (Edition 2024), tested in CI on Linux and Windows.
- `staged-core` is versioned independently from `staged-cli` and keeps zero external runtime dependencies.

See [docs/architecture.md](https://github.com/afonsojramos/staged-rs/blob/main/docs/architecture.md) for the state machine and concurrency invariants.

## License

Licensed under the [MIT License](https://github.com/afonsojramos/staged-rs/blob/main/LICENSE).
