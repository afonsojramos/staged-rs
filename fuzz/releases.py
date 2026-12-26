#!/usr/bin/env python3
"""Run two builds of staged on the same random repositories and compare everything.

This shows what a change does, for example that a refactoring does nothing. Both builds get the same
files, options, and tasks. Everything that a user can see afterwards is compared: the output with
`--debug`, and so the order of the events, the exit code, the files and their modes, the index, the
backups, the run directories, and the conflict patches. Then both run again in the same repository,
which shows what the next run makes of it.

A difference is not a mistake by itself. The script groups the differences by what is different, and
prints one example of each group. `--all` prints every one.

The repositories also have what other scripts leave out: broken Git filters, a task that ends the run
with SIGINT, a hook that writes files, a directory that Git cannot write to, an index that Git drops
during the run, and configs with functions that fail or change files.
"""

import os
import random
import re
import shutil
import subprocess
import sys
from collections import Counter, defaultdict

from common import arguments, git, run_all, write

FILES = ["a.ts", "b.ts", "c.ts", "d.md", "sub/e.ts", "sub/f.md", "g.bin"]
LINES = [f"line {number}" for number in range(8)]
# Git stores uppercase, and lowercase is on disk.
FILTER = "case $1 in clean) exec tr a-z A-Z;; *) exec tr A-Z a-z;; esac"
OPTIONS = {
    "--no-stash": 0.12,
    "--no-revert": 0.22,
    "--revert": 0.05,
    "--fail-on-changes": 0.15,
    "--check": 0.05,
    "--allow-empty": 0.2,
    "--hide-unstaged": 0.15,
    "--hide-all": 0.22,
    "--no-hide-partially-staged": 0.08,
    "--continue-on-error": 0.15,
    "--cache": 0.1,
    "--quiet": 0.03,
}
# Git makes a temporary index for these.
COMMITS = {
    "commit -a": ["-a"],
    "commit -i": ["-i", "b.ts"],
    "commit <paths>": ["--", "a.ts", "b.ts"],
}
STATES = {
    "clean": 30,
    "staged": 25,
    "partial": 25,
    "unstaged": 12,
    "deleted after staging": 2,
    "deleted": 2,
    "staged deletion": 2,
    "out of Git": 2,
    "executable": 3,
}
# What a task does to a file and a line, and how often.
STEPS = {
    "test -f {name} && sed -i.bak 's/^line {line}.*/line {line} by the task/' {name}; rm -f {name}.bak": 30,
    "test -f {name} && echo 'end by the task' >> {name}": 14,
    "rm -f {name}": 3,
    "rm -f {name}; mkdir -p {name}; echo x > {name}/inside": 2,
    "test -f {name} && chmod +x {name}": 4,
    # New for Git, but not changed.
    "test -f {name} && touch {name}": 4,
    "test -f {name} && cp {name} .git/same && cat .git/same > {name}": 4,
    "git show HEAD:{name} > {name} 2> /dev/null": 5,
    "git checkout -q HEAD -- {name} 2> /dev/null": 4,
    "git add {name} 2> /dev/null": 10,
    "git rm -qf --cached {name} 2> /dev/null": 2,
    "git add -A . 2> /dev/null": 3,
    "echo task > draft.md": 5,
    "mkdir -p new; echo task > new/draft.ts": 3,
    "rm -rf new; echo file > new": 2,
    "echo task > by-task.txt": 3,
    "echo task > link": 2,
}


def pick(choose, weights):
    return choose.choices(list(weights), list(weights.values()))[0]


class Case:
    """One repository. The same seed always gives the same one."""

    def __init__(self, seed, top):
        self.choose = random.Random(seed)
        self.top = top
        self.repo = top / "repo"
        self.story = []
        self.environment = {}
        self.repo.mkdir(parents=True)
        self.git("init", "-q", "-b", "main")
        write(top / "filter.sh", [FILTER])
        for side in ("clean", "smudge"):
            self.git("config", f"filter.demo.{side}", f"sh '{top}/filter.sh' {side}")
        self.git("config", "filter.demo.required", "true")
        write(self.repo / ".gitattributes", ["*.bin filter=demo"])
        write(self.repo / ".gitignore", ["ignored*"])
        for name in FILES:
            self.file(name, LINES)
        self.has_head = self.chance(0.93)
        self.config()
        self.mode = pick(self.choose, {"plain": 70, "conflicts": 3, **dict.fromkeys(COMMITS, 9)})
        if not self.has_head and self.mode in ("commit <paths>", "conflicts"):
            self.mode = "plain"
        if self.mode == "conflicts":
            self.merge()
        self.changes()
        self.tasks()
        self.flags()

    def chance(self, probability):
        return self.choose.random() < probability

    def git(self, *args, check=True):
        return git(self.repo, *args, check=check)

    def file(self, name, lines):
        write(self.repo / name, lines)
        # Older than the index, so that Git does not have to read it again.
        os.utime(self.repo / name, (1_700_000_000,) * 2)

    def edit(self, lines, word):
        lines = list(lines)
        for at in self.choose.sample(range(len(lines)), self.choose.choice([1, 1, 2])):
            lines[at] = f"{lines[at].split(' /')[0]} /{word}"
        return [*lines, f"more {word}"] if self.chance(0.2) else lines

    def config(self):
        kinds = {"json": 80, "function": 8, "no tasks": 4, "fails": 4, "changes a file": 4}
        kind = pick(self.choose, kinds)
        pattern = "*.none" if self.chance(0.06) else self.choose.choice(["*.ts", "*.ts", "*", "a.ts"])
        task = "sh .git/task.sh"
        if kind == "json":
            name = ".lintstagedrc.json"
            second = ', "*.md": "sh .git/second.sh"' if self.chance(0.2) else ""
            text = f'{{ "{pattern}": "{task}"{second} }}'
        else:
            name = "lint-staged.config.cjs"
            rule = {
                "function": f"files => files.map(file => '{task} ' + file)",
                "no tasks": "() => []",
                "fails": "() => { throw new Error('broken') }",
                "changes a file": "() => { require('fs').appendFileSync('b.ts', 'config\\n'); "
                f"return '{task}' }}",
            }[kind]
            text = f"module.exports = {{ '{pattern}': {rule} }}"
        write(self.repo / name, [text])
        self.git("add", name, ".gitattributes", ".gitignore", *(FILES if self.has_head else []))
        if self.has_head:
            self.git("commit", "-qm", "init")
        self.story.append(f"config: {kind}, {pattern}, has HEAD: {self.has_head}")

    def merge(self):
        self.file("sub/f.md", self.edit(LINES, "ours"))
        self.git("commit", "-qam", "ours")
        self.git("checkout", "-q", "-b", "other", "HEAD~1")
        self.file("sub/f.md", [f"{line} /theirs" for line in LINES])
        self.git("commit", "-qam", "theirs")
        self.git("checkout", "-q", "main")
        self.git("merge", "other", check=False)

    def changes(self):
        for name in FILES:
            if self.mode == "conflicts" and name == "sub/f.md":
                continue
            state = pick(self.choose, STATES)
            if name == "a.ts" and self.chance(0.7):
                state = self.choose.choice(["staged", "partial"])
            self.story.append(f"{name}: {state}")
            path, content = self.repo / name, LINES
            if state in ("staged", "partial", "deleted after staging", "executable"):
                content = self.edit(content, "staged")
                self.file(name, content)
                if state == "executable":
                    path.chmod(0o755)
                self.git("add", name)
            if state in ("partial", "unstaged"):
                self.file(name, self.edit(content, "mine"))
                if self.chance(0.1):
                    path.chmod(0o755)
            if state == "deleted after staging" or (state == "deleted" and self.has_head):
                path.unlink()
            if state == "staged deletion" and self.has_head:
                self.git("rm", "-qf", name)
            if state == "out of Git" and self.has_head:
                self.git("rm", "-q", "--cached", name)
        if self.chance(0.15):
            self.file("intent.ts", self.edit(LINES, "intent"))
            self.git("add", "-N", "intent.ts")
            self.story.append("intent.ts: after git add -N")
        for name, probability in {"draft.md": 0.4, "new/draft.ts": 0.2}.items():
            if self.chance(probability):
                self.file(name, self.edit(LINES, "draft"))
                self.story.append(f"{name}: untracked")
        if self.chance(0.1):
            os.symlink("a.ts", self.repo / "link")
            self.story.append("link: untracked")

    def task(self, name, breaks):
        steps = []
        for _ in range(self.choose.choice([0, 1, 1, 2, 3])):
            file = self.choose.choice([*FILES, "a.ts", "a.ts", "intent.ts"])
            step = pick(self.choose, STEPS)
            steps.append(step.format(name=file, line=self.choose.randrange(8)))
        if breaks and self.chance(0.06):
            steps.append(f"rm -f '{self.top}/filter.sh'")
        if breaks and self.mode == "plain" and self.chance(0.03):
            # `git commit -i` passes such an index, and deletes it when the commit is cancelled.
            index = self.repo / ".git/index.lock"
            shutil.copy(self.repo / ".git/index", index)
            self.environment = {"GIT_INDEX_FILE": str(index)}
            steps.append('rm -f "$GIT_INDEX_FILE"')
        # The parent of a task is staged.
        ends = {"exit 0": 62, "exit 1": 33, "kill -INT $PPID; sleep 5": 5}
        steps.append(pick(self.choose, ends))
        write(self.repo / ".git" / name, steps)
        self.story.append(f"{name}: {steps}")

    def tasks(self):
        self.task("task.sh", breaks=True)
        self.task("second.sh", breaks=False)
        if self.chance(0.04):
            hook = self.repo / ".git/hooks/post-index-change"
            write(hook, ["#!/bin/sh", "test ! -e .git/ran || echo hook > draft.md"])
            hook.chmod(0o755)
            task = self.repo / ".git/task.sh"
            task.write_text("touch .git/ran\n" + task.read_text())
            self.story.append("a hook writes draft.md after the task")
        if self.chance(0.03) and (self.repo / "sub").is_dir():
            (self.repo / "sub").chmod(0o555)
            self.story.append("sub is read-only")

    def flags(self):
        # One task after the other, so that the output has one order.
        self.options = ["--debug", "--concurrent", "1"]
        self.options += [name for name, probability in OPTIONS.items() if self.chance(probability)]
        if self.mode == "conflicts":
            self.options += ["--diff", "HEAD", "--no-stash"]
        elif self.chance(0.05):
            self.options.append("--all")
        elif self.chance(0.05) and self.has_head:
            self.options += ["--diff", "HEAD"]
        if self.chance(0.05):
            self.options += ["--diff-filter", "ACMRD"]
        self.story.append(f"{self.mode}: {' '.join(self.options)}")

    def run(self, staged):
        command = [staged, *self.options]
        if self.mode in COMMITS:
            hook = self.repo / ".git/hooks/pre-commit"
            write(hook, ["#!/bin/sh", f"exec '{staged}' {' '.join(self.options)}"])
            hook.chmod(0o755)
            command = ["git", "commit", "-qm", "next", *COMMITS[self.mode]]
        first = self.end(command)
        (self.repo / "sub").is_dir() and (self.repo / "sub").chmod(0o755)
        for name in ("task.sh", "second.sh"):
            write(self.repo / ".git" / name, ["exit 0"])
        self.environment = {}
        return first, self.end([staged, "--debug", "--no-cache", "--concurrent", "1"])

    def end(self, command):
        result = subprocess.run(
            command,
            cwd=self.repo,
            env=os.environ | self.environment | {"NO_COLOR": "1"},
            capture_output=True,
            stdin=subprocess.DEVNULL,
            timeout=120,
        )
        output = (result.stdout + b"\n--- stderr\n" + result.stderr).decode("utf-8", "replace")
        return {"exit code": result.returncode, "output": self.stable(output), **self.look()}

    def stable(self, text):
        """Without times, and names that are random."""
        text = text.replace(str(self.top), "<top>")
        for pattern, name in {
            r"\[\+[\d.]+ms\] ": "",
            r"\b\d+ms\b": "<time>",
            r"\b\d{15,}\b": "<time>",
            r"\b[0-9a-f]{40}\b": "<id>",
            r"staged-run-[0-9a-f]{16}": "<run>",
            r"staged-backup/[0-9a-f]{16}": "<backup>",
            r"\([0-9a-f]{16}\)": "(<run>)",
            r"next-index-\d+": "next-index",
            r"\bsed\w{6}\b": "<temporary>",
            # The stack of an error in a config.
            r"\n +at .*": "",
        }.items():
            text = re.sub(pattern, name, text)
        return text

    def look(self):
        """Everything that a run left."""
        git_dir = self.repo / ".git"
        found = {}
        for path in sorted(self.repo.rglob("*")):
            if git_dir == path or git_dir in path.parents:
                continue
            content = None
            if path.is_symlink():
                content = os.readlink(path)
            elif path.is_file():
                content = path.read_bytes()
            found[path.relative_to(self.repo).as_posix()] = (oct(path.lstat().st_mode), content)
        found["index"] = self.git("ls-files", "--stage", "-t", check=False)
        found["status"] = self.git("status", "--porcelain", "-uall", "--ignored", check=False)
        found["commits"] = self.git("log", "--format=%s %T", check=False)
        found["locks"] = sorted(path.name for path in git_dir.glob("*.lock*"))
        patch = git_dir / "staged-unstaged.patch"
        found["patch"] = patch.read_text(errors="replace") if patch.exists() else None
        refs = self.git("for-each-ref", "--format=%(refname)", "refs/staged-backup").split()
        found["backups"] = [
            self.git("rev-parse", "-q", "--verify", f"{ref}{part}^{{tree}}", check=False).strip()
            for ref in refs
            for part in ("", "^1", "^2", "^3")
        ]
        found["run directories"] = sorted(map(self.run_directory, git_dir.glob("staged-run-*")))
        return found

    def run_directory(self, directory):
        files = {}
        for path in sorted(directory.rglob("*")):
            if path.is_file():
                # Index files contain times.
                is_index = path.suffix in (".index", ".unfiltered")
                text = "" if is_index else self.stable(path.read_text(errors="replace"))
                files[path.relative_to(directory).as_posix()] = text
        return repr(files)


def compare(seed, directory, release, staged):
    """The parts that are different, and the details."""
    ends, case = {release: [], staged: []}, None
    # Git reads some files again depending on the time, so one build can have more than one result.
    for attempt in range(7):
        for program, results in ends.items():
            case = Case(seed, directory / f"{len(results)}{program == staged}")
            results.append(case.run(program))
        if any(ours == theirs for ours in ends[staged] for theirs in ends[release]):
            return None
    parts, lines = [], [f"seed {seed}", *case.story]
    for which, before, after in zip(("first", "next"), ends[release][0], ends[staged][0]):
        for part in sorted({*before, *after}):
            if before.get(part) != after.get(part):
                parts.append(part if part in ("output", "exit code", "index") else "what is left")
                lines.append(
                    f"--- {which} run, {part}\nrelease: {before.get(part)}\nstaged:  {after.get(part)}"
                )
    return " and ".join(sorted(set(parts))), "\n".join(lines)


def main():
    options = arguments(
        __doc__,
        count=1000,
        paths={"--release": "the build to compare with, for example the last release"},
        flags={"--all": "print every difference"},
    )
    problems = run_all(
        options, lambda seed, base: compare(seed, base, options.release, options.staged)
    )
    if not problems:
        print(f"Both builds did the same in {options.count} repositories.")
        return
    groups = defaultdict(list)
    for _, (parts, details) in problems:
        groups[parts].append(details)
    print(f"{len(problems)} of {options.count} repositories ended differently:")
    for parts, times in Counter({parts: len(found) for parts, found in groups.items()}).most_common():
        print(f"  {times:5}  {parts}")
    for parts, found in groups.items():
        for details in found if options.all else found[:1]:
            print(f"\n=== {parts}\n{details if options.all else details[:6000]}")
    sys.exit(1)


if __name__ == "__main__":
    main()
