use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static CLI_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_repo(label: &str) -> PathBuf {
    let id = CLI_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "staged-cli-test-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "test@example.com"]);
    run_git(&dir, &["config", "commit.gpgsign", "false"]);
    run_git(&dir, &["config", "core.autocrlf", "false"]);
    dir
}

fn run_git(dir: &PathBuf, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Verifies `GIT_INDEX_FILE` handling during a real `git commit -a` and `git commit <file>`
/// pre-commit hook invocation (caught on PDF pages 23-24).
#[test]
fn git_commit_only_and_commit_all_hook_honor_git_index_file() {
    let repo = temp_repo("hook-index-file");
    // The hook runs in a shell, also on Windows.
    let bin = env!("CARGO_BIN_EXE_staged").replace('\\', "/");

    fs::write(
        repo.join(".stagedrc.json"),
        r#"{ "*.ts": "sh -c 'for f in \"$@\"; do sed \"s/raw/FORMATTED/\" \"$f\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; done' sh" }"#,
    )
    .unwrap();
    fs::write(repo.join("a.ts"), "init\n").unwrap();
    fs::write(repo.join("b.ts"), "init\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    let hook_path = repo.join(".git/hooks/pre-commit");
    fs::write(&hook_path, format!("#!/bin/sh\nexec \"{bin}\"\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // `git commit <file>` (--only) sets GIT_INDEX_FILE to a temporary index file!
    fs::write(repo.join("a.ts"), "raw-a\n").unwrap();
    fs::write(repo.join("b.ts"), "raw-b\n").unwrap();
    run_git(&repo, &["commit", "-m", "only a", "a.ts"]);

    assert_eq!(run_git(&repo, &["show", "HEAD:a.ts"]), "FORMATTED-a\n");
    assert_eq!(run_git(&repo, &["show", "HEAD:b.ts"]), "init\n");
    assert_eq!(fs::read_to_string(repo.join("b.ts")).unwrap(), "raw-b\n");

    // `git commit -a` also uses GIT_INDEX_FILE!
    run_git(&repo, &["commit", "-a", "-m", "all b"]);
    assert_eq!(run_git(&repo, &["show", "HEAD:b.ts"]), "FORMATTED-b\n");

    let _ = fs::remove_dir_all(&repo);
}

/// Verifies monorepo workspace-root config discovery when invoked from a sub-package (#2177)
/// and declaration-order preservation in TOML configs.
#[test]
fn monorepo_subpackage_config_discovery_and_toml_order() {
    let repo = temp_repo("monorepo-toml");
    let bin = env!("CARGO_BIN_EXE_staged");

    fs::write(
        repo.join("staged.toml"),
        r#"
[zz-first]
files = "*"
fix = "sh -c 'for f in \"$@\"; do sed \"s/v0/v1/\" \"$f\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; done' sh"

[aa-second]
files = "*.ts"
fix = "sh -c 'for f in \"$@\"; do sed \"s/v1/v2/\" \"$f\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; done' sh"
"#,
    )
    .unwrap();
    fs::create_dir_all(repo.join("packages/app")).unwrap();
    fs::write(repo.join("packages/app/index.ts"), "base\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    fs::write(repo.join("packages/app/index.ts"), "v0\n").unwrap();
    run_git(&repo, &["add", "packages/app/index.ts"]);

    // Run `staged` from inside `packages/app` with no explicit `--config`. Both rules rewrite
    // the same file, so they run in config order.
    let out = Command::new(bin)
        .current_dir(repo.join("packages/app"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "staged failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(run_git(&repo, &["show", ":packages/app/index.ts"]), "v2\n");

    let _ = fs::remove_dir_all(&repo);
}

fn write_executable(path: &std::path::Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }
}

/// Each staged file uses its closest config (lint-staged multi-config behavior); commands run in
/// that config's directory and resolve bare binaries from the nearest `node_modules/.bin`.
#[cfg(unix)]
#[test]
fn nested_configs_yaml_and_node_modules_bin_resolution() {
    let repo = temp_repo("nested-yaml");
    let bin = env!("CARGO_BIN_EXE_staged");

    // Root config (YAML) appends "root" via a root-level node_modules binary.
    fs::write(repo.join(".lintstagedrc.yml"), "'*.txt': tag-file\n").unwrap();
    write_executable(
        &repo.join("node_modules/.bin/tag-file"),
        "#!/bin/sh\nfor f in \"$@\"; do echo \"root:$(basename \"$PWD\")\" >> \"$f\"; done\n",
    );
    // Package config (extensionless YAML) shadows the root config for files under packages/app,
    // and its own node_modules/.bin wins over the root one.
    fs::create_dir_all(repo.join("packages/app")).unwrap();
    fs::write(
        repo.join("packages/app/.lintstagedrc"),
        "\"*.txt\":\n  - tag-file\n",
    )
    .unwrap();
    write_executable(
        &repo.join("packages/app/node_modules/.bin/tag-file"),
        "#!/bin/sh\nfor f in \"$@\"; do echo \"app:$(basename \"$PWD\")\" >> \"$f\"; done\n",
    );
    fs::write(repo.join(".gitignore"), "node_modules\n").unwrap();
    fs::write(repo.join("top.txt"), "top\n").unwrap();
    fs::write(repo.join("packages/app/inner.txt"), "inner\n").unwrap();
    run_git(&repo, &["add", "-A"]);

    let out = Command::new(bin).current_dir(&repo).output().unwrap();
    assert!(
        out.status.success(),
        "staged failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let repo_name = repo.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(
        run_git(&repo, &["show", ":top.txt"]),
        format!("top\nroot:{repo_name}\n")
    );
    assert_eq!(
        run_git(&repo, &["show", ":packages/app/inner.txt"]),
        "inner\napp:app\n"
    );

    let _ = fs::remove_dir_all(&repo);
}

/// A repo with staged files but no config anywhere exits non-zero with a clear message.
#[test]
fn missing_config_fails_clearly() {
    let repo = temp_repo("no-config");
    let bin = env!("CARGO_BIN_EXE_staged");
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    run_git(&repo, &["add", "-A"]);

    let out = Command::new(bin).current_dir(&repo).output().unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no staged configuration found"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&repo);
}

/// `git commit <paths>` (`--only`) commits a temporary index (`next-index-*.lock`) and then
/// writes `.git/index.lock` as the new index. Task fixes staged only into the temporary index
/// would leave a diff that reverts them in the real index after the commit.
#[test]
fn commit_only_leaves_no_diff_after_task_fixes() {
    let repo = temp_repo("commit-only-index");
    let bin = env!("CARGO_BIN_EXE_staged").replace('\\', "/");
    fs::write(
        repo.join(".stagedrc.json"),
        r#"{ "*.ts": "sh -c 'for f in \"$@\"; do sed \"s/raw/FORMATTED/\" \"$f\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; done' sh" }"#,
    )
    .unwrap();
    fs::write(repo.join("a.ts"), "init\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    write_executable(
        &repo.join(".git/hooks/pre-commit"),
        &format!("#!/bin/sh\nexec \"{bin}\"\n"),
    );

    fs::write(repo.join("a.ts"), "raw-a\n").unwrap();
    run_git(&repo, &["commit", "-m", "only a", "a.ts"]);

    assert_eq!(run_git(&repo, &["show", "HEAD:a.ts"]), "FORMATTED-a\n");
    assert_eq!(run_git(&repo, &["show", ":a.ts"]), "FORMATTED-a\n");
    assert_eq!(run_git(&repo, &["status", "--porcelain"]), "");

    let _ = fs::remove_dir_all(&repo);
}

/// `git commit <paths>` only commits these files, but a task can change another one whose unstaged
/// edits are hidden. The change belongs into the working tree, together with the edits.
/// With `--diff` or `--all`, a hook also checks files that are not part of `git commit <paths>`.
/// What the user staged there for the next commit stays, and nothing else gets into this one.
#[test]
fn commit_only_takes_no_other_files_that_a_task_fixes() {
    for (flags, adds) in [
        ("--diff HEAD", ""),
        ("--all", ""),
        ("--diff HEAD", "git add -- \"$@\"\n"),
        ("--all", "git add -- \"$@\"\n"),
    ] {
        let repo = temp_repo("commit-only-other-files");
        let bin = env!("CARGO_BIN_EXE_staged").replace('\\', "/");
        fs::write(repo.join("a.ts"), "a\n").unwrap();
        fs::write(repo.join("b.ts"), "b\n").unwrap();
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-m", "init"]);
        fs::write(
            repo.join(".git/config.json"),
            r#"{ "*.ts": "sh .git/fix" }"#,
        )
        .unwrap();
        write_executable(
            &repo.join(".git/hooks/pre-commit"),
            &format!("#!/bin/sh\nexec \"{bin}\" {flags} --config .git/config.json\n"),
        );
        fs::write(
            repo.join(".git/fix"),
            format!("for f; do echo fixed >> \"$f\"; done\n{adds}"),
        )
        .unwrap();

        fs::write(repo.join("b.ts"), "next commit\n").unwrap();
        run_git(&repo, &["add", "b.ts"]);
        fs::write(repo.join("b.ts"), "private\n").unwrap();
        fs::write(repo.join("a.ts"), "changed\n").unwrap();
        run_git(&repo, &["commit", "-m", "only a", "--", "a.ts"]);

        let show = |spec: &str| run_git(&repo, &["show", spec]);
        assert_eq!(show("HEAD:a.ts"), "changed\nfixed\n", "{flags} {adds}");
        assert_eq!(show("HEAD:b.ts"), "b\n", "{flags} {adds}");
        assert_eq!(show(":b.ts"), "next commit\n", "{flags} {adds}");
        let _ = fs::remove_dir_all(&repo);
    }
}

#[test]
fn commit_only_keeps_changes_to_hidden_files_that_are_not_part_of_the_commit() {
    let repo = temp_repo("commit-only-hidden");
    let bin = env!("CARGO_BIN_EXE_staged").replace('\\', "/");
    fs::write(
        repo.join(".stagedrc.json"),
        r#"{ "*.ts": "sh -c 'sed s/one/TASK/ b.md > .git/t && cat .git/t > b.md'" }"#,
    )
    .unwrap();
    fs::write(repo.join("a.ts"), "init\n").unwrap();
    fs::write(repo.join("b.md"), "one\n2\n3\n4\n5\n").unwrap();
    run_git(&repo, &["add", ".stagedrc.json", "a.ts", "b.md"]);
    run_git(&repo, &["commit", "-m", "init"]);
    write_executable(
        &repo.join(".git/hooks/pre-commit"),
        &format!("#!/bin/sh\nexec \"{bin}\" --hide-unstaged\n"),
    );

    fs::write(repo.join("a.ts"), "changed\n").unwrap();
    fs::write(repo.join("b.md"), "one\n2\n3\n4\nunstaged\n").unwrap();
    run_git(&repo, &["commit", "-m", "only a", "a.ts"]);

    assert_eq!(run_git(&repo, &["show", "HEAD:a.ts"]), "changed\n");
    assert_eq!(run_git(&repo, &["show", ":b.md"]), "one\n2\n3\n4\n5\n");
    assert_eq!(
        fs::read_to_string(repo.join("b.md")).unwrap(),
        "TASK\n2\n3\n4\nunstaged\n"
    );
    let _ = fs::remove_dir_all(&repo);
}

/// With `git commit <paths>`, a check can change a file that is not part of the commit.
#[test]
fn check_mode_sees_every_changed_file_in_commit_only() {
    let repo = temp_repo("commit-only-check");
    let bin = env!("CARGO_BIN_EXE_staged").replace('\\', "/");
    let config = r#"{ "c": { "files": "*.ts", "check": "sh -c 'echo changed > b.md'" } }"#;
    fs::write(repo.join("staged.json"), config).unwrap();
    fs::write(repo.join("a.ts"), "init\n").unwrap();
    fs::write(repo.join("b.md"), "init\n").unwrap();
    run_git(&repo, &["add", "staged.json", "a.ts", "b.md"]);
    run_git(&repo, &["commit", "-m", "init"]);
    write_executable(
        &repo.join(".git/hooks/pre-commit"),
        &format!("#!/bin/sh\nexec \"{bin}\" --check\n"),
    );
    fs::write(repo.join("a.ts"), "changed\n").unwrap();
    let out = Command::new("git")
        .current_dir(&repo)
        .args(["commit", "-m", "only a", "a.ts"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(repo.join("b.md")).unwrap(), "init\n");
    let _ = fs::remove_dir_all(&repo);
}

/// lint-staged accepts all of these.
#[test]
fn unusual_lint_staged_configs_work() {
    let bin = env!("CARGO_BIN_EXE_staged");
    let run = |repo: &PathBuf| {
        let out = Command::new(bin).current_dir(repo).output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    for (name, text) in [
        // Rules that are turned off.
        (".lintstagedrc.json", r#"{ "*.md": [] }"#),
        (".lintstagedrc.json", r#"{ "*.md": "" }"#),
        // YAML can start with a brace too.
        (".lintstagedrc", "{ '*.md': 'git --version' }"),
        // Only a directory without staged files has a config.
        ("packages/app/.lintstagedrc.json", r#"{ "*.md": "exit 1" }"#),
        (
            "packages/app/package.json",
            r#"{ "lint-staged": { "*.md": "exit 1" } }"#,
        ),
    ] {
        let repo = temp_repo("unusual-configs");
        let config = repo.join(name);
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, text).unwrap();
        fs::write(repo.join("README.md"), "hi\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        let (success, stderr) = run(&repo);
        assert!(success, "{name}: {text}: {stderr}");
        let _ = fs::remove_dir_all(&repo);
    }

    // These are mistakes.
    for (name, text, message) in [
        (".lintstagedrc.json", "{}", "is empty"),
        (".lintstagedrc", "{ '*.md': 'x' ", "failed to parse"),
        (
            "packages/app/package.json",
            r#"{ "name": "app" }"#,
            "no staged configuration found",
        ),
    ] {
        let repo = temp_repo("wrong-configs");
        let config = repo.join(name);
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, text).unwrap();
        fs::write(repo.join("README.md"), "hi\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        let (success, stderr) = run(&repo);
        assert!(!success && stderr.contains(message), "{name}: {stderr}");
        let _ = fs::remove_dir_all(&repo);
    }
}

/// Covers standalone lint-staged 17 CLI parity: `--all`, `package.yaml`, single-value brace
/// rewriting with warning, empty config rejection, `--quiet` still reporting task error output,
/// and `↓` lines for skipped commands.
#[test]
fn standalone_cli_lint_staged_parity() {
    let bin = env!("CARGO_BIN_EXE_staged");

    // 1. `package.yaml` + single-value brace rewriting (`*.{txt}` -> `*.txt`) + `--all`.
    let repo = temp_repo("cli-parity");
    fs::write(
        repo.join("package.yaml"),
        "name: demo\nlint-staged:\n  '*.{txt}':\n    - sh -c 'for f in \"$@\"; do echo ok >> \"$f\"; done' sh\n",
    )
    .unwrap();
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    // Nothing is staged, so `--all` runs on all tracked files and rewrites `*.{txt}`.
    let out = Command::new(bin)
        .current_dir(&repo)
        .arg("--all")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "staged --all failed:\n{stderr}");
    assert!(
        stderr.contains("Detected incorrect braces"),
        "expected brace warning in stderr: {stderr}"
    );
    assert!(
        stderr.contains("Skipping backup because `--all`"),
        "expected --all backup warning in stderr: {stderr}"
    );
    assert_eq!(run_git(&repo, &["show", ":a.txt"]), "one\nok\n");

    // 2. Empty config `{}` fails cleanly.
    fs::write(repo.join(".stagedrc.json"), "{}\n").unwrap();
    let out = Command::new(bin)
        .current_dir(&repo)
        .args(["--config", ".stagedrc.json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is empty"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_file(repo.join(".stagedrc.json"));

    // 3. `--quiet` suppresses runner chrome but keeps failing task output; normal mode prints
    // `↓ <command>` for skipped commands after a failure.
    fs::write(
        repo.join(".stagedrc.json"),
        r#"{ "*.txt": ["sh -c 'echo LINT_ERR >&2; exit 1' sh", "sh -c 'echo SHOULD_NOT_RUN' sh"] }"#,
    )
    .unwrap();
    fs::write(repo.join("a.txt"), "two\n").unwrap();
    run_git(&repo, &["add", "a.txt"]);

    let quiet_out = Command::new(bin)
        .current_dir(&repo)
        .arg("--quiet")
        .output()
        .unwrap();
    assert!(!quiet_out.status.success());
    let quiet_err = String::from_utf8_lossy(&quiet_out.stderr);
    assert!(
        quiet_err.contains("LINT_ERR"),
        "--quiet must still print failing task stderr: {quiet_err}"
    );
    assert!(
        !quiet_err.contains("▶"),
        "--quiet must suppress runner progress lines: {quiet_err}"
    );

    let loud_out = Command::new(bin).current_dir(&repo).output().unwrap();
    assert!(!loud_out.status.success());
    let loud_err = String::from_utf8_lossy(&loud_out.stderr);
    assert!(
        loud_err.contains("↓ sh -c 'echo SHOULD_NOT_RUN' sh"),
        "expected skipped command line in stderr: {loud_err}"
    );

    let _ = fs::remove_dir_all(&repo);
}

/// Standalone `staged` evaluates `.lintstagedrc.mjs` / `lint-staged.config.mjs` on demand via
/// Node.js (supporting command functions, nested parallel arrays, and `{ title, task }` objects)
/// while keeping zero Node overhead for JSON/YAML/TOML configs.
#[test]
fn js_config_functions_and_task_objects_work_standalone() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let repo = temp_repo("js-config");
    let bin = env!("CARGO_BIN_EXE_staged");

    fs::write(
        repo.join("lint-staged.config.mjs"),
        r#"
import fs from 'node:fs';

export default {
  '*.txt': (files) => files.map((f) => `sh -c 'sed "s/line1-staged/line1-FIXED/" "${f}" > "${f}.tmp" && mv "${f}.tmp" "${f}"'`),
  '*.md': {
    title: 'inline md task',
    async task(files, { log }) {
      log('processed %d md file(s)', files.length);
      for (const f of files) {
        fs.appendFileSync(f, 'js-task-edited\n');
      }
    },
  },
};
"#,
    )
    .unwrap();

    fs::write(repo.join("a.txt"), "line1\nline2\nline3\nline4\nline5\n").unwrap();
    fs::write(repo.join("doc.md"), "# title\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    fs::write(
        repo.join("a.txt"),
        "line1-staged\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    fs::write(repo.join("doc.md"), "# updated\n").unwrap();
    run_git(&repo, &["add", "a.txt", "doc.md"]);
    fs::write(
        repo.join("a.txt"),
        "line1-staged\nline2\nline3\nline4\nline5-unstaged\n",
    )
    .unwrap();

    let out = Command::new(bin)
        .current_dir(&repo)
        .arg("--verbose")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "staged js config failed:\n{stderr}");
    assert!(
        stderr.contains("processed 1 md file(s)"),
        "expected task object log output in stderr: {stderr}"
    );
    assert_eq!(
        run_git(&repo, &["show", ":a.txt"]),
        "line1-FIXED\nline2\nline3\nline4\nline5\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "line1-FIXED\nline2\nline3\nline4\nline5-unstaged\n"
    );
    assert_eq!(
        run_git(&repo, &["show", ":doc.md"]),
        "# updated\njs-task-edited\n"
    );

    let _ = fs::remove_dir_all(&repo);
}

/// Regression tests for review findings in `staged-cli` (P1 #1, P1 #3, P2 #4, P2 #5, P2 #9, P2 #10):
/// - `console.log` and >128 KiB `console.error` in JS configs neither corrupt protocol nor deadlock;
/// - CJS `__esModule` interop and `export default null` validation;
/// - `--config subdir/cfg.mjs --relative` runs in `options.cwd`;
/// - monorepo `packages/app/lint-staged.config.mjs` + `--relative` + `{ title, task }` matches cwd;
/// - dynamic JS command functions run with unstaged hunks hidden (`is_pure() == false`);
/// - invalid `lint-staged` field in valid `package.json` surfaces a parse error;
/// - `--no-color` clears inherited `FORCE_COLOR=1`.
#[test]
fn review_regressions_js_worker_cwd_cjs_package_manifest_and_color() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_staged");

    // A. `console.log` + >128 KiB `console.error` + `--config configs/cfg.mjs --relative` +
    // hidden unstaged hunks during dynamic JS function resolution.
    let repo = temp_repo("js-hardening");
    fs::create_dir_all(repo.join("configs")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("configs/cfg.mjs"),
        r#"
import fs from 'node:fs';
console.log('top-level stdout noise should not break protocol');
console.error('E'.repeat(140 * 1024));
export default {
  '*.txt': (files) => {
    console.log('fn stdout noise:', files.join(','));
    for (const f of files) {
      if (fs.readFileSync(f, 'utf8').includes('unstaged-secret')) {
        throw new Error('dynamic function saw unhidden unstaged edit');
      }
    }
    return files.map((f) => `sh -c 'sed "s/v1-staged/v1-FIXED/" "${f}" > "${f}.tmp" && mv "${f}.tmp" "${f}"'`);
  },
  '*.md': {
    title: 'relative-md-task',
    task(files) {
      console.log('task stdout noise');
      console.error('T'.repeat(140 * 1024));
      for (const f of files) {
        // Must resolve relative to repo root (`options.cwd`), NOT `configs/`.
        fs.appendFileSync(f, 'task-ok\n');
      }
    },
  },
};
"#,
    )
    .unwrap();
    fs::write(repo.join("src/a.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
    fs::write(repo.join("src/doc.md"), "md\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    fs::write(repo.join("src/a.txt"), "v1-staged\nl2\nl3\nl4\nl5\n").unwrap();
    fs::write(repo.join("src/doc.md"), "md-v2\n").unwrap();
    run_git(&repo, &["add", "src/a.txt", "src/doc.md"]);
    fs::write(
        repo.join("src/a.txt"),
        "v1-staged\nl2\nl3\nl4\nunstaged-secret\n",
    )
    .unwrap();

    let out = Command::new(bin)
        .current_dir(&repo)
        .args(["--config", "configs/cfg.mjs", "--relative"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "explicit js config failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        run_git(&repo, &["show", ":src/a.txt"]),
        "v1-FIXED\nl2\nl3\nl4\nl5\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/a.txt")).unwrap(),
        "v1-FIXED\nl2\nl3\nl4\nunstaged-secret\n"
    );
    assert_eq!(run_git(&repo, &["show", ":src/doc.md"]), "md-v2\ntask-ok\n");

    // B. Monorepo `packages/app/lint-staged.config.cjs` with CJS `__esModule` + `{ title, task }` +
    // `--relative` invoked from repo root.
    let mono = temp_repo("js-mono-cjs");
    fs::create_dir_all(mono.join("packages/app/src")).unwrap();
    fs::write(
        mono.join("packages/app/lint-staged.config.cjs"),
        r"
const fs = require('node:fs');
Object.defineProperty(exports, '__esModule', { value: true });
exports.default = {
  '*.txt': {
    title: 'mono-task',
    task(files) {
      for (const f of files) {
        // Worker runs in packages/app, so `f` must be `src/x.txt`, not `packages/app/src/x.txt`.
        fs.appendFileSync(f, 'cjs-ok\n');
      }
    },
  },
};
",
    )
    .unwrap();
    fs::write(mono.join("packages/app/src/x.txt"), "start\n").unwrap();
    run_git(&mono, &["add", "-A"]);

    let out = Command::new(bin)
        .current_dir(&mono)
        .arg("--relative")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "mono cjs config failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        run_git(&mono, &["show", ":packages/app/src/x.txt"]),
        "start\ncjs-ok\n"
    );

    // C. Valid `package.json` with invalid `lint-staged` value surfaces a parse error (not NotFound),
    // and `--no-color` clears inherited `FORCE_COLOR=1`.
    let bad_pkg = temp_repo("bad-pkg-field");
    fs::write(
        bad_pkg.join("package.json"),
        r#"{ "name": "x", "lint-staged": { "*.ts": 123 } }"#,
    )
    .unwrap();
    fs::write(bad_pkg.join("a.ts"), "a\n").unwrap();
    run_git(&bad_pkg, &["add", "-A"]);
    let out = Command::new(bin).current_dir(&bad_pkg).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("failed to parse config"),
        "expected parse error, got: {err}"
    );

    // `--no-color` overrides inherited `FORCE_COLOR=1`.
    fs::write(
        bad_pkg.join(".stagedrc.json"),
        r#"{ "*.ts": "sh -c 'printf \"%s|%s\" \"$FORCE_COLOR\" \"$NO_COLOR\" > color.out' sh" }"#,
    )
    .unwrap();
    let out = Command::new(bin)
        .current_dir(&bad_pkg)
        .env("FORCE_COLOR", "1")
        .arg("--no-color")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        fs::read_to_string(bad_pkg.join("color.out")).unwrap(),
        "|true"
    );

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&mono);
    let _ = fs::remove_dir_all(&bad_pkg);
}

#[test]
fn monorepo_subpackage_js_config_hides_unstaged_before_resolve() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_staged");
    let repo = temp_repo("mono-subpkg-impure");
    fs::create_dir_all(repo.join("packages/app/src")).unwrap();
    // Static root config must NOT trick `is_pure_for` into skipping backup/hide for sub-package JS.
    fs::write(repo.join(".stagedrc.json"), r#"{ "*.md": "true" }"#).unwrap();
    fs::write(
        repo.join("packages/app/lint-staged.config.mjs"),
        r"
import fs from 'node:fs';
export default {
  '*.txt': (files) => {
    const content = fs.readFileSync(files[0], 'utf8');
    if (content.includes('UNSTAGED_SECRET')) {
      throw new Error('sub-package JS function ran before unstaged hunks were hidden!');
    }
    return [];
  },
};
",
    )
    .unwrap();
    fs::write(
        repo.join("packages/app/src/x.txt"),
        "line1\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    // Stage one edit, leave a separate unstaged edit in the same file.
    fs::write(
        repo.join("packages/app/src/x.txt"),
        "STAGED\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    run_git(&repo, &["add", "packages/app/src/x.txt"]);
    fs::write(
        repo.join("packages/app/src/x.txt"),
        "STAGED\nline2\nline3\nline4\nUNSTAGED_SECRET\n",
    )
    .unwrap();

    // Invoked from repo root: sub-package JS function must see hidden file, then restore unstaged.
    let out = Command::new(bin).current_dir(&repo).output().unwrap();
    assert!(
        out.status.success(),
        "expected sub-package JS config to run after hiding unstaged:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.join("packages/app/src/x.txt")).unwrap(),
        "STAGED\nline2\nline3\nline4\nUNSTAGED_SECRET\n"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn cli_hide_all_suppresses_no_hide_partially_staged_warning() {
    let bin = env!("CARGO_BIN_EXE_staged");
    let repo = temp_repo("hide-all-stderr");

    fs::write(repo.join(".stagedrc.json"), r#"{"*.txt": "git --version"}"#).unwrap();
    fs::write(repo.join("a.txt"), "base\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    fs::write(repo.join("a.txt"), "staged\n").unwrap();
    run_git(&repo, &["add", "a.txt"]);
    fs::write(repo.join("draft.txt"), "untracked\n").unwrap();

    // 1. `--hide-all` must NOT warn that `--no-hide-partially-staged` was used.
    let out_hide_all = Command::new(bin)
        .current_dir(&repo)
        .arg("--hide-all")
        .output()
        .unwrap();
    assert!(out_hide_all.status.success());
    let stderr_hide_all = String::from_utf8_lossy(&out_hide_all.stderr);
    assert!(
        !stderr_hide_all.contains("--no-hide-partially-staged"),
        "unexpected warning on --hide-all:\n{stderr_hide_all}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("draft.txt")).unwrap(),
        "untracked\n"
    );

    // 2. `--no-hide-partially-staged --hide-all` also suppresses the warning because `--hide-all`
    //    supersedes partial hiding.
    let out_both = Command::new(bin)
        .current_dir(&repo)
        .args(["--no-hide-partially-staged", "--hide-all"])
        .output()
        .unwrap();
    assert!(out_both.status.success());
    let stderr_both = String::from_utf8_lossy(&out_both.stderr);
    assert!(
        !stderr_both.contains("--no-hide-partially-staged"),
        "unexpected warning when --hide-all supersedes --no-hide-partially-staged:\n{stderr_both}"
    );

    // 3. Explicit `--no-hide-partially-staged` alone DOES emit the warning.
    let out_no_hide = Command::new(bin)
        .current_dir(&repo)
        .arg("--no-hide-partially-staged")
        .output()
        .unwrap();
    assert!(out_no_hide.status.success());
    let stderr_no_hide = String::from_utf8_lossy(&out_no_hide.stderr);
    assert!(
        stderr_no_hide.contains("--no-hide-partially-staged"),
        "expected warning when --no-hide-partially-staged is passed alone:\n{stderr_no_hide}"
    );

    let _ = fs::remove_dir_all(&repo);
}

/// A repository with `a.ts` and `b.md` committed, and a shell script that logs how it was called.
fn named_rules_repo(label: &str) -> std::path::PathBuf {
    let repo = temp_repo(label);
    fs::write(repo.join("a.ts"), "base\n").unwrap();
    fs::write(repo.join("b.md"), "base\n").unwrap();
    fs::write(repo.join(".gitignore"), "log\n.env\n").unwrap();
    // Logs its first argument and how many files follow. `fix` replaces `raw` in them, and
    // `check` fails when it finds it.
    write_executable(
        &repo.join("tool.sh"),
        r#"#!/bin/sh
mode=$1; shift
echo "$mode $#" >> log
for f in "$@"; do
  case $mode in
    fix*) sed 's/raw/fixed/' "$f" > "$f.new" && mv "$f.new" "$f" ;;
    check*) if grep -q raw "$f"; then echo "raw in $f"; exit 1; fi ;;
  esac
done
"#,
    );
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);
    repo
}

fn run_staged(repo: &std::path::Path, args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code(), stderr)
}

/// Lines that the tool logged since the last call.
fn take_log(repo: &std::path::Path) -> Vec<String> {
    let log = fs::read_to_string(repo.join("log")).unwrap_or_default();
    let _ = fs::remove_file(repo.join("log"));
    let mut lines: Vec<String> = log.lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

/// The same rules in a static config, and in a JavaScript config where one is a function.
#[test]
fn named_rules_fix_check_and_remember() {
    let configs = [
        (
            "staged.toml",
            r#"
[types]
files = "*.ts"
check = "sh tool.sh types"
passFiles = false
inputs = ["*.ts", ".env"]

[format]
files = ["*", "!tool.sh", "!staged*"]
fix = "sh tool.sh fix"
check = "sh tool.sh check"
"#,
        ),
        (
            "staged.config.mjs",
            r"
export default {
    types: {
        files: '*.ts',
        check: 'sh tool.sh types',
        passFiles: false,
        inputs: ['*.ts', '.env'],
    },
    format: {
        files: ['*', '!tool.sh', '!staged*'],
        fix: (files) => `sh tool.sh fix ${files.join(' ')}`,
        check: 'sh tool.sh check',
    },
};
",
        ),
    ];
    for (name, config) in configs {
        let repo = named_rules_repo("named");
        fs::write(repo.join(name), config).unwrap();
        fs::write(repo.join(".env"), "A=0\n").unwrap();
        fs::write(repo.join("a.ts"), "raw\n").unwrap();
        fs::write(repo.join("b.md"), "raw\n").unwrap();
        run_git(&repo, &["add", "a.ts", "b.md"]);

        // `--check` finds the problem and changes nothing.
        let (code, stderr) = run_staged(&repo, &["--check"]);
        assert_eq!(code, Some(1), "{name}: {stderr}");
        assert!(stderr.contains("format failed"), "{name}: {stderr}");
        assert!(take_log(&repo).contains(&"check 2".to_owned()), "{name}");
        assert_eq!(run_git(&repo, &["show", ":a.ts"]), "raw\n", "{name}");

        // On commit, the fixer runs, and the check sees its result.
        let (code, stderr) = run_staged(&repo, &[]);
        assert_eq!(code, Some(0), "{name}: {stderr}");
        assert_eq!(take_log(&repo), ["fix 2", "types 0"], "{name}");
        assert_eq!(run_git(&repo, &["show", ":a.ts"]), "fixed\n", "{name}");

        // Only `--check` notices a check that changes files, so the pass above does not count for it.
        run_staged(&repo, &["--check"]);
        assert_eq!(take_log(&repo), ["check 2", "types 0"], "{name}");
        // `types` is remembered. `format` declares no inputs.
        let (code, stderr) = run_staged(&repo, &["--check"]);
        assert_eq!(code, Some(0), "{name}: {stderr}");
        assert!(
            stderr.contains("types (1 file(s), already passed)"),
            "{name}: {stderr}"
        );
        assert_eq!(take_log(&repo), ["check 2"], "{name}");
        // An input counts although Git ignores it.
        fs::write(repo.join(".env"), "A=1\n").unwrap();
        run_staged(&repo, &["--check"]);
        assert_eq!(take_log(&repo), ["check 2", "types 0"], "{name}");
        run_staged(&repo, &["--check", "--no-cache"]);
        assert_eq!(take_log(&repo), ["check 2", "types 0"], "{name}");
        run_staged(&repo, &["--check", "--all"]);
        assert_eq!(take_log(&repo), ["check 3"], "{name}");
        let _ = fs::remove_dir_all(&repo);
    }
}

/// A rule without `check` runs its fixer, which must not change anything, and is undone.
#[test]
fn check_mode_fails_when_a_fixer_changes_something() {
    let repo = named_rules_repo("check-fixer");
    let config = r#"{ "format": { "files": "*.ts", "fix": "sh tool.sh fix" } }"#;
    fs::write(repo.join("staged.json"), config).unwrap();
    fs::write(repo.join("a.ts"), "raw\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);
    let (code, stderr) = run_staged(&repo, &["--check"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("staged: these files need fixing: a.ts"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(repo.join("a.ts")).unwrap(), "raw\n");
    assert_eq!(run_git(&repo, &["show", ":a.ts"]), "raw\n");

    // `--fail-on-changes` alone keeps the change for review. `--check` still undoes it.
    assert_eq!(
        run_staged(&repo, &["--check", "--fail-on-changes"]).0,
        Some(1)
    );
    assert_eq!(fs::read_to_string(repo.join("a.ts")).unwrap(), "raw\n");

    assert_eq!(run_staged(&repo, &[]).0, Some(0));
    assert_eq!(run_staged(&repo, &["--check"]).0, Some(0));
    let _ = fs::remove_dir_all(&repo);
}

/// lint-staged rules and named rules can share a file, so a config can be converted step by step.
#[test]
fn lint_staged_rules_and_named_rules_mix() {
    let repo = named_rules_repo("mixed");
    let config = r#"{
        "*.md": "sh tool.sh fix",
        "types": { "files": "*.ts", "check": "sh tool.sh check" }
    }"#;
    fs::write(repo.join(".lintstagedrc.json"), config).unwrap();
    fs::write(repo.join("a.ts"), "good\n").unwrap();
    fs::write(repo.join("b.md"), "raw\n").unwrap();
    run_git(&repo, &["add", "a.ts", "b.md"]);
    let (code, stderr) = run_staged(&repo, &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(take_log(&repo), ["check 1", "fix 1"]);
    assert_eq!(run_git(&repo, &["show", ":b.md"]), "fixed\n");
    let _ = fs::remove_dir_all(&repo);
}

/// The JavaScript loader and the static one agree on what a rule is.
#[test]
fn both_loaders_treat_a_named_rule_alike() {
    // Each rule, whether it is valid, and what the tool logs for a normal run and with `--check`.
    let cases = [
        (
            r#"{ "files": "*.ts", "fix": "", "check": "sh tool.sh check" }"#,
            true,
            "check 1",
            "check 1",
        ),
        (
            r#"{ "files": "*.ts", "fix": [], "check": "sh tool.sh check" }"#,
            true,
            "check 1",
            "check 1",
        ),
        (
            r#"{ "files": "*.ts", "fix": "sh tool.sh fix", "check": null }"#,
            true,
            "fix 1",
            "fix 1",
        ),
        (
            r#"{ "files": "*.ts", "fix": "sh tool.sh fix", "inputs": [] }"#,
            true,
            "fix 1",
            "fix 1",
        ),
        (
            r#"{ "files": "*.ts", "fix": ["sh tool.sh fix", ["sh tool.sh a"]], "passFiles": false }"#,
            true,
            "a 0,fix 0",
            "a 0,fix 0",
        ),
        (
            r#"{ "files": "*.ts", "fix": "sh tool.sh fix", "inputs": "*.ts" }"#,
            false,
            "",
            "",
        ),
        (
            r#"{ "files": "*.ts", "check": "sh tool.sh check", "inputs": "/src" }"#,
            false,
            "",
            "",
        ),
        (
            r#"{ "files": "*.ts", "fix": [null], "check": "sh tool.sh check" }"#,
            false,
            "",
            "",
        ),
        (r#"{ "files": "*.ts", "fix": "" }"#, false, "", ""),
        (r#"{ "files": "*.ts", "fix": [[]] }"#, false, "", ""),
        (
            r#"{ "files": "*.ts", "fix": "sh tool.sh fix", "check": [[[]]] }"#,
            false,
            "",
            "",
        ),
        (
            r#"{ "files": "*.ts", "fix": "sh tool.sh fix", "check": 123 }"#,
            false,
            "",
            "",
        ),
    ];
    let repo = named_rules_repo("alike");
    fs::write(repo.join("a.ts"), "good\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);
    for (rule, valid, normal, check) in cases {
        for (name, text) in [
            ("staged.json", format!(r#"{{ "rule": {rule} }}"#)),
            // This one is only data, and the next one is a program.
            (
                "staged.config.mjs",
                format!("export default {{ rule: {rule} }};"),
            ),
            (
                "staged.config.mjs",
                format!("const rule = {rule};\nexport default {{ rule }};"),
            ),
        ] {
            fs::write(repo.join(name), text).unwrap();
            for (args, expected) in [(&[][..], normal), (&["--check"][..], check)] {
                let (code, stderr) = run_staged(&repo, args);
                assert_eq!(code, Some(i32::from(!valid)), "{name} {rule}: {stderr}");
                assert_eq!(
                    take_log(&repo).join(","),
                    expected,
                    "{name} {args:?} {rule}"
                );
            }
            fs::remove_file(repo.join(name)).unwrap();
        }
    }
    // Only JavaScript has functions. `passFiles` applies to the other commands of the list.
    let text = "export default { rule: { files: '*.ts', passFiles: false, \
                check: [() => 'sh tool.sh a', 'sh tool.sh b'] } };";
    fs::write(repo.join("staged.config.mjs"), text).unwrap();
    assert_eq!(run_staged(&repo, &[]).0, Some(0));
    assert_eq!(take_log(&repo), ["a 0", "b 0"]);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn mistakes_in_a_javascript_rule_are_explained() {
    let repo = named_rules_repo("js-mistakes");
    fs::write(repo.join("a.ts"), "good\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);
    // Every JS mistake produces the exact same Rust-validated message whether parsed statically
    // (`js_text`) or via the Node.js bridge.
    for (rule, message) in [
        (
            "{ files: '*.ts' }",
            "rule `lint` needs a `fix` or a `check` command",
        ),
        (
            "{ files: [], fix: 'x' }",
            "`files` in rule `lint` must be a glob or a list of globs",
        ),
        (
            "{ files: true, fix: 'x' }",
            "`files` in rule `lint` must be a glob or a list of globs",
        ),
        (
            "{ files: '*', fix: 'x', input: 'a' }",
            "unknown option `input` in rule `lint`",
        ),
        ("['a', ['b', ['c']]]", "invalid value for pattern 'lint'"),
        (
            "{ fix: 'x' }",
            "must be a rule with `files`, or a function task",
        ),
        ("null", "invalid value for pattern 'lint'"),
        (
            "{ files: '*.ts', fix: 3 }",
            "`fix` in rule `lint` must be a command",
        ),
        (
            "{ files: '*', title: 'x', task() {} }",
            "rule `lint` has `files`, so its `task` belongs in `fix` or `check`",
        ),
        (
            "{ files: ['*.ts', , '*.md'], fix: 'x' }",
            "`files` in rule `lint` must be a glob or a list of globs",
        ),
    ] {
        for text in [
            format!("const lint = {rule};\nexport default {{ lint }};\n"),
            format!("export default {{\n  lint: {rule},\n}};\n"),
        ] {
            fs::write(repo.join("staged.config.mjs"), &text).unwrap();
            let (code, stderr) = run_staged(&repo, &[]);
            assert_eq!(code, Some(1), "{text}: {stderr}");
            assert!(stderr.contains(message), "{text}: {stderr}");
            assert!(!stderr.contains("line 1"), "{text}: {stderr}");
        }
    }
    fs::remove_file(repo.join("staged.config.mjs")).unwrap();

    // Without a name, `files` and `check` would be the globs of two lint-staged rules.
    for (name, text) in [
        ("staged.toml", "files = '*.ts'\ncheck = 'false'\n"),
        ("staged.json", r#"{ "files": "*.ts", "fix": "false" }"#),
        ("staged.json", r#"{ "files": "*.ts", "task": "false" }"#),
        (
            "staged.config.mjs",
            "export default { files: '*.ts', check: 'false' };",
        ),
        (
            "staged.config.mjs",
            "export default { files: ['*.ts'], title: 'x', task() { throw 'x'; } };",
        ),
        (
            "staged.config.mjs",
            "export default Object.assign(Object.create({ fix: 'false' }), { files: '*.ts' });",
        ),
    ] {
        fs::write(repo.join(name), text).unwrap();
        let (code, stderr) = run_staged(&repo, &[]);
        assert_eq!(code, Some(1), "{name}: {stderr}");
        assert!(
            stderr.contains("a rule with `files` needs a name"),
            "{name}: {stderr}"
        );
        fs::remove_file(repo.join(name)).unwrap();
    }
    // Also in a rule that is turned off.
    for (name, text) in [
        ("staged.json", r#"{ "*.{ts}": [] }"#),
        (
            "staged.config.mjs",
            "export default { '*.{ts}': [].concat() };",
        ),
    ] {
        fs::write(repo.join(name), text).unwrap();
        let (_, stderr) = run_staged(&repo, &[]);
        assert!(stderr.contains("incorrect braces"), "{name}: {stderr}");
        fs::remove_file(repo.join(name)).unwrap();
    }
    // The options are also valid names.
    let rules = "{ \"files\": { \"files\": \"*.ts\", \"check\": \"true\" }, \
                 \"check\": { \"files\": \"*.ts\", \"check\": \"true\" } }";
    for (name, text) in [
        ("staged.json", rules.to_owned()),
        ("staged.config.mjs", format!("export default {rules};")),
    ] {
        fs::write(repo.join(name), text).unwrap();
        let (code, stderr) = run_staged(&repo, &[]);
        assert_eq!(code, Some(0), "{name}: {stderr}");
        fs::remove_file(repo.join(name)).unwrap();
    }

    // JavaScript whitespace (literal U+FEFF for static `js_text`, escaped `\uFEFF` for Node)
    // counts as blank when choosing between `fix` and `check`, whereas non-JS whitespace
    // (`\u0085`) does not; sparse command arrays never break transport.
    for text in [
        "export default { lint: { files: '*.ts', fix: '\u{feff}', check: 'sh tool.sh bom-static' } };",
        "export default { lint: { files: '*.ts', fix: '\\uFEFF', check: 'sh tool.sh bom-node' } };",
        "export default { lint: { files: '*.ts', fix: Array(1), check: 'sh tool.sh sparse-empty' } };",
        "export default { lint: { files: '*.ts', fix: 'sh tool.sh sparse-fix', check: ['sh tool.sh sparse-chk', , 'sh tool.sh sparse-chk2'] } };",
    ] {
        fs::write(repo.join("staged.config.mjs"), text).unwrap();
        let (code, stderr) = run_staged(&repo, &[]);
        assert_eq!(code, Some(0), "{text}: {stderr}");
        assert!(
            !take_log(&repo).is_empty(),
            "expected rule to execute: {text}"
        );
        if text.contains("sparse-chk") {
            let (code, stderr) = run_staged(&repo, &["--check"]);
            assert_eq!(code, Some(0), "--check {text}: {stderr}");
            let log = take_log(&repo);
            assert_eq!(log.len(), 2, "--check sparse array log: {log:?}");
        }
        fs::remove_file(repo.join("staged.config.mjs")).unwrap();
    }
    // U+0085 (NEL) is NOT JavaScript whitespace, so it is treated as a command name (not blank),
    // never silently skipped to `check`.
    fs::write(
        repo.join("staged.config.mjs"),
        "export default { lint: { files: '*.ts', fix: '\\u0085', check: 'sh tool.sh nel' } };",
    )
    .unwrap();
    let (code, _) = run_staged(&repo, &[]);
    assert_eq!(
        code,
        Some(1),
        "U+0085 fix must fail to spawn rather than skip to check"
    );
    assert_eq!(take_log(&repo), Vec::<String>::new());
    fs::remove_file(repo.join("staged.config.mjs")).unwrap();

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn schema_json_is_valid_and_matches_cli_parser_cases() {
    use std::io::Write;
    use std::process::Stdio;

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let schema_path = manifest_dir.join("../../schema.json");
    let raw = fs::read_to_string(&schema_path).expect("schema.json exists at repo root");
    let schema: serde_json::Value = serde_json::from_str(&raw).expect("schema.json is valid JSON");

    assert_eq!(
        schema["$schema"].as_str(),
        Some("https://json-schema.org/draft/2020-12/schema")
    );
    let props = schema["$defs"]["namedRule"]["properties"]
        .as_object()
        .expect("namedRule properties");
    for key in ["files", "fix", "check", "passFiles", "inputs"] {
        assert!(props.contains_key(key), "schema missing namedRule.{key}");
    }
    assert!(
        schema["properties"]
            .as_object()
            .unwrap()
            .contains_key("$schema"),
        "schema should allow $schema key"
    );
    // Schema enforces non-empty rules beyond `$schema`, rejects unnamed `{files, fix|check|task}`,
    // requires usable non-whitespace commands for named rules, allows `inputs: []`, and requires a
    // usable `check` when `inputs` is non-empty.
    assert!(schema["anyOf"].is_array());
    assert!(schema["not"].is_object());
    assert!(schema["$defs"]["usableCommandList"].is_object());
    assert!(schema["$defs"]["namedRule"]["if"].is_object());
    assert!(schema["$defs"]["namedRule"]["then"].is_object());

    let repo = temp_repo("schema-cli-parity");
    fs::write(repo.join("a.ts"), "ok\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);

    let parse_with_cli = |json: &str| -> (Option<i32>, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_staged"))
            .current_dir(&repo)
            .args(["--config", "-", "--dry-run"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{json}\n").as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let valid_cases = [
        r#"{"*.js":[]}"#,
        r#"{"$schema":"https://example.net/s.json","*.ts":"echo ok"}"#,
        r#"{"lint":{"files":"*","check":"lint","inputs":[]}}"#,
        r#"{"lint":{"files":"*","fix":[],"check":"lint"}}"#,
        r#"{"lint":{"files":"*","fix":"fmt","inputs":[]}}"#,
        r#"{"lint":{"files":"*","fix":null,"check":"lint","inputs":null}}"#,
        r#"{"lint":{"files":"*","fix":"fmt","check":null}}"#,
        r#"{"lint":{"files":"*","check":[["","lint"]]}}"#,
        r#"{"lint":{"files":"*","check":"lint","inputs":["*","!(a|b)"," !","!\uFEFF","!!(a|b)"]}}"#,
        r#"{"files":{"files":"*.ts","fix":"fmt"},"fix":{"files":"*.rs","fix":"rustfmt"}}"#,
        r#"{"./$id.tsx":"echo ok","[$]route.tsx":"echo ok"}"#,
    ];
    let invalid_cases = [
        r#"{"$schema":"https://example.net/s.json"}"#,
        r#"{"$extends":"./base.json","*.ts":"echo ok"}"#,
        r#"{"$options":{"concurrency":4},"*.ts":"echo ok"}"#,
        r#"{"files":"*.ts","fix":"fmt"}"#,
        r#"{"lint":{"files":"*","fix":"fmt","inputs":["*"]}}"#,
        r#"{"lint":{"files":"*","fix":null,"check":null}}"#,
        r#"{"lint":{"files":"*","fix":"fmt","check":null,"inputs":["*"]}}"#,
        r#"{"lint":{"files":"*","fix":null,"check":"lint","inputs":"/src"}}"#,
        r#"{"lint":{"files":"*","fix":null,"check":"lint","inputs":"!docs/**"}}"#,
        r#"{"lint":{"files":"*","fix":null,"check":"lint","inputs":["!docs/**"]}}"#,
        r#"{"lint":{"files":"*","fix":null,"check":"lint","inputs":["*","!/src"]}}"#,
        r#"{"lint":{"files":"*","fix":null,"check":"lint","inputs":["*","!!foo"]}}"#,
        r#"{"lint":{"files":"*","check":[[]]}}"#,
        r#"{"lint":{"files":"*","check":[]}}"#,
        r#"{"lint":{"files":"*","check":"   "}}"#,
        r#"{"lint":{"files":"*","fix":"fmt","check":[],"inputs":["*"]}}"#,
        r#"{"lint":{"files":"*","check":"lint","inputs":"   "}}"#,
        r#"{"lint":{"files":"*","check":"lint","inputs":["   "]}}"#,
        r#"{"lint":{"files":"*","check":"lint","inputs":["*","!"]}}"#,
        r#"{"lint":{"files":"*","check":"lint","inputs":["*","!   "]}}"#,
        r#"{"lint":{"files":"*","check":"lint","inputs":["*","!\u0085"]}}"#,
        r#"{"lint":{"files":"*","check":"lint","inputs":["*","\u0085"]}}"#,
    ];

    for valid in valid_cases {
        let (code, err) = parse_with_cli(valid);
        assert_eq!(code, Some(0), "expected CLI to accept {valid}: {err}");
    }

    for invalid in invalid_cases {
        let (code, err) = parse_with_cli(invalid);
        assert_ne!(code, Some(0), "expected CLI to reject {invalid}: {err}");
    }

    // Evaluate `schema.json` directly against every valid/invalid case using ECMA-262 regexes in
    // Node.js (the Draft 2020-12 regex dialect) so schema drift is caught immediately.
    if Command::new("node").arg("--version").output().is_ok() {
        let validator = r"
const fs = require('node:fs');
const root = JSON.parse(fs.readFileSync(process.argv[1], 'utf8'));
const cases = JSON.parse(fs.readFileSync(0, 'utf8'));
const KNOWN = new Set([
  '$schema', '$id', 'title', 'description', 'default', '$defs',
  '$ref', 'type', 'minProperties', 'propertyNames', 'required', 'properties', 'additionalProperties',
  'minItems', 'maxItems', 'items', 'contains', 'minLength', 'pattern',
  'allOf', 'anyOf', 'oneOf', 'not', 'if', 'then', 'else',
]);
function jsonType(v) {
  if (v === null) return 'null';
  if (Array.isArray(v)) return 'array';
  return typeof v;
}
function resolveRef(ref) {
  const m = /^#\/\$defs\/(.+)$/.exec(ref);
  if (!m || !(m[1] in root.$defs)) throw new Error('unknown $ref: ' + ref);
  return root.$defs[m[1]];
}
function validate(schema, v) {
  if (typeof schema === 'boolean') return schema;
  for (const key of Object.keys(schema)) {
    if (!KNOWN.has(key)) throw new Error('unsupported schema keyword: ' + key);
  }
  if ('$ref' in schema && !validate(resolveRef(schema.$ref), v)) return false;
  if ('type' in schema && jsonType(v) !== schema.type) return false;
  if (typeof v === 'string') {
    if ('minLength' in schema && [...v].length < schema.minLength) return false;
    if ('pattern' in schema && !new RegExp(schema.pattern, 'u').test(v)) return false;
  }
  if (Array.isArray(v)) {
    if ('minItems' in schema && v.length < schema.minItems) return false;
    if ('maxItems' in schema && v.length > schema.maxItems) return false;
    if ('items' in schema && !v.every((item) => validate(schema.items, item))) return false;
    if ('contains' in schema && !v.some((item) => validate(schema.contains, item))) return false;
  }
  if (v !== null && typeof v === 'object' && !Array.isArray(v)) {
    const keys = Object.keys(v);
    if ('minProperties' in schema && keys.length < schema.minProperties) return false;
    if ('propertyNames' in schema && !keys.every((k) => validate(schema.propertyNames, k))) return false;
    if ('required' in schema && !schema.required.every((k) => Object.prototype.hasOwnProperty.call(v, k))) return false;
    const props = schema.properties || {};
    for (const [k, sub] of Object.entries(props)) {
      if (Object.prototype.hasOwnProperty.call(v, k) && !validate(sub, v[k])) return false;
    }
    if ('additionalProperties' in schema) {
      for (const k of keys) {
        if (!Object.prototype.hasOwnProperty.call(props, k) && !validate(schema.additionalProperties, v[k])) return false;
      }
    }
  }
  if ('allOf' in schema && !schema.allOf.every((s) => validate(s, v))) return false;
  if ('anyOf' in schema && !schema.anyOf.some((s) => validate(s, v))) return false;
  if ('oneOf' in schema && schema.oneOf.filter((s) => validate(s, v)).length !== 1) return false;
  if ('not' in schema && validate(schema.not, v)) return false;
  if ('if' in schema) {
    if (validate(schema.if, v)) {
      if ('then' in schema && !validate(schema.then, v)) return false;
    } else if ('else' in schema && !validate(schema.else, v)) {
      return false;
    }
  }
  return true;
}
for (const raw of cases.valid) {
  if (!validate(root, JSON.parse(raw))) {
    console.error('schema.json rejected valid case: ' + raw);
    process.exit(1);
  }
}
for (const raw of cases.invalid) {
  if (validate(root, JSON.parse(raw))) {
    console.error('schema.json accepted invalid case: ' + raw);
    process.exit(1);
  }
}
if (validate(root, { '': 'echo hi' })) {
  console.error('schema.json accepted empty rule key');
  process.exit(1);
}
";
        let payload = serde_json::json!({
            "valid": valid_cases,
            "invalid": invalid_cases,
        });
        let mut child = Command::new("node")
            .args(["-e", validator])
            .arg(&schema_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "schema.json evaluation mismatch:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn dry_run_and_explain_show_plan_and_never_mutate_repo() {
    let repo = named_rules_repo("dry-run");
    fs::write(repo.join("a.ts"), "original\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);
    run_git(&repo, &["commit", "-m", "add a"]);

    // Verify `--all --dry-run` on a clean checkout uses neutral `tracked` wording (not `staged`).
    fs::write(
        repo.join("staged.json"),
        r#"{
            "$schema": "https://raw.githubusercontent.com/afonsojramos/staged-rs/main/schema.json",
            "format": { "files": "*.ts", "fix": "sh tool.sh fmt" },
            "types": { "files": "*.ts", "check": "sh tool.sh tsc", "inputs": ["*.ts"] }
        }"#,
    )
    .unwrap();
    let (code, all_err) = run_staged(&repo, &["--all", "--dry-run"]);
    assert_eq!(code, Some(0), "{all_err}");
    assert!(all_err.contains("tracked file(s)"), "{all_err}");
    assert!(!all_err.contains("staged file(s)"), "{all_err}");

    // Timestamp-only change on a tracked file must NOT cause `--dry-run` to rewrite `.git/index`.
    let index_before = fs::read(repo.join(".git/index")).unwrap();
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
    fs::OpenOptions::new()
        .write(true)
        .open(repo.join("a.ts"))
        .unwrap()
        .set_modified(future)
        .unwrap();
    let (code, _) = run_staged(&repo, &["--dry-run"]);
    assert_eq!(code, Some(0));
    let index_after = fs::read(repo.join(".git/index")).unwrap();
    assert_eq!(
        index_before, index_after,
        "dry-run must not rewrite .git/index metadata"
    );

    fs::write(repo.join("a.ts"), "staged-v2\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);

    // `--dry-run` prints files, DAG dependency (`types` waits for `format`), and commands,
    // without running any tool or creating backup refs.
    let (code, stderr) = run_staged(&repo, &["--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("dry run"), "{stderr}");
    assert!(stderr.contains("format"), "{stderr}");
    assert!(stderr.contains("types"), "{stderr}");
    assert!(stderr.contains("waits for: format"), "{stderr}");
    assert!(stderr.contains("sh tool.sh fmt"), "{stderr}");
    assert!(stderr.contains("sh tool.sh tsc"), "{stderr}");
    assert!(take_log(&repo).is_empty(), "dry-run must not execute tasks");
    let refs = run_git(&repo, &["for-each-ref", "refs/staged-backup/"]);
    assert!(
        refs.trim().is_empty(),
        "dry-run must not create backup refs"
    );

    // `--explain` alias works identically.
    let (code, explain_err) = run_staged(&repo, &["--explain"]);
    assert_eq!(code, Some(0), "{explain_err}");
    assert!(explain_err.contains("waits for: format"), "{explain_err}");

    // Warm `types`, while `format` still runs: `--dry-run` must mark `types` as provisional
    // (`[cached unless inputs change]`), not a definite `[cached]`.
    assert_eq!(run_staged(&repo, &["--check"]).0, Some(0));
    assert!(
        !take_log(&repo).is_empty(),
        "check run should execute tasks"
    );
    let (code, provisional_err) = run_staged(&repo, &["--check", "--dry-run"]);
    assert_eq!(code, Some(0), "{provisional_err}");
    assert!(
        provisional_err.contains("[cached unless inputs change]"),
        "{provisional_err}"
    );
    assert!(
        !provisional_err.contains("[cached]"),
        "provisional hit must not display definite [cached]: {provisional_err}"
    );

    // With only `types` (all-cached fast path), `--dry-run` displays definite `[cached]`.
    fs::write(
        repo.join("staged.json"),
        r#"{ "types": { "files": "*.ts", "check": "sh tool.sh tsc", "inputs": ["*.ts"] } }"#,
    )
    .unwrap();
    let (code, cached_err) = run_staged(&repo, &["--check", "--dry-run"]);
    assert_eq!(code, Some(0), "{cached_err}");
    assert!(cached_err.contains("[cached]"), "{cached_err}");
    assert_eq!(take_log(&repo), Vec::<String>::new());

    // When `a.ts` has an unstaged edit, hiding will change its content, so `--dry-run` shows
    // `[cache checked after hiding]`.
    fs::write(repo.join("a.ts"), "unstaged-v3\n").unwrap();
    let (code, hidden_err) = run_staged(&repo, &["--check", "--dry-run"]);
    assert_eq!(code, Some(0), "{hidden_err}");
    assert!(
        hidden_err.contains("[cache checked after hiding]"),
        "{hidden_err}"
    );
    fs::write(repo.join("a.ts"), "staged-v2\n").unwrap();

    // With 11 matched files, default `--dry-run` summarizes after 10 and `--verbose` prints all.
    for i in 1..=10 {
        let name = format!("f{i:02}.ts");
        fs::write(repo.join(&name), "x\n").unwrap();
        run_git(&repo, &["add", &name]);
    }
    let (code, short_err) = run_staged(&repo, &["--dry-run"]);
    assert_eq!(code, Some(0), "{short_err}");
    assert!(short_err.contains("and 1 more"), "{short_err}");
    let (code, verbose_err) = run_staged(&repo, &["--dry-run", "--verbose"]);
    assert_eq!(code, Some(0), "{verbose_err}");
    assert!(!verbose_err.contains("and 1 more"), "{verbose_err}");
    assert!(verbose_err.contains("f10.ts"), "{verbose_err}");

    // `--all --cache --dry-run` surfaces the notice explaining why rules without `inputs` stay
    // uncached.
    let (code, all_cache_err) = run_staged(&repo, &["--all", "--cache", "--dry-run"]);
    assert_eq!(code, Some(0), "{all_cache_err}");
    assert!(
        all_cache_err.contains("only rules with `inputs` are skipped"),
        "{all_cache_err}"
    );

    // Dynamic JS config functions are never executed during `--dry-run`, and the output names
    // the config file that prevented static planning.
    fs::remove_file(repo.join("staged.json")).unwrap();
    fs::write(
        repo.join("staged.config.mjs"),
        "import fs from 'node:fs'; fs.writeFileSync('pwned.txt', 'bad'); export default { '*.ts': (f) => 'sh tool.sh ' + f.join(' ') };",
    )
    .unwrap();
    let (code, js_err) = run_staged(&repo, &["--dry-run"]);
    assert_eq!(code, Some(0), "{js_err}");
    assert!(js_err.contains("dynamic JS/TS config"), "{js_err}");
    assert!(
        js_err.contains("staged.config.mjs"),
        "dry-run should name the dynamic config file: {js_err}"
    );
    assert!(
        !repo.join("pwned.txt").exists(),
        "dry-run must not execute dynamic JS config code"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn clear_cache_removes_worktree_cache_and_forces_rerun() {
    use std::process::Stdio;

    let repo = named_rules_repo("clear-cache");
    fs::write(repo.join("a.ts"), "ok\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);
    fs::write(
        repo.join("staged.json"),
        r#"{ "check": { "files": "*.ts", "check": "sh tool.sh check", "inputs": ["*.ts"] } }"#,
    )
    .unwrap();

    // First run populates the cache; second run skips.
    assert_eq!(run_staged(&repo, &[]).0, Some(0));
    assert_eq!(take_log(&repo).len(), 1);
    assert_eq!(run_staged(&repo, &[]).0, Some(0));
    assert!(take_log(&repo).is_empty(), "second run should be cached");

    // `--dry-run --clear-cache` and `--explain --clear-cache` are rejected and leave cache intact.
    for flag in ["--dry-run", "--explain"] {
        let (code, err) = run_staged(&repo, &[flag, "--clear-cache"]);
        assert_ne!(code, Some(0), "{flag} + --clear-cache must conflict: {err}");
    }
    assert_eq!(run_staged(&repo, &[]).0, Some(0));
    assert!(
        take_log(&repo).is_empty(),
        "cache must remain populated after rejected --dry-run --clear-cache"
    );

    // `--clear-cache` ignores missing explicit config and does not block on `--config -`.
    let (code, stderr) = run_staged(
        &repo,
        &["--clear-cache", "--config", "/nonexistent/staged.json"],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("cleared worktree cache"), "{stderr}");

    // Clearing with `--config -` and an open, unclosed stdin pipe must exit immediately.
    let mut child = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--clear-cache", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let keep_stdin_open = child.stdin.take();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "--clear-cache --config - blocked waiting on open stdin"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(status.success(), "--clear-cache --config - failed");
    drop(keep_stdin_open);

    // Next run must execute the check again.
    assert_eq!(run_staged(&repo, &[]).0, Some(0));
    assert_eq!(
        take_log(&repo).len(),
        1,
        "check must rerun after --clear-cache"
    );

    // A cache deletion failure (e.g., a directory at the cache path) must return non-zero and
    // must NOT report success.
    let cache_path = repo.join(".git/staged-cache");
    let _ = fs::remove_file(&cache_path);
    fs::create_dir(&cache_path).unwrap();
    let (code, err) = run_staged(&repo, &["--clear-cache"]);
    assert_eq!(code, Some(1), "expected deletion error, got: {err}");
    assert!(
        !err.contains("cleared worktree cache"),
        "failed deletion must not claim success: {err}"
    );
    fs::remove_dir(&cache_path).unwrap();

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn reporter_color_and_buffered_output_behavior() {
    let repo = named_rules_repo("color-buffer");
    fs::write(repo.join("a.ts"), "ok\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);
    // Command titles do not contain the emitted tokens (`OUT_OK` / `ERR_FAIL`).
    fs::write(
        repo.join("staged.json"),
        r#"{
            "ok": { "files": "*.ts", "check": "sh -c 'printf \"%s\\n\" \"OUT\"\"_OK\"'" },
            "bad": { "files": "*.ts", "check": "sh -c 'printf \"%s\\n\" \"ERR\"\"_FAIL\" >&2; exit 1'" }
        }"#,
    )
    .unwrap();

    // `--color` emits ANSI escape sequences; failure and verbose bodies are flushed cleanly once.
    let (code, color_err) = run_staged(&repo, &["--color", "--continue-on-error", "--verbose"]);
    assert_eq!(code, Some(1), "{color_err}");
    assert!(
        color_err.contains("\x1b["),
        "expected ANSI codes: {color_err}"
    );
    assert_eq!(color_err.matches("OUT_OK").count(), 1, "{color_err}");
    assert_eq!(color_err.matches("ERR_FAIL").count(), 1, "{color_err}");

    // `--no-color` emits no ANSI escape sequences.
    let (code, plain_err) = run_staged(&repo, &["--no-color", "--continue-on-error", "--verbose"]);
    assert_eq!(code, Some(1), "{plain_err}");
    assert!(
        !plain_err.contains("\x1b["),
        "unexpected ANSI codes with --no-color: {plain_err}"
    );
    assert_eq!(plain_err.matches("ERR_FAIL").count(), 1, "{plain_err}");

    // `--quiet` suppresses runner chrome AND buffered command headers, printing only failure body.
    // Pass `--continue-on-error` so the passing `ok` task completes cleanly rather than being
    // aborted mid-stdout by `bad` (which would flush a killed command's output).
    let (code, quiet_err) = run_staged(&repo, &["--quiet", "--continue-on-error", "--no-color"]);
    assert_eq!(code, Some(1), "{quiet_err}");
    let quiet_lines: Vec<&str> = quiet_err.lines().collect();
    assert_eq!(
        quiet_lines,
        vec!["ERR_FAIL"],
        "quiet mode must print only diagnostic body without headers: {quiet_err:?}"
    );

    // `--quiet --verbose` on a passing command prints only the body without headers.
    fs::write(
        repo.join("staged.json"),
        r#"{ "ok": { "files": "*.ts", "check": "sh -c 'printf \"%s\\n\" \"OUT\"\"_OK\"'" } }"#,
    )
    .unwrap();
    let (code, qv_err) = run_staged(&repo, &["--quiet", "--verbose", "--no-color"]);
    assert_eq!(code, Some(0), "{qv_err}");
    let qv_lines: Vec<&str> = qv_err.lines().collect();
    assert_eq!(
        qv_lines,
        vec!["OUT_OK"],
        "quiet+verbose must print only task body without headers: {qv_err:?}"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[cfg(unix)]
#[test]
fn stalled_node_version_probe_rolls_back_hidden_edits_on_sigterm() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let repo = temp_repo("stalled-node-probe");
    fs::write(repo.join("a.ts"), "base\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);
    run_git(&repo, &["commit", "-m", "init"]);

    // Partially staged file whose unstaged edit gets hidden before dynamic TS config resolution.
    fs::write(repo.join("a.ts"), "staged\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);
    fs::write(repo.join("a.ts"), "unstaged\n").unwrap();

    fs::write(
        repo.join("staged.config.mts"),
        "export default { '*.ts': (files: string[]) => `echo ${files.length}` };\n",
    )
    .unwrap();

    let fake_bin = repo.join(".fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    let ready_marker = repo.join(".probe-started");
    let fake_node = fake_bin.join("node");
    fs::write(
        &fake_node,
        format!(
            "#!/bin/sh\necho ready > '{}'\nsleep 30\n",
            ready_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_node, fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .env("PATH", path_env)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !ready_marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "fake node --version probe did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // Send SIGTERM to `staged` alone while `node --version` is stalled.
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );

    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < wait_deadline,
            "staged hung after SIGTERM during stalled node --version probe"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(!status.success());
    assert_eq!(
        fs::read_to_string(repo.join("a.ts")).unwrap(),
        "unstaged\n",
        "hidden unstaged edit must be rolled back after SIGTERM during node probe"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[cfg(unix)]
#[test]
fn two_package_mjs_and_mts_loads_sibling_ts_with_strip_types_and_preserves_cwd() {
    use std::os::unix::fs::PermissionsExt;

    // Locate the real `node` binary and verify it supports `--experimental-strip-types`.
    let which = Command::new("sh")
        .args(["-c", "command -v node"])
        .output()
        .unwrap();
    if !which.status.success() {
        return;
    }
    let real_node = String::from_utf8_lossy(&which.stdout).trim().to_owned();
    let supports_strip = Command::new(&real_node)
        .args(["--experimental-strip-types", "-e", ""])
        .status()
        .is_ok_and(|s| s.success());
    if !supports_strip {
        return;
    }

    let repo = temp_repo("two-pkg-mjs-mts");
    fs::create_dir_all(repo.join("pkg-a")).unwrap();
    fs::create_dir_all(repo.join("pkg-b")).unwrap();
    fs::write(repo.join("pkg-a/a.ts"), "export const a = 1;\n").unwrap();
    fs::write(repo.join("pkg-b/b.ts"), "export const b = 2;\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);

    let cwd_log = repo.join("cwd.log");
    fs::write(
        repo.join("pkg-a/lint-staged.config.mjs"),
        format!(
            "export default {{ '*.ts': () => `sh -c 'pwd > \"{}\"'` }};\n",
            cwd_log.display()
        ),
    )
    .unwrap();
    // Sibling package B has a dynamic TypeScript config with a type annotation that fails unless
    // Node starts with `--experimental-strip-types` when Node reports v22.14.0.
    fs::write(
        repo.join("pkg-b/lint-staged.config.mts"),
        "export default { '*.ts': (files: string[]) => `echo ${files.length}` };\n",
    )
    .unwrap();

    // Shim `node` to report v22.14.0 and disable type stripping unless `--experimental-strip-types`
    // is explicitly passed.
    let fake_bin = repo.join(".fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    let shim = fake_bin.join("node");
    let no_strip_flag = if Command::new(&real_node)
        .args(["--no-experimental-strip-types", "-e", ""])
        .status()
        .is_ok_and(|s| s.success())
    {
        "--no-experimental-strip-types"
    } else {
        ""
    };
    fs::write(
        &shim,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               echo \"v22.14.0\"\n\
               exit 0\n\
             fi\n\
             has_strip=0\n\
             for arg in \"$@\"; do\n\
               if [ \"$arg\" = \"--experimental-strip-types\" ]; then has_strip=1; fi\n\
             done\n\
             if [ \"$has_strip\" = \"0\" ] && [ -n \"{no_strip_flag}\" ]; then\n\
               exec \"{real_node}\" {no_strip_flag} \"$@\"\n\
             fi\n\
             exec \"{real_node}\" \"$@\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    // Stage a file ONLY in pkg-a.
    fs::write(repo.join("pkg-a/a.ts"), "export const a = 2;\n").unwrap();
    run_git(&repo, &["add", "pkg-a/a.ts"]);

    let path_env = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .env("PATH", path_env)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "staged failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded_cwd = fs::canonicalize(fs::read_to_string(&cwd_log).unwrap().trim()).unwrap();
    let expected_cwd = fs::canonicalize(repo.join("pkg-a")).unwrap();
    assert_eq!(
        recorded_cwd, expected_cwd,
        "pkg-a command must run in pkg-a when sibling pkg-b has a valid dynamic .mts config"
    );

    let _ = fs::remove_dir_all(&repo);
}

/// Regression test for CLI flag override symmetry (`--no-concurrent --concurrent 2`,
/// `--concurrent 2 --no-concurrent`, `--check --no-check`, `--dry-run --no-dry-run`),
/// `--quiet` warning suppression (broken sibling configs), and `--dry-run` parity for explicit
/// config warnings and `[not cached: ...]` reasons.
#[test]
fn cli_flag_overrides_and_diagnostics_consistency() {
    let repo = named_rules_repo("flag-overrides");
    fs::write(repo.join("a.ts"), "raw\n").unwrap();
    fs::write(repo.join("b.md"), "raw\n").unwrap();
    run_git(&repo, &["add", "a.ts", "b.md"]);

    // 1. `--no-concurrent --concurrent 2` must run two independent tasks concurrently
    //    (verified with a deterministic file handshake barrier, no timing assumptions).
    fs::write(
        repo.join("staged.json"),
        r#"{
            "t1": { "files": "*.ts", "check": "sh -c 'touch .git/t1.ready; i=0; while [ ! -f .git/t2.ready ]; do i=$((i+1)); [ $i -gt 400 ] && exit 9; sleep 0.01; done'" },
            "t2": { "files": "*.md", "check": "sh -c 'touch .git/t2.ready; i=0; while [ ! -f .git/t1.ready ]; do i=$((i+1)); [ $i -gt 400 ] && exit 9; sleep 0.01; done'" }
        }"#,
    )
    .unwrap();
    let (code, stderr) = run_staged(
        &repo,
        &["--no-concurrent", "--concurrent", "2", "--no-cache"],
    );
    assert_eq!(
        code,
        Some(0),
        "--no-concurrent --concurrent 2 must run tasks in parallel: {stderr}"
    );
    let _ = fs::remove_file(repo.join(".git/t1.ready"));
    let _ = fs::remove_file(repo.join(".git/t2.ready"));

    // 2. `--concurrent 2 --no-concurrent` must run serially (no overlap between tasks).
    fs::write(
        repo.join("staged.json"),
        r#"{
            "t1": { "files": "*.ts", "check": "sh -c 'echo start1 >> .git/seq; sleep 0.05; echo end1 >> .git/seq'" },
            "t2": { "files": "*.md", "check": "sh -c 'echo start2 >> .git/seq; sleep 0.05; echo end2 >> .git/seq'" }
        }"#,
    )
    .unwrap();
    let (code, stderr) = run_staged(
        &repo,
        &["--concurrent", "2", "--no-concurrent", "--no-cache"],
    );
    assert_eq!(code, Some(0), "{stderr}");
    let seq: Vec<String> = fs::read_to_string(repo.join(".git/seq"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        seq == ["start1", "end1", "start2", "end2"] || seq == ["start2", "end2", "start1", "end1"],
        "--concurrent 2 --no-concurrent must run serially, got {seq:?}"
    );

    // 3. `--check --no-check` runs `fix` (not `check`), and `--dry-run --no-dry-run` executes tasks.
    fs::write(
        repo.join("staged.json"),
        r#"{ "fmt": { "files": "*.ts", "fix": "sh tool.sh fix", "check": "sh tool.sh check" } }"#,
    )
    .unwrap();
    let (code, stderr) = run_staged(
        &repo,
        &["--check", "--no-check", "--dry-run", "--no-dry-run"],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(take_log(&repo), ["fix 1"]);
    assert_eq!(run_git(&repo, &["show", ":a.ts"]), "fixed\n");

    // 4. `--quiet` suppresses warnings about broken sibling configs.
    fs::write(repo.join(".stagedrc.json"), "{ invalid json").unwrap();
    let (code, loud_err) = run_staged(&repo, &[]);
    assert_eq!(code, Some(0), "{loud_err}");
    assert!(
        loud_err.contains("Ignoring a config that does not work"),
        "expected broken sibling warning in normal mode: {loud_err}"
    );
    let (code, quiet_err) = run_staged(&repo, &["--quiet"]);
    assert_eq!(code, Some(0), "{quiet_err}");
    assert!(
        !quiet_err.contains("Ignoring a config that does not work"),
        "--quiet must suppress broken sibling warning: {quiet_err}"
    );
    fs::remove_file(repo.join(".stagedrc.json")).unwrap();

    // 5. Explicit `-c staged.json --dry-run` emits brace warnings (matching discovered `--dry-run`)
    //    and reports `[not cached: ...]` for unusable `inputs`; `--quiet` suppresses warnings.
    fs::write(
        repo.join("staged.json"),
        r#"{ "lint": { "files": "*.{ts}", "check": "sh tool.sh check", "inputs": ["missing-file.cfg"] } }"#,
    )
    .unwrap();
    let (code, explicit_dry) = run_staged(&repo, &["-c", "staged.json", "--dry-run"]);
    assert_eq!(code, Some(0), "{explicit_dry}");
    assert!(
        explicit_dry.contains("Detected incorrect braces"),
        "explicit -c --dry-run should surface brace warning: {explicit_dry}"
    );
    assert!(
        explicit_dry.contains("[not cached:"),
        "--dry-run should show unusable inputs reason: {explicit_dry}"
    );
    let (code, quiet_dry) = run_staged(&repo, &["-c", "staged.json", "--dry-run", "--quiet"]);
    assert_eq!(code, Some(0), "{quiet_dry}");
    assert!(
        quiet_dry.is_empty(),
        "--dry-run --quiet must stay silent: {quiet_dry}"
    );

    let _ = fs::remove_dir_all(&repo);
}

/// Regression bounds on Git subprocess fan-out using an isolated child-process `PATH` wrapper:
/// - `--all --hide-all` runs `git status` once (not twice);
/// - 1 fixer + 4 warm `inputs` checks coalesce `git ls-files` in `is_last_round`;
/// - impure JS config + 4 warm `inputs` checks short-circuit without backup/diff overhead.
#[cfg(unix)]
#[test]
fn git_subprocess_counts_stay_bounded_on_cached_and_hide_all_runs() {
    let real_git = String::from_utf8_lossy(
        &Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();
    let bin = env!("CARGO_BIN_EXE_staged");

    let run_counted = |label: &str,
                       setup: &dyn Fn(&std::path::Path),
                       args: &[&str],
                       warmup: bool|
     -> (usize, usize, usize) {
        let repo = temp_repo(label);
        let wrapper_dir = repo.join(".git/shim-bin");
        let log_file = repo.join(".git/git-calls.log");
        fs::create_dir_all(&wrapper_dir).unwrap();
        write_executable(
            &wrapper_dir.join("git"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                log_file.display(),
                real_git
            ),
        );
        setup(&repo);
        let path_env = format!(
            "{}:{}",
            wrapper_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        if warmup {
            let out = Command::new(bin)
                .current_dir(&repo)
                .env("PATH", &path_env)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{label} warmup failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            fs::write(&log_file, "").unwrap();
        }
        let out = Command::new(bin)
            .current_dir(&repo)
            .env("PATH", &path_env)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{label} run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let log = fs::read_to_string(&log_file).unwrap_or_default();
        let (mut status, mut ls_files, mut diff) = (0, 0, 0);
        for line in log.lines() {
            let mut parts = line.split_whitespace();
            let subcmd = loop {
                match parts.next() {
                    Some("-c") => {
                        let _ = parts.next();
                    }
                    other => break other,
                }
            };
            match subcmd {
                Some("status") => status += 1,
                Some("ls-files") => ls_files += 1,
                Some("diff") => diff += 1,
                _ => {}
            }
        }
        let _ = fs::remove_dir_all(&repo);
        (status, ls_files, diff)
    };

    // 1. `--all --hide-all` runs `git status` once (not twice).
    let (status_n, _, _) = run_counted(
        "count-all-hide-all",
        &|repo| {
            fs::write(repo.join("a.txt"), "1\n").unwrap();
            fs::write(repo.join("staged.json"), r#"{"*.txt": "true"}"#).unwrap();
            run_git(&repo.to_path_buf(), &["add", "-A"]);
            run_git(&repo.to_path_buf(), &["commit", "-m", "init"]);
            fs::write(repo.join("u.txt"), "untracked\n").unwrap();
        },
        &["--all", "--hide-all", "--no-cache"],
        false,
    );
    assert_eq!(status_n, 1, "--all --hide-all should run git status once");

    // 2. 1 fixer + 4 warm `inputs` checks: ShortCircuit skips pre-hide `inputs` scanning and the
    //    quiescent snapshot stays valid across the `late` round, keeping `ls-files` <= 4.
    let (_, ls_files_n, _) = run_counted(
        "count-single-flight",
        &|repo| {
            fs::write(repo.join("a.txt"), "1\n").unwrap();
            fs::write(repo.join("cfg.json"), "{}\n").unwrap();
            fs::write(
                repo.join("staged.json"),
                r#"{
                    "fix": {"files": "*.txt", "fix": "true"},
                    "c1": {"files": "*.txt", "check": "true", "inputs": ["cfg.json"]},
                    "c2": {"files": "*.txt", "check": "true", "inputs": ["cfg.json"]},
                    "c3": {"files": "*.txt", "check": "true", "inputs": ["cfg.json"]},
                    "c4": {"files": "*.txt", "check": "true", "inputs": ["cfg.json"]}
                }"#,
            )
            .unwrap();
            run_git(&repo.to_path_buf(), &["add", "-A"]);
            run_git(&repo.to_path_buf(), &["commit", "-m", "init"]);
            fs::write(repo.join("a.txt"), "2\n").unwrap();
            run_git(&repo.to_path_buf(), &["add", "a.txt"]);
        },
        &["--no-stash"],
        true,
    );
    assert!(
        ls_files_n <= 4,
        "expected ShortCircuit + single-flight inputs cache to use <= 4 ls-files calls, got {ls_files_n}"
    );

    // 3. Fixer + cold `inputs` check under `--check`: ShortCircuit skips pre-hide `inputs` listing
    //    (<= 5 ls-files total: 1 discovery + 2 pre-task + 2 post-task) and `record_inputs` reuses
    //    `task_changes` instead of running a duplicate `git diff --name-only` (<= 4 diffs total).
    let (_, cold_ls_files_n, cold_diff_n) = run_counted(
        "count-check-cold-inputs",
        &|repo| {
            fs::write(repo.join("a.txt"), "1\n").unwrap();
            fs::write(repo.join("cfg.json"), "{}\n").unwrap();
            fs::write(
                repo.join("staged.json"),
                r#"{
                    "fix": {"files": "*.txt", "fix": "true"},
                    "chk": {"files": "*.txt", "check": "true", "inputs": ["cfg.json"]}
                }"#,
            )
            .unwrap();
            run_git(&repo.to_path_buf(), &["add", "-A"]);
            run_git(&repo.to_path_buf(), &["commit", "-m", "init"]);
            fs::write(repo.join("a.txt"), "2\n").unwrap();
            run_git(&repo.to_path_buf(), &["add", "a.txt"]);
        },
        &["--check"],
        false,
    );
    assert!(
        cold_ls_files_n <= 5,
        "expected fixer + cold inputs check to use <= 5 ls-files calls, got {cold_ls_files_n}"
    );
    assert!(
        cold_diff_n <= 4,
        "expected --check with inputs task to use <= 4 diff calls, got {cold_diff_n}"
    );

    // 4. Genuinely impure JS config + 4 warm `inputs` checks short-circuit before task snapshot
    //    and task execution (no per-task `ls-files` herd or pre/post-task `git diff`).
    if Command::new("node").arg("--version").output().is_ok() {
        let (_, ls_files_n, diff_n) = run_counted(
            "count-impure-warm",
            &|repo| {
                fs::write(repo.join("a.txt"), "1\n").unwrap();
                fs::write(repo.join("cfg.json"), "{}\n").unwrap();
                fs::write(
                    repo.join("staged.config.mjs"),
                    r#"export default {
                        c1: { files: "*.txt", check: (f) => f.length ? "true" : "true", inputs: ["cfg.json"] },
                        c2: { files: "*.txt", check: (f) => f.length ? "true" : "true", inputs: ["cfg.json"] },
                        c3: { files: "*.txt", check: (f) => f.length ? "true" : "true", inputs: ["cfg.json"] },
                        c4: { files: "*.txt", check: (f) => f.length ? "true" : "true", inputs: ["cfg.json"] },
                    };"#,
                )
                .unwrap();
                run_git(&repo.to_path_buf(), &["add", "-A"]);
                run_git(&repo.to_path_buf(), &["commit", "-m", "init"]);
                fs::write(repo.join("a.txt"), "2\n").unwrap();
                run_git(&repo.to_path_buf(), &["add", "a.txt"]);
            },
            &[],
            true,
        );
        assert!(
            ls_files_n <= 4,
            "impure warm all-cached run used too many ls-files calls: {ls_files_n}"
        );
        // 1 inspect diff + 1 pre-task baseline + 1 post-task change check + 1 settle empty-diff
        // check (safe settlement preserves concurrent saves while skipping scheduler/InputsCache).
        assert!(
            diff_n <= 4,
            "impure warm all-cached run used too many diff calls: {diff_n}"
        );
    }
}

/// Regression test for discovery `any_works`: when `plan.found` has no programs and `plan.others`
/// starts with an unreadable `.mjs` followed by a valid `.mts`, the shared Node process must still
/// receive the TypeScript hint on Node 22.6..22.17 and report the clear unsupported-version error
/// on Node < 22.6.
#[cfg(unix)]
#[test]
fn discovery_any_works_propagates_ts_hint_across_broken_mjs_to_valid_mts() {
    let which = Command::new("sh")
        .args(["-c", "command -v node"])
        .output()
        .unwrap();
    if !which.status.success() {
        return;
    }
    let real_node = String::from_utf8_lossy(&which.stdout).trim().to_owned();
    let supports_strip = Command::new(&real_node)
        .args(["--experimental-strip-types", "-e", ""])
        .status()
        .is_ok_and(|s| s.success());
    if !supports_strip {
        return;
    }
    let no_strip_flag = if Command::new(&real_node)
        .args(["--no-experimental-strip-types", "-e", ""])
        .status()
        .is_ok_and(|s| s.success())
    {
        "--no-experimental-strip-types"
    } else {
        ""
    };

    let make_repo = |label: &str, reported_version: &str| {
        let repo = temp_repo(label);
        fs::create_dir_all(repo.join("a")).unwrap();
        fs::create_dir_all(repo.join("b")).unwrap();
        fs::write(repo.join("root.txt"), "v1\n").unwrap();
        // Both configs only have local-only patterns and no staged files inside `a/` or `b/`, so
        // `plan.found` is empty and both land in `plan.others`.
        fs::write(
            repo.join("a/lint-staged.config.mjs"),
            "import './does-not-exist.mjs';\nexport default { '*.ts': 'echo a' };\n",
        )
        .unwrap();
        fs::write(
            repo.join("b/lint-staged.config.mts"),
            "export default { '*.ts': (files: string[]) => `echo ${files.length}` };\n",
        )
        .unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        fs::write(repo.join("root.txt"), "v2\n").unwrap();
        run_git(&repo, &["add", "root.txt"]);

        let fake_bin = repo.join(".git/fake-node-bin");
        fs::create_dir_all(&fake_bin).unwrap();
        write_executable(
            &fake_bin.join("node"),
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--version\" ]; then echo \"{reported_version}\"; exit 0; fi\n\
                 has_strip=0\n\
                 for arg in \"$@\"; do\n\
                   if [ \"$arg\" = \"--experimental-strip-types\" ]; then has_strip=1; fi\n\
                 done\n\
                 if [ \"$has_strip\" = \"0\" ] && [ -n \"{no_strip_flag}\" ]; then\n\
                   exec \"{real_node}\" {no_strip_flag} \"$@\"\n\
                 fi\n\
                 exec \"{real_node}\" \"$@\"\n"
            ),
        );
        (repo, fake_bin)
    };

    // 1. Node 22.14.0: `any_works` starts Node with `--experimental-strip-types` despite the
    //    first candidate being `a/lint-staged.config.mjs`, so `b/lint-staged.config.mts` loads and
    //    the run succeeds with no matching tasks (not `no staged configuration found`).
    let (repo_22, bin_22) = make_repo("any-works-ts-hint-22", "v22.14.0");
    let out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo_22)
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin_22.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected b/lint-staged.config.mts to load with TS hint on v22.14.0: {stderr}"
    );
    let _ = fs::remove_dir_all(&repo_22);

    // 2. Node 20.19.0: `a/lint-staged.config.mjs` starts Node without failing on version, then
    //    `b/lint-staged.config.mts` surfaces the clear unsupported Node.js >= 22.6 diagnostic.
    let (repo_20, bin_20) = make_repo("any-works-ts-hint-20", "v20.19.0");
    let out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo_20)
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin_20.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "expected failure on Node v20.19.0");
    assert!(
        stderr.contains("requires Node.js >= 22.6 (found v20.19)"),
        "expected unsupported Node version diagnostic, got: {stderr}"
    );
    let _ = fs::remove_dir_all(&repo_20);
}

/// Regression test: if background config discovery's `git ls-files` hangs while `staged-core`'s
/// inspection exits early (`NoStagedFiles`), `Listing::stop_and_join()` must kill and reap the
/// hung subprocess promptly instead of blocking indefinitely under `RepoLock`.
#[cfg(unix)]
#[test]
fn hung_background_discovery_git_is_killed_promptly_on_early_exit() {
    let real_git = String::from_utf8_lossy(
        &Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();

    let repo = temp_repo("hung-bg-discovery");
    fs::write(repo.join("a.txt"), "base\n").unwrap();
    fs::write(repo.join("staged.json"), r#"{"*.txt": "true"}"#).unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    let pid_file = repo.join(".git/disc.pid");
    let shim_bin = repo.join(".git/shim-bin");
    fs::create_dir_all(&shim_bin).unwrap();
    write_executable(
        &shim_bin.join("git"),
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"ls-files -z -t --cached\"*)\n\
                 printf '%s' \"$$\" > '{pid}'\n\
                 exec sleep 30\n\
                 ;;\n\
               *\"status\"*)\n\
                 i=0\n\
                 while [ ! -f '{pid}' ] && [ $i -lt 200 ]; do\n\
                   i=$((i + 1))\n\
                   sleep 0.01\n\
                 done\n\
                 exec '{git}' \"$@\"\n\
                 ;;\n\
             esac\n\
             exec '{git}' \"$@\"\n",
            pid = pid_file.display(),
            git = real_git
        ),
    );

    let path_env = format!(
        "{}:{}",
        shim_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let started = std::time::Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .env("PATH", path_env)
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        out.status.success(),
        "expected clean NoStagedFiles exit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "early exit blocked on hung background discovery git for {elapsed:?}"
    );
    let disc_pid = fs::read_to_string(&pid_file)
        .expect("discovery ls-files shim must have started before status completed");
    let alive = Command::new("kill")
        .args(["-0", disc_pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(
        !alive,
        "hung discovery git subprocess (pid {disc_pid}) survived teardown"
    );

    // Next run acquires the repo lock immediately.
    let (code, stderr) = run_staged(&repo, &[]);
    assert_eq!(
        code,
        Some(0),
        "follow-up run failed to acquire lock: {stderr}"
    );

    let _ = fs::remove_dir_all(&repo);
}

/// Regression test: Ctrl+C / SIGINT during a `--dry-run --cache` repository scan kills the hung
/// cache Git command promptly, exits with code 130, and prints no plan output.
#[cfg(unix)]
#[test]
fn dry_run_signal_during_cache_scan_exits_130_without_plan() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let real_git = String::from_utf8_lossy(
        &Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();

    let repo = temp_repo("dry-run-sigint");
    fs::write(repo.join("a.txt"), "v1\n").unwrap();
    fs::write(repo.join("staged.json"), r#"{"*.txt": "true"}"#).unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);
    fs::write(repo.join("a.txt"), "v2\n").unwrap();
    run_git(&repo, &["add", "a.txt"]);

    let pid_file = repo.join(".git/cache-scan.pid");
    let shim_bin = repo.join(".git/shim-bin");
    fs::create_dir_all(&shim_bin).unwrap();
    write_executable(
        &shim_bin.join("git"),
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"for-each-ref\"*)\n\
                 echo $$ > '{pid_file}'\n\
                 exec sleep 30\n\
                 ;;\n\
             esac\n\
             exec '{git}' \"$@\"\n",
            pid_file = pid_file.display(),
            git = real_git
        ),
    );

    let path_env = format!(
        "{}:{}",
        shim_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .env("PATH", path_env)
        .args(["--config", "staged.json", "--dry-run", "--cache"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let scan_pid = loop {
        if let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "cache scan shim never started");
        std::thread::sleep(Duration::from_millis(10));
    };

    let signalled_at = Instant::now();
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );

    let out = child.wait_with_output().unwrap();
    let elapsed = signalled_at.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        elapsed < Duration::from_secs(5),
        "cancelled --dry-run waited {elapsed:?} instead of killing cache Git command: {stderr}"
    );
    assert_eq!(
        out.status.code(),
        Some(130),
        "cancelled --dry-run must exit 130: {stderr}"
    );
    assert!(
        !stderr.contains("dry run"),
        "cancelled --dry-run must not print a plan: {stderr}"
    );
    let scan_alive = Command::new("kill")
        .args(["-0", &scan_pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(
        !scan_alive,
        "cache scan Git child {scan_pid} must be killed and reaped on cancellation"
    );
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn only_and_skip_filter_single_and_monorepo_rules_in_run_and_dry_run() {
    let repo = temp_repo("only-skip-rules");
    fs::create_dir_all(repo.join("packages/web")).unwrap();
    fs::create_dir_all(repo.join("packages/api")).unwrap();
    let log_file = repo.join(".git/ran.log");
    let log_path = log_file.to_string_lossy().replace('\\', "/");

    let make_cfg = |tag: &str| {
        format!(
            r#"{{
  "lint": {{ "files": "*.txt", "check": "sh -c 'echo {tag}:lint >> {log_path}'" }},
  "format": {{ "files": "*.txt", "check": "sh -c 'echo {tag}:format >> {log_path}'" }},
  "typecheck": {{ "files": "*.txt", "check": "sh -c 'echo {tag}:typecheck >> {log_path}'" }}
}}"#
        )
    };
    fs::write(repo.join("packages/web/staged.json"), make_cfg("web")).unwrap();
    fs::write(repo.join("packages/api/staged.json"), make_cfg("api")).unwrap();
    fs::write(repo.join("packages/web/a.txt"), "web\n").unwrap();
    fs::write(repo.join("packages/api/b.txt"), "api\n").unwrap();
    run_git(
        &repo,
        &[
            "add",
            "packages/web/staged.json",
            "packages/api/staged.json",
            "packages/web/a.txt",
            "packages/api/b.txt",
        ],
    );

    // 1. `--dry-run --only lint,format --skip format` keeps only `lint` in both packages.
    let dry = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--dry-run", "--only", "lint,format", "--skip", "format"])
        .output()
        .unwrap();
    let dry_err = String::from_utf8_lossy(&dry.stderr);
    assert!(dry.status.success(), "{dry_err}");
    assert!(dry_err.contains("packages/web: lint"), "{dry_err}");
    assert!(dry_err.contains("packages/api: lint"), "{dry_err}");
    assert!(!dry_err.contains("format"), "{dry_err}");
    assert!(!dry_err.contains("typecheck"), "{dry_err}");

    // 2. Qualified `--only "packages/web: lint"` targets only that package's rule.
    let run_one = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--only", "packages/web: lint"])
        .output()
        .unwrap();
    assert!(
        run_one.status.success(),
        "{}",
        String::from_utf8_lossy(&run_one.stderr)
    );
    let logged = fs::read_to_string(&log_file).unwrap();
    assert_eq!(logged.trim(), "web:lint");

    // 3. `--skip format --skip typecheck` runs `lint` across both packages.
    let _ = fs::remove_file(&log_file);
    let run_skip = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--skip", "format", "--skip", "typecheck"])
        .output()
        .unwrap();
    assert!(
        run_skip.status.success(),
        "{}",
        String::from_utf8_lossy(&run_skip.stderr)
    );
    let mut lines: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    lines.sort();
    assert_eq!(lines, vec!["api:lint", "web:lint"]);

    // 4. `--only` matching nothing exits cleanly as no matching tasks.
    let none = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--only", "nonexistent"])
        .output()
        .unwrap();
    assert!(
        none.status.success(),
        "{}",
        String::from_utf8_lossy(&none.stderr)
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn diff_base_auto_detects_ci_branch_and_runs_check_on_changed_files_only() {
    let repo = temp_repo("diff-base");

    let seen_file = repo.join(".git/seen.txt");
    let seen_path = seen_file.to_string_lossy().replace('\\', "/");
    fs::write(
        repo.join("staged.json"),
        format!(
            r#"{{
  "check": {{
    "files": "*.txt",
    "check": "sh -c 'for f in \"$@\"; do echo \"$f\" >> {seen_path}; done' sh"
  }}
}}"#
        ),
    )
    .unwrap();
    fs::write(repo.join("untouched.txt"), "base\n").unwrap();
    run_git(&repo, &["add", "staged.json", "untouched.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "initial"]);
    let base_oid = run_git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    run_git(
        &repo,
        &["update-ref", "refs/remotes/origin/main", &base_oid],
    );
    run_git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );

    run_git(&repo, &["checkout", "-q", "-b", "pr-branch"]);
    fs::write(repo.join("changed.txt"), "pr\n").unwrap();
    run_git(&repo, &["add", "changed.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "pr change"]);

    // 1. Auto-detect via `GITHUB_BASE_REF=main`.
    let out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .env("GITHUB_BASE_REF", "main")
        .env_remove("CI_MERGE_REQUEST_TARGET_BRANCH_NAME")
        .args(["--check", "--diff-base", "--relative"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(&seen_file).unwrap().trim(),
        "changed.txt"
    );

    // 2. Explicit `--diff-base origin/main --dry-run` works even when CI env vars are unset.
    let dry = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .env_remove("GITHUB_BASE_REF")
        .env_remove("CI_MERGE_REQUEST_TARGET_BRANCH_NAME")
        .args(["--dry-run", "--diff-base", "origin/main"])
        .output()
        .unwrap();
    let dry_err = String::from_utf8_lossy(&dry.stderr);
    assert!(dry.status.success(), "{dry_err}");
    assert!(dry_err.contains("changed.txt"), "{dry_err}");
    assert!(!dry_err.contains("untouched.txt"), "{dry_err}");

    // 3. Unknown explicit `--diff-base` exits 1 with clear error.
    let bad = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--diff-base", "does-not-exist"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(bad_err.contains("does-not-exist"), "{bad_err}");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn format_json_emits_valid_json_on_stdout_for_run_dry_run_failures_clear_cache_and_errors() {
    let repo = temp_repo("format-json");
    fs::write(
        repo.join("staged.json"),
        r#"{
  "lint": { "files": "*.txt", "check": "sh -c 'echo lint-ok'" },
  "broken": { "files": "*.bad", "check": "sh -c 'echo broken-err >&2; exit 2'" }
}"#,
    )
    .unwrap();
    fs::write(repo.join("a.txt"), "hello\n").unwrap();
    run_git(&repo, &["add", "staged.json", "a.txt"]);

    // 1. `--dry-run --format json`
    let dry = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--dry-run", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(
        dry.stderr.is_empty(),
        "json dry-run must not write to stderr: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["schemaVersion"], 1);
    assert_eq!(dry_json["mode"], "dry-run");
    assert_eq!(dry_json["status"], "ok");
    assert_eq!(dry_json["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(dry_json["tasks"][0]["label"], "lint");
    assert_eq!(dry_json["tasks"][0]["access"], "check");

    // 2. Successful `run --format json`
    let ok = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--format", "json", "--no-stash"])
        .output()
        .unwrap();
    assert!(ok.status.success());
    assert!(
        ok.stderr.is_empty(),
        "json run must route warnings into JSON, not stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok_json: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(ok_json["mode"], "run");
    assert_eq!(ok_json["status"], "success");
    assert_eq!(ok_json["tasks"][0]["label"], "lint");
    assert_eq!(ok_json["tasks"][0]["success"], true);
    assert!(
        ok_json["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("--no-stash")),
        "expected --no-stash warning in JSON warnings: {ok_json}"
    );

    // 3. Failing task with `--format json`
    fs::write(repo.join("fail.bad"), "x\n").unwrap();
    run_git(&repo, &["add", "fail.bad"]);
    let fail = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--format", "json", "--only", "broken"])
        .output()
        .unwrap();
    assert!(!fail.status.success());
    assert_eq!(String::from_utf8_lossy(&fail.stderr), "");
    let fail_json: serde_json::Value = serde_json::from_slice(&fail.stdout).unwrap();
    assert_eq!(fail_json["status"], "task_failed");
    assert_eq!(fail_json["tasks"][0]["success"], false);
    assert_eq!(fail_json["tasks"][0]["commands"][0]["exitCode"], 2);
    assert!(
        fail_json["tasks"][0]["commands"][0]["stderr"]
            .as_str()
            .unwrap()
            .contains("broken-err")
    );

    // 4. Early error (missing config) with `--format json`
    let err = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--format", "json", "--config", "does-not-exist.json"])
        .output()
        .unwrap();
    assert!(!err.status.success());
    assert_eq!(String::from_utf8_lossy(&err.stderr), "");
    let err_json: serde_json::Value = serde_json::from_slice(&err.stdout).unwrap();
    assert_eq!(err_json["status"], "error");
    assert!(
        err_json["error"]
            .as_str()
            .unwrap()
            .contains("does-not-exist")
    );

    // 5. `--clear-cache --format json`
    let cleared = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--clear-cache", "--format", "json"])
        .output()
        .unwrap();
    assert!(cleared.status.success());
    assert_eq!(String::from_utf8_lossy(&cleared.stderr), "");
    let cleared_json: serde_json::Value = serde_json::from_slice(&cleared.stdout).unwrap();
    assert_eq!(cleared_json["mode"], "clear-cache");
    assert_eq!(cleared_json["status"], "ok");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn format_github_emits_groups_and_annotations_for_failures_and_check_changes() {
    let repo = temp_repo("format-github");
    fs::write(
        repo.join("staged.json"),
        r#"{
  "lint": { "files": "*.bad", "check": "sh -c 'printf \"\\033[31mbad syntax\\033[0m\\n\" >&2; exit 1'" },
  "fmt": { "files": "*.txt", "fix": "sh -c 'for f in \"$@\"; do echo fixed > \"$f\"; done' sh" }
}"#,
    )
    .unwrap();
    fs::write(repo.join("a.txt"), "raw\n").unwrap();
    fs::write(repo.join("x.bad"), "raw\n").unwrap();
    run_git(&repo, &["add", "staged.json", "a.txt", "x.bad"]);

    // 1. Failing check emits `::group::` / `::endgroup::` and ANSI-stripped `::error`.
    let fail = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--format", "github", "--only", "lint"])
        .output()
        .unwrap();
    assert!(!fail.status.success());
    let stdout = String::from_utf8_lossy(&fail.stdout);
    assert!(stdout.contains("::group::"), "{stdout}");
    assert!(stdout.contains("::endgroup::"), "{stdout}");
    assert!(stdout.contains("::error title=staged%3A "), "{stdout}");
    assert!(stdout.contains("::bad syntax"), "{stdout}");
    assert!(
        !stdout
            .lines()
            .find(|l| l.starts_with("::error "))
            .unwrap()
            .contains("\x1b["),
        "error annotation should strip ANSI escapes: {stdout}"
    );

    // 2. `--check --format github` on a fixer that edits a file emits per-file `::error file=...`.
    let check = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--check", "--format", "github", "--only", "fmt"])
        .output()
        .unwrap();
    assert!(!check.status.success());
    let check_out = String::from_utf8_lossy(&check.stdout);
    assert!(
        check_out.contains("::warning title=staged::"),
        "expected --check fallback warning annotation: {check_out}"
    );
    assert!(
        check_out.contains("::error file=a.txt,title=staged (--check)::File needs fixing: a.txt"),
        "expected per-file error annotation: {check_out}"
    );

    // 3. `--dry-run --format github` wraps plan in `::group::` / `::endgroup::`.
    let dry = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--dry-run", "--format", "github"])
        .output()
        .unwrap();
    assert!(dry.status.success());
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("::group::staged: dry run"), "{dry_out}");
    assert!(dry_out.contains("::endgroup::"), "{dry_out}");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn staged_init_migrates_lint_staged_detects_tools_and_protects_existing_configs() {
    // 1. Migrate `.lintstagedrc.mjs` (data-only, including pure `() => 'tsc --noEmit'` rule and
    //    quoted flags with spaces).
    let repo = temp_repo("init-migrate");
    fs::write(
        repo.join(".lintstagedrc.mjs"),
        r#"export default {
  '*.{ts,tsx}': ['oxlint --fix', 'oxfmt'],
  '*.ts': () => 'tsc --noEmit',
  '*.md': "prettier '--write'",
  '*.js': 'eslint "--fix" --config "a  b"',
  '*.jsx': 'eslint --fix=true',
  '*.css': 'biome check --fix',
};
"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let generated = fs::read_to_string(repo.join("staged.json")).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&generated).unwrap();
    assert!(
        parsed["$schema"]
            .as_str()
            .unwrap()
            .ends_with("/schema.json")
    );
    assert_eq!(parsed["ts-tsx"]["files"], "*.{ts,tsx}");
    assert_eq!(
        parsed["ts-tsx"]["fix"],
        serde_json::json!(["oxlint --fix", "oxfmt"])
    );
    assert_eq!(
        parsed["ts-tsx"]["check"],
        serde_json::json!(["oxlint", "oxfmt --check"])
    );
    assert_eq!(parsed["types"]["files"], "*.ts");
    assert_eq!(parsed["types"]["check"], "tsc --noEmit");
    assert_eq!(parsed["types"]["passFiles"], false);
    assert_eq!(parsed["format"]["files"], "*.md");
    assert_eq!(parsed["format"]["fix"], "prettier '--write'");
    assert_eq!(parsed["format"]["check"], "prettier --check");
    assert_eq!(parsed["lint"]["check"], "eslint --config 'a  b'");
    assert_eq!(parsed["lint-2"]["check"], "eslint");
    assert_eq!(parsed["biome"]["check"], "biome check");

    // Generated `staged.json` must load cleanly in `staged --check --dry-run --format json`.
    fs::write(repo.join("app.ts"), "export const x = 1;\n").unwrap();
    run_git(&repo, &["add", "app.ts"]);
    let dry = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--check", "--dry-run", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "generated staged.json failed dry-run: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["tasks"].as_array().unwrap().len(), 2);

    // 2. Re-running `staged init` without `--force` refuses to overwrite existing `staged.json`,
    //    and `staged --dry-run init --force` / `staged --explain init --force` MUST NOT overwrite it!
    let refuse = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(!refuse.status.success());
    assert!(
        String::from_utf8_lossy(&refuse.stderr).contains("already exists"),
        "{}",
        String::from_utf8_lossy(&refuse.stderr)
    );

    let before = fs::read_to_string(repo.join("staged.json")).unwrap();
    for preview_flag in ["--dry-run", "--explain"] {
        let preview_parent = Command::new(env!("CARGO_BIN_EXE_staged"))
            .current_dir(&repo)
            .args([preview_flag, "init", "--from-tools", "--force"])
            .output()
            .unwrap();
        // Fails only if no tools exist yet; wait, check after adding tools below too.
        let _ = preview_parent;
        assert_eq!(
            fs::read_to_string(repo.join("staged.json")).unwrap(),
            before,
            "{preview_flag} init must never modify staged.json"
        );
    }

    // 3. Tool detection (`--from-tools --dry-run`) on a repo with JS/TS + Rust workspace tools.
    fs::write(
        repo.join("package.json"),
        r#"{ "devDependencies": { "oxfmt": "^0.1.0", "oxlint": "^0.1.0", "typescript": "^5.0.0" } }"#,
    )
    .unwrap();
    fs::write(repo.join("tsconfig.json"), "{}\n").unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\n",
    )
    .unwrap();

    // Parent `--dry-run` and `--explain` before `init --from-tools --force` MUST preview only!
    for preview_flag in ["--dry-run", "--explain"] {
        let preview = Command::new(env!("CARGO_BIN_EXE_staged"))
            .current_dir(&repo)
            .args([preview_flag, "init", "--from-tools", "--force"])
            .output()
            .unwrap();
        assert!(
            preview.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&preview.stderr)
        );
        assert_eq!(
            fs::read_to_string(repo.join("staged.json")).unwrap(),
            before,
            "{preview_flag} init --from-tools --force must NOT overwrite staged.json"
        );
        let preview_json: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
        assert_eq!(preview_json["format"]["fix"], "oxfmt");
        assert_eq!(preview_json["format"]["check"], "oxfmt --check");
        assert_eq!(preview_json["lint"]["fix"], "oxlint --fix");
        assert_eq!(preview_json["lint"]["check"], "oxlint");
        assert_eq!(preview_json["types"]["check"], "tsc --noEmit");
        assert_eq!(preview_json["types"]["passFiles"], false);
        assert_eq!(preview_json["rustfmt"]["fix"], serde_json::Value::Null);
        assert_eq!(
            preview_json["rustfmt"]["check"],
            "cargo fmt --all -- --check"
        );
        assert_eq!(preview_json["rustfmt"]["passFiles"], false);
        assert_eq!(
            preview_json["clippy"]["check"],
            "cargo clippy --workspace --all-targets -- -D warnings"
        );
        assert_eq!(preview_json["clippy"]["passFiles"], false);
    }

    // Incompatible parent flag (e.g. `--all`) must be rejected cleanly with exit 2.
    let bad_parent = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--all", "init", "--from-tools"])
        .output()
        .unwrap();
    assert_eq!(bad_parent.status.code(), Some(2));
    assert_eq!(
        fs::read_to_string(repo.join("staged.json")).unwrap(),
        before
    );

    // 4. `--force --from-tools` overwrites `staged.json` cleanly.
    let overwrite = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["init", "--from-tools", "--force"])
        .output()
        .unwrap();
    assert!(overwrite.status.success());
    let overwritten: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(repo.join("staged.json")).unwrap()).unwrap();
    assert_eq!(overwritten["rustfmt"]["fix"], serde_json::Value::Null);
    assert_eq!(
        overwritten["rustfmt"]["check"],
        "cargo fmt --all -- --check"
    );

    // 5. Mixed config preserves explicit named rules verbatim (name, fix, check, inputs, passFiles).
    let mixed_repo = temp_repo("init-mixed");
    fs::write(
        mixed_repo.join(".lintstagedrc.json"),
        r#"{
  "*.md": "oxfmt",
  "unit": {
    "files": "*.ts",
    "fix": "rewrite",
    "check": "verify",
    "inputs": "src/**",
    "passFiles": false
  }
}"#,
    )
    .unwrap();
    let mixed_out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&mixed_repo)
        .args(["init", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        mixed_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mixed_out.stderr)
    );
    let mixed_json: serde_json::Value = serde_json::from_slice(&mixed_out.stdout).unwrap();
    assert_eq!(mixed_json["unit"]["files"], "*.ts");
    assert_eq!(mixed_json["unit"]["fix"], "rewrite");
    assert_eq!(mixed_json["unit"]["check"], "verify");
    assert_eq!(mixed_json["unit"]["inputs"], "src/**");
    assert_eq!(mixed_json["unit"]["passFiles"], false);
    assert_eq!(mixed_json["format"]["check"], "oxfmt --check");

    // 6. Sequence mixing file-appending and zero-arg function commands refuses to silently reorder.
    let mixed_seq_repo = temp_repo("init-mixed-seq");
    fs::write(
        mixed_seq_repo.join(".lintstagedrc.mjs"),
        r"export default { '*.ts': [() => 'tsc --noEmit', 'eslint --fix', () => 'jest'] };",
    )
    .unwrap();
    let mixed_seq_out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&mixed_seq_repo)
        .args(["init", "--dry-run"])
        .output()
        .unwrap();
    assert!(!mixed_seq_out.status.success());
    assert!(
        String::from_utf8_lossy(&mixed_seq_out.stderr).contains("step order"),
        "{}",
        String::from_utf8_lossy(&mixed_seq_out.stderr)
    );

    // 7. Existing `staged` key in `package.yaml` blocks `staged init`, and broken `lint-staged`
    //    in `package.json` fails instead of silently falling back to tools.
    let yaml_manifest_repo = temp_repo("init-pkg-yaml");
    fs::write(
        yaml_manifest_repo.join("package.yaml"),
        "staged:\n  lint:\n    files: '*.rs'\n    check: 'cargo check'\n",
    )
    .unwrap();
    fs::write(
        yaml_manifest_repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .unwrap();
    let yaml_guard = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&yaml_manifest_repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(!yaml_guard.status.success());
    assert!(
        String::from_utf8_lossy(&yaml_guard.stderr).contains("package.yaml"),
        "{}",
        String::from_utf8_lossy(&yaml_guard.stderr)
    );
    assert!(!yaml_manifest_repo.join("staged.json").exists());

    let broken_pkg_repo = temp_repo("init-broken-pkg");
    fs::write(
        broken_pkg_repo.join("package.json"),
        r#"{
  "devDependencies": { "prettier": "^3.0.0" },
  "lint-staged": {
    "bad": { "files": "*.ts", "fix": "oxlint", "unknownOption": true }
  }
}"#,
    )
    .unwrap();
    let broken_out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&broken_pkg_repo)
        .args(["init", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        !broken_out.status.success(),
        "broken package.json lint-staged must fail instead of falling through to tools: {}",
        String::from_utf8_lossy(&broken_out.stdout)
    );

    // 8. Dynamic JS config prints a clear message instead of guessing.
    let dyn_repo = temp_repo("init-dynamic");
    fs::write(
        dyn_repo.join("lint-staged.config.mjs"),
        "export default { '*.ts': (files) => `oxlint ${files.join(' ')}` };\n",
    )
    .unwrap();
    let dyn_out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&dyn_repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(!dyn_out.status.success());
    let dyn_err = String::from_utf8_lossy(&dyn_out.stderr);
    assert!(dyn_err.contains("dynamic JS/TS config"), "{dyn_err}");
    assert!(dyn_err.contains("--from-tools"), "{dyn_err}");

    // 9. Empty repo with no configs or tools returns a helpful error.
    let empty_repo = temp_repo("init-empty");
    let empty_out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&empty_repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(!empty_out.status.success());
    assert!(
        String::from_utf8_lossy(&empty_out.stderr).contains("could not detect"),
        "{}",
        String::from_utf8_lossy(&empty_out.stderr)
    );

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&mixed_repo);
    let _ = fs::remove_dir_all(&mixed_seq_repo);
    let _ = fs::remove_dir_all(&yaml_manifest_repo);
    let _ = fs::remove_dir_all(&broken_pkg_repo);
    let _ = fs::remove_dir_all(&dyn_repo);
    let _ = fs::remove_dir_all(&empty_repo);
}

#[test]
fn review_regressions_brace_filters_js_skip_scope_selectors_json_and_github_quoting() {
    // 1. P1 #2: `--only '*.{rs,md}'` keeps brace commas intact; `--skip '*.{rs,md}'` skips it.
    let brace_repo = temp_repo("brace-glob-filter");
    fs::write(
        brace_repo.join("staged.json"),
        r#"{ "*.{rs,md}": "false" }"#,
    )
    .unwrap();
    fs::write(brace_repo.join("lib.rs"), "fn main() {}\n").unwrap();
    run_git(&brace_repo, &["add", "staged.json", "lib.rs"]);

    let only_brace = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&brace_repo)
        .args(["--only", "*.{rs,md}", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        !only_brace.status.success(),
        "matching --only '*.{{rs,md}}' must run `false` and fail: {}",
        String::from_utf8_lossy(&only_brace.stdout)
    );
    let only_json: serde_json::Value = serde_json::from_slice(&only_brace.stdout).unwrap();
    assert_eq!(only_json["status"], "task_failed");

    let skip_brace = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&brace_repo)
        .args(["--skip", "*.{rs,md}", "--format", "json"])
        .output()
        .unwrap();
    assert!(skip_brace.status.success());
    let skip_json: serde_json::Value = serde_json::from_slice(&skip_brace.stdout).unwrap();
    assert_eq!(skip_json["status"], "no_matching_tasks");

    // 2. P2 #3: Excluded JS rules must NOT invoke their command functions (both explicit and discovered).
    if Command::new("node").arg("--version").output().is_ok() {
        let js_repo = temp_repo("js-filter-pre-eval");
        fs::write(
            js_repo.join("staged.config.mjs"),
            r"export default {
  lint: { files: '*.txt', check: (files) => `sh -c 'true' sh ${files.join(' ')}` },
  unused: { files: '*.txt', check: () => { throw new Error('must not run'); } },
};
",
        )
        .unwrap();
        fs::write(js_repo.join("a.txt"), "hi\n").unwrap();
        run_git(&js_repo, &["add", "staged.config.mjs", "a.txt"]);

        for args in [
            vec!["--only", "lint"],
            vec!["--skip", "unused"],
            vec!["--config", "staged.config.mjs", "--only", "lint"],
            vec!["--config", "staged.config.mjs", "--skip", "unused"],
        ] {
            let out = Command::new(env!("CARGO_BIN_EXE_staged"))
                .current_dir(&js_repo)
                .args(&args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "excluded JS function should not have run for {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = fs::remove_dir_all(&js_repo);
    }

    // 3. P2 #4: Qualified selector `packages/web: lint` works on a single-package change, and bare
    //    `--only lint` does NOT match a literal root rule named `other: lint`.
    let scope_repo = temp_repo("scope-selector");
    fs::create_dir_all(scope_repo.join("packages/web")).unwrap();
    fs::write(
        scope_repo.join("packages/web/staged.json"),
        r#"{ "lint": { "files": "*.txt", "check": "true" } }"#,
    )
    .unwrap();
    fs::write(scope_repo.join("packages/web/a.txt"), "hi\n").unwrap();
    run_git(
        &scope_repo,
        &["add", "packages/web/staged.json", "packages/web/a.txt"],
    );

    let web_only = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&scope_repo)
        .args([
            "--dry-run",
            "--format",
            "json",
            "--only",
            "packages/web: lint",
        ])
        .output()
        .unwrap();
    assert!(web_only.status.success());
    let web_json: serde_json::Value = serde_json::from_slice(&web_only.stdout).unwrap();
    assert_eq!(web_json["tasks"].as_array().unwrap().len(), 1);

    let root_colon_repo = temp_repo("root-colon-rule");
    fs::write(
        root_colon_repo.join("staged.json"),
        r#"{
  "lint": { "files": "*.txt", "check": "true" },
  "other: lint": { "files": "*.txt", "check": "false" }
}"#,
    )
    .unwrap();
    fs::write(root_colon_repo.join("a.txt"), "hi\n").unwrap();
    run_git(&root_colon_repo, &["add", "staged.json", "a.txt"]);

    let bare_only = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&root_colon_repo)
        .args(["--format", "json", "--only", "lint"])
        .output()
        .unwrap();
    assert!(
        bare_only.status.success(),
        "bare `--only lint` must not run `other: lint`: {}",
        String::from_utf8_lossy(&bare_only.stdout)
    );
    let bare_json: serde_json::Value = serde_json::from_slice(&bare_only.stdout).unwrap();
    assert_eq!(bare_json["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(bare_json["tasks"][0]["label"], "lint");

    // 4. P2 #11: Clap errors, empty filters, and `init` with `--format json` emit JSON on stdout
    //    and nothing on stderr.
    for args in [
        vec!["--format", "json", "--diff-base", "--all"],
        vec!["--format", "json", "--only", ""],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_staged"))
            .current_dir(&brace_repo)
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "args={args:?}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["status"], "error");
    }

    let bad_init = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&brace_repo)
        .args([
            "--format",
            "json",
            "init",
            "--dir",
            "/nonexistent-staged-dir-xyz",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_init.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&bad_init.stderr), "");
    let bad_init_json: serde_json::Value = serde_json::from_slice(&bad_init.stdout).unwrap();
    assert_eq!(bad_init_json["mode"], "init");
    assert_eq!(bad_init_json["status"], "error");

    fs::write(
        brace_repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .unwrap();
    let ok_init = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&brace_repo)
        .args(["--format", "json", "init", "--from-tools", "--dry-run"])
        .output()
        .unwrap();
    assert!(ok_init.status.success());
    assert_eq!(String::from_utf8_lossy(&ok_init.stderr), "");
    let ok_init_json: serde_json::Value = serde_json::from_slice(&ok_init.stdout).unwrap();
    assert_eq!(ok_init_json["mode"], "init");
    assert_eq!(ok_init_json["status"], "ok");
    assert_eq!(ok_init_json["dryRun"], true);
    assert_eq!(
        ok_init_json["config"]["rustfmt"]["fix"],
        serde_json::Value::Null
    );
    assert_eq!(
        ok_init_json["config"]["rustfmt"]["check"],
        "cargo fmt -- --check"
    );

    // 5. P2 #12: Literal `::endgroup::` in failing command output is wrapped in `::stop-commands::`
    //    so only one unquoted `::endgroup::` closes the group.
    let gh_repo = temp_repo("github-stop-commands");
    fs::write(
        gh_repo.join("staged.json"),
        r#"{ "boom": { "files": "*.txt", "check": "sh -c 'printf \"before\\n::endgroup::\\nafter\\n\"; exit 1'" } }"#,
    )
    .unwrap();
    fs::write(gh_repo.join("a.txt"), "hi\n").unwrap();
    run_git(&gh_repo, &["add", "staged.json", "a.txt"]);

    let gh = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&gh_repo)
        .args(["--format", "github"])
        .output()
        .unwrap();
    assert!(!gh.status.success());
    let gh_out = String::from_utf8_lossy(&gh.stdout);
    let stop_line = gh_out
        .lines()
        .find(|line| line.starts_with("::stop-commands::"))
        .expect("expected ::stop-commands:: wrapper");
    let token = stop_line.strip_prefix("::stop-commands::").unwrap();
    let resume_line = format!("::{token}::");
    assert!(gh_out.contains(&resume_line), "{gh_out}");
    // Count unquoted `::endgroup::` outside stop-commands sections: must be exactly 1.
    let mut quoted = false;
    let mut unquoted_endgroups = 0usize;
    for line in gh_out.lines() {
        if line == stop_line {
            quoted = true;
        } else if line == resume_line {
            quoted = false;
        } else if !quoted && line == "::endgroup::" {
            unquoted_endgroups += 1;
        }
    }
    assert_eq!(
        unquoted_endgroups, 1,
        "raw output broke group boundary:\n{gh_out}"
    );

    let _ = fs::remove_dir_all(&brace_repo);
    let _ = fs::remove_dir_all(&scope_repo);
    let _ = fs::remove_dir_all(&root_colon_repo);
    let _ = fs::remove_dir_all(&gh_repo);
}

#[cfg(unix)]
#[test]
fn format_json_emits_cancelled_report_when_signalled_before_diff_base() {
    use std::io::Write as _;
    use std::process::Stdio;
    use std::time::Duration;

    let repo = temp_repo("json-cancel-stdin");
    fs::write(repo.join("a.txt"), "init\n").unwrap();
    run_git(&repo, &["add", "a.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);

    let mut child = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&repo)
        .args(["--dry-run", "--format", "json", "--diff-base", "-c", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Give the CLI a moment to install its signal handler and block reading `-c -`.
    std::thread::sleep(Duration::from_millis(120));
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    std::thread::sleep(Duration::from_millis(50));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"{\"*.txt\": \"true\"}\n");
    }

    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(130),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["mode"], "dry-run");
    assert_eq!(json["status"], "cancelled");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn review_r2_regressions_posix_bracket_rust_drafts_js_named_manifest_guard_order_and_github_init() {
    // 1. P2 #2: POSIX bracket class with comma `[[:alpha:],]*.rs` stays intact in `--only`/`--skip`.
    let posix_repo = temp_repo("r2-posix-bracket");
    fs::write(
        posix_repo.join("staged.json"),
        r#"{ "[[:alpha:],]*.rs": "false" }"#,
    )
    .unwrap();
    fs::write(posix_repo.join("lib.rs"), "fn main() {}\n").unwrap();
    run_git(&posix_repo, &["add", "staged.json", "lib.rs"]);

    let only_posix = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&posix_repo)
        .args(["--only", "[[:alpha:],]*.rs", "--format", "json"])
        .output()
        .unwrap();
    assert!(!only_posix.status.success());
    let only_v: serde_json::Value = serde_json::from_slice(&only_posix.stdout).unwrap();
    assert_eq!(only_v["status"], "task_failed");

    let skip_posix = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&posix_repo)
        .args(["--skip", "[[:alpha:],]*.rs", "--format", "json"])
        .output()
        .unwrap();
    assert!(skip_posix.status.success());
    let skip_v: serde_json::Value = serde_json::from_slice(&skip_posix.stdout).unwrap();
    assert_eq!(skip_v["status"], "no_matching_tasks");

    // 2. P1 #10: Generated Rust `staged.json` is check-only for `rustfmt` so an unrelated
    //    unstaged draft in another `.rs` file is never rewritten or staged.
    let rust_repo = temp_repo("r2-rust-draft");
    fs::create_dir_all(rust_repo.join("src")).unwrap();
    fs::write(
        rust_repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(rust_repo.join("src/lib.rs"), "pub mod draft;\n").unwrap();
    fs::write(rust_repo.join("src/draft.rs"), "pub fn a() {}\n").unwrap();
    run_git(&rust_repo, &["add", "-A"]);
    run_git(&rust_repo, &["commit", "-q", "-m", "init"]);

    let init_rust = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&rust_repo)
        .args(["init", "--from-tools"])
        .output()
        .unwrap();
    assert!(init_rust.status.success());

    // Stage a clean edit to `src/lib.rs`, leave an unformatted unstaged draft in `src/draft.rs`.
    fs::write(
        rust_repo.join("src/lib.rs"),
        "pub mod draft;\npub fn ok() {}\n",
    )
    .unwrap();
    run_git(&rust_repo, &["add", "src/lib.rs"]);
    let draft_body = "pub   fn   a(   )   {   }\n";
    fs::write(rust_repo.join("src/draft.rs"), draft_body).unwrap();

    let hook = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&rust_repo)
        .args(["--only", "rustfmt"])
        .output()
        .unwrap();
    // `cargo fmt -- --check` detects the unformatted file and fails without mutating or staging it.
    assert!(!hook.status.success());
    assert_eq!(
        fs::read_to_string(rust_repo.join("src/draft.rs")).unwrap(),
        draft_body,
        "unstaged draft must remain untouched in working tree"
    );
    assert_eq!(
        run_git(&rust_repo, &["show", ":src/draft.rs"]),
        "pub fn a() {}\n",
        "unstaged draft must NOT be staged into the index"
    );

    // 3. P2 #7/#8: Named JS rule using `() => '...'` preserves `passFiles: false` on migration.
    let named_js_repo = temp_repo("r2-named-js-passfiles");
    fs::write(
        named_js_repo.join(".lintstagedrc.cjs"),
        r#"module.exports = { unit: { files: '*.rs', check: () => "sh -c 'test $# -eq 0' sh" } };"#,
    )
    .unwrap();
    fs::write(named_js_repo.join("a.rs"), "fn main() {}\n").unwrap();
    run_git(&named_js_repo, &["add", "a.rs"]);

    let init_js = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&named_js_repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(
        init_js.status.success(),
        "{}",
        String::from_utf8_lossy(&init_js.stderr)
    );
    let migrated_js: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(named_js_repo.join("staged.json")).unwrap())
            .unwrap();
    assert_eq!(migrated_js["unit"]["passFiles"], false);
    let run_migrated = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&named_js_repo)
        .output()
        .unwrap();
    assert!(
        run_migrated.status.success(),
        "reloaded migrated named JS rule should pass with 0 args: {}",
        String::from_utf8_lossy(&run_migrated.stderr)
    );

    // 4. P2 #9: Valid `staged` key in `package.json` alongside empty `lint-staged: {}` (or behind
    //    a broken `package.json` in `package.yaml`) blocks `staged init --from-tools` without `--force`.
    let guard_repo = temp_repo("r2-manifest-guard");
    fs::write(
        guard_repo.join("package.json"),
        r#"{ "staged": { "*.rs": "true" }, "lint-staged": {} }"#,
    )
    .unwrap();
    fs::write(
        guard_repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .unwrap();
    let blocked = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&guard_repo)
        .args(["init", "--from-tools"])
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    assert!(!guard_repo.join("staged.json").exists());

    let broken_first_repo = temp_repo("r2-broken-first-manifest");
    fs::write(broken_first_repo.join("package.json"), "{ invalid json").unwrap();
    fs::write(
        broken_first_repo.join("package.yaml"),
        "staged:\n  check:\n    files: '*.rs'\n    check: 'true'\n",
    )
    .unwrap();
    fs::write(
        broken_first_repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .unwrap();
    let blocked2 = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&broken_first_repo)
        .args(["init", "--from-tools"])
        .output()
        .unwrap();
    assert!(!blocked2.status.success());
    assert!(!broken_first_repo.join("staged.json").exists());

    // 5. P2 #11 & P2 #12: JSON init preview preserves declaration order (`z` before `a`), and
    //    GitHub init preview sanitizes multiline rule names containing `::endgroup::`.
    let order_repo = temp_repo("r2-order-and-gh-init");
    fs::write(
        order_repo.join(".lintstagedrc.json"),
        r#"{
  "z": { "files": "*.txt", "fix": "true" },
  "a": { "files": "*.txt", "fix": "true" },
  "bad\n::endgroup::\nrule": { "files": "*.txt", "check": "true" }
}"#,
    )
    .unwrap();

    let json_init = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&order_repo)
        .args(["--format", "json", "init", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        json_init.status.success(),
        "{}",
        String::from_utf8_lossy(&json_init.stderr)
    );
    let json_text = String::from_utf8_lossy(&json_init.stdout);
    let z_pos = json_text.find("\"z\"").expect("z rule in JSON");
    let a_pos = json_text.find("\"a\"").expect("a rule in JSON");
    assert!(
        z_pos < a_pos,
        "JSON init preview must preserve rule order (`z` before `a`):\n{json_text}"
    );

    let gh_init = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&order_repo)
        .args(["--format", "github", "init", "--dry-run"])
        .output()
        .unwrap();
    assert!(gh_init.status.success());
    let gh_text = String::from_utf8_lossy(&gh_init.stdout);
    let stop_line = gh_text
        .lines()
        .find(|line| line.starts_with("::stop-commands::"))
        .expect("expected stop-commands wrapper in github init preview");
    let token = stop_line.strip_prefix("::stop-commands::").unwrap();
    let resume_line = format!("::{token}::");
    let mut quoted = false;
    let mut unquoted_endgroups = 0usize;
    for line in gh_text.lines() {
        if line == stop_line {
            quoted = true;
        } else if line == resume_line {
            quoted = false;
        } else if !quoted && line == "::endgroup::" {
            unquoted_endgroups += 1;
        }
    }
    assert_eq!(
        unquoted_endgroups, 1,
        "multiline rule name broke github init group:\n{gh_text}"
    );

    let _ = fs::remove_dir_all(&posix_repo);
    let _ = fs::remove_dir_all(&rust_repo);
    let _ = fs::remove_dir_all(&named_js_repo);
    let _ = fs::remove_dir_all(&guard_repo);
    let _ = fs::remove_dir_all(&broken_first_repo);
    let _ = fs::remove_dir_all(&order_repo);
}

#[test]
fn init_detects_polyglot_tools_and_migrates_polyglot_lint_staged_commands() {
    let poly_repo = temp_repo("init-polyglot-detect");
    fs::write(
        poly_repo.join("pyproject.toml"),
        "[project]\nname = \"demo\"\n[tool.ruff]\nline-length = 100\n",
    )
    .unwrap();
    fs::write(poly_repo.join("go.mod"), "module example.com/demo\n").unwrap();
    fs::write(poly_repo.join(".golangci.yml"), "version: \"2\"\n").unwrap();
    fs::write(poly_repo.join("taplo.toml"), "[formatting]\n").unwrap();
    fs::write(poly_repo.join("dprint.json"), "{}\n").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&poly_repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let raw_staged_json = fs::read_to_string(poly_repo.join("staged.json")).unwrap();
    let generated: serde_json::Value = serde_json::from_str(&raw_staged_json).unwrap();
    // Lint fixes (`ruff`) must be declared before formatting (`ruff-format`) so removing imports
    // does not leave extra blank lines that fail `ruff format --check`.
    assert!(
        raw_staged_json.find("\"ruff\":").unwrap()
            < raw_staged_json.find("\"ruff-format\":").unwrap(),
        "expected `ruff` rule before `ruff-format` in:\n{raw_staged_json}"
    );
    assert_eq!(generated["ruff"]["files"], "*.{py,pyi}");
    assert_eq!(generated["ruff"]["fix"], "ruff check --fix");
    assert_eq!(
        generated["ruff"]["check"],
        "ruff check --no-fix --no-fix-only"
    );
    assert_eq!(generated["ruff-format"]["files"], "*.{py,pyi}");
    assert_eq!(generated["ruff-format"]["fix"], "ruff format");
    assert_eq!(generated["ruff-format"]["check"], "ruff format --check");
    assert_eq!(generated["go-vet"]["check"], "go vet ./...");
    assert_eq!(generated["go-vet"]["passFiles"], false);
    assert!(generated["go-vet"].get("fix").is_none());
    assert_eq!(
        generated["golangci-lint"]["check"],
        "golangci-lint run --fix=false --issues-exit-code=1"
    );
    assert_eq!(generated["golangci-lint"]["passFiles"], false);
    assert_eq!(generated["taplo"]["files"], "*.toml");
    assert!(generated["taplo"].get("fix").is_none());
    assert_eq!(generated["taplo"]["check"], "taplo fmt --check");
    assert_eq!(generated["taplo"]["passFiles"], false);
    assert_eq!(generated["dprint"]["files"], "*");
    assert_eq!(generated["dprint"]["check"], "dprint check");
    assert_eq!(generated["dprint"]["passFiles"], false);

    // Generated config must be accepted by `staged --dry-run` with `ruff` before `ruff-format`.
    fs::write(poly_repo.join("app.py"), "x = 1\n").unwrap();
    run_git(&poly_repo, &["add", "app.py"]);
    let dry = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&poly_repo)
        .args(["--dry-run"])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_out = String::from_utf8_lossy(&dry.stderr);
    assert!(
        dry_out.find("ruff check --fix").unwrap() < dry_out.find("ruff format").unwrap(),
        "expected `ruff check --fix` scheduled before `ruff format`:\n{dry_out}"
    );

    // Migration of polyglot .lintstagedrc.json commands.
    let mig_repo = temp_repo("init-polyglot-migrate");
    fs::write(
        mig_repo.join(".lintstagedrc.json"),
        r#"{
  "*.sh": "shfmt -i 2 -w",
  "*.toml": "taplo fmt",
  "*.py": ["isort --profile black", "black"]
}"#,
    )
    .unwrap();
    let mig = Command::new(env!("CARGO_BIN_EXE_staged"))
        .current_dir(&mig_repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(
        mig.status.success(),
        "{}",
        String::from_utf8_lossy(&mig.stderr)
    );
    let migrated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(mig_repo.join("staged.json")).unwrap()).unwrap();
    assert_eq!(migrated["format"]["fix"], "shfmt -i 2 -w");
    assert_eq!(migrated["format"]["check"], "shfmt -i 2 -d");
    assert_eq!(migrated["format-2"]["fix"], "taplo fmt");
    assert_eq!(migrated["format-2"]["check"], "taplo fmt --check");
    assert_eq!(
        migrated["py"]["fix"],
        serde_json::json!(["isort --profile black", "black"])
    );
    assert_eq!(
        migrated["py"]["check"],
        serde_json::json!(["isort --profile black --check-only", "black --check"])
    );

    let _ = fs::remove_dir_all(&poly_repo);
    let _ = fs::remove_dir_all(&mig_repo);
}

#[cfg(unix)]
#[test]
fn init_ruff_runs_lint_fix_before_format_so_immediate_check_passes() {
    let repo = temp_repo("init-ruff-order");
    let bin = env!("CARGO_BIN_EXE_staged");

    fs::write(
        repo.join("pyproject.toml"),
        "[project]\nname = \"demo\"\n[tool.ruff]\nfix-only = true\n",
    )
    .unwrap();
    fs::write(repo.join(".gitignore"), "node_modules\n").unwrap();
    // Fake `ruff` in node_modules/.bin that mirrors Ruff's lint-fix -> format interaction:
    // `ruff check --fix` removes `import os` (leaving a leading blank line),
    // `ruff format` strips leading blank lines,
    // `ruff check --no-fix --no-fix-only` verifies both disable flags are passed and fails if
    // `import os` remains, and `ruff format --check` fails if leading blank lines remain.
    write_executable(
        &repo.join("node_modules/.bin/ruff"),
        r#"#!/bin/sh
set -eu
sub="$1"
shift
if [ "$sub" = "check" ]; then
    mode="bare"
    has_no_fix=0
    has_no_fix_only=0
    while [ $# -gt 0 ]; do
        case "$1" in
            --fix) mode="fix"; shift ;;
            --no-fix) has_no_fix=1; shift ;;
            --no-fix-only) has_no_fix_only=1; shift ;;
            *) break ;;
        esac
    done
    if [ "$mode" = "fix" ]; then
        for f in "$@"; do
            sed 's/^import os$//' "$f" > "$f.tmp" && mv "$f.tmp" "$f"
        done
        exit 0
    fi
    if [ "$has_no_fix" -ne 1 ] || [ "$has_no_fix_only" -ne 1 ]; then
        echo "missing --no-fix --no-fix-only" >&2
        exit 2
    fi
    for f in "$@"; do
        if grep -q '^import os$' "$f"; then
            exit 1
        fi
    done
    exit 0
elif [ "$sub" = "format" ]; then
    check=0
    if [ "${1:-}" = "--check" ]; then
        check=1
        shift
    fi
    for f in "$@"; do
        first="$(head -n 1 "$f")"
        if [ -z "$first" ]; then
            if [ "$check" -eq 1 ]; then
                echo "leading blank line in $f" >&2
                exit 1
            fi
            sed '1{/^$/d;}' "$f" > "$f.tmp" && mv "$f.tmp" "$f"
        fi
    done
    exit 0
fi
exit 2
"#,
    );

    let init = Command::new(bin)
        .current_dir(&repo)
        .args(["init"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    fs::write(repo.join("app.py"), "import os\ndef f():\n    pass\n").unwrap();
    run_git(&repo, &["add", "app.py", "pyproject.toml", ".gitignore"]);

    let fix_run = Command::new(bin).current_dir(&repo).output().unwrap();
    assert!(
        fix_run.status.success(),
        "fix run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&fix_run.stdout),
        String::from_utf8_lossy(&fix_run.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.join("app.py")).unwrap(),
        "def f():\n    pass\n"
    );

    let check_run = Command::new(bin)
        .current_dir(&repo)
        .args(["--check"])
        .output()
        .unwrap();
    assert!(
        check_run.status.success(),
        "immediate --check failed after single fix pass:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check_run.stdout),
        String::from_utf8_lossy(&check_run.stderr)
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn pre_1_0_cli_hardening_regressions() {
    use std::io::Write as _;
    use std::process::Stdio;

    let bin = env!("CARGO_BIN_EXE_staged");

    // 1. Global flags after `init`, JS lint-before-format ordering, and `.stagedrc.json` shadowing warning.
    let init_repo = temp_repo("p10-init");
    fs::write(
        init_repo.join("package.json"),
        r#"{ "devDependencies": { "oxfmt": "^0.1.0", "oxlint": "^0.1.0" } }"#,
    )
    .unwrap();
    fs::write(init_repo.join(".stagedrc.json"), r#"{ "*.ts": "true" }"#).unwrap();

    let preview = Command::new(bin)
        .current_dir(&init_repo)
        .args(["init", "--dry-run", "--format", "json", "--from-tools"])
        .output()
        .unwrap();
    assert!(
        preview.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&preview.stderr), "");
    let preview_str = String::from_utf8_lossy(&preview.stdout);
    let lint_pos = preview_str.find("\"lint\"").expect("lint rule present");
    let fmt_pos = preview_str.find("\"format\"").expect("format rule present");
    assert!(
        lint_pos < fmt_pos,
        "expected lint before format in generated staged.json:\n{preview_str}"
    );

    let forced = Command::new(bin)
        .current_dir(&init_repo)
        .args(["init", "--force", "--from-tools", "--format", "json"])
        .output()
        .unwrap();
    assert!(forced.status.success());
    let forced_json: serde_json::Value = serde_json::from_slice(&forced.stdout).unwrap();
    assert!(
        forced_json["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains(".stagedrc.json")),
        "expected .stagedrc.json precedence warning: {forced_json}"
    );
    let _ = fs::remove_dir_all(&init_repo);

    // 2. UTF-8 BOM config files (JSON, YAML, TOML, package.json, and stdin) parse cleanly.
    let bom_repo = temp_repo("p10-bom");
    fs::write(bom_repo.join("a.txt"), "hello\n").unwrap();
    run_git(&bom_repo, &["add", "a.txt"]);
    for (name, body) in [
        ("bom.json", "\u{feff}{\"*.txt\": \"true\"}"),
        ("bom.yaml", "\u{feff}'*.txt': 'true'\n"),
        ("bom.toml", "\u{feff}\"*.txt\" = \"true\"\n"),
        (
            "package.json",
            "\u{feff}{\"name\":\"demo\",\"staged\":{\"*.txt\":\"true\"}}",
        ),
    ] {
        fs::write(bom_repo.join(name), body).unwrap();
        let out = Command::new(bin)
            .current_dir(&bom_repo)
            .args(["--config", name, "--dry-run", "--format", "json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "BOM config {name} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["files"], serde_json::json!(["a.txt"]));
        assert!(
            json.get("stagedFiles").is_none(),
            "dry-run JSON should expose `files`, not `stagedFiles`: {json}"
        );
    }
    let mut stdin_child = Command::new(bin)
        .current_dir(&bom_repo)
        .args(["--config", "-", "--dry-run"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    stdin_child
        .stdin
        .take()
        .unwrap()
        .write_all("\u{feff}{\"*.txt\":\"true\"}\n".as_bytes())
        .unwrap();
    let stdin_out = stdin_child.wait_with_output().unwrap();
    assert!(
        stdin_out.status.success(),
        "BOM stdin failed: {}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );

    // 3. `--diff-base` syntax errors return exit code 2, missing ref returns exit code 1.
    for bad in ["main..HEAD", "--evil"] {
        let out = Command::new(bin)
            .current_dir(&bom_repo)
            .args(["--diff-base", bad])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for bad `--diff-base {bad}`, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let missing_ref = Command::new(bin)
        .current_dir(&bom_repo)
        .args(["--diff-base", "no-such-branch-xyz"])
        .output()
        .unwrap();
    assert_eq!(missing_ref.status.code(), Some(1));

    // 4. `--only` / `--skip` typo warnings, `--check --all` / `--check --diff` warning suppression,
    //    `--max-arg-length Infinity` / `0`, JSON task metadata (`access`, `files`, `truncated`),
    //    and selection-aware empty messages (`no changed files found.`).
    fs::write(
        bom_repo.join("staged.json"),
        r#"{
  "lint": { "files": "*.txt", "check": "sh -c 'echo count=$#' sh" },
  "fmt": { "files": "*.txt", "fix": "sh -c 'true' sh", "check": "sh -c 'true' sh" }
}"#,
    )
    .unwrap();
    run_git(&bom_repo, &["add", "staged.json"]);
    run_git(&bom_repo, &["commit", "-m", "add config"]);

    // `--check --all` suppresses spurious backup data-loss warning and reports rich JSON fields.
    let check_all = Command::new(bin)
        .current_dir(&bom_repo)
        .args([
            "--check",
            "--all",
            "--format",
            "json",
            "--max-arg-length",
            "Infinity",
        ])
        .output()
        .unwrap();
    assert!(check_all.status.success());
    let ca_json: serde_json::Value = serde_json::from_slice(&check_all.stdout).unwrap();
    assert!(
        ca_json["warnings"].as_array().unwrap().is_empty(),
        "expected no backup warning on --check --all: {ca_json}"
    );
    assert_eq!(ca_json["tasks"][0]["access"], "check");
    assert_eq!(ca_json["tasks"][0]["files"], serde_json::json!(["a.txt"]));
    assert_eq!(ca_json["tasks"][0]["commands"][0]["truncated"], false);

    // Unmatched `--only` / `--skip` selector warns clearly.
    let typo = Command::new(bin)
        .current_dir(&bom_repo)
        .args([
            "--all", "--only", "lint", "--skip", "typoo", "--format", "json",
        ])
        .output()
        .unwrap();
    assert!(typo.status.success());
    let typo_json: serde_json::Value = serde_json::from_slice(&typo.stdout).unwrap();
    assert!(
        typo_json["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("typoo")),
        "expected unmatched --skip warning: {typo_json}"
    );

    // Empty diff prints `no changed files found.` instead of `no staged files found.`.
    let empty_diff = Command::new(bin)
        .current_dir(&bom_repo)
        .args(["--check", "--diff", "HEAD..HEAD"])
        .output()
        .unwrap();
    assert!(empty_diff.status.success());
    let ed_err = String::from_utf8_lossy(&empty_diff.stderr);
    assert!(
        ed_err.contains("no changed files found."),
        "expected selection-aware message: {ed_err}"
    );
    assert!(
        !ed_err.contains("Skipping backup"),
        "expected no backup warning on --check --diff: {ed_err}"
    );

    // 5. Relative `GIT_DIR=../.git` + `GIT_WORK_TREE=..` from a subdirectory succeeds.
    let sub = bom_repo.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("s.txt"), "hi\n").unwrap();
    run_git(&bom_repo, &["add", "sub/s.txt"]);
    let rel_git = Command::new(bin)
        .current_dir(&sub)
        .env("GIT_DIR", "../.git")
        .env("GIT_WORK_TREE", "..")
        .args(["--check", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        rel_git.status.success(),
        "relative GIT_DIR/GIT_WORK_TREE failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&rel_git.stdout),
        String::from_utf8_lossy(&rel_git.stderr)
    );
    let rg_json: serde_json::Value = serde_json::from_slice(&rel_git.stdout).unwrap();
    assert_eq!(rg_json["status"], "success");

    // 6. GitHub reporter: fail-fast cancelled sibling emits NO `::error` annotation, and dry-run
    //    prints `waits for:`.
    let gh_repo = temp_repo("p10-github");
    fs::write(
        gh_repo.join("staged.json"),
        r#"{
  "fast-fail": { "files": "*.a", "check": "sh -c 'sleep 0.1; echo real-err >&2; exit 1'" },
  "slow-sibling": { "files": "*.b", "check": "sh -c 'sleep 10'" },
  "fixer": { "files": "*.c", "fix": "sh -c 'true'" },
  "checker": { "files": "*.c", "check": "sh -c 'true'" }
}"#,
    )
    .unwrap();
    fs::write(gh_repo.join("one.a"), "a\n").unwrap();
    fs::write(gh_repo.join("two.b"), "b\n").unwrap();
    fs::write(gh_repo.join("three.c"), "c\n").unwrap();
    run_git(
        &gh_repo,
        &["add", "staged.json", "one.a", "two.b", "three.c"],
    );

    let gh_dry = Command::new(bin)
        .current_dir(&gh_repo)
        .args(["--dry-run", "--format", "github", "--only", "fixer,checker"])
        .output()
        .unwrap();
    assert!(gh_dry.status.success());
    let gh_dry_out = String::from_utf8_lossy(&gh_dry.stdout);
    assert!(
        gh_dry_out.contains("waits for: fixer"),
        "expected waits for in github plan:\n{gh_dry_out}"
    );

    let gh_fail = Command::new(bin)
        .current_dir(&gh_repo)
        .args([
            "--format",
            "github",
            "--concurrent",
            "2",
            "--only",
            "fast-fail,slow-sibling",
        ])
        .output()
        .unwrap();
    assert!(!gh_fail.status.success());
    let gh_out = String::from_utf8_lossy(&gh_fail.stdout);
    let error_lines: Vec<&str> = gh_out
        .lines()
        .filter(|line| line.starts_with("::error "))
        .collect();
    assert_eq!(
        error_lines.len(),
        1,
        "expected exactly 1 ::error annotation (not for cancelled sibling):\n{gh_out}"
    );
    assert!(error_lines[0].contains("real-err"), "{error_lines:?}");

    let _ = fs::remove_dir_all(&bom_repo);
    let _ = fs::remove_dir_all(&gh_repo);
}

#[cfg(unix)]
#[test]
fn codex_r1_cli_regressions() {
    use std::io::Write as _;
    use std::process::Stdio;
    use std::time::Duration;

    let bin = env!("CARGO_BIN_EXE_staged");

    // 1. P2 #6: Relative `GIT_DIR=.git GIT_WORK_TREE=.` with `--cwd sub --diff-base=HEAD`
    //    succeeds, and relative `GIT_DIR=../.git GIT_WORK_TREE=..` from a subdirectory succeeds
    //    for a configured `git status` task (both default and with `--repo-root ..`).
    let git_env_repo = temp_repo("r1-rel-git-env");
    fs::create_dir_all(git_env_repo.join("sub")).unwrap();
    fs::write(
        git_env_repo.join("staged.json"),
        r#"{ "git-check": { "files": "*.txt", "check": "git status --short", "passFiles": false } }"#,
    )
    .unwrap();
    fs::write(git_env_repo.join("sub/a.txt"), "one\n").unwrap();
    run_git(&git_env_repo, &["add", "staged.json", "sub/a.txt"]);
    run_git(&git_env_repo, &["commit", "-q", "-m", "init"]);
    fs::write(git_env_repo.join("sub/a.txt"), "two\n").unwrap();
    run_git(&git_env_repo, &["add", "sub/a.txt"]);

    let cwd_probe = Command::new(bin)
        .current_dir(&git_env_repo)
        .env("GIT_DIR", ".git")
        .env("GIT_WORK_TREE", ".")
        .args([
            "--dry-run",
            "--cwd",
            "sub",
            "--diff-base=HEAD",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        cwd_probe.status.success(),
        "GIT_DIR=.git GIT_WORK_TREE=. with --cwd sub failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&cwd_probe.stdout),
        String::from_utf8_lossy(&cwd_probe.stderr)
    );

    for extra in [&[][..], &["--repo-root", ".."][..]] {
        let task_run = Command::new(bin)
            .current_dir(git_env_repo.join("sub"))
            .env("GIT_DIR", "../.git")
            .env("GIT_WORK_TREE", "..")
            .args(["--check", "--format", "json"])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            task_run.status.success(),
            "relative GIT_DIR=../.git GIT_WORK_TREE=.. with {extra:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&task_run.stdout),
            String::from_utf8_lossy(&task_run.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&task_run.stdout).unwrap();
        assert_eq!(v["status"], "success");
    }
    let _ = fs::remove_dir_all(&git_env_repo);

    // 2. P2 #7: Root-relative `GIT_INDEX_FILE=.git/index` from a subdirectory still discovers a
    //    tracked nested config that also matches `.gitignore`.
    let idx_repo = temp_repo("r1-rel-index-file");
    fs::create_dir_all(idx_repo.join("packages/pkg")).unwrap();
    fs::write(idx_repo.join(".gitignore"), "packages/pkg/staged.json\n").unwrap();
    fs::write(
        idx_repo.join("packages/pkg/staged.json"),
        r#"{ "pkg-rule": { "files": "*.txt", "check": "true" } }"#,
    )
    .unwrap();
    fs::write(idx_repo.join("packages/pkg/a.txt"), "hi\n").unwrap();
    run_git(&idx_repo, &["add", ".gitignore", "packages/pkg/a.txt"]);
    run_git(&idx_repo, &["add", "-f", "packages/pkg/staged.json"]);

    let idx_out = Command::new(bin)
        .current_dir(idx_repo.join("packages/pkg"))
        .env("GIT_INDEX_FILE", ".git/index")
        .args(["--dry-run", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        idx_out.status.success(),
        "root-relative GIT_INDEX_FILE discovery failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&idx_out.stdout),
        String::from_utf8_lossy(&idx_out.stderr)
    );
    let idx_json: serde_json::Value = serde_json::from_slice(&idx_out.stdout).unwrap();
    assert_eq!(
        idx_json["tasks"].as_array().unwrap().len(),
        1,
        "expected tracked gitignored nested config to be discovered: {idx_json}"
    );
    assert_eq!(idx_json["tasks"][0]["label"], "pkg-rule");
    let _ = fs::remove_dir_all(&idx_repo);

    // 3. P2 #8: Merge conflict followed by a broken checkout filter emits JSON error with
    //    `recovery.restored == false`, `recovery.patchPath`, `recovery.conflictedFiles`, and
    //    `recovery.backupRef`.
    let flt_repo = temp_repo("r1-json-conflict-restore-fail");
    let gate_file = flt_repo.join(".break-smudge");
    let smudge_script = flt_repo.join("smudge.sh");
    write_executable(
        &smudge_script,
        &format!(
            "#!/bin/sh\nif [ -f '{}' ]; then echo 'smudge broken' >&2; exit 1; fi\ncat\n",
            gate_file.display()
        ),
    );
    run_git(&flt_repo, &["config", "filter.fragile.clean", "cat"]);
    run_git(&flt_repo, &["config", "filter.fragile.required", "true"]);
    run_git(
        &flt_repo,
        &[
            "config",
            "filter.fragile.smudge",
            &format!("sh '{}'", smudge_script.display()),
        ],
    );
    fs::write(flt_repo.join(".gitattributes"), "*.flt filter=fragile\n").unwrap();
    fs::write(flt_repo.join("a.txt"), "line1\n").unwrap();
    fs::write(flt_repo.join("b.flt"), "clean-flt\n").unwrap();
    fs::write(
        flt_repo.join("staged.json"),
        format!(
            r#"{{ "edit": {{ "files": "*.txt", "fix": "sh -c 'printf \"task-edit\\n\" > a.txt; printf \"dirty-flt\\n\" > b.flt; touch \"{}\"'", "passFiles": false }} }}"#,
            gate_file.display()
        ),
    )
    .unwrap();
    run_git(&flt_repo, &["add", "-A"]);
    run_git(&flt_repo, &["commit", "-q", "-m", "init"]);

    // Partially stage `a.txt` with overlapping staged and unstaged edits; `b.flt` is unmodified
    // until the task dirties it and breaks its smudge filter so merge conflict happens first and
    // rollback then fails restoring `b.flt`.
    fs::write(flt_repo.join("a.txt"), "staged-edit\n").unwrap();
    run_git(&flt_repo, &["add", "a.txt"]);
    fs::write(flt_repo.join("a.txt"), "unstaged-conflict\n").unwrap();

    let flt_out = Command::new(bin)
        .current_dir(&flt_repo)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert_eq!(flt_out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&flt_out.stderr), "");
    let flt_json: serde_json::Value = serde_json::from_slice(&flt_out.stdout).unwrap();
    assert_eq!(flt_json["status"], "error", "{flt_json}");
    let rec = &flt_json["recovery"];
    assert_eq!(
        rec["restored"], false,
        "failed rollback must not claim restored=true: {flt_json}"
    );
    assert_eq!(rec["conflictedFiles"], serde_json::json!(["a.txt"]));
    let patch_path = rec["patchPath"]
        .as_str()
        .expect("patchPath must be present");
    assert!(
        std::path::Path::new(patch_path).is_file(),
        "patch must exist on disk"
    );
    let backup_ref = rec["backupRef"]
        .as_str()
        .expect("backupRef must be preserved on failed rollback");
    assert!(
        backup_ref.starts_with("refs/staged-backup/"),
        "unexpected backupRef: {flt_json}"
    );
    assert!(
        Command::new("git")
            .current_dir(&flt_repo)
            .args(["rev-parse", "--verify", backup_ref])
            .status()
            .unwrap()
            .success(),
        "advertised backupRef {backup_ref} must resolve in Git"
    );
    let _ = fs::remove_dir_all(&flt_repo);

    // 3b. P2 #6: Merge conflict where worktree restores succeed, `read-tree` + `diff-index` both
    //     fail (discarding the backup ref with a CommandFailed error) must report `backupRef: null`
    //     instead of advertising a deleted ref.
    let idx_fail_repo = temp_repo("r2-json-conflict-discarded-backup");
    let break_index_gate = idx_fail_repo.join(".break-index-restore");
    let fake_bin = idx_fail_repo.join(".fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let real_git = String::from_utf8_lossy(
        &Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();
    write_executable(
        &fake_bin.join("git"),
        &format!(
            "#!/bin/sh\nif [ -f '{}' ]; then\n  for arg in \"$@\"; do\n    case \"$arg\" in\n      read-tree|diff-index) echo 'simulated index cmd failure' >&2; exit 1 ;;\n    esac\n  done\nfi\nexec '{}' \"$@\"\n",
            break_index_gate.display(),
            real_git
        ),
    );
    fs::write(idx_fail_repo.join("a.txt"), "line1\n").unwrap();
    fs::write(
        idx_fail_repo.join("staged.json"),
        format!(
            r#"{{ "edit": {{ "files": "*.txt", "fix": "sh -c 'printf \"task-edit\\n\" > a.txt; touch \"{}\"'", "passFiles": false }} }}"#,
            break_index_gate.display()
        ),
    )
    .unwrap();
    run_git(&idx_fail_repo, &["add", "a.txt", "staged.json"]);
    run_git(&idx_fail_repo, &["commit", "-q", "-m", "init"]);
    fs::write(idx_fail_repo.join("a.txt"), "staged-edit\n").unwrap();
    run_git(&idx_fail_repo, &["add", "a.txt"]);
    fs::write(idx_fail_repo.join("a.txt"), "unstaged-conflict\n").unwrap();

    let path_env = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let idx_fail_out = Command::new(bin)
        .current_dir(&idx_fail_repo)
        .env("PATH", &path_env)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert_eq!(idx_fail_out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&idx_fail_out.stderr), "");
    let idx_fail_json: serde_json::Value = serde_json::from_slice(&idx_fail_out.stdout).unwrap();
    assert_eq!(idx_fail_json["status"], "error", "{idx_fail_json}");
    let rec2 = &idx_fail_json["recovery"];
    assert_eq!(rec2["restored"], false, "{idx_fail_json}");
    assert_eq!(rec2["conflictedFiles"], serde_json::json!(["a.txt"]));
    assert!(rec2["patchPath"].as_str().is_some());
    assert!(
        rec2["backupRef"].is_null(),
        "discarded backup ref must NOT be advertised in JSON error recovery: {idx_fail_json}"
    );
    let _ = fs::remove_file(&break_index_gate);
    assert_eq!(
        run_git(&idx_fail_repo, &["for-each-ref", "refs/staged-backup"]).trim(),
        "",
        "backup ref should have been discarded"
    );
    let _ = fs::remove_dir_all(&idx_fail_repo);

    // 4. P2 #9: Nested parallel step in ONE rule emits only 1 `::error` in `--format github`,
    //    while an independent signal death (`kill -9 $$`) still emits `::error`.
    let par_repo = temp_repo("r1-github-parallel-step");
    fs::write(
        par_repo.join("staged.json"),
        r#"{ "*.txt": [["sh -c 'sleep 0.1; echo step-boom >&2; exit 1'", "sh -c 'sleep 10'"]] }"#,
    )
    .unwrap();
    fs::write(par_repo.join("a.txt"), "hi\n").unwrap();
    run_git(&par_repo, &["add", "staged.json", "a.txt"]);

    let par_out = Command::new(bin)
        .current_dir(&par_repo)
        .args(["--format", "github", "--concurrent", "2"])
        .output()
        .unwrap();
    assert_eq!(par_out.status.code(), Some(1));
    let par_stdout = String::from_utf8_lossy(&par_out.stdout);
    let par_errors: Vec<&str> = par_stdout
        .lines()
        .filter(|line| line.starts_with("::error "))
        .collect();
    assert_eq!(
        par_errors.len(),
        1,
        "expected only 1 ::error for nested parallel step:\n{par_stdout}"
    );
    assert!(par_errors[0].contains("step-boom"), "{par_errors:?}");
    assert!(
        par_stdout.contains("(cancelled, "),
        "expected cancelled sibling group:\n{par_stdout}"
    );

    fs::write(
        par_repo.join("staged.json"),
        r#"{ "*.txt": "sh -c 'kill -9 $$'" }"#,
    )
    .unwrap();
    run_git(&par_repo, &["add", "staged.json"]);
    let sig_out = Command::new(bin)
        .current_dir(&par_repo)
        .args(["--format", "github"])
        .output()
        .unwrap();
    assert_eq!(sig_out.status.code(), Some(1));
    let sig_stdout = String::from_utf8_lossy(&sig_out.stdout);
    let sig_errors: Vec<&str> = sig_stdout
        .lines()
        .filter(|line| line.starts_with("::error "))
        .collect();
    assert_eq!(
        sig_errors.len(),
        1,
        "independent signal death must still emit ::error:\n{sig_stdout}"
    );
    assert!(sig_stdout.contains("(killed, "), "{sig_stdout}");
    let _ = fs::remove_dir_all(&par_repo);

    // 5. P3 #12: Split UTF-8 BOM over stdin pipe reaches `--diff-base` validation (exit 2).
    let stdin_repo = temp_repo("r1-split-bom-stdin");
    let mut child = Command::new(bin)
        .current_dir(&stdin_repo)
        .args(["--config", "-", "--diff-base=bad..ref", "--format", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(&[0xEF]).unwrap();
    pipe.flush().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    pipe.write_all(&[0xBB, 0xBF]).unwrap();
    pipe.flush().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    pipe.write_all(b"{\"*.txt\": \"true\"}\n").unwrap();
    pipe.flush().unwrap();
    drop(pipe);
    let stdin_out = child.wait_with_output().unwrap();
    assert_eq!(
        stdin_out.status.code(),
        Some(2),
        "split BOM stdin should reach diff-base validation (exit 2):\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&stdin_out.stdout),
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let _ = fs::remove_dir_all(&stdin_repo);

    // 6. P3 #13: `--quiet` and `--no-quiet` on opposite sides of `init` honor the last flag.
    let quiet_repo = temp_repo("r1-quiet-init-order");
    fs::write(
        quiet_repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .unwrap();
    let unquiet = Command::new(bin)
        .current_dir(&quiet_repo)
        .args(["--quiet", "init", "--no-quiet", "--dry-run", "--from-tools"])
        .output()
        .unwrap();
    assert!(unquiet.status.success());
    assert!(
        !unquiet.stderr.is_empty(),
        "expected stderr preview header when --no-quiet follows --quiet"
    );

    let quieted = Command::new(bin)
        .current_dir(&quiet_repo)
        .args(["--no-quiet", "init", "--quiet", "--dry-run", "--from-tools"])
        .output()
        .unwrap();
    assert!(quieted.status.success());
    assert!(
        quieted.stderr.is_empty(),
        "expected empty stderr when --quiet follows --no-quiet: {}",
        String::from_utf8_lossy(&quieted.stderr)
    );
    let _ = fs::remove_dir_all(&quiet_repo);
}

#[test]
fn pre_1_0_gap_fixes_reserved_dollar_keys_versioned_schema_diff_base_init_and_json_cancel() {
    let bin = env!("CARGO_BIN_EXE_staged");

    // 1. Reserved `$`-prefixed top-level keys are rejected across JSON, TOML, YAML, and JS.
    let repo = temp_repo("gap-reserved-dollar");
    fs::write(repo.join("a.ts"), "export const a = 1;\n").unwrap();
    run_git(&repo, &["add", "a.ts"]);

    let configs: &[(&str, &str)] = &[
        (
            "bad.json",
            r#"{ "$extends": "./base.json", "*.ts": "true" }"#,
        ),
        ("bad.toml", "\"$options\" = \"true\"\n\"*.ts\" = \"true\"\n"),
        ("bad.yaml", "$extends: ./base.yaml\n\"*.ts\": \"true\"\n"),
        (
            "bad.mjs",
            "export default { $extends: './base.mjs', '*.ts': 'true' };\n",
        ),
    ];
    for (name, body) in configs {
        let path = repo.join(name);
        fs::write(&path, body).unwrap();
        let out = Command::new(bin)
            .current_dir(&repo)
            .args(["--config", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "expected {name} to fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("reserved") && stderr.contains("$schema"),
            "expected reserved-key error for {name}, got:\n{stderr}"
        );
    }

    // Dynamic JS config (Node.js bridge) also rejects reserved `$`-prefixed keys.
    if Command::new("node").arg("--version").output().is_ok() {
        let dyn_path = repo.join("bad-dynamic.mjs");
        fs::write(
            &dyn_path,
            "export default { $options: { concurrency: 2 }, '*.ts': (files) => `true ${files.join(' ')}` };\n",
        )
        .unwrap();
        let out = Command::new(bin)
            .current_dir(&repo)
            .args(["--config", dyn_path.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("reserved") && stderr.contains("$schema"),
            "expected reserved-key error from Node bridge, got:\n{stderr}"
        );
    }

    // 2. `staged init` emits a release-tag-pinned `$schema` URL matching CARGO_PKG_VERSION.
    let init_repo = temp_repo("gap-versioned-schema");
    fs::write(init_repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    let init_out = Command::new(bin)
        .current_dir(&init_repo)
        .args(["init", "--dry-run", "--from-tools", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let init_json: serde_json::Value = serde_json::from_slice(&init_out.stdout).unwrap();
    let expected_schema = format!(
        "https://raw.githubusercontent.com/afonsojramos/staged-rs/staged-cli-v{}/schema.json",
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(init_json["config"]["$schema"], expected_schema);

    // 3. `staged --diff-base init` fails with exit 2 instead of treating `init` as a Git ref,
    //    while `staged --diff-base=init` still targets a literal ref named `init`.
    run_git(&repo, &["commit", "-m", "initial"]);
    let db_init = Command::new(bin)
        .current_dir(&repo)
        .args(["--diff-base", "init"])
        .output()
        .unwrap();
    assert_eq!(
        db_init.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&db_init.stderr)
    );
    assert!(
        String::from_utf8_lossy(&db_init.stderr)
            .contains("flag `--diff-base` cannot be used with `staged init`")
    );

    let db_init_json = Command::new(bin)
        .current_dir(&repo)
        .args(["--diff-base", "init", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(db_init_json.status.code(), Some(2));
    assert_eq!(db_init_json.stderr, b"");
    let db_json: serde_json::Value = serde_json::from_slice(&db_init_json.stdout).unwrap();
    assert_eq!(db_json["mode"], "init");
    assert_eq!(db_json["status"], "error");

    let db_eq_init = Command::new(bin)
        .current_dir(&repo)
        .args(["--diff-base=init"])
        .output()
        .unwrap();
    let db_eq_stderr = String::from_utf8_lossy(&db_eq_init.stderr);
    assert_eq!(db_eq_init.status.code(), Some(1), "stderr: {db_eq_stderr}");
    assert!(
        db_eq_stderr.contains("diff base `init` does not resolve to a commit"),
        "expected diff-base ref resolution error for `--diff-base=init`, got:\n{db_eq_stderr}"
    );

    // 4. Parse-error JSON flag and mode detection: missing option values must not swallow
    //    `--format`, `--` stops option scanning, and negated/clustered flags report `mode: "run"`.
    for argv in [
        &["--config", "--format=json"][..],
        &["--config", "--format", "json"][..],
        &["-c", "init", "--format=json", "--bogus"][..],
        &["-qc", "init", "--format=json", "--bogus"][..],
        &["--dry-run", "--no-dry-run", "--format=json", "--bogus"][..],
    ] {
        let out = Command::new(bin)
            .current_dir(&repo)
            .args(argv)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "argv={argv:?}");
        assert_eq!(
            out.stderr,
            b"",
            "expected empty stderr for JSON parse error {argv:?}, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "expected valid JSON on stdout for {argv:?} ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
        assert_eq!(err_json["mode"], "run", "argv={argv:?}");
        assert_eq!(err_json["status"], "error", "argv={argv:?}");
    }

    let after_dd = Command::new(bin)
        .current_dir(&repo)
        .args(["--config", "--", "--format=json"])
        .output()
        .unwrap();
    assert_eq!(after_dd.status.code(), Some(2));
    assert_eq!(
        after_dd.stdout,
        b"",
        "expected no JSON stdout when `--format=json` follows `--`: {}",
        String::from_utf8_lossy(&after_dd.stdout)
    );
    assert_ne!(after_dd.stderr, b"");

    // 5. Monomorphic `--format json` cancellation on `mode: "run"` while producer holds stdin
    //    open (zero EOF race and deterministic handler-readiness synchronization via >pipe-buf
    //    leading JSON whitespace).
    #[cfg(unix)]
    {
        use std::io::{Read as _, Write as _};
        use std::process::Stdio;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let mut child = Command::new(bin)
            .current_dir(&repo)
            .args(["--config", "-", "--all", "--format", "json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout_pipe = child.stdout.take().unwrap();
        let mut stderr_pipe = child.stderr.take().unwrap();

        let (drained_tx, drained_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            // 256 KiB exceeds the 64 KiB kernel pipe buffer on Linux and macOS, so `write_all`
            // cannot complete until `staged` has installed its signal handler and started reading
            // `-c -`. Keep `stdin` open until `release_rx` fires so EOF cannot race SIGINT.
            let spaces = vec![b' '; 256 * 1024];
            let _ = stdin.write_all(&spaces);
            let _ = stdin.flush();
            let _ = drained_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(15));
            drop(stdin);
        });
        let stdout_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });

        drained_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("staged did not start reading stdin within 10s");
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        unsafe {
            libc::kill(pid, libc::SIGINT);
        }

        // Wait bounded time while keeping `stdin` open so `CancellableFd` must wake on SIGINT.
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = release_tx.send(());
                let _ = writer.join();
                panic!("staged did not exit promptly after SIGINT with open stdin pipe");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let _ = release_tx.send(());
        writer.join().unwrap();
        let stdout = stdout_reader.join().unwrap();
        let stderr = stderr_reader.join().unwrap();

        assert_eq!(
            status.code(),
            Some(130),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(stderr, b"");
        let cancel_json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(cancel_json["schemaVersion"], 1);
        assert_eq!(cancel_json["mode"], "run");
        assert_eq!(cancel_json["status"], "cancelled");
        assert_eq!(cancel_json["selection"], "all");
        assert!(cancel_json["durationMs"].is_u64());
        assert!(cancel_json["modifiedFiles"].is_array());
        assert!(cancel_json["tasks"].is_array());
        assert!(cancel_json["warnings"].is_array());
    }

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&init_repo);
}
