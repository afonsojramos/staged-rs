#!/usr/bin/env python3
"""Check concurrent multi-rule DAG scheduling and `inputs` caching against serial `--no-cache`.

Random repositories get 3 to 7 mixed rules: order-sensitive overlapping fixers (`Access::Writes`),
disjoint parallel fixers, multiple `inputs`-cached checks (`Access::Reads`), optional
`lint-staged`-style `Access::Unknown` rules, and occasional fixers with undeclared cross-file side
effects. Each repository runs a sequence of edits and commits under random flags (`--cache`,
`--check`, `--continue-on-error`, `--no-revert`, `--hide-all`, `--hide-unstaged`, `--concurrent`).

Every step compares the concurrent cached run against `--concurrent false --no-cache` on an
identical copy of the repository. Checks that fail in the control run must never be skipped, and
deterministic runs must end with identical exit codes, index entries, and working-tree files.
"""

import json
import os
import random
import shutil
import subprocess
import sys
import threading
from collections import Counter
from pathlib import Path

from common import arguments, git, report, run_all

STEPS = 10

SOURCE_FILES = [
    "src/a.ts",
    "src/b.ts",
    "src/c.ts",
    "src/d.css",
    "src/e.json",
    "src/trigger.txt",
    "shared/types.ts",
    "shared/config.json",
    "shared/gen.ts",
    "notes.md",
]

FLAGS = [
    [],
    ["--concurrent", "2"],
    ["--concurrent", "4"],
    ["--cache"],
    ["--cache", "--concurrent", "4"],
    ["--check"],
    ["--check", "--cache"],
    ["--continue-on-error"],
    ["--continue-on-error", "--no-revert"],
    ["--no-revert"],
    ["--hide-all"],
    ["--hide-unstaged"],
]

SCRIPT = str(Path(__file__).resolve())


def worker(args):
    """Deterministic cross-platform rule action invoked by `staged`."""
    kind = args[0]
    root = Path(os.environ["DAG_FUZZ_ROOT"])
    files = args[1:]

    if kind == "fmt_ts":
        for raw in files:
            path = Path(raw)
            text = path.read_text(encoding="utf-8")
            if "FAIL1" in text:
                sys.exit(1)
            if "RAW1" in text:
                path.write_text(text.replace("RAW1", "CLEAN1"), encoding="utf-8")
        sys.exit(0)

    if kind == "lint_ts_fix":
        for raw in files:
            path = Path(raw)
            text = path.read_text(encoding="utf-8")
            if "FAIL2" in text:
                sys.exit(1)
            # Depends on `fmt_ts` having already turned RAW1 into CLEAN1.
            updated = text.replace("CLEAN1", "DONE1").replace("RAW2", "CLEAN2")
            if updated != text:
                path.write_text(updated, encoding="utf-8")
        sys.exit(0)

    if kind == "lint_ts_check":
        for raw in files:
            text = Path(raw).read_text(encoding="utf-8")
            if any(tok in text for tok in ("FAIL2", "RAW1", "CLEAN1", "RAW2")):
                sys.exit(1)
        sys.exit(0)

    if kind == "fmt_css":
        for raw in files:
            path = Path(raw)
            text = path.read_text(encoding="utf-8")
            if "FAIL3" in text:
                sys.exit(1)
            if "RAW3" in text:
                path.write_text(text.replace("RAW3", "CLEAN3"), encoding="utf-8")
        sys.exit(0)

    if kind == "side_fx":
        trigger = root / "src/trigger.txt"
        gen = root / "shared/gen.ts"
        text = trigger.read_text(encoding="utf-8") if trigger.is_file() else ""
        gen.write_text("BAD_GEN\n" if "MAKE_BAD" in text else "OK_GEN\n", encoding="utf-8")
        sys.exit(0)

    if kind == "touch_md":
        for raw in files:
            path = Path(raw)
            text = path.read_text(encoding="utf-8")
            if "FAIL_MD" in text:
                sys.exit(1)
            if "RAW_MD" in text:
                path.write_text(text.replace("RAW_MD", "CLEAN_MD"), encoding="utf-8")
        sys.exit(0)

    if kind in ("check_a", "check_b", "check_c"):
        watched = {
            "check_a": [root / "src/a.ts", root / "src/b.ts", root / "src/c.ts", root / "shared/types.ts"],
            "check_b": [root / "shared/types.ts", root / "shared/config.json", root / "shared/gen.ts"],
            "check_c": [root / "src/d.css", root / "shared/config.json"],
        }[kind]
        bad_tokens = {
            "check_a": ("BAD", "RAW1", "RAW2", "FAIL1", "FAIL2"),
            "check_b": ("BAD", "BAD_GEN"),
            "check_c": ("BAD", "RAW3", "FAIL3"),
        }[kind]
        for path in watched:
            if path.is_file():
                text = path.read_text(encoding="utf-8")
                if any(tok in text for tok in bad_tokens):
                    sys.exit(1)
        sys.exit(0)

    sys.exit(2)


def worker_cmd(kind):
    py = sys.executable.replace("\\", "/")
    script = SCRIPT.replace("\\", "/")
    return f'"{py}" "{script}" --worker {kind}'


def _handle_remove_readonly(func, path, _exc):
    os.chmod(path, 0o700)
    func(path)


def rmtree_safe(path):
    if Path(path).exists():
        shutil.rmtree(path, onerror=_handle_remove_readonly)


def copy_repo(src, dst):
    rmtree_safe(dst)
    if os.name != "nt":
        subprocess.run(["cp", "-a", str(src), str(dst)], check=True)
    else:
        shutil.copytree(src, dst, symlinks=True)


def skipped_rules(output):
    names = set()
    for line in output.splitlines():
        if line.startswith("✓ ") and "already passed" in line:
            label = line.split("✓ ", 1)[1].split(" (", 1)[0].split(": ")[-1].strip()
            names.add(label)
    return names


def failed_rules(output):
    names = set()
    for line in output.splitlines():
        if line.startswith("✖ ") and " failed (" in line:
            label = line.split("✖ ", 1)[1].split(" failed (", 1)[0].split(": ")[-1].strip()
            names.add(label)
    return names


def parse_dry_run(output):
    """Parse planned rule labels, definite `[cached]` hits, unusable inputs, and `waits for:` deps."""
    planned = set()
    definite_hits = set()
    unusable = set()
    waits_for = []
    for line in output.splitlines():
        if line.startswith("  ") and not line.startswith("    ") and " [" in line:
            label, rest = line[2:].split(" [", 1)
            label = label.strip()
            planned.add(label)
            if " [cached]" in rest:
                definite_hits.add(label)
            if " [not cached:" in rest:
                unusable.add(label)
        elif line.startswith("    waits for: "):
            deps = [dep.strip() for dep in line.split("    waits for: ", 1)[1].split(",")]
            waits_for.extend(dep for dep in deps if dep)
    return planned, definite_hits, unusable, waits_for


class Repo:
    def __init__(self, seed, base, staged):
        self.rng = random.Random(seed)
        self.base = Path(base)
        self.dir = self.base / "repo"
        self.copy = self.base / "copy"
        self.staged = staged
        self.log = []
        self.failed = False
        self.has_side_fx = False
        self.has_lint_ts = False
        self.rules = {}

        self.dir.mkdir(parents=True)
        git(self.dir, "init", "-q", "-b", "main")
        git(self.dir, "config", "core.autocrlf", "false")
        for rel in SOURCE_FILES:
            self.write(rel, "ok\nline2\nline3\nline4\n")
        self.build_config()
        git(self.dir, "add", "-A")
        git(self.dir, "commit", "-qm", "init")

    def write(self, rel, text):
        path = self.dir / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def build_config(self):
        rng = self.rng
        rules = {}

        # Always keep order-sensitive `fmt_ts` before `lint_ts` when both exist so their relative
        # declaration order defines the required DAG dependency.
        ordered_fixers = []
        if rng.random() < 0.85:
            ordered_fixers.append(("fmt_ts", {"files": "*.ts", "fix": worker_cmd("fmt_ts")}))
        if rng.random() < 0.7:
            self.has_lint_ts = True
            rule = {
                "files": rng.choice(["*.ts", "src/a.ts"]),
                "fix": worker_cmd("lint_ts_fix"),
            }
            if rng.random() < 0.55:
                rule["check"] = worker_cmd("lint_ts_check")
                rule["inputs"] = ["src/*.ts"]
            ordered_fixers.append(("lint_ts", rule))

        independent = []
        if rng.random() < 0.8:
            independent.append(("fmt_css", {"files": "*.css", "fix": worker_cmd("fmt_css")}))
        if rng.random() < 0.25:
            self.has_side_fx = True
            independent.append(
                (
                    "side_fx",
                    {
                        "files": "src/trigger.txt",
                        "fix": worker_cmd("side_fx"),
                        "passFiles": False,
                    },
                )
            )
        if rng.random() < 0.35:
            independent.append(("*.md", worker_cmd("touch_md")))

        checks = [
            (
                "check_a",
                {
                    "files": "*.ts",
                    "check": worker_cmd("check_a"),
                    "inputs": ["src/*.ts", "shared/types.ts"],
                    "passFiles": False,
                },
            ),
            (
                "check_b",
                {
                    "files": ["src/a.ts", "src/b.ts", "src/e.json"],
                    "check": worker_cmd("check_b"),
                    "inputs": ["shared/**"],
                    "passFiles": False,
                },
            ),
        ]
        if rng.random() < 0.8:
            checks.append(
                (
                    "check_c",
                    {
                        "files": ["*.css", "*.ts"],
                        "check": worker_cmd("check_c"),
                        "inputs": ["src/*.css", "shared/config.json"],
                        "passFiles": False,
                    },
                )
            )

        # Ensure 3 to 7 rules in every generated repository (always at least 1 fixer alongside
        # `check_a` and `check_b`, and capped at 7 total rules).
        if not ordered_fixers and not independent:
            ordered_fixers.append(("fmt_ts", {"files": "*.ts", "fix": worker_cmd("fmt_ts")}))

        # Interleave independent rules and checks around the ordered fixer pair while preserving
        # `fmt_ts` before `lint_ts`.
        pool = list(independent) + checks
        rng.shuffle(pool)
        while len(ordered_fixers) + len(pool) > 7:
            # Drop a non-essential optional rule while keeping `check_a` and `check_b`.
            drop_idx = next(
                i for i, (name, _) in enumerate(pool) if name not in ("check_a", "check_b")
            )
            dropped_name, _ = pool.pop(drop_idx)
            if dropped_name == "side_fx":
                self.has_side_fx = False

        combined = []
        fixer_idx = 0
        for item in pool:
            if fixer_idx < len(ordered_fixers) and rng.random() < 0.45:
                combined.append(ordered_fixers[fixer_idx])
                fixer_idx += 1
            combined.append(item)
        combined.extend(ordered_fixers[fixer_idx:])

        assert 3 <= len(combined) <= 7, f"expected 3..=7 rules, got {len(combined)}"
        for name, spec in combined:
            rules[name] = spec
        self.rules = rules
        self.write("staged.json", json.dumps(rules, indent=2) + "\n")

    def mutate(self, number):
        rng = self.rng
        # On repositories with an undeclared cross-file side-effect writer (`side_fx`), dedicate
        # steps 1 and 2 to deterministically warming `check_b` on clean files and then firing
        # `MAKE_BAD` through `src/trigger.txt` while all other watched files stay clean.
        if self.has_side_fx and number == 1:
            self.write("src/a.ts", "ok\nline2\nwarm-1\nline4\n")
            git(self.dir, "add", "--", "src/a.ts")
            self.log.append("warm check_b (step 1)")
            return
        if self.has_side_fx and number == 2:
            self.write("src/trigger.txt", "MAKE_BAD\nline2\nline3\nline4\n")
            self.write("src/a.ts", "ok\nline2\nwarm-1\nline4\n")
            git(self.dir, "add", "--", "src/trigger.txt", "src/a.ts")
            self.log.append("trigger undeclared BAD_GEN while check_b is warm (step 2)")
            return

        if self.failed and rng.random() < 0.75:
            self.repair()
            return

        # Pick 1 to 3 files to edit so both warm cache hits and partial invalidations occur.
        targets = rng.sample(SOURCE_FILES, rng.choice([1, 1, 2, 3]))
        for rel in targets:
            if rel.endswith(".ts") and rel.startswith("src/"):
                head = rng.choice(["ok", "ok", "RAW1", "RAW2", "RAW1 RAW2", "BAD", "FAIL1", "FAIL2"])
            elif rel == "src/d.css":
                head = rng.choice(["ok", "ok", "RAW3", "BAD", "FAIL3"])
            elif rel == "src/trigger.txt":
                head = rng.choice(["ok", "ok", "MAKE_BAD"]) if self.has_side_fx else f"step-{number}"
            elif rel == "notes.md":
                head = rng.choice(["ok", "RAW_MD", "FAIL_MD"])
            elif rel.startswith("shared/"):
                head = rng.choice(["ok", "ok", "ok", "BAD"])
            else:
                head = rng.choice(["ok", f"v{number}"])

            staged_text = f"{head}\nline2\nline3\nline4\n"
            self.write(rel, staged_text)
            stage_it = rng.random() < 0.8 or rel.startswith("src/")
            if stage_it:
                git(self.dir, "add", "--", rel)
                # Frequently add a disjoint unstaged edit on line 4 to test partial-staging merge.
                if rng.random() < 0.3:
                    self.write(rel, f"{head}\nline2\nline3\nunstaged-{number}\n")
            self.log.append(f"edit {rel}={head!r} staged={stage_it}")

        if rng.random() < 0.25:
            self.write("scratch.tmp", f"untracked-{number}\n")
            self.log.append("write scratch.tmp")

        # Ensure at least one staged change exists in `src/` so rules actually execute/skip.
        if not git(self.dir, "diff", "--cached", "--name-only").strip():
            rel = rng.choice(["src/a.ts", "src/b.ts", "src/d.css"])
            self.write(rel, f"ok\nline2\nstep-{number}\nline4\n")
            git(self.dir, "add", "--", rel)
            self.log.append(f"stage {rel}")

        if rng.random() < 0.12:
            git(self.dir, "commit", "-qm", f"step-{number}", check=False)
            self.write("src/a.ts", f"ok\nline2\npost-commit-{number}\nline4\n")
            git(self.dir, "add", "--", "src/a.ts")
            self.log.append("commit + restage src/a.ts")

    def repair(self):
        for rel in SOURCE_FILES:
            self.write(rel, "ok\nline2\nline3\nline4\n")
        git(self.dir, "add", "-u")
        self.log.append("repair")

    def run(self, directory, args):
        env = {k: v for k, v in os.environ.items() if k != "FORCE_COLOR"}
        env["DAG_FUZZ_ROOT"] = str(directory)
        env["NO_COLOR"] = "1"
        result = subprocess.run(
            [self.staged, "--no-color", *args],
            cwd=directory,
            env=env,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=120,
        )
        return result.returncode, result.stdout + result.stderr

    @staticmethod
    def backup_artifacts(directory):
        refs = set(
            git(directory, "for-each-ref", "--format=%(refname)", "refs/staged-backup/").splitlines()
        )
        run_dirs = {p.name for p in (Path(directory) / ".git").glob("staged-run-*")}
        return refs, run_dirs

    @staticmethod
    def state(directory):
        return {
            "status": git(directory, "status", "--porcelain=v1", "-z", "-uall"),
            "index": git(directory, "ls-files", "--stage"),
            "diff": git(directory, "diff"),
            "cached_diff": git(directory, "diff", "--cached"),
        }

    def step(self, number, totals):
        self.mutate(number)
        if self.has_side_fx and number in (1, 2):
            flags = ["--concurrent", "4"]
        else:
            flags = list(self.rng.choice(FLAGS))
        staged_before = set(git(self.dir, "diff", "--cached", "--name-only").splitlines())
        # Capture task-visible content of `check_b` and `side_fx` inputs BEFORE running `staged`
        # so rollback or hidden-edit restoration cannot perturb the race oracle below.
        hides_all_unstaged = "--hide-unstaged" in flags or "--hide-all" in flags

        def visible_before(rel):
            if rel in staged_before or hides_all_unstaged:
                return git(self.dir, "show", f":{rel}")
            path = self.dir / rel
            return path.read_text(encoding="utf-8") if path.is_file() else ""

        gen_after_side_fx = (
            "BAD_GEN\n" if "MAKE_BAD" in visible_before("src/trigger.txt") else "OK_GEN\n"
        )
        check_b_must_fail_after_side_fx = any(
            ("BAD" in text or "BAD_GEN" in text)
            for text in (
                visible_before("shared/types.ts"),
                visible_before("shared/config.json"),
                gen_after_side_fx,
            )
        )
        before_refs, before_run_dirs = self.backup_artifacts(self.dir)
        state_before_dry = self.state(self.dir)
        dry_code, dry_output = self.run(self.dir, ["--dry-run", *flags])
        totals["dry_runs"] += 1
        if dry_code != 0:
            return self.problem(
                number,
                f"--dry-run exited {dry_code}",
                flags,
                dry_output,
                "",
            )
        if self.state(self.dir) != state_before_dry or self.backup_artifacts(self.dir) != (
            before_refs,
            before_run_dirs,
        ):
            return self.problem(
                number,
                "--dry-run mutated repository state or backup artifacts",
                flags,
                dry_output,
                "",
            )
        dry_planned, dry_hits, dry_unusable, dry_deps = parse_dry_run(dry_output)
        missing_deps = [dep for dep in dry_deps if dep not in dry_planned]
        if missing_deps:
            return self.problem(
                number,
                f"--dry-run waits_for references unknown rule(s): {missing_deps}",
                flags,
                dry_output,
                "",
            )
        totals["dry_hits"] += len(dry_hits)

        copy_repo(self.dir, self.copy)
        self.log.append(f"run {' '.join(flags) or '<default>'}")

        code, output = self.run(self.dir, flags)
        # Strip `--cache` and `--concurrent [N]` so the control run is always serial `--no-cache`.
        cleaned_control = []
        skip_next = False
        for f in flags:
            if skip_next:
                skip_next = False
                continue
            if f == "--concurrent":
                skip_next = True
                continue
            if f == "--cache":
                continue
            cleaned_control.append(f)
        control_flags = [*cleaned_control, "--concurrent", "false", "--no-cache"]
        control, control_output = self.run(self.copy, control_flags)

        self.failed = control != 0
        skips = skipped_rules(output)
        concurrent_failures = failed_rules(output)
        control_failures = failed_rules(control_output)
        totals["runs"] += 1
        totals["skips"] += len(skips)
        totals["skipped_runs"] += int(bool(skips))
        totals["failed"] += int(self.failed)

        # Reject abnormal exits (signals, panics, CLI parse errors) on every path.
        if code not in (0, 1) or control not in (0, 1):
            return self.problem(
                number,
                f"abnormal exit code: concurrent={code}, serial={control}",
                flags,
                output,
                control_output,
            )

        # Backup hygiene: compare refs and run directories before vs after this step so earlier
        # preserved `--no-revert` conflict backups are not misreported as new leaks. New recovery
        # artifacts are allowed only on a `--no-revert` merge conflict.
        after_refs, after_run_dirs = self.backup_artifacts(self.dir)
        new_refs = after_refs - before_refs
        new_run_dirs = after_run_dirs - before_run_dirs
        preserves_conflict = "--no-revert" in flags and "Merge conflict" in output
        if (new_refs or new_run_dirs) and not preserves_conflict:
            return self.problem(
                number,
                f"new leftover backup artifacts: refs={sorted(new_refs)}, run_dirs={sorted(new_run_dirs)}",
                flags,
                output,
                control_output,
            )

        # Invariant 0 (Dry-run parity): definite `[cached]` hits predicted by `--dry-run` must be
        # skipped by the actual run, and `[not cached: ...]` tasks must never be skipped.
        missed_dry_hits = dry_hits - skips
        if missed_dry_hits:
            return self.problem(
                number,
                f"--dry-run predicted definite [cached] for {sorted(missed_dry_hits)} but run did not skip them",
                flags,
                f"=== dry-run ===\n{dry_output}\n=== run ===\n{output}",
                control_output,
            )
        skipped_unusable = dry_unusable & skips
        if skipped_unusable:
            return self.problem(
                number,
                f"--dry-run predicted unusable inputs for {sorted(skipped_unusable)} but run skipped them",
                flags,
                f"=== dry-run ===\n{dry_output}\n=== run ===\n{output}",
                control_output,
            )

        # Dedicated warm-cache side-effect verification on `has_side_fx` repos:
        # Step 1 warms `check_b` on clean watched files (must pass).
        # Step 2 stages `MAKE_BAD` in `src/trigger.txt` while all other watched files stay clean;
        # regardless of whether serial declaration order runs `check_b` before `side_fx` (as in
        # seed 25), the concurrent run MUST recheck `check_b` after `side_fx` writes `BAD_GEN`,
        # exit 1, and report `check_b` as failed rather than skipping it.
        if self.has_side_fx and number == 1:
            if code != 0 or control != 0:
                return self.problem(
                    number,
                    f"warm-up step failed: concurrent={code}, serial={control}",
                    flags,
                    output,
                    control_output,
                )
            return None
        if self.has_side_fx and number == 2:
            if "check_b" in skips:
                return self.problem(
                    number,
                    "stale cache skip on check_b after undeclared side-effect write",
                    flags,
                    output,
                    control_output,
                )
            if code != 1 or "check_b" not in concurrent_failures:
                return self.problem(
                    number,
                    f"expected concurrent exit 1 with failed check_b on warm-cache side-effect step, got code={code}, failures={sorted(concurrent_failures)}",
                    flags,
                    output,
                    control_output,
                )
            totals["side_fx_caught"] += 1
            return None

        side_fx_races_check_b = (
            self.has_side_fx
            and "src/trigger.txt" in staged_before
            and bool(staged_before & {"src/a.ts", "src/b.ts", "src/e.json"})
        )

        # Invariant 1 (Soundness): a check that failed against the same inputs in serial
        # `--no-cache` must NEVER be skipped, even if another check also failed.
        if not side_fx_races_check_b:
            false_skips = skips & control_failures
            if false_skips:
                return self.problem(
                    number,
                    f"skipped failing check(s) {sorted(false_skips)}",
                    flags,
                    output,
                    control_output,
                )
        else:
            false_skips_other = (skips - {"check_b"}) & control_failures
            if false_skips_other:
                return self.problem(
                    number,
                    f"skipped failing check(s) {sorted(false_skips_other)}",
                    flags,
                    output,
                    control_output,
                )
            if (
                "check_b" in (skips & control_failures)
                and (code == 0 or "--continue-on-error" in flags)
                and check_b_must_fail_after_side_fx
            ):
                return self.problem(
                    number,
                    "skipped failing check_b despite undeclared side-effect write",
                    flags,
                    output,
                    control_output,
                )
            return None

        # Invariant 2 (Exit parity): deterministic runs must agree on pass/fail exit code.
        if code != control:
            return self.problem(
                number,
                f"exit {code} instead of {control}",
                flags,
                output,
                control_output,
            )

        # Invariant 3 (Repository state parity): unless `--no-revert` without `--continue-on-error`
        # failed early while a parallel sibling writer raced with fail-fast, the working tree,
        # index, and staged diffs must match byte-for-byte.
        fail_fast_no_revert = code != 0 and "--no-revert" in flags and "--continue-on-error" not in flags
        if not fail_fast_no_revert:
            concurrent_state = self.state(self.dir)
            serial_state = self.state(self.copy)
            if concurrent_state != serial_state:
                return self.problem(
                    number,
                    f"repository state differs:\nconcurrent={concurrent_state}\nserial={serial_state}",
                    flags,
                    output,
                    control_output,
                )

        return None

    def problem(self, number, summary, flags, output, control_output):
        return "\n".join(
            [
                f"step {number}: {summary}",
                f"flags: {flags}",
                f"rules: {json.dumps(self.rules)}",
                f"log: {'; '.join(self.log[-14:])}",
                f"--- concurrent output\n{output[-1400:]}",
                f"--- serial --no-cache output\n{control_output[-1400:]}",
            ]
        )


def main():
    options = arguments(__doc__, count=100)
    totals, lock = Counter(), threading.Lock()

    def compare(seed, base):
        repo = Repo(seed, base, options.staged)
        counts = Counter()
        try:
            for number in range(1, STEPS + 1):
                found = repo.step(number, counts)
                if found:
                    return found
            return None
        finally:
            with lock:
                totals.update(counts)

    problems = run_all(options, compare)
    if options.count >= 25 and totals["skipped_runs"] < totals["runs"] / 10:
        sys.exit(
            f"Only {totals['skipped_runs']} of {totals['runs']} runs skipped a cached check."
        )
    report(
        options,
        problems,
        f"{totals['runs']} concurrent multi-rule runs matched serial --no-cache "
        f"({totals['dry_runs']} dry-runs verified, {totals['dry_hits']} definite dry-run cache hits). "
        f"{totals['skips']} check skips across {totals['skipped_runs']} runs, "
        f"{totals['failed']} failed, {totals['side_fx_caught']} undeclared side-effect failures caught",
    )


if __name__ == "__main__":
    if sys.argv[1:2] == ["--worker"]:
        worker(sys.argv[2:])
    main()
