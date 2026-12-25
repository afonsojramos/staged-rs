//! Concurrency invariants for backups and locking, modelled on lint-staged#1877.
//!
//! lint-staged kept its backups in `refs/stash`, which every worktree of a repository shares, and
//! looked them up by index. A concurrent `git stash` (or a run in another worktree) could shift
//! that index so a run dropped someone else's stash. These tests pin the properties that make
//! `staged-core` immune to that class of bug:
//!
//! - backups live in unique private refs (`refs/staged-backup/<id>`), never in `refs/stash`;
//! - creating a backup ref never overwrites an existing ref, and deleting one is a
//!   compare-and-delete that leaves a ref alone once something else has repointed it;
//! - runs in sibling worktrees proceed concurrently and only share the object database;
//! - the per-worktree run lock is an OS lock, so a second run in the same worktree fails fast and
//!   a hard-killed run never leaves a lock behind.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use staged_core::{
    CancelToken, CommandSpec, EngineError, GitError, NoopEventSink, RunOptions, RunStatus,
    StaticRule, StaticRules,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "staged-concurrency-{label}-{}-{id}",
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
        "git {} failed in {}:\nstdout: {}\nstderr: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct Repo {
    root: PathBuf,
    extra_dirs: Vec<PathBuf>,
}

impl Repo {
    fn new(label: &str) -> Self {
        let root = unique_dir(label);
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test User"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        git(&root, &["config", "core.autocrlf", "false"]);
        fs::write(root.join("README.md"), "base\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        Self {
            root,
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

    fn backup_refs(&self) -> Vec<String> {
        git(
            &self.root,
            &["for-each-ref", "--format=%(refname)", "refs/staged-backup/"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    #[cfg(unix)]
    fn stash_list(&self) -> Vec<String> {
        git(&self.root, &["stash", "list", "--format=%H"])
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        for dir in &self.extra_dirs {
            let _ = fs::remove_dir_all(dir);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn git_dir(dir: &Path) -> PathBuf {
    PathBuf::from(git(dir, &["rev-parse", "--path-format=absolute", "--git-dir"]).trim())
}

/// Partially stage README.md (`staged <name>` in the index, an extra unstaged line on disk) and
/// leave an untracked draft next to it, mirroring lint-staged's worktree backup test.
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

fn sh(script: &str) -> CommandSpec {
    CommandSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()],
        append_files: false,
        cwd: None,
        title: script.to_owned(),
    }
}

fn wait_for(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Two runs in sibling worktrees overlap in time inside one process (the way `vite-plus` embeds
/// the engine). While both are paused mid-task, the user pushes a stash in the main worktree.
/// Each run must own a distinct backup ref, restore exactly its own worktree, and leave the
/// shared stash list untouched.
#[cfg(unix)]
#[test]
fn concurrent_runs_in_sibling_worktrees_keep_backups_and_user_stashes_separate() {
    let mut repo = Repo::new("siblings");
    let control = unique_dir("siblings-control");
    fs::create_dir_all(&control).unwrap();

    // Stashes are shared by every worktree of a repository.
    fs::write(repo.root.join("README.md"), "before staged\n").unwrap();
    git(&repo.root, &["stash", "push", "-q"]);
    let original_stash = repo.stash_list();
    assert_eq!(original_stash.len(), 1);

    let first = repo.add_worktree("siblings-first");
    let second = repo.add_worktree("siblings-second");
    prepare_partial(&first, "first");
    prepare_partial(&second, "second");

    let go = control.join("go");
    let spawn_run = |dir: PathBuf, name: &'static str| {
        let started = control.join(format!("{name}.started"));
        let script = format!(
            "touch {started}; while [ ! -f {go} ]; do sleep 0.02; done",
            started = shell_quote(&started),
            go = shell_quote(&go),
        );
        let handle = thread::spawn(move || {
            let rules = StaticRules::new(vec![StaticRule::new("README.md", vec![sh(&script)])]);
            let options = RunOptions {
                cwd: dir,
                ..RunOptions::default()
            };
            staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new())
        });
        (handle, started)
    };

    let (first_run, first_started) = spawn_run(first.clone(), "first");
    let (second_run, second_started) = spawn_run(second.clone(), "second");
    wait_for(&first_started, "first task to start");
    wait_for(&second_started, "second task to start");

    // Both runs are mid-task: each holds its own private backup ref.
    let live_refs = repo.backup_refs();
    assert_eq!(
        live_refs.len(),
        2,
        "expected one backup per run: {live_refs:?}"
    );
    assert_ne!(live_refs[0], live_refs[1]);
    assert_eq!(
        repo.stash_list(),
        original_stash,
        "runs must not touch refs/stash"
    );

    // Another stash is created while both runs still hold their backups.
    fs::write(repo.root.join("README.md"), "during staged\n").unwrap();
    git(&repo.root, &["stash", "push", "-q"]);
    let new_stash = git(&repo.root, &["rev-parse", "refs/stash"])
        .trim()
        .to_owned();

    fs::write(&go, "").unwrap();
    let first_outcome = first_run.join().unwrap().unwrap();
    let second_outcome = second_run.join().unwrap().unwrap();
    assert_eq!(first_outcome.status, RunStatus::Success);
    assert_eq!(second_outcome.status, RunStatus::Success);

    assert_restored(&first, "first");
    assert_restored(&second, "second");
    assert!(
        repo.backup_refs().is_empty(),
        "backups leaked: {:?}",
        repo.backup_refs()
    );
    assert_eq!(
        repo.stash_list(),
        vec![new_stash, original_stash[0].clone()],
        "user stashes must survive concurrent runs untouched"
    );

    let _ = fs::remove_dir_all(&control);
}

/// Deleting the backup is a compare-and-delete: when something else repoints the ref during the
/// run, the run leaves that ref alone instead of deleting data it does not own.
#[cfg(unix)]
#[test]
fn cleanup_leaves_a_backup_ref_that_was_repointed() {
    let repo = Repo::new("repointed");
    prepare_partial(&repo.root, "main");
    let foreign = git(&repo.root, &["rev-parse", "HEAD"]).trim().to_owned();

    let script = format!(
        r#"ref=$(git for-each-ref --format='%(refname)' refs/staged-backup/) && git update-ref "$ref" {foreign}"#
    );
    let rules = StaticRules::new(vec![StaticRule::new("README.md", vec![sh(&script)])]);
    let options = RunOptions {
        cwd: repo.root.clone(),
        ..RunOptions::default()
    };
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_restored(&repo.root, "main");

    let refs = repo.backup_refs();
    assert_eq!(
        refs.len(),
        1,
        "the repointed ref must survive cleanup: {refs:?}"
    );
    assert_eq!(git(&repo.root, &["rev-parse", &refs[0]]).trim(), foreign);
}

/// A second run in the same worktree fails fast without mutating anything, the lock lives on an
/// OS lock rather than on file existence (so a leftover file never blocks a run), and runs in a
/// sibling worktree are not blocked by it.
#[test]
fn run_lock_is_per_worktree_and_never_goes_stale() {
    let mut repo = Repo::new("lock");
    prepare_partial(&repo.root, "main");
    let sibling = repo.add_worktree("lock-sibling");
    prepare_partial(&sibling, "sibling");

    let rules = StaticRules::new(vec![StaticRule::new("README.md", vec![sh("true")])]);
    let options = |cwd: &Path| RunOptions {
        cwd: cwd.to_path_buf(),
        ..RunOptions::default()
    };

    {
        let _held = hold_run_lock(&git_dir(&repo.root));
        let err = staged_core::run(
            &options(&repo.root),
            &rules,
            &NoopEventSink,
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err, EngineError::Git(GitError::AlreadyLocked(_))),
            "{err:?}"
        );
        assert_restored(&repo.root, "main");
        let refs = repo.backup_refs();
        assert!(
            refs.is_empty(),
            "a refused run must not create a backup: {refs:?}"
        );

        // The sibling worktree has its own git dir and therefore its own lock.
        let outcome = staged_core::run(
            &options(&sibling),
            &rules,
            &NoopEventSink,
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(outcome.status, RunStatus::Success);
        assert_restored(&sibling, "sibling");
    }

    // A lock file left behind by a crashed run, even one naming a live PID, does not block.
    fs::write(
        git_dir(&repo.root).join("staged.lock"),
        format!("pid={}\n", std::process::id()),
    )
    .unwrap();
    let outcome = staged_core::run(
        &options(&repo.root),
        &rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_restored(&repo.root, "main");

    // Released after the run.
    hold_run_lock(&git_dir(&repo.root));
}

/// Hold the lock that a run takes, like another process. It has to be free, apart from the moment in
/// which a process that another test starts has a copy of the handle.
fn hold_run_lock(git_dir: &Path) -> fs::File {
    // Windows does not lock a file that is only open for appending.
    let file = fs::File::options()
        .create(true)
        .read(true)
        .append(true)
        .open(git_dir.join("staged.lock"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while let Err(error) = file.try_lock() {
        assert!(
            matches!(error, fs::TryLockError::WouldBlock) && Instant::now() < deadline,
            "cannot take the lock: {error}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    file
}

/// The lock file outlives every run, so it may belong to another user (for example after
/// `sudo git commit`). A lock file without write access must not block later runs.
#[cfg(unix)]
#[test]
fn lock_file_without_write_access_still_locks() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;

    use staged_core::{Event, EventSink};

    /// Tries to lock the file while a task of the run waits.
    struct LocksDuringRun {
        lock_path: PathBuf,
        refused: AtomicBool,
    }

    impl EventSink for LocksDuringRun {
        fn on_event(&self, event: Event<'_>) {
            if matches!(event, Event::TaskStarted { .. }) {
                let locked = fs::File::open(&self.lock_path).unwrap().try_lock();
                let refused = matches!(locked, Err(fs::TryLockError::WouldBlock));
                self.refused.store(refused, Ordering::Relaxed);
            }
        }
    }

    let repo = Repo::new("readonly-lock");
    prepare_partial(&repo.root, "main");
    let lock_path = git_dir(&repo.root).join("staged.lock");
    fs::write(&lock_path, "pid=1\n").unwrap();
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o444)).unwrap();

    let rules = StaticRules::new(vec![StaticRule::new("README.md", vec![sh("true")])]);
    let options = RunOptions {
        cwd: repo.root.clone(),
        ..RunOptions::default()
    };
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_restored(&repo.root, "main");

    // A privileged user can still open the file for writing; the fallback is then not in play.
    if fs::OpenOptions::new().write(true).open(&lock_path).is_ok() {
        eprintln!("skipping read-only lock assertions: running with write access to {lock_path:?}");
        return;
    }

    // The run takes a real lock through its read-only handle, so no other process can lock the file.
    // The run before has released it, or this one would fail.
    let sink = LocksDuringRun {
        lock_path,
        refused: AtomicBool::new(false),
    };
    staged_core::run(&options, &rules, &sink, &CancelToken::new()).unwrap();
    assert!(sink.refused.into_inner());
}

/// Runs `script` as a task for `README.md`, and a second task that fails when `.git/ready` exists.
/// A `script` that is still running then is killed.
fn run_until_ready(repo: &Repo, script: &str) -> Result<RunStatus, EngineError> {
    let fails = "until test -e .git/ready; do sleep 0.05; done; exit 1";
    let rules = StaticRules::new(vec![
        StaticRule::new("*.md", vec![sh(script)]),
        StaticRule::new("*", vec![sh(fails)]),
    ]);
    let options = RunOptions {
        cwd: repo.root.clone(),
        concurrency: 2,
        ..RunOptions::default()
    };
    staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new())
        .map(|outcome| outcome.status)
}

/// A `git add` that is killed can leave its lock behind, which blocks the rollback of the index. The
/// index did not change yet, so nothing is lost.
#[test]
fn a_killed_git_add_does_not_block_the_rollback() {
    let repo = Repo::new("killed-add");
    prepare_partial(&repo.root, "main");
    git(&repo.root, &["add", "-N", "draft.txt"]);
    let status = run_until_ready(
        &repo,
        "echo task > README.md; : > .git/index.lock; : > .git/ready; sleep 60",
    );
    assert_eq!(status.unwrap(), RunStatus::TaskFailed);
    assert_restored(&repo.root, "main");
    assert_eq!(repo.backup_refs(), Vec::<String>::new());
    // Only Windows can tell that no running command holds it.
    assert_eq!(repo.root.join(".git/index.lock").exists(), !cfg!(windows));
}

/// Something else can hold the lock for long, for example `git commit -p` in another terminal.
#[test]
fn a_locked_index_does_not_keep_the_files_hidden() {
    let repo = Repo::new("locked-index");
    prepare_partial(&repo.root, "main");
    let error = run_until_ready(
        &repo,
        "echo task > README.md; git add README.md; echo other > .git/index.lock; : > .git/ready; sleep 60",
    )
    .unwrap_err();
    let message = error.to_string();
    let EngineError::Git(GitError::IndexNotRestored {
        lock,
        index_tree,
        paths,
        ..
    }) = error
    else {
        panic!("{message}");
    };
    assert_eq!(paths, ["README.md"]);
    assert_eq!(fs::read_to_string(&lock).unwrap(), "other\n");
    assert_eq!(git(&repo.root, &["show", ":README.md"]), "task\n");
    assert_eq!(
        fs::read_to_string(repo.root.join("README.md")).unwrap(),
        "staged main\nunstaged main\n"
    );
    // Nothing is missing, so a later run has nothing to put back.
    assert_eq!(repo.backup_refs(), Vec::<String>::new());

    let advice = format!("git reset -q {index_tree} -- <file>");
    assert!(message.contains(&advice), "{message}");
    fs::remove_file(lock).unwrap();
    git(&repo.root, &["reset", "-q", &index_tree, "--", "README.md"]);
    assert_restored(&repo.root, "main");
}

/// When all tasks pass, staging their changes is what fails, and the rollback after it.
#[test]
fn a_failed_rollback_is_reported_when_staging_failed_first() {
    let repo = Repo::new("staging-locked");
    prepare_partial(&repo.root, "main");
    let script = "echo task > README.md; git add README.md; echo more >> README.md; \
                  echo other > .git/index.lock";
    let rules = StaticRules::new(vec![StaticRule::new("*.md", vec![sh(script)])]);
    let options = RunOptions {
        cwd: repo.root.clone(),
        ..RunOptions::default()
    };
    let result = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new());
    assert!(
        matches!(
            result,
            Err(EngineError::Git(GitError::IndexNotRestored { .. }))
        ),
        "{result:?}"
    );
    assert_eq!(
        fs::read_to_string(repo.root.join("README.md")).unwrap(),
        "staged main\nunstaged main\n"
    );
}

#[test]
fn the_rollback_waits_for_another_git_command() {
    let repo = Repo::new("busy-index");
    prepare_partial(&repo.root, "main");
    let git_dir = repo.root.join(".git");
    let other = thread::spawn(move || {
        wait_for(&git_dir.join("staged"), "the task to stage its change");
        let lock = git_dir.join("index.lock");
        fs::write(&lock, "other").unwrap();
        fs::write(git_dir.join("ready"), "").unwrap();
        thread::sleep(Duration::from_millis(400));
        fs::remove_file(lock).unwrap();
    });
    let status = run_until_ready(
        &repo,
        "echo task > README.md; git add README.md; : > .git/staged; sleep 60",
    );
    other.join().unwrap();
    assert_eq!(status.unwrap(), RunStatus::TaskFailed);
    assert_restored(&repo.root, "main");
}
