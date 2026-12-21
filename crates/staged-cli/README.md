# staged-cli (`staged`)

Fast native CLI for running linters, formatters, and custom checks on Git staged files, compatible with `lint-staged` 17 configurations.

## Installation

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

- **Static formats (zero Node.js startup)**: `.stagedrc.{json,toml,yaml,yml}`, `staged.{json,toml,yaml,yml}`, `.stagedrc`, `.lintstagedrc.{json,yaml,yml}`, `.lintstagedrc`, `package.json`, `package.yaml`, `package.yml`.
- **Dynamic formats (on-demand Node.js worker)**: `.stagedrc.{mjs,mts,js,ts,cjs,cts}`, `staged.config.*`, `.lintstagedrc.{mjs,mts,js,ts,cjs,cts}`, `lint-staged.config.*`.

Pass `-c, --config <PATH>` to load one explicit config file instead of auto-discovering.

### Example configs

JSON (`.stagedrc.json` or `.lintstagedrc.json`):

```json
{
	"*.{ts,tsx}": ["oxlint --fix", "oxfmt"],
	"*.{json,md}": "oxfmt"
}
```

TOML (`.stagedrc.toml`):

```toml
"*.rs" = ["cargo fmt --"]
"*.toml" = "taplo fmt"
```

JavaScript (`lint-staged.config.mjs`):

```js
export default {
	'*.ts': (files) => `oxlint --fix ${files.join(' ')}`,
	'*.md': ['oxfmt', { title: 'Check links', task: async (files) => {} }],
};
```

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | All matching tasks passed, no files were staged, or no tasks matched. |
| `1` | A task failed, `--fail-on-changes` detected tracked edits, tasks left an empty commit without `--allow-empty`, a partial-staging merge conflicted, or config/Git setup failed. |
| `130` | Interrupted by `SIGINT`, `SIGTERM`, or `SIGHUP` (index and working tree restored). |

Run `staged --help` or see the root [README](../../README.md#cli-reference) for the complete flag reference.

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE).
