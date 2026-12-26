#!/usr/bin/env python3
"""Press Ctrl+C in real commits while staged ends its run, and look at what is left.

The signal goes to the whole process group, as from a terminal, at a random moment after the task
has changed the files. However the commit ends, these have to be true:

- The unstaged changes of the user are in their files.
- When the run does not revert, the changes of the task are in the files too. When the task failed
  and the run reverts, they are not.
- No Git command of staged failed, and no `.git/index.lock` is left.
"""

import os
import random
import signal
import subprocess
import sys
import threading
import time
from collections import Counter

from common import arguments, git, report, run_all, write

# When this script runs in the background of a shell, it ignores the signal, and so would Git.
signal.signal(signal.SIGINT, signal.default_int_handler)


def lines(first="1", fifth="5"):
    return [first, "2", "3", "4", fifth, "6", "7", "8", "9"]


def alive(group):
    try:
        os.killpg(group, 0)
        return True
    except (ProcessLookupError, PermissionError):
        return False


def commit(seed, repo, staged, presses, counts):
    choose = random.Random(seed)
    names = [f"f{number}.ts" for number in range(choose.choice([2, 6]))]
    partial, whole = names[:-1], names[-1]
    reverts = choose.random() < 0.4
    fails = choose.random() < 0.4
    paths = ["-i", whole] if choose.random() < 0.7 else []

    repo.mkdir(parents=True)
    git(repo, "init", "-q")
    for name in names:
        write(repo / name, lines())
    (repo / ".lintstagedrc.json").write_text('{ "*.ts": "sh .git/task.sh" }')
    git(repo, "add", ".")
    git(repo, "commit", "-qm", "init")
    for name in names:
        write(repo / name, lines("staged"))
    git(repo, "add", ".")
    for name in partial:
        write(repo / name, lines("staged", "mine"))
    task = ["sleep 0.03", 'for f; do echo task >> "$f"; done', "touch .git/done"]
    write(repo / ".git/task.sh", [*task, f"exit {int(fails)}"])
    hook = repo / ".git/hooks/pre-commit"
    flag = "" if reverts else "--no-revert"
    write(hook, ["#!/bin/sh", f"exec '{staged}' {flag} 2> .git/said"])
    hook.chmod(0o755)

    process = subprocess.Popen(
        ["git", "commit", "-qm", "next", *paths],
        cwd=repo,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    deadline = time.monotonic() + 60
    while not (repo / ".git/done").exists() and time.monotonic() < deadline:
        time.sleep(0.0005)
    time.sleep(choose.random() * 0.06)
    for _ in range(presses):
        if process.poll() is not None and not alive(process.pid):
            break
        try:
            os.killpg(process.pid, signal.SIGINT)
        except ProcessLookupError:
            break
        time.sleep(choose.random() * 0.015)
    code = process.wait(timeout=60)
    # staged can outlive Git.
    while alive(process.pid):
        if time.monotonic() > deadline:
            return "staged never ended"
        time.sleep(0.005)

    counts["cancelled" if code == -signal.SIGINT else "other"] += 1
    said = (repo / ".git/said").read_text()
    files = {name: (repo / name).read_text() for name in partial}
    problems = []
    if any("mine" not in text for text in files.values()):
        problems.append("an unstaged change is not in its file")
    if code != 0 and not reverts and any("task" not in text for text in files.values()):
        problems.append("the change of the task is gone")
    if fails and reverts and any("task" in text for text in files.values()):
        problems.append("the change of the failed task is still there")
    if "git command failed" in said:
        problems.append("a Git command failed")
    if (repo / ".git/index.lock").exists():
        problems.append("index.lock is left")
    if not problems:
        return None
    setup = f"git commit {' '.join(paths)}, reverts: {reverts}, task fails: {fails}, exit {code}"
    return "\n".join([", ".join(problems), setup, said, *map(str, files.items())])


def main():
    options = arguments(__doc__, count=1000)
    counts, lock = Counter(), threading.Lock()

    def run(seed, directory):
        ours = Counter()
        try:
            # Some people press it more than once.
            return commit(seed, directory, options.staged, [1, 3, 8][seed % 3], ours)
        finally:
            with lock:
                counts.update(ours)

    problems = run_all(options, run)
    if options.count >= 100 and counts["cancelled"] < options.count / 20:
        sys.exit(f"Ctrl+C only ended {counts['cancelled']} of {options.count} commits.")
    report(
        options,
        problems,
        f"{options.count} commits kept every change. Ctrl+C ended {counts['cancelled']} of them",
    )


if __name__ == "__main__":
    main()
