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
