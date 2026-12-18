# staged-rs

Fast, library-first, zero-C Rust engine and CLI for running tasks on Git staged files, designed for direct embedding in `vite-plus` (`vp staged`) and standalone pre-commit hook use.

## Architecture

- [`crates/staged-core`](crates/staged-core): Embeddable pure-Rust library crate with minimal dependencies (`thiserror` only; no `tokio`, no `libgit2`, no `clap`).
  - **Config-agnostic resolver API**: `CommandResolver` trait supports both zero-Node `StaticRules` and dynamic callback resolvers (such as `vite-plus` evaluating JS config functions via N-API after unstaged hunks are safely backed up).
  - **`lint-staged` glob parity**: Custom picomatch-compatible matcher supporting `!pattern`, extglobs (`!(a|b)`, `?(...)`, `*(...)`, `+(...)`, `@(...)`), brace expansion (`{a,b}`, `{1..5}`), dotfiles, and basename matching when a pattern has no `/`.
  - **Overlap dependency DAG**: Automatically serializes tasks with overlapping matched files in declaration order while running disjoint file sets in parallel via `std::thread::scope`.
  - **Safe Git plumbing state machine**: Uses `write-tree`, an isolated `GIT_INDEX_FILE` backup index, `checkout-index`, and `git merge-file` 3-way merges instead of `git stash` or `git reset --hard`. Preserves `MERGE_HEAD`/`REBASE_HEAD`, works on initial commits with no `HEAD`, honors hook `GIT_INDEX_FILE` (`git commit -a` / `--only`), and preserves recovery patches on merge conflict.
  - **Structured lifecycle events**: Emits `Event` values to a caller-supplied `EventSink` with zero hardcoded stdout.
- [`crates/staged-cli`](crates/staged-cli): Thin standalone `staged` binary providing JSON/TOML/`package.json` config discovery, SIGINT cancellation, and terminal reporting.

## Development

Toolchain and build caching are managed with `mise` and `mr-boxington` (`mbx` 2.x):

```sh
mise install
mise run check
```

Run the wall-clock overhead benchmark (zero-match, 1 staged file, and 10 partially staged files in a 1,000-file repository):

```sh
cargo run --release --example vs_lint_staged -p staged-core
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
