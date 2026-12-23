#!/usr/bin/env python3
"""Run staged and lint-staged on random monorepos and compare which commands run where.

Every directory can have a config, and both tools start in a random directory. Each command writes
down its rule, its working directory, and the files it gets. Both tools have to write down the same,
and succeed or fail alike.

What the two do differently on purpose is explained in `crates/staged-cli/src/discovery.rs`. Here it
means:

- Both start in the root when a config can be above the directory where they start and another one
  below. lint-staged then also checks files outside that directory.
- A pattern that starts with `../` only appears when there is no other config, and both tools start
  in the directory of that config or below. In lint-staged, such a config takes files away from the
  others, and applies its other patterns to them too.
- A manifest without rules is always next to another config.
- A link has the extension of the file that it leads to, and is no manifest. lint-staged looks at the
  name of that file.
"""

import json
import os
import random
import shlex
import subprocess
from pathlib import Path

from common import NODE, NODE_MODULES, arguments, git, report, run_all, write

DIRECTORIES = [".", "a", "a/x", "a/x/deep", "b", "b y"]
PATTERNS = ["*.ts", "*.md", "**/*.ts", "x/*.ts", "deep/**", "./*.md", "*", "!(*.md)", "a/**/*.ts"]
OUTSIDE = ["../*.ts", "../**/*.md", "../../*.md", "../b/*", "../x/*.ts"]
NAMES = [".lintstagedrc.json", ".lintstagedrc", "package.json", "lint-staged.config.mjs"]


def inside(directory, parent):
    return parent == "." or directory == parent or directory.startswith(f"{parent}/")


class Case:
    def __init__(self, seed, base):
        rng = random.Random(seed)
        self.root = base
        self.repo = base / "repo"
        self.log = base / "log"
        self.repo.mkdir(parents=True)
        git(self.repo, "init", "-q", "-b", "main")
        git(self.repo, "commit", "-q", "--allow-empty", "-m", "init")

        directories = rng.sample(DIRECTORIES, rng.randint(2, len(DIRECTORIES)))
        for directory in directories:
            for name in rng.sample(["one.ts", "two.ts", "three.md"], rng.randint(1, 3)):
                write(self.repo / directory / name, ["content"])
        configured = rng.sample(DIRECTORIES, rng.choice([0, 1, 1, 1, 2, 3, 4]))
        reaches_outside = len(configured) == 1 and rng.random() < 0.5
        above = not configured and rng.random() < 0.5
        for directory in configured:
            patterns = rng.sample(PATTERNS, rng.randint(1, 3))
            if reaches_outside:
                patterns.append(rng.choice(OUTSIDE))
            self.write_config(rng, self.repo / directory, directory, patterns)
        if above:
            self.write_config(rng, base, "above", rng.sample(PATTERNS, 2))
        git(self.repo, "add", "--", *sorted(os.listdir(self.repo))[1:])
        if configured and rng.random() < 0.2:
            directory = self.repo / rng.choice(configured)
            for name in NAMES:
                git(directory, "rm", "-q", "--cached", "--ignore-unmatch", "--", name)

        self.start = rng.choice(["."] + directories)
        mixed = any(self.start != d and inside(self.start, d) for d in configured) and any(
            self.start != d and inside(d, self.start) for d in configured
        )
        if mixed:
            self.start = "."
        if reaches_outside and not inside(self.start, configured[0]):
            self.start = configured[0]
        self.flags = ["--concurrent", "false"]
        self.cwd = self.repo / self.start
        if rng.random() < 0.3:
            self.flags += ["--cwd", rng.choice([str(self.cwd), self.start])]
            self.cwd = self.repo
        if rng.random() < 0.3:
            self.flags.append("--relative")

    def write_config(self, rng, directory, label, patterns):
        """A config that is a link, a function, or a plain file, but always means the same."""
        rules = {pattern: self.command(f"{label} {pattern}") for pattern in patterns}
        name = rng.choice(NAMES)
        if name.endswith(".mjs"):
            text = json.dumps(rules)
            if rng.random() < 0.5:
                # A function sees the working directory of lint-staged itself, so it does not use
                # its own.
                text = ",".join(
                    f"{json.dumps(pattern)}: (files) => {json.dumps(command + ' ')}"
                    " + files.map((file) => JSON.stringify(file)).join(' ')"
                    for pattern, command in rules.items()
                )
                text = f"{{{text}}}"
            text = f"export default {text}"
        else:
            text = json.dumps({"lint-staged": rules} if name == "package.json" else rules)
        directory.mkdir(parents=True, exist_ok=True)
        if name.count(".") > 1 and rng.random() < 0.3:
            write(directory / f".config/real-{name}", [text])
            (directory / name).symlink_to(f".config/real-{name}")
        else:
            write(directory / name, [text])
        if name != "package.json" and rng.random() < 0.3:
            manifest = {"name": label, "devDependencies": {"lint-staged": "17.7.1"}}
            write(directory / "package.json", [json.dumps(manifest)])

    def command(self, label):
        script = f'printf "%s|%s|%s\\n" "$0" "$PWD" "$*" >> {shlex.quote(str(self.log))}'
        return f"sh -c '{script}' \"{label}\""

    def run(self, command):
        self.log.unlink(missing_ok=True)
        result = subprocess.run(
            [*command, *self.flags], cwd=self.cwd, capture_output=True, text=True
        )
        ran = self.log.read_text().splitlines() if self.log.exists() else []
        return {"succeeds": result.returncode == 0, "ran": sorted(ran)}, result.stderr


def compare(seed, base, staged):
    case = Case(seed, base)
    ours, our_output = case.run([staged])
    lint_staged = [NODE, str(NODE_MODULES / "lint-staged/bin/lint-staged.js")]
    theirs, their_output = case.run(lint_staged)
    if ours == theirs:
        return None
    configs = {
        str(path.relative_to(base)): path.read_text().strip()
        for name in NAMES
        for path in base.rglob(name)
        if "node_modules" not in path.parts
    }
    lines = [f"in {case.start}: {' '.join(case.flags)}"]
    lines += [f"{path}: {text}" for path, text in sorted(configs.items())]
    lines.append(git(case.repo, "ls-files").replace("\n", " "))
    for name, end in {"staged": ours, "lint-staged": theirs}.items():
        lines.append(f"{name}: succeeds {end['succeeds']}")
        lines += [f"  {line}" for line in end["ran"]]
    lines += [f"--- staged\n{our_output[-800:]}", f"--- lint-staged\n{their_output[-800:]}"]
    return "\n".join(lines)


if __name__ == "__main__":
    options = arguments(__doc__, count=200)
    problems = run_all(options, lambda seed, base: compare(seed, base, options.staged))
    report(options, problems, f"{options.count} monorepos were checked like with lint-staged")
