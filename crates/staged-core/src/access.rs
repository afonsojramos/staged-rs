//! What a task does to the files it matches.
//!
//! A rule in the native format says so. A lint-staged rule is only a command, so [`Access::guess`]
//! looks for the usual signs of a fixer. A wrong guess is cheap: a check that is taken for a fixer
//! waits for no reason, and a fixer that is not recognized runs in parallel with the other rules,
//! which is what lint-staged does with every rule.

use std::collections::HashSet;

use crate::resolver::{CommandSpec, TaskAction};

/// What a task does to the files it matches, which decides what it waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Access {
    /// A lint-staged rule that does not look like a fixer. It waits for nothing, and nothing
    /// waits for it.
    Unknown,
    /// Only reads files. It waits for every task that writes one of them, wherever that task is
    /// declared, so it sees the content that is committed.
    Reads,
    /// Changes the files it matches. Tasks that write the same file run in declaration order.
    Writes,
}

/// Options that make a tool change files.
const WRITE_OPTIONS: [&str; 12] = [
    "--fix",
    "--fix-suggestions",
    "--fix-dangerously",
    "--write",
    "--apply",
    "--apply-unsafe",
    "--in-place",
    "--inplace",
    "--autofix",
    "--autocorrect",
    "--autocorrect-all",
    "--auto-correct",
];
/// Options that keep a tool from writing, whatever else it is told.
const DRY_RUN_OPTIONS: [&str; 3] = ["--dry-run", "--fix-dry-run", "--diff"];
/// Options that make a tool only report, unless an option tells it to write too.
const REPORT_OPTIONS: [&str; 3] = ["--check", "--list-different", "--verify"];
/// Short options that mean "write" for these tools, and something else for others.
const SHORT_WRITE_OPTIONS: [(&str, &[&str]); 11] = [
    ("prettier", &["-w"]),
    ("gofmt", &["-w"]),
    ("goimports", &["-w"]),
    ("gofumpt", &["-w"]),
    ("shfmt", &["-w"]),
    ("sed", &["-i"]),
    ("perl", &["-i", "-pi"]),
    ("clang-format", &["-i"]),
    ("autopep8", &["-i"]),
    ("rubocop", &["-a", "-A", "-x"]),
    ("ktlint", &["-F"]),
];
/// Tools that change files unless they are told not to.
const FIXERS: [&str; 22] = [
    "alejandra",
    "black",
    "buildifier",
    "csharpier",
    "isort",
    "nixfmt",
    "nixpkgs-fmt",
    "optipng",
    "oxfmt",
    "php-cs-fixer",
    "phpcbf",
    "pint",
    "prettier-eslint",
    "pretty-quick",
    "rustfmt",
    "scalafmt",
    "sort-package-json",
    "stylefmt",
    "stylua",
    "svgo",
    "swiftformat",
    "yapf",
];
/// Words in the name of a subcommand, a script, or a script file, such as `lint:fix` and
/// `cargo fmt`.
const WRITE_WORDS: [&str; 8] = [
    "fix", "fixes", "autofix", "fmt", "format", "prettify", "pretty", "codemod",
];

impl Access {
    /// Guess what a lint-staged rule does to `files` from its commands. JavaScript tasks show
    /// nothing.
    pub fn guess(steps: &[Vec<TaskAction>], files: &[String]) -> Self {
        let mut commands = steps.iter().flatten().filter_map(|action| match action {
            TaskAction::Command(spec) => Some(spec),
            TaskAction::Callback { .. } => None,
        });
        // A function puts the names of the files into the command. They say nothing about it, and
        // can be absolute or relative to any directory.
        let names: HashSet<&str> = files.iter().map(|file| file_name(file)).collect();
        if commands.any(|spec| looks_like_fixer(spec, &names)) {
            Self::Writes
        } else {
            Self::Unknown
        }
    }
}

fn looks_like_fixer(spec: &CommandSpec, file_names: &HashSet<&str>) -> bool {
    let is_file = |word: &str| !spec.append_files && file_names.contains(file_name(word));
    // Split compound shell commands (e.g. `sh -c "oxfmt && oxlint --check"`) into separate
    // sub-commands so a `--check` or `--diff` flag in one sub-command does not mask a fixer in
    // another, while preserving file-descriptor redirections such as `2>&1` or `&>/dev/null`.
    let mut segments: Vec<Vec<&str>> = vec![vec![spec.program.as_str()]];
    for arg in &spec.args {
        if is_file(arg) {
            continue;
        }
        let mut parts = split_shell_segments(arg);
        if let Some(first) = parts.next() {
            push_words(segments.last_mut().unwrap(), first, is_file);
        }
        for part in parts {
            if !segments.last().unwrap().is_empty() {
                segments.push(Vec::new());
            }
            push_words(segments.last_mut().unwrap(), part, is_file);
        }
    }
    segments.iter().any(|words| segment_looks_like_fixer(words))
}

/// Split `text` on shell command separators (`;`, `|`, `\n`, `&&`, standalone `&`) while leaving
/// descriptor redirections (`2>&1`, `>&2`, `<&0`, `&>`) inside the same segment.
fn split_shell_segments(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    let mut splits = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let is_sep = match bytes[i] {
            b';' | b'|' | b'\n' => true,
            b'&' => {
                let prev = i.checked_sub(1).map(|idx| bytes[idx]);
                let next = bytes.get(i + 1).copied();
                !matches!(prev, Some(b'>' | b'<')) && next != Some(b'>')
            }
            _ => false,
        };
        if is_sep {
            splits.push(&text[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    splits.push(&text[start..]);
    splits.into_iter()
}

fn push_words<'a>(dest: &mut Vec<&'a str>, text: &'a str, is_file: impl Fn(&str) -> bool) {
    for word in text.split([' ', '\t', '(', ')']) {
        if !word.is_empty() && !is_file(word) {
            dest.push(word);
        }
    }
}

fn segment_looks_like_fixer(words: &[&str]) -> bool {
    let has = |options: &[&str]| words.iter().any(|word| options.contains(word));
    if has(&DRY_RUN_OPTIONS) {
        return false;
    }
    let mut tool = "";
    let mut named_like_a_fixer = false;
    for &word in words {
        if word.starts_with('-') {
            let name = word.split_once('=').map_or(
                word,
                |(name, value)| {
                    if value == "false" { "" } else { name }
                },
            );
            let short = SHORT_WRITE_OPTIONS
                .iter()
                .any(|(program, options)| *program == tool && options.contains(&word));
            if short || WRITE_OPTIONS.contains(&name) {
                return true;
            }
            continue;
        }
        let name = base_name(word);
        named_like_a_fixer |= FIXERS.contains(&name) || names_a_fixer(name);
        if SHORT_WRITE_OPTIONS
            .iter()
            .any(|(program, _)| *program == name)
        {
            tool = name;
        }
    }
    named_like_a_fixer && !has(&REPORT_OPTIONS)
}

/// `./node_modules/.bin/eslint.cmd` is `eslint`, and `scripts/format.js` is `format`.
fn base_name(word: &str) -> &str {
    let name = file_name(word);
    let extensions = [
        ".cmd", ".exe", ".bat", ".ps1", ".sh", ".js", ".mjs", ".cjs", ".ts", ".mts", ".py", ".phar",
    ];
    extensions
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
        .unwrap_or(name)
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The last word counts: `format:check` only reports, and `check:fix` writes.
fn names_a_fixer(name: &str) -> bool {
    name.split([':', '-', '_', '.'])
        .rev()
        .find(|part| WRITE_WORDS.contains(part) || ["check", "verify"].contains(part))
        .is_some_and(|part| WRITE_WORDS.contains(&part))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guess(command: &str) -> Access {
        let spec = CommandSpec::parse_command_string(command).unwrap();
        Access::guess(&[vec![spec.into()]], &[])
    }

    #[test]
    fn fixers_are_recognized() {
        for command in [
            "eslint --fix",
            "eslint --cache --fix --max-warnings=0",
            "prettier --write",
            "prettier --cache --ignore-unknown -w",
            "node_modules/.bin/eslint --fix",
            r".\node_modules\.bin\eslint.cmd --fix",
            "npx oxfmt",
            "vp check --fix",
            "vp fmt",
            "cargo fmt --",
            "ruff format",
            "black",
            "gofmt -w",
            "sed -i s/a/b/",
            "npm run lint:fix",
            "yarn format",
            "pnpm check:fix",
            "prettier --write --list-different",
            "pnpm --filter web run format:write",
            "turbo staged:lint:fix",
            "node scripts/format.js",
            "sh -c 'eslint --fix \"$@\"' --",
            "bash -c \"npm run fmt && git add .\"",
            "biome check --write",
            "forge fmt",
            "phpcbf --standard=phpcs.xml",
            "oxlint --fix-suggestions",
            "oxlint --fix-dangerously",
            "rubocop --autocorrect-all",
            "sh -c 'oxfmt && oxlint --check'",
            "sh -c 'eslint --fix && prettier --diff'",
            "oxfmt && oxlint --check",
            "sh -c 'prettier 2>&1 -w \"$@\"' --",
        ] {
            assert_eq!(guess(command), Access::Writes, "{command}");
        }
    }

    #[test]
    fn checks_are_not_taken_for_fixers() {
        for command in [
            "sh -c 'black 2>&1 --check'",
            "eslint",
            "eslint --format stylish",
            "eslint --fix-dry-run",
            "eslint --fix=false",
            "tsc --noEmit",
            "tsc -w",
            "prettier --check",
            "prettier --list-different",
            "oxfmt --check",
            "black --check --diff",
            "npm run format:check",
            "npm test",
            "jest --bail --findRelatedTests",
            "vp check",
            "grep -i todo",
            "node scripts/check-fixtures.js",
            "cargo clippy",
            "git add",
        ] {
            assert_eq!(guess(command), Access::Unknown, "{command}");
        }
    }

    #[test]
    fn file_names_from_a_function_say_nothing() {
        let files = ["src/format.ts".to_owned(), "app/(shop)/fix.ts".to_owned()];
        for (command, access) in [
            ("tsc --noEmit /repo/src/format.ts", Access::Unknown),
            ("tsc --noEmit C:/repo/src/format.ts", Access::Unknown),
            ("tsc --noEmit src/format.ts ../format.ts", Access::Unknown),
            ("tsc --noEmit /repo/app/(shop)/fix.ts", Access::Unknown),
            ("/repo/bin/eslint --fix /repo/src/format.ts", Access::Writes),
            (
                "eslint -c /repo/.eslintrc --fix /repo/src/format.ts",
                Access::Writes,
            ),
            ("eslint /repo/src/format.ts --fix", Access::Writes),
            ("node scripts/format.js /repo/src/format.ts", Access::Writes),
        ] {
            let mut spec = CommandSpec::parse_command_string(command).unwrap();
            spec.append_files = false;
            assert_eq!(
                Access::guess(&[vec![spec.into()]], &files),
                access,
                "{command}"
            );
        }
    }
}
