# Changelog

## [0.3.0](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.2.0...staged-core-v0.3.0) (2026-12-22)


### ⚠ BREAKING CHANGES

* **core:** RunOptions and ApplyOptions have a new field, `fail_on_staged_changes`, and `snapshot_pre_task_worktree` takes whether to record the index.
* `--serialize-overlapping` is gone. In staged-core, `RunOptions::cache` is a `CacheMode`, `ResolvedTask` has `access` and `inputs`, `StaticRule` has `label` and `files` instead of `pattern`, and
* TaskResult has a new public field, `cached`.
* **core:** inspect_repo_locked takes `include_untracked`, and
* rules that match the same file now run in parallel. Put commands that write the same files in one rule's array, or set `serialize_overlapping`. RunOptions gains a public field.

### Features

* add lint-staged 17 and vp staged option parity (--diff, --relative, --continue-on-error, --hide-*, --quiet, --debug) ([9f27604](https://github.com/afonsojramos/staged-rs/commit/9f27604a1cdebbec9d8457167064f9e73d5081b3))
* add named rules that say what they fix, check, and read ([9f008fd](https://github.com/afonsojramos/staged-rs/commit/9f008fd359214020f6759ae922e1e00f3b0d9eec))
* add YAML configs, nearest-config monorepo resolution, and node_modules/.bin lookup ([a61eeac](https://github.com/afonsojramos/staged-rs/commit/a61eeac9a8034e66a66c04d9ac59ff17bc9017ab))
* **core:** add --hide-all, POSIX globs, and cross-platform merge/Windows hardening ([6d009ca](https://github.com/afonsojramos/staged-rs/commit/6d009ca7e200823615f9a9dc91c669cf20ad8f6c))
* **core:** add parallel steps, callback steps, and command titles ([68df02e](https://github.com/afonsojramos/staged-rs/commit/68df02ecbfe7124c5a8f212de32f567ce2ce3ffe))
* **core:** close lint-staged 17 parity gaps (--no-stash hiding/staging, empty commits, skipped events, --diff-filter, --all) ([40978d8](https://github.com/afonsojramos/staged-rs/commit/40978d88cff50cd03c83f544b27e5377080425d6))
* **core:** expose glob matching and report spawn failures ([83af45e](https://github.com/afonsojramos/staged-rs/commit/83af45eb257de5615a92f2e76417f259121c1dcf))
* **core:** mark Event non_exhaustive so new events do not break hosts ([c51a542](https://github.com/afonsojramos/staged-rs/commit/c51a54237ce13fc30d457f90db73ac6f5e85fbe1))
* scaffold staged-core library, staged-cli, and Git torture tests ([191387e](https://github.com/afonsojramos/staged-rs/commit/191387e6d62b655b784c30356e9412a3f3229078))
* skip rules that already passed with --cache ([ef68f04](https://github.com/afonsojramos/staged-rs/commit/ef68f04b80c6c9226ef163db187ec1ec7f00c80b))


### Bug Fixes

* address parity review findings (JS worker IPC/cancel/CJS/cwd, index-mode symlink filter, --all/--diff/patch/color hardening) ([b05e4a9](https://github.com/afonsojramos/staged-rs/commit/b05e4a976b777d564a8afb89033ed44a161961c8))
* address re-check findings (Windows canonical paths, sub-package JS purity, package.json key order) ([67cbfca](https://github.com/afonsojramos/staged-rs/commit/67cbfcaadbc16568941faa0caa0a56fcc8300832))
* **core:** check links and exceptions in inputs exactly ([1637270](https://github.com/afonsojramos/staged-rs/commit/1637270e02b0bea2455c03eb8324efba4dc6c4de))
* **core:** compare task changes against a pre-task diff ([2bf4359](https://github.com/afonsojramos/staged-rs/commit/2bf43592a12550bba1b97f7adc0a46aaed538796))
* **core:** find --fix after a path in a function's command ([aad1c76](https://github.com/afonsojramos/staged-rs/commit/aad1c761d91f0d5739ff7d179378a07fe509a763))
* **core:** finish deleting the directory of a killed run ([6ee418f](https://github.com/afonsojramos/staged-rs/commit/6ee418f2f2c5c866afe8b2d5e353ce9d2104bc28))
* **core:** harden targeted rollback, intent-to-add, exec bits, lock recovery, and panic safety ([1752fc1](https://github.com/afonsojramos/staged-rs/commit/1752fc1121a8be5174348bb43c4548bc56e9d6ac))
* **core:** keep a hidden file that is saved before the tasks start ([2fe5160](https://github.com/afonsojramos/staged-rs/commit/2fe51603c6d2ccde89cb6022406e63da9880e318))
* **core:** keep task changes to hidden files in git commit &lt;paths&gt; ([1ea1ef4](https://github.com/afonsojramos/staged-rs/commit/1ea1ef44f4919f78da09f32fdb5915587bb734e9))
* **core:** keep the content of files after git add -N ([d9c43a2](https://github.com/afonsojramos/staged-rs/commit/d9c43a2daca01278c397c639edcdfdc846037d07))
* **core:** keep unstaged edits outside a sparse checkout ([28d523f](https://github.com/afonsojramos/staged-rs/commit/28d523f940dd803249eded96431f680706cc590e))
* **core:** make backups and the run lock safe under concurrency ([04a623b](https://github.com/afonsojramos/staged-rs/commit/04a623bc0268c11a1b089972f752f1278fc64458))
* **core:** match /** and braces like lint-staged ([b2fcc73](https://github.com/afonsojramos/staged-rs/commit/b2fcc73d2951b58cf54ee6521f5a90652574d981))
* **core:** match lint-staged for --only commits and merges ([a10816a](https://github.com/afonsojramos/staged-rs/commit/a10816a2760b744e5760645569d94ff8c503f2a2))
* **core:** merge the executable bit with unstaged edits ([926ff08](https://github.com/afonsojramos/staged-rs/commit/926ff08c6d3e200dcc21b2059a8fe2ef6d9c2872))
* **core:** never skip a check on a guess ([80ab4b3](https://github.com/afonsojramos/staged-rs/commit/80ab4b32f4fbae39a8bf46d4af97a215d6799bb6))
* **core:** notice changes that a task stages itself ([e18ffd3](https://github.com/afonsojramos/staged-rs/commit/e18ffd3be34769c06e8a0a9cde4a6ea71720abf6))
* **core:** put hidden edits back after a killed run ([63746a8](https://github.com/afonsojramos/staged-rs/commit/63746a8e78d55f1f50ff093badb56c3f36352ef2))
* **core:** read each pair of brackets in inputs on its own ([394d26f](https://github.com/afonsojramos/staged-rs/commit/394d26ff85e2636caf6e07ebb3d4fc093706af1c))
* **core:** reject globs that stand for too many patterns ([dca840e](https://github.com/afonsojramos/staged-rs/commit/dca840e4382c6e7cfa6961fd0bfb3d54b361d9a2))
* **core:** restore files with long paths after a killed run ([604b66e](https://github.com/afonsojramos/staged-rs/commit/604b66e871b0f3b31f77a097b1bd685d589e6d90))
* **core:** stage and compare what tasks staged more exactly ([ada269f](https://github.com/afonsojramos/staged-rs/commit/ada269fa41a7a8552eb37df6a660f2dc261e7758))
* **core:** stage every task change and keep hiding during merges ([22bdbea](https://github.com/afonsojramos/staged-rs/commit/22bdbeab8f718e417c074029bba7ce26a4b4e706))
* keep signals and the run lock safe in hook contexts ([bdf5b04](https://github.com/afonsojramos/staged-rs/commit/bdf5b04cc65c50973c3280a6e25da8495cb44084))
* parse commands like lint-staged and harden parallel steps ([f41180e](https://github.com/afonsojramos/staged-rs/commit/f41180e69a65db2a6418430320d9cedf0fed9063))
* resolve Windows Job Object FFI scope and macOS/Windows test paths ([1557f65](https://github.com/afonsojramos/staged-rs/commit/1557f65cadc3d62c11564f8f6f232bd13d02069a))
* run overlapping rules in parallel by default ([d2b63a1](https://github.com/afonsojramos/staged-rs/commit/d2b63a163887eb14c452fc926ee4639cc7a2e18c))
* stop writing a discarded Git index and unsafe recovery hints ([2bb09d2](https://github.com/afonsojramos/staged-rs/commit/2bb09d2fe59409b18edfec860747ad5f55498172))


### Performance Improvements

* **core:** batch and parallelize partial-file 3-way merges ([a660c3c](https://github.com/afonsojramos/staged-rs/commit/a660c3cfa99c2cf53ab73006c5d8ba5c18961cd7))
* **core:** halve runner overhead and stage many files fast ([2dbf343](https://github.com/afonsojramos/staged-rs/commit/2dbf3436af111632044e515dee8b1b4caa566be9))
* **core:** merge from a copy of the original index ([c028a21](https://github.com/afonsojramos/staged-rs/commit/c028a217402251be0e6ec5b7e91d5c1020e31f06))

## [0.2.0](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.1.0...staged-core-v0.2.0) (2026-12-22)


### ⚠ BREAKING CHANGES

* Rules that match the same file now run in parallel, as in lint-staged. Rules that look like fixers, such as `eslint --fix`, still take turns. Put commands that have to run in order into the list of one rule.
* In a glob with a slash, no part matches by file name only, as in lint-staged. `{*.ts,docs/*.md}` matches `*.ts` only at the top level. Write `{**/*.ts,docs/*.md}` for every directory.
* `StaticRule` has `label` and `files` instead of `pattern`, and the new fields `access` and `inputs`. `StaticRule::new` and `StaticRule::with_steps` still make a lint-staged rule from a glob.
* `ResolvedTask` has the new fields `access` and `inputs`. `ResolvedTask::new` sets them for a lint-staged rule.
* `ResolveContext::matching_files` takes `&FilePatterns` instead of `&str`. Use `FilePatterns::glob` for one glob.
* `RunOptions` has the new fields `cache` and `fail_on_staged_changes`, `ApplyOptions` has `fail_on_staged_changes`, and `TaskResult` has `cached`.
* `ResolveError` has the new variant `InvalidInput`, and `GlobError` has `TooManyAlternatives`.
* `inspect_repo_locked` takes `include_untracked`, and `RepoSnapshot::untracked_files` is empty unless it is set.
* `GitSession::snapshot_pre_task_worktree` takes `record_index`.

### Features

* add named rules that say what they fix, check, and read ([9f008fd](https://github.com/afonsojramos/staged-rs/commit/9f008fd359214020f6759ae922e1e00f3b0d9eec))
* skip rules that already passed with --cache ([ef68f04](https://github.com/afonsojramos/staged-rs/commit/ef68f04b80c6c9226ef163db187ec1ec7f00c80b))


### Bug Fixes

* **core:** check links and exceptions in inputs exactly ([1637270](https://github.com/afonsojramos/staged-rs/commit/1637270e02b0bea2455c03eb8324efba4dc6c4de))
* **core:** find --fix after a path in a function's command ([aad1c76](https://github.com/afonsojramos/staged-rs/commit/aad1c761d91f0d5739ff7d179378a07fe509a763))
* **core:** finish deleting the directory of a killed run ([6ee418f](https://github.com/afonsojramos/staged-rs/commit/6ee418f2f2c5c866afe8b2d5e353ce9d2104bc28))
* **core:** keep a hidden file that is saved before the tasks start ([2fe5160](https://github.com/afonsojramos/staged-rs/commit/2fe51603c6d2ccde89cb6022406e63da9880e318))
* **core:** keep task changes to hidden files in git commit &lt;paths&gt; ([1ea1ef4](https://github.com/afonsojramos/staged-rs/commit/1ea1ef44f4919f78da09f32fdb5915587bb734e9))
* **core:** keep the content of files after git add -N ([d9c43a2](https://github.com/afonsojramos/staged-rs/commit/d9c43a2daca01278c397c639edcdfdc846037d07))
* **core:** keep unstaged edits outside a sparse checkout ([28d523f](https://github.com/afonsojramos/staged-rs/commit/28d523f940dd803249eded96431f680706cc590e))
* **core:** match /** and braces like lint-staged ([b2fcc73](https://github.com/afonsojramos/staged-rs/commit/b2fcc73d2951b58cf54ee6521f5a90652574d981))
* **core:** merge the executable bit with unstaged edits ([926ff08](https://github.com/afonsojramos/staged-rs/commit/926ff08c6d3e200dcc21b2059a8fe2ef6d9c2872))
* **core:** never skip a check on a guess ([80ab4b3](https://github.com/afonsojramos/staged-rs/commit/80ab4b32f4fbae39a8bf46d4af97a215d6799bb6))
* **core:** notice changes that a task stages itself ([e18ffd3](https://github.com/afonsojramos/staged-rs/commit/e18ffd3be34769c06e8a0a9cde4a6ea71720abf6))
* **core:** put hidden edits back after a killed run ([63746a8](https://github.com/afonsojramos/staged-rs/commit/63746a8e78d55f1f50ff093badb56c3f36352ef2))
* **core:** read each pair of brackets in inputs on its own ([394d26f](https://github.com/afonsojramos/staged-rs/commit/394d26ff85e2636caf6e07ebb3d4fc093706af1c))
* **core:** reject globs that stand for too many patterns ([dca840e](https://github.com/afonsojramos/staged-rs/commit/dca840e4382c6e7cfa6961fd0bfb3d54b361d9a2))
* **core:** restore files with long paths after a killed run ([604b66e](https://github.com/afonsojramos/staged-rs/commit/604b66e871b0f3b31f77a097b1bd685d589e6d90))
* **core:** stage and compare what tasks staged more exactly ([ada269f](https://github.com/afonsojramos/staged-rs/commit/ada269fa41a7a8552eb37df6a660f2dc261e7758))
* run overlapping rules in parallel by default ([d2b63a1](https://github.com/afonsojramos/staged-rs/commit/d2b63a163887eb14c452fc926ee4639cc7a2e18c))


### Performance Improvements

* **core:** halve runner overhead and stage many files fast ([2dbf343](https://github.com/afonsojramos/staged-rs/commit/2dbf3436af111632044e515dee8b1b4caa566be9))
* **core:** merge from a copy of the original index ([c028a21](https://github.com/afonsojramos/staged-rs/commit/c028a217402251be0e6ec5b7e91d5c1020e31f06))
