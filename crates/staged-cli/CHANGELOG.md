# Changelog

## [0.6.0](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.5.1...staged-cli-v0.6.0) (2027-01-02)


### ⚠ BREAKING CHANGES

* harden staged-core pre-1.0 API, CLI diagnostics, CI, and npm packaging ([#48](https://github.com/afonsojramos/staged-rs/issues/48))

### Features

* harden staged-core pre-1.0 API, CLI diagnostics, CI, and npm packaging ([#48](https://github.com/afonsojramos/staged-rs/issues/48)) ([bd0626d](https://github.com/afonsojramos/staged-rs/commit/bd0626d8a6a3b782922be70066d2098848f7b067))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.5.1 to 0.6.0

## [0.5.1](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.5.0...staged-cli-v0.5.1) (2026-12-30)


### Features

* **cli:** expand staged init polyglot tools, fix skips fuzzer flake, and refresh npm README ([#45](https://github.com/afonsojramos/staged-rs/issues/45)) ([7607c50](https://github.com/afonsojramos/staged-rs/commit/7607c502fc91d2c9039a11b68194495931f60253))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.5.0 to 0.5.1

## [0.5.0](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.4.0...staged-cli-v0.5.0) (2026-12-29)


### ⚠ BREAKING CHANGES

* add init, --diff-base, output formats, rule filters, Windows NtResumeProcess, and pre-1.0 core API ([#42](https://github.com/afonsojramos/staged-rs/issues/42))
* **core:** RunOptions::task_env now stores Option<OsString> values, CommandResolver::started accepts &CancelToken, and RunStatus and RollbackReason are #[non_exhaustive].

### Features

* add init, --diff-base, output formats, rule filters, Windows NtResumeProcess, and pre-1.0 core API ([#42](https://github.com/afonsojramos/staged-rs/issues/42)) ([b995327](https://github.com/afonsojramos/staged-rs/commit/b995327b7e951099a3cce3a76fe1154fd99271e8))


### Code Refactoring

* **core:** harden caching, rollback, PATH resolution, and public API ([#40](https://github.com/afonsojramos/staged-rs/issues/40)) ([0ba868e](https://github.com/afonsojramos/staged-rs/commit/0ba868e6b7679576bb1fbb74d72d6daf6ee40f84))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.4.0 to 0.5.0

## [0.4.0](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.3.2...staged-cli-v0.4.0) (2026-12-28)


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


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.3.2 to 0.4.0

## [0.3.2](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.3.1...staged-cli-v0.3.2) (2026-12-26)


### Features

* **cli:** attach the binaries to the GitHub releases ([8aa6f57](https://github.com/afonsojramos/staged-rs/commit/8aa6f57d2c096a999022f0b5d00f539f5eccd9d2))
* **cli:** install staged with npm ([866289c](https://github.com/afonsojramos/staged-rs/commit/866289cc4b48dffdced4327ea0704a92c15db62b))


### Bug Fixes

* add the license to the crates ([07d9efa](https://github.com/afonsojramos/staged-rs/commit/07d9efa43c86ee47696217cdd3d4a8d0f5babbd4))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.3.1 to 0.3.2

## [0.3.1](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.3.0...staged-cli-v0.3.1) (2026-12-26)


### Bug Fixes

* **core:** finish a run despite Ctrl+C ([3f74e54](https://github.com/afonsojramos/staged-rs/commit/3f74e548242334ff5fe58da89fba7c30eb00a02a))
* **core:** only write the index of the commit that runs the hook ([debfc8b](https://github.com/afonsojramos/staged-rs/commit/debfc8be260bd366ed4bff38cdc63370d4215fb8))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.3.0 to 0.3.1

## [0.3.0](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.2.5...staged-cli-v0.3.0) (2026-12-26)


### ⚠ BREAKING CHANGES

* **core:** `RunOptions::verbose`, `RollbackReason::EmptyCommit`, `ResolveContext::matcher`, `GlobMatcher`, and `GlobPattern` are gone. Match files with `FilePatterns`, as the rules do. A pattern only reaches files outside the directory when it starts with `../`.
* **core:** the modules of `staged-core` are private. Import `ProcessTree` and all other types from the root of the crate. `GitSession`, `ApplyOptions`, `ApplyOutcome`, `RepoSnapshot`, `RepoLock`, `Git`, `ExecOutcome`, the functions that inspect or resolve a repository, and the constants for file and ref names are gone. Call `run` instead.
* **cli:** `staged_core::glob::fix_incorrect_braces` is gone. Only the CLI repairs globs such as `*.{ts}`.

### Bug Fixes

* **core:** keep what tasks changed when Git drops its index ([1ff3bec](https://github.com/afonsojramos/staged-rs/commit/1ff3bec3089a630e3f789d81e7f7ae10305c8645))


### Code Refactoring

* **cli:** repair the braces of lint-staged globs in the CLI ([6e6641e](https://github.com/afonsojramos/staged-rs/commit/6e6641edd8b11d59b93ede7f7d7f45b4c332d505))
* **core:** keep the internals of the library private ([300471a](https://github.com/afonsojramos/staged-rs/commit/300471a1bbbc9f4692d7aeca02f51d2e1cb9f6b1))
* **core:** remove API that has no effect ([6f44e43](https://github.com/afonsojramos/staged-rs/commit/6f44e433f63bcc5152cd3d5ed863886fdad4f656))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.2.5 to 0.3.0

## [0.2.5](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.2.4...staged-cli-v0.2.5) (2026-12-25)


### Bug Fixes

* **core:** lose no file when a task breaks a Git filter ([9e6cd02](https://github.com/afonsojramos/staged-rs/commit/9e6cd023d390de7c105372d48dc24f493c4c7962))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.2.4 to 0.2.5

## [0.2.4](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.2.3...staged-cli-v0.2.4) (2026-12-25)


### Bug Fixes

* **cli:** read equal keys in a config like lint-staged ([14b41c5](https://github.com/afonsojramos/staged-rs/commit/14b41c57b6ddab8030b5da15344e9d1648a202f2))
* **cli:** treat a rule the same in JSON and JavaScript configs ([8cbdb30](https://github.com/afonsojramos/staged-rs/commit/8cbdb30d6d2747126aa4d059ef733b004aa3e497))


### Performance Improvements

* **cli:** read functions that return fixed commands without Node.js ([1c117b2](https://github.com/afonsojramos/staged-rs/commit/1c117b234016d3daa3197f9d85f71979fa657925))
* **cli:** read JavaScript configs that are only data without Node.js ([02dee56](https://github.com/afonsojramos/staged-rs/commit/02dee56cffa538a2d5b5e2be9fc871da04cac145))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.2.3 to 0.2.4

## [0.2.3](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.2.2...staged-cli-v0.2.3) (2026-12-24)


### Bug Fixes

* **cli:** find every config that can match a staged file ([a6a2d11](https://github.com/afonsojramos/staged-rs/commit/a6a2d11423c4921d0b8d5c84e6929611c1261e6c))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.2.2 to 0.2.3

## [0.2.2](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.2.1...staged-cli-v0.2.2) (2026-12-23)


### Bug Fixes

* **cli:** accept --stash, negated flags, and repeated flags ([f2858cf](https://github.com/afonsojramos/staged-rs/commit/f2858cf99a1084f62cbe1280e147f0a265c30f93))
* **cli:** find and apply configs like lint-staged ([37e4655](https://github.com/afonsojramos/staged-rs/commit/37e465589e287d284e79f041bb51b74958e8994b))
* **cli:** print the exit code of a failed command as a number ([a059701](https://github.com/afonsojramos/staged-rs/commit/a0597016f5e6a4da2433fcad53884838ead56f92))
* **cli:** read a config from stdin with --config - ([cd4f06d](https://github.com/afonsojramos/staged-rs/commit/cd4f06daccf44959668a157fb4f621dca92a66dc))
* **core:** keep unstaged changes out of the index with --all and --diff ([36872d4](https://github.com/afonsojramos/staged-rs/commit/36872d4684e5bde080dced002a43a09497db4fa8))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.2.1 to 0.2.2

## [0.2.1](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.2.0...staged-cli-v0.2.1) (2026-12-22)


### Bug Fixes

* **cli:** report a rule without a name or with a misplaced task ([a9accf2](https://github.com/afonsojramos/staged-rs/commit/a9accf2fa670502fe3ff063d1ff5c406b96ca79a))
* **cli:** undo changes with --check and --fail-on-changes together ([970afba](https://github.com/afonsojramos/staged-rs/commit/970afba509af45285dddba1b3ced2c62efb58eaf))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.2.0 to 0.2.1

## [0.2.0](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.1.0...staged-cli-v0.2.0) (2026-12-22)


### ⚠ BREAKING CHANGES

* Rules that match the same file now run in parallel, as in lint-staged. Rules that look like fixers, such as `eslint --fix`, still take turns. Put commands that have to run in order into the list of one rule.
* In a glob with a slash, no part matches by file name only, as in lint-staged. `{*.ts,docs/*.md}` matches `*.ts` only at the top level. Write `{**/*.ts,docs/*.md}` for every directory.

### Features

* add named rules that say what they fix, check, and read ([9f008fd](https://github.com/afonsojramos/staged-rs/commit/9f008fd359214020f6759ae922e1e00f3b0d9eec))
* skip rules that already passed with --cache ([ef68f04](https://github.com/afonsojramos/staged-rs/commit/ef68f04b80c6c9226ef163db187ec1ec7f00c80b))


### Bug Fixes

* **cli:** accept more lint-staged configs ([181ac56](https://github.com/afonsojramos/staged-rs/commit/181ac56cb56c0b70ae2098d59b161590535bc8dd))
* **core:** keep task changes to hidden files in git commit &lt;paths&gt; ([1ea1ef4](https://github.com/afonsojramos/staged-rs/commit/1ea1ef44f4919f78da09f32fdb5915587bb734e9))
* **core:** keep the content of files after git add -N ([d9c43a2](https://github.com/afonsojramos/staged-rs/commit/d9c43a2daca01278c397c639edcdfdc846037d07))
* **core:** never skip a check on a guess ([80ab4b3](https://github.com/afonsojramos/staged-rs/commit/80ab4b32f4fbae39a8bf46d4af97a215d6799bb6))
* **core:** notice changes that a task stages itself ([e18ffd3](https://github.com/afonsojramos/staged-rs/commit/e18ffd3be34769c06e8a0a9cde4a6ea71720abf6))
* **core:** put hidden edits back after a killed run ([63746a8](https://github.com/afonsojramos/staged-rs/commit/63746a8e78d55f1f50ff093badb56c3f36352ef2))
* **core:** restore files with long paths after a killed run ([604b66e](https://github.com/afonsojramos/staged-rs/commit/604b66e871b0f3b31f77a097b1bd685d589e6d90))
* **core:** stage and compare what tasks staged more exactly ([ada269f](https://github.com/afonsojramos/staged-rs/commit/ada269fa41a7a8552eb37df6a660f2dc261e7758))
* run overlapping rules in parallel by default ([d2b63a1](https://github.com/afonsojramos/staged-rs/commit/d2b63a163887eb14c452fc926ee4639cc7a2e18c))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * staged-core bumped from 0.1.0 to 0.2.0
