//! Process-level concurrency and interruption tests, modelled on lint-staged#1877's
//! `git-worktree-backups` suite: nested runs across worktrees, hard-killed runs, and
//! termination signals.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const BIN: &str = env!("CARGO_BIN_EXE_staged");

fn unique_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "staged-cli-concurrency-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {} failed in {}: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository plus a scratch directory for configs, scripts, and markers. Everything is
/// removed on drop, including linked worktrees.
struct Fixture {
    root: PathBuf,
    control: PathBuf,
    extra_dirs: Vec<PathBuf>,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = unique_dir(label);
        let control = unique_dir(&format!("{label}-control"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&control).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("README.md"), "base\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        Self {
            root,
            control,
            extra_dirs: Vec::new(),
        }
    }

    fn add_worktree(&mut self, label: &str) -> PathBuf {
        let dir = unique_dir(label);
        git(
            &self.root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                &dir.to_string_lossy(),
                "HEAD",
            ],
        );
        self.extra_dirs.push(dir.clone());
        dir
    }

    /// Write an executable script and a JSON config that runs it for `README.md`.
    fn config_running(&self, name: &str, script: &str) -> PathBuf {
        let script_path = self.control.join(format!("{name}.sh"));
        fs::write(&script_path, format!("#!/bin/sh\nset -e\n{script}\n")).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();

        let config_path = self.control.join(format!("{name}.json"));
        let config = format!(r#"{{ "README.md": "sh {}" }}"#, script_path.display());
        fs::write(&config_path, config).unwrap();
        config_path
    }

    fn backup_refs(&self) -> Vec<String> {
        git(
            &self.root,
            &["for-each-ref", "--format=%(refname)", "refs/staged-backup/"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    fn stash_list(&self) -> Vec<String> {
        git(&self.root, &["stash", "list", "--format=%H"])
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for dir in &self.extra_dirs {
            let _ = fs::remove_dir_all(dir);
        }
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_dir_all(&self.control);
    }
}

fn prepare_partial(dir: &Path, name: &str) {
    fs::write(dir.join("README.md"), format!("staged {name}\n")).unwrap();
    git(dir, &["add", "README.md"]);
    fs::write(
        dir.join("README.md"),
        format!("staged {name}\nunstaged {name}\n"),
    )
    .unwrap();
    fs::write(dir.join("draft.txt"), format!("untracked {name}\n")).unwrap();
}

fn assert_restored(dir: &Path, name: &str) {
    assert_eq!(
        git(dir, &["show", ":README.md"]),
        format!("staged {name}\n")
    );
    assert_eq!(
        fs::read_to_string(dir.join("README.md")).unwrap(),
        format!("staged {name}\nunstaged {name}\n")
    );
    assert_eq!(
        fs::read_to_string(dir.join("draft.txt")).unwrap(),
        format!("untracked {name}\n")
    );
}

fn run_staged(cwd: &Path, config: &Path) -> std::process::Output {
    Command::new(BIN)
        .current_dir(cwd)
        .arg("--config")
        .arg(config)
        .output()
        .unwrap()
}

fn assert_success(out: &std::process::Output) {
    assert!(
        out.status.success(),
        "staged failed ({:?}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Port of lint-staged's "keeps backups separate between multiple worktrees when running
/// concurrently": a task in the first worktree runs `staged` in a second worktree, whose task
/// pushes a stash in the main worktree before either run cleans up.
#[test]
fn nested_runs_in_two_worktrees_keep_backups_and_stashes_separate() {
    let mut fx = Fixture::new("nested");

    fs::write(fx.root.join("README.md"), "before staged\n").unwrap();
    git(&fx.root, &["stash", "push", "-q"]);
    let original_stash = fx.stash_list();

    let first = fx.add_worktree("nested-first");
    let second = fx.add_worktree("nested-second");
    prepare_partial(&first, "first");
    prepare_partial(&second, "second");

    let root = fx.root.display().to_string();
    let control = fx.control.display().to_string();
    let inner = fx.config_running(
        "inner",
        &format!(
            "git -C {root} for-each-ref --format='%(refname)' refs/staged-backup/ > {control}/refs-during\n\
             git -C {root} stash list --format=%H > {control}/stashes-during\n\
             printf 'during staged\\n' > {root}/README.md\n\
             git -C {root} stash push -q\n\
             git -C {root} rev-parse refs/stash > {control}/new-stash"
        ),
    );
    let outer = fx.config_running(
        "outer",
        &format!(
            "git -C {root} for-each-ref --format='%(refname)' refs/staged-backup/ > {control}/refs-outer\n\
             {BIN} --config {inner} --cwd {second}",
            inner = inner.display(),
            second = second.display(),
        ),
    );

    assert_success(&run_staged(&first, &outer));

    let read = |name: &str| fs::read_to_string(fx.control.join(name)).unwrap();
    let outer_refs: Vec<String> = read("refs-outer").lines().map(str::to_owned).collect();
    let nested_refs: Vec<String> = read("refs-during").lines().map(str::to_owned).collect();
    assert_eq!(outer_refs.len(), 1, "{outer_refs:?}");
    assert_eq!(nested_refs.len(), 2, "{nested_refs:?}");
    assert!(nested_refs.contains(&outer_refs[0]));
    assert_eq!(
        read("stashes-during").lines().collect::<Vec<_>>(),
        original_stash,
        "backups must never enter the shared stash list"
    );

    assert_restored(&first, "first");
    assert_restored(&second, "second");
    assert!(fx.backup_refs().is_empty(), "{:?}", fx.backup_refs());
    assert_eq!(
        fx.stash_list(),
        vec![
            read("new-stash").trim().to_owned(),
            original_stash[0].clone()
        ]
    );
}

/// Port of lint-staged's "allows restoring a backup in another worktree after an interrupted
/// run": the task SIGKILLs `staged` while unstaged changes are hidden. The backup ref survives,
/// `git stash apply --index <ref>` restores the exact index and working tree in a clean
/// worktree, and the dead run's lock does not block the next run.
#[test]
fn hard_killed_run_leaves_a_stash_compatible_backup_and_no_lock() {
    let mut fx = Fixture::new("killed");
    prepare_partial(&fx.root, "main");

    // `staged` spawns the task's shell directly, so `$PPID` is the `staged` process.
    let kill = fx.config_running("kill", "kill -9 \"$PPID\"\nsleep 1");
    let out = run_staged(&fx.root, &kill);
    assert_eq!(
        out.status.code(),
        None,
        "expected SIGKILL, got {:?}",
        out.status
    );

    // Unstaged changes are still hidden because the run never got to restore them.
    assert_eq!(
        fs::read_to_string(fx.root.join("README.md")).unwrap(),
        "staged main\n"
    );
    let refs = fx.backup_refs();
    assert_eq!(refs.len(), 1, "{refs:?}");

    let recovery = fx.add_worktree("killed-recovery");
    git(&recovery, &["stash", "apply", "-q", "--index", &refs[0]]);
    assert_eq!(git(&recovery, &["show", ":README.md"]), "staged main\n");
    assert_eq!(
        fs::read_to_string(recovery.join("README.md")).unwrap(),
        "staged main\nunstaged main\n"
    );

    // The OS released the dead run's lock; the next run proceeds immediately.
    let noop = fx.config_running("noop", "true");
    assert_success(&run_staged(&fx.root, &noop));
}

/// SIGTERM (and SIGHUP) cancel the run like Ctrl+C: tasks are killed and the original index and
/// working tree are restored instead of being left hidden.
#[test]
fn sigterm_cancels_and_restores_the_original_state() {
    let fx = Fixture::new("sigterm");
    prepare_partial(&fx.root, "main");

    let started = fx.control.join("started");
    let slow = fx.config_running("slow", &format!("touch {}\nsleep 30", started.display()));
    let mut child = Command::new(BIN)
        .current_dir(&fx.root)
        .arg("--config")
        .arg(&slow)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    while !started.exists() {
        assert!(Instant::now() < deadline, "task never started");
        thread::sleep(Duration::from_millis(10));
    }
    let signalled = Instant::now();
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());

    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if signalled.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            panic!("staged did not exit after SIGTERM");
        }
        thread::sleep(Duration::from_millis(20));
    };

    assert_eq!(status.code(), Some(130), "{status:?}");
    assert_restored(&fx.root, "main");
    assert!(fx.backup_refs().is_empty(), "{:?}", fx.backup_refs());
}
