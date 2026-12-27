# staged-rs

`staged` runs linters, formatters, and other tasks on the files that you staged in Git. It is a fast, native alternative to `lint-staged`, and it reads your `lint-staged` 17 config as it is.

## Install

```sh
npm install --save-dev staged-rs
```

The binaries are for Linux, macOS, and Windows, on x64 and arm64. The package has no install script and requires Node.js 20 or later (dynamic TypeScript configs with runtime code require Node.js 22.6 or later; data-only `.ts` configs run without Node.js). On other systems, use `cargo install staged-cli`.

## Use

If you have no `lint-staged` config, create `staged.json`:

```json
{
	"format": { "files": "*.{ts,tsx,json,md}", "fix": "oxfmt", "check": "oxfmt --check" },
	"lint": { "files": "*.{ts,tsx}", "fix": "oxlint --fix", "check": "oxlint" }
}
```

Run it on the files that you staged:

```sh
npx staged-rs
```

To run it before every commit, add this line to your `pre-commit` hook, for example `.husky/pre-commit`:

```sh
node_modules/.bin/staged
```

With Yarn Plug'n'Play, write `yarn staged` instead.

Do not write `npx staged`. Without an installed `staged-rs`, that downloads a package of somebody else.

The [documentation](https://github.com/afonsojramos/staged-rs#readme) describes the configs, the options, and the benchmarks.

## License

Licensed under the [MIT License](https://github.com/afonsojramos/staged-rs/blob/main/LICENSE).
