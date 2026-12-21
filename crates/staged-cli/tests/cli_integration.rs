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
#[cfg(unix)]
#[test]
fn git_commit_only_and_commit_all_hook_honor_git_index_file() {
    use std::os::unix::fs::PermissionsExt;

    let repo = temp_repo("hook-index-file");
    let bin = env!("CARGO_BIN_EXE_staged");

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
    let mut perms = fs::metadata(&hook_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook_path, perms).unwrap();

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
"*" = "sh -c 'for f in \"$@\"; do sed \"s/v0/v1/\" \"$f\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; done' sh"
"*.ts" = "sh -c 'for f in \"$@\"; do sed \"s/v1/v2/\" \"$f\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; done' sh"
"#,
    )
    .unwrap();
    fs::create_dir_all(repo.join("packages/app")).unwrap();
    fs::write(repo.join("packages/app/index.ts"), "base\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    fs::write(repo.join("packages/app/index.ts"), "v0\n").unwrap();
    run_git(&repo, &["add", "packages/app/index.ts"]);

    // Run `staged` from inside `packages/app` with no explicit `--config`.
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

#[cfg(unix)]
fn write_executable(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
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
#[cfg(unix)]
#[test]
fn commit_only_leaves_no_diff_after_task_fixes() {
    use std::os::unix::fs::PermissionsExt;

    let repo = temp_repo("commit-only-index");
    let bin = env!("CARGO_BIN_EXE_staged");
    fs::write(
        repo.join(".stagedrc.json"),
        r#"{ "*.ts": "sh -c 'for f in \"$@\"; do sed \"s/raw/FORMATTED/\" \"$f\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; done' sh" }"#,
    )
    .unwrap();
    fs::write(repo.join("a.ts"), "init\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    let hook_path = repo.join(".git/hooks/pre-commit");
    fs::write(&hook_path, format!("#!/bin/sh\nexec \"{bin}\"\n")).unwrap();
    fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(repo.join("a.ts"), "raw-a\n").unwrap();
    run_git(&repo, &["commit", "-m", "only a", "a.ts"]);

    assert_eq!(run_git(&repo, &["show", "HEAD:a.ts"]), "FORMATTED-a\n");
    assert_eq!(run_git(&repo, &["show", ":a.ts"]), "FORMATTED-a\n");
    assert_eq!(run_git(&repo, &["status", "--porcelain"]), "");

    let _ = fs::remove_dir_all(&repo);
}

/// Covers standalone lint-staged 17 CLI parity: `--all`, `package.yaml`, single-value brace
/// rewriting with warning, empty config rejection, `--quiet` still reporting task error output,
/// and `↓` lines for skipped commands.
#[cfg(unix)]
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
#[cfg(unix)]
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
