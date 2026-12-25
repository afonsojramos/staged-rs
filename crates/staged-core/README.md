# staged-core

Embeddable, zero-C Rust library for running tasks on Git staged files.

`staged-core` implements the Git plumbing state machine, picomatch-compatible glob matching, parallel task scheduling, argument chunking, and process-tree cancellation behind a small library API with a single dependency (`thiserror`).

## Design goals

- **Minimal dependency footprint**: Only `thiserror` in `[dependencies]`. No `tokio`, no `serde`, no `clap`, no `libgit2`, and no C build toolchain.
- **Config-agnostic**: Implement `CommandResolver` to feed rules from static files, Rust structs, or dynamic JavaScript functions (such as `vite-plus`'s N-API binding).
- **UI-agnostic**: Structured lifecycle events stream to a caller-supplied `EventSink` with no hardcoded terminal output.
- **Safe Git plumbing**: Uses `write-tree`, an isolated `GIT_INDEX_FILE`, `checkout-index`, batched parallel `git merge-file`, and `read-tree --reset` instead of `git stash` or `git reset --hard`.

## Usage

Add `staged-core` to your `Cargo.toml`, then call `staged_core::run`:

```rust
use staged_core::{
	CancelToken, CommandSpec, Event, EventSink, RunOptions, RunStatus, StaticRule, StaticRules,
};

struct Printer;

impl EventSink for Printer {
	fn on_event(&self, event: Event<'_>) {
		if let Event::CommandFinished {
			command, exit_code, ..
		} = event
		{
			eprintln!("{command}: exit {exit_code:?}");
		}
	}
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
	let rules = StaticRules::new(vec![StaticRule::new(
		"*.{ts,tsx}",
		vec![CommandSpec::parse_command_string("oxlint --fix").unwrap()],
	)]);

	let options = RunOptions {
		cwd: std::env::current_dir()?,
		..RunOptions::default()
	};

	let outcome = staged_core::run(&options, &rules, &Printer, &CancelToken::new())?;
	assert_eq!(outcome.status, RunStatus::Success);
	Ok(())
}
```

## Key types

| Type | Purpose |
| --- | --- |
| `run` | Entry point that locks the worktree, backs up and hides unstaged edits, runs tasks, stages fixes, and merges unstaged edits back. |
| `RunOptions` | Configures `cwd`, `repo_root`, `all`, `stash`, `hide_partially_staged`, `hide_unstaged`, `hide_all`, `revert`, `fail_on_changes`, `fail_on_staged_changes`, `allow_empty`, `continue_on_error`, `relative`, `concurrency`, `cache`, `diff`, `diff_filter`, `max_arg_length`, and `task_env`. |
| `CommandResolver` | Extension point that maps staged files to `ResolvedTask` values. Override `is_pure()` or `is_pure_for()` to return `false` for side-effecting resolvers so they run only after unstaged edits are hidden. `started()` is for resolvers that begin to read files early, and `finished()` for resolvers that run code of the user. `ResolveContext::new` makes a context to test a resolver. |
| `StaticRules` / `StaticRule` | Built-in pure resolver for rules with sequential steps and nested parallel steps. `StaticRule::new` makes a `lint-staged` rule. Set `access` and `inputs` for a rule that says what it does. |
| `ResolvedTask` / `Access` / `Inputs` | A task, whether it reads or writes its files (which decides what waits for what), and the files that decide the result of one that reads. |
| `CacheMode` | Which tasks to skip because they already passed: none, those with inputs (the default), or all. |
| `TaskAction` | Either `TaskAction::Command(CommandSpec)` (spawned process) or `TaskAction::Callback { title, callback, cwd }` (in-process host callback). |
| `FilePatterns` | Globs that select files, matched like `picomatch` does in `lint-staged`: `!pattern`, extglobs, brace expansion, and dotfiles. |
| `Event` / `EventSink` | Non-exhaustive structured lifecycle events (`RepoInspected`, `BackupCreated`, `TaskQueued`, `CommandStarted`, `CommandFinished`, `CommandSkipped`, `TaskFinished`, `MergeConflict`, `Completed`, and others). |
| `CancelToken` | Thread-safe cancellation flag wired to process-group / Windows Job Object teardown. |
| `RunOutcome` / `RecoveryInfo` | Final `RunStatus`, modified file list, per-task outputs, and recovery patch/backup ref paths if a merge conflict or non-reverted error occurred. |

## Git requirements

Requires Git `2.32.0` or later on `PATH`. See [`docs/architecture.md`](../../docs/architecture.md) for the state machine and concurrency invariants.

## License

Licensed under the [MIT License](../../LICENSE).
