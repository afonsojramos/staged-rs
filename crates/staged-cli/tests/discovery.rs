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

    /// Commits everything, and then stages a change of `path` alone.
    fn change_only(&self, path: &str) {
        self.git(&["commit", "-q", "-m", "everything"]);
        self.write(path, "changed\n");
        self.git(&["add", path]);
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

fn has_node() -> bool {
    Command::new("node").arg("--version").output().is_ok()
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

/// Also when the other config is deeper, or has such a pattern too.
#[test]
fn every_pattern_that_reaches_a_file_counts() {
    check(
        &[
            (".lintstagedrc.json", "root", "*.ts"),
            ("a/.lintstagedrc.json", "a", "../b/*.ts"),
            ("b/.lintstagedrc.json", "b", "*.ts"),
            ("a/n/.lintstagedrc.json", "n", "../../b/*.ts"),
        ],
        &[(
            "",
            &[],
            &["a ../b/x.ts", "b x.ts", "n ../../b/x.ts", "root x.ts"],
        )],
    );
}

/// No staged file has these configs as its closest one.
#[test]
fn a_config_that_reaches_outside_is_found_anywhere() {
    let root = rule("root", "*.md");
    let reaching = rule("a", "../b/*.ts");
    let expected = Ok(vec!["a ../b/x.ts".to_owned()]);
    for (path, text) in [
        ("a/.lintstagedrc.json", reaching.clone()),
        // Some programs write JSON like this.
        ("a/.lintstagedrc.json", reaching.replace('/', "\\/")),
        (
            "a/deep/er/staged.json",
            reaching.replace("../", "../../../"),
        ),
    ] {
        let expected = if path.contains("deep") {
            Ok(vec!["a ../../../b/x.ts".to_owned()])
        } else {
            expected.clone()
        };
        let repo = Repo::with(&[("b/x.ts", ""), (".lintstagedrc.json", &root)]);
        repo.change_only("b/x.ts");
        // Git does not track it yet, and also not its directory.
        repo.write(path, &text);
        assert_eq!(repo.run("", &[]), expected, "{path}: {text}");
        repo.git(&["add", path]);
        assert_eq!(
            repo.run("", &["--diff-filter=M"]),
            expected,
            "{path}: {text}"
        );
    }
}

#[test]
fn a_javascript_config_can_reach_outside_too() {
    if !has_node() {
        return;
    }
    let root = rule("root", "*.md");
    let object = rule("a", "../b/*.ts");
    let reaching = format!("export default {object};");
    let repo = Repo::with(&[
        ("b/x.ts", ""),
        (".gitignore", "node_modules\n"),
        (".lintstagedrc.json", &root),
        ("a/lint-staged.config.mjs", &reaching),
        ("rules/shared.mjs", &reaching),
    ]);
    // This one shows that its patterns stay inside, so it does not even load.
    repo.write(
        "c/lint-staged.config.mjs",
        "import '../rules/shared.mjs';\nif (true) throw new Error('not needed');\n\
         export default { '*.ts': (files) => `false ${files} ../b/*.ts` };\n",
    );
    repo.git(&["add", "."]);
    repo.change_only("b/x.ts");
    repo.write("node_modules/shared/index.js", &reaching);
    let expected = Ok(vec!["a ../b/x.ts".to_owned()]);
    let up = "const up = '.' + './b';\n";
    for config in [
        reaching.clone(),
        "export { default } from '../rules/shared.mjs';".to_owned(),
        "import shared from 'shared';\nexport default { ...shared };".to_owned(),
        format!("{up}export default {{ [`${{up}}/*.ts`]: 'echo ran a' }};"),
        format!("{up}export default {{ a: {{ files: `${{up}}/*.ts`, fix: 'echo ran a' }} }};"),
        format!("export default Promise.resolve({object});"),
    ] {
        repo.write("a/lint-staged.config.mjs", &config);
        assert_eq!(repo.run("", &[]), expected, "{config}");
    }

    // A config that does not load does not matter to files that have another one.
    let broken = "const project = '../tsconfig.json';\nthrow new Error('broken');\n";
    repo.write("a/lint-staged.config.mjs", broken);
    let out = repo.staged("").output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Ignoring a config that does not work"));
    assert!(stderr.contains("broken"), "{stderr}");
    // But one with wrong rules does, as in lint-staged, because it can be about these files.
    for wrong in ["{ '../b/*.ts': 3 }", "{}", "{ '*.ts': null }", "3"] {
        repo.write(
            "a/lint-staged.config.mjs",
            &format!("const rules = {wrong};\nexport default rules;"),
        );
        let error = repo.run("", &[]).unwrap_err();
        assert!(error.contains("lint-staged.config.mjs"), "{wrong}: {error}");
    }
    fs::remove_file(repo.root.join("a/lint-staged.config.mjs")).unwrap();
    repo.write("a/.lintstagedrc.json", r#"{ "../b/*.ts": 3 }"#);
    let error = repo.run("", &[]).unwrap_err();
    assert!(error.contains(".lintstagedrc.json"), "{error}");
}

/// Like Node.js, this reads a config that is not UTF-8.
#[test]
fn a_config_in_another_encoding_counts() {
    let root = rule("root", "*.md");
    let repo = Repo::with(&[("b/x.ts", ""), (".lintstagedrc.json", &root)]);
    repo.change_only("b/x.ts");
    let text = b"{ \"../b/*.ts\": \"echo ran caf\xe9\" }";
    fs::create_dir(repo.root.join("a")).unwrap();
    fs::write(repo.root.join("a/.lintstagedrc.json"), text).unwrap();
    let expected = "caf\u{fffd} ../b/x.ts".to_owned();
    assert_eq!(repo.run("", &[]), Ok(vec![expected]));
}

/// lint-staged does not count a config that it cannot read, so the other one runs where the run
/// starts.
#[test]
fn a_broken_javascript_config_is_not_a_second_config() {
    if !has_node() {
        return;
    }
    let only = rule("a", "a/*.ts");
    let program = format!("export default {only};");
    for (path, text) in [
        ("a/.lintstagedrc.json", &only),
        ("a/lint-staged.config.mjs", &program),
    ] {
        let repo = Repo::with(&[("a/x.ts", ""), (path, text), ("b/x.ts", "")]);
        repo.change_only("a/x.ts");
        for broken in [
            "throw new Error('broken');",
            "const project = '../tsconfig.json';\nthrow project;",
            "not a program",
            "export default undefined;",
            "export {};",
            "export const check = () => 'x';",
            "import 'no-such-package';\nexport default { '*': 'x' };",
        ] {
            repo.write("b/lint-staged.config.mjs", broken);
            let expected = Ok(vec!["a a/x.ts".to_owned()]);
            assert_eq!(repo.run("", &[]), expected, "{path}: {broken}");
        }
        // With one that works, each config runs in its own directory, where nothing matches.
        repo.write("b/.lintstagedrc.mjs", "export default { '*': 'x' };");
        assert_eq!(repo.run("", &[]), Ok(Vec::new()), "{path}");
    }

    // When nothing else is a config, there is none.
    let repo = Repo::with(&[
        ("x.ts", ""),
        ("b/lint-staged.config.mjs", "throw 'broken';"),
    ]);
    repo.change_only("x.ts");
    let error = repo.run("", &[]).unwrap_err();
    assert!(error.contains("no staged configuration found"), "{error}");
    repo.write("b/lint-staged.config.mjs", &program);
    assert_eq!(repo.run("", &[]), Ok(Vec::new()));
}

/// Node.js ends before it can say anything, so the run cannot go on.
#[test]
fn a_config_that_waits_forever_fails_the_run() {
    if !has_node() {
        return;
    }
    let root = rule("root", "*.ts");
    let repo = Repo::with(&[("x.ts", ""), (".lintstagedrc.json", &root)]);
    for (path, text) in [
        (
            "b/lint-staged.config.mjs",
            "await new Promise(() => {});\nexport default rules;",
        ),
        (
            "b/lint-staged.config.mjs",
            "console.error('giving up');\nprocess.exit(0);",
        ),
        (
            "staged.config.mjs",
            "export default { '*.ts': () => new Promise(() => {}) };",
        ),
        (
            "staged.config.mjs",
            "export default { '*.ts': { title: 'x', task: () => new Promise(() => {}) } };",
        ),
    ] {
        repo.write(path, text);
        let error = repo.run("", &[]).unwrap_err();
        assert!(error.contains("Node.js ended early"), "{text}: {error}");
        assert_eq!(
            error.contains("giving up"),
            text.contains("giving up"),
            "{error}"
        );
        fs::remove_file(repo.root.join(path)).unwrap();
    }
}

/// A config can start a program that keeps running, and that has the pipes of Node.js.
#[cfg(unix)]
#[test]
fn a_program_that_keeps_running_does_not_stop_the_run() {
    if !has_node() {
        return;
    }
    let start = "import { spawn, execSync } from 'node:child_process';\n\
                 execSync('printf \"\\\\377 no line\"', { stdio: 'inherit' });\n\
                 spawn('sleep', ['100'], { stdio: 'inherit', detached: true }).unref();\n";
    let repo = Repo::with(&[("x.ts", "")]);
    let started = std::time::Instant::now();
    for (rules, expected) in [
        ("{ '*.ts': 'echo ran a' }", "a x.ts"),
        ("{ '*.ts': () => 'echo ran b' }", "b"),
    ] {
        let text = format!("{start}export default {rules};");
        repo.write("staged.config.mjs", &text);
        assert_eq!(repo.run("", &[]), Ok(vec![expected.to_owned()]), "{rules}");
    }
    repo.write("staged.config.mjs", &format!("{start}process.exit(0);"));
    let error = repo.run("", &[]).unwrap_err();
    assert!(error.contains("Node.js ended early"), "{error}");
    assert!(started.elapsed().as_secs() < 90, "{:?}", started.elapsed());
}

/// A directory with the programs that a run needs, but without Node.js.
#[cfg(unix)]
fn bin_without_node(repo: &Repo) -> PathBuf {
    let bin = repo.outside.join("bin");
    fs::create_dir(&bin).unwrap();
    for program in ["git", "echo", "sh"] {
        let found = Command::new("sh")
            .args(["-c", &format!("command -v {program} || which {program}")])
            .output()
            .unwrap();
        let found = String::from_utf8(found.stdout).unwrap();
        // A builtin of the shell has no path.
        let target = match found.trim() {
            path if path.starts_with('/') => path.to_owned(),
            _ => format!("/bin/{program}"),
        };
        std::os::unix::fs::symlink(target, bin.join(program)).unwrap();
    }
    bin
}

/// Without Node.js, everything works that does not depend on a program.
#[cfg(unix)]
#[test]
fn node_is_only_needed_for_what_the_text_does_not_show() {
    let root = rule("root", "*.ts");
    let plain = "export default { '*.ts': () => String('x') };";
    let repo = Repo::with(&[
        ("x.ts", ""),
        (".lintstagedrc.json", &root),
        ("a/staged.config.mjs", plain),
    ]);
    repo.change_only("x.ts");
    let bin = bin_without_node(&repo);
    let run = || finish(repo.staged("").env("PATH", &bin));
    assert_eq!(run(), Ok(vec!["root x.ts".to_owned()]));
    repo.write(
        "b/lint-staged.config.mjs",
        "import rules from 'rules';\nexport default rules;",
    );
    let error = run().unwrap_err();
    assert!(error.contains("b/lint-staged.config.mjs"), "{error}");
    assert!(error.contains("require `node` on PATH"), "{error}");
}

#[cfg(unix)]
#[test]
fn a_javascript_config_that_is_only_data_does_not_need_node() {
    let repo = Repo::with(&[("x.ts", ""), ("a/x.ts", "")]);
    let bin = bin_without_node(&repo);
    let run = |args: &[&str]| finish(repo.staged("").args(args).env("PATH", &bin));
    let module = format!("export default {};\n", rule("a", "*.ts"));
    let common = format!("module.exports = {};\n", rule("a", "*.ts"));
    let typed = format!(
        "import type {{ Configuration }} from 'lint-staged';\n\n\
         const config: Configuration = {};\n\nexport default config;\n",
        rule("a", "*.ts")
    );
    // Whether Node.js accepts the text depends on the name of the file, and on its package.
    let (any, is_module, is_common) =
        ("{}", r#"{ "type": "module" }"#, r#"{ "type": "commonjs" }"#);
    for (name, text, manifest, is_valid) in [
        ("lint-staged.config.mjs", &module, is_common, true),
        ("lint-staged.config.mjs", &common, any, false),
        (".lintstagedrc.cjs", &common, is_module, true),
        (".lintstagedrc.cjs", &module, any, false),
        (".lintstagedrc.js", &module, any, true),
        (".lintstagedrc.js", &module, is_module, true),
        (".lintstagedrc.js", &module, is_common, false),
        (".lintstagedrc.js", &common, any, true),
        (".lintstagedrc.js", &common, is_common, true),
        (".lintstagedrc.js", &common, is_module, false),
        (".lintstagedrc.js", &common, r#"{ "type": 1 }"#, false),
        (".lintstagedrc.js", &common, r#"{ "name": 1 }"#, false),
        (".lintstagedrc.js", &common, r#"{ "type": null }"#, false),
        (".lintstagedrc.js", &common, r#"["commonjs"]"#, false),
        // Node.js looks at both.
        (
            ".lintstagedrc.js",
            &common,
            r#"{ "type": "module", "type": "x" }"#,
            false,
        ),
        (
            ".lintstagedrc.js",
            &common,
            r#"{ "name": 1, "name": "a" }"#,
            false,
        ),
        (".lintstagedrc.js", &common, "{", false),
        (".lintstagedrc.js", &typed, any, false),
        ("staged.config.ts", &typed, any, true),
        ("staged.config.mts", &typed, is_common, true),
        ("staged.config.cts", &typed, any, false),
    ] {
        let what = format!("{name} {manifest}: {text}");
        // The manifest of a directory above counts too.
        repo.write("package.json", manifest);
        repo.write(&format!("a/{name}"), text);
        for args in [&[][..], &["--config", &format!("a/{name}")]] {
            let ran = run(args);
            if is_valid {
                let ran = ran.expect(&what);
                assert!(ran.len() == 1 && ran[0].contains("x.ts"), "{what}: {ran:?}");
            } else {
                let error = ran.unwrap_err();
                assert!(error.contains("require `node` on PATH"), "{what}: {error}");
            }
        }
        fs::remove_file(repo.root.join(format!("a/{name}"))).unwrap();
    }

    // The file that a link leads to has the extension that counts.
    repo.write("package.json", any);
    repo.write("rules/shared.cjs", &common);
    let link = repo.root.join("a/.lintstagedrc.js");
    std::os::unix::fs::symlink("../rules/shared.cjs", &link).unwrap();
    repo.write("a/package.json", is_module);
    assert_eq!(run(&[]), Ok(vec!["a a/x.ts".to_owned()]));
    repo.write("rules/shared.cjs", &module);
    assert!(run(&[]).unwrap_err().contains("require `node` on PATH"));
    fs::remove_file(link).unwrap();

    // A package without a manifest does not belong to the one around `node_modules`. Node.js does not
    // read types there.
    repo.write("package.json", is_common);
    repo.write("a/package.json", any);
    for (ending, is_valid) in [("js", true), ("mjs", true), ("ts", false)] {
        repo.write(&format!("node_modules/shared.{ending}"), &module);
        let link = repo.root.join(format!("a/staged.config.{ending}"));
        std::os::unix::fs::symlink(format!("../node_modules/shared.{ending}"), &link).unwrap();
        assert_eq!(run(&[]).is_ok(), is_valid, "{ending}");
        fs::remove_file(link).unwrap();
    }
}

/// A function that always returns the same commands is data too. They do not get the files.
#[cfg(unix)]
#[test]
fn a_function_that_returns_fixed_commands_does_not_need_node() {
    let repo = Repo::with(&[("x.ts", ""), ("y.md", "")]);
    let bin = bin_without_node(&repo);
    let text = "export default {
        '*.ts': () => 'echo ran one',
        '*.{ts,md}': async (files) => { return ['echo ran two', ['echo ran three']]; },
        'x.*': ['echo ran four', () => 'echo ran five'],
        six: { files: '*.md', fix: ['echo ran six', () => 'echo ran seven'] },
        eight: { files: '*.md', fix: ['echo ran eight', () => 'echo ran nine'], passFiles: false },
        // No file matches.
        '*.css': () => 'false',
    };";
    repo.write("staged.config.mjs", text);
    let ran = [
        "eight",
        "five",
        "four x.ts",
        "nine",
        "one",
        "seven",
        "six y.md",
        "three",
        "two",
    ];
    let expected = Ok(ran.map(str::to_owned).to_vec());
    for args in [&[][..], &["--config", "staged.config.mjs"], &["--check"]] {
        let without_node = finish(repo.staged("").args(args).env("PATH", &bin));
        assert_eq!(without_node, expected, "{args:?}");
    }
    if has_node() {
        // The same as a program.
        repo.write("staged.config.mjs", &format!("import 'node:fs';\n{text}"));
        assert_eq!(repo.run("", &[]), expected);
        assert!(finish(repo.staged("").env("PATH", &bin)).is_err());
    }
}

/// Like lint-staged, this reads a config before it hides anything, unless the config is a program.
#[test]
fn a_config_that_is_only_data_counts_as_it_is_on_disk() {
    let old = rule("old", "*.ts");
    let new = rule("new", "*.ts");
    for (name, old, new) in [
        ("staged.json", old.clone(), new.clone()),
        (
            "staged.config.mjs",
            format!("export default {old};"),
            format!("export default {new};"),
        ),
    ] {
        let repo = Repo::with(&[("x.ts", ""), (name, &old)]);
        repo.write(name, &new);
        for args in [&[][..], &["--hide-unstaged"], &["--config", name]] {
            assert_eq!(
                repo.run("", args),
                Ok(vec!["new x.ts".to_owned()]),
                "{name} {args:?}"
            );
            assert_eq!(
                fs::read_to_string(repo.root.join(name)).unwrap(),
                new,
                "{name}"
            );
        }
        let repo = Repo::with(&[("x.ts", "")]);
        repo.write(name, &new);
        for args in [&["--hide-all"][..], &["--hide-all", "--config", name]] {
            assert_eq!(
                repo.run("", args),
                Ok(vec!["new x.ts".to_owned()]),
                "{name} {args:?}"
            );
            assert_eq!(
                fs::read_to_string(repo.root.join(name)).unwrap(),
                new,
                "{name}"
            );
        }
    }
}

/// JSON and JavaScript take the last value. YAML does not allow the same key twice.
#[test]
fn equal_keys_count_like_in_lint_staged() {
    let twice = r#"{ "*.ts": "echo ran first", "*.md": "x", "*.ts": "echo ran last" }"#;
    let last = Ok(vec!["last x.ts".to_owned()]);
    let named = "\"files\": \"*.md\", \"files\": \"*.ts\", \"fix\": \"echo ran last\"";
    for (name, text) in [
        (".lintstagedrc.json", twice.to_owned()),
        ("lint-staged.config.mjs", format!("export default {twice};")),
        (
            "package.json",
            format!(r#"{{ "lint-staged": {{ "*.ts": "false" }}, "lint-staged": {twice} }}"#),
        ),
        ("staged.json", format!(r#"{{ "lint": {{ {named} }} }}"#)),
    ] {
        if name.contains("config") && !has_node() {
            continue;
        }
        let repo = Repo::with(&[("x.ts", "")]);
        repo.write(name, &text);
        assert_eq!(repo.run("", &[]), last, "{name}");
        if matches!(name, ".lintstagedrc.json" | "staged.json") {
            let mut run = repo.staged("");
            run.args(["--config", "-"])
                .stdin(fs::File::open(repo.root.join(name)).unwrap());
            assert_eq!(finish(&mut run), last, "{name}");
        }
    }
    let repo = Repo::with(&[("x.ts", "")]);
    let yaml = "'*.ts': echo ran first\n'*.ts': echo ran last\n";
    // Without an extension, a config is YAML, also when it looks like JSON.
    for (name, text) in [
        (".lintstagedrc.yaml", yaml),
        (".lintstagedrc", yaml),
        (".lintstagedrc", twice),
    ] {
        repo.write(name, text);
        let error = repo.run("", &[]).unwrap_err();
        assert!(error.contains("duplicate entry"), "{name}: {error}");
        // Another config can work.
        repo.write(".lintstagedrc.json", twice);
        assert_eq!(repo.run("", &[]), last, "{name}");
        fs::remove_file(repo.root.join(".lintstagedrc.json")).unwrap();
        fs::remove_file(repo.root.join(name)).unwrap();
    }
}

/// As in lint-staged, except in the directory where the run starts.
#[test]
fn a_config_that_git_leaves_out_does_not_count() {
    let (root, a) = (rule("root", "*.ts"), rule("a", "*.ts"));
    let repo = Repo::with(&[FILES[0], FILES[1], (".lintstagedrc.json", &root)]);
    repo.write("a/.lintstagedrc.json", &a);
    let separate = Ok(vec!["a x.ts".to_owned(), "root x.ts".to_owned()]);
    let without = Ok(vec!["root a/x.ts x.ts".to_owned()]);
    assert_eq!(repo.run("", &[]), separate);
    repo.write(".git/info/exclude", ".lintstagedrc.json\n");
    assert_eq!(repo.run("", &[]), without);
    assert_eq!(repo.run("a", &[]), Ok(vec!["a x.ts".to_owned()]));

    repo.git(&["add", "-f", "a/.lintstagedrc.json"]);
    assert_eq!(repo.run("", &[]), separate);
    repo.git(&["update-index", "--skip-worktree", "a/.lintstagedrc.json"]);
    assert_eq!(repo.run("", &[]), without);
}

/// lint-staged takes the first name in the alphabet.
#[test]
fn one_of_several_configs_in_a_directory_applies() {
    // Together they are several configs, also when they are above the directory of the run.
    check(
        &[
            (".lintstagedrc.json", "json", "*.ts"),
            (".lintstagedrc.yaml", "yaml", "*.ts"),
        ],
        &[("a", &[], &["json a/n/x.ts a/x.ts"])],
    );

    let names = [
        "staged.json",
        ".lintstagedrc",
        ".lintstagedrc.json",
        ".lintstagedrc.yaml",
        "lint-staged.config.mjs",
    ];
    let repo = Repo::with(&[FILES[0]]);
    repo.write(
        "package.json",
        &format!(r#"{{ "lint-staged": {} }}"#, rule("package.json", "*.ts")),
    );
    for name in names.iter().rev() {
        let mut text = rule(name, "*.ts");
        if name.contains(".config.") {
            if !has_node() {
                continue;
            }
            text.insert_str(0, "export default ");
        }
        repo.write(name, &text);
        assert_eq!(repo.run("", &[]), Ok(vec![format!("{name} x.ts")]));
    }
}

/// As in lint-staged, all configs load in one process, where the run starts.
#[test]
fn code_of_a_config_sees_where_the_run_starts() {
    if !has_node() {
        return;
    }
    let config = |name: &str| {
        format!(
            "import path from 'node:path';\nconst loaded = process.cwd();\n\
             const at = () => [loaded, process.cwd()].map((dir) => path.basename(dir)).join(' ');\n\
             export default {{\n\
             '*.ts': async () => `echo ran {name} ${{at()}}`,\n\
             'x.*': {{ title: 'task', async task(files, {{ log }}) {{ log('ran {name} task', at()); }} }},\n\
             }};\n"
        )
    };
    for name in ["lint-staged.config.mjs", "staged.config.mjs"] {
        let repo = Repo::with(&FILES);
        repo.write(&format!("a/{name}"), &config("a"));
        repo.write(&format!("b/{name}"), &config("b"));
        let ran = |dir: &str, configs: &[&str]| -> Result<Vec<String>, String> {
            let lines = configs
                .iter()
                .flat_map(|config| ["", " task"].map(|kind| format!("{config}{kind} {dir} {dir}")));
            Ok(lines.collect())
        };
        assert_eq!(repo.run("", &["--no-relative"]), ran("repo", &["a", "b"]));
        assert_eq!(repo.run("a", &["--no-relative"]), ran("a", &["a"]));
        let args = ["--no-relative", "--cwd", "a"];
        assert_eq!(repo.run("", &args), ran("repo", &["a"]));
        let config = format!("../a/{name}");
        let args = ["--no-relative", "--cwd", "../a", "--config", &config];
        assert_eq!(repo.run("b", &args), ran("b", &["a"]));
    }
}

/// lint-staged ends with an error too.
#[test]
fn code_that_fails_after_the_config_loaded_fails_the_run() {
    if !has_node() {
        return;
    }
    let fail = "const fail = async () => { await null; throw new Error('late failure'); };\n";
    for rules in [
        "fail();\nexport default { '*.ts': 'echo ran a' };",
        "setTimeout(fail, 100);\nexport default { '*.ts': 'echo ran a' };",
        "setTimeout(fail, 100);\nexport default { '*.md': 'echo ran a' };",
        "export default { '*.ts': () => { fail(); return 'echo ran a'; } };",
        "export default { '*.ts': () => { setTimeout(fail, 200); return 'echo ran a'; } };",
        "export default { '*.ts': { title: 'a', async task() { setTimeout(fail, 100); } } };",
        "setTimeout(() => { process.exitCode = 3; }, 100);\nexport default { '*.ts': 'echo ran a' };",
    ] {
        let repo = Repo::with(&[("x.ts", "1\n2\n3\n")]);
        repo.write("staged.config.mjs", &format!("{fail}{rules}"));
        repo.write("x.ts", "1\n2\n3\nunstaged\n");
        for args in [&[][..], &["--quiet"], &["--config", "staged.config.mjs"]] {
            let error = repo.run("", args).unwrap_err();
            let is_expected = error.contains("late failure") || rules.contains("exitCode");
            assert!(is_expected, "{rules} {args:?}: {error}");
        }
        let text = fs::read_to_string(repo.root.join("x.ts")).unwrap();
        assert_eq!(text, "1\n2\n3\nunstaged\n", "{rules}");
    }
}

/// Otherwise it could overwrite changes that nothing has a copy of.
#[test]
fn a_config_loads_after_the_backup_also_when_the_user_names_it() {
    if !has_node() {
        return;
    }
    let config = "import fs from 'node:fs';\nfs.writeFileSync('draft.md', 'generated\\n');\n\
        export default { '*.ts': 'git no-such-command' };\n";
    for args in [
        &["--config", "custom.mjs"][..],
        &["--cwd", "a", "--config", "custom.mjs"],
    ] {
        let repo = Repo::with(&[
            ("draft.md", "old\n"),
            ("custom.mjs", config),
            ("x.ts", ""),
            ("a/x.ts", ""),
        ]);
        repo.write("draft.md", "draft\n");
        assert!(repo.run("", args).is_err());
        let draft = fs::read_to_string(repo.root.join("draft.md")).unwrap();
        assert_eq!(draft, "draft\n", "{args:?}");
    }
    let repo = Repo::with(&[("x.ts", "")]);
    let error = repo.run("", &["--config", "none.mjs"]).unwrap_err();
    assert!(error.contains("there is no config `none.mjs`"), "{error}");
    repo.write(
        "custom.mjs",
        "export default { '*.ts': () => String('echo ran a') };",
    );
    let args = ["--config", "custom.mjs", "--hide-all"];
    let error = repo.run("", &args).unwrap_err();
    assert!(error.contains("Run `git add` on it first"), "{error}");
}

#[test]
fn the_first_config_that_works_counts_in_a_directory() {
    let root = rule("root", "*.md");
    let reaching = rule("a", "../b/*.ts");
    let repo = Repo::with(&[("b/x.ts", ""), (".lintstagedrc.json", &root)]);
    repo.change_only("b/x.ts");
    repo.write("a/.lintstagedrc.yaml", &reaching);
    repo.write("a/.lintstagedrc.json", "{");
    let expected = Ok(vec!["a ../b/x.ts".to_owned()]);
    assert_eq!(repo.run("", &[]), expected);
    if has_node() {
        // Its text only says that no pattern starts with `../`, and not that it works.
        let program = "throw new Error('broken');\nexport default { '*': 'x' };\n";
        repo.write("a/.lintstagedrc.cjs", program);
        assert_eq!(repo.run("", &[]), expected);
        repo.write("a/.lintstagedrc.cjs", "module.exports = { '*': 'x' };\n");
        assert_eq!(repo.run("", &[]), Ok(Vec::new()));
        fs::remove_file(repo.root.join("a/.lintstagedrc.cjs")).unwrap();
    }
    repo.write("a/staged.json", &rule("a", "*.ts"));
    assert_eq!(repo.run("", &[]), Ok(Vec::new()));
}

/// The same for the files in the directory itself.
#[test]
fn a_broken_config_does_not_hide_one_next_to_it() {
    let good = rule("good", "*.ts");
    let root = rule("root", "*.ts");
    let repo = Repo::with(&[("a/x.ts", ""), (".lintstagedrc.json", &root)]);
    repo.write("a/.lintstagedrc.yaml", &good);
    repo.write("a/.lintstagedrc", "{");
    let expected = Ok(vec!["good x.ts".to_owned()]);
    assert_eq!(repo.run("", &[]), expected);
    if has_node() {
        repo.write("a/.lintstagedrc.cjs", "throw new Error('broken');");
        repo.write("a/.lintstagedrc.mjs", "export default undefined;");
        assert_eq!(repo.run("", &[]), expected);
    }
    // One of them has to work. The one above is for other files.
    fs::remove_file(repo.root.join("a/.lintstagedrc.yaml")).unwrap();
    let error = repo.run("", &[]).unwrap_err();
    assert!(error.contains("failed to parse config"), "{error}");
    assert!(error.contains(".lintstagedrc"), "{error}");
}

/// As in lint-staged, also when no staged file needs it.
#[test]
fn a_config_with_wrong_values_fails_the_run() {
    let root = rule("root", "*.ts");
    let repo = Repo::with(&[("x.ts", ""), (".lintstagedrc.json", &root)]);
    for (text, is_wrong) in [
        ("{}", true),
        (r#"{ "*": 3 }"#, true),
        (r#""../*.ts""#, true),
        ("[]", true),
        // For lint-staged, these are not a config.
        ("{", false),
        ("null", false),
        ("", false),
    ] {
        repo.write("a/.lintstagedrc.json", text);
        let ran = repo.run("", &[]);
        assert_eq!(ran.is_err(), is_wrong, "{text}: {ran:?}");
    }
    // Another config next to it does not matter, unless it is one of ours.
    repo.write("a/.lintstagedrc.json", "{}");
    repo.write("a/.lintstagedrc", &root);
    assert!(repo.run("", &[]).is_err());
    repo.write("a/staged.json", &root);
    assert!(repo.run("", &[]).is_ok());
    for name in [".lintstagedrc.json", ".lintstagedrc", "staged.json"] {
        fs::remove_file(repo.root.join("a").join(name)).unwrap();
    }
    for (text, is_wrong) in [
        (r#"{ "lint-staged": {} }"#, true),
        (r#"{ "lint-staged": true }"#, true),
        (r#"{ "lint-staged": "x" }"#, true),
        (r#"{ "lint-staged": 1 }"#, true),
        (r#"{ "lint-staged": false }"#, false),
        (r#"{ "lint-staged": "" }"#, false),
        (r#"{ "lint-staged": 0 }"#, false),
        (r#"{ "lint-staged": null }"#, false),
        (r#"["lint-staged"]"#, false),
        ("{ lint-staged", false),
    ] {
        repo.write("a/package.json", text);
        let ran = repo.run("", &[]);
        assert_eq!(ran.is_err(), is_wrong, "{text}: {ran:?}");
    }
}

/// `staged` removes the braces, and JSON can have any letter in another form.
#[test]
fn a_pattern_that_reaches_outside_can_be_written_differently() {
    let root = rule("root", "*.md");
    for (path, text) in [
        ("a/.lintstagedrc.json", rule("a", ".{.}/b/*.ts")),
        (
            "a/package.json",
            format!(r#"{{ "lint-\u0073taged": {} }}"#, rule("a", "../b/*.ts")),
        ),
        (
            "a/lint-staged.config.mjs",
            format!("export default {};", rule("a", ".{.}/b/*.ts")),
        ),
    ] {
        if path.ends_with("mjs") && !has_node() {
            continue;
        }
        let repo = Repo::with(&[("b/x.ts", ""), (".lintstagedrc.json", &root), (path, &text)]);
        repo.change_only("b/x.ts");
        assert_eq!(
            repo.run("", &[]),
            Ok(vec!["a ../b/x.ts".to_owned()]),
            "{text}"
        );
    }
}

/// In lint-staged, the only config gets all files when it has a pattern that starts with `../`.
#[test]
fn the_only_config_can_match_files_that_no_config_is_close_to() {
    let config = r#"{ "../*.md": "echo ran up", "*.ts": "echo ran a" }"#;
    let repo = Repo::with(&[
        FILES[0],
        FILES[1],
        FILES[3],
        ("a/.lintstagedrc.json", config),
    ]);
    let ran = |files: &str| Ok(vec![format!("a {files}")]);
    assert_eq!(repo.run("", &[]), ran("a/x.ts b/x.ts x.ts"));
    assert_eq!(repo.run("a", &[]), ran("x.ts"));

    // Also when the rule with the pattern is turned off.
    let config = r#"{ "../*.md": [], "*.ts": "echo ran a" }"#;
    repo.write("a/.lintstagedrc.json", config);
    assert_eq!(repo.run("", &[]), ran("a/x.ts b/x.ts x.ts"));
    let args = ["--config", "a/.lintstagedrc.json"];
    assert_eq!(repo.run("", &args), ran("a/x.ts b/x.ts x.ts"));

    // Nothing says that such a rule ran.
    repo.write("a/.lintstagedrc.json", r#"{ "*.ts": [] }"#);
    for args in [&[][..], &args] {
        let out = repo.staged("").args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(stderr.contains("no staged files match"), "{stderr}");
    }
}

/// Hiding unstaged changes brings the committed version back, and that is the one that runs.
#[test]
fn the_version_of_a_config_that_runs_decides() {
    if !has_node() {
        return;
    }
    let root = rule("root", "*.md");
    let committed = format!("export default {};", rule("a", "../b/*.ts"));
    let repo = Repo::with(&[
        ("b/x.ts", ""),
        (".lintstagedrc.json", &root),
        ("a/lint-staged.config.mjs", &committed),
    ]);
    repo.change_only("b/x.ts");
    for unstaged in [
        "export default { '*.ts': () => String('x') };",
        "const rules = Object({ '*.ts': 'x' });\nexport default rules;",
    ] {
        repo.write("a/lint-staged.config.mjs", unstaged);
        let expected = Ok(vec!["a ../b/x.ts".to_owned()]);
        assert_eq!(repo.run("", &["--hide-unstaged"]), expected, "{unstaged}");
        assert_eq!(repo.run("", &[]), Ok(Vec::new()), "{unstaged}");
    }
}

/// The same when the config is a link to the file that changes.
#[cfg(unix)]
#[test]
fn the_version_that_a_link_leads_to_decides() {
    if !has_node() {
        return;
    }
    let root = rule("root", "*.md");
    let committed = format!("export default {};", rule("a", "../b/*.ts"));
    let repo = Repo::with(&[
        ("b/x.ts", ""),
        (".lintstagedrc.json", &root),
        ("rules.mjs", &committed),
        ("a/y.ts", ""),
    ]);
    let link = repo.root.join("a/lint-staged.config.mjs");
    std::os::unix::fs::symlink("../rules.mjs", link).unwrap();
    repo.git(&["add", "a"]);
    repo.change_only("b/x.ts");
    repo.write("rules.mjs", "export default { '*.ts': () => String('x') };");
    let expected = Ok(vec!["a ../b/x.ts".to_owned()]);
    assert_eq!(repo.run("", &["--hide-unstaged"]), expected);
}

/// With `--cwd`, the first config with a pattern that starts with `../` gets all files. That depends
/// on the order in which lint-staged sorts paths.
#[test]
fn the_first_config_that_reaches_outside_is_the_one_of_lint_staged() {
    let config =
        |name: &str| format!(r#"{{ "../*.md": "echo ran {name}", "*.ts": "echo ran {name}" }}"#);
    for (first, second) in [("apps_admin", "apps"), ("a", "Z"), ("a-b", "a")] {
        let repo = Repo::with(&[("b/x.ts", "")]);
        repo.write(&format!("{first}/.lintstagedrc.json"), &config("first"));
        repo.write(&format!("{second}/.lintstagedrc.json"), &config("second"));
        let expected = Ok(vec!["first b/x.ts".to_owned()]);
        assert_eq!(repo.run("", &["--cwd", "."]), expected, "{first} {second}");
    }
}

/// Nothing else has a copy of these changes.
#[test]
fn a_config_cannot_overwrite_unstaged_changes() {
    if !has_node() {
        return;
    }
    let write = "import fs from 'node:fs';\nconst write = () => fs.writeFileSync('draft.md', 'generated\\n');\n";
    for rules in [
        "write();\nexport default { '*.ts': 'echo ran a' };",
        "export default { '*.ts': () => { write(); return 'echo ran a'; } };",
    ] {
        let repo = Repo::with(&[("draft.md", "old\n"), ("clean.md", ""), ("x.ts", "")]);
        repo.write("staged.config.mjs", &format!("{write}{rules}"));
        repo.change_only("x.ts");
        repo.write("draft.md", "draft\n");
        for args in [
            &[][..],
            &["--check"],
            &["--no-revert"],
            &["--config", "staged.config.mjs"],
        ] {
            let error = repo.run("", args).unwrap_err();
            assert!(error.contains("draft.md"), "{args:?}: {error}");
            let draft = fs::read_to_string(repo.root.join("draft.md")).unwrap();
            assert_eq!(draft, "draft\n", "{args:?} {rules}");
        }

        // Without unstaged changes, Git has the old version, and only `--check` minds.
        repo.write("draft.md", "old\n");
        let error = repo.run("", &["--check"]).unwrap_err();
        assert!(
            error.contains("these files need fixing: draft.md"),
            "{error}"
        );
        let draft = fs::read_to_string(repo.root.join("draft.md")).unwrap();
        assert_eq!(draft, "old\n");
        let ran = repo.run("", &[]).unwrap();
        assert!(ran[0].starts_with('a'), "{ran:?}");
    }

    // Cancelling after a JS rule generator overwrites a visible draft under `--no-revert` must
    // still roll back the backup and exit 130 instead of keeping the overwritten file.
    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let repo = Repo::with(&[("draft.md", "old\n"), ("x.ts", "")]);
        let marker = repo.root.join(".git/wrote-draft");
        repo.write(
            "staged.config.mjs",
            &format!(
                "import fs from 'node:fs';\n\
                 export default {{\n\
                   '*.ts': async () => {{\n\
                     fs.writeFileSync('draft.md', 'generated\\n');\n\
                     fs.writeFileSync({marker:?}, '1');\n\
                     await new Promise((r) => setTimeout(r, 30000));\n\
                     return 'echo ran';\n\
                   }}\n\
                 }};\n"
            ),
        );
        repo.change_only("x.ts");
        repo.write("draft.md", "draft\n");
        let staged_before = Command::new("git")
            .current_dir(&repo.root)
            .args(["show", ":x.ts"])
            .output()
            .unwrap();
        assert!(staged_before.status.success());

        let child = Command::new(env!("CARGO_BIN_EXE_staged"))
            .current_dir(&repo.root)
            .args(["--no-revert"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(marker.exists(), "JS resolver did not write draft in time");
        let pid = child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap()
                .success()
        );
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(130),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read_to_string(repo.root.join("draft.md")).unwrap(),
            "draft\n"
        );
        let staged_after = Command::new("git")
            .current_dir(&repo.root)
            .args(["show", ":x.ts"])
            .output()
            .unwrap();
        assert!(staged_after.status.success());
        assert_eq!(staged_after.stdout, staged_before.stdout);
        let staged_names = Command::new("git")
            .current_dir(&repo.root)
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&staged_names.stdout).trim(), "x.ts");
    }
}

/// A hook can get paths that are relative to the root of the repository.
#[test]
fn git_can_have_a_relative_directory() {
    let config = rule("a", "*.ts");
    let repo = Repo::with(&[FILES[1], FILES[3], ("a/staged.json", &config)]);
    let ran = finish(
        repo.staged("")
            .args(["--repo-root", ".", "--cwd", "a"])
            .env("GIT_DIR", ".git")
            .env("GIT_INDEX_FILE", ".git/index"),
    );
    assert_eq!(ran, Ok(vec!["a x.ts".to_owned()]));
}

/// It would be hidden before it can load.
#[test]
fn hide_all_says_when_it_hides_the_config() {
    let repo = Repo::with(&[("x.ts", "")]);
    repo.write("staged.config.mjs", "export default Object();\n");
    let error = repo.run("", &["--hide-all"]).unwrap_err();
    assert!(error.contains("Run `git add` on it first"), "{error}");

    // The same for one that staged files may need.
    fs::remove_file(repo.root.join("staged.config.mjs")).unwrap();
    let config = rule("root", "*.ts");
    repo.write("staged.json", &config);
    repo.write(
        "a/staged.config.mjs",
        "const rules = Object();\nexport default rules;\n",
    );
    let error = repo.run("", &["--hide-all"]).unwrap_err();
    assert!(error.contains("Run `git add` on it first"), "{error}");
    if !has_node() {
        return;
    }

    // The same for a file that a config needs.
    let config = "import rules from './rules.mjs';\nexport default rules;\n";
    repo.write("a/staged.config.mjs", config);
    repo.git(&["add", "a/staged.config.mjs"]);
    repo.write(
        "a/rules.mjs",
        "export default { '../*.ts': 'echo ran a' };\n",
    );
    let error = repo.run("", &["--hide-all"]).unwrap_err();
    assert!(error.contains("rules.mjs"), "{error}");
    assert!(error.contains("run `git add` on it first"), "{error}");
}

/// The rules are in a program, and nobody knows what it does.
#[test]
fn a_javascript_config_that_changes_files_is_undone() {
    if !has_node() {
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

/// When a higher-precedence dynamic JS config succeeds in a directory, any shadowed lower-precedence
/// dynamic JS config in the same directory must never be loaded or executed.
#[test]
fn shadowed_dynamic_js_config_is_never_executed() {
    if !has_node() {
        return;
    }
    let repo = Repo::with(&[("x.ts", "")]);
    let poison_marker = repo.root.join(".git/shadowed-ran");
    repo.write(
        "staged.config.mjs",
        "export default { '*.ts': (files) => `echo ran winner ${files.join(' ')}` };\n",
    );
    repo.write(
        "lint-staged.config.js",
        &format!(
            "const fs = require('node:fs');\n\
             fs.writeFileSync({poison_marker:?}, 'ran');\n\
             throw new Error('shadowed config must never execute');\n"
        ),
    );
    assert_eq!(repo.run("", &[]), Ok(vec!["winner x.ts".to_owned()]));
    assert!(
        !poison_marker.exists(),
        "shadowed lower-precedence JS config was executed!"
    );
}
