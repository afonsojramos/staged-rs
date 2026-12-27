#!/usr/bin/env python3
"""Match random globs with staged and with picomatch, which lint-staged uses, and compare.

The globs leave out what the two do differently on purpose:

- `**/` at the start of an option in braces, as in `{**/*.js,*.ts}`. staged matches `a.js` with it,
  like without the braces. picomatch wants at least one directory there.
- `!(a)` after `../`. In picomatch, it also matches `..`.
- `/**/` before nothing but options that can be empty, as in `a/**/!(b)/**`. In picomatch, it also
  matches a file with the name `a`.

Needs the example that reads globs: cargo build --release -p staged-core --example match_globs
"""

import json
import os
import random
import re
import subprocess

from common import HERE, NODE, NODE_MODULES, arguments

# The options of lint-staged.
PICOMATCH = """
const picomatch = require(process.argv[1]);
const [globs, paths] = JSON.parse(require('fs').readFileSync(0, 'utf8'));
for (const glob of globs) {
	try {
		const matches = picomatch(glob, {
			dot: true,
			matchBase: !glob.includes('/'),
			posixSlashes: true,
			strictBrackets: true,
		});
		// Only a glob like this reaches files outside the directory.
		const reaches = (path) => glob.startsWith('../') || !path.startsWith('../');
		console.log(paths.map((path) => (reaches(path) && matches(path) ? '1' : '0')).join(''));
	} catch {
		console.log('error');
	}
}
"""

PATHS = [
    "a",
    "a.ts",
    "b.tsx",
    "ab",
    "abc.js",
    "index.js",
    "package.json",
    "vite.config.ts",
    ".env",
    ".github/ci.yml",
    "README.md",
    "x1.js",
    "x5.js",
    "src",
    "src/a",
    "src/a.ts",
    "src/b.test.ts",
    "src/.hidden.ts",
    "src/lib",
    "src/lib/a.ts",
    "src/lib/deep/c.d.ts",
    "src/ab/x.ts",
    "lib/a.js",
    "lib/b.min.js",
    "lib/x/y/z.css",
    "test/a.ts",
    "tests/unit/b.ts",
    "dist/a.ts",
    "app/[id].ts",
    "app/[slug]/page.tsx",
    "app/(auth)/login.tsx",
    "packages/ui/src/a.ts",
    "packages/ui/package.json",
    "packages/app/src/lib/b.tsx",
    "../a.ts",
    "../.hidden",
    "../src/a.ts",
    "../src/lib/a.ts",
    "../../a.ts",
    "../../lib/b.min.js",
    "../../src/lib/deep/c.d.ts",
] + ["docs/a b.md"]

NAMES = [
    "a",
    "b",
    "ab",
    "src",
    "lib",
    "test",
    "tests",
    "packages",
    "ui",
    "app",
    "dist",
    "index",
    "package.json",
    "vite.config.ts",
    "a.ts",
    "deep",
]
WILD = [
    r"*",
    r"**",
    r"**",
    r"*",
    r"a*",
    r"*b",
    r"s*",
    r"?",
    r"a?",
    r"[ab]",
    r"[a-c]*",
    r"*.ts",
    r"*.test.*",
    r"{src,lib}",
    r"{src,tests}",
    r"@(src|lib)",
    r"!(dist)",
    r"!(dist|lib)",
    r"+(a|b)",
    r"?(a)b",
    r"*(a|b)",
    r"{a,b*}",
    r"x{1..5}.js",
    r".*",
    r"\[id\].ts",
]
LAST = [
    "*",
    "**",
    "*.ts",
    "*.{ts,tsx}",
    "*.{js,jsx,ts,tsx}",
    "*.js",
    "*.json",
    "*.@(ts|js)",
    "*.+(ts|tsx)",
    "*.?(m)ts",
    "!(*.test).ts",
    "!(*.min).js",
    "*.!(d).ts",
    "a.ts",
    "index.*",
    "*.[jt]s",
    "*.[jt]s?(x)",
    "package.json",
    "**/*",
    "**/*.ts",
    "{package.json,*.md}",
]


CAN_BE_EMPTY = re.compile(r"/\*\*/([!*?]\([^)]*\)/?)+(\*\*)?$")


def is_different_on_purpose(glob):
    return CAN_BE_EMPTY.search(glob) or (glob.startswith("../") and "!(" in glob)


def random_glob(rng):
    kind = rng.random()
    if kind < 0.3:
        glob = rng.choice(LAST + WILD)
    elif kind < 0.4:
        options = [
            rng.choice([*NAMES, "*.ts", "src/*", "src/**/*.js"]) for _ in range(rng.randint(2, 3))
        ]
        glob = (
            "{"
            + ",".join(options)
            + "}"
            + rng.choice(["", "/**", "/**/*", "/*.ts", "/**/*.{ts,tsx}"])
        )
    else:
        parts = [
            rng.choice(NAMES if rng.random() < 0.55 else WILD) for _ in range(rng.randint(1, 3))
        ]
        glob = "/".join([*parts, rng.choice(LAST)])
    if rng.random() < 0.05:
        glob = "./" + glob
    elif rng.random() < 0.1:
        glob = "../" * rng.randint(1, 2) + glob
    if rng.random() < 0.05:
        glob = "!" + glob
    return glob


def lines(command, text):
    result = subprocess.run(command, input=text, capture_output=True, text=True, check=True)
    return result.stdout.splitlines()


if __name__ == "__main__":
    options = arguments(__doc__, count=20_000)
    rng = random.Random(options.seed)
    globs = {random_glob(rng) for _ in range(options.count)}
    globs = sorted(glob for glob in globs if not is_different_on_purpose(glob))
    example = "match_globs.exe" if os.name == "nt" else "match_globs"
    ours = lines(
        [str(HERE.parent / "target/release/examples" / example)],
        "".join("\t".join([glob, *PATHS]) + "\n" for glob in globs),
    )
    theirs = lines(
        [NODE, "-e", PICOMATCH, str(NODE_MODULES / "picomatch")], json.dumps([globs, PATHS])
    )
    different = [found for found in zip(globs, ours, theirs, strict=True) if found[1] != found[2]]
    for glob, our_matches, their_matches in different[:20]:
        print(glob)
        if "error" in (our_matches, their_matches):
            print(f"  staged {our_matches}, picomatch {their_matches}")
            continue
        for path, ours_match, theirs_match in zip(PATHS, our_matches, their_matches, strict=True):
            if ours_match != theirs_match:
                print(f"  only {'staged' if ours_match == '1' else 'picomatch'} matches {path}")
    if different:
        raise SystemExit(f"{len(different)} of {len(globs)} globs differ (--seed {options.seed}).")
    print(f"{len(globs)} globs match the same {len(PATHS)} paths as with picomatch.")
