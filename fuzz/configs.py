#!/usr/bin/env python3
"""Read random JavaScript configs with staged and with Node.js, and compare.

staged reads a config from its text when it has no code. Then Node.js has to load the same rules. For
other configs, staged looks for a proof that no pattern starts with `../`. Then the config that Node.js
loads must not have one. Each seed stands for 2,000 configs.

A config without a proof, or one that staged leaves to Node.js, is never wrong.

Needs the example that reads configs: cargo build --release -p staged-cli --example read_configs
"""

import subprocess

from common import HERE, NODE, arguments, report, run_all

READER = HERE.parent / "target/release/examples/read_configs"
found = {"known": 0, "proven": 0}


def compare(seed, base):
    command = [NODE, "--no-warnings", "--experimental-vm-modules", str(HERE / "configs.mjs")]
    base.mkdir()
    try:
        result = subprocess.run(
            [*command, str(READER), str(seed), str(base)],
            capture_output=True,
            text=True,
            timeout=600,
        )
    except subprocess.TimeoutExpired:
        return "Node.js did not end"
    if result.returncode != 0:
        return f"{result.stdout[-2000:]}\n{result.stderr[-2000:]}"
    counts, _, problems = result.stdout.partition("\n")
    known, proven = map(int, counts.split())
    found["known"] += known
    found["proven"] += proven
    return "\n".join(problems.splitlines()[:9])


if __name__ == "__main__":
    options = arguments(__doc__, count=100)
    problems = run_all(options, compare)
    text = f"{options.count * 2000} configs: Node.js loads the same rules for the {found['known']} that"
    text += f" staged reads, and {found['proven']} proofs are right"
    report(options, problems, text)
