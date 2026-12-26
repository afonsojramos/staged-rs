#!/usr/bin/env python3
"""Run staged and lint-staged on the same random repositories and compare how they end.

Both get the same lint-staged config, files, and flags. Everything a user could notice has to be
equal: whether the run succeeds, the index, the files and their modes, and the commit.

The repositories leave out what the two do differently on purpose:

- Files after `git add -N`. lint-staged refuses to run.
- A file that is deleted or replaced with a link next to a staged version. When a task changes such
  a file, lint-staged can drop or commit the unstaged version. staged reports a conflict.
- Line endings that Git converts. lint-staged can change them in files that no task touched.
- `git commit <paths>` with tasks that run `git add`. lint-staged leaves the fix out of the index.
- `--stash` with `--all` or `--diff` when nothing is changed. lint-staged then fails, because Git has
  nothing to put into the stash.
- `--hide-unstaged` or `--hide-all` without a backup, so with `--no-stash`, `--all`, or `--diff`.
  lint-staged then hides nothing, but still restores what it did not hide.
- A file that only has unstaged changes, with `--all` or `--diff`. When a task changes such a file,
  lint-staged stages it with everything the user changed. staged does not stage it.
- `git commit <paths>` with `--all` or `--diff`. lint-staged also commits files that a task changed
  and that are not among the paths, and stages them for the next commit. staged does neither.
- With `--diff-filter`, lint-staged calls a commit empty when no file matches it any more. Without
  it, deleted files do not count. staged only looks at the commit.
- A task that writes a new file in the place of a deleted one, and then fails. staged keeps the file.
- A file after `git rm --cached` with `--hide-unstaged` or `--hide-all`. lint-staged deletes it from
  the disk, also when the run succeeds.
- `--fail-on-changes` with a task that stages what the user left unstaged. lint-staged counts that
  as a change, although no file changed.

When unstaged changes conflict with a fix, only the failure is compared. lint-staged writes conflict
markers into the files. staged leaves the files whole and saves a patch.
"""

import json
import os
import random
import shutil
import stat
import subprocess
from pathlib import Path

from common import NODE, NODE_MODULES, arguments, git, report, run_all, write

NAMES = [
    "a.ts",
    "b.ts",
    "c.md",
    "src/d.ts",
    "src/e e.ts",
    "src/deep/f.md",
    "é.ts",
    "[id].ts",
    "run.sh",
]
GENERATED = "src/generated.ts"

# What a task does to its files. A temporary file stays inside `.git`, because a task that is
# killed leaves it behind.
FOR_EACH = (
    'sh -c \'for f; do test ! -e "$f" || {{ {} "$f" > .git/new && cat .git/new > "$f"; }}; done\' sh'
)
TASKS = [
    "true",
    FOR_EACH.format("sed 1s/^/T/"),
    FOR_EACH.format("sed s/staged/fixed/"),
    FOR_EACH.format("sed s/line/LINE/"),
    FOR_EACH.format("tail -n 1"),
    "sh -c 'for f; do test ! -e \"$f\" || chmod +x \"$f\"; done' sh",
    f"sh -c 'echo generated > {GENERATED}'",
    "sh -c 'echo new > created.ts'",
    "sh -c 'exit 3'",
    # Compares contents. `git diff-files` also counts a file that was rewritten without a change, but
    # only when that happened in a later second.
    "sh -c 'git --no-optional-locks diff --quiet || exit 3'",
]
STAGING_TASKS = ["git add", "sh -c 'git add -u'"]
FLAGS = [
    ("--hide-unstaged", 0.2),
    ("--hide-all", 0.2),
    ("--no-stash", 0.15),
    ("--no-revert", 0.15),
    ("--fail-on-changes", 0.15),
    ("--allow-empty", 0.25),
    ("--continue-on-error", 0.15),
    ("--no-hide-partially-staged", 0.1),
    ("--relative", 0.2),
    ("--diff-filter=AM", 0.1),
    ("--diff-filter=ACMRD", 0.1),
]


class Case:
    """A random repository, and how to run a tool in it. The same seed gives the same case."""

    def __init__(self, seed, base):
        rng = random.Random(seed)
        self.repo = base / "repo"
        self.config = base / "config.json"
        self.repo.mkdir(parents=True)
        git(self.repo, "init", "-q", "-b", "main")

        contents = {}
        committed = rng.sample(NAMES, rng.randint(3, len(NAMES)))
        for name in committed:
            contents[name] = self.lines(rng, "base")
            write(self.repo / name, contents[name])
        write(self.repo / GENERATED, ["old"])
        write(self.repo / ".gitignore", ["ignored/"])
        git(self.repo, "add", "--", ".gitignore", GENERATED, *committed)
        git(self.repo, "commit", "-q", "-m", "init")

        kept = False
        for name in NAMES:
            action = rng.random()
            if action < 0.5:
                contents[name] = self.edit(rng, contents.get(name, []), "staged")
                write(self.repo / name, contents[name])
                git(self.repo, "add", "--", name)
            elif action < 0.55 and name in contents:
                git(self.repo, "rm", "-q", "--", name)
                del contents[name]
            elif action < 0.6 and name in contents:
                moved = name.replace(".", "-moved.", 1)
                git(self.repo, "mv", "--", name, moved)
                contents[moved] = contents.pop(name)
            elif action < 0.64 and name in contents:
                git(self.repo, "rm", "-q", "--cached", "--", name)
                write(self.repo / name, self.edit(rng, contents.pop(name), "kept"))
                kept = True
        source = rng.choices(["staged", "--all", "--diff=HEAD"], [8, 1, 1])[0]
        staged = git(self.repo, "diff", "--cached", "--name-only", "-z").split("\0")
        for name in contents:
            if rng.random() < 0.4 and (source == "staged" or name in staged):
                write(self.repo / name, self.edit(rng, contents[name], "unstaged"))
        for name in ["untracked.ts", "ignored/x.ts"]:
            if rng.random() < 0.3:
                write(self.repo / name, ["untracked"])

        self.mode = rng.choice(
            ["direct", "direct", "commit", "commit -a", "commit -i", "commit --only"]
        )
        self.paths = sorted(rng.sample(sorted(contents), min(2, len(contents))))
        self.rules = {pattern: rng.sample(TASKS, rng.randint(1, 2)) for pattern in ["*.ts", "*.md"]}
        # Without concurrency, no result depends on timing.
        self.flags = ["--concurrent", "false"]
        self.flags += [flag for flag, probability in FLAGS if rng.random() < probability]
        if self.mode == "commit --only":
            source = "staged"
        if source != "staged":
            self.flags.append(source)
        if any(flag.startswith("--diff-filter") for flag in self.flags):
            self.flags.append("--allow-empty")
        elif source == "--all" and self.mode == "direct" and rng.random() < 0.5:
            if not git(self.repo, "diff", "--cached", "--name-only", "--diff-filter=D"):
                self.flags.append("--no-allow-empty")
        has_backup = "--no-stash" not in self.flags and source == "staged"
        is_changed = git(self.repo, "status", "--porcelain", "--untracked-files=no") != ""
        if source != "staged" and rng.random() < 0.5 and is_changed:
            self.flags.append("--stash")
            has_backup = True
        if kept or not has_backup:
            self.flags = [
                flag for flag in self.flags if flag not in ("--hide-unstaged", "--hide-all")
            ]
        if (
            "--fail-on-changes" not in self.flags
            and self.mode != "commit --only"
            and rng.random() < 0.3
        ):
            self.rules["*.ts"].append(rng.choice(STAGING_TASKS))
        self.config.write_text(json.dumps(self.rules))

    @staticmethod
    def lines(rng, word):
        return [f"line{number} {word}" for number in range(rng.choice([1, 3, 12]))]

    @classmethod
    def edit(cls, rng, lines, word):
        lines = list(lines) or cls.lines(rng, word)
        match rng.choice(["first", "last", "append", "prepend", "drop"]):
            case "first":
                lines[0] = f"first {word}"
            case "last":
                lines[-1] = f"last {word}"
            case "append":
                lines.append(f"end {word}")
            case "prepend":
                lines.insert(0, f"start {word}")
            case "drop" if len(lines) > 1:
                lines.pop(rng.randrange(len(lines)))
        return lines

    def run(self, command):
        command = [*command, "-c", str(self.config), *self.flags]
        if self.mode == "direct":
            return subprocess.run(command, cwd=self.repo, capture_output=True, text=True)
        # Through a hook, where Git passes its own temporary index.
        hook = self.config.with_name("pre-commit")
        hook.write_text("#!/bin/sh\nexec " + " ".join(f"'{word}'" for word in command) + "\n")
        hook.chmod(0o755)
        # Not written in place: a process that another thread starts meanwhile inherits the open
        # file for a moment, and Linux does not run a file that is open for writing.
        (self.repo / ".git/hooks").mkdir(exist_ok=True)
        subprocess.run(["cp", hook, self.repo / ".git/hooks/pre-commit"], check=True)
        paths = ["--", *self.paths] if self.mode in ("commit -i", "commit --only") else []
        commit = ["git", *self.mode.split(), "-q", "-m", "fuzz", *paths]
        return subprocess.run(commit, cwd=self.repo, capture_output=True, text=True)

    def state(self):
        files = {}
        for directory, names, found in os.walk(self.repo):
            if ".git" in names:
                names.remove(".git")
            for name in found:
                path = Path(directory, name)
                files[str(path.relative_to(self.repo))] = (
                    bool(path.stat().st_mode & stat.S_IXUSR),
                    path.read_text(),
                )
        return {
            "files": files,
            "index": git(self.repo, "ls-files", "--stage"),
            "commit": git(self.repo, "rev-parse", "HEAD^{tree}"),
        }


def compare(seed, base, staged):
    ends = {}
    for name, command in {
        "staged": [staged],
        "lint-staged": [NODE, str(NODE_MODULES / "lint-staged/bin/lint-staged.js")],
    }.items():
        shutil.rmtree(base, ignore_errors=True)
        case = Case(seed, base)
        deletes = git(case.repo, "diff", "--cached", "--name-only", "--diff-filter=D") != ""
        result = case.run(command)
        ends[name] = (
            dict(case.state(), succeeds=result.returncode == 0),
            result.stdout + result.stderr,
        )
    ours, theirs = ends["staged"][0], ends["lint-staged"][0]
    if deletes and ours["succeeds"] and "prevented an empty git commit" in ends["lint-staged"][1]:
        return None
    conflict = "Failed to restore unstaged changes" in ends["lint-staged"][1]
    compared = ["succeeds"] if conflict else list(ours)
    different = [key for key in compared if ours[key] != theirs[key]]
    if not different:
        return None
    lines = [f"{case.mode} {' '.join(case.flags)} {json.dumps(case.rules)} paths {case.paths}"]
    for key in different:
        if key == "files":
            for path in sorted({*ours[key], *theirs[key]}):
                if ours[key].get(path) != theirs[key].get(path):
                    lines.append(
                        f"{path}: staged {ours[key].get(path)}, lint-staged {theirs[key].get(path)}"
                    )
        else:
            lines.append(f"{key}:\n  staged      {ours[key]!r}\n  lint-staged {theirs[key]!r}")
    lines += [f"--- {name}\n{output[-1200:]}" for name, (_, output) in ends.items()]
    return "\n".join(lines)


if __name__ == "__main__":
    options = arguments(__doc__, count=200)
    problems = run_all(options, lambda seed, base: compare(seed, base, options.staged))
    report(options, problems, f"{options.count} repositories ended like with lint-staged")
