//! Process-level concurrency and interruption tests, modelled on lint-staged#1877's
//! `git-worktree-backups` suite: nested runs across worktrees, hard-killed runs, and
//! termination signals.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use staged_core::git::inspect::RepoLock;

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
        let control = unique_dir(&format!("{}-control", label.replace(' ', "-")));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&control).unwrap();
        // Canonicalize so macOS `/var` -> `/private/var` matches `git rev-parse --show-toplevel`.
        let root = fs::canonicalize(&root).unwrap();
        let control = fs::canonicalize(&control).unwrap();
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
        self.config_for(name, "README.md", script)
    }

    /// Write an executable script and a JSON config that runs it for files matching `pattern`.
    fn config_for(&self, name: &str, pattern: &str, script: &str) -> PathBuf {
        let script_path = self.control.join(format!("{name}.sh"));
        fs::write(&script_path, format!("#!/bin/sh\nset -e\n{script}\n")).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();

        let config_path = self.control.join(format!("{name}.json"));
        let config = format!(r#"{{ "{pattern}": "sh {}" }}"#, script_path.display());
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

fn wait_for(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_exit(child: &mut Child, what: &str) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("{what} did not exit");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn send(pid: i32, signal: libc::c_int) {
    // SAFETY: `kill` has no memory-safety preconditions.
    let rc = unsafe { libc::kill(pid, signal) };
    assert_eq!(rc, 0, "kill({pid}, {signal}) failed");
}

const TERMINATION_SIGNALS: [(libc::c_int, &str); 3] = [
    (libc::SIGINT, "int"),
    (libc::SIGTERM, "term"),
    (libc::SIGHUP, "hup"),
];

/// SIGINT, SIGTERM, and SIGHUP all cancel the run: tasks are killed and the original index and
/// working tree are restored instead of being left hidden.
#[test]
fn termination_signals_cancel_and_restore_the_original_state() {
    for (signal, name) in TERMINATION_SIGNALS {
        let fx = Fixture::new(&format!("signal-{name}"));
        prepare_partial(&fx.root, "main");

        let started = fx.control.join("started");
        let slow = fx.config_running("slow", &format!("touch {}\nsleep 30", started.display()));
        let mut command = Command::new(BIN);
        command
            .current_dir(&fx.root)
            .arg("--config")
            .arg(&slow)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // staged keeps signals it inherits as ignored, so a test runner started under `nohup`
        // would otherwise see SIGHUP ignored.
        // SAFETY: `signal` is async-signal-safe, so it may run between `fork` and `exec`.
        unsafe {
            command.pre_exec(|| {
                for (signal, _) in TERMINATION_SIGNALS {
                    libc::signal(signal, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();

        wait_for(&started, "task to start");
        send(i32::try_from(child.id()).unwrap(), signal);
        let status = wait_for_exit(&mut child, "staged");

        assert_eq!(status.code(), Some(130), "SIG{name}: {status:?}");
        assert_restored(&fx.root, "main");
        assert!(fx.backup_refs().is_empty(), "{:?}", fx.backup_refs());
    }
}

/// A signal ignored by the parent stays ignored: under `nohup`, a hangup must not abort the
/// commit.
#[test]
fn ignored_sighup_stays_ignored() {
    let fx = Fixture::new("nohup");
    prepare_partial(&fx.root, "main");

    let started = fx.control.join("started");
    let go = fx.control.join("go");
    let gated = fx.config_running(
        "gated",
        &format!(
            "touch {started}\nwhile [ ! -f {go} ]; do sleep 0.02; done",
            started = started.display(),
            go = go.display(),
        ),
    );
    let mut child = Command::new("sh")
        .current_dir(&fx.root)
        .args(["-c", r#"trap '' HUP; exec "$0" --config "$1""#, BIN])
        .arg(&gated)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    wait_for(&started, "task to start");
    send(i32::try_from(child.id()).unwrap(), libc::SIGHUP);
    thread::sleep(Duration::from_millis(200));
    fs::write(&go, "").unwrap();

    let status = wait_for_exit(&mut child, "staged");
    assert!(status.success(), "{status:?}");
    assert_restored(&fx.root, "main");
}

/// Under `git commit -i`, Git hands the hook its own `.git/index.lock` as `GIT_INDEX_FILE` and
/// deletes it when a signal hits the process group. Rollback must restore the working tree
/// without re-creating that file, which would block every later `git add`.
#[test]
fn signals_during_a_commit_hook_leave_no_stale_index_lock() {
    for (signal, name) in TERMINATION_SIGNALS {
        let fx = Fixture::new(&format!("hook-{name}"));
        fs::write(fx.root.join("other.txt"), "base\n").unwrap();
        git(&fx.root, &["add", "other.txt"]);
        git(&fx.root, &["commit", "-q", "-m", "other"]);
        // other.txt is partially staged, so the run hides its unstaged line.
        fs::write(fx.root.join("other.txt"), "staged other\n").unwrap();
        git(&fx.root, &["add", "other.txt"]);
        fs::write(fx.root.join("other.txt"), "staged other\nunstaged other\n").unwrap();
        fs::write(fx.root.join("README.md"), "edited\n").unwrap();

        let started = fx.control.join("started");
        let slow = fx.config_running("slow", &format!("touch {}\nsleep 30", started.display()));
        let hook = fx.root.join(".git/hooks/pre-commit");
        fs::write(
            &hook,
            format!("#!/bin/sh\nexec {BIN} --config {}\n", slow.display()),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

        let mut commit = Command::new("git")
            .current_dir(&fx.root)
            .args(["commit", "-q", "-i", "README.md", "-m", "signalled"])
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for(&started, "hook task to start");
        let group = i32::try_from(commit.id()).unwrap();
        send(-group, signal);
        let status = wait_for_exit(&mut commit, "git commit");
        assert!(!status.success(), "SIG{name}: the commit must not complete");

        // `staged` outlives Git; it holds the run lock until its rollback is done.
        let git_dir = fx.root.join(".git");
        let deadline = Instant::now() + Duration::from_secs(15);
        while RepoLock::acquire(&git_dir).is_err() {
            assert!(
                Instant::now() < deadline,
                "SIG{name}: staged never finished"
            );
            thread::sleep(Duration::from_millis(20));
        }

        assert!(
            !git_dir.join("index.lock").exists(),
            "SIG{name}: rollback re-created Git's index.lock"
        );
        assert_eq!(
            fs::read_to_string(fx.root.join("other.txt")).unwrap(),
            "staged other\nunstaged other\n",
            "SIG{name}"
        );
        assert_eq!(git(&fx.root, &["show", ":other.txt"]), "staged other\n");
        assert_eq!(git(&fx.root, &["show", ":README.md"]), "base\n");
        git(&fx.root, &["add", "README.md"]);
        assert!(fx.backup_refs().is_empty(), "{:?}", fx.backup_refs());
    }
}

fn write_hook(root: &Path, body: &str) {
    let hook = root.join(".git/hooks/pre-commit");
    fs::write(&hook, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
}

fn wait_for_run_lock(root: &Path, what: &str) {
    let git_dir = root.join(".git");
    let deadline = Instant::now() + Duration::from_secs(15);
    while RepoLock::acquire(&git_dir).is_err() {
        assert!(Instant::now() < deadline, "{what}: staged never finished");
        thread::sleep(Duration::from_millis(20));
    }
}

/// When only Git dies (an IDE cancelling `git commit -i`), Git deletes the `.git/index.lock` it
/// passed as `GIT_INDEX_FILE` while staged keeps running. Staging task changes into that path
/// afterwards would re-create the lock file, so staged must fail without writing it.
#[test]
fn git_dropping_its_index_mid_run_fails_without_recreating_it() {
    for (mode, flags) in [("no-stash", "--no-stash"), ("default", "")] {
        let fx = Fixture::new(&format!("git-killed-{mode}"));
        fs::write(fx.root.join("README.md"), "edited\n").unwrap();

        let started = fx.control.join("started");
        let go = fx.control.join("go");
        let gated = fx.config_running(
            "gated",
            &format!(
                "touch {started}\nwhile [ ! -f {go} ]; do sleep 0.02; done\nprintf 'linted\\n' >> \"$1\"",
                started = started.display(),
                go = go.display(),
            ),
        );
        write_hook(
            &fx.root,
            &format!("exec {BIN} {flags} --config {}", gated.display()),
        );

        let mut commit = Command::new("git")
            .current_dir(&fx.root)
            .args(["commit", "-q", "-i", "README.md", "-m", "cancelled"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for(&started, "hook task to start");
        send(i32::try_from(commit.id()).unwrap(), libc::SIGTERM);
        let status = wait_for_exit(&mut commit, "git commit");
        assert!(!status.success(), "{mode}: the commit must not complete");

        fs::write(&go, "").unwrap();
        wait_for_run_lock(&fx.root, mode);

        assert!(
            !fx.root.join(".git/index.lock").exists(),
            "{mode}: staged re-created Git's index.lock"
        );
        git(&fx.root, &["add", "README.md"]);
        assert!(fx.backup_refs().is_empty(), "{:?}", fx.backup_refs());
    }
}

/// A plain `git commit` passes `GIT_INDEX_FILE=.git/index`, relative to the top of the worktree.
/// A hook that changes into a package directory must still read Git's index and run its tasks.
#[test]
fn hook_running_from_a_subdirectory_reads_gits_index() {
    let fx = Fixture::new("hook-subdir");
    fs::create_dir_all(fx.root.join("pkg")).unwrap();
    fs::write(fx.root.join("pkg/a.txt"), "raw\n").unwrap();
    git(&fx.root, &["add", "pkg/a.txt"]);

    let lint = fx.config_for("lint", "*.txt", "printf 'linted\\n' >> \"$1\"");
    write_hook(
        &fx.root,
        &format!("cd pkg && exec {BIN} --config {}", lint.display()),
    );
    git(&fx.root, &["commit", "-q", "-m", "from subdir"]);

    assert_eq!(git(&fx.root, &["show", "HEAD:pkg/a.txt"]), "raw\nlinted\n");
}

/// Recovery hints print paths as data on their own line, never inside a shell command: a
/// repository path with a space (macOS names duplicates `app copy`) must not turn into an
/// `rm -r` of a sibling directory.
#[test]
fn conflict_hints_never_build_shell_commands_from_paths() {
    for revert in [true, false] {
        let fx = Fixture::new("app copy");
        fs::write(fx.root.join("README.md"), "staged\n").unwrap();
        git(&fx.root, &["add", "README.md"]);
        fs::write(fx.root.join("README.md"), "unstaged\n").unwrap();

        // The task rewrites the line the unstaged edit also changed, so the merge conflicts.
        let fix = fx.config_running(
            "fix",
            r#"sed 's/staged/FIXED/' "$1" > "$1.tmp" && mv "$1.tmp" "$1""#,
        );
        let mut command = Command::new(BIN);
        command.current_dir(&fx.root).arg("--config").arg(&fix);
        if !revert {
            command.arg("--no-revert");
        }
        let out = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(!stderr.contains("rm "), "revert={revert}: {stderr}");

        let patch = fx.root.join(".git/staged-unstaged.patch");
        if revert {
            assert!(
                stderr
                    .lines()
                    .any(|line| line.trim() == patch.to_string_lossy()),
                "{stderr}"
            );
            assert!(fx.backup_refs().is_empty(), "{:?}", fx.backup_refs());
            assert!(!stderr.contains("update-ref"), "{stderr}");
            assert_eq!(
                fs::read_to_string(fx.root.join("README.md")).unwrap(),
                "unstaged\n"
            );
        } else {
            let refs = fx.backup_refs();
            assert_eq!(refs.len(), 1, "{refs:?}");
            assert!(
                stderr.contains(&format!("git update-ref -d {}", refs[0])),
                "{stderr}"
            );
            let mut lines = stderr.lines().map(str::trim);
            lines
                .find(|line| line.ends_with("delete this directory:"))
                .expect("backup directory hint");
            let backup_dir = lines.next().expect("backup directory line");
            assert!(Path::new(backup_dir).is_dir(), "{backup_dir}");
            assert!(backup_dir.contains("app copy"), "{backup_dir}");
        }
    }
}
