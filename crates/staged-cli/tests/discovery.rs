//! Which config applies to which files, and where its commands run. The expectations for
//! `lint-staged` configs are what lint-staged 17.7.1 does; `fuzz/discovery.py` compares the two on
//! random repositories.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

struct Repo {
    /// Holds the repository, and nothing that looks like a config.
    outside: PathBuf,
    root: PathBuf,
}

impl Repo {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let outside = std::env::temp_dir().join(format!(
            "staged-discovery-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&outside);
        let root = outside.join("repo");
        fs::create_dir_all(&root).unwrap();
        // Ends the search above the repository, whatever the temporary directory has.
        fs::write(outside.join("package.json"), "{}").unwrap();
        let repo = Self { outside, root };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "Test"]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        repo
    }

    /// A repository with these files, all staged.
    fn with(files: &[(&str, &str)]) -> Self {
        let repo = Self::new();
        for (path, content) in files {
            repo.write(path, content);
        }
        repo.git(&["add", "."]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn staged(&self, directory: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_staged"));
        command
            .current_dir(self.root.join(directory))
            .args(["--verbose", "--relative"]);
        command
    }

    /// What ran, or the error output.
    fn run(&self, directory: &str, args: &[&str]) -> Result<Vec<String>, String> {
        finish(self.staged(directory).args(args))
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.outside);
    }
}

fn finish(command: &mut Command) -> Result<Vec<String>, String> {
    let out = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(stderr);
    }
    let mut ran: Vec<String> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("ran "))
        .map(str::to_owned)
        .collect();
    ran.sort();
    Ok(ran)
}

/// A config in the format of lint-staged. A command prints `name`, and the matched files relative
/// to where it runs.
fn rule(name: &str, pattern: &str) -> String {
    format!(r#"{{ "{pattern}": "echo ran {name}" }}"#)
}

const FILES: [(&str, &str); 4] = [
    ("x.ts", ""),
    ("a/x.ts", ""),
    ("a/n/x.ts", ""),
    ("b/x.ts", ""),
];

/// Runs every case with these configs, and compares what ran.
fn check(configs: &[(&str, &str, &str)], cases: &[(&str, &[&str], &[&str])]) {
    let rules: Vec<(&str, String)> = configs
        .iter()
        .map(|(path, name, pattern)| (*path, rule(name, pattern)))
        .collect();
    let mut files = FILES.to_vec();
    files.extend(rules.iter().map(|(path, text)| (*path, text.as_str())));
    let repo = Repo::with(&files);
    for (directory, args, expected) in cases {
        let ran = repo.run(directory, args);
        assert_eq!(
            ran.as_deref(),
            Ok(&expected.map_to_strings()[..]),
            "{configs:?} in {directory:?} with {args:?}"
        );
    }
}

trait MapToStrings {
    fn map_to_strings(&self) -> Vec<String>;
}

impl MapToStrings for &[&str] {
    fn map_to_strings(&self) -> Vec<String> {
        self.iter().map(|&text| text.to_owned()).collect()
    }
}

#[test]
fn only_files_in_the_working_directory_are_checked() {
    // The only config of lint-staged runs where the run starts.
    check(
        &[(".lintstagedrc.json", "root", "*.ts")],
        &[
            ("", &[], &["root a/n/x.ts a/x.ts b/x.ts x.ts"]),
            ("a", &[], &["root n/x.ts x.ts"]),
            ("", &["--cwd", "a"], &["root n/x.ts x.ts"]),
        ],
    );
    // One of ours always runs in its own directory, unless `--cwd` says otherwise.
    check(
        &[("staged.json", "root", "*.ts")],
        &[
            ("a", &[], &["root a/n/x.ts a/x.ts"]),
            ("", &["--cwd", "a"], &["root n/x.ts x.ts"]),
        ],
    );
    check(
        &[
            (".lintstagedrc.json", "root", "*.ts"),
            ("a/.lintstagedrc.json", "a", "*.ts"),
        ],
        &[
            ("", &[], &["a n/x.ts x.ts", "root b/x.ts x.ts"]),
            ("a", &[], &["a n/x.ts x.ts"]),
            ("b", &[], &["root x.ts"]),
            (
                "",
                &["--cwd", "."],
                &["a a/n/x.ts a/x.ts", "root b/x.ts x.ts"],
            ),
        ],
    );
}

#[test]
fn a_config_in_a_package_runs_where_lint_staged_runs_it() {
    check(
        &[("a/.lintstagedrc.json", "a", "*.ts")],
        &[
            ("", &[], &["a a/n/x.ts a/x.ts"]),
            ("a", &[], &["a n/x.ts x.ts"]),
        ],
    );
    check(
        &[("a/staged.json", "a", "*.ts")],
        &[("", &[], &["a n/x.ts x.ts"])],
    );
    // Neither a manifest without rules nor a broken config is a second config, and an untracked
    // one is.
    let config = rule("a", "*.ts");
    let repo = Repo::with(&[
        FILES[1],
        ("a/.lintstagedrc.json", &config),
        (
            "a/package.json",
            r#"{ "devDependencies": { "lint-staged": "17.7.1" } }"#,
        ),
        ("b/.lintstagedrc.json", "{"),
    ]);
    repo.git(&["commit", "-q", "-m", "configs"]);
    repo.write("a/x.ts", "changed\n");
    repo.git(&["add", "a/x.ts"]);
    assert_eq!(repo.run("", &[]), Ok(vec!["a a/x.ts".to_owned()]));
    repo.write(".lintstagedrc.json", "{");
    assert_eq!(repo.run("", &[]), Ok(vec!["a a/x.ts".to_owned()]));
    repo.write("c/.lintstagedrc.json", &config);
    assert_eq!(repo.run("", &[]), Ok(vec!["a x.ts".to_owned()]));

    // The config does not apply to `b`, and there is no other one.
    let repo = Repo::with(&[FILES[0], FILES[3], ("a/staged.json", &config)]);
    let error = repo.run("b", &[]).unwrap_err();
    assert!(error.contains("no staged configuration found"), "{error}");
}

/// A pattern with `../` finds files that have another config, or none.
#[test]
fn a_pattern_can_reach_files_outside_the_directory_of_its_config() {
    for name in [".lintstagedrc.json", "staged.json"] {
        let path = format!("a/n/{name}");
        check(
            &[(&path, "n", "../*.ts")],
            &[
                ("a/n", &[], &["n ../x.ts"]),
                ("b", &["--cwd", "../a/n"], &["n ../x.ts"]),
            ],
        );
        check(
            &[(name, "root", "*.ts"), (&path, "n", "../../b/*.ts")],
            &[
                ("", &[], &["n ../../b/x.ts", "root a/x.ts b/x.ts x.ts"]),
                ("a/n", &[], &["n ../../b/x.ts"]),
            ],
        );
    }
}

/// A config that nobody staged a file for only starts Node.js when it can match one anyway.
#[test]
fn a_javascript_config_can_reach_outside_too() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }
    let root = rule("root", "*.md");
    let reaching = format!("export default {};", rule("a", "../b/*.ts"));
    let repo = Repo::with(&[
        ("b/x.ts", ""),
        (".lintstagedrc.json", &root),
        ("a/lint-staged.config.mjs", &reaching),
        ("base.mjs", "export default { '*.ts': 'false' };\n"),
        (
            "c/lint-staged.config.mjs",
            "import base from '../base.mjs';\nthrow new Error('not needed');\n",
        ),
    ]);
    repo.git(&["commit", "-q", "-m", "configs"]);
    repo.write("b/x.ts", "changed\n");
    repo.git(&["add", "b/x.ts"]);
    let expected = Ok(vec!["a ../b/x.ts".to_owned()]);
    assert_eq!(repo.run("", &[]), expected);

    // The pattern can come from another file, or from an expression.
    repo.write("rules/shared.mjs", &reaching);
    for config in [
        "export { default } from '../rules/shared.mjs';",
        "import shared from '../rules/shared';\nexport default { ...shared };",
        "const up = '..';\nexport default { [`${up}/b/*.ts`]: 'echo ran a' };",
        "export { default } from /* everybody */ '../rules/shared';",
    ] {
        let config = config.replace("rules/shared'", "rules/shared.mjs'");
        repo.write("a/lint-staged.config.mjs", &config);
        assert_eq!(repo.run("", &[]), expected, "{config}");
    }

    // `require` finds more than a file with that name.
    fs::remove_file(repo.root.join("a/lint-staged.config.mjs")).unwrap();
    let json = rule("a", "../b/*.ts");
    repo.write("a/rules/index.json", &json);
    repo.write("a/rules.json", &json);
    for path in ["./rules.json", "./rules", "./rules/"] {
        repo.write(
            "a/lint-staged.config.cjs",
            &format!("module.exports = require('{path}');"),
        );
        repo.git(&["add", "a/lint-staged.config.cjs"]);
        assert_eq!(repo.run("", &["--diff-filter=M"]), expected, "{path}");
    }
    repo.git(&["rm", "-q", "--cached", "a/lint-staged.config.cjs"]);
    fs::remove_file(repo.root.join("a/lint-staged.config.cjs")).unwrap();

    // A broken config does not matter to files that have another one.
    repo.write(
        "a/lint-staged.config.mjs",
        "const project = '../tsconfig.json';\nthrow new Error('broken');\n",
    );
    assert_eq!(repo.run("", &[]), Ok(Vec::new()));
}

/// lint-staged does not count a broken config, so the other one runs where the run starts.
#[test]
fn a_broken_javascript_config_is_not_a_second_config() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }
    let only = rule("a", "a/*.ts");
    let repo = Repo::with(&[
        ("a/x.ts", ""),
        ("a/.lintstagedrc.json", &only),
        (
            "b/lint-staged.config.mjs",
            "const project = '../tsconfig.json';\nthrow new Error('broken');\n",
        ),
    ]);
    repo.git(&["commit", "-q", "-m", "configs"]);
    repo.write("a/x.ts", "changed\n");
    repo.git(&["add", "a/x.ts"]);
    assert_eq!(repo.run("", &[]), Ok(vec!["a a/x.ts".to_owned()]));
}

/// It would be hidden before it can load.
#[test]
fn hide_all_says_when_it_hides_the_config() {
    let repo = Repo::with(&[("x.ts", "")]);
    repo.write("staged.config.mjs", "export default {};\n");
    let error = repo.run("", &["--hide-all"]).unwrap_err();
    assert!(error.contains("Run `git add` on it first"), "{error}");
}

/// The rules are in a program, and nobody knows what it does.
#[test]
fn a_javascript_config_that_changes_files_is_undone() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }
    let config = "import fs from 'node:fs';\nfs.writeFileSync('draft.md', 'generated\\n');\n\
        export default { '*.ts': 'git no-such-command' };\n";
    let repo = Repo::with(&[
        ("draft.md", "old\n"),
        ("lint-staged.config.mjs", config),
        ("x.ts", ""),
    ]);
    repo.write("draft.md", "draft\n");
    assert!(repo.run("", &[]).is_err());
    let draft = fs::read_to_string(repo.root.join("draft.md")).unwrap();
    assert_eq!(draft, "draft\n");
}

#[cfg(unix)]
#[test]
fn a_config_that_is_a_link_applies_where_the_link_is() {
    let config = rule("shared", "*.ts");
    let repo = Repo::with(&[
        ("a/x.ts", ""),
        ("b/x.ts", ""),
        (".config/shared.json", &config),
    ]);
    std::os::unix::fs::symlink("../.config/shared.json", repo.root.join("a/staged.json")).unwrap();
    assert_eq!(repo.run("", &[]), Ok(vec!["shared x.ts".to_owned()]));
}

/// A submodule, or a worktree in a directory of its repository, can use the config around it.
#[test]
fn a_config_above_the_repository_applies_when_there_is_none_inside() {
    let repo = Repo::with(&[("x.ts", ""), ("a/x.ts", "")]);
    fs::remove_file(repo.outside.join("package.json")).unwrap();
    let config = repo.outside.join(".lintstagedrc.json");
    fs::write(config, rule("above", "*.ts")).unwrap();
    assert_eq!(repo.run("", &[]), Ok(vec!["above a/x.ts x.ts".to_owned()]));

    // As in lint-staged, a project with a manifest does not take a config from around it.
    repo.write("package.json", "{}");
    let error = repo.run("a", &[]).unwrap_err();
    assert!(error.contains("no staged configuration found"), "{error}");
}

#[test]
fn a_config_can_come_from_stdin() {
    let repo = Repo::with(&[("a/x.ts", ""), ("x.ts", "")]);
    let start = || {
        repo.staged("a")
            .args(["--config", "-"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };

    let config = rule("stdin", "*.ts");
    for text in [config.replace("{ ", "{\n\t"), config] {
        let mut child = start();
        let mut stdin = child.stdin.take().unwrap();
        // Like for lint-staged, the config ends with its line, and nobody has to close the pipe.
        stdin.write_all(format!("{text}\n").as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        drop(stdin);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("ran stdin x.ts\n"), "{text}: {stderr}");
    }

    for text in ["{ broken".to_owned(), rule("stdin", "*.ts") + "junk\n"] {
        let mut child = start();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success(), "{text}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("failed to read config from stdin"),
            "{text}: {stderr}"
        );
    }
}

/// lint-staged accepts every flag with `no-`, and any flag more than once. The last one counts.
#[test]
fn flags_can_be_repeated_and_negated() {
    let config = rule("root", "*.ts");
    let repo = Repo::with(&[("x.ts", ""), ("staged.json", &config)]);
    let relative = Ok(vec!["root x.ts".to_owned()]);
    for args in [
        &["--allow-empty", "--allow-empty"][..],
        &["--concurrent", "false", "--concurrent=2"],
        &["--no-relative", "--relative"],
        &["--no-stash", "--stash"],
        &["--all", "--no-all", "--diff", "HEAD"],
        &[
            "--no-allow-empty",
            "--no-continue-on-error",
            "--no-debug",
            "--no-fail-on-changes",
            "--no-hide-unstaged",
            "--no-hide-all",
            "--no-quiet",
        ],
    ] {
        assert_eq!(repo.run("", args), relative, "{args:?}");
    }
    let absolute = repo.run("", &["--no-relative"]).unwrap();
    assert!(
        Path::new(&absolute[0]["root ".len()..]).is_absolute(),
        "{absolute:?}"
    );
    assert_eq!(repo.run("", &["--no-verbose"]), Ok(Vec::new()));
}
