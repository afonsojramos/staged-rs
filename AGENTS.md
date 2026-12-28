# staged-rs

Workspace rules for agents working on `staged-core` and `staged-cli`.

## Architecture and pointers

- Read `docs/architecture.md` before changing the Git state machine, backup/rollback, partial-staging merge, signal shielding, crash recovery, or task cache.
- Read `fuzz/README.md` before changing glob matching, config discovery, JS config parsing, `inputs` caching, or Git lifecycle behavior.
- Read `npm/README.md` before changing npm packaging or binary distribution.

## Core invariants

- Keep `staged-core` at zero external runtime dependencies (no C libraries, `libgit2`, `tokio`, `serde`, `clap`, or `thiserror`) so hosts can embed it directly.
- Never call `git stash` or `git reset --hard`. Backups use isolated `GIT_INDEX_FILE` snapshots pinned under `refs/staged-backup/<id>`. Rollback uses `git read-tree --reset` and targeted `checkout-index` restores so `MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD`, and untracked files survive.
- Run every internal Git command with `GIT_LITERAL_PATHSPECS=1` and `-c core.quotepath=false` (except `git check-ignore`, which rejects literal pathspecs and uses `./`-prefixed paths).
- Maintain Rust MSRV `1.89` (Edition 2024) across the workspace.
- Keep `LICENSE`, `crates/staged-core/LICENSE`, and `crates/staged-cli/LICENSE` byte-identical.

## Verification

- Run `mise run check` (`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`).
- Check `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` when changing public items or doc comments.
- Run the relevant differential fuzzers under `fuzz/` (`suite.py`, `globs.py`, `configs.py`, `discovery.py`, `lint_staged.py`, `skips.py`, `dag.py`, `ctrl_c.py`) after changing behavior in those subsystems.
- Use `fuzz/releases.py` against the previous release binary to verify behavior-preserving refactors.
