# Contributing to staged-rs

## Prerequisites

- Git `2.32.0` or later
- [mise](https://mise.jdx.dev) (installs the pinned Rust toolchain and `mr-boxington` caching)
- Node.js `24` and Python `3.10+` to run the `fuzz/` comparison suite

## Setup and checks

Install the pinned tools and run the full local check suite:

```sh
mise install
mise run check
```

Individual tasks are defined in `mise.toml`:

- `mise run fmt`: format the workspace with `cargo fmt`
- `mise run clippy`: run pedantic Clippy lints with `-D warnings`
- `mise run test`: run unit, Git torture, concurrency, CLI, and platform tests

When editing public Rust items or documentation, also verify Rustdoc and crate packaging:

```sh
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo package --locked -p staged-core
```

## Differential fuzzing

`fuzz/` compares `staged` against `lint-staged`, `picomatch`, Node.js, and previous builds of `staged`. See [fuzz/README.md](fuzz/README.md) for setup and commands.

## Pull requests

- Use conventional commit titles (`feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `chore`).
- Keep `staged-core` minimal: avoid adding external dependencies, async runtimes, or C toolchains.
- Keep `LICENSE`, `crates/staged-core/LICENSE`, and `crates/staged-cli/LICENSE` identical.
- Match the minimum supported Rust version declared in `Cargo.toml` (`1.89`).
