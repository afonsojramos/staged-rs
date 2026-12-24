#!/usr/bin/env python3
"""Run staged and lint-staged on random monorepos and compare which commands run where.

Every directory can have a config, and both tools start in a random directory. Each command writes
down its rule, its working directory, and the files it gets. Both tools have to write down the same,
and succeed or fail alike. A config can be new, ignored, broken, or next to another one, and
JavaScript configs can have their rules from anywhere.

What the two do differently on purpose is explained in `crates/staged-cli/src/discovery.rs`. Here it
means:

- Both start in the root when a config can be above the directory where they start and another one
  below, or next to the one above. lint-staged then also checks files outside that directory.
- In lint-staged, a file has one config: the closest one, or the first one with a pattern that starts
  with `../` when that comes before it. In staged, both match the file, and so do such patterns of
  all other configs.
- A manifest without rules is always next to another config.
- When there is a broken config, the closest directory of a staged file also has one that works.
- When the values of a config are wrong, no code computes them. staged does not notice wrong values in
  a program that it does not have to load.
- A link has the extension of the file that it leads to, and is no manifest. lint-staged looks at the
  name of that file.
"""

import json
import os.path
import random
import shlex
import subprocess
from pathlib import Path

from common import NODE, NODE_MODULES, arguments, git, report, run_all, write

DIRECTORIES = [".", "a", "a/x", "a/x/deep", "a_b", "b", "b y", "Z"]
# These never have a staged file.
OTHER_DIRECTORIES = ["c", "a/c", "b/c/d"]
PATTERNS = ["*.ts", "*.md", "**/*.ts", "x/*.ts", "deep/**", "./*.md", "*", "!(*.md)", "a/**/*.ts"]
OUTSIDE = ["../*.ts", "../**/*.md", "../../*.md", "../b/*", "../x/*.ts", "../../**/*.ts"]
NAMES = ["package.json", ".lintstagedrc"]
NAMES += [f".lintstagedrc.{ending}" for ending in ["json", "yaml", "mjs", "cjs", "js", "ts"]]
NAMES += [f"lint-staged.config.{ending}" for ending in ["mjs", "cjs", "js", "mts"]]
SCRIPTS = (".mjs", ".cjs", ".js", ".ts", ".mts")
BROKEN = ["throw new Error('broken')", "not a program", "export default undefined", "export {}"]
BROKEN += ["import 'no-such-package'\nexport default {}", "const up = '../*'\nthrow up"]
WRONG = ["{}", "{ '*.ts': null }", "{ '*': ['a', [['b']]] }", "{ '*.md': true, '*': 'a' }"]
# The order of `localeCompare`, which only looks at the case of letters in equal paths.
ORDER = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz"


def inside(directory, parent):
    return parent == "." or directory == parent or directory.startswith(f"{parent}/")


def order(path):
    return -path.count("/"), [ORDER.index(char) for char in path.lower()], path.swapcase()


class Case:
    def __init__(self, seed, base):
        rng = random.Random(seed)
        self.root = base
        self.repo = base / "repo"
        self.log = base / "log"
        self.repo.mkdir(parents=True)
        git(self.repo, "init", "-q", "-b", "main")
        write(self.repo / ".git/info/exclude", ["node_modules"])
        places = DIRECTORIES + OTHER_DIRECTORIES
        configured = rng.sample(places, rng.choice([0, 1, 1, 1, 2, 3, 4]))
        for directory in OTHER_DIRECTORIES:
            if directory not in configured and rng.random() < 0.3:
                self.write_broken(rng, self.repo / directory)
        if rng.random() < 0.05:
            directory = rng.choice(OTHER_DIRECTORIES)
            write(self.repo / directory / rng.choice(["lint-staged.config.mjs", ".lintstagedrc.js"]), [
                f"export default {rng.choice(WRONG)};"
            ])
        git(self.repo, "add", "--all")
        git(self.repo, "commit", "-q", "--allow-empty", "-m", "init")

        directories = rng.sample(DIRECTORIES, rng.randint(2, len(DIRECTORIES)))
        for directory in directories:
            for name in rng.sample(["one.ts", "two.ts", "three.md"], rng.randint(1, 3)):
                write(self.repo / directory / name, ["content"])
        above = not configured and rng.random() < 0.5
        reaching = rng.sample(configured, min(len(configured), rng.choice([0, 0, 1, 1, 1, 2])))
        self.configs = {}
        # The config of each rule, and the rules with a function.
        self.rules = {}
        self.functions = set()
        with_two, with_broken = [], []
        for directory in configured:
            patterns = rng.sample(PATTERNS, rng.randint(1, 3))
            if directory in reaching:
                patterns = patterns[rng.randint(0, len(patterns)) :]
                patterns += rng.sample(OUTSIDE, rng.randint(1, 2))
            self.write_config(rng, self.repo / directory, directory, patterns)
            if directory not in reaching and rng.random() < 0.1:
                self.write_config(rng, self.repo / directory, f"{directory} too", ["*"])
                with_two.append(directory)
            if rng.random() < 0.15:
                self.write_broken(rng, self.repo / directory)
                with_broken.append(directory)
        if above:
            self.write_config(rng, base, "above", rng.sample(PATTERNS, 2))

        can_miss = [
            path for path in self.configs if (os.path.dirname(path) or ".") not in with_broken
        ]
        ignored = [path for path in can_miss if rng.random() < 0.07]
        with (self.repo / ".git/info/exclude").open("a") as exclude:
            exclude.writelines(f"/{path}\n" for path in ignored)
        git(self.repo, "add", "--all")
        left_out = list(ignored)
        for path in self.configs:
            if path in ignored:
                continue
            state = rng.random()
            if state < 0.15:
                git(self.repo, "rm", "-q", "--cached", "--", path)
            elif state < 0.2 and path in can_miss:
                git(self.repo, "update-index", "--skip-worktree", "--", path)
                left_out.append(path)

        self.start = rng.choice(["."] + directories)
        others = [d for d in configured if d != self.start]
        above = [d for d in others if inside(self.start, d)]
        if above and any(inside(d, self.start) or d in with_two for d in others):
            self.start = "."
        # What lint-staged finds, in its order.
        up = [os.path.normpath(self.start + "/.." * level) for level in range(4)]
        nearest = next((d for d in up if d in configured), None)
        self.found = [
            path
            for path in self.configs
            if (path not in left_out and inside(os.path.dirname(path) or ".", self.start))
            or (os.path.dirname(path) or ".") == nearest
        ]
        self.found.sort(key=order)
        self.reaching = min(
            (self.found.index(self.rules[rule]) for rule in self.rules
             if " .." in rule and self.rules[rule] in self.found),
            default=None,
        )
        self.flags = ["--concurrent", "false"]
        self.cwd = self.repo / self.start
        if rng.random() < 0.3:
            self.flags += ["--cwd", rng.choice([str(self.cwd), self.start])]
            self.cwd = self.repo
        if rng.random() < 0.3:
            self.flags.append("--relative")

    def write_config(self, rng, directory, label, patterns):
        """A config in any format. It can be a link, a program, or a plain file."""
        rules = {pattern: self.command(f"{label} {pattern}") for pattern in patterns}
        names = [name for name in NAMES if not (directory / name).exists()]
        name = rng.choice(names)
        directory.mkdir(parents=True, exist_ok=True)
        if name.endswith(SCRIPTS):
            has_functions = rng.random() < 0.5
            if has_functions:
                self.functions.update(f"{label} {pattern}" for pattern in patterns)
            text = self.program(rng, rules, has_functions, is_module=not name.endswith(".cjs"))
        else:
            text = json.dumps({"lint-staged": rules} if name == "package.json" else rules)
        if name.count(".") > 1 and rng.random() < 0.3:
            write(directory / f".config/real-{name}", [text])
            (directory / name).symlink_to(f".config/real-{name}")
        else:
            write(directory / name, [text])
        if directory != self.root:
            path = str((directory / name).relative_to(self.repo))
            self.configs[path] = text
            self.rules.update({f"{label} {pattern}": path for pattern in patterns})
        if name != "package.json" and rng.random() < 0.3 and "package.json" in names:
            manifest = {"name": label, "devDependencies": {"lint-staged": "17.7.1"}}
            if rng.random() < 0.3:
                manifest["lint-staged"] = rng.choice([None, False, 0, ""])
            write(directory / "package.json", [json.dumps(manifest)])

    def program(self, rng, rules, has_functions, is_module):
        """The text of a JavaScript config. Not every text shows what its rules are."""
        value = json.dumps(rules)
        if has_functions:
            # A function sees the working directory of lint-staged itself.
            value = ",".join(
                f"{json.dumps(pattern)}: (files) => {json.dumps(command + ' ')}"
                " + [process.cwd(), ...files].map((file) => JSON.stringify(file)).join(' ')"
                for pattern, command in rules.items()
            )
            value = f"{{{value}}}"
        export = "export default" if is_module else "module.exports ="
        form = rng.choice(["plain", "plain", "computed", "variable", "package", "spread"])
        if form == "plain":
            return f"// It's a config.\n{export} {value};"
        if form == "computed":
            keys = value.replace('"..', '["." + "." + "').replace('": (', '"]: (')
            if '["' in keys and "=>" in keys and keys.count('["') == keys.count('"]:'):
                return f"{export} {keys};"
        if form in ("package", "spread"):
            package = self.repo / "node_modules/shared"
            name = f"rules{len(list(package.glob('*')))}.mjs"
            write(package / name, [f"export const rules = {value};"])
            write(self.root / "node_modules/shared" / name, [f"export const rules = {value};"])
            load = f"import {{ rules }} from 'shared/{name}'"
            if not is_module:
                load = f"const {{ rules }} = require('shared/{name}')"
            return f"{load}\n{export} {'rules' if form == 'package' else '{ ...rules }'};"
        return f"const config = {value};\n{export} config;"

    def write_broken(self, rng, directory):
        names = [name for name in NAMES if not (directory / name).exists()]
        if len(names) < len(NAMES):
            # Node.js would load no config next to it.
            names = [name for name in names if name != "package.json"]
        name = rng.choice(names)
        text = rng.choice(BROKEN) if name.endswith(SCRIPTS) else rng.choice(["{", '{ "../*": '])
        write(directory / name, [text])

    def command(self, label):
        script = f'(printf "%s|" "$0" "$PWD" "$@"; echo) >> {shlex.quote(str(self.log))}'
        return f"sh -c '{script}' \"{label}\""

    def run(self, command):
        self.log.unlink(missing_ok=True)
        result = subprocess.run(
            [*command, *self.flags], cwd=self.cwd, capture_output=True, text=True
        )
        ran = self.log.read_text().splitlines() if self.log.exists() else []
        return {"succeeds": result.returncode == 0, "ran": sorted(ran)}, result.stderr

    def commands(self, lines):
        """The files of each command, by its rule and directory."""
        commands = {}
        for line in lines:
            rule, directory, *files = line.rstrip("|").split("|")
            if rule in self.functions:
                # A function also writes down its own working directory.
                directory, files = f"{directory} from {files[0]}", files[1:]
            if (rule, directory) in commands:
                raise ValueError(f"two commands for {rule}")
            base = directory.split(" from /")[0]
            paths = [os.path.normpath(os.path.join(base, file)) for file in files]
            commands[rule, directory] = {os.path.relpath(path, self.repo) for path in paths}
        return commands

    def is_alike(self, ours, theirs):
        if self.reaching is None or len(self.found) == 1:
            return ours == theirs
        ran, expected = self.commands(ours["ran"]), self.commands(theirs["ran"])
        for command, files in expected.items():
            if not files <= ran.get(command, set()):
                return False
        for command, files in ran.items():
            config = self.rules[command[0]]
            if config not in self.found:
                return False
            for file in files - expected.get(command, set()):
                close = [
                    at
                    for at, path in enumerate(self.found)
                    if inside(os.path.dirname(file) or ".", os.path.dirname(path) or ".")
                ]
                at = self.found.index(config)
                close = min(close, default=len(self.found))
                # The first config with such a pattern took it, or a closer one has it.
                is_elsewhere = min(close, self.reaching) != at
                if not (is_elsewhere and (close == at or " .." in command[0])):
                    return False
        return ours["succeeds"] == theirs["succeeds"]


def compare(seed, base, staged):
    case = Case(seed, base)
    ours, our_output = case.run([staged])
    lint_staged = [NODE, str(NODE_MODULES / "lint-staged/bin/lint-staged.js")]
    theirs, their_output = case.run(lint_staged)
    if case.is_alike(ours, theirs):
        return None
    configs = {
        str(path.relative_to(base)): path.read_text().strip()
        for name in NAMES
        for path in base.rglob(name)
        if "node_modules" not in path.parts
    }
    lines = [f"in {case.start}: {' '.join(case.flags)}"]
    lines += [f"{path}: {text}" for path, text in sorted(configs.items())]
    lines.append(git(case.repo, "ls-files", "-t").replace("\n", ", "))
    lines.append(f"ignored: {(case.repo / '.git/info/exclude').read_text().split()[1:]}")
    for name, end in {"staged": ours, "lint-staged": theirs}.items():
        lines.append(f"{name}: succeeds {end['succeeds']}")
        lines += [f"  {line}" for line in end["ran"]]
    lines += [f"--- staged\n{our_output[-800:]}", f"--- lint-staged\n{their_output[-800:]}"]
    return "\n".join(lines)


if __name__ == "__main__":
    options = arguments(__doc__, count=200)
    problems = run_all(options, lambda seed, base: compare(seed, base, options.staged))
    report(options, problems, f"{options.count} monorepos were checked like with lint-staged")
