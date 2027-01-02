# staged-cli (`staged`)

Fast native CLI for running linters, formatters, and custom checks on Git staged files, compatible with `lint-staged` 17 configurations.

## Installation

Install a binary for Linux, macOS, or Windows with npm, pnpm, Yarn, or Bun:

```sh
npm install --save-dev staged-rs
```

Install the same binary with [mise](https://mise.jdx.dev):

```sh
mise use 'github:afonsojramos/staged-rs[version_prefix=staged-cli-v]'
```

Install with Cargo:

```sh
cargo install staged-cli
```

Build from the workspace root:

```sh
cargo build --release -p staged-cli
```

Install into `~/.cargo/bin`:

```sh
cargo install --path crates/staged-cli
```

## Configuration

`staged` auto-discovers the closest configuration file for every staged file, walking up to the Git repository root:

- **Static formats (read without Node.js)**: `.stagedrc.{json,toml,yaml,yml}`, `staged.{json,toml,yaml,yml}`, `.stagedrc`, `.lintstagedrc.{json,yaml,yml}`, `.lintstagedrc`, `package.json`, `package.yaml`, `package.yml`.
- **Dynamic formats (read with Node.js only when the config has code, such as an import or a function that uses the names of the files)**: `.stagedrc.{mjs,mts,js,ts,cjs,cts}`, `staged.config.*`, `.lintstagedrc.{mjs,mts,js,ts,cjs,cts}`, `lint-staged.config.*`.

Pass `-c, --config <PATH>` to load one explicit config file instead of auto-discovering, or run `staged init` to migrate an existing static `lint-staged` config or generate `staged.json` from detected tools.

For PR CI runs, combine `--check --diff-base` with `--format github` or `--format json`, and filter rules with `--only` or `--skip`.

### Example configs

Named rules in `staged.toml`:

```toml
[format]
files = "*.rs"
fix = "rustfmt"

[clippy]
files = "*.rs"
check = "cargo clippy --workspace -- -D warnings"
passFiles = false
inputs = ["*.rs", "Cargo.toml", "Cargo.lock"]
```

`lint-staged` rules in `.lintstagedrc.json`:

```json
{
	"*.{ts,tsx}": ["oxlint --fix", "oxfmt"],
	"*.{json,md}": "oxfmt"
}
```

Both in a JavaScript config, `staged.config.mjs`:

```js
export default {
	lint: { files: '*.ts', fix: (files) => `oxlint --fix ${files.join(' ')}`, check: 'oxlint' },
	'*.md': 'oxfmt',
};
```

See the [staged-rs README](https://github.com/afonsojramos/staged-rs#configuration) for every option.

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | All matching tasks passed, no files were selected, or no tasks matched. |
| `1` | A task failed, `--check` or `--fail-on-changes` detected tracked edits, tasks left an empty commit without `--allow-empty`, a partial-staging merge conflicted, or config or Git setup failed. |
| `2` | Invalid CLI flags, incompatible flag combinations (for example `--all` with `staged init`), empty `--only` or `--skip` filters, or invalid `--diff-base` syntax. |
| `130` | Interrupted by `SIGINT`, `SIGTERM`, or `SIGHUP` (index and working tree restored when rollback is enabled; task changes stay on disk under `--no-revert` or without a backup, such as `--all` or `--diff`). |

Run `staged --help` or see the [CLI reference](https://github.com/afonsojramos/staged-rs#cli-reference) for the complete flag and JSON output reference.

## License

Licensed under the [MIT License](https://github.com/afonsojramos/staged-rs/blob/main/LICENSE).
