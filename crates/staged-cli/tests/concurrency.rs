//! Process-level concurrency and interruption tests, modelled on lint-staged#1877's
//! `git-worktree-backups` suite: nested runs across worktrees, hard-killed runs, and
//! termination signals.
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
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

    fn run_dirs(&self) -> Vec<PathBuf> {
        fs::read_dir(self.root.join(".git"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with("staged-run-")
            })
            .collect()
    }

    fn assert_no_leftovers(&self) {
        assert_eq!(self.backup_refs(), Vec::<String>::new());
        let left: Vec<_> = self
            .run_dirs()
            .iter()
            .map(|dir| {
                fs::read_dir(dir)
                    .unwrap()
                    .flatten()
                    .map(|entry| entry.path())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(left, Vec::<Vec<PathBuf>>::new());
    }

    /// Runs after a killed run say nothing, and the last of `runs` deletes what it left.
    fn assert_silent_cleanup(&self, runs: usize) {
        let noop = self.config_running("noop", "true");
        for _ in 0..runs {
            assert_ne!(self.run_dirs(), Vec::<PathBuf>::new());
            let out = run_staged(&self.root, &noop);
            assert_success(&out);
            assert!(!stderr(&out).contains("earlier run"), "{}", stderr(&out));
        }
        self.assert_no_leftovers();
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

    // The OS released the dead run's lock. The next run puts the hidden edits back, and keeps
    // the backup once more because the killed run's tasks could still be writing.
    let noop = fx.config_running("noop", "true");
    let out = run_staged(&fx.root, &noop);
    assert_success(&out);
    assert!(
        stderr(&out).contains("Restored the unstaged changes it had hidden: README.md"),
        "{}",
        stderr(&out)
    );
    assert_restored(&fx.root, "main");
    assert_eq!(fx.backup_refs(), refs);

    fx.assert_silent_cleanup(1);
    assert_restored(&fx.root, "main");
}

/// Run `staged` with a task that runs `script` and then kills it with SIGKILL.
fn run_killed(fx: &Fixture, script: &str, args: &[&str]) {
    let config = fx.config_running("killed", &format!("{script}\nkill -9 \"$PPID\"\nsleep 1"));
    let out = Command::new(BIN)
        .current_dir(&fx.root)
        .args(args)
        .arg("--config")
        .arg(&config)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        None,
        "expected SIGKILL: {}",
        stderr(&out)
    );
}

#[test]
fn killed_run_without_a_backup_ref_is_restored() {
    let fx = Fixture::new("killed-no-stash");
    prepare_partial(&fx.root, "main");
    run_killed(&fx, "true", &["--no-stash"]);
    assert_eq!(read(&fx, "README.md"), "staged main\n");
    assert_eq!(fx.backup_refs(), Vec::<String>::new());

    let noop = fx.config_running("noop", "true");
    let out = run_staged(&fx.root, &noop);
    assert_success(&out);
    assert!(stderr(&out).contains("README.md"), "{}", stderr(&out));
    assert_restored(&fx.root, "main");
    fx.assert_silent_cleanup(1);
}

/// Commit `other.txt`, stage `README.md`, and leave a visible unstaged edit in `other.txt`.
fn prepare_visible_edit(fx: &Fixture) {
    fs::write(fx.root.join("other.txt"), "base\n").unwrap();
    git(&fx.root, &["add", "other.txt"]);
    git(&fx.root, &["commit", "-q", "-m", "other"]);
    fs::write(fx.root.join("README.md"), "staged main\n").unwrap();
    git(&fx.root, &["add", "README.md"]);
    fs::write(fx.root.join("other.txt"), "visible edit\n").unwrap();
}

#[test]
fn killed_run_that_left_every_edit_in_place_is_cleaned_up_silently() {
    let fx = Fixture::new("killed-nothing-missing");
    prepare_visible_edit(&fx);
    run_killed(&fx, "true", &[]);
    assert_eq!(fx.backup_refs().len(), 1);

    // Tasks of the killed run can still be writing during the first look.
    fx.assert_silent_cleanup(2);
    assert_eq!(read(&fx, "other.txt"), "visible edit\n");
}

/// The run directory is inside `.git`, so a path can be fine for the file and too long there.
#[test]
fn killed_run_restores_a_file_with_a_very_long_path() {
    let fx = Fixture::new("killed-long-path");
    // The longest path that the system accepts, minus a few bytes.
    let longest = if cfg!(target_os = "macos") {
        1024
    } else {
        4096
    } - 10;
    let mut left = longest - fx.root.as_os_str().len() - 1;
    let mut names = Vec::new();
    while left > 0 {
        let length = if left > 220 { 100 } else { left.min(110) };
        names.push("d".repeat(length));
        left = left.saturating_sub(length + 1);
    }
    let path = names.join("/");
    let file = fx.root.join(&path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "staged\n").unwrap();
    git(&fx.root, &["add", &path]);
    fs::write(&file, "staged\nunstaged\n").unwrap();
    prepare_partial(&fx.root, "main");
    run_killed(&fx, "true", &[]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "staged\n");

    assert_success(&run_staged(&fx.root, &fx.config_running("noop", "true")));
    assert_eq!(fs::read_to_string(&file).unwrap(), "staged\nunstaged\n");
    assert_restored(&fx.root, "main");
}

/// The content of a file after `git add -N` is only on disk, so it needs the backup too.
#[test]
fn a_file_after_git_add_n_is_in_the_backup_of_a_killed_run() {
    let fx = Fixture::new("killed-intent-to-add");
    fs::write(fx.root.join("wip.ts"), "precious\n").unwrap();
    git(&fx.root, &["add", "-N", "wip.ts"]);
    fs::write(fx.root.join("README.md"), "staged\n").unwrap();
    git(&fx.root, &["add", "README.md"]);
    run_killed(&fx, "echo damaged > wip.ts", &[]);
    let refs = fx.backup_refs();
    let backup = git(&fx.root, &["show", &format!("{}:wip.ts", refs[0])]);
    assert_eq!(backup, "precious\n");
    let out = run_staged(&fx.root, &fx.config_running("noop", "true"));
    assert!(
        stderr(&out).contains("Changed files:     wip.ts"),
        "{}",
        stderr(&out)
    );
}

/// Tasks see unstaged edits in files that are not staged. The backup is the only protection when a
/// task is killed halfway through writing one, so the next run must not drop it silently.
#[test]
fn killed_run_that_damaged_a_visible_edit_keeps_its_backup() {
    for hide_another in [false, true] {
        let fx = Fixture::new("killed-visible");
        prepare_visible_edit(&fx);
        if hide_another {
            fs::write(fx.root.join("README.md"), "staged main\nunstaged main\n").unwrap();
        }
        run_killed(&fx, "printf vis > other.txt", &[]);
        let refs = fx.backup_refs();

        let noop = fx.config_running("noop", "true");
        let mut messages = String::new();
        for _ in 0..3 {
            let out = run_staged(&fx.root, &noop);
            assert_success(&out);
            messages += &stderr(&out);
        }
        assert_eq!(
            messages.matches("Changed files:     other.txt").count(),
            1,
            "{messages}"
        );
        assert_eq!(fx.backup_refs(), refs);
        let edit = git(&fx.root, &["show", &format!("{}:other.txt", refs[0])]);
        assert_eq!(edit, "visible edit\n");

        git(&fx.root, &["update-ref", "-d", &refs[0]]);
        assert_success(&run_staged(&fx.root, &noop));
        fx.assert_no_leftovers();
    }
}

/// The edit stays in the backup when its file changed after the kill, whoever changed it. Every
/// run says so until the backup is deleted with the command it prints.
#[test]
fn killed_run_keeps_its_backup_when_the_file_changed_since() {
    for (name, script) in [("task", "echo from-task >> README.md"), ("user", "true")] {
        let fx = Fixture::new(&format!("killed-changed-{name}"));
        prepare_partial(&fx.root, "main");
        run_killed(&fx, script, &[]);
        if name == "user" {
            fs::write(fx.root.join("README.md"), "typed again\n").unwrap();
        }
        let before = read(&fx, "README.md");
        let refs = fx.backup_refs();
        assert_eq!(refs.len(), 1, "{name}: {refs:?}");

        let noop = fx.config_running("noop", "true");
        for _ in 0..2 {
            let out = run_staged(&fx.root, &noop);
            assert_success(&out);
            let stderr = stderr(&out);
            assert!(stderr.contains("Changed files:     README.md"), "{stderr}");
            assert_eq!(read(&fx, "README.md"), before, "{name}");
            assert_eq!(fx.backup_refs(), refs, "{name}");

            // The printed commands work as they are.
            let command = |label: &str| -> Vec<String> {
                let line = stderr
                    .lines()
                    .find_map(|line| line.trim().strip_prefix(label))
                    .unwrap_or_else(|| panic!("{name}: no {label:?} in {stderr}"));
                line.split_whitespace().skip(1).map(str::to_owned).collect()
            };
            let see = command("See the changes:");
            let diff = git(
                &fx.root,
                &see.iter().map(String::as_str).collect::<Vec<_>>(),
            );
            assert!(diff.contains("+unstaged main"), "{name}: {diff}");
            let commit = git(&fx.root, &["rev-parse", &refs[0]]).trim().to_owned();
            assert_eq!(
                command("Delete the backup:"),
                [
                    "update-ref",
                    "--no-deref",
                    "-d",
                    refs[0].as_str(),
                    commit.as_str()
                ]
            );
        }

        let commit = git(&fx.root, &["rev-parse", &refs[0]]).trim().to_owned();
        git(
            &fx.root,
            &["update-ref", "--no-deref", "-d", &refs[0], &commit],
        );
        let out = run_staged(&fx.root, &noop);
        assert_success(&out);
        assert!(!stderr(&out).contains("earlier run"), "{}", stderr(&out));
        assert_eq!(read(&fx, "README.md"), before, "{name}");
        fx.assert_no_leftovers();
    }
}

/// Only the file itself matters: the index and `HEAD` can move on before the next run.
#[test]
fn killed_run_is_restored_after_another_commit() {
    let fx = Fixture::new("killed-commit");
    prepare_partial(&fx.root, "main");
    run_killed(&fx, "true", &[]);
    git(&fx.root, &["commit", "-q", "-m", "without the hook"]);
    fs::write(fx.root.join("new.txt"), "new\n").unwrap();
    git(&fx.root, &["add", "new.txt"]);

    let out = run_staged(&fx.root, &fx.config_for("noop", "*", "true"));
    assert_success(&out);
    assert!(stderr(&out).contains("Restored"), "{}", stderr(&out));
    assert_eq!(read(&fx, "README.md"), "staged main\nunstaged main\n");
}

/// A task can outlive the killed run, and write its result over an edit that was on disk when the
/// next run looked. No kind of edit loses its backup that way.
#[test]
fn an_edit_that_a_late_task_overwrites_is_reported() {
    type Between = fn(&Fixture);
    let cases: [(&str, &str, &[&str], Between); 4] = [
        ("restored", "README.md", &[], |_| {}),
        ("put back by hand", "README.md", &[], |fx| {
            fs::write(fx.root.join("README.md"), "staged main\nunstaged main\n").unwrap();
        }),
        ("visible", "other.txt", &[], |_| {}),
        ("untracked", "draft.txt", &["--hide-all"], |_| {}),
    ];
    for (what, file, args, between) in cases {
        let fx = Fixture::new(&format!("late-task-{}", what.replace(' ', "-")));
        prepare_visible_edit(&fx);
        prepare_partial(&fx.root, "main");
        let edit = read(&fx, file);
        let go = fx.control.join("go");
        let done = fx.control.join("done");
        let late_task = format!(
            "(while ! test -e '{}'; do sleep 0.02; done; echo late > {file}; touch '{}') &",
            go.display(),
            done.display()
        );
        run_killed(&fx, &late_task, args);
        between(&fx);
        let refs = fx.backup_refs();
        let noop = fx.config_running("noop", "true");
        assert_success(&run_staged(&fx.root, &noop));
        assert_eq!(read(&fx, file), edit, "{what}");
        fs::write(&go, "").unwrap();
        wait_for(&done, "the late task");

        let message = stderr(&run_staged(&fx.root, &noop));
        let label = if what == "untracked" {
            "Untracked files:   "
        } else {
            "Changed files:     "
        };
        let line = format!("{label}{file}");
        assert!(message.contains(&line), "{what}: {message}");
        for _ in 0..2 {
            let out = run_staged(&fx.root, &noop);
            assert!(!stderr(&out).contains("earlier run"), "{what}: said twice");
        }
        assert_eq!(fx.backup_refs(), refs, "{what}");
        if what == "untracked" {
            let vaulted = fx.run_dirs()[0].join("untracked-vault/0");
            assert_eq!(fs::read_to_string(vaulted).unwrap(), edit);
        }
    }
}

/// A warning is not an error, and must not turn recovery off.
#[test]
fn git_warnings_do_not_prevent_recovery() {
    let fx = Fixture::new("killed-warning");
    prepare_partial(&fx.root, "main");
    // Deprecated, so every Git command prints a warning.
    git(&fx.root, &["config", "core.fsyncObjectFiles", "true"]);
    run_killed(&fx, "true", &[]);
    assert_success(&run_staged(&fx.root, &fx.config_running("noop", "true")));
    assert_restored(&fx.root, "main");
    fx.assert_silent_cleanup(1);
}

/// The user decides from the message whether to delete the backup, so it names every file.
#[test]
fn the_message_names_missing_and_damaged_edits() {
    let fx = Fixture::new("killed-both");
    prepare_visible_edit(&fx);
    prepare_partial(&fx.root, "main");
    run_killed(
        &fx,
        "echo formatted > README.md; printf vis > other.txt",
        &[],
    );
    let noop = fx.config_running("noop", "true");
    for _ in 0..2 {
        let message = stderr(&run_staged(&fx.root, &noop));
        assert!(
            message.contains("Changed files:     README.md, other.txt"),
            "{message}"
        );
    }
}

/// The message tells the user where hidden untracked files are, so they may copy one back.
#[test]
fn an_untracked_file_that_the_user_copied_back_is_not_restored_again() {
    let fx = Fixture::new("killed-copied-back");
    fs::write(fx.root.join("README.md"), "staged main\n").unwrap();
    git(&fx.root, &["add", "README.md"]);
    fs::write(fx.root.join("draft.txt"), "draft\n").unwrap();
    run_killed(&fx, "true", &["--hide-all"]);
    let vaulted = fx.run_dirs()[0].join("untracked-vault/0");
    fs::copy(vaulted, fx.root.join("draft.txt")).unwrap();
    fx.assert_silent_cleanup(2);
    assert_eq!(read(&fx, "draft.txt"), "draft\n");
}

/// Filters such as Git LFS can take a while. The user may save the file meanwhile.
#[test]
fn a_file_saved_during_the_restore_is_not_overwritten() {
    let fx = Fixture::new("killed-save");
    prepare_partial(&fx.root, "main");
    run_killed(&fx, "true", &[]);
    let save = fx.control.join("save.sh");
    let target = fx.root.join("README.md");
    fs::write(&save, format!("echo typed > '{}'\ncat\n", target.display())).unwrap();
    git(
        &fx.root,
        &[
            "config",
            "filter.save.smudge",
            &format!("sh '{}'", save.display()),
        ],
    );
    let attributes = fx.root.join(".git/info/attributes");
    fs::write(&attributes, "*.md filter=save\n").unwrap();

    let out = run_staged(&fx.root, &fx.config_for("noop", "none", "true"));
    assert!(
        stderr(&out).contains("Changed files:     README.md"),
        "{}",
        stderr(&out)
    );
    assert_eq!(read(&fx, "README.md"), "typed\n");
}

/// Git keeps hiding files after `staged` is killed. The run lock stays held until it is done, so
/// the next run cannot mistake the files that are not hidden yet for a finished recovery.
#[test]
fn the_lock_outlives_a_killed_run_until_git_is_done() {
    let fx = Fixture::new("killed-while-hiding");
    prepare_partial(&fx.root, "main");
    // `git checkout-index` runs this filter for the file it hides, and only there: the content
    // passes through unchanged.
    let started = fx.control.join("started");
    let go = fx.control.join("go");
    let filter = fx.control.join("filter.sh");
    fs::write(
        &filter,
        format!(
            "touch '{}'\nwhile ! test -e '{}'; do sleep 0.02; done\ncat\n",
            started.display(),
            go.display()
        ),
    )
    .unwrap();
    let smudge = format!("sh '{}'", filter.display());
    git(&fx.root, &["config", "filter.slow.smudge", &smudge]);
    fs::write(fx.root.join(".git/info/attributes"), "*.md filter=slow\n").unwrap();

    let noop = fx.config_running("noop", "true");
    let mut child = Command::new(BIN)
        .current_dir(&fx.root)
        .arg("--config")
        .arg(&noop)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&started, "git to hide the file");
    child.kill().unwrap();
    child.wait().unwrap();

    let out = run_staged(&fx.root, &noop);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("staged.lock"), "{}", stderr(&out));
    fs::write(&go, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let out = run_staged(&fx.root, &noop);
        if out.status.success() {
            assert!(stderr(&out).contains("Restored"), "{}", stderr(&out));
            break;
        }
        assert!(Instant::now() < deadline, "{}", stderr(&out));
        thread::sleep(Duration::from_millis(20));
    }
    assert_restored(&fx.root, "main");
}

/// In `git commit -a`, every edit counts as staged, and Git throws its index away when the hook
/// fails. Then the file on disk and the backup have the only copies.
#[test]
fn git_commit_a_keeps_the_only_copy_of_an_edit() {
    for (what, end) in [("filter", "exit 1"), ("killed", "kill -9 $PPID")] {
        let fx = Fixture::new(&format!("commit-a-{what}"));
        let tool = fx.control.join("tool.sh");
        fs::write(&tool, "exec cat\n").unwrap();
        let command = format!("sh '{}'", tool.display());
        git(&fx.root, &["config", "filter.demo.clean", &command]);
        git(&fx.root, &["config", "filter.demo.smudge", &command]);
        git(&fx.root, &["config", "filter.demo.required", "true"]);
        fs::write(fx.root.join(".gitattributes"), "*.bin filter=demo\n").unwrap();
        fs::write(fx.root.join("c.bin"), "base\n").unwrap();
        git(&fx.root, &["add", ".gitattributes", "c.bin"]);
        git(&fx.root, &["commit", "-q", "-m", "filter"]);

        let script = format!("rm '{}'; echo task > c.bin; {end}", tool.display());
        let config = fx.config_running("break", &script);
        let hook = fx.root.join(".git/hooks/pre-commit");
        let run = format!("#!/bin/sh\nexec '{BIN}' --config '{}'\n", config.display());
        write_executable(&hook, &run);
        fs::write(fx.root.join("README.md"), "edited\n").unwrap();
        fs::write(fx.root.join("c.bin"), "only copy\n").unwrap();
        let commit = Command::new("git")
            .current_dir(&fx.root)
            .args(["commit", "-a", "-m", "fails"])
            .output()
            .unwrap();
        assert!(!commit.status.success(), "{what}");
        let message = stderr(&commit);
        assert_eq!(
            message.contains("left c.bin as"),
            what == "filter",
            "{message}"
        );
        assert_eq!(read(&fx, "c.bin"), "task\n", "{what}");

        // The next run tells the user, and its command shows the edit.
        fs::remove_file(&hook).unwrap();
        fs::write(&tool, "exec cat\n").unwrap();
        let noop = fx.config_running("noop", "true");
        let message = stderr(&run_staged(&fx.root, &noop));
        assert!(message.contains("Changed files:     c.bin\n"), "{message}");
        let see = message
            .lines()
            .find_map(|line| line.trim().strip_prefix("See the changes:   git "))
            .unwrap_or_else(|| panic!("{message}"));
        let diff = git(&fx.root, &see.split(' ').collect::<Vec<_>>());
        assert!(diff.contains("+only copy"), "{what}: {diff}");

        // Later runs keep the backup.
        for _ in 0..2 {
            run_staged(&fx.root, &noop);
        }
        let refs = fx.backup_refs();
        assert_eq!(refs.len(), 1, "{what}");
        let kept = git(&fx.root, &["show", &format!("{}:c.bin", refs[0])]);
        assert_eq!(kept, "only copy\n", "{what}");
    }
}

/// When two killed runs hid an edit to the same file, the newer edit is the one that was on disk.
#[test]
fn the_newest_of_several_killed_runs_is_restored() {
    // Run directories have random names, so repeat to see both orders.
    for _ in 0..6 {
        let fx = Fixture::new("killed-twice");
        prepare_partial(&fx.root, "main");
        run_killed(&fx, "true", &[]);
        fs::write(fx.root.join("README.md"), "staged main\nsecond edit\n").unwrap();
        run_killed(&fx, "true", &[]);
        assert_eq!(read(&fx, "README.md"), "staged main\n");

        let noop = fx.config_running("noop", "true");
        assert_success(&run_staged(&fx.root, &noop));
        assert_eq!(read(&fx, "README.md"), "staged main\nsecond edit\n");
        // The first edit is still in its backup.
        assert_success(&run_staged(&fx.root, &noop));
        assert_eq!(fx.backup_refs().len(), 1);
    }
}

/// Damage is no reason to delete a backup or a file.
#[test]
fn damaged_leftovers_are_reported_and_kept() {
    type Damage = fn(&Fixture, &Path);
    let damages: [(&str, &[&str], Damage); 3] = [
        ("state", &["--no-stash", "--hide-all"], |_, run_dir| {
            fs::write(run_dir.join("state"), "").unwrap();
        }),
        ("state with a ref", &[], |_, run_dir| {
            fs::write(run_dir.join("state"), "").unwrap();
        }),
        ("backup index", &["--no-stash"], |_, run_dir| {
            fs::remove_file(run_dir.join("backup.index")).unwrap();
        }),
    ];
    for (what, args, damage) in damages {
        let fx = Fixture::new(&format!("damaged-{}", what.replace(' ', "-")));
        prepare_partial(&fx.root, "main");
        run_killed(&fx, "true", args);
        let run_dirs = fx.run_dirs();
        damage(&fx, &run_dirs[0]);
        let noop = fx.config_running("noop", "true");
        for _ in 0..2 {
            let out = run_staged(&fx.root, &noop);
            assert_success(&out);
            assert!(stderr(&out).contains("earlier run"), "{what}");
            assert_eq!(fx.run_dirs(), run_dirs, "{what}");
            assert_eq!(read(&fx, "README.md"), "staged main\n", "{what}");
        }
    }
}

/// A damaged ref is not a deleted one, which would dismiss the backup.
#[test]
fn a_damaged_ref_does_not_prevent_recovery() {
    let fx = Fixture::new("damaged-ref");
    prepare_partial(&fx.root, "main");
    run_killed(&fx, "true", &[]);
    let name = &fx.backup_refs()[0];
    fs::write(fx.root.join(".git").join(name), "").unwrap();
    assert_success(&run_staged(&fx.root, &fx.config_running("noop", "true")));
    assert_restored(&fx.root, "main");
}

/// Git removes a file before it runs the filter that fails, so files are checked out elsewhere
/// first. The next run tries again.
#[test]
fn a_failed_restore_leaves_the_file_and_is_retried() {
    let fx = Fixture::new("killed-filter");
    prepare_partial(&fx.root, "main");
    run_killed(&fx, "true", &[]);
    // The configuration of the machine can have a filter that works, for example `lfs`.
    git(&fx.root, &["config", "filter.broken.smudge", "false"]);
    git(&fx.root, &["config", "filter.broken.required", "true"]);
    let attributes = fx.root.join(".git/info/attributes");
    fs::write(&attributes, "*.md filter=broken\n").unwrap();

    let noop = fx.config_running("noop", "true");
    let out = run_staged(&fx.root, &noop);
    assert!(stderr(&out).contains("earlier run"), "{}", stderr(&out));
    assert_eq!(read(&fx, "README.md"), "staged main\n");

    fs::remove_file(&attributes).unwrap();
    assert_success(&run_staged(&fx.root, &noop));
    assert_restored(&fx.root, "main");
}

#[test]
fn killed_hide_all_run_restores_deletions_and_untracked_files() {
    let fx = Fixture::new("killed-hide-all");
    fs::write(fx.root.join("deleted.txt"), "base\n").unwrap();
    git(&fx.root, &["add", "deleted.txt"]);
    git(&fx.root, &["commit", "-q", "-m", "deleted"]);
    prepare_partial(&fx.root, "main");
    fs::remove_file(fx.root.join("deleted.txt")).unwrap();
    fs::create_dir_all(fx.root.join("notes/deep")).unwrap();
    fs::write(fx.root.join("notes/deep/a.txt"), "a\n").unwrap();
    std::os::unix::fs::symlink("nowhere", fx.root.join("link")).unwrap();
    run_killed(&fx, "true", &["--hide-all"]);
    assert!(fx.root.join("deleted.txt").exists());
    assert!(!fx.root.join("draft.txt").exists());
    assert!(!fx.root.join("notes").exists());

    let noop = fx.config_running("noop", "true");
    let out = run_staged(&fx.root, &noop);
    assert_success(&out);
    assert!(
        stderr(&out).contains("README.md, deleted.txt, draft.txt, link, notes/deep/a.txt"),
        "{}",
        stderr(&out)
    );
    assert_restored(&fx.root, "main");
    assert!(!fx.root.join("deleted.txt").exists());
    assert_eq!(read(&fx, "notes/deep/a.txt"), "a\n");
    assert_eq!(
        fs::read_link(fx.root.join("link")).unwrap(),
        Path::new("nowhere")
    );
    fx.assert_silent_cleanup(1);
}

#[test]
fn killed_hide_all_run_never_overwrites_a_new_file() {
    let fx = Fixture::new("killed-hide-all-collision");
    prepare_partial(&fx.root, "main");
    run_killed(&fx, "echo new > draft.txt", &["--hide-all"]);

    let noop = fx.config_running("noop", "true");
    let out = run_staged(&fx.root, &noop);
    assert_success(&out);
    let message = stderr(&out);
    assert!(message.contains("had hidden: README.md\n"), "{message}");
    assert!(
        message.contains("Untracked files:   draft.txt"),
        "{message}"
    );
    assert_eq!(read(&fx, "draft.txt"), "new\n");
    let run_dirs = fx.run_dirs();
    assert_eq!(run_dirs.len(), 1, "{run_dirs:?}");
    let vaulted = run_dirs[0].join("untracked-vault/0");
    assert_eq!(fs::read_to_string(&vaulted).unwrap(), "untracked main\n");

    // Once the other file is gone, the next run finishes the job.
    fs::remove_file(fx.root.join("draft.txt")).unwrap();
    assert_success(&run_staged(&fx.root, &noop));
    assert_restored(&fx.root, "main");
    fx.assert_silent_cleanup(1);
}

/// Kill `staged` at a random moment, run it again, and check that no edit is lost: after the
/// second run every file holds its unstaged edit, or the output says that a backup does.
#[test]
fn runs_killed_at_any_moment_lose_nothing() {
    let runs: u64 = std::env::var("STAGED_CRASH_RUNS").map_or(40, |runs| runs.parse().unwrap());
    let files = ["a.txt", "b.txt", "c.txt"];
    let body = |staged: &str, unstaged: &str| format!("{staged}\n1\n2\n3\n4\n5\n{unstaged}");
    let (mut killed, mut restored, mut kept) = (0, 0, 0);
    for run in 0..runs {
        let fx = Fixture::new("killed-anytime");
        for file in files {
            fs::write(fx.root.join(file), body("base", "")).unwrap();
        }
        git(&fx.root, &[&["add"][..], &files].concat());
        git(&fx.root, &["commit", "-q", "-m", "files"]);
        for file in files {
            fs::write(fx.root.join(file), body("staged", "")).unwrap();
        }
        git(&fx.root, &[&["add"][..], &files].concat());
        for file in files {
            fs::write(fx.root.join(file), body("staged", "unstaged\n")).unwrap();
        }
        fs::write(fx.root.join("draft.txt"), "draft\n").unwrap();

        let fixer = fx.config_for(
            "fixer",
            "*.txt",
            "for file in \"$@\"; do printf 'fixed\\n1\\n2\\n3\\n4\\n5\\n' > \"$file\"; done",
        );
        // Git commands and the task outlive the killed process. They inherit this pipe, so it
        // reaches its end once the last of them exits.
        let (mut survivors, inherited) = std::io::pipe().unwrap();
        let inherited_fd = inherited.as_raw_fd();
        let mut command = Command::new(BIN);
        command
            .current_dir(&fx.root)
            .args(if run % 2 == 0 {
                &["--hide-all"][..]
            } else {
                &[]
            })
            .arg("--config")
            .arg(&fixer)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `fcntl` is async-signal-safe, so it may run between `fork` and `exec`.
        unsafe {
            command.pre_exec(move || match libc::fcntl(inherited_fd, libc::F_SETFD, 0) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let mut child = command.spawn().unwrap();
        drop(inherited);
        // Spread the kills over a run, which takes about 25 ms.
        thread::sleep(Duration::from_micros(run * 7919 % 32_000));
        let _ = child.kill();
        killed += usize::from(child.wait().unwrap().code().is_none());
        let noop = fx.config_running("noop", "true");
        let mut wait_for_survivors = || survivors.read_to_end(&mut Vec::new()).unwrap();
        let mut stderr = String::new();
        if run % 3 == 0 {
            wait_for_survivors();
        } else {
            // Retry at once, while Git or the task of the killed run may still be busy. This run
            // may fail, because the lock or Git's own lock is still held.
            stderr += &self::stderr(&run_staged(&fx.root, &noop));
            wait_for_survivors();
        }
        // A backup goes when every edit was there twice, and at least once after a restore.
        for _ in 0..3 {
            let out = run_staged(&fx.root, &noop);
            assert_success(&out);
            stderr += &self::stderr(&out);
            if fx.run_dirs().is_empty() || stderr.contains("Its backup has") {
                break;
            }
        }
        restored += usize::from(stderr.contains("Restored the unstaged"));
        if stderr.contains("Its backup has") {
            kept += 1;
            let refs = fx.backup_refs();
            assert_eq!(refs.len(), 1, "run {run}: {stderr}");
            for file in files {
                let backup = git(&fx.root, &["show", &format!("{}:{file}", refs[0])]);
                assert_eq!(backup, body("staged", "unstaged\n"), "run {run}: {stderr}");
            }
            let untracked = fs::read_to_string(fx.root.join("draft.txt"));
            assert_eq!(untracked.unwrap(), "draft\n", "run {run}: {stderr}");
        } else {
            for file in files {
                let text = read(&fx, file);
                assert!(
                    text == body("staged", "unstaged\n") || text == body("fixed", "unstaged\n"),
                    "run {run} lost the edit in {file}: {text:?}\n{stderr}"
                );
            }
            assert_eq!(read(&fx, "draft.txt"), "draft\n", "run {run}: {stderr}");
            fx.assert_no_leftovers();
        }
    }
    eprintln!("{killed} of {runs} runs killed, {restored} restored, {kept} kept");
    assert!(killed > 0, "no run was killed");
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn read(fx: &Fixture, name: &str) -> String {
    fs::read_to_string(fx.root.join(name)).unwrap()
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

/// The program wrote its process ID into this file.
fn assert_program_is_gone(pid: &Path) {
    let pid: libc::pid_t = fs::read_to_string(pid).unwrap().trim().parse().unwrap();
    // After it ended, somebody still has to collect its status.
    let deadline = Instant::now() + Duration::from_secs(20);
    // SAFETY: signal 0 only checks whether the process exists.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "process {pid} still runs");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Like a command, code of a config ends together with every program that it started, before the
/// files come back.
#[test]
fn a_signal_ends_the_code_of_a_config() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }
    let run = "import { execSync, spawn } from 'node:child_process';\n\
               const later = 'echo $$ > \"$STARTED.new\"; mv \"$STARTED.new\" \"$STARTED\"; \
               sleep 60; echo generated > README.md';\n";
    for (name, rules) in [
        (
            "function",
            "export default { '*.md': () => execSync(later, { stdio: 'inherit' }) };",
        ),
        (
            "task",
            "export default { '*.md': { title: 'x', task: () =>\n\
             new Promise((resume) => spawn(later, { shell: true }).on('exit', resume)) } };",
        ),
        // The run waits for it, because it could still fail.
        (
            "timer",
            "setTimeout(() => spawn(later, { shell: true }), 200);\nsetInterval(() => {}, 1000);\n\
             export default { '*.md': 'true' };",
        ),
        (
            "load",
            "spawn(later, { shell: true });\nawait new Promise(() => setInterval(() => {}, 1000));\n\
             export default {};",
        ),
    ] {
        let fx = Fixture::new(&format!("config-{name}"));
        prepare_partial(&fx.root, "main");
        let config = fx.control.join("config.mjs");
        fs::write(&config, format!("{run}{rules}")).unwrap();
        let started = fx.control.join("started");
        let mut child = Command::new(BIN)
            .current_dir(&fx.root)
            .env("STARTED", &started)
            .arg("--config")
            .arg(&config)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for(&started, "code to start");
        send(i32::try_from(child.id()).unwrap(), libc::SIGTERM);
        let status = wait_for_exit(&mut child, "staged");
        assert!(!status.success(), "{name}: {status:?}");
        assert_program_is_gone(&started);
        assert_restored(&fx.root, "main");
        assert!(fx.backup_refs().is_empty(), "{:?}", fx.backup_refs());
    }
}

/// A program that a config started can still write when somebody asks it to end. That has to be
/// over before the files come back, however the run ends.
#[test]
fn programs_of_a_config_end_before_the_files_come_back() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }
    let start = "import { spawn } from 'node:child_process';\n\
                 const save = `trap 'cat README.md > \"$SEEN\"; echo generated > README.md; exit' TERM;\n\
                 echo $$ > \"$STARTED.new\"; mv \"$STARTED.new\" \"$STARTED\"; \
                 while true; do sleep 0.01; done`;\n\
                 const start = () => spawn(save, { shell: true, stdio: 'ignore' }).unref();\n\
                 const wait = 'sh -c \"while [ ! -f $STARTED ]; do sleep 0.01; done\"';\n";
    for (name, rules) in [
        ("passes", "return wait;"),
        ("fails", "return [wait, 'false'];"),
        (
            "throws",
            "setTimeout(() => { throw new Error('late'); }, 50); return [wait, 'sleep 0.2'];",
        ),
    ] {
        let fx = Fixture::new(&format!("programs-{name}"));
        prepare_partial(&fx.root, "main");
        let config = fx.control.join("config.mjs");
        let rules = format!("export default {{ '*.md': () => {{ start(); {rules} }} }};");
        fs::write(&config, format!("{start}{rules}")).unwrap();
        let started = fx.control.join("started");
        let seen = fx.control.join("seen");
        let out = Command::new(BIN)
            .current_dir(&fx.root)
            .env("STARTED", &started)
            .env("SEEN", &seen)
            .arg("--config")
            .arg(&config)
            .output()
            .unwrap();
        assert_program_is_gone(&started);
        assert_restored(&fx.root, "main");
        // When it is too slow to react, it gets killed. Otherwise it wrote before the files came
        // back, so that what it wrote counts like the change of a task, and does not fit to the
        // unstaged changes.
        let seen = fs::read_to_string(seen).ok();
        let is_expected = matches!(seen.as_deref(), None | Some("staged main\n"));
        assert!(is_expected, "{name}: {seen:?}");
        let is_failure = name != "passes" || seen.is_some();
        assert_eq!(
            !out.status.success(),
            is_failure,
            "{name}: {}",
            stderr(&out)
        );
    }
}

/// The user hears where the unstaged changes are when nothing brings them back.
#[test]
fn a_late_error_does_not_hide_how_to_recover() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }
    let config_text = "export default { '*.md': () => {\n\
                       setTimeout(() => { throw new Error('late failure'); }, 50);\n\
                       return `sh -c 'sleep 0.2; echo generated > README.md'`; } };";
    for args in [["--no-revert"], ["--no-stash"]] {
        let fx = Fixture::new("late-error");
        prepare_partial(&fx.root, "main");
        let config = fx.control.join("config.mjs");
        fs::write(&config, config_text).unwrap();
        let out = Command::new(BIN)
            .current_dir(&fx.root)
            .args(args)
            .arg("--config")
            .arg(&config)
            .output()
            .unwrap();
        let text = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{text}");
        assert!(text.contains("late failure"), "{text}");
        assert!(text.contains("failed after it loaded"), "{text}");
        let patch = text.lines().find(|line| line.contains(".git/"));
        let patch = fs::read_to_string(patch.expect(&text).trim()).unwrap();
        assert!(patch.contains("unstaged main"), "{patch}");
    }
}

/// The same when a command fails while other code still runs.
#[test]
fn code_of_a_config_does_not_change_files_after_a_rollback() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }
    let fx = Fixture::new("config-rollback");
    prepare_partial(&fx.root, "main");
    let config = fx.control.join("config.mjs");
    let text = "import { spawn } from 'node:child_process';\n\
                export default { '*.md': () => {\n\
                spawn('sleep 0.5; echo generated > README.md', { shell: true });\nreturn 'false'; } };";
    fs::write(&config, text).unwrap();
    let out = run_staged(&fx.root, &config);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    thread::sleep(Duration::from_millis(800));
    assert_restored(&fx.root, "main");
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
        write_executable(
            &hook,
            &format!("#!/bin/sh\nexec {BIN} --config {}\n", slow.display()),
        );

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
        wait_for_run_lock(&fx.root, &format!("SIG{name}"));

        assert!(
            !fx.root.join(".git/index.lock").exists(),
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

/// Write an executable script from a child process so sibling test threads calling `fork()`
/// never transiently inherit a writable FD on the script and cause Linux `ETXTBSY`.
fn write_executable(path: &Path, body: &str) {
    use std::io::Write as _;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod +x \"$1\"", "--"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

fn write_hook(root: &Path, body: &str) {
    let hook = root.join(".git/hooks/pre-commit");
    write_executable(&hook, &format!("#!/bin/sh\n{body}\n"));
}

fn wait_for_run_lock(root: &Path, what: &str) {
    let lock = fs::File::options()
        .create(true)
        .read(true)
        .append(true)
        .open(root.join(".git/staged.lock"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while let Err(error) = lock.try_lock() {
        assert!(
            matches!(error, fs::TryLockError::WouldBlock) && Instant::now() < deadline,
            "{what}: staged never finished: {error}"
        );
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

/// A `PATH` with this script as `git`. It finds the real one with `PATH=${PATH#*:}`.
fn path_with_git(bin: &Path, wrapper: &str) -> String {
    write_executable(&bin.join("git"), wrapper);
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

/// `staged` with `wrapper` as `git`, in a process group of its own, as in a terminal. SIGINT has its
/// default meaning, also when the tests run in the background of a shell.
fn staged_in_terminal(fx: &Fixture, wrapper: &str, script: &str, flags: &[&str]) -> Command {
    use std::os::unix::process::CommandExt as _;

    let wrapper = format!("#!/bin/sh\nPATH=${{PATH#*:}}\n{wrapper}");
    let mut command = Command::new(BIN);
    command
        .current_dir(&fx.root)
        .env("PATH", path_with_git(&fx.control.join("bin"), &wrapper))
        .arg("--config")
        .arg(fx.config_running("task", script))
        .args(flags)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // SAFETY: `signal` can run between `fork` and `exec`.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        });
    }
    command
}

/// How a run looks to the user when it is over.
#[derive(Debug, PartialEq)]
struct End {
    code: Option<i32>,
    file: String,
    staged: String,
    backups: usize,
    run_dirs: usize,
    is_locked: bool,
}

/// Runs a task for a partially staged file. Somebody presses Ctrl+C when the Git command with the
/// number `at` after the task starts, or when it is done. Returns `None` when there are not that many.
fn run_with_ctrl_c(script: &str, flags: &[&str], at: usize, when: &str) -> Option<End> {
    let fx = Fixture::new("ctrl-c");
    let lines = "1\n2\n3\n4\n5\n";
    fs::write(fx.root.join("README.md"), lines).unwrap();
    git(&fx.root, &["commit", "-qam", "lines"]);
    let staged = lines.replace('1', "staged");
    fs::write(fx.root.join("README.md"), &staged).unwrap();
    git(&fx.root, &["add", "README.md"]);
    fs::write(fx.root.join("README.md"), staged.replace('3', "mine")).unwrap();

    // The parent of the command is `staged`, which leads the group.
    let wrapper = format!(
        "test -e .git/ran || exec git \"$@\"
        number=1
        until mkdir .git/ran/$number 2> /dev/null; do number=$((number + 1)); done
        press() {{ touch .git/pressed; kill -s INT -- -$PPID; sleep 0.02; }}
        test $number-{when} != {at}-start || press
        git \"$@\"
        code=$?
        test $number-{when} != {at}-done || press
        exit $code"
    );
    let script = format!("{script}\nmkdir .git/ran\nexit $code");
    let out = staged_in_terminal(&fx, &wrapper, &script, flags)
        .output()
        .unwrap();
    let stderr = stderr(&out);
    assert!(
        !stderr.contains("git command failed"),
        "{script}, {flags:?}, command {at}, {when}: {stderr}"
    );
    (at == 0 || fx.root.join(".git/pressed").exists()).then(|| End {
        code: out.status.code(),
        file: read(&fx, "README.md"),
        staged: git(&fx.root, &["show", ":README.md"]),
        backups: fx.backup_refs().len(),
        run_dirs: fx.run_dirs().len(),
        is_locked: fx.root.join(".git/index.lock").exists(),
    })
}

/// Ctrl+C in a terminal goes to the whole process group. When a run ends, it needs each of its Git
/// commands, so the end has to be the same as without the signal.
#[test]
fn ctrl_c_does_not_change_how_a_run_ends() {
    let passes = "code=0; echo task >> \"$1\"";
    let fails = "code=1; echo task >> \"$1\"";
    let overlaps = "code=0; printf 'staged\\n2\\ntask\\n4\\n5\\n' > \"$1\"";
    let cases = [
        (passes, &[][..]),
        (passes, &["--no-stash"]),
        (passes, &["--fail-on-changes"]),
        (fails, &[]),
        (fails, &["--no-revert"]),
        (overlaps, &[]),
        (overlaps, &["--no-revert"]),
    ];
    thread::scope(|scope| {
        for (script, flags) in cases {
            scope.spawn(move || {
                let expected = run_with_ctrl_c(script, flags, 0, "never").unwrap();
                for when in ["start", "done"] {
                    let mut commands = 0;
                    while let Some(end) = run_with_ctrl_c(script, flags, commands + 1, when) {
                        commands += 1;
                        let case = format!("{script}, {flags:?}, command {commands}, {when}");
                        assert_eq!(end, expected, "{case}");
                    }
                    assert!(
                        commands >= 4,
                        "{script}, {flags:?}: only {commands} commands"
                    );
                }
            });
        }
    });
}

/// Three signals end a command that hangs, and one does not. The run hangs in a merge, in `git add`,
/// or in a filter that the rollback needs more than once.
#[test]
fn more_signals_end_a_git_command_that_hangs() {
    for (hangs, script) in [
        ("merge-file", "echo task >> \"$1\""),
        ("clean", "echo task >> \"$1\""),
        ("smudge", "echo task >> \"$1\"; touch .git/ran; exit 1"),
    ] {
        let fx = Fixture::new("hanging-git");
        let clean =
            "test ! -e .git/adds || test -e .git/hangs || { touch .git/hangs; sleep 60; }; cat";
        let smudge = "test ! -e .git/ran || { touch .git/hangs; sleep 60; }; cat";
        let mut wrapper = "case \"$*\" in *'add --pathspec'*) touch .git/adds ;; esac; git \"$@\"";
        if hangs == "merge-file" {
            wrapper = "case \"$*\" in *merge-file*) touch .git/hangs; sleep 60 ;; esac; git \"$@\"";
        } else {
            use_filter(&fx.root, clean, smudge);
        }
        let (staged, mine) = prepare_mergeable(&fx.root);
        let mut run = staged_in_terminal(&fx, wrapper, script, &[])
            .stdout(Stdio::null())
            .stderr(fs::File::create(fx.control.join("stderr")).unwrap())
            .spawn()
            .unwrap();
        wait_for(&fx.root.join(".git/hangs"), hangs);
        let has_lock = fx.root.join(".git/index.lock").exists();
        assert_eq!(has_lock, hangs == "clean", "{hangs}");
        let group = i32::try_from(run.id()).unwrap();
        let press = || {
            send(-group, libc::SIGINT);
            thread::sleep(Duration::from_millis(100));
        };
        press();
        // Git still needs time to delete its lock when it has already hung for long.
        thread::sleep(Duration::from_millis(2500));
        assert!(
            run.try_wait().unwrap().is_none(),
            "{hangs}: one signal ended it"
        );
        press();
        press();
        let status = wait_for_exit(&mut run, hangs);
        let stderr = fs::read_to_string(fx.control.join("stderr")).unwrap();
        assert_eq!(status.code(), Some(1), "{hangs}: {stderr}");
        assert!(stderr.contains("was killed"), "{hangs}: {stderr}");
        assert!(!fx.root.join(".git/index.lock").exists(), "{hangs}");
        if hangs == "smudge" {
            // The backup has the unstaged edit, and the next run restores it.
            assert!(stderr.contains("could not restore README.md"), "{stderr}");
            assert_eq!(fx.backup_refs().len(), 1, "{stderr}");
        } else {
            assert_eq!(read(&fx, "README.md"), mine, "{stderr}");
        }
        assert_eq!(git(&fx.root, &["show", ":README.md"]), staged, "{stderr}");
    }
}

/// A staged edit in the first line of `README.md` and an unstaged one in the third. A task can append
/// something without a conflict.
fn prepare_mergeable(root: &Path) -> (String, String) {
    let staged = "staged\n2\n3\n4\n5\n".to_owned();
    fs::write(root.join("README.md"), &staged).unwrap();
    git(root, &["add", "README.md"]);
    let mine = staged.replace('3', "mine");
    fs::write(root.join("README.md"), &mine).unwrap();
    (staged, mine)
}

/// Filter all Markdown files of a repository.
fn use_filter(root: &Path, clean: &str, smudge: &str) {
    git(root, &["config", "filter.test.clean", clean]);
    git(root, &["config", "filter.test.smudge", smudge]);
    git(root, &["config", "filter.test.required", "true"]);
    fs::write(root.join(".git/info/attributes"), "*.md filter=test\n").unwrap();
}

/// A new pseudo terminal: what the user types into, and what programs read from.
fn open_terminal() -> (fs::File, OwnedFd) {
    let (mut keyboard, mut terminal) = (-1, -1);
    // SAFETY: `openpty` opens two files that nobody else owns.
    unsafe {
        let result = libc::openpty(
            &raw mut keyboard,
            &raw mut terminal,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        assert_eq!(result, 0);
        let keyboard = OwnedFd::from_raw_fd(keyboard);
        (keyboard.into(), OwnedFd::from_raw_fd(terminal))
    }
}

/// A filter can ask for a passphrase. The system only lets the foreground group of the terminal read
/// from it, and stops the others.
#[test]
fn a_filter_can_ask_in_the_terminal() {
    let fx = Fixture::new("asking-filter");
    let clean = "test ! -e .git/ran || test -e .git/answer || {
        read -r answer < /dev/tty; echo \"$answer\" > .git/answer; }; cat";
    use_filter(&fx.root, clean, "cat");
    let (staged, mine) = prepare_mergeable(&fx.root);

    let (mut keyboard, terminal) = open_terminal();
    let mut command = Command::new(BIN);
    command
        .current_dir(&fx.root)
        .arg("--config")
        .arg(fx.config_running("task", "echo task >> \"$1\"; touch .git/ran"))
        .stdout(Stdio::null())
        .stderr(fs::File::create(fx.control.join("stderr")).unwrap());
    let terminal_fd = terminal.as_raw_fd();
    // SAFETY: `setsid` and `ioctl` can run between `fork` and `exec`.
    unsafe {
        command.pre_exec(move || {
            #[allow(clippy::useless_conversion)]
            let tiocsctty = libc::TIOCSCTTY.into();
            if libc::setsid() == -1 || libc::ioctl(terminal_fd, tiocsctty, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut run = command.spawn().unwrap();
    // On macOS, the first process of a terminal only exits when somebody has read all output, here the
    // echo of the answer.
    let mut screen = keyboard.try_clone().unwrap();
    thread::spawn(move || std::io::copy(&mut screen, &mut std::io::sink()));
    keyboard.write_all(b"secret\n").unwrap();
    wait_for(&fx.root.join(".git/answer"), "the filter to get its answer");
    let status = wait_for_exit(&mut run, "staged with a filter that asks");
    let stderr = fs::read_to_string(fx.control.join("stderr")).unwrap();
    assert!(status.success(), "{stderr}");
    assert_eq!(read(&fx, ".git/answer"), "secret\n");
    assert_eq!(read(&fx, "README.md"), format!("{mine}task\n"), "{stderr}");
    let index = git(&fx.root, &["show", ":README.md"]);
    assert_eq!(index, format!("{staged}task\n"), "{stderr}");
    assert!(!fx.root.join(".git/index.lock").exists());
}

/// How a `script` makes Git's index disappear: right away, or before or after the next time that
/// `staged` compares the files with it.
const DROPS: [&str; 3] = [
    "rm \"$GIT_INDEX_FILE\"",
    "touch .git/drop-before",
    "touch .git/drop-after",
];

/// Runs `staged` with the index that `git commit -i` passes to a hook. Git deletes it when its commit
/// dies, which `script` does with one of [`DROPS`].
fn run_with_git_index(fx: &Fixture, script: &str, flags: &[&str]) -> Output {
    let index = fx.root.join(".git/index.lock");
    fs::copy(fx.root.join(".git/index"), &index).unwrap();
    let bin = fx.control.join("bin");
    let wrapper = "#!/bin/sh
        PATH=${PATH#*:}
        drop() {
            case \"$when $*\" in
                'drop-before '*'add --pathspec'*) test ! -e .git/drop-add || rm -f .git/index.lock ;;
                *'diff --name-only'*) test ! -e \".git/$when\" || rm -f .git/index.lock ;;
            esac
        }
        when=drop-before; drop \"$@\"
        git \"$@\"
        code=$?
        when=drop-after; drop \"$@\"
        case \"$*\" in *'diff --cached --quiet') test ! -e .git/drop-late || rm -f .git/index.lock ;; esac
        exit $code";
    let path = path_with_git(&bin, wrapper);
    let out = Command::new(BIN)
        .current_dir(&fx.root)
        .env("GIT_INDEX_FILE", &index)
        .env("PATH", path)
        .arg("--config")
        .arg(fx.config_running("task", script))
        .args(flags)
        .output()
        .unwrap();
    assert!(!index.exists(), "staged re-created Git's index.lock");
    out
}

/// Without its index, Git finds no changes. What a task changed in a file with hidden edits has to
/// stay all the same when the run does not revert.
#[test]
fn a_dropped_index_does_not_hide_what_the_tasks_changed() {
    let base = "1\n2\n3\n4\n5\n";
    let staged = base.replace('1', "staged");
    let mine = staged.replace('4', "mine");
    let appends = "echo task >> \"$1\"";
    let overlaps = "printf 'staged\\n2\\n3\\ntask\\n5\\n' > \"$1\"";
    let with_task = format!("{mine}task\n");
    let only_task = staged.replace('4', "task");
    // Also while `git add` runs, which must not bring the index back.
    for drops in DROPS.into_iter().chain(["touch .git/drop-add"]) {
        for (flags, script, expected, is_back) in [
            (&[][..], appends, &mine, true),
            (&["--no-revert"], appends, &with_task, true),
            (&["--no-stash"], appends, &with_task, true),
            (&["--no-revert"], overlaps, &only_task, false),
        ] {
            let fx = Fixture::new("dropped-index");
            fs::write(fx.root.join("README.md"), base).unwrap();
            git(&fx.root, &["commit", "-qam", "lines"]);
            fs::write(fx.root.join("README.md"), &staged).unwrap();
            git(&fx.root, &["add", "README.md"]);
            fs::write(fx.root.join("README.md"), &mine).unwrap();

            let out = run_with_git_index(&fx, &format!("{script}\n{drops}"), flags);
            let stderr = format!("{flags:?}, {drops}: {}", stderr(&out));
            assert_eq!(out.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains("its commit was aborted"), "{stderr}");
            assert_eq!(read(&fx, "README.md"), *expected, "{stderr}");
            // The user learns where an edit is that cannot come back.
            assert_eq!(!stderr.contains("Merge conflict"), is_back, "{stderr}");
            assert_eq!(fx.backup_refs().is_empty(), is_back, "{stderr}");
        }
    }
}

/// Git can also drop its index when the hidden edits are back already. A second merge would find the
/// deleted file, and report a conflict with an edit that is in its place.
#[test]
fn an_index_that_is_dropped_late_causes_no_conflict() {
    for flags in [&["--no-revert"][..], &["--no-stash"], &[]] {
        let fx = Fixture::new("dropped-late");
        fs::write(fx.root.join("README.md"), "staged\n").unwrap();
        fs::write(fx.root.join("other.txt"), "staged\n").unwrap();
        git(&fx.root, &["add", "README.md", "other.txt"]);
        fs::remove_file(fx.root.join("other.txt")).unwrap();

        let script = "echo task >> \"$1\"; touch .git/drop-late";
        let out = run_with_git_index(&fx, script, flags);
        let stderr = format!("{flags:?}: {}", stderr(&out));
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("its commit was aborted"), "{stderr}");
        assert!(!stderr.contains("Merge conflict"), "{stderr}");
        assert!(!fx.root.join("other.txt").exists(), "{stderr}");
        assert!(fx.backup_refs().is_empty(), "{stderr}");
        assert!(fx.run_dirs().is_empty(), "{stderr}");
        let expected = if flags.is_empty() {
            "staged\n"
        } else {
            "staged\ntask\n"
        };
        assert_eq!(read(&fx, "README.md"), expected, "{stderr}");
    }
}

/// Git runs this hook when it writes any index, also the copy in the backup. After the commit is dead,
/// the hook must not run for that.
#[test]
fn a_dropped_index_runs_no_hook_for_its_copy() {
    let fx = Fixture::new("dropped-hook");
    prepare_partial(&fx.root, "main");
    let hook = fx.root.join(".git/hooks/post-index-change");
    write_executable(
        &hook,
        "#!/bin/sh\ntest ! -e .git/dropped || echo ran >> .git/hook.log\n",
    );
    let script = format!("{}; touch .git/dropped", DROPS[0]);
    let out = run_with_git_index(&fx, &script, &["--no-revert"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(!fx.root.join(".git/hook.log").exists());
    assert_restored(&fx.root, "main");
}

/// The changes of the task stay, and are not staged into an index that is gone. When they would not be
/// staged anyway, the run says nothing about the index.
#[test]
fn a_failed_task_keeps_its_changes_when_git_drops_its_index() {
    for drops in DROPS {
        for (flag, says_so) in [("--no-revert", true), ("--fail-on-changes", false)] {
            let fx = Fixture::new("dropped-and-failed");
            fs::write(fx.root.join("README.md"), "1\n2\n3\n4\n").unwrap();
            git(&fx.root, &["add", "README.md"]);
            fs::write(fx.root.join("README.md"), "mine\n2\n3\n4\n").unwrap();
            let script = format!("echo task >> \"$1\"\n{drops}\nexit 1");
            let out = run_with_git_index(&fx, &script, &[flag]);
            let stderr = format!("{flag}, {drops}: {}", stderr(&out));
            assert_eq!(out.status.code(), Some(1), "{stderr}");
            assert_eq!(read(&fx, "README.md"), "mine\n2\n3\n4\ntask\n", "{stderr}");
            assert_eq!(
                stderr.contains("its commit was aborted"),
                says_so,
                "{stderr}"
            );
            assert!(fx.backup_refs().is_empty(), "{stderr}");
        }
    }
}

fn stage_readme(fx: &Fixture) {
    fs::write(fx.root.join("README.md"), "staged\n").unwrap();
    git(&fx.root, &["add", "README.md"]);
}

/// Runs `staged` for a commit whose temporary index has this path, with `wrapper` as `git`.
fn run_for_index(fx: &Fixture, index: &Path, wrapper: &str, script: &str) -> Output {
    staged_for_index(fx, index, wrapper, script)
        .output()
        .unwrap()
}

fn staged_for_index(fx: &Fixture, index: &Path, wrapper: &str, script: &str) -> Command {
    let wrapper = format!("#!/bin/sh\nPATH=${{PATH#*:}}\n{wrapper}\nexec git \"$@\"");
    let mut command = Command::new(BIN);
    command
        .current_dir(&fx.root)
        .env("GIT_INDEX_FILE", index)
        .env("PATH", path_with_git(&fx.control.join("bin"), &wrapper))
        .arg("--config")
        .arg(fx.config_running("task", script));
    command
}

/// After a cancelled commit, `.git/index.lock` can belong to another Git process. Neither staging nor
/// the rollback after it may write there.
#[test]
fn the_index_of_another_git_process_is_left_alone() {
    for command in [
        "add --pathspec",
        "diff --name-only",
        "diff --cached --quiet",
    ] {
        let fx = Fixture::new("other-lock");
        stage_readme(&fx);
        // The index of the other process is valid too, and has another file.
        let other = fx.root.join(".git/other");
        fs::write(fx.root.join("other.txt"), "other\n").unwrap();
        git(&fx.root, &["add", "other.txt"]);
        fs::copy(fx.root.join(".git/index"), &other).unwrap();
        git(&fx.root, &["reset", "-q", "other.txt"]);
        let index = fx.root.join(".git/index.lock");
        fs::copy(fx.root.join(".git/index"), &index).unwrap();

        let takes_over = format!(
            "case \"$*\" in *'{command}'*)
                test ! -e .git/ran || {{ rm .git/index.lock; cp .git/other .git/index.lock; }} ;;
            esac"
        );
        let out = run_for_index(
            &fx,
            &index,
            &takes_over,
            "echo task >> \"$1\"; touch .git/ran",
        );
        let stderr = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{command}: {stderr}");
        assert_eq!(
            fs::read(&index).unwrap(),
            fs::read(&other).unwrap(),
            "{command}: {stderr}"
        );
    }
}

/// Without `HEAD`, `staged` looks at the tree of the index, and `git write-tree` can write the index.
#[test]
fn looking_at_the_tree_of_a_dropped_index_does_not_bring_it_back() {
    for script in [
        "echo task >> \"$1\"",
        "touch .git/drop; echo task >> \"$1\"",
    ] {
        let fx = Fixture::new("first-commit");
        git(&fx.root, &["update-ref", "-d", "HEAD"]);
        let index = fx.root.join(".git/index.lock");
        fs::copy(fx.root.join(".git/index"), &index).unwrap();
        // During the backup, or after the task.
        if !script.contains("drop") {
            fs::write(fx.root.join(".git/drop"), "").unwrap();
        }
        let drops =
            "case \"$*\" in *write-tree*) test ! -e .git/drop || rm -f .git/index.lock ;; esac";
        let out = run_for_index(&fx, &index, drops, script);
        assert!(!index.exists(), "{script}: {}", stderr(&out));
    }
}

/// In `git commit <paths>`, Git has two temporary indexes. It would commit something else when only
/// one of them is left.
#[test]
fn losing_one_of_two_indexes_ends_the_commit() {
    for lost in ["index.lock", "next-index-1.lock"] {
        for when in ["task", "add --pathspec", "diff --cached --quiet"] {
            let fx = Fixture::new("two-indexes");
            stage_readme(&fx);
            let active = fx.root.join(".git/next-index-1.lock");
            for index in ["index.lock", "next-index-1.lock"] {
                fs::copy(fx.root.join(".git/index"), fx.root.join(".git").join(index)).unwrap();
            }
            let drop = format!("rm -f .git/{lost}");
            let (wrapper, script) = if when == "task" {
                (String::new(), format!("echo task >> \"$1\"; {drop}"))
            } else {
                // The first `git add` is for the other index.
                let first = if when.starts_with("add") {
                    "mkdir .git/first 2>/dev/null"
                } else {
                    "false"
                };
                let second = format!("case \"$*\" in *'{when}'*) {first} || {drop} ;; esac");
                (second, "echo task >> \"$1\"".to_owned())
            };
            let out = run_for_index(&fx, &active, &wrapper, &script);
            let stderr = stderr(&out);
            assert_eq!(out.status.code(), Some(1), "{lost}, {when}: {stderr}");
            assert!(
                stderr.contains("its commit was aborted"),
                "{lost}, {when}: {stderr}"
            );
            assert!(!fx.root.join(".git").join(lost).exists(), "{lost}, {when}");
            assert_eq!(read(&fx, "README.md"), "staged\n");
        }
    }
}

/// Then the backup has no copy of the index, because no tracked file is hidden.
#[test]
fn a_dropped_index_brings_hidden_untracked_files_back() {
    for flags in [&["--hide-all"][..], &["--hide-all", "--no-stash"]] {
        let fx = Fixture::new("dropped-untracked");
        stage_readme(&fx);
        fs::write(fx.root.join("draft.txt"), "draft\n").unwrap();
        let out = run_with_git_index(&fx, &format!("test ! -e draft.txt; {}", DROPS[0]), flags);
        let stderr = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{flags:?}: {stderr}");
        assert!(
            stderr.contains("its commit was aborted"),
            "{flags:?}: {stderr}"
        );
        assert_eq!(read(&fx, "draft.txt"), "draft\n");
        assert!(fx.run_dirs().is_empty(), "{:?}", fx.run_dirs());
    }
}

/// A file that a task writes without a change is new for Git, but `--fail-on-changes` is about content.
#[test]
fn a_task_can_touch_files_in_a_commit_with_a_temporary_index() {
    let fx = Fixture::new("touched");
    fs::write(fx.root.join("other.md"), "other\n").unwrap();
    git(&fx.root, &["add", "other.md"]);
    git(&fx.root, &["commit", "-qm", "other"]);
    stage_readme(&fx);
    let index = fx.root.join(".git/index.lock");
    fs::copy(fx.root.join(".git/index"), &index).unwrap();
    let script = "for file in README.md other.md; do cp $file .git/new; cat .git/new > $file; done";
    let mut command = staged_for_index(&fx, &index, "", script);
    assert_success(&command.arg("--fail-on-changes").output().unwrap());
    fs::remove_file(&index).unwrap();
}

/// Somebody can call `staged` with an index that is on another file system than the repository.
#[cfg(target_os = "linux")]
#[test]
fn a_temporary_index_can_be_on_another_file_system() {
    let index = PathBuf::from(format!("/dev/shm/staged-{}.lock", std::process::id()));
    let fx = Fixture::new("other-file-system");
    stage_readme(&fx);
    if fs::copy(fx.root.join(".git/index"), &index).is_err() {
        eprintln!("skipped: no /dev/shm");
        return;
    }
    let out = run_for_index(&fx, &index, "", "echo task >> \"$1\"");
    let staged = Command::new("git")
        .current_dir(&fx.root)
        .env("GIT_INDEX_FILE", &index)
        .args(["show", ":README.md"])
        .output()
        .unwrap();
    fs::remove_file(&index).unwrap();
    assert_success(&out);
    assert_eq!(String::from_utf8_lossy(&staged.stdout), "staged\ntask\n");
}

/// The commit is dead, and a file is not back. The user has to learn about both.
#[test]
fn a_dropped_index_and_a_failed_rollback_are_both_reported() {
    let fx = Fixture::new("dropped-and-broken");
    prepare_partial(&fx.root, "main");
    let script = "git config filter.broken.smudge false
        git config filter.broken.required true
        echo '*.md filter=broken' > .git/info/attributes
        echo changed >> \"$1\"
        rm \"$GIT_INDEX_FILE\"";
    let out = run_with_git_index(&fx, script, &[]);
    let stderr = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("its commit was aborted"), "{stderr}");
    assert!(stderr.contains("could not restore README.md"), "{stderr}");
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
            let commit = git(&fx.root, &["rev-parse", &refs[0]]).trim().to_owned();
            assert!(
                stderr.contains(&format!(
                    "git update-ref --no-deref -d {} {commit}",
                    refs[0]
                )),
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
