#!/usr/bin/env python3
"""Check that staged never skips a check that would fail.

Random repositories get a rule with random `inputs`, random edits, and random flags. After each
edit, one run may skip the rule, and a run with `--no-cache` in a copy of the repository may not. Both
have to end the same.

The rule runs this script. It fails when a file that the `inputs` select, as the README describes
them, contains BAD. The matcher here shares nothing with the one in staged, so a pattern that staged
reads differently shows up as a skipped check that fails with `--no-cache`.
"""

import json
import os
import random
import re
import shutil
import subprocess
import sys
import threading
from collections import Counter

from common import arguments, report, run_all

STEPS = 25

# --- the independent matcher ---------------------------------------------------------------------


def braces(text):
    """Expand {a,b}."""
    match = re.search(r"\{([^{}]*,[^{}]*)\}", text)
    if not match:
        return [text]
    return [
        full
        for option in match.group(1).split(",")
        for full in braces(text[: match.start()] + option + text[match.end() :])
    ]


def part_regex(part):
    out = ""
    i = 0
    while i < len(part):
        c = part[i]
        if c == "*":
            out += "[^/]*"
        elif c == "?":
            out += "[^/]"
        elif c == "[" and "]" in part[i + 2 :]:
            end = part.index("]", i + 2)
            out += part[i : end + 1]
            i = end
        else:
            out += re.escape(c)
        i += 1
    return out


def part_matches(part, name, literal):
    if literal and name == part:
        return True
    if part == "*":
        return True
    # A name such as [id] next to a wildcard: `[id]*.ts`.
    readings = [part_regex(part)]
    if literal:
        readings.append(
            part_regex(part.replace("[", "\0").replace("]", "\1"))
            .replace("\0", r"\[")
            .replace("\1", r"\]")
        )
    return any(re.fullmatch(reading, name) for reading in readings)


def parts_match(parts, names, literal, before=""):
    """The pattern matches these names exactly."""
    if not parts:
        return not names
    if parts[0] == "**":
        if not names and all(part == "**" for part in parts):
            # At the end, it needs a name after a star, as in picomatch.
            return not before.endswith("*")
        return any(
            parts_match(parts[1:], names[i:], literal, "**" if i else before)
            for i in range(len(names) + 1)
        )
    return (
        bool(names)
        and part_matches(parts[0], names[0], literal)
        and parts_match(parts[1:], names[1:], literal, parts[0])
    )


def selects(pattern, config, path, ignored_dirs, literal):
    """Whether the pattern of a config in `config` selects the file `path`, as the README says."""
    names = path.split("/")
    base = [name for name in config.split("/") if name]
    if "/" not in pattern:
        if names[: len(base)] != base:
            return False
        below = names[len(base) :]
        hits = [
            i
            for i, name in enumerate(below)
            if any(
                part_matches("*" if option == "**" else option, name, literal)
                for option in braces(pattern)
            )
        ]
        if not hits:
            return False
        # Not in ignored directories, unless the entry matches the name of one, or of a parent.
        for i in range(1, len(below)):
            directory = "/".join(base + below[:i])
            if directory in ignored_dirs:
                if "node_modules" in below[:i] and "node_modules" not in pattern:
                    return False
                return hits[0] < i
        return True
    for option in braces(pattern):
        parts = [part for part in option.split("/") if part not in ("", ".")]
        at = list(base)
        while parts and parts[0] == "..":
            at = at[:-1]
            parts = parts[1:]
        if names[: len(at)] != at:
            continue
        below = names[len(at) :]
        if "node_modules" in names[:-1] and "node_modules" not in pattern:
            continue
        # The file, or a directory that contains it.
        if not parts or any(parts_match(parts, below[: i + 1], literal) for i in range(len(below))):
            return True
    return False


def selected_files(root, spec):
    """Every path of a file that counts, also behind links."""
    parent_mode = spec["config"] == ".."
    repo_name = os.path.basename(root)
    ignored = set(spec["ignored"])
    if parent_mode:
        ignored = {f"{repo_name}/{d}" for d in ignored}
    includes = [p for p in spec["inputs"] if not p.startswith("!")]
    excludes = [p[1:] for p in spec["inputs"] if p.startswith("!")]
    found = []
    # `back` next to the repository is a link to its `src`.
    for pattern in includes:
        if "/back/" in pattern and os.path.isfile(
            os.path.join(root, "src", pattern.split("/back/")[1])
        ):
            found.append("src/" + pattern.split("/back/")[1])
    if parent_mode:
        outside_file = os.path.join(os.path.dirname(root), "outside", "o.ts")
        if (
            os.path.isfile(outside_file)
            and any(selects(p, "", "outside/o.ts", set(), True) for p in includes)
            and not any(selects(p, "", "outside/o.ts", set(), False) for p in excludes)
        ):
            found.append("../outside/o.ts")
    stack = [("", frozenset())]
    while stack:
        directory, seen = stack.pop()
        real = os.path.realpath(os.path.join(root, directory))
        if real in seen:
            continue
        for entry in os.scandir(os.path.join(root, directory)):
            path = f"{directory}/{entry.name}".lstrip("/")
            if entry.name == ".git" or path in spec["repositories"]:
                continue
            if entry.is_dir():
                stack.append((path, seen | {real}))
            else:
                match_path = f"{repo_name}/{path}" if parent_mode else path
                match_cfg = "" if parent_mode else spec["config"]
                if (
                    entry.is_file()
                    and any(selects(p, match_cfg, match_path, ignored, True) for p in includes)
                    and not any(
                        selects(p, match_cfg, match_path, set(), False) for p in excludes
                    )
                ):
                    found.append(path)
    return found


def check(spec_path):
    with open(spec_path) as file:
        spec = json.load(file)
    root = os.environ.get("FUZZ_ROOT", spec["root"])
    for path in selected_files(root, spec):
        with open(os.path.join(root, path)) as file:
            if "BAD" in file.read():
                sys.exit(1)
    sys.exit(0)


# --- random repositories -------------------------------------------------------------------------

FILES = [
    "src/a.ts",
    "src/b.json",
    "src/gen/keep.ts",
    "src/gen/deep/x.ts",
    "src/Up.ts",
    "lib/src/c.ts",
    "app/[id]/page.ts",
    "app/i/page.ts",
    "app/[id].ts",
    "app/d.ts",
    "tsconfig.json",
    "packages/ui/src/d.ts",
    "packages/ui/tsconfig.json",
    "packages/app/src/e.ts",
    "packages/app/tsconfig.json",
]
IGNORED = [
    "dist/index.d.ts",
    "dist/types/a.d.ts",
    "dist/src/s.ts",
    "packages/ui/dist/x.d.ts",
    "packages/app/dist/deep/y.d.ts",
    "node_modules/@acme/ui/a.d.ts",
    "node_modules/x/index.ts",
    "src/local.log",
]
IGNORED_DIRS = ["dist", "packages/ui/dist", "packages/app/dist", "node_modules"]
NAMES = [
    "src",
    "lib",
    "gen",
    "dist",
    "app",
    "packages",
    "ui",
    "types",
    "deep",
    "[id]",
    "node_modules",
    "@acme",
    "i",
]
WILD = ["*", "**", "*", "**", "{src,dist}", "{app,lib}", "s*", "??c", "[a-s]*", "[id]*"]
LAST = [
    "*.ts",
    "*.d.ts",
    "*.json",
    "*.{ts,json}",
    "tsconfig.json",
    "a.ts",
    "*",
    "**",
    "[id].ts",
    "keep.ts",
    "page.ts",
    "[a-c].ts",
    "{src,dist}",
    "src",
    "dist",
    "gen",
    "[id]",
]


def random_exception(rng, config):
    if config == "..":
        return "repo/" + random_exception(rng, "")
    # Exceptions for whole directories, one or more levels down.
    if rng.random() < 0.35:
        start = rng.choice(
            [
                ["dist"],
                ["src"],
                ["src", "gen"],
                ["packages"],
                ["src", "ext"],
                ["lib"],
                ["*"],
                ["packages", "*", "dist"],
                [],
            ]
        )
        if config:
            start = [".."] * len(config.split("/")) + start
        parts = start + [rng.choice(["*", "**"]) for _ in range(rng.randint(1, 3))]
        return "/".join(parts) if len(parts) > 1 else "./" + parts[0]
    return random_pattern(rng, config)


def random_pattern(rng, config):
    if config == "..":
        if rng.random() < 0.25:
            return "outside/o.ts"
        inner = random_pattern(rng, "")
        if "/" not in inner:
            return "repo/" + inner
        if inner.startswith("./"):
            return "repo/" + inner[2:]
        return "repo/" + inner
    if rng.random() < 0.25:
        return rng.choice(
            [
                "*.ts",
                "*.ts",
                "**/*.ts",
                "src/**/*.ts",
                "src",
                "*.json",
                "packages",
                "[a-s]*/[id]/*.ts",
                "app/[id].[jt]s",
            ]
        )
    if rng.random() < 0.3:
        return rng.choice(LAST + NAMES)
    if rng.random() < 0.35:
        # A real path, or the start of one, so that patterns often match something.
        parts = rng.choice(FILES + IGNORED).split("/")
        parts = parts[: rng.randint(1, len(parts))]
        if config and "/".join(parts).startswith(config):
            parts = parts[len(config.split("/")) :] or ["."]
        elif config:
            parts = [".."] * len(config.split("/")) + parts
        if rng.random() < 0.4 and len(parts) > 1 and parts[-2] != "..":
            i = rng.randrange(len(parts))
            if parts[i] != "..":
                parts[i] = rng.choice(["*", "**", parts[i][:1] + "*"])
        text = "/".join(parts)
        return text if "/" in text else "./" + text
    parts = [rng.choice(NAMES if rng.random() < 0.6 else WILD) for _ in range(rng.randint(1, 2))]
    parts.append(rng.choice(LAST))
    if config and rng.random() < 0.5:
        parts = [".."] * rng.randint(1, len(config.split("/"))) + parts
    return "/".join(parts)


FLAGS = [
    [],
    [],
    [],
    ["--hide-unstaged"],
    ["--hide-all"],
    ["--check"],
    ["--concurrent=false"],
    ["--cache"],
    ["--cache", "--concurrent=false"],
    ["--continue-on-error"],
    ["--all"],
    ["--diff", "HEAD"],
]


class Repo:
    def __init__(self, seed, base, staged):
        self.rng = random.Random(seed)
        self.staged = staged
        self.base = str(base)
        rng = self.rng
        self.config = rng.choice(["", "", "", "", "packages/app", ".."])
        self.parent_mode = self.config == ".."
        if self.parent_mode:
            self.work = self.base + "/work"
            self.copy_work = self.base + "/copy_work"
            self.dir = self.work + "/repo"
            self.copy = self.copy_work + "/repo"
        else:
            self.work = self.base
            self.copy_work = None
            self.dir = self.base + "/repo"
            self.copy = self.base + "/copy"
        self.log = []
        self.failed = False
        os.makedirs(self.dir)
        os.makedirs(self.work + "/outside")
        self.git("init", "-q", "-b", "main")
        self.write(".gitignore", "dist\nnode_modules\n*.log\n")
        self.write("../outside/o.ts", "good\n")
        for file in FILES + IGNORED:
            if rng.random() < 0.85:
                self.write(file, "good\n")
        self.repositories = []
        if rng.random() < 0.25:
            place = rng.choice(["src/vendor", "vendor", "lib/dist2"])
            self.write(place + "/v.ts", "good\n")
            self.git("init", "-q", at=place)
            self.repositories.append(place)
        # Links can lead to files that count.
        self.links = rng.random() < 0.5
        for _ in range(rng.choice([1, 1, 2]) if self.links else 0):
            self.random_link()
        os.symlink("repo/src", self.work + "/back")
        self.write_config()
        self.write("trigger.txt", "0\n")
        self.write("packages/app/trigger.txt", "0\n")
        self.add_all()
        self.git("commit", "-q", "-m", "init")

    def git(self, *args, at="", ok=True):
        result = subprocess.run(
            ["git", *args], cwd=os.path.join(self.dir, at), capture_output=True, text=True
        )
        assert result.returncode == 0 or not ok, (args, result.stderr)
        return result.stdout

    def write(self, path, text):
        full = os.path.join(self.dir, path)
        # Never write through a link into another place.
        if os.path.islink(full):
            os.unlink(full)
        try:
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w") as file:
                file.write(text)
        except (NotADirectoryError, FileExistsError, IsADirectoryError):
            return False
        return True

    def add_all(self):
        listed = self.git("ls-files", "-z", "--cached", "--others", "--exclude-standard").split(
            "\0"
        )
        listed = [path for path in listed if path and not path.endswith("/")]
        self.git("add", "--", *sorted(set(listed)))

    def random_link(self):
        rng = self.rng
        name = rng.choice(
            [
                "src/ln.ts",
                "src/ext",
                "lib/ext",
                "app/ln.json",
                "src/b.json",
                "ln",
                "packages/ui/ext",
            ]
        )
        target = rng.choice(
            [
                "lib",
                "app/i",
                "dist/types",
                "src/a.ts",
                "tsconfig.json",
                "../outside",
                "../outside/o.ts",
                "missing.ts",
                "app/i/page.ts",
            ]
        )
        full = os.path.join(self.dir, name)
        if os.path.isdir(full) and not os.path.islink(full):
            return
        if not os.path.isdir(os.path.dirname(full)):
            return
        if os.path.lexists(full):
            os.unlink(full)
        os.symlink(os.path.relpath(os.path.join(self.dir, target), os.path.dirname(full)), full)
        self.log.append(f"link {name} -> {target}")

    def write_config(self):
        rng = self.rng
        present = [file for file in FILES + IGNORED if os.path.isfile(os.path.join(self.dir, file))]

        def useful(pattern):
            if self.parent_mode:
                if pattern == "outside/o.ts":
                    return True
                ignored = {f"repo/{d}" for d in IGNORED_DIRS}
                return any(selects(pattern, "", f"repo/{file}", ignored, True) for file in present)
            return any(
                selects(pattern, self.config, file, set(IGNORED_DIRS), True) for file in present
            )

        def pick(must_match, make=random_pattern):
            for _ in range(200):
                pattern = make(rng, self.config)
                if not must_match or useful(pattern):
                    return pattern
            return "repo/tsconfig.json" if self.parent_mode else "tsconfig.json"

        inputs = [pick(rng.random() < 0.97) for _ in range(rng.choice([1, 1, 2, 2, 3]))]
        for _ in range(rng.choice([0, 0, 0, 1, 1, 2])):
            inputs.append("!" + pick(rng.random() < 0.7, random_exception))
        if not self.parent_mode and rng.random() < 0.05:
            inputs.append(
                "/".join([".."] * (len([n for n in self.config.split("/") if n]) + 1))
                + "/back/"
                + rng.choice(["a.ts", "b.json", "Up.ts"])
            )
        rng.shuffle(inputs)
        self.inputs = inputs
        spec = {
            "root": self.dir,
            "config": self.config,
            "inputs": inputs,
            "ignored": IGNORED_DIRS,
            "repositories": self.repositories,
        }
        self.spec = spec
        with open(self.base + "/spec.json", "w") as file:
            json.dump(spec, file)
        trigger_glob = "repo/trigger.txt" if self.parent_mode else "trigger.txt"
        rules = {
            "check": {
                "files": trigger_glob,
                "check": f"{sys.executable} {os.path.abspath(__file__)} --check {self.base}/spec.json",
                "passFiles": False,
                "inputs": inputs,
            }
        }
        self.has_generator = False
        if rng.random() < 0.3:
            # Keeps its temporary file outside the repository, because the rule can be killed.
            script = f'for f; do if grep -q RAW "$f"; then sed s/RAW/BAD/ "$f" > {self.base}/t.$$ && cat {self.base}/t.$$ > "$f"; fi; done'
            rules["format"] = {
                "files": "repo/*.ts" if self.parent_mode else "*.ts",
                "fix": f"sh -c '{script}' sh",
            }
        if not self.parent_mode and rng.random() < 0.2:
            self.has_generator = True
            rules["generate"] = {
                "files": "trigger.txt",
                "fix": "sh -c 'cp trigger.txt src/gen.ts 2> /dev/null || true'",
                "passFiles": False,
            }
        if not self.parent_mode and self.links and rng.random() < 0.2:
            # A fixer that replaces a file with a link to a directory.
            self.has_generator = True
            link = rng.choice(["src/ext", "src/b.json", "lib/ext"])
            target = rng.choice(["lib", "app/i", "dist/types", "../outside"])
            relative = os.path.relpath(target, os.path.dirname(link))
            script = f"cd $(git rev-parse --show-toplevel) && test -d {os.path.dirname(link)} && test ! -d {link} && rm -f {link} && ln -s {relative} {link}; true"
            rules["link"] = {"files": "trigger.txt", "fix": f"sh -c '{script}'", "passFiles": False}
        if rng.random() < 0.3:
            fail_marker = "repo/.git/fail" if self.parent_mode else ".git/fail"
            rules["other"] = {
                "files": trigger_glob,
                "check": f"test ! -e {fail_marker}",
                "passFiles": False,
            }
        if rng.random() < 0.15:
            rules["repo/*.txt" if self.parent_mode else "*.txt"] = "true"
        names = list(rules)
        rng.shuffle(names)
        self.rules = {name: rules[name] for name in names}
        if self.parent_mode:
            with open(self.work + "/staged.json", "w") as file:
                file.write(json.dumps(self.rules))
        else:
            self.write(
                (self.config + "/" if self.config else "") + "staged.json", json.dumps(self.rules)
            )

    def edit(self):
        rng = self.rng
        action = rng.random()
        file = rng.choice(FILES + IGNORED if rng.random() < 0.8 else FILES)
        text = rng.choice(["good\n", "good\n", "BAD\n", "BAD\n", "good 2\n", "RAW\n"])
        if rng.random() < 0.5:
            # A file that counts, under a name that may lead through a link.
            files = selected_files(self.dir, self.spec)
            if files:
                file = rng.choice(files)
                self.write(file, text)
                self.log.append(f"write {file} {text!r}")
                if rng.random() < 0.4:
                    self.git("add", "--", file, ok=False)
                    self.log.append(f"add {file}")
                    if rng.random() < 0.3:
                        self.write(file, "good\n")
                        self.log.append(f"write {file} good")
                return
        if file == "tsconfig.json" or action < 0.45:
            self.write(file, text)
            self.log.append(f"write {file} {text!r}")
            if file in FILES and rng.random() < 0.6:
                self.git("add", "--", file, ok=False)
                self.log.append(f"add {file}")
                if rng.random() < 0.35:
                    if rng.random() < 0.4:
                        self.delete(file)
                    else:
                        other = rng.choice(["good\n", "BAD\n"])
                        self.write(file, other)
                        self.log.append(f"write {file} {other!r}")
        elif action < 0.6:
            self.delete(file)
        elif action < (0.66 if self.links else 0.61):
            self.random_link()
            if rng.random() < 0.5:
                self.add_all_safely()
        elif action < 0.72:
            flag = rng.choice(["--assume-unchanged", "--no-assume-unchanged"])
            self.git("update-index", flag, "--", file, ok=False)
            self.log.append(f"{flag} {file}")
        elif action < 0.75:
            self.write("../outside/o.ts", text)
            self.log.append(f"write outside {text!r}")
        elif action < 0.8 and self.repositories:
            self.write(self.repositories[0] + "/v.ts", text)
        elif action < 0.85:
            # Fails for a reason that nothing can see.
            fail = self.dir + "/.git/fail"
            if os.path.exists(fail):
                os.unlink(fail)
            else:
                open(fail, "w").close()
        elif action < 0.93:
            self.add_all_safely()
            self.git("commit", "-q", "--allow-empty", "-m", "step", ok=False)
            self.log.append("commit")

    def add_all_safely(self):
        self.git("add", "-u", ok=False)
        self.log.append("add -u")

    def delete(self, file):
        full = os.path.join(self.dir, file)
        if os.path.lexists(full) and not os.path.isdir(full):
            os.unlink(full)
            self.log.append(f"delete {file}")

    def run(self, directory, *args):
        env = dict(os.environ, FUZZ_ROOT=directory)
        if self.parent_mode:
            cwd = os.path.dirname(directory)
            cmd = [self.staged, "--repo-root", directory, "--config", "staged.json", *args]
        else:
            cwd = os.path.join(directory, self.config)
            cmd = [self.staged, *args]
        result = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)
        return result.returncode, result.stdout + result.stderr

    def step(self, number, totals):
        """Edit, run twice, and return a problem or `None`."""
        rng = self.rng
        if self.failed and rng.random() < 0.7:
            self.repair()
        else:
            for _ in range(rng.choice([0, 0, 1, 1, 1, 2])):
                self.edit()
        # Something has to be staged.
        trigger = (self.config + "/" if self.config and not self.parent_mode else "") + "trigger.txt"
        if rng.random() < 0.5 or not self.git("diff", "--cached", "--name-only", "--", trigger):
            text = f"{number}\n"
            if self.has_generator:
                text = rng.choice([text, f"{number} BAD\n"])
            self.write(trigger, text)
            self.git("add", "--", trigger)
        args = rng.choice(FLAGS)
        if self.parent_mode:
            shutil.rmtree(self.copy_work, ignore_errors=True)
            subprocess.run(["cp", "-a", self.work, self.copy_work], check=True)
        else:
            shutil.rmtree(self.copy, ignore_errors=True)
            subprocess.run(["cp", "-a", self.dir, self.copy], check=True)
        self.log.append(f"run {' '.join(args)}")
        code, output = self.run(self.dir, *args)
        control_args = [arg for arg in args if arg != "--cache"]
        control, control_output = self.run(self.copy, *control_args, "--no-cache")
        self.failed = control != 0
        if "invalid entry" in output:
            # The inputs reach outside the repository.
            totals["invalid"] += 1
            return None
        skipped = any(
            line.split("✓ ")[1].split(" (")[0].split(": ")[-1] == "check"
            for line in output.splitlines()
            if "already passed" in line and "✓ " in line
        )
        totals["pairs"] += 1
        totals["skipped"] += skipped
        totals["failed"] += self.failed
        check_failed = any(
            "spec.json` failed (exit code 1" in line for line in control_output.splitlines()
        )
        # Without a backup/rollback (`--all`, `--diff`, `--no-stash`, or `--no-revert`) and
        # without `--continue-on-error` or serial execution, a sibling failure can cancel a
        # parallel `format` writer mid-flight, so how far `format` wrote into working-tree `*.ts`
        # files before termination is timing-dependent. Only mask `*.ts` working-tree diffs when
        # `format` actually started and did not finish cleanly in both runs; keep checking the Git
        # index and every non-`.ts` file strictly.
        no_revert = any(flag in args for flag in ("--all", "--diff", "--no-stash", "--no-revert"))
        format_started = self.rule_logged(output, "▶", "format") or self.rule_logged(
            control_output, "▶", "format"
        )
        format_passed_both = self.rule_logged(output, "✓", "format") and self.rule_logged(
            control_output, "✓", "format"
        )
        format_interrupted = (
            code != 0
            and no_revert
            and "--check" not in args
            and "--concurrent=false" not in args
            and "--continue-on-error" not in args
            and "format" in self.rules
            and format_started
            and not format_passed_both
        )
        problem = None
        if skipped and check_failed and code == 0:
            problem = "the skipped check fails"
        elif "--cache" in args and "✓ other" in output and "✖ other" in control_output:
            # `--cache` cannot notice why `other` fails, and the README says so.
            return None
        elif self.has_generator:
            # In parallel, the check can read the generated file before or after it changes.
            return None
        elif code != control:
            problem = f"exit {code} instead of {control}"
        elif format_interrupted:
            if self.non_format_state(self.dir) != self.non_format_state(self.copy):
                problem = "the files differ"
        elif self.state(self.dir) != self.state(self.copy):
            problem = "the files differ"
        if problem is None:
            return None
        return "\n".join(
            [
                f"step {number}: {problem}",
                f"inputs {self.inputs} in {self.config!r}",
                f"rules {json.dumps(self.rules)}",
                f"log: {'; '.join(self.log[-14:])}",
                f"--- output\n{output[-1200:]}",
                f"--- with --no-cache\n{control_output[-1200:]}",
            ]
        )

    def repair(self):
        """Fix what failed, so that the next run passes and later runs can skip."""
        for file in selected_files(self.dir, self.spec):
            with open(os.path.join(self.dir, file)) as content:
                text = content.read()
            if "BAD" in text or "RAW" in text:
                self.write(file, "good\n")
            if not file.startswith("../"):
                self.git("add", "--", file, ok=False)
        fail = self.dir + "/.git/fail"
        if os.path.exists(fail):
            os.unlink(fail)
        self.log.append("repair")

    @staticmethod
    def rule_logged(output, mark, rule):
        prefix = f"{mark} "
        for line in output.splitlines():
            if line.startswith(prefix):
                label = line[len(prefix) :].split(" (", 1)[0].split(": ")[-1]
                if label == rule:
                    return True
        return False

    @staticmethod
    def state(directory):
        return [
            subprocess.run(["git", *args], cwd=directory, capture_output=True, text=True).stdout
            for args in (["status", "--porcelain=v1", "-z", "-uall"], ["diff"])
        ]

    @staticmethod
    def mask_format_status(status_raw):
        """Normalize porcelain-v1 `-z` status so only unstaged content edits (`M`) on tracked
        `*.ts` files are ignored. Staged statuses, deletions, untracked files, and all non-`.ts`
        entries remain exact."""
        parts = status_raw.split("\0")
        masked = []
        i = 0
        while i < len(parts):
            entry = parts[i]
            if not entry:
                i += 1
                continue
            xy, path = entry[:2], entry[3:]
            has_orig = xy[0] in ("R", "C") or xy[1] in ("R", "C")
            if path.endswith(".ts") and xy == " M":
                # Clean vs unstaged-modified tracked `.ts` file: omit so both compare equal.
                i += 2 if has_orig else 1
                continue
            if path.endswith(".ts") and xy != "??" and xy[0] != " " and xy[1] in (" ", "M"):
                entry = f"{xy[0]}* {path}"
            masked.append(entry)
            if has_orig:
                i += 1
                if i < len(parts):
                    masked.append(parts[i])
            i += 1
        return "\0".join(masked)

    @staticmethod
    def non_format_state(directory):
        """Compare everything `format` cannot touch: index diff, non-`.ts` diffs, and status
        with only tracked `*.ts` working-tree content edits masked."""
        status_raw = subprocess.run(
            ["git", "status", "--porcelain=v1", "-z", "-uall"],
            cwd=directory,
            capture_output=True,
            text=True,
        ).stdout
        index_diff = subprocess.run(
            ["git", "diff", "--cached"], cwd=directory, capture_output=True, text=True
        ).stdout
        wt_diff = subprocess.run(
            ["git", "diff", "--", ".", ":(exclude)*.ts"],
            cwd=directory,
            capture_output=True,
            text=True,
        ).stdout
        return [Repo.mask_format_status(status_raw), index_diff, wt_diff]


def verify_mask_format_status():
    """Deterministic self-check for `Repo.mask_format_status`."""
    mask = Repo.mask_format_status
    # Clean vs unstaged-modified tracked `.ts` file must compare equal.
    assert mask("") == mask(" M app.ts\0")
    assert mask(" M other.json\0") == mask(" M app.ts\0 M other.json\0")
    # Staged `.ts` file with vs without unstaged edit must compare equal while preserving staged col.
    assert mask("M  app.ts\0") == mask("MM app.ts\0")
    assert mask("M  app.ts\0") != mask("A  app.ts\0")
    # Untracked `.ts`, deleted `.ts`, and non-`.ts` changes remain distinct.
    assert mask("") != mask("?? app.ts\0")
    assert mask("") != mask(" D app.ts\0")
    assert mask("") != mask(" M other.json\0")
    assert mask("R  new.ts\0old.ts\0") == mask("RM new.ts\0old.ts\0")


def main():
    verify_mask_format_status()
    options = arguments(__doc__, count=200)
    totals, lock = Counter(), threading.Lock()

    def compare(seed, base):
        repo = Repo(seed, base, options.staged)
        counts = Counter()
        try:
            for number in range(1, STEPS + 1):
                problem = repo.step(number, counts)
                if problem or counts["invalid"]:
                    return problem
            return None
        finally:
            with lock:
                totals.update(counts)

    problems = run_all(options, compare)
    if options.count >= 50 and totals["skipped"] < totals["pairs"] / 20:
        # Without skips, there is nothing to find.
        sys.exit(f"Only {totals['skipped']} of {totals['pairs']} runs skipped the check.")
    report(
        options,
        problems,
        f"{totals['pairs']} runs ended like with --no-cache. "
        f"{totals['skipped']} skipped the check, and {totals['failed']} failed",
    )


if __name__ == "__main__":
    if sys.argv[1:2] == ["--check"]:
        check(sys.argv[2])
    main()
