# Random tests

These scripts run `staged` on random repositories and compare the result with a reference. They need Python 3.10, Node.js 22.22.1 or later, and a Unix shell.

| Script | Compares | Reference |
| --- | --- | --- |
| `lint_staged.py` | The exit status, files, modes, index, and commit after a run | `lint-staged` 17.7.0 |
| `globs.py` | The paths that a glob matches | `picomatch` 4.0.7 |
| `skips.py` | Runs that may skip a `check` with `inputs` | The same run with `--no-cache` |

## Run them

```sh
cargo build --release -p staged-cli
cargo build --release -p staged-core --example match_globs
npm ci --prefix fuzz --ignore-scripts
python3 fuzz/globs.py
python3 fuzz/lint_staged.py
python3 fuzz/skips.py
```

`--seed` sets the first seed, and `--count` sets how many cases to run. `--staged` tests another build.

## Repeat a failure

A failure prints the seed of its case:

```sh
python3 fuzz/lint_staged.py --seed 975 --count 1
```

`globs.py` prints the globs instead.

`lint_staged.py` leaves out the cases in which `staged` differs from `lint-staged` on purpose. The start of the script lists them. When you find a new difference, decide whether it is a bug before you add it to the list.

## In CI

Pull requests always run the same seeds. Every night, [`random-tests.yml`](../.github/workflows/random-tests.yml) runs 10 times as many cases with new seeds. It also runs the test that kills `staged` at random moments (`runs_killed_at_any_moment_lose_nothing`) 1,000 times.
