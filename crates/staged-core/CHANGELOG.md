# Changelog

## [0.6.0](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.5.0...staged-core-v0.6.0) (2026-12-29)


### ⚠ BREAKING CHANGES

* add init, --diff-base, output formats, rule filters, Windows NtResumeProcess, and pre-1.0 core API ([#42](https://github.com/afonsojramos/staged-rs/issues/42))
* **core:** RunOptions::task_env now stores Option<OsString> values, CommandResolver::started accepts &CancelToken, and RunStatus and RollbackReason are #[non_exhaustive].
* **core:** ProcessTree::child() is removed in favor of take_stdin(), take_stdout(), take_stderr(), and id(); RecoveryInfo replaces flat backup fields with backup: Option<PreservedBackup>; InterruptedBackup::backup_ref is now Option<BackupRef>; staged_core::plan() takes &CancelToken; CacheStatus is no longer Copy and adds Unusable(String).
* **core:** RunOptions now uses typed FileSelection, BackupMode, HideMode, and ChangePolicy enums with RunOptions::new() and builder methods, TaskCallback::run and ResolveContext::new accept CancelToken, Event::InterruptedRunFound carries InterruptedBackup, and Git/GitSession are crate-internal.
* **core:** `RunOutcome`, `TaskResult`, `CommandOutput`, `StagedFile`, `ResolveContext`, `ResolveError`, and `GlobError` are `#[non_exhaustive]`. A pattern for them needs `..` or a wildcard arm. To build a `ResolveContext`, `StagedFile`, or `RunOutcome`, call `new`.
* **core:** `RunOptions::verbose`, `RollbackReason::EmptyCommit`, `ResolveContext::matcher`, `GlobMatcher`, and `GlobPattern` are gone. Match files with `FilePatterns`, as the rules do. A pattern only reaches files outside the directory when it starts with `../`.
* **core:** the modules of `staged-core` are private. Import `ProcessTree` and all other types from the root of the crate. `GitSession`, `ApplyOptions`, `ApplyOutcome`, `RepoSnapshot`, `RepoLock`, `Git`, `ExecOutcome`, the functions that inspect or resolve a repository, and the constants for file and ref names are gone. Call `run` instead.
* **cli:** `staged_core::glob::fix_incorrect_braces` is gone. Only the CLI repairs globs such as `*.{ts}`.
* **core:** RunOptions and ApplyOptions have a new field, `fail_on_staged_changes`, and `snapshot_pre_task_worktree` takes whether to record the index.
* `--serialize-overlapping` is gone. In staged-core, `RunOptions::cache` is a `CacheMode`, `ResolvedTask` has `access` and `inputs`, `StaticRule` has `label` and `files` instead of `pattern`, and
* TaskResult has a new public field, `cached`.
* **core:** inspect_repo_locked takes `include_untracked`, and
* rules that match the same file now run in parallel. Put commands that write the same files in one rule's array, or set `serialize_overlapping`. RunOptions gains a public field.

### Features

* add init, --diff-base, output formats, rule filters, Windows NtResumeProcess, and pre-1.0 core API ([#42](https://github.com/afonsojramos/staged-rs/issues/42)) ([b995327](https://github.com/afonsojramos/staged-rs/commit/b995327b7e951099a3cce3a76fe1154fd99271e8))
* add lint-staged 17 and vp staged option parity (--diff, --relative, --continue-on-error, --hide-*, --quiet, --debug) ([9f27604](https://github.com/afonsojramos/staged-rs/commit/9f27604a1cdebbec9d8457167064f9e73d5081b3))
* add named rules that say what they fix, check, and read ([9f008fd](https://github.com/afonsojramos/staged-rs/commit/9f008fd359214020f6759ae922e1e00f3b0d9eec))
* add YAML configs, nearest-config monorepo resolution, and node_modules/.bin lookup ([a61eeac](https://github.com/afonsojramos/staged-rs/commit/a61eeac9a8034e66a66c04d9ac59ff17bc9017ab))
* **cli:** add colored buffered reporter, JSON schema, --dry-run, and --clear-cache ([#33](https://github.com/afonsojramos/staged-rs/issues/33)) ([b504471](https://github.com/afonsojramos/staged-rs/commit/b50447167cc73f4121b9287e0284b673516b8bcc))
* **core:** add --hide-all, POSIX globs, and cross-platform merge/Windows hardening ([6d009ca](https://github.com/afonsojramos/staged-rs/commit/6d009ca7e200823615f9a9dc91c669cf20ad8f6c))
* **core:** add parallel steps, callback steps, and command titles ([68df02e](https://github.com/afonsojramos/staged-rs/commit/68df02ecbfe7124c5a8f212de32f567ce2ce3ffe))
* **core:** close lint-staged 17 parity gaps (--no-stash hiding/staging, empty commits, skipped events, --diff-filter, --all) ([40978d8](https://github.com/afonsojramos/staged-rs/commit/40978d88cff50cd03c83f544b27e5377080425d6))
* **core:** expose glob matching and report spawn failures ([83af45e](https://github.com/afonsojramos/staged-rs/commit/83af45eb257de5615a92f2e76417f259121c1dcf))
* **core:** let embedders test their resolver without a repository ([8d30d9a](https://github.com/afonsojramos/staged-rs/commit/8d30d9a0da9479feeb98de6b6f0bc546bf2eb10d))
* **core:** mark Event non_exhaustive so new events do not break hosts ([c51a542](https://github.com/afonsojramos/staged-rs/commit/c51a54237ce13fc30d457f90db73ac6f5e85fbe1))
* scaffold staged-core library, staged-cli, and Git torture tests ([191387e](https://github.com/afonsojramos/staged-rs/commit/191387e6d62b655b784c30356e9412a3f3229078))
* skip rules that already passed with --cache ([ef68f04](https://github.com/afonsojramos/staged-rs/commit/ef68f04b80c6c9226ef163db187ec1ec7f00c80b))


### Bug Fixes

* add the license to the crates ([07d9efa](https://github.com/afonsojramos/staged-rs/commit/07d9efa43c86ee47696217cdd3d4a8d0f5babbd4))
* address parity review findings (JS worker IPC/cancel/CJS/cwd, index-mode symlink filter, --all/--diff/patch/color hardening) ([b05e4a9](https://github.com/afonsojramos/staged-rs/commit/b05e4a976b777d564a8afb89033ed44a161961c8))
* address re-check findings (Windows canonical paths, sub-package JS purity, package.json key order) ([67cbfca](https://github.com/afonsojramos/staged-rs/commit/67cbfcaadbc16568941faa0caa0a56fcc8300832))
* **cli:** find and apply configs like lint-staged ([37e4655](https://github.com/afonsojramos/staged-rs/commit/37e465589e287d284e79f041bb51b74958e8994b))
* **core:** check links and exceptions in inputs exactly ([1637270](https://github.com/afonsojramos/staged-rs/commit/1637270e02b0bea2455c03eb8324efba4dc6c4de))
* **core:** compare task changes against a pre-task diff ([2bf4359](https://github.com/afonsojramos/staged-rs/commit/2bf43592a12550bba1b97f7adc0a46aaed538796))
* **core:** do not match parent directories with wildcards ([afd9f41](https://github.com/afonsojramos/staged-rs/commit/afd9f41023c68a1812e2b61fc97fe321a4148ee9))
* **core:** end code of a resolver before undoing changes ([4b9b7c0](https://github.com/afonsojramos/staged-rs/commit/4b9b7c066312838b67b77bfd5b4b4eb828adca6d))
* **core:** find --fix after a path in a function's command ([aad1c76](https://github.com/afonsojramos/staged-rs/commit/aad1c761d91f0d5739ff7d179378a07fe509a763))
* **core:** finish a run despite Ctrl+C ([3f74e54](https://github.com/afonsojramos/staged-rs/commit/3f74e548242334ff5fe58da89fba7c30eb00a02a))
* **core:** finish deleting the directory of a killed run ([6ee418f](https://github.com/afonsojramos/staged-rs/commit/6ee418f2f2c5c866afe8b2d5e353ce9d2104bc28))
* **core:** give tasks the deleted files that --diff-filter asks for ([a404698](https://github.com/afonsojramos/staged-rs/commit/a404698588b58d9c833df2a1f6d93a59dcafb15a))
* **core:** harden pipe-thread cleanup and add concurrent DAG fuzzer ([#38](https://github.com/afonsojramos/staged-rs/issues/38)) ([ab7f9d9](https://github.com/afonsojramos/staged-rs/commit/ab7f9d9dc875db7c2021b8d832dde0871d4c8a69))
* **core:** harden process-tree cleanup, Windows shield, and UTF-8 handling ([#32](https://github.com/afonsojramos/staged-rs/issues/32)) ([bc378b0](https://github.com/afonsojramos/staged-rs/commit/bc378b058b9b315f7774a3167e0c6d98e35522aa))
* **core:** harden targeted rollback, intent-to-add, exec bits, lock recovery, and panic safety ([1752fc1](https://github.com/afonsojramos/staged-rs/commit/1752fc1121a8be5174348bb43c4548bc56e9d6ac))
* **core:** keep a hidden file that is saved before the tasks start ([2fe5160](https://github.com/afonsojramos/staged-rs/commit/2fe51603c6d2ccde89cb6022406e63da9880e318))
* **core:** keep task changes to hidden files in git commit &lt;paths&gt; ([1ea1ef4](https://github.com/afonsojramos/staged-rs/commit/1ea1ef44f4919f78da09f32fdb5915587bb734e9))
* **core:** keep the content of files after git add -N ([d9c43a2](https://github.com/afonsojramos/staged-rs/commit/d9c43a2daca01278c397c639edcdfdc846037d07))
* **core:** keep unstaged changes out of the index with --all and --diff ([36872d4](https://github.com/afonsojramos/staged-rs/commit/36872d4684e5bde080dced002a43a09497db4fa8))
* **core:** keep unstaged edits outside a sparse checkout ([28d523f](https://github.com/afonsojramos/staged-rs/commit/28d523f940dd803249eded96431f680706cc590e))
* **core:** keep what tasks changed when Git drops its index ([1ff3bec](https://github.com/afonsojramos/staged-rs/commit/1ff3bec3089a630e3f789d81e7f7ae10305c8645))
* **core:** let Git finish writing the index before a task is killed ([cf45033](https://github.com/afonsojramos/staged-rs/commit/cf450331004277ac02eeb986ada00e017c201ef4))
* **core:** lose no file when a task breaks a Git filter ([9e6cd02](https://github.com/afonsojramos/staged-rs/commit/9e6cd023d390de7c105372d48dc24f493c4c7962))
* **core:** make backups and the run lock safe under concurrency ([04a623b](https://github.com/afonsojramos/staged-rs/commit/04a623bc0268c11a1b089972f752f1278fc64458))
* **core:** match /** and braces like lint-staged ([b2fcc73](https://github.com/afonsojramos/staged-rs/commit/b2fcc73d2951b58cf54ee6521f5a90652574d981))
* **core:** match lint-staged for --only commits and merges ([a10816a](https://github.com/afonsojramos/staged-rs/commit/a10816a2760b744e5760645569d94ff8c503f2a2))
* **core:** merge the executable bit with unstaged edits ([926ff08](https://github.com/afonsojramos/staged-rs/commit/926ff08c6d3e200dcc21b2059a8fe2ef6d9c2872))
* **core:** never skip a check on a guess ([80ab4b3](https://github.com/afonsojramos/staged-rs/commit/80ab4b32f4fbae39a8bf46d4af97a215d6799bb6))
* **core:** notice changes that a task stages itself ([e18ffd3](https://github.com/afonsojramos/staged-rs/commit/e18ffd3be34769c06e8a0a9cde4a6ea71720abf6))
* **core:** only write the index of the commit that runs the hook ([debfc8b](https://github.com/afonsojramos/staged-rs/commit/debfc8be260bd366ed4bff38cdc63370d4215fb8))
* **core:** print the exit code of a failed Git command as a number ([82c5828](https://github.com/afonsojramos/staged-rs/commit/82c582844d5a9d497879f24d49f05feaa8f6d718))
* **core:** put hidden edits back after a killed run ([63746a8](https://github.com/afonsojramos/staged-rs/commit/63746a8e78d55f1f50ff093badb56c3f36352ef2))
* **core:** read each pair of brackets in inputs on its own ([394d26f](https://github.com/afonsojramos/staged-rs/commit/394d26ff85e2636caf6e07ebb3d4fc093706af1c))
* **core:** reject globs that stand for too many patterns ([dca840e](https://github.com/afonsojramos/staged-rs/commit/dca840e4382c6e7cfa6961fd0bfb3d54b361d9a2))
* **core:** restore files with long paths after a killed run ([604b66e](https://github.com/afonsojramos/staged-rs/commit/604b66e871b0f3b31f77a097b1bd685d589e6d90))
* **core:** restore the files when the index is locked ([1c8bbe9](https://github.com/afonsojramos/staged-rs/commit/1c8bbe916c37483456f8fe3b4b59cb63d773b402))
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
* **core:** share inputs snapshot, add zero-alloc glob fast path, and stream SHA-256 I/O ([#34](https://github.com/afonsojramos/staged-rs/issues/34)) ([1ac3fa6](https://github.com/afonsojramos/staged-rs/commit/1ac3fa6c436e12f7f8d3b55b73281dba7b0692c7))


### Code Refactoring

* **cli:** repair the braces of lint-staged globs in the CLI ([6e6641e](https://github.com/afonsojramos/staged-rs/commit/6e6641edd8b11d59b93ede7f7d7f45b4c332d505))
* **core:** harden caching, rollback, PATH resolution, and public API ([#40](https://github.com/afonsojramos/staged-rs/issues/40)) ([0ba868e](https://github.com/afonsojramos/staged-rs/commit/0ba868e6b7679576bb1fbb74d72d6daf6ee40f84))
* **core:** harden public API, caching, lifecycle, and CLI diagnostics ([#37](https://github.com/afonsojramos/staged-rs/issues/37)) ([382ee8a](https://github.com/afonsojramos/staged-rs/commit/382ee8aef80bcb1f9d8ed66ccaad80bb60fa81de))
* **core:** keep the internals of the library private ([300471a](https://github.com/afonsojramos/staged-rs/commit/300471a1bbbc9f4692d7aeca02f51d2e1cb9f6b1))
* **core:** let types that only the library creates grow ([605ba8b](https://github.com/afonsojramos/staged-rs/commit/605ba8b69808f0739bf097e9365d2cd9efbde7bd))
* **core:** remove API that has no effect ([6f44e43](https://github.com/afonsojramos/staged-rs/commit/6f44e433f63bcc5152cd3d5ed863886fdad4f656))
* **core:** zero-dep staged-core, typed RunOptions, and unified config validation ([#36](https://github.com/afonsojramos/staged-rs/issues/36)) ([ea4dbb1](https://github.com/afonsojramos/staged-rs/commit/ea4dbb104b1273485407ac79615eb8f5bd9a8073))

## [0.5.0](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.4.0...staged-core-v0.5.0) (2026-12-29)


### ⚠ BREAKING CHANGES

* add init, --diff-base, output formats, rule filters, Windows NtResumeProcess, and pre-1.0 core API ([#42](https://github.com/afonsojramos/staged-rs/issues/42))
* **core:** RunOptions::task_env now stores Option<OsString> values, CommandResolver::started accepts &CancelToken, and RunStatus and RollbackReason are #[non_exhaustive].

### Features

* add init, --diff-base, output formats, rule filters, Windows NtResumeProcess, and pre-1.0 core API ([#42](https://github.com/afonsojramos/staged-rs/issues/42)) ([b995327](https://github.com/afonsojramos/staged-rs/commit/b995327b7e951099a3cce3a76fe1154fd99271e8))


### Code Refactoring

* **core:** harden caching, rollback, PATH resolution, and public API ([#40](https://github.com/afonsojramos/staged-rs/issues/40)) ([0ba868e](https://github.com/afonsojramos/staged-rs/commit/0ba868e6b7679576bb1fbb74d72d6daf6ee40f84))

## [0.4.0](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.3.2...staged-core-v0.4.0) (2026-12-28)


### ⚠ BREAKING CHANGES

* **core:** ProcessTree::child() is removed in favor of take_stdin(), take_stdout(), take_stderr(), and id(); RecoveryInfo replaces flat backup fields with backup: Option<PreservedBackup>; InterruptedBackup::backup_ref is now Option<BackupRef>; staged_core::plan() takes &CancelToken; CacheStatus is no longer Copy and adds Unusable(String).
* **core:** RunOptions now uses typed FileSelection, BackupMode, HideMode, and ChangePolicy enums with RunOptions::new() and builder methods, TaskCallback::run and ResolveContext::new accept CancelToken, Event::InterruptedRunFound carries InterruptedBackup, and Git/GitSession are crate-internal.

### Features

* **cli:** add colored buffered reporter, JSON schema, --dry-run, and --clear-cache ([#33](https://github.com/afonsojramos/staged-rs/issues/33)) ([b504471](https://github.com/afonsojramos/staged-rs/commit/b50447167cc73f4121b9287e0284b673516b8bcc))


### Bug Fixes

* **core:** harden pipe-thread cleanup and add concurrent DAG fuzzer ([#38](https://github.com/afonsojramos/staged-rs/issues/38)) ([ab7f9d9](https://github.com/afonsojramos/staged-rs/commit/ab7f9d9dc875db7c2021b8d832dde0871d4c8a69))
* **core:** harden process-tree cleanup, Windows shield, and UTF-8 handling ([#32](https://github.com/afonsojramos/staged-rs/issues/32)) ([bc378b0](https://github.com/afonsojramos/staged-rs/commit/bc378b058b9b315f7774a3167e0c6d98e35522aa))


### Performance Improvements

* **core:** share inputs snapshot, add zero-alloc glob fast path, and stream SHA-256 I/O ([#34](https://github.com/afonsojramos/staged-rs/issues/34)) ([1ac3fa6](https://github.com/afonsojramos/staged-rs/commit/1ac3fa6c436e12f7f8d3b55b73281dba7b0692c7))


### Code Refactoring

* **core:** harden public API, caching, lifecycle, and CLI diagnostics ([#37](https://github.com/afonsojramos/staged-rs/issues/37)) ([382ee8a](https://github.com/afonsojramos/staged-rs/commit/382ee8aef80bcb1f9d8ed66ccaad80bb60fa81de))
* **core:** zero-dep staged-core, typed RunOptions, and unified config validation ([#36](https://github.com/afonsojramos/staged-rs/issues/36)) ([ea4dbb1](https://github.com/afonsojramos/staged-rs/commit/ea4dbb104b1273485407ac79615eb8f5bd9a8073))

## [0.3.2](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.3.1...staged-core-v0.3.2) (2026-12-26)


### Bug Fixes

* add the license to the crates ([07d9efa](https://github.com/afonsojramos/staged-rs/commit/07d9efa43c86ee47696217cdd3d4a8d0f5babbd4))

## [0.3.1](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.3.0...staged-core-v0.3.1) (2026-12-26)


### Bug Fixes

* **core:** finish a run despite Ctrl+C ([3f74e54](https://github.com/afonsojramos/staged-rs/commit/3f74e548242334ff5fe58da89fba7c30eb00a02a))
* **core:** only write the index of the commit that runs the hook ([debfc8b](https://github.com/afonsojramos/staged-rs/commit/debfc8be260bd366ed4bff38cdc63370d4215fb8))

## [0.3.0](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.2.5...staged-core-v0.3.0) (2026-12-26)


### ⚠ BREAKING CHANGES

* **core:** `RunOutcome`, `TaskResult`, `CommandOutput`, `StagedFile`, `ResolveContext`, `ResolveError`, and `GlobError` are `#[non_exhaustive]`. A pattern for them needs `..` or a wildcard arm. To build a `ResolveContext`, `StagedFile`, or `RunOutcome`, call `new`.
* **core:** `RunOptions::verbose`, `RollbackReason::EmptyCommit`, `ResolveContext::matcher`, `GlobMatcher`, and `GlobPattern` are gone. Match files with `FilePatterns`, as the rules do. A pattern only reaches files outside the directory when it starts with `../`.
* **core:** the modules of `staged-core` are private. Import `ProcessTree` and all other types from the root of the crate. `GitSession`, `ApplyOptions`, `ApplyOutcome`, `RepoSnapshot`, `RepoLock`, `Git`, `ExecOutcome`, the functions that inspect or resolve a repository, and the constants for file and ref names are gone. Call `run` instead.
* **cli:** `staged_core::glob::fix_incorrect_braces` is gone. Only the CLI repairs globs such as `*.{ts}`.

### Features

* **core:** let embedders test their resolver without a repository ([8d30d9a](https://github.com/afonsojramos/staged-rs/commit/8d30d9a0da9479feeb98de6b6f0bc546bf2eb10d))


### Bug Fixes

* **core:** keep what tasks changed when Git drops its index ([1ff3bec](https://github.com/afonsojramos/staged-rs/commit/1ff3bec3089a630e3f789d81e7f7ae10305c8645))


### Code Refactoring

* **cli:** repair the braces of lint-staged globs in the CLI ([6e6641e](https://github.com/afonsojramos/staged-rs/commit/6e6641edd8b11d59b93ede7f7d7f45b4c332d505))
* **core:** keep the internals of the library private ([300471a](https://github.com/afonsojramos/staged-rs/commit/300471a1bbbc9f4692d7aeca02f51d2e1cb9f6b1))
* **core:** let types that only the library creates grow ([605ba8b](https://github.com/afonsojramos/staged-rs/commit/605ba8b69808f0739bf097e9365d2cd9efbde7bd))
* **core:** remove API that has no effect ([6f44e43](https://github.com/afonsojramos/staged-rs/commit/6f44e433f63bcc5152cd3d5ed863886fdad4f656))

## [0.2.5](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.2.4...staged-core-v0.2.5) (2026-12-25)


### Bug Fixes

* **core:** lose no file when a task breaks a Git filter ([9e6cd02](https://github.com/afonsojramos/staged-rs/commit/9e6cd023d390de7c105372d48dc24f493c4c7962))
* **core:** print the exit code of a failed Git command as a number ([82c5828](https://github.com/afonsojramos/staged-rs/commit/82c582844d5a9d497879f24d49f05feaa8f6d718))

## [0.2.4](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.2.3...staged-core-v0.2.4) (2026-12-25)


### Miscellaneous Chores

* **staged-core:** Synchronize staged-rs versions

## [0.2.3](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.2.2...staged-core-v0.2.3) (2026-12-24)


### Bug Fixes

* **core:** end code of a resolver before undoing changes ([4b9b7c0](https://github.com/afonsojramos/staged-rs/commit/4b9b7c066312838b67b77bfd5b4b4eb828adca6d))

## [0.2.2](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.2.1...staged-core-v0.2.2) (2026-12-23)


### Bug Fixes

* **cli:** find and apply configs like lint-staged ([37e4655](https://github.com/afonsojramos/staged-rs/commit/37e465589e287d284e79f041bb51b74958e8994b))
* **core:** do not match parent directories with wildcards ([afd9f41](https://github.com/afonsojramos/staged-rs/commit/afd9f41023c68a1812e2b61fc97fe321a4148ee9))
* **core:** give tasks the deleted files that --diff-filter asks for ([a404698](https://github.com/afonsojramos/staged-rs/commit/a404698588b58d9c833df2a1f6d93a59dcafb15a))
* **core:** keep unstaged changes out of the index with --all and --diff ([36872d4](https://github.com/afonsojramos/staged-rs/commit/36872d4684e5bde080dced002a43a09497db4fa8))

## [0.2.1](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.2.0...staged-core-v0.2.1) (2026-12-22)


### Bug Fixes

* **core:** let Git finish writing the index before a task is killed ([cf45033](https://github.com/afonsojramos/staged-rs/commit/cf450331004277ac02eeb986ada00e017c201ef4))
* **core:** restore the files when the index is locked ([1c8bbe9](https://github.com/afonsojramos/staged-rs/commit/1c8bbe916c37483456f8fe3b4b59cb63d773b402))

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
