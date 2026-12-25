# Changelog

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
