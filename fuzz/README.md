# Comparisons with lint-staged

These scripts compare `staged` with `lint-staged`, `picomatch`, and Node.js, or with itself. They need Python 3.10, Node.js 22.22.1 or later, and a Unix shell.

| Script | Compares | Reference |
| --- | --- | --- |
| `suite.py` | The end-to-end and integration tests of `lint-staged`, with `staged` in its place | The expectations of these tests |
| `lint_staged.py` | The exit status, files, modes, index, and commit after a run in a random repository | `lint-staged` 17.7.1 |
| `discovery.py` | The commands that run in a random monorepo, their directories, and their files | `lint-staged` 17.7.1 |
| `globs.py` | The paths that a random glob matches | `picomatch` 4.0.7 |
| `configs.py` | The rules of a random JavaScript config, which `staged` reads from its text | Node.js |
| `skips.py` | Runs that may skip a `check` with `inputs` | The same run with `--no-cache` |

## Run them

```sh
cargo build --release -p staged-cli
cargo build --release -p staged-core --example match_globs
cargo build --release -p staged-cli --example read_configs
npm ci --prefix fuzz --ignore-scripts
python3 fuzz/suite.py
python3 fuzz/globs.py
python3 fuzz/configs.py
python3 fuzz/discovery.py
python3 fuzz/lint_staged.py
python3 fuzz/skips.py
```

`--staged` tests another build. In the scripts with random cases, `--seed` sets the first seed, and `--count` sets how many cases to run.

## Repeat a failure

A failure prints the seed of its case:

```sh
python3 fuzz/lint_staged.py --seed 975 --count 1
```

In `configs.py`, a seed stands for 2,000 configs. `globs.py` prints the globs instead, and `suite.py` prints the name of the test.

## Differences on purpose

`staged` differs from `lint-staged` on purpose in some cases. `suite.py` lists the tests that expect something else, and says why. The other scripts leave such cases out, and list them at the start. When you find a new difference, decide whether it is a bug before you add it to a list.

## Update lint-staged

1. Change the version of `lint-staged` in `package.json`, and run `npm install --package-lock-only`.
2. Set `COMMIT` in `suite.py` to the commit of that release.
3. Run `suite.py`, `lint_staged.py`, and `discovery.py`.

`suite.py` does not change the tests of `lint-staged`. It replaces `lib/index.js` and `bin/lint-staged.js` with the files in `suite/`, which run `staged` and add the words that the tests look for.

## In CI

Pull requests always run the same seeds. Every night, [`random-tests.yml`](../.github/workflows/random-tests.yml) runs 10 times as many cases with new seeds. It also runs the test that kills `staged` at random moments (`runs_killed_at_any_moment_lose_nothing`) 1,000 times.
