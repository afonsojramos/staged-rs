<div align="center">

# staged-rs

**Fast, zero-C Rust engine and CLI for running tasks on Git staged files.**

Runs your `lint-staged` 17 config as it is, and adds a config format that knows what fixes and what checks.

<p>
  <a href="https://crates.io/crates/staged-core"><img src="https://img.shields.io/crates/v/staged-core.svg?label=staged-core" alt="staged-core on crates.io" /></a>
  <a href="https://crates.io/crates/staged-cli"><img src="https://img.shields.io/crates/v/staged-cli.svg?label=staged-cli" alt="staged-cli on crates.io" /></a>
  <a href="https://docs.rs/staged-core"><img src="https://img.shields.io/docsrs/staged-core" alt="staged-core docs" /></a>
  <a href="https://github.com/afonsojramos/staged-rs/actions/workflows/ci.yml"><img src="https://github.com/afonsojramos/staged-rs/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/afonsojramos/staged-rs/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT" /></a>
  <img src="https://img.shields.io/badge/staged--core%20deps-0%20external-brightgreen.svg" alt="staged-core dependencies: zero external crates" />
</p>

<p>
  <a href="#quick-start">Quick start</a>
  &middot;
  <a href="#benchmarks">Benchmarks</a>
  &middot;
  <a href="#configuration">Configuration</a>
  &middot;
  <a href="#running-in-ci">Running in CI</a>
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

- **[`staged-core`](crates/staged-core/README.md)** is a pure-Rust library crate with zero external dependencies. It has no async runtime, no `libgit2`, no C toolchain, and no config parser. A host can link it directly into an existing binary or N-API addon.
- **[`staged-cli`](crates/staged-cli/README.md)** is the standalone `staged` binary. It reads existing `lint-staged` and `staged` configs (JSON, TOML, YAML, `package.json`, `package.yaml`, and JS/TS modules on demand), discovers per-package configs in monorepos, and runs hooks without starting Node.js unless a JS or TS config has code.

## Quick start

### Requirements

- Git `2.32.0` or later on `PATH`
- Node.js only if you install `staged` with npm (`>=20`), or if you have a JavaScript (`>=20`) or TypeScript (`>=22.6`, native without experimental flags on `22.18+` and `23.6+`) config with [code](#config-files), such as an import or a function that uses the names of the files. Data-only `.js` and `.ts` configs run without Node.js.
- A Rust toolchain only if you install `staged` with Cargo or from source

### Install the standalone CLI

With npm, pnpm, Yarn, or Bun, add the package [`staged-rs`](https://www.npmjs.com/package/staged-rs) to your project. It has binaries for Linux, macOS, and Windows, on x64 and arm64, and no install script:

```sh
npm install --save-dev staged-rs
```

This guide writes `staged`. In your project, that is `node_modules/.bin/staged`, or `yarn staged` with Yarn Plug'n'Play. You can also run `npx staged-rs`, but do not write `npx staged`. Without an installed `staged-rs`, that downloads a package of somebody else.

With [mise](https://mise.jdx.dev), `staged` comes from the [GitHub releases](https://github.com/afonsojramos/staged-rs/releases), which have the same binaries:

```sh
mise use 'github:afonsojramos/staged-rs[version_prefix=staged-cli-v]'
```

With Cargo, `staged` is on your `PATH`:

```sh
cargo install staged-cli
```

Or build from source:

```sh
git clone https://github.com/afonsojramos/staged-rs.git
cd staged-rs
cargo build --release -p staged-cli
```

The release binary (`target/release/staged`) is ~3.5 MB on Linux x86_64.

### Add a config and run

Generate `staged.json` from an existing `lint-staged` config or detected project tools (`oxfmt`, `oxlint`, `biome`, `prettier`, `eslint`, `typescript`, `cargo`, `ruff`, `go`, `golangci-lint`, `taplo`, `dprint`):

```sh
staged init
```

Or create `staged.json` directly (with editor validation via [`schema.json`](schema.json), bundled at `./node_modules/staged-rs/schema.json` in the npm package, or pinned per release by `staged init`):

```json
{
	"$schema": "./node_modules/staged-rs/schema.json",
	"lint": { "files": "*.{ts,tsx}", "fix": "oxlint --fix", "check": "oxlint" },
	"format": { "files": "*.{ts,tsx,json,md}", "fix": "oxfmt", "check": "oxfmt --check" },
	"types": { "files": "*.{ts,tsx}", "check": "tsc --noEmit", "passFiles": false }
}
```

If you already have a `lint-staged` config, you need no new file: `staged` [reads it as it is](#lint-staged-configs).

Run it against your currently staged files:

```sh
staged
```

To run before every commit, invoke `staged` from your `pre-commit` hook:

```sh
#!/usr/bin/env sh
staged # with npm: node_modules/.bin/staged
```

To run the `check` side of the same rules on pull requests (see [Running in CI](#running-in-ci)):

```sh
staged --check --diff-base --format github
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
| 10 partially staged files, `.mjs` config with only data | **20 ms** / 106 ms (**5.4x**) | **87 ms** / 211 ms (**2.4x**) |
| 10 partially staged files, `.mjs` config with a function that uses their names | **44 ms** / 106 ms (**2.4x**) | **113 ms** / 211 ms (**1.9x**) |
| 10% of the files staged, rewritten by `sed` | **23 ms** / 106 ms (**4.6x**) | **277 ms** / 2,527 ms (**9.1x**) |

In a large repository, Git takes most of the time, because it reads or writes its whole index for each step. `lint-staged` pays the same price and adds the start of Node.js.

With [`--cache`](#skip-rules-that-already-passed), a retried commit takes **7 ms** in the 1,000-file repository and **51 ms** in the 50,000-file repository, however long the rules take. `lint-staged` runs every rule again.

The numbers are medians of 30 runs (1,000 files) or 20 runs (50,000 files, 7 in the last row). Runs alternate between the two tools, start from freshly staged files, and use an explicit `--config`. The machine runs Linux x86_64 with Git `2.56.1` and Node.js `v24.24.0`.

The numbers are for the binary. The npm package starts it from Node.js, which added about 20 ms to each run on this machine, whatever the size of the repository.

### Proposed for Vite+: `vp staged` with `staged-core`

Today, `vp staged` in Vite+ runs `lint-staged`. An open pull request, [voidzero-dev/vite-plus#4003](https://github.com/voidzero-dev/vite-plus/pull/4003), proposes to use `staged-core` instead. These numbers compare a build of that pull request with the release. Both start Node.js once to load `vite.config.ts`, so the difference is smaller than between the standalone tools. Each cell shows `vp staged` with `staged-core`, then `vp staged` with `lint-staged` (`vite-plus@1.11.1`), then the speedup:

| Scenario | 1,000-file repository | 50,000-file repository |
| --- | ---: | ---: |
| No rule matches | **42 ms** / 64 ms (**1.5x**) | **50 ms** / 68 ms (**1.4x**) |
| 1 staged file | **54 ms** / 96 ms (**1.8x**) | **90 ms** / 166 ms (**1.9x**) |
| 10 partially staged files | **59 ms** / 108 ms (**1.8x**) | **127 ms** / 213 ms (**1.7x**) |
| 100 partially staged files | **67 ms** / 123 ms (**1.8x**) | **135 ms** / 264 ms (**2.0x**) |
| 10 partially staged files, edited by `sed` and merged | **67 ms** / 111 ms (**1.7x**) | **150 ms** / 231 ms (**1.5x**) |
| 10% of the files staged, rewritten by `sed` | **62 ms** / 109 ms (**1.8x**) | **325 ms** / 2,520 ms (**7.7x**) |

These numbers were measured like the ones above, on the same machine.

### Peak memory

The size of the repository makes no difference. Each number is the median peak of the runner's own process with 10 partially staged files. Git and the tasks run in processes of their own.

| Runner | Peak memory |
| --- | ---: |
| `staged` | **4.8 MiB** |
| `staged`, `.mjs` config with code | **4.8 MiB**, and 51 MiB for the Node.js process that reads the config |
| `lint-staged 17.7.0` | 70 MiB |
| `vp staged` with `staged-core` (proposed) | 84 MiB |
| `vp staged` with `lint-staged` | 82 MiB |

In Vite+, the engine makes no difference, because Node.js and the rest of Vite+ take most of the memory.

### Reproducing benchmarks

Run the built-in Rust overhead benchmark. It covers no matching rule, 1 staged file, and 10 partially staged files, in temporary repositories with 1,000 and 50,000 files:

```sh
cargo run --release --example vs_lint_staged -p staged-core
```

## Configuration

A config is a set of named rules. This one is `staged.toml`:

```toml
[lint]
files = ["*.{ts,tsx}", "!*.gen.ts"]
fix = "oxlint --fix"
check = "oxlint"

[format]
files = "*.{ts,tsx,json,md}"
fix = "oxfmt"
check = "oxfmt --check"

[types]
files = "*.{ts,tsx}"
check = "tsc --noEmit"
passFiles = false
inputs = ["src", "tsconfig.json", "pnpm-lock.yaml"]
```

| Option | Description |
| --- | --- |
| `files` | A glob or a list of globs, relative to the config's directory, or to `--cwd`. A glob only matches files outside that directory when it starts with `../`. A `!` at the start of an entry in a list excludes files. Required. |
| `fix` | A command that may change the matched files. |
| `check` | A command that only reads. A rule needs `fix`, `check`, or both. |
| `passFiles` | Whether the commands get the names of the matched files as arguments (default: `true`). |
| `inputs` | A glob or a list of globs for everything that decides the result of `check`. See [Skip rules that already passed](#skip-rules-that-already-passed). |

`fix` and `check` accept a command, or a list of commands that run one after another. Commands in a nested list run in parallel: `["a", ["b", "c"], "d"]`.

Top-level keys starting with `$` are reserved for `staged` metadata and future options (only `$schema` is currently supported). To match a root-level glob starting with `$`, prefix it with `./` or `[$]`.

### Order

Rules run in parallel, except where one changes what another one reads:

- Rules with `fix` that match the same file take turns, in the order of the config.
- A rule with `check` waits for every `fix` rule that matches one of its files or `inputs`. It therefore checks the content that you commit.

`staged` only knows the files that a `fix` rule matches. If a rule writes other files too, such as generated code, the checks of those files do not wait for it. Put the generator and the check into the `fix` list of one rule instead.

### Fix or check

A normal run uses the `fix` command of a rule, or `check` if the rule has no `fix`. With `--check`, it is the other way around, and the run fails if a tracked file or the index changes. A rule that has only `fix` still runs it. `staged` then undoes the change, except with `--no-revert` or without a backup. `--all`, `--diff`, and `--no-stash` turn the backup off, and `--stash` turns it on again. Give every rule a `check` command to be sure that nothing is written.

### Skip rules that already passed

A `check` with `inputs` is skipped when it already passed and nothing that decides its result has changed. A `fix` command runs every time, because it can change files that nobody listed. Only `--cache` skips it. The following parts decide the result:

- The content of the files that `inputs` match, and of the files that the rule matched
- The names of the matched files, unless `passFiles` is `false`
- The command and the program that it starts
- The last installation in `node_modules`, from the config's directory up to the repository root
- `PATH`, `NODE_ENV`, `NODE_OPTIONS`, `CI`, `RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`, `RUSTUP_TOOLCHAIN`, `VIRTUAL_ENV`, `PYTHONPATH`, `UV_PYTHON`, `GOFLAGS`, and `GOEXPERIMENT`
- Whether the run uses `--check`

List everything else that the command reads, such as its config and the lockfile. A file that you leave out can change without the rule running again. Entries in `inputs` are globs like in `files`, with these additions:

- An entry that matches a directory stands for everything in it. `packages/*/src` selects whole directories, and `!src/*` excludes everything in `src`.
- An entry without a slash matches a name in every directory below the config. `tsconfig.json` selects every file with that name, and `src` every directory. Write `./tsconfig.json` for one file and `src/` for one directory.
- An entry with a slash also selects files that Git ignores, such as `dist/**/*.d.ts`. An entry without a slash only looks into an ignored directory, a submodule, another repository, or behind a symbolic link when it matches the name of that directory, such as `dist`. Installed packages only count when the entry names `node_modules`.
- A name with brackets, such as `app/[slug]/page.tsx`, stands for itself and for what it means as a glob. An exception only has its meaning as a glob.
- `../` works at the start, also for a single file outside the repository.

The rule always runs when `staged` cannot tell what an entry selects, and `staged` prints the reason. This happens when an entry:

- Matches no file, or only files that an exception excludes
- Reaches into a submodule, another repository, or a symbolic link to a directory
- Has no slash, and a symbolic link leads to a directory whose files do not count themselves, for example because it is outside the config's directory or ignored. A link that Git ignores is treated like an ignored directory.
- Reaches more than 20,000 ignored files

The time to decide depends on how much there is to read. When `inputs` cover a whole `src` directory, a run that skips its rule takes 8 ms with 1,000 files and 100 ms with 50,000 files of 2 KB.

`staged` remembers a pass for 14 days, and only when the inputs did not change during the run. It never remembers a failure, a JavaScript task function, or a check in a `--check` run in which a tracked file changed. Another rule can change the inputs without saying so, for example when it generates code. `staged` therefore decides about a skip when all other rules are done.

Pass `--cache` to skip rules without `inputs` too, also `fix` commands. `staged` does not know what those rules read, so it skips them only when nothing in the repository has changed, including the branch and the Git configuration. When one rule has to run that is not a `check`, all rules without `inputs` run. The typical case is a retry after a `commit-msg` hook rejected the message. With a static config, such a retry takes [7 ms in a 1,000-file repository and 51 ms in a 50,000-file repository](#benchmarks), however long the rules take. Changes to ignored files, to files outside the repository, to other environment variables, and on the network go unnoticed, so these passes count for one day.

To run every rule, pass `--no-cache`. When a rule fails there, `staged` forgets all passes.

### Functions

In a JavaScript or TypeScript config, `fix` and `check` can also be functions. They get the matched files, whatever `passFiles` says, and return a command or a list of commands. Such a function should not change files, because `staged` does not add these changes to the commit. When it changes a file that has unstaged changes, the run fails. To run your own code, use a `{ title, task }` object:

```js
// staged.config.mjs
export default {
	lint: {
		files: '*.ts',
		fix: (files) => `oxlint --fix ${files.join(' ')}`,
	},
	locales: {
		files: 'locales/*.json',
		check: {
			title: 'Validate messages',
			async task(files) {
				// Runs in Node.js. Throw an error to fail.
			},
		},
	},
};
```

### Config files

Every staged file uses the closest config: the one in its directory, or in the first directory above that has one. The commands of a config run in the directory of that config.

`staged` only checks files in the directory where you run it, so `cd packages/app && staged` checks one package. `--cwd packages/app` does the same, and also runs the commands there. A pattern that starts with `../` can match files outside the directory of its config, also when another config is closer to them.

A new config counts before you run `git add` on it. A config that Git ignores only counts in the directory where you run `staged` and in the directories above it.

When neither the current directory nor a directory above it in the repository has any of the files below, `staged` looks above the repository. A submodule can use the config of the repository around it that way. On Linux and macOS, that config has to belong to you, to the owner of the repository, or to root.

Within each directory, `staged` checks these files in order:

1. `.stagedrc.json`, `staged.json`
2. `.stagedrc.toml`, `staged.toml`
3. `.stagedrc.yaml`, `.stagedrc.yml`, `staged.yaml`, `staged.yml`, `.stagedrc`
4. `.stagedrc.{mjs,mts,js,ts,cjs,cts}`, `staged.config.{mjs,mts,js,ts,cjs,cts}`
5. `.lintstagedrc`, `.lintstagedrc.{cjs,cts,js,json,mjs,mts,ts,yaml,yml}`
6. `lint-staged.config.{cjs,cts,js,mjs,mts,ts}`
7. `package.json`, `package.yaml`, `package.yml` (`staged` key first, then `lint-staged`)

JSON, YAML, TOML, and manifest configs do not need Node.js. A JavaScript or TypeScript config does not need it either when it is only data: one object with commands, lists, and named rules. An arrow function that always returns the same commands, such as `() => 'tsc --noEmit'`, counts as data too. Its commands do not get the names of the files. The file can export the object directly or through one constant. It can have comments, and types that are only a name:

```ts
import type { Configuration } from 'lint-staged';

const config: Configuration = {
	'*.{ts,tsx}': ['oxlint --fix', 'oxfmt', () => 'tsc --noEmit'],
	'*.md': 'oxfmt',
};

export default config;
```

For JavaScript and TypeScript configs with other code, such as an import, a spread, or a function that uses the names of the files, `staged` starts one Node.js process, which loads all the configs that it needs. A config that is not the closest one of any staged file can be one of them. If its text does not show all its patterns, for example because it imports them from a package, one of them could start with `../`. In the code of a config, `process.cwd()` starts as the directory where you run `staged`. The run waits until no code of a config runs any more. An error in that code fails the run, also after the config loaded.

A config with wrong values, such as an empty object, fails the run also when no staged file needs it. In a config with code, `staged` only finds them when it loads that config. `staged` skips a file that it cannot read as a config, prints a warning, and uses the next name in the list. `lint-staged` does the same. When no config in the closest directory works, the run fails.

### `lint-staged` configs

A rule whose value is a command, a list, or a function is a `lint-staged` rule: the key is the glob, not a name. It works in every config file, next to named rules, so you can convert a config one rule at a time.

```json
{
	"*.{ts,tsx}": ["oxlint --fix", "oxfmt"],
	"*.md": "oxfmt",
	"types": { "files": "*.{ts,tsx}", "check": "tsc --noEmit", "passFiles": false }
}
```

These rules do not say what they do, so `staged` looks at the command. When it has an option such as `--fix` or `--write`, a script name such as `lint:fix` or `format`, or a known formatter, the rule counts as `fix` for the [order](#order). Two such rules on the same file take turns, where `lint-staged` lets one overwrite the other. Every other rule runs in parallel, as in `lint-staged`, and can read a file before, while, or after a fixer changes it. With `--check`, the commands stay the same.

A `lint-staged` config is a file with one of the `lint-staged` names, or the `lint-staged` key of a manifest. When it is the only config that `staged` finds, its commands run where you run `staged`, and its globs are relative to that directory. `lint-staged` does the same. With several configs, each one runs in its own directory.

CI runs the end-to-end and integration tests of `lint-staged` 17.7.1 with `staged` in its place. [`fuzz/suite.py`](fuzz/suite.py) lists the tests that expect something else, and says why. The most important differences are:

- After `git add --intent-to-add`, `staged` leaves that file out and checks the others. `lint-staged` refuses to run.
- With `--all` or `--diff`, tasks also see files that only have unstaged changes. `staged` does not stage these files after a fix, also when a task runs `git add`. `lint-staged` stages them, with everything you changed.
- When a fix conflicts with unstaged changes under `--no-stash`, `staged` saves these changes as a patch. `lint-staged` writes conflict markers into the file.
- A JavaScript config with [code](#config-files) loads, and its functions run, after `staged` hides unstaged changes. `lint-staged` does both before.

### Glob matching

`staged-core` includes a zero-dependency `picomatch`-compatible glob engine supporting:

- Negated patterns (`!*.min.js`)
- Extglobs (`!(a|b)`, `?(...)`, `*(...)`, `+(...)`, `@(...)`)
- Brace and numeric/alpha ranges (`*.{ts,tsx}`, `file{1..5}.js`)
- Character classes and POSIX classes (`[a-z]`, `[!0-9]`, `[[:alpha:]]`, `[[:digit:]]`, `[[:space:]]`)
- Single-value brace normalization with warnings (for example, `*.{ts}` to `*.ts`)
- Basename matching when a pattern contains no `/`
- Dotfile matching

There are three differences:

- In `{**/*.js,*.ts}`, `**/*.js` also matches `a.js`, as it does without the braces. `picomatch` skips the files that are not in a directory.
- In `../!(dist)/*.js`, `!(dist)` does not match `..`. In `picomatch`, it does.
- `src/**/!(dist)/**` does not match a file with the name `src`. In `picomatch`, it does.

## Running in CI

Local Git hooks do not run on commits created with `--no-verify`, edits made in the GitHub web editor, automated dependency pull requests, or checkouts without hooks installed. You can enforce the `check` commands from the same `staged.json` or `staged.toml` config in pull request CI, after installing `staged` and your project tools:

```yaml
- uses: actions/checkout@v4
  with:
    # Git needs the base branch ref and enough history to find the merge base.
    # A full clone is the simplest way to guarantee both.
    fetch-depth: 0
- run: staged --check --diff-base --format github # with npm: npx staged-rs --check --diff-base --format github
```

`--diff-base` resolves the merge base against `GITHUB_BASE_REF`, `CI_MERGE_REQUEST_TARGET_BRANCH_NAME`, `origin/HEAD`, or a common `main` or `master` ref, then checks only files changed on the branch. `--check` prefers each rule's `check` command and fails if a task modifies tracked files. Because `--diff-base` disables backup and rollback by default, define a `check` command on every rule that runs in CI so a fix-only rule does not leave edits behind for later steps. `--format github` groups task logs and prints GitHub Actions annotations on failure.

### When it helps

- **One config for hooks and CI.** File globs, exclusions, and commands live in `staged.json` instead of a second copy in workflow YAML.
- **Large or older repositories.** If checking the whole repository fails on existing lint debt or takes minutes, `--diff-base` checks only files changed in the pull request. You avoid maintaining custom `git diff` and `xargs` scripts for spaces, deleted files, argument-length chunking, and nested configs.
- **Repositories with several languages or packages.** A pull request that edits only `docs/` runs only rules matching `docs/`. A pull request that touches several packages runs each package's closest config in parallel without manual path filters.

### When to run tools directly instead

- **Small, fast repositories.** If `biome check .` or `cargo clippy` checks the whole repository in a few seconds, run it directly.
- **Cross-file typechecks and test suites.** A changed-file list cannot tell whether an edit in one file broke a caller in another file. Run `tsc`, `cargo test`, and `pytest` across the project or with a build-graph tool instead.
- **Linter or config upgrades.** A pull request that edits a linter config or bumps a tool version can introduce findings in untouched files that a diff-scoped check does not inspect.

## CLI reference

### Subcommands

| Command | Description |
| --- | --- |
| `staged init` | Generate `staged.json` by migrating an existing static `lint-staged` config (inferring `fix`/`check` pairs) or detecting installed tools (`--dry-run`, `--force`, `--from-tools`, `--dir <PATH>`). |

### Flags

| Flag | Description |
| --- | --- |
| `-c, --config <PATH>` | Load an explicit JSON, YAML, TOML, JS, or TS config file. `-` reads a JSON object from stdin, up to the end of its last line. |
| `--cwd <DIR>` | Only check files in `<DIR>`, run all commands there, and make globs relative to it. |
| `--repo-root <DIR>` | Override Git repository root detection. |
| `-a, --all` | Run tasks on all Git-tracked files instead of only staged files (conflicts with `--diff` and `--diff-base`). Implies `--no-stash` and `--allow-empty`. See [the differences to `lint-staged`](#lint-staged-configs) for files with unstaged changes. |
| `--allow-empty` | Allow tasks to revert all staged changes without failing. |
| `--color` / `--no-color` | Force or disable ANSI colors in reporter and child task output. |
| `-p, --concurrent <N\|BOOL>` | Concurrency limit (positive integer, `true`, or `false` for serial). Alias: `--concurrency`. |
| `--no-concurrent` | Run one task at a time (same as `--concurrent=false`). |
| `--check` | Verify only: run `check` instead of `fix`, and fail if a file changes. See [Fix or check](#fix-or-check). |
| `--cache` / `--no-cache` | [Also skip rules without `inputs`](#skip-rules-that-already-passed) that already passed, or skip nothing (default: skip only rules with `inputs`). |
| `--clear-cache` | Delete this worktree's cached task results and exit. |
| `--dry-run` | Print matched files, task dependency order, and cache status without running tasks or modifying Git. Alias: `--explain`. |
| `--continue-on-error` | Run all tasks to completion before rolling back on failure. |
| `-d, --debug` | Print per-phase and per-command timing trace. |
| `--diff <RANGE>` | Run on files from `git diff <RANGE>` (for example `origin/main...HEAD`). Implies `--no-stash`. See [the differences to `lint-staged`](#lint-staged-configs) for files with unstaged changes. |
| `--diff-base [REF]` | Diff against a merge base (`<merge-base>..HEAD`) for CI/PR checks. Auto-detects `GITHUB_BASE_REF`, `CI_MERGE_REQUEST_TARGET_BRANCH_NAME`, `origin/HEAD`, or common default branches when `<REF>` is omitted. Implies `--no-stash`. |
| `--diff-filter <FILTER>` | Override `git diff --diff-filter=ACMR` in staged, `--diff`, or `--diff-base` mode. With `D`, tasks also get the names of deleted files. |
| `--only <RULE>` | Run only rules matching `<RULE>` (exact label or monorepo rule name; repeatable or comma-separated). |
| `--skip <RULE>` | Skip rules matching `<RULE>` (exact label or monorepo rule name; repeatable or comma-separated). |
| `--format <FORMAT>` | Output format: `text` (default, stderr with live TTY progress), `json` (single structured JSON report on stdout), or `github` (GitHub Actions `::group::` logs and `::error`/`::warning` annotations on stdout). |
| `--fail-on-changes` | Exit with code `1` if tasks modify tracked files. As in `lint-staged`, a change that a task stages itself does not count. |
| `--hide-partially-staged` / `--no-hide-partially-staged` | Hide unstaged hunks of partially staged files before running tasks (default: enabled). |
| `--hide-unstaged` | Hide all unstaged tracked changes before running tasks. |
| `--hide-all` | Hide all unstaged tracked changes and untracked files before running tasks. |
| `--stash` / `--no-stash` | Back up the original state and restore it on error (default: enabled, or disabled with `--all` and `--diff`). Without a backup, partially staged hunks are still hidden unless `--no-hide-partially-staged` is set. |
| `-q, --quiet` | Suppress progress output while keeping failures and `--verbose` output. |
| `-r, --relative` | Pass file paths relative to `--cwd` (or each monorepo config's directory) instead of absolute paths. |
| `--revert` / `--no-revert` | Roll back on error or conflict (default: enabled, or disabled under `--fail-on-changes` without `--check`). |
| `-v, --verbose` | Show task stdout and stderr even when tasks succeed. |
| `--max-arg-length <BYTES>` | Override command-line argument chunking threshold (default: 128 KiB Unix, 4 KiB Windows; pass `0` or `Infinity` to disable chunking). |

As in `lint-staged`, `--no-` in front of a flag turns it off again, and the last flag counts. `--all --no-all` is the same as neither. Global flags (`--format`, `--quiet`, `--no-quiet`, and `--cwd`) work either before or after `staged init`.

### Exit codes

| Code | Meaning |
| --- | --- |
| `0` | All matching tasks passed, no files were selected, or no tasks matched. |
| `1` | A task failed, `--check` or `--fail-on-changes` detected tracked edits, tasks left an empty commit without `--allow-empty`, a partial-staging merge conflicted, or config or Git setup failed. |
| `2` | Invalid CLI arguments, incompatible flag combinations (for example `--all` with `staged init`), empty `--only` or `--skip` selectors, or invalid `--diff-base` syntax. |
| `130` | Interrupted by `SIGINT`, `SIGTERM`, or `SIGHUP` (index and working tree restored when rollback is enabled; task changes stay on disk under `--no-revert` or without a backup, such as `--all` or `--diff`). |

### JSON output (`schemaVersion: 1`)

Pass `--format json` to emit one JSON document on stdout with empty stderr across every mode (`run`, `dry-run`, `init`, and `clear-cache`):

- **Common fields**: `schemaVersion` (`1`), `mode`, `status`, and `warnings` (on `run`, `dry-run`, `error`, `cancelled`, and when non-empty on `init`).
- **`run`**: includes `status` (`success`, `no_staged_files`, `no_matching_tasks`, `task_failed`, `failed_on_changes`, `empty_commit`, `merge_conflict`, or `cancelled`), `durationMs`, `selection` (`staged`, `all`, or `diff`), optional `diffBase`, `modifiedFiles`, `tasks` (each with `taskIndex`, `label`, `access`, `files`, `success`, `cancelled`, `cached`, `durationMs`, `spawnError`, and `commands` containing `command`, `exitCode`, `durationMs`, `truncated`, `stdout`, and `stderr`), optional `recovery`, optional `interruptedBackups`, and optional `error`.
- **`dry-run`**: includes `status` (`ok`), `selection`, optional `diffBase`, `repoRoot`, `files`, `impureConfig`, `impureConfigs`, `cacheUnavailable`, `warnings`, and `tasks` (each with `taskIndex`, `label`, `access`, `files`, `commands`, `waitsFor`, `cacheStatus`, and optional `cacheUnusableReason`).
- **`init`**: includes `status` (`ok`), `dryRun`, `path`, `source`, `config`, and optional `warnings`.
- **`clear-cache`**: includes `status` (`ok`) and `cleared`.
- **Errors and cancellation**: errors emit `status: "error"` (with `error`, `warnings`, and any captured `recovery` or `interruptedBackups`); cancelled `run` invocations always use the `run` shape (`status: "cancelled"`), and cancelled `dry-run` invocations emit `status: "cancelled"` with `warnings`.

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

let options = RunOptions::new(std::env::current_dir()?);

let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new())?;
```

To drive custom configs, such as JavaScript rules over N-API, implement [`CommandResolver`](crates/staged-core/src/resolver.rs) and [`EventSink`](crates/staged-core/src/events.rs). Pure resolvers (`is_pure_for() == true`) run before creating backups so zero-match commits exit with zero repository mutation. Impure resolvers run after unstaged changes are backed up and hidden.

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
- **Literal pathspecs**: Internal Git commands run with `GIT_LITERAL_PATHSPECS=1` and `core.quotepath=false`. Only `git check-ignore` does not support the first setting, so it gets paths that start with `./`. Therefore filenames with brackets (`src/routes/[id]/page.tsx`), spaces, or non-ASCII characters work reliably.
- **Process-tree cancellation**: `SIGINT`, `SIGTERM`, and `SIGHUP` terminate the entire process group of each command and of Node.js (Unix `setpgid`/`killpg`) or the Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) before rolling back.
- **Crash recovery**: If the process is killed with `SIGKILL`, the next run puts the hidden edits back. It leaves files alone that changed since, and prints where the backup is. The backup commit at `refs/staged-backup/<id>` also works with `git stash apply --index`.

</details>

See [`docs/architecture.md`](docs/architecture.md) for a full walkthrough of the Git state machine, batched 3-way merge, scheduler, and concurrency model.

## Workspace layout

```text
staged-rs/
├── crates/
│   ├── staged-core/     # Embeddable library (zero external deps, zero C deps)
│   └── staged-cli/      # Standalone `staged` CLI binary
├── docs/
│   └── architecture.md  # State machine, merge, and concurrency design
├── npm/                 # Packages for npm: a launcher, and a binary for each system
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

[`fuzz/`](fuzz/README.md) compares `staged` with `lint-staged` and `picomatch` on random repositories and globs.

## Stability, MSRV, and security

- **MSRV**: Rust `1.89` (Edition 2024), checked in CI on Linux and Windows. Raising the MSRV is a minor version bump.
- **Independent crate versions**: `staged-core` and `staged-cli` (and the `staged-rs` npm package, which tracks `staged-cli`) are versioned independently so CLI-only changes do not churn `staged-core` embedders.
- **SemVer**: Public enums, error types, and event payloads in `staged-core` are marked `#[non_exhaustive]`. Anything under `staged_core::__private` is workspace-internal and excluded from SemVer guarantees.
- **Security**: See [SECURITY.md](SECURITY.md) for vulnerability reporting and trust boundaries.

## License

Licensed under the [MIT License](LICENSE).
