"""What the comparison scripts share."""

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
NODE = shutil.which("node") or "node"
NODE_MODULES = HERE / "node_modules"

# The configuration of the user and the system must not change a result, and equal commits need
# equal times.
os.environ.update(
    GIT_CONFIG_GLOBAL=os.devnull,
    GIT_CONFIG_SYSTEM=os.devnull,
    GIT_AUTHOR_NAME="fuzz",
    GIT_AUTHOR_EMAIL="fuzz@example.com",
    GIT_AUTHOR_DATE="2026-01-01T00:00:00Z",
    GIT_COMMITTER_NAME="fuzz",
    GIT_COMMITTER_EMAIL="fuzz@example.com",
    GIT_COMMITTER_DATE="2026-01-01T00:00:00Z",
)


def git(directory, *args, check=True):
    result = subprocess.run(["git", *args], cwd=directory, capture_output=True, text=True)
    if check and result.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)}: {result.stderr}")
    return result.stdout


def write(path, lines):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("".join(f"{line}\n" for line in lines))


def write_hook(repo, name, lines):
    # This process does not write the file. Another process that a thread starts at that moment would
    # inherit the open file, and Linux does not run a file that is open for writing.
    script = 'mkdir -p .git/hooks && cat > "$0" && chmod +x "$0"'
    text = "".join(f"{line}\n" for line in ["#!/bin/sh", *lines])
    command = ["sh", "-c", script, f".git/hooks/{name}"]
    subprocess.run(command, cwd=repo, input=text, text=True, check=True)


def program(path):
    return str(Path(path).resolve())


def arguments(description, count=None, paths=None, flags=None):
    """`paths` are other programs that a script needs. Both map a name to its help."""
    parser = argparse.ArgumentParser(
        description=description, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    if count:
        parser.add_argument("--seed", type=int, default=1, help="the first seed (default: 1)")
        parser.add_argument("--count", type=int, default=count, help=f"how many (default: {count})")
    parser.add_argument(
        "--staged",
        default=HERE.parent / "target/release/staged",
        type=program,
        help="the program to test (default: the release build)",
    )
    for name, text in (paths or {}).items():
        parser.add_argument(name, required=True, type=program, help=text)
    for name, text in (flags or {}).items():
        parser.add_argument(name, action="store_true", help=text)
    return parser.parse_args()


def run_all(options, run):
    """Call `run(seed, directory)` for every seed. It returns a problem, or `None`."""
    options.staged = str(options.staged)
    with tempfile.TemporaryDirectory(prefix="staged-fuzz-") as base:

        def one(seed):
            directory = Path(base).resolve() / str(seed)
            try:
                return seed, run(seed, directory)
            finally:
                shutil.rmtree(directory, ignore_errors=True)

        with ThreadPoolExecutor(os.cpu_count()) as pool:
            seeds = range(options.seed, options.seed + options.count)
            return [found for found in pool.map(one, seeds) if found[1]]


def report(options, problems, success):
    """Print the first problems and how to repeat them, and end the process."""
    script = Path(sys.argv[0]).name
    for seed, problem in problems[:5]:
        print(f"=== {script} --seed {seed} --count 1\n{problem}\n")
    if problems:
        print(
            f"{len(problems)} of {options.count} seeds, starting with {options.seed}, have a problem."
        )
        sys.exit(1)
    print(f"{success}.")
