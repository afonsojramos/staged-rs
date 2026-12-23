#!/usr/bin/env python3
"""Run the tests of lint-staged with staged in its place.

This checks out lint-staged, replaces its two entry points with the ones in `suite/`, and runs its
integration and end-to-end tests, which are not changed. Tests of its internals do not say anything
about staged, so they do not run.

A test in `DIFFERENT` has to fail in the way that the list says, and every other one has to pass.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from common import HERE, NODE, arguments

REPOSITORY = "https://github.com/lint-staged/lint-staged.git"
# The release of `lint-staged` in package.json, with which the other scripts compare.
COMMIT = "ef74d6e77fb09ddc3cd7f85e0bdddb90002108b4"

INTERNAL = ["**/gitWorkflow.test.js", "**/resolveGitRepo.spec.js"]
# So that no test disappears unnoticed.
TESTS = 93

FUNCTIONS = """staged hides unstaged changes before it runs functions. The function in this test
breaks the file, so oxfmt fails. In lint-staged, the function runs earlier, and then its change
conflicts with the fix."""
NO_COMMIT = """lint-staged cannot make a backup without a commit, and says so. staged can."""

# The names of the tests, a part of their error, and the reason.
DIFFERENT = {
    "warns during cleanup when backup stash is missing": (
        "No stash entries found",
        """The task runs `git stash drop`. staged does not put its backup into the stash, so the
        command fails.""",
    ),
    "fails when linter creates a .git/index.lock": (
        "to not deeply equal",
        """lint-staged loses the unstaged changes, and the test expects a different `git diff`. staged
        brings them back.""",
    ),
    'refuses to run when files staged with "--intent-to-add"': (
        "lint-staged refused to run",
        """staged leaves such a file out, and checks the others.""",
    ),
    "--diff implies --no-stash": (
        "instead of rejecting",
        """With `--diff` and `--stash`, lint-staged fails when there is nothing to put into the stash.
        staged does not need changes for a backup.""",
    ),
    "supports staged deleted files restored by linter": (
        "expected true to deeply equal false",
        """The task restores a deleted file and formats it. lint-staged says that the commit is empty,
        because `--diff-filter=D` finds nothing any more. But the commit changes the file.""",
    ),
    "supports staged deleted files not processed by linter": (
        "to match 'Running tasks for staged files",
        """The only function that matches returns no commands. staged then says that there is nothing
        to do.""",
    ),
    "should fail when tasks modify files and --fail-on-changes is used": (
        "to match 'Skipped cleaning up temporary files",
        """lint-staged leaves the changes of the tasks on disk, and keeps its backup. staged leaves
        them too, and deletes the backup, because the index and the unstaged changes are intact.""",
    ),
    "fails to commit entire staged file when there are unrecoverable merge conflicts": (
        "Failed to restore unstaged changes!",
        FUNCTIONS,
    ),
    "aborts commit without reverting with --no-stash, when merge conflict": (
        "Failed to restore unstaged changes!",
        FUNCTIONS,
    ),
    "loses conflicting unstaged changes when linter fixes staged file when using --no-stash": (
        "expected undefined to be truthy",
        """lint-staged writes conflict markers into the file. staged keeps the fixed file whole, and
        saves the unstaged changes as a patch with another name.""",
    ),
    "skips backup when run on an empty git repo without an initial commit": (
        "to match 'Skipping backup because there",
        NO_COMMIT,
    ),
    'skips backup when run on an empty git repo without an initial commit and "--hide-unstaged" is '
    "used": ("to match 'Skipping backup because there", NO_COMMIT),
    'skips backup when run on an empty git repo without an initial commit and "--hide-all" is '
    "used": ("to match 'Skipping backup because there", NO_COMMIT),
    "fails without output when not in a git directory and quiet": (
        "to be falsy",
        """staged always says why it fails.""",
    ),
    "throws internal errors": (
        "to match 'throw new Error(",
        """The test looks for the line of a config that throws an error. staged only shows the message
        of the error.""",
    ),
}


def run(*command, cwd):
    # Node.js programs on Windows are scripts, which only a search of `PATH` finds.
    program = shutil.which(command[0]) or command[0]
    subprocess.run([program, *command[1:]], cwd=cwd, check=True)


def check_out(directory):
    run("git", "init", "-q", cwd=directory)
    run("git", "fetch", "-q", "--depth", "1", REPOSITORY, COMMIT, cwd=directory)
    run("git", "-c", "advice.detachedHead=false", "checkout", "-q", "FETCH_HEAD", cwd=directory)
    version = json.loads((directory / "package.json").read_text())["version"]
    compared = json.loads((HERE / "package.json").read_text())["dependencies"]["lint-staged"]
    if version != compared:
        sys.exit(f"package.json has lint-staged {compared}, but COMMIT is {version}.")
    run("npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund", cwd=directory)
    shutil.copy(HERE / "suite/index.js", directory / "lib/index.js")
    shutil.copy(HERE / "suite/messages.js", directory / "lib/staged-messages.js")
    shutil.copy(HERE / "suite/bin.js", directory / "bin/lint-staged.js")


def run_tests(directory, staged):
    """Run the tests, and return the error of each, or `None` when it passes."""
    result = directory / "result.json"
    command = [NODE, "node_modules/vitest/vitest.mjs", "run", "--coverage.enabled=false"]
    command += ["--project", "integration", "--project", "e2e"]
    command += ["--reporter=json", f"--outputFile={result}"]
    command += [option for name in INTERNAL for option in ("--exclude", name)]
    # The tests start oxfmt and Husky by name, like `npm test` makes possible.
    path = os.pathsep.join([str(directory / "node_modules/.bin"), os.environ["PATH"]])
    output = subprocess.run(
        command,
        cwd=directory,
        env={**os.environ, "PATH": path, "STAGED_BIN": staged},
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    if not result.exists():
        sys.exit(f"The tests did not run:\n{output.stdout}\n{output.stderr}")
    tests = {}
    for file in json.loads(result.read_text(encoding="utf-8"))["testResults"]:
        if file["status"] == "failed" and not file["assertionResults"]:
            sys.exit(f"{file['name']} did not run: {file['message']}")
        for test in file["assertionResults"]:
            name = test["title"]
            if name in tests:
                sys.exit(f"Two tests have the name {name!r}.")
            if test["status"] not in ("passed", "failed"):
                sys.exit(f"{name!r} did not run: {test['status']}")
            passed = test["status"] == "passed"
            tests[name] = None if passed else "\n".join(test["failureMessages"]) or "no message"
    if len(tests) != TESTS:
        sys.exit(f"{len(tests)} tests ran, and not {TESTS}.")
    return tests


if __name__ == "__main__":
    options = arguments(__doc__)
    with tempfile.TemporaryDirectory(prefix="staged-suite-") as temporary:
        checkout = Path(temporary).resolve()
        check_out(checkout)
        tests = run_tests(checkout, str(options.staged))
    problems = 0
    for name, error in tests.items():
        expected, reason = DIFFERENT.get(name, (None, None))
        if error and (expected is None or expected not in error):
            problems += 1
            print(f"=== {name}\n{error[:2500]}\n")
            if reason:
                print(f"Expected {expected!r}, because: {' '.join(reason.split())}\n")
        elif not error and name in DIFFERENT:
            problems += 1
            print(f"=== {name}\nThis test passes now, so take it out of DIFFERENT.\n")
    for name in DIFFERENT.keys() - tests.keys():
        problems += 1
        print(f"=== {name}\nlint-staged has no such test.\n")
    if problems:
        sys.exit(f"{problems} of {len(tests)} tests of lint-staged ended unlike expected.")
    print(
        f"{len(tests) - len(DIFFERENT)} tests of lint-staged pass, "
        f"and {len(DIFFERENT)} are different on purpose."
    )
