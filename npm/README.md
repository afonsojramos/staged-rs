# staged-rs

`staged` runs linters, formatters, and other tasks on the files that you staged in Git. It is a fast, native alternative to `lint-staged`, and it reads your `lint-staged` 17 config as it is.

## Install

```sh
npm install --save-dev staged-rs
```

The binaries are for Linux, macOS, and Windows, on x64 and arm64. The package has no install script and requires Node.js 20 or later (dynamic TypeScript configs with runtime code require Node.js 22.6 or later; data-only `.ts` configs run without Node.js). On Linux distributions with glibc older than 2.28 or without an FHS dynamic linker (such as NixOS without `nix-ld`), install the static musl binary with `npm install --save-dev --libc=musl staged-rs` (or `npm_config_libc=musl pnpm add -D staged-rs`). On other systems, use `cargo install staged-cli`.

## Use

Generate `staged.json` from an existing `lint-staged` config or detected project tools:

```sh
npx staged-rs init
```

Or create `staged.json` directly (editor schema is bundled at `node_modules/staged-rs/schema.json`):

```json
{
	"$schema": "./node_modules/staged-rs/schema.json",
	"lint": { "files": "*.{ts,tsx}", "fix": "oxlint --fix", "check": "oxlint" },
	"format": { "files": "*.{ts,tsx,json,md}", "fix": "oxfmt", "check": "oxfmt --check" }
}
```

Run it on your staged files:

```sh
npx staged-rs
```

To run it before every commit, add this line to your `pre-commit` hook (for example `.husky/pre-commit`):

```sh
node_modules/.bin/staged
```

To run the `check` side of the same rules on pull requests in CI (with `fetch-depth: 0` so Git can compute the merge base):

```sh
npx staged-rs --check --diff-base --format github
```

Rules that define only a `fix` command still run it with a warning under `--check`. See [Running in CI](https://github.com/afonsojramos/staged-rs#running-in-ci) for details.

With Yarn Plug'n'Play, write `yarn staged` instead.

Do not write `npx staged`. Without an installed `staged-rs`, that downloads a different package.

The [documentation](https://github.com/afonsojramos/staged-rs#readme) describes the configs, the options, CI usage, and the benchmarks.

## License

Licensed under the [MIT License](https://github.com/afonsojramos/staged-rs/blob/main/LICENSE).
