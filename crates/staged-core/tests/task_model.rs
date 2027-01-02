//! Task model features that lint-staged 17 configs need: parallel step groups (nested arrays),
//! host callback steps (`{ title, task }` objects), command titles, task environment, and the
//! repository-root working directory for `git` commands.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use staged_core::NoopEventSink;
use staged_core::{
    BackupMode, CacheMode, CacheStatus, CallbackResult, CancelToken, ChangePolicy, CommandResolver,
    CommandSpec, Event, EventSink, FileSelection, HideMode, ResolveContext, ResolveError,
    ResolvedTask, RunOptions, RunStatus, StaticRule, StaticRules, TaskAction, TaskCallback,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const STAGED: &str = "staged\none\ntwo\nthree\n";
const EDITED: &str = "edited by callback\none\ntwo\nthree\n";

struct Repo {
    root: PathBuf,
}

impl Repo {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "staged-task-model-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let repo = Self { root };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "Test"]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        fs::write(repo.root.join("a.txt"), "base\n").unwrap();
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "init"]);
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
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Partially stage a.txt: `STAGED` in the index, plus an unstaged last line on disk that is
    /// far enough from line 1 to merge cleanly with an edit there.
    fn stage_partial(&self) {
        fs::write(self.root.join("a.txt"), STAGED).unwrap();
        self.git(&["add", "a.txt"]);
        fs::write(self.root.join("a.txt"), format!("{STAGED}unstaged\n")).unwrap();
    }

    fn options(&self) -> RunOptions {
        RunOptions::new(&self.root)
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sh(script: &str) -> CommandSpec {
    CommandSpec::new(
        "sh",
        vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()],
    )
    .with_title(script)
}

fn quote(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    format!("'{}'", normalized.replace('\'', r"'\''"))
}

/// Records `(title, exit code, stdout)` for every finished command or callback.
#[derive(Default)]
struct Recorder(Mutex<Vec<(String, Option<i32>, String)>>);

impl EventSink for Recorder {
    fn on_event(&self, event: Event<'_>) {
        if let Event::CommandFinished {
            command,
            exit_code,
            stdout,
            ..
        } = event
        {
            self.0.lock().unwrap().push((
                command.to_owned(),
                exit_code,
                String::from_utf8_lossy(stdout).into_owned(),
            ));
        }
    }
}

/// Both actions of a parallel step must be running at the same time: each waits until the
/// other has started, which would deadlock (and time out) if the step ran them in sequence.
#[test]
fn parallel_step_runs_its_actions_concurrently() {
    let repo = Repo::new("parallel");
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let marks = repo.root.join(".git/marks");
    fs::create_dir_all(&marks).unwrap();
    let wait_for = |me: &str, other: &str| {
        sh(&format!(
            "touch {me}; i=0; while [ ! -f {other} ]; do i=$((i+1)); [ $i -gt 500 ] && exit 9; sleep 0.01; done",
            me = quote(&marks.join(me)),
            other = quote(&marks.join(other)),
        ))
    };
    let rules = StaticRules::new(vec![StaticRule::with_steps(
        "*.txt",
        vec![vec![wait_for("left", "right"), wait_for("right", "left")]],
    )]);

    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
}

/// A failing action in a parallel step stops its sibling at once, and later steps never run.
#[test]
fn failing_parallel_action_kills_its_sibling_and_skips_later_steps() {
    let repo = Repo::new("parallel-fail");
    repo.stage_partial();
    let later = repo.root.join(".git/later-ran");

    let rules = StaticRules::new(vec![StaticRule::with_steps(
        "*.txt",
        vec![
            vec![sh("exit 3"), sh("sleep 30")],
            vec![sh(&format!("touch {}", quote(&later)))],
        ],
    )]);
    let started = std::time::Instant::now();
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the sleeping sibling was not killed"
    );
    assert!(!later.exists(), "a step after the failure ran");
    assert_eq!(repo.git(&["show", ":a.txt"]), STAGED);
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        format!("{STAGED}unstaged\n")
    );
}

struct EditCallback {
    seen: Mutex<Vec<String>>,
    unstaged_visible: Mutex<bool>,
    succeed: bool,
}

impl TaskCallback for EditCallback {
    fn run(&self, files: &[String], _cancel: &CancelToken) -> CallbackResult {
        for file in files {
            let content = fs::read_to_string(file).unwrap();
            *self.unstaged_visible.lock().unwrap() |= content.contains("unstaged");
            fs::write(file, content.replacen("staged", "edited by callback", 1)).unwrap();
        }
        self.seen.lock().unwrap().extend(files.iter().cloned());
        CallbackResult::new(self.succeed, "callback output")
    }
}

struct CallbackResolver(Arc<EditCallback>);

impl CommandResolver for CallbackResolver {
    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let steps = vec![vec![TaskAction::callback("edit in JS", self.0.clone())]];
        let files = ctx.staged_files.iter().map(|f| f.repo_path.clone());
        Ok(vec![ResolvedTask::new("*.txt", steps, files.collect())])
    }
}

/// A callback step runs while unstaged changes are hidden, gets absolute file paths, and its
/// edits are staged and merged with the unstaged changes like a command's.
#[test]
fn callback_step_edits_are_staged_and_reported_under_its_title() {
    let repo = Repo::new("callback");
    repo.stage_partial();
    let callback = Arc::new(EditCallback {
        seen: Mutex::new(Vec::new()),
        unstaged_visible: Mutex::new(false),
        succeed: true,
    });
    let recorder = Recorder::default();

    let outcome = staged_core::run(
        &repo.options(),
        &CallbackResolver(callback.clone()),
        &recorder,
        &CancelToken::new(),
    )
    .unwrap();

    assert_eq!(outcome.status, RunStatus::Success);
    assert!(!*callback.unstaged_visible.lock().unwrap());
    let seen = callback.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(Path::new(&seen[0]).is_absolute(), "{seen:?}");
    assert_eq!(repo.git(&["show", ":a.txt"]), EDITED);
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        format!("{EDITED}unstaged\n")
    );
    assert_eq!(
        recorder.0.lock().unwrap().as_slice(),
        [(
            "edit in JS".to_owned(),
            Some(0),
            "callback output".to_owned()
        )]
    );
}

/// A failing callback fails the task, which rolls its edits back.
#[test]
fn failing_callback_rolls_back() {
    let repo = Repo::new("callback-fail");
    repo.stage_partial();
    let callback = Arc::new(EditCallback {
        seen: Mutex::new(Vec::new()),
        unstaged_visible: Mutex::new(false),
        succeed: false,
    });
    let recorder = Recorder::default();

    let outcome = staged_core::run(
        &repo.options(),
        &CallbackResolver(callback),
        &recorder,
        &CancelToken::new(),
    )
    .unwrap();

    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert_eq!(repo.git(&["show", ":a.txt"]), STAGED);
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        format!("{STAGED}unstaged\n")
    );
    assert_eq!(recorder.0.lock().unwrap()[0].1, Some(1));
}

/// Events name a parsed command by the string written in the config, quotes included.
#[test]
fn command_events_use_the_configured_title() {
    let repo = Repo::new("title");
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let command = r#"sh -c 'echo "$0 ran"' greeter"#;
    let spec = CommandSpec::parse_command_string(command).unwrap();
    let mut spec_no_files = spec;
    spec_no_files.append_files = false;
    let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![spec_no_files])]);
    let recorder = Recorder::default();

    let outcome =
        staged_core::run(&repo.options(), &rules, &recorder, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(
        recorder.0.lock().unwrap().as_slice(),
        [(command.to_owned(), Some(0), "greeter ran\n".to_owned())]
    );
}

/// `task_env` reaches every command, and `git` runs from the repository root even when the
/// run's working directory is a subdirectory.
#[test]
fn task_env_and_git_working_directory() {
    let repo = Repo::new("env-git");
    fs::create_dir_all(repo.root.join("pkg")).unwrap();
    fs::write(repo.root.join("pkg/b.txt"), "b\n").unwrap();
    repo.git(&["add", "pkg/b.txt"]);

    let env_out = repo.root.join(".git/env-out");
    let mut git_add = CommandSpec::new("git", vec!["rev-parse".into(), "--show-prefix".into()]);
    git_add.append_files = false;
    // Even an explicit cwd (a nested config's directory) does not move `git` off the root.
    git_add.cwd = Some(repo.root.join("pkg"));
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.txt",
        vec![
            sh(&format!(
                r#"printf '%s' "$STAGED_TEST_VAR" > {}"#,
                quote(&env_out)
            )),
            git_add,
        ],
    )]);
    let recorder = Recorder::default();
    let options = RunOptions::new(repo.root.join("pkg")).with_env("STAGED_TEST_VAR", "from host");

    let outcome = staged_core::run(&options, &rules, &recorder, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&env_out).unwrap(), "from host");
    // `--show-prefix` prints an empty line at the top of the worktree, `pkg/` below it.
    let events = recorder.0.lock().unwrap();
    let git_event = events
        .iter()
        .find(|(title, ..)| title.starts_with("git "))
        .unwrap();
    assert_eq!(git_event.2, "\n");
}

/// `task_env` distinguishes `Some("")` (set empty) from `None` (unset), and preserves an explicit
/// `PATH` override even when `node_modules/.bin` exists alongside it.
#[cfg(unix)]
#[test]
fn task_env_distinguishes_empty_from_unset_and_preserves_custom_path() {
    use std::os::unix::fs::PermissionsExt;

    let repo = Repo::new("env-empty-and-path");
    fs::create_dir_all(repo.root.join("node_modules/.bin")).unwrap();
    let custom_bin = repo.root.join("custom-bin");
    fs::create_dir_all(&custom_bin).unwrap();
    let marker = repo.root.join(".git/env-probe");
    let custom_tool = custom_bin.join("custom-probe-tool");
    fs::write(
        &custom_tool,
        format!(
            "#!/bin/sh\n\
             case \":$PATH:\" in *\":{custom}:\"*) has_custom=yes ;; *) has_custom=no ;; esac\n\
             case \":$PATH:\" in *\"node_modules/.bin\"*) has_nm=yes ;; *) has_nm=no ;; esac\n\
             printf 'empty=%s|unset=%s|path_has_custom=%s|path_has_nm=%s' \
             \"${{STAGED_EMPTY+set}}:${{STAGED_EMPTY-}}\" \
             \"${{PATH_CHECK_UNSET+set}}\" \
             \"$has_custom\" \
             \"$has_nm\" \
             > {}\n",
            quote(&marker),
            custom = custom_bin.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&custom_tool, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(repo.root.join("a.txt"), "hi\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let base_path = std::env::var_os("PATH").unwrap_or_default();
    let mut entries = vec![custom_bin];
    entries.extend(std::env::split_paths(&base_path));
    let combined_path = std::env::join_paths(entries).unwrap();

    let mut cmd = CommandSpec::new("custom-probe-tool", Vec::new());
    cmd.append_files = false;
    let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![cmd])]);
    let options = repo
        .options()
        .with_env("STAGED_EMPTY", "")
        .with_env("PATH_CHECK_UNSET", "present")
        .without_env("PATH_CHECK_UNSET")
        .with_env("PATH", combined_path);

    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        "empty=set:|unset=|path_has_custom=yes|path_has_nm=yes"
    );
}

/// While a merge is in progress, lint-staged runs tasks only on files that also differ from
/// `MERGE_HEAD`: a file taken unchanged from the merged branch is not linted again.
#[test]
fn merge_commit_runs_tasks_only_on_files_changed_against_both_parents() {
    let repo = Repo::new("merge-filter");
    fs::write(repo.root.join("theirs.txt"), "base\n").unwrap();
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-q", "-m", "base"]);
    repo.git(&["switch", "-q", "-c", "topic"]);
    fs::write(repo.root.join("theirs.txt"), "from topic\n").unwrap();
    repo.git(&["commit", "-q", "-am", "topic"]);
    repo.git(&["switch", "-q", "main"]);
    fs::write(repo.root.join("a.txt"), "from main\n").unwrap();
    repo.git(&["commit", "-q", "-am", "main"]);
    repo.git(&["merge", "-q", "--no-commit", "--no-ff", "topic"]);

    let seen = repo.root.join(".git/seen");
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.txt",
        vec![sh(&format!(
            r#"for f in "$@"; do basename "$f" >> {}; done"#,
            quote(&seen)
        ))],
    )]);

    // theirs.txt is staged against HEAD but identical to MERGE_HEAD.
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::NoStagedFiles);
    assert!(!seen.exists());

    // Editing it while resolving the merge makes it differ from both parents.
    fs::write(repo.root.join("theirs.txt"), "resolved\n").unwrap();
    repo.git(&["add", "theirs.txt"]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&seen).unwrap(), "theirs.txt\n");
    assert!(repo.root.join(".git/MERGE_HEAD").exists());
}

/// A command that cannot start is reported with its title and fails the task.
#[test]
fn spawn_failure_is_reported_as_an_event() {
    #[derive(Default)]
    struct SpawnFailures(Mutex<Vec<String>>);
    impl EventSink for SpawnFailures {
        fn on_event(&self, event: Event<'_>) {
            if let Event::CommandSpawnFailed { command, .. } = event {
                self.0.lock().unwrap().push(command.to_owned());
            }
        }
    }

    let repo = Repo::new("spawn-failure");
    repo.stage_partial();
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.txt",
        vec![CommandSpec::parse_command_string("staged-test-no-such-program --flag").unwrap()],
    )]);
    let sink = SpawnFailures::default();
    let outcome = staged_core::run(&repo.options(), &rules, &sink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert_eq!(
        sink.0.lock().unwrap().as_slice(),
        ["staged-test-no-such-program --flag"]
    );
    assert_eq!(repo.git(&["show", ":a.txt"]), STAGED);
}

/// During a merge, a partially staged file that equals `MERGE_HEAD` gets no task, but its
/// unstaged edits must still be hidden from tasks that read the whole project.
#[test]
fn merge_filter_still_hides_unstaged_edits_of_filtered_files() {
    let repo = Repo::new("merge-hide");
    fs::write(repo.root.join("theirs.txt"), "base\n").unwrap();
    repo.git(&["add", "theirs.txt"]);
    repo.git(&["commit", "-q", "-m", "base"]);
    repo.git(&["switch", "-q", "-c", "topic"]);
    fs::write(repo.root.join("theirs.txt"), "from topic\n").unwrap();
    repo.git(&["commit", "-q", "-am", "topic"]);
    repo.git(&["switch", "-q", "main"]);
    repo.git(&["merge", "-q", "--no-commit", "--no-ff", "topic"]);
    fs::write(repo.root.join("a.ts"), "export {};\n").unwrap();
    repo.git(&["add", "a.ts"]);
    fs::write(repo.root.join("theirs.txt"), "from topic\nUNSTAGED WIP\n").unwrap();

    let seen = repo.root.join(".git/seen");
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh(&format!("cat theirs.txt > {}", quote(&seen)))],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&seen).unwrap(), "from topic\n");
    assert_eq!(
        fs::read_to_string(repo.root.join("theirs.txt")).unwrap(),
        "from topic\nUNSTAGED WIP\n"
    );
}

/// Like lint-staged, changes that tasks make to tracked files outside the matched set (such as
/// generated files) are staged, and `--fail-on-changes` counts them.
#[test]
fn task_changes_to_other_tracked_files_are_staged() {
    let repo = Repo::new("generated");
    fs::write(repo.root.join("generated.md"), "v1\n").unwrap();
    fs::write(repo.root.join("notes.md"), "notes\n").unwrap();
    repo.git(&["add", "generated.md", "notes.md"]);
    repo.git(&["commit", "-q", "-m", "generated"]);
    // An unrelated unstaged edit that no task touches stays unstaged.
    fs::write(repo.root.join("notes.md"), "notes\nwip\n").unwrap();
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let rules = StaticRules::new(vec![StaticRule::new(
        "a.txt",
        vec![sh("printf 'v2\\n' > generated.md")],
    )]);
    let fail = repo
        .options()
        .with_change_policy(ChangePolicy::FailOnUnstaged);
    let outcome = staged_core::run(&fail, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::FailedOnChanges);
    assert_eq!(outcome.modified_files, ["generated.md"]);

    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(repo.git(&["show", ":generated.md"]), "v2\n");
    assert_eq!(repo.git(&["show", ":notes.md"]), "notes\n");
    assert_eq!(
        fs::read_to_string(repo.root.join("notes.md")).unwrap(),
        "notes\nwip\n"
    );
}

/// A sibling killed because another action of its step failed is part of that failure: the
/// task is reported as failed, not cancelled.
#[test]
fn killed_parallel_sibling_does_not_mark_the_task_cancelled() {
    let repo = Repo::new("sibling-killed");
    repo.stage_partial();
    let rules = StaticRules::new(vec![StaticRule::with_steps(
        "*.txt",
        vec![vec![sh("exit 3"), sh("sleep 30")]],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert!(!outcome.task_results[0].success);
    assert!(!outcome.task_results[0].cancelled);
}

/// A panic inside one parallel action (here, in the event sink) fails the step at once and
/// kills its sibling, like an ordinary failure.
#[test]
fn panicking_parallel_action_stops_its_sibling() {
    struct PanicOn(&'static str);
    impl EventSink for PanicOn {
        fn on_event(&self, event: Event<'_>) {
            if let Event::CommandStarted { command, .. } = event
                && command == self.0
            {
                panic!("sink failure for {command}");
            }
        }
    }

    let repo = Repo::new("action-panic");
    repo.stage_partial();
    let rules = StaticRules::new(vec![StaticRule::with_steps(
        "*.txt",
        vec![vec![sh("sleep 0.2; true"), sh("sleep 30")]],
    )]);
    let started = std::time::Instant::now();
    let outcome = staged_core::run(
        &repo.options(),
        &rules,
        &PanicOn("sleep 0.2; true"),
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(repo.git(&["show", ":a.txt"]), STAGED);
}

/// `--fail-on-changes` without `--revert` (lint-staged's default) leaves the task's fixes in
/// the working tree for review and merges the unstaged edits back into them.
#[test]
fn fail_on_changes_without_revert_keeps_fixes_and_unstaged_edits() {
    let repo = Repo::new("foc-keep");
    repo.stage_partial();
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.txt",
        vec![sh(
            r#"sed 's/^staged$/EDITED/' "$1" > "$1.tmp" && mv "$1.tmp" "$1""#,
        )],
    )]);
    let options = repo
        .options()
        .with_change_policy(ChangePolicy::FailOnUnstaged)
        .with_backup(BackupMode::StashOnly);
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::FailedOnChanges);
    assert_eq!(outcome.recovery, None);
    assert_eq!(repo.git(&["show", ":a.txt"]), STAGED);
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        format!("{}unstaged\n", STAGED.replacen("staged", "EDITED", 1))
    );
    assert_eq!(repo.git(&["for-each-ref", "refs/staged-backup/"]), "");
}

/// When the kept fixes overlap the unstaged edits, the task's version stays on disk and the run
/// reports the backup that holds the unstaged edits.
#[test]
fn fail_on_changes_without_revert_reports_conflicting_unstaged_edits() {
    let repo = Repo::new("foc-conflict");
    repo.stage_partial();
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.txt",
        vec![sh(r#"printf 'rewritten\n' > "$1""#)],
    )]);
    let options = repo
        .options()
        .with_change_policy(ChangePolicy::FailOnUnstaged)
        .with_backup(BackupMode::StashOnly);
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::FailedOnChanges);
    let recovery = outcome
        .recovery
        .expect("recovery info for the unstaged edits");
    assert!(!recovery.restored);
    assert_eq!(recovery.conflicted_files, ["a.txt"]);
    let backup_ref = recovery
        .backup
        .as_ref()
        .and_then(|b| b.backup_ref.as_ref())
        .expect("backup kept");
    assert_eq!(
        repo.git(&["for-each-ref", "--format=%(refname)", "refs/staged-backup/"])
            .trim(),
        backup_ref.name
    );
    assert!(recovery.patch_path.unwrap().is_file());
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        "rewritten\n"
    );
}

/// An unstaged submodule change is not a task change: it is neither staged nor counted by
/// `--fail-on-changes`, as with lint-staged.
#[test]
fn unstaged_submodule_changes_are_not_task_changes() {
    let repo = Repo::new("submodule-dirty");
    let sub = std::env::temp_dir().join(format!(
        "staged-task-model-subrepo-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&sub);
    fs::create_dir_all(&sub).unwrap();
    let in_sub = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&sub)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    in_sub(&["init", "-q", "-b", "main"]);
    in_sub(&["config", "user.name", "Test"]);
    in_sub(&["config", "user.email", "test@example.com"]);
    in_sub(&["commit", "-q", "--allow-empty", "-m", "one"]);
    in_sub(&["commit", "-q", "--allow-empty", "-m", "two"]);
    let one = in_sub(&["rev-parse", "HEAD~1"]).trim().to_owned();

    repo.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        &sub.to_string_lossy(),
        "sub",
    ]);
    let sub_dir = repo.root.join("sub");
    let checkout = Command::new("git")
        .current_dir(&sub_dir)
        .args(["checkout", "-q", &one])
        .status()
        .unwrap();
    assert!(checkout.success());
    repo.git(&["add", "sub"]);
    repo.git(&["commit", "-q", "-m", "submodule at one"]);
    // Move the submodule to `two` without staging it.
    let checkout = Command::new("git")
        .current_dir(&sub_dir)
        .args(["checkout", "-q", "main"])
        .status()
        .unwrap();
    assert!(checkout.success());
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let rules = StaticRules::new(vec![StaticRule::new("a.txt", vec![sh("true")])]);
    let options = repo
        .options()
        .with_change_policy(ChangePolicy::FailOnUnstaged);
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(
        outcome.status,
        RunStatus::Success,
        "{:?}",
        outcome.modified_files
    );
    assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "a.txt\n");

    let _ = fs::remove_dir_all(&sub);
}

/// In `--diff` mode, uncommitted edits that were there before the tasks are not task changes.
#[test]
fn diff_mode_ignores_uncommitted_edits_made_before_the_tasks() {
    let repo = Repo::new("diff-dirty");
    fs::write(repo.root.join("notes.md"), "notes\n").unwrap();
    repo.git(&["add", "notes.md"]);
    repo.git(&["commit", "-q", "-m", "notes"]);
    fs::write(repo.root.join("a.txt"), "committed change\n").unwrap();
    repo.git(&["commit", "-q", "-am", "change a"]);
    fs::write(repo.root.join("notes.md"), "notes\nuncommitted\n").unwrap();
    fs::write(repo.root.join("a.txt"), "committed change\nuncommitted\n").unwrap();

    let rules = StaticRules::new(vec![StaticRule::new("a.txt", vec![sh("true")])]);
    let options = repo
        .options()
        .with_selection(FileSelection::diff("HEAD~1"))
        .with_change_policy(ChangePolicy::FailOnUnstaged);
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(
        outcome.status,
        RunStatus::Success,
        "{:?}",
        outcome.modified_files
    );
}

/// A task stopped because a different task failed was cancelled, not failed on its own.
#[test]
fn task_stopped_by_another_tasks_failure_is_cancelled() {
    let repo = Repo::new("other-task-failed");
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    fs::write(repo.root.join("b.md"), "new\n").unwrap();
    repo.git(&["add", "a.txt", "b.md"]);
    let rules = StaticRules::new(vec![
        StaticRule::new("*.txt", vec![sh("sleep 0.2; exit 3")]),
        StaticRule::new("*.md", vec![sh("sleep 30")]),
    ]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    let failed = &outcome.task_results[0];
    let stopped = &outcome.task_results[1];
    assert!(!failed.success && !failed.cancelled);
    assert!(!stopped.success && stopped.cancelled);
}

/// `--no-stash` still hides partially-staged unstaged hunks during task runs, merges them back
/// cleanly (without creating any `refs/staged-backup/`), and on task failure stages fixes from
/// tasks that already succeeded while restoring hidden unstaged hunks.
#[test]
fn no_stash_hides_partial_and_stages_succeeded_fixes_on_failure() {
    let repo = Repo::new("no-stash-partial-and-fail");
    let base = "line1\nline2\nline3\nline4\nline5\n";
    fs::write(repo.root.join("a.txt"), base).unwrap();
    fs::write(repo.root.join("b.md"), "b-base\n").unwrap();
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-m", "base"]);

    // Partially stage a.txt (line 1 staged, line 5 unstaged) and stage b.md.
    fs::write(
        repo.root.join("a.txt"),
        "line1-staged\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    fs::write(repo.root.join("b.md"), "b-staged\n").unwrap();
    repo.git(&["add", "a.txt", "b.md"]);
    fs::write(
        repo.root.join("a.txt"),
        "line1-staged\nline2\nline3\nline4\nline5-unstaged\n",
    )
    .unwrap();

    // Task 1 formats a.txt (verifying line5-unstaged is hidden) and succeeds.
    // Task 2 runs after it (serial concurrency=1) and fails.
    let saw_unstaged = repo.root.join("saw_unstaged");
    let rules = StaticRules::new(vec![
        StaticRule::new(
            "*.txt",
            vec![sh(&format!(
                "if grep -q line5-unstaged a.txt; then touch {}; fi; sed 's/line1-staged/line1-FIXED/' a.txt > a.txt.tmp && mv a.txt.tmp a.txt",
                quote(&saw_unstaged)
            ))],
        ),
        StaticRule::new("*.md", vec![sh("exit 1")]),
    ]);
    let opts = repo
        .options()
        .with_backup(BackupMode::None)
        .with_concurrency(1);

    let outcome = staged_core::run(&opts, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert!(
        !saw_unstaged.exists(),
        "--no-stash must still hide unstaged hunks of partially-staged files"
    );
    assert_eq!(outcome.modified_files, ["a.txt"]);
    // Succeeded task's fix is staged in the index, and unstaged line 5 is merged back on disk.
    assert_eq!(
        repo.git(&["show", ":a.txt"]),
        "line1-FIXED\nline2\nline3\nline4\nline5\n"
    );
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        "line1-FIXED\nline2\nline3\nline4\nline5-unstaged\n"
    );
    assert!(
        repo.git(&["for-each-ref", "refs/staged-backup/"])
            .is_empty(),
        "--no-stash must not create backup refs"
    );
}

/// Skipped commands (later steps in the failing task and unstarted tasks) emit `CommandSkipped`.
#[test]
fn skipped_commands_emit_command_skipped_events() {
    #[derive(Default)]
    struct SkippedRecorder {
        skipped: Mutex<Vec<String>>,
    }
    impl EventSink for SkippedRecorder {
        fn on_event(&self, event: Event<'_>) {
            if let Event::CommandSkipped { command, .. } = event {
                self.skipped.lock().unwrap().push(command.to_owned());
            }
        }
    }

    let repo = Repo::new("skipped-events");
    fs::write(repo.root.join("a.txt"), "a\n").unwrap();
    fs::write(repo.root.join("b.md"), "b\n").unwrap();
    repo.git(&["add", "a.txt", "b.md"]);

    let mut step1 = sh("exit 1");
    step1.title = "step-1-fail".into();
    let mut step2 = sh("true");
    step2.title = "step-2-skipped".into();
    let mut task2_cmd = sh("true");
    task2_cmd.title = "task-2-skipped".into();

    let rules = StaticRules::new(vec![
        StaticRule::new("*.txt", vec![step1, step2]),
        StaticRule::new("*.md", vec![task2_cmd]),
    ]);
    let mut opts = repo.options();
    opts.concurrency = 1;

    let sink = SkippedRecorder::default();
    let outcome = staged_core::run(&opts, &rules, &sink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert_eq!(
        *sink.skipped.lock().unwrap(),
        ["step-2-skipped", "task-2-skipped"]
    );
}

/// `--diff-filter` works without `--diff`, and `--all` runs against all tracked files without
/// needing staged changes.
#[test]
fn diff_filter_without_diff_and_all_mode() {
    let repo = Repo::new("diff-filter-and-all");
    fs::write(repo.root.join("existing.txt"), "v1\n").unwrap();
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-m", "base"]);

    // Modify existing.txt (M) and add fresh.txt (A).
    fs::write(repo.root.join("existing.txt"), "v2\n").unwrap();
    fs::write(repo.root.join("fresh.txt"), "new\n").unwrap();
    repo.git(&["add", "existing.txt", "fresh.txt"]);

    let log_file = repo.root.join("seen.log");
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.txt",
        vec![sh(&format!(
            r#"for f in "$@"; do basename "$f" >> {}; done"#,
            quote(&log_file)
        ))],
    )]);

    // `--diff-filter=A` selects only newly added files.
    let opts = repo
        .options()
        .with_selection(FileSelection::staged_with_filter("A"));
    let outcome = staged_core::run(&opts, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&log_file).unwrap(), "fresh.txt\n");

    // Commit everything so nothing is staged, then run with `--all`.
    let _ = fs::remove_file(&log_file);
    repo.git(&["commit", "-m", "all-committed"]);
    let all_opts = repo.options().with_selection(FileSelection::All);
    let outcome = staged_core::run(&all_opts, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    let mut seen: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    seen.sort();
    assert_eq!(seen, ["a.txt", "existing.txt", "fresh.txt"]);
}

/// Regression tests for review findings P1 #2, P2 #11, P2 #12:
/// - staged symlinks (`AD`, `AT`) are excluded by Git index mode rather than `lstat`;
/// - `--all` skips tracked files deleted in the working tree;
/// - `--diff --diff-filter=D` excludes deleted symlinks.
#[cfg(unix)]
#[test]
fn symlink_index_mode_and_deleted_files_in_all_and_diff() {
    let repo = Repo::new("symlink-and-deleted");
    fs::write(repo.root.join("real.txt"), "real\n").unwrap();
    fs::write(repo.root.join("gone.txt"), "gone\n").unwrap();
    std::os::unix::fs::symlink("real.txt", repo.root.join("old-link.txt")).unwrap();
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-m", "init"]);

    // 1. Stage a symlink, then delete it in worktree (`AD`), and stage another symlink then
    // replace it with a regular file (`AT`). Neither should be handed to tasks!
    std::os::unix::fs::symlink("real.txt", repo.root.join("ad-link.txt")).unwrap();
    std::os::unix::fs::symlink("real.txt", repo.root.join("at-link.txt")).unwrap();
    fs::write(repo.root.join("real.txt"), "real-v2\n").unwrap();
    repo.git(&["add", "ad-link.txt", "at-link.txt", "real.txt"]);
    fs::remove_file(repo.root.join("ad-link.txt")).unwrap();
    fs::remove_file(repo.root.join("at-link.txt")).unwrap();
    fs::write(repo.root.join("at-link.txt"), "regular-replacement\n").unwrap();

    let log_file = repo.root.join("seen.log");
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.txt",
        vec![sh(&format!(
            r#"for f in "$@"; do basename "$f" >> {}; done"#,
            quote(&log_file)
        ))],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&log_file).unwrap(), "real.txt\n");

    // 2. `--all` skips tracked files deleted in the working tree (`gone.txt`) and symlinks.
    let _ = fs::remove_file(&log_file);
    repo.git(&["reset", "--hard", "HEAD"]);
    fs::remove_file(repo.root.join("gone.txt")).unwrap();
    let all_opts = repo.options().with_selection(FileSelection::All);
    let outcome = staged_core::run(&all_opts, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    let mut seen: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    seen.sort();
    assert_eq!(seen, ["a.txt", "real.txt"]);

    // 3. `--diff --diff-filter=D` excludes deleted symlinks (`old-link.txt`).
    let _ = fs::remove_file(&log_file);
    repo.git(&["rm", "old-link.txt", "gone.txt"]);
    repo.git(&["commit", "-m", "delete-link-and-file"]);
    let diff_opts = repo
        .options()
        .with_selection(FileSelection::diff_with_filter("HEAD~1..HEAD", "D"));
    let outcome =
        staged_core::run(&diff_opts, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&log_file).unwrap(), "gone.txt\n");
}

/// Rules that match the same file run at the same time, like lint-staged: users split read-only
/// checks into separate globs to get exactly that (#1). Each task waits for the other to start,
/// so running them in sequence would time out and fail.
#[test]
fn overlapping_rules_that_do_not_look_like_fixers_run_in_parallel() {
    let repo = Repo::new("overlap-parallel");
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let marks = repo.root.join(".git/marks");
    fs::create_dir_all(&marks).unwrap();
    let wait_for = |me: &str, other: &str| {
        sh(&format!(
            "touch {me}; i=0; while [ ! -f {other} ]; do i=$((i+1)); [ $i -gt 300 ] && exit 9; sleep 0.01; done",
            me = quote(&marks.join(me)),
            other = quote(&marks.join(other)),
        ))
    };
    let rules = StaticRules::new(vec![
        StaticRule::new("*.txt", vec![wait_for("left", "right")]),
        StaticRule::new("*", vec![wait_for("right", "left")]),
    ]);
    let options = repo.options().with_concurrency(2);

    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
}

/// Two fixers read a file, take their time, and write it back. In parallel, the last one wins and
/// the other fix is lost. That is what lint-staged does with this config, which its README warns
/// about: `{ "*": "prettier --write", "*.ts": "eslint --fix" }`.
#[test]
fn fixers_of_one_file_keep_each_others_changes() {
    let repo = Repo::new("two-fixers");
    let fixer = |from: &str, to: &str| {
        let script = format!(
            r#"for f in "$@"; do [ -f "$f" ] || continue; text=$(cat "$f"); sleep 0.05; printf '%s\n' "$text" | sed 's/{from}/{to}/' > "$f"; done"#
        );
        let mut command = sh(&script);
        // `sh -c <script> --fix <files>`: only the option shows that this command writes.
        command.args.push("--fix".to_owned());
        command
    };
    fs::write(repo.root.join("a.txt"), "one two\n").unwrap();
    repo.git(&["add", "a.txt"]);
    let rules = StaticRules::new(vec![
        StaticRule::new("*", vec![fixer("one", "1")]),
        StaticRule::new("*.txt", vec![fixer("two", "2")]),
    ]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(repo.git(&["show", ":a.txt"]), "1 2\n");
}

/// `--concurrent false` is how lint-staged users get a fixed order, also when a rule waits.
#[test]
fn one_worker_runs_the_rules_in_declaration_order() {
    let repo = Repo::new("one-worker");
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);
    let log = repo.root.join(".git/order");
    let rule = |name: &str, option: &str| {
        let mut command = sh(&format!("echo {name} >> {}", quote(&log)));
        command.args.push(option.to_owned());
        StaticRule::new("*.txt", vec![command])
    };
    let rules = StaticRules::new(vec![
        rule("first", "--fix"),
        rule("second", "--write"),
        rule("third", "--quiet"),
        rule("fourth", "--fix"),
    ]);
    let options = repo.options().with_concurrency(1);
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "first\nsecond\nthird\nfourth\n"
    );
}

/// A check that is declared as one sees what the fixers leave, although it is declared first.
#[test]
fn a_check_runs_after_the_fixers_of_its_files() {
    use staged_core::Access;

    let repo = Repo::new("check-after-fix");
    fs::write(repo.root.join("a.txt"), "raw\n").unwrap();
    repo.git(&["add", "a.txt"]);
    let rule =
        |access, script: &str| StaticRule::new("*.txt", vec![sh(script)]).with_access(access);
    let rules = StaticRules::new(vec![
        rule(Access::Reads, "grep -q fixed a.txt"),
        rule(Access::Writes, "sleep 0.1; echo fixed > a.txt"),
    ]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
}

/// Staging looks each changed path up directly. When a task replaces a tracked file with a
/// directory, the deletion and the files inside the directory are both staged.
#[test]
fn task_replacing_a_file_with_a_directory_is_staged() {
    let repo = Repo::new("file-to-dir");
    fs::write(repo.root.join("mod.txt"), "module\n").unwrap();
    fs::write(repo.root.join("gone.txt"), "gone\n").unwrap();
    repo.git(&["add", "mod.txt", "gone.txt"]);
    repo.git(&["commit", "-q", "-m", "module"]);
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let rules = StaticRules::new(vec![StaticRule::new(
        "a.txt",
        vec![sh(
            "rm mod.txt gone.txt && mkdir mod.txt && echo inner > mod.txt/index.txt",
        )],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(
        repo.git(&["diff", "--cached", "--name-status", "--no-renames"]),
        "M\ta.txt\nD\tgone.txt\nD\tmod.txt\nA\tmod.txt/index.txt\n"
    );
}

/// A filter that does not round-trip leaves a hidden file different from the index even though no
/// task touched it. That is not a task change.
#[test]
fn hidden_file_with_a_lossy_filter_is_not_a_task_change() {
    let repo = Repo::new("lossy-filter");
    repo.git(&["config", "filter.lossy.smudge", "sed 's/^x$/xx/'"]);
    repo.git(&["config", "filter.lossy.clean", "cat"]);
    fs::write(repo.root.join(".gitattributes"), "*.lossy filter=lossy\n").unwrap();
    fs::write(repo.root.join("f.lossy"), "base\n").unwrap();
    repo.git(&["add", ".gitattributes", "f.lossy"]);
    repo.git(&["commit", "-q", "-m", "filter"]);
    fs::write(repo.root.join("f.lossy"), "x\n").unwrap();
    repo.git(&["add", "f.lossy"]);
    fs::write(repo.root.join("f.lossy"), "x\nunstaged\n").unwrap();

    let rules = StaticRules::new(vec![StaticRule::new("*.lossy", vec![sh("true")])]);
    let options = repo
        .options()
        .with_change_policy(ChangePolicy::FailOnUnstaged);
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(
        outcome.status,
        RunStatus::Success,
        "{:?}",
        outcome.modified_files
    );
    assert_eq!(repo.git(&["cat-file", "-p", ":f.lossy"]), "x\n");
}

/// `--all` and `--diff` only choose the files. A fix is staged, and what the user did not stage
/// stays out of the index, also when a task fails.
#[test]
fn all_and_diff_keep_unstaged_changes_out_of_the_index() {
    for selection in [FileSelection::All, FileSelection::diff("HEAD~1")] {
        for (backup, fails) in [
            (BackupMode::None, false),
            (BackupMode::None, true),
            (BackupMode::StashAndRevert, false),
            (BackupMode::StashAndRevert, true),
        ] {
            let context = format!("selection: {selection:?}, backup: {backup:?}, fails: {fails}");
            let repo = Repo::new("all-and-diff");
            fs::write(repo.root.join("b.txt"), "raw\n").unwrap();
            repo.git(&["add", "b.txt"]);
            repo.git(&["commit", "-q", "-m", "b"]);
            repo.stage_partial();

            let script = format!(
                r#"grep -q unstaged "$@" && exit 9
                for f; do sed 's/^raw$/fixed/; s/^staged$/fixed/' "$f" > .git/new && cat .git/new > "$f"; done
                exit {}"#,
                i32::from(fails)
            );
            let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![sh(&script)])]);
            let options = repo
                .options()
                .with_selection(selection.clone())
                .with_backup(backup);
            let outcome =
                staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
            let status = if fails {
                RunStatus::TaskFailed
            } else {
                RunStatus::Success
            };
            assert_eq!(outcome.status, status, "{context}");

            // Without a backup, the fixes stay, like in a run on staged files.
            let is_restored = fails && backup == BackupMode::StashAndRevert;
            let (a, b) = if is_restored {
                (STAGED.to_owned(), "raw\n")
            } else {
                (STAGED.replace("staged", "fixed"), "fixed\n")
            };
            let on_disk = |name: &str| fs::read_to_string(repo.root.join(name)).unwrap();
            assert_eq!(repo.git(&["show", ":a.txt"]), a, "{context}");
            assert_eq!(on_disk("a.txt"), format!("{a}unstaged\n"), "{context}");
            assert_eq!(repo.git(&["show", ":b.txt"]), b, "{context}");
            assert_eq!(on_disk("b.txt"), b, "{context}");
            assert_eq!(repo.git(&["for-each-ref", "refs/staged-backup"]), "");
        }
    }
}

/// `--diff` can check a repository in the middle of a merge, where Git cannot make a backup.
#[test]
fn diff_works_next_to_conflicts_but_not_with_a_backup() {
    let repo = Repo::new("diff-conflict");
    fs::write(repo.root.join("b.txt"), "b\n").unwrap();
    repo.git(&["add", "b.txt"]);
    repo.git(&["commit", "-q", "-m", "b"]);
    repo.git(&["checkout", "-q", "-b", "other", "HEAD~1"]);
    fs::write(repo.root.join("a.txt"), "other\n").unwrap();
    repo.git(&["commit", "-q", "-am", "other"]);
    repo.git(&["checkout", "-q", "main"]);
    fs::write(repo.root.join("a.txt"), "main\n").unwrap();
    repo.git(&["commit", "-q", "-am", "main"]);
    let merge = Command::new("git")
        .current_dir(&repo.root)
        .args(["merge", "-q", "other"])
        .output()
        .unwrap();
    assert!(!merge.status.success());

    let index = repo.git(&["ls-files", "--stage"]);
    let rules = StaticRules::new(vec![StaticRule::new("b.txt", vec![sh("echo x >> b.txt")])]);
    let options = repo
        .options()
        .with_selection(FileSelection::diff("HEAD~2..HEAD"))
        .with_backup(BackupMode::None);
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(repo.git(&["ls-files", "--stage"]), index);

    let options = options.with_backup(BackupMode::StashAndRevert);
    let error = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new());
    assert!(error.unwrap_err().to_string().contains("unmerged"));
}

/// With `D` in `--diff-filter`, tasks get the names of files whose deletion is staged.
#[test]
fn a_task_can_get_and_restore_deleted_files() {
    let names = r#"test "$(basename "$1") $(basename "$2")" = "a.txt b.txt""#;
    let restore = "git reset -q -- a.txt && git checkout -q -- a.txt";
    // The script, what to do before it, its status, and a.txt afterwards.
    let cases = [
        (names, "", RunStatus::Success, None),
        (restore, "", RunStatus::Success, Some("base\n")),
        // A failure undoes that too.
        (
            "git reset -q -- a.txt && git checkout -q -- a.txt && false",
            "",
            RunStatus::TaskFailed,
            None,
        ),
        // Nobody could get this back.
        (
            "echo new > a.txt && false",
            "",
            RunStatus::TaskFailed,
            Some("new\n"),
        ),
        // The user kept the file, but not in Git, which has this version nowhere.
        ("false", "base\n", RunStatus::TaskFailed, Some("base\n")),
        (
            "echo new > a.txt && false",
            "user\n",
            RunStatus::TaskFailed,
            Some("user\n"),
        ),
        (
            "rm a.txt && false",
            "user\n",
            RunStatus::TaskFailed,
            Some("user\n"),
        ),
    ];
    for (script, kept, status, expected) in cases {
        let repo = Repo::new("deleted");
        repo.git(&["rm", "-q", "a.txt"]);
        fs::write(repo.root.join("b.txt"), "b\n").unwrap();
        repo.git(&["add", "b.txt"]);
        if !kept.is_empty() {
            fs::write(repo.root.join("a.txt"), kept).unwrap();
            // The usual reason to take a file out of Git.
            fs::write(repo.root.join(".git/info/exclude"), "a.txt\n").unwrap();
        }
        let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![sh(script)])]);
        let options = repo
            .options()
            .with_selection(FileSelection::staged_with_filter("ACMRD"));
        let outcome =
            staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(outcome.status, status, "{script}");
        let on_disk = fs::read_to_string(repo.root.join("a.txt")).ok();
        assert_eq!(on_disk.as_deref(), expected, "{script}");
    }
}

/// `--all` and `--diff` also run tasks on files that only have unstaged changes. To stage the fix
/// would stage these changes too.
#[test]
fn a_fix_in_a_file_with_only_unstaged_changes_is_not_staged() {
    for selection in [FileSelection::All, FileSelection::diff("HEAD")] {
        for (fails, adds) in [(false, ""), (true, ""), (false, "git add -- \"$@\";")] {
            let repo = Repo::new("drafts");
            fs::write(repo.root.join("a.txt"), "draft\n").unwrap();
            fs::write(repo.root.join("new.txt"), "draft\n").unwrap();
            repo.git(&["add", "-N", "new.txt"]);
            fs::write(repo.root.join("staged.txt"), "staged\n").unwrap();
            repo.git(&["add", "staged.txt"]);

            let script = format!(
                r#"for f; do echo fixed >> "$f"; done; {adds} exit {}"#,
                i32::from(fails)
            );
            let options = repo
                .options()
                .with_selection(selection.clone())
                .with_backup(BackupMode::None);
            let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![sh(&script)])]);
            staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();

            let context = format!("selection: {selection:?}, {script}");
            let on_disk = |name: &str| fs::read_to_string(repo.root.join(name)).unwrap();
            assert_eq!(repo.git(&["show", ":a.txt"]), "base\n", "{context}");
            assert_eq!(on_disk("a.txt"), "draft\nfixed\n", "{context}");
            assert_eq!(repo.git(&["show", ":new.txt"]), "", "{context}");
            let status = repo.git(&["status", "--porcelain", "new.txt"]);
            assert_eq!(status, " A new.txt\n", "{context}");
            assert_eq!(on_disk("new.txt"), "draft\nfixed\n", "{context}");
            let staged = repo.git(&["show", ":staged.txt"]);
            assert_eq!(staged, "staged\nfixed\n", "{context}");
        }
    }
}

/// A run with `--all` or `--diff` does not need a commit. But when there is one, it must not
/// become empty.
#[test]
fn all_and_diff_notice_an_empty_commit() {
    for selection in [FileSelection::All, FileSelection::diff("HEAD~1")] {
        let repo = Repo::new("empty-commit");
        fs::write(repo.root.join("a.txt"), "second\n").unwrap();
        repo.git(&["commit", "-q", "-am", "second"]);
        let undo = sh("git show HEAD:a.txt > .git/a && cat .git/a > a.txt");
        let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![undo])]);
        let run = |allow_empty: bool| {
            let options = repo
                .options()
                .with_selection(selection.clone())
                .with_allow_empty(allow_empty);
            staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new())
                .unwrap()
                .status
        };
        assert_eq!(run(false), RunStatus::Success, "nothing staged");
        for (allow_empty, status) in [(false, RunStatus::EmptyCommit), (true, RunStatus::Success)] {
            fs::write(repo.root.join("a.txt"), "third\n").unwrap();
            repo.git(&["add", "a.txt"]);
            assert_eq!(run(allow_empty), status, "selection: {selection:?}");
        }
    }
}

/// A resolver can start to read files when no other run hides them. This run hides them later.
#[test]
fn a_resolver_is_called_at_the_right_moments() {
    struct Moments {
        root: PathBuf,
        log: Arc<Mutex<Vec<String>>>,
    }
    impl Moments {
        fn note(&self, moment: &str) {
            let content = fs::read_to_string(self.root.join("a.txt")).unwrap();
            let sees = content.lines().last().unwrap_or_default();
            self.log.lock().unwrap().push(format!("{moment}: {sees}"));
        }
    }
    impl CommandResolver for Moments {
        fn is_pure(&self) -> bool {
            false
        }
        fn started(&self, repo_root: &Path, _cancel: &CancelToken) {
            let lock = fs::File::open(repo_root.join(".git/staged.lock")).unwrap();
            assert!(lock.try_lock().is_err(), "the run has the lock");
            self.note("started");
        }
        fn resolve(&self, _ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            self.note("resolve");
            fs::write(self.root.join("a.txt"), "changed\n").unwrap();
            Err(ResolveError::Custom("broken config".to_owned()))
        }
    }
    struct Backup(Arc<Mutex<Vec<String>>>);
    impl EventSink for Backup {
        fn on_event(&self, event: Event<'_>) {
            if let Event::BackupCreated { .. } = event {
                self.0.lock().unwrap().push("backup".to_owned());
            }
        }
    }

    let repo = Repo::new("moments");
    repo.stage_partial();
    let log = Arc::new(Mutex::new(Vec::new()));
    let moments = Moments {
        root: repo.root.clone(),
        log: Arc::clone(&log),
    };
    let sink = Backup(Arc::clone(&log));
    let outcome = staged_core::run(&repo.options(), &moments, &sink, &CancelToken::new());
    assert!(outcome.unwrap_err().to_string().contains("broken config"));
    let expected = ["started: unstaged", "backup", "resolve: three"];
    assert_eq!(*log.lock().unwrap(), expected);
    // Whatever it wrote is undone.
    let on_disk = fs::read_to_string(repo.root.join("a.txt")).unwrap();
    assert_eq!(on_disk, format!("{STAGED}unstaged\n"));
}

/// A resolver that runs code of the user can end it before the run keeps or undoes changes. Whatever
/// it still writes is not lost on the user.
#[test]
fn a_resolver_hears_when_no_task_runs_any_more() {
    struct Callback(bool);
    impl TaskCallback for Callback {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            CallbackResult::new(self.0, "")
        }
    }
    struct Finishing {
        root: PathBuf,
        /// Whether the task passes, or `None` without a task.
        task: Option<Result<bool, &'static str>>,
        end: Result<(), &'static str>,
        heard: Mutex<Vec<bool>>,
    }
    impl CommandResolver for Finishing {
        fn is_pure_for(&self, ctx: &ResolveContext<'_>) -> bool {
            assert_eq!(ctx.hidden, ["a.txt"]);
            assert!(!ctx.hides_untracked);
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let Some(task) = self.task else {
                return Ok(Vec::new());
            };
            let passes = task.map_err(|error| ResolveError::Custom(error.to_owned()))?;
            let action = TaskAction::callback("task", Arc::new(Callback(passes)));
            let files = ctx.staged_files.iter().map(|it| it.repo_path.clone());
            Ok(vec![ResolvedTask::new(
                "task",
                vec![vec![action]],
                files.collect(),
            )])
        }
        fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
            self.heard.lock().unwrap().push(succeeded);
            fs::write(self.root.join("a.txt"), "late\n").unwrap();
            self.end
                .map_err(|error| ResolveError::Custom(error.to_owned()))
        }
    }

    for (task, end, heard, expected) in [
        (Some(Ok(true)), Ok(()), true, Ok(RunStatus::MergeConflict)),
        (
            Some(Ok(true)),
            Err("late error"),
            true,
            Ok(RunStatus::TaskFailed),
        ),
        (Some(Ok(false)), Ok(()), false, Ok(RunStatus::TaskFailed)),
        (
            Some(Ok(false)),
            Err("late error"),
            false,
            Ok(RunStatus::TaskFailed),
        ),
        (
            Some(Err("no task")),
            Err("late error"),
            false,
            Err("no task"),
        ),
        (None, Ok(()), true, Ok(RunStatus::NoMatchingTasks)),
        (None, Err("late error"), true, Err("late error")),
    ] {
        let repo = Repo::new("finished");
        repo.stage_partial();
        let resolver = Finishing {
            root: repo.root.clone(),
            task,
            end,
            heard: Mutex::default(),
        };
        let sink = Recorder::default();
        let outcome = staged_core::run(&repo.options(), &resolver, &sink, &CancelToken::new());
        let context = format!("{task:?} {end:?}");
        match (outcome, expected) {
            (Ok(outcome), Ok(status)) => assert_eq!(outcome.status, status, "{context}"),
            (Err(error), Err(message)) => {
                assert!(error.to_string().contains(message), "{context}: {error}");
            }
            (outcome, _) => panic!("{context}: {outcome:?}"),
        }
        assert_eq!(*resolver.heard.lock().unwrap(), [heard], "{context}");
        let on_disk = fs::read_to_string(repo.root.join("a.txt")).unwrap();
        assert_eq!(on_disk, format!("{STAGED}unstaged\n"), "{context}");
        assert_eq!(repo.git(&["show", ":a.txt"]), STAGED, "{context}");
    }
}

#[cfg(unix)]
#[test]
fn a_process_tree_ends_with_everything_it_started() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let is_running = |pid: &str| {
        let status = Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status();
        status.unwrap().success()
    };
    let mut command = Command::new("sh");
    // The second one does not react to a request to end.
    let script = "sleep 30 & echo $!; (trap '' TERM; sleep 30) & echo $!; wait";
    command.args(["-c", script]).stdout(Stdio::piped());
    let mut tree = staged_core::__private::ProcessTree::spawn(&mut command).unwrap();
    let stdout = BufReader::new(tree.take_stdout().unwrap());
    let pids: Vec<String> = stdout.lines().take(2).map(Result::unwrap).collect();
    assert!(pids.iter().all(|pid| is_running(pid)), "{pids:?}");
    assert!(!tree.kill().unwrap().success());
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(!pids.iter().any(|pid| is_running(pid)), "{pids:?}");

    // Also when the first one ends by itself, and then its status stays the same.
    let mut command = Command::new("sh");
    let script = "sleep 30 >&2 & echo $!; exit 7";
    command.args(["-c", script]).stdout(Stdio::piped());
    let mut tree = staged_core::__private::ProcessTree::spawn(&mut command).unwrap();
    let stdout = BufReader::new(tree.take_stdout().unwrap());
    let pid = stdout.lines().next().unwrap().unwrap();
    let status = loop {
        if let Some(status) = tree.try_wait().unwrap() {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert_eq!(status.code(), Some(7));
    assert_eq!(tree.kill().unwrap().code(), Some(7));
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(!is_running(&pid));
}

/// After `git rm --cached`, only the disk has the file. A rollback restores its bytes and its
/// permissions, although Git would change both.
#[cfg(unix)]
#[test]
fn a_file_that_left_git_is_restored_exactly() {
    use std::os::unix::fs::PermissionsExt;

    for (hide_all, is_ignored) in [(false, false), (false, true), (true, false), (true, true)] {
        let repo = Repo::new("left-git");
        fs::write(repo.root.join(".gitattributes"), "a.txt text eol=lf\n").unwrap();
        fs::write(repo.root.join("b.txt"), "b\n").unwrap();
        repo.git(&["add", ".gitattributes", "b.txt"]);
        repo.git(&["rm", "-q", "--cached", "a.txt"]);
        let secret = repo.root.join("a.txt");
        fs::write(&secret, "secret\r\n").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        if is_ignored {
            fs::write(repo.root.join(".git/info/exclude"), "a.txt\n").unwrap();
        }
        if !hide_all {
            // Git refuses to store this file now, which is no reason to refuse the commit.
            repo.git(&["config", "core.safecrlf", "true"]);
        }

        let context = format!("hide all: {hide_all}, ignored: {is_ignored}");
        let run = |script: &str, diff_filter: Option<&str>| {
            let options = repo
                .options()
                .with_hide(if hide_all {
                    HideMode::All
                } else {
                    HideMode::PartiallyStaged
                })
                .with_selection(match diff_filter {
                    Some(filter) => FileSelection::staged_with_filter(filter),
                    None => FileSelection::staged(),
                });
            let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![sh(script)])]);
            staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new())
                .unwrap()
                .status
        };
        let write_and_fail = "rm -f a.txt; echo task > a.txt; false";
        for (script, filter, status) in [
            (write_and_fail, Some("ACMRD"), RunStatus::TaskFailed),
            (write_and_fail, None, RunStatus::TaskFailed),
            ("true", None, RunStatus::Success),
        ] {
            assert_eq!(run(script, filter), status, "{context}");
            assert_eq!(fs::read(&secret).unwrap(), b"secret\r\n", "{context}");
            let mode = fs::metadata(&secret).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{context}");
        }
    }
}

/// A formatter would work on everything in the directory.
#[test]
fn a_task_does_not_get_a_directory_in_the_place_of_a_file() {
    let repo = Repo::new("directory-in-place");
    repo.git(&["rm", "-q", "a.txt"]);
    fs::create_dir(repo.root.join("a.txt")).unwrap();
    fs::write(repo.root.join("a.txt/draft"), "draft\n").unwrap();
    let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![sh("rm -rf \"$@\"")])]);
    for selection in [
        FileSelection::staged_with_filter("ACMRD"),
        FileSelection::All,
        FileSelection::diff_with_filter("HEAD", "ACMRD"),
    ] {
        let options = repo.options().with_selection(selection);
        staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
        let draft = fs::read_to_string(repo.root.join("a.txt/draft")).unwrap();
        assert_eq!(draft, "draft\n");
    }
}

#[test]
fn normal_exit_does_not_hang_on_grandchild_holding_stdout() {
    let repo = Repo::new("grandchild-pipe");
    fs::write(repo.root.join("a.txt"), "staged\n").unwrap();
    repo.git(&["add", "a.txt"]);
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.txt",
        vec![sh("printf 'ok\\n'; sleep 30 & exit 0")],
    )]);
    let started = std::time::Instant::now();
    let outcome = staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new())
        .expect("run succeeds");
    assert_eq!(outcome.status, RunStatus::Success);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "task hung waiting for background grandchild holding stdout: {:?}",
        started.elapsed()
    );
    assert_eq!(outcome.task_results[0].outputs[0].stdout, b"ok\n");
}

/// Host callbacks receive the live `CancelToken` so long-running in-process work can stop
/// promptly when the run is cancelled.
#[test]
fn task_callback_observes_live_cancel_token() {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    struct CancellableCallback {
        started: Arc<AtomicBool>,
        saw_cancel: Arc<AtomicBool>,
    }

    impl TaskCallback for CancellableCallback {
        fn run(&self, _files: &[String], cancel: &CancelToken) -> CallbackResult {
            self.started.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if cancel.is_cancelled() {
                    self.saw_cancel.store(true, Ordering::Release);
                    return CallbackResult::failed("cancelled in callback");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            CallbackResult::ok("")
        }
    }

    struct SingleCallbackResolver(Arc<CancellableCallback>);
    impl CommandResolver for SingleCallbackResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            assert!(!ctx.cancel.is_cancelled());
            let files = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            let steps = vec![vec![TaskAction::callback("cancellable", self.0.clone())]];
            Ok(vec![ResolvedTask::new("*.txt", steps, files)])
        }
    }

    let repo = Repo::new("callback-cancel");
    repo.stage_partial();

    let started = Arc::new(AtomicBool::new(false));
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let callback = Arc::new(CancellableCallback {
        started: Arc::clone(&started),
        saw_cancel: Arc::clone(&saw_cancel),
    });

    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let started_watch = Arc::clone(&started);
    let watcher = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started_watch.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        trigger.cancel();
    });

    let started_at = Instant::now();
    let outcome = staged_core::run(
        &repo.options(),
        &SingleCallbackResolver(callback),
        &staged_core::NoopEventSink,
        &cancel,
    )
    .unwrap();
    watcher.join().unwrap();

    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert!(saw_cancel.load(Ordering::Acquire));
    assert!(outcome.task_results[0].cancelled);
    assert!(started_at.elapsed() < Duration::from_secs(3));
    assert_eq!(repo.git(&["show", ":a.txt"]), STAGED);
}

/// A failing sibling task propagates cancellation into active callbacks when `continue_on_error`
/// is false (reporting `TaskFailed`, not `Cancelled`), and lets them finish when
/// `continue_on_error` is true.
#[test]
fn failed_sibling_cancels_active_callback_and_respects_continue_on_error() {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    struct WaitForCancelOrTimeout {
        started: Arc<AtomicBool>,
        saw_cancel: Arc<AtomicBool>,
        max_wait: Duration,
    }
    impl TaskCallback for WaitForCancelOrTimeout {
        fn run(&self, _files: &[String], cancel: &CancelToken) -> CallbackResult {
            self.started.store(true, Ordering::Release);
            let deadline = Instant::now() + self.max_wait;
            while Instant::now() < deadline {
                if cancel.is_cancelled() {
                    self.saw_cancel.store(true, Ordering::Release);
                    return CallbackResult::failed("stopped by sibling");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            CallbackResult::ok("completed")
        }
    }

    struct FailAfterStart(Arc<AtomicBool>);
    impl TaskCallback for FailAfterStart {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.0.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            CallbackResult::failed("failed sibling")
        }
    }

    struct TwoCallbacksResolver {
        failing: Arc<FailAfterStart>,
        waiting: Arc<WaitForCancelOrTimeout>,
    }
    impl CommandResolver for TwoCallbacksResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let files: Vec<String> = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            Ok(vec![
                ResolvedTask::new(
                    "failing",
                    vec![vec![TaskAction::callback("fail", self.failing.clone())]],
                    files.clone(),
                ),
                ResolvedTask::new(
                    "waiting",
                    vec![vec![TaskAction::callback("wait", self.waiting.clone())]],
                    files,
                ),
            ])
        }
    }

    // Part A: fail-fast cancels the active sibling callback while preserving `TaskFailed`.
    let repo = Repo::new("sibling-callback-failfast");
    repo.stage_partial();
    let started = Arc::new(AtomicBool::new(false));
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let resolver = TwoCallbacksResolver {
        failing: Arc::new(FailAfterStart(Arc::clone(&started))),
        waiting: Arc::new(WaitForCancelOrTimeout {
            started: Arc::clone(&started),
            saw_cancel: Arc::clone(&saw_cancel),
            max_wait: Duration::from_secs(10),
        }),
    };
    let cancel = CancelToken::new();
    let t0 = Instant::now();
    let outcome = staged_core::run(
        &repo.options().with_concurrency(2),
        &resolver,
        &staged_core::NoopEventSink,
        &cancel,
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert!(!cancel.is_cancelled(), "caller token must stay uncancelled");
    assert!(saw_cancel.load(Ordering::Acquire));
    assert!(t0.elapsed() < Duration::from_secs(4));
    let failing_res = outcome
        .task_results
        .iter()
        .find(|r| r.label == "failing")
        .unwrap();
    let waiting_res = outcome
        .task_results
        .iter()
        .find(|r| r.label == "waiting")
        .unwrap();
    assert!(!failing_res.success && !failing_res.cancelled);
    assert!(!waiting_res.success && waiting_res.cancelled);

    // Part B: `continue_on_error` does NOT cancel the sibling callback.
    let started2 = Arc::new(AtomicBool::new(false));
    let saw_cancel2 = Arc::new(AtomicBool::new(false));
    let resolver2 = TwoCallbacksResolver {
        failing: Arc::new(FailAfterStart(Arc::clone(&started2))),
        waiting: Arc::new(WaitForCancelOrTimeout {
            started: Arc::clone(&started2),
            saw_cancel: Arc::clone(&saw_cancel2),
            max_wait: Duration::from_millis(120),
        }),
    };
    let outcome2 = staged_core::run(
        &repo
            .options()
            .with_concurrency(2)
            .with_continue_on_error(true),
        &resolver2,
        &staged_core::NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome2.status, RunStatus::TaskFailed);
    assert!(!saw_cancel2.load(Ordering::Acquire));
    let waiting_res2 = outcome2
        .task_results
        .iter()
        .find(|r| r.label == "waiting")
        .unwrap();
    assert!(waiting_res2.success && !waiting_res2.cancelled);
}

/// Cancellation observed during resolution returns `RunStatus::Cancelled` instead of a resolver
/// error or `NoMatchingTasks`, calls `finished(false)` once, and restores pre-run backups even
/// under `BackupMode::StashOnly` (`--no-revert`).
#[test]
fn cancelled_resolver_returns_cancelled_status() {
    struct CancellingResolver {
        pure: bool,
        return_empty: bool,
        overwrite_draft: Option<PathBuf>,
        finished_calls: Mutex<Vec<bool>>,
    }
    impl CommandResolver for CancellingResolver {
        fn is_pure(&self) -> bool {
            self.pure
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if let Some(draft) = &self.overwrite_draft {
                fs::write(draft, "generated\n").unwrap();
            }
            ctx.cancel.cancel();
            if self.return_empty {
                Ok(Vec::new())
            } else {
                Err(ResolveError::Custom("cancelled".to_owned()))
            }
        }
        fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
            self.finished_calls.lock().unwrap().push(succeeded);
            Ok(())
        }
    }

    for (pure, return_empty, backup) in [
        (true, false, BackupMode::StashAndRevert),
        (true, true, BackupMode::StashAndRevert),
        (false, false, BackupMode::StashAndRevert),
        (false, true, BackupMode::StashAndRevert),
        (false, false, BackupMode::StashOnly),
        (false, true, BackupMode::StashOnly),
    ] {
        let repo = Repo::new("resolver-cancel");
        fs::write(repo.root.join("draft.md"), "base-draft\n").unwrap();
        repo.git(&["add", "draft.md"]);
        repo.git(&["commit", "-q", "-m", "add draft"]);
        repo.stage_partial();
        fs::write(repo.root.join("draft.md"), "precious-draft\n").unwrap();

        let resolver = CancellingResolver {
            pure,
            return_empty,
            overwrite_draft: (!pure).then(|| repo.root.join("draft.md")),
            finished_calls: Mutex::new(Vec::new()),
        };
        let cancel = CancelToken::new();
        let outcome = staged_core::run(
            &repo.options().with_backup(backup),
            &resolver,
            &staged_core::NoopEventSink,
            &cancel,
        )
        .unwrap();
        let ctx_label = format!("pure={pure} empty={return_empty} backup={backup:?}");
        assert_eq!(outcome.status, RunStatus::Cancelled, "{ctx_label}");
        assert_eq!(
            *resolver.finished_calls.lock().unwrap(),
            vec![false],
            "{ctx_label}: finished(false) must run exactly once"
        );
        assert_eq!(repo.git(&["show", ":a.txt"]), STAGED, "{ctx_label}");
        assert_eq!(
            fs::read_to_string(repo.root.join("a.txt")).unwrap(),
            format!("{STAGED}unstaged\n"),
            "{ctx_label}"
        );
        assert_eq!(
            fs::read_to_string(repo.root.join("draft.md")).unwrap(),
            "precious-draft\n",
            "{ctx_label}: visible draft overwritten by cancelled resolver must be restored"
        );
    }
}

/// Calling `cancel.cancel()` from inside a `TaskCallback` cancels the entire run (both when the
/// callback returns `success: true` and `success: false`), skips later steps, and rolls back edits.
#[test]
fn callback_calling_cancel_cancels_the_run_and_skips_later_steps() {
    use std::sync::atomic::AtomicBool;

    struct SelfCancellingCallback {
        succeed: bool,
    }
    impl TaskCallback for SelfCancellingCallback {
        fn run(&self, files: &[String], cancel: &CancelToken) -> CallbackResult {
            for file in files {
                fs::write(file, "partial edit\n").unwrap();
            }
            cancel.cancel();
            CallbackResult::new(self.succeed, "requested cancel")
        }
    }

    struct MustNotRunCallback(Arc<AtomicBool>);
    impl TaskCallback for MustNotRunCallback {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            self.0.store(true, Ordering::Release);
            CallbackResult::ok("")
        }
    }

    struct TwoStepResolver {
        succeed: bool,
        second_ran: Arc<AtomicBool>,
    }
    impl CommandResolver for TwoStepResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let files: Vec<String> = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            let steps = vec![
                vec![TaskAction::callback(
                    "step-1-cancels",
                    Arc::new(SelfCancellingCallback {
                        succeed: self.succeed,
                    }),
                )],
                vec![TaskAction::callback(
                    "step-2-skipped",
                    Arc::new(MustNotRunCallback(Arc::clone(&self.second_ran))),
                )],
            ];
            Ok(vec![ResolvedTask::new("*.txt", steps, files)])
        }
    }

    for succeed in [true, false] {
        let repo = Repo::new("callback-self-cancel");
        repo.stage_partial();
        let second_ran = Arc::new(AtomicBool::new(false));
        let cancel = CancelToken::new();
        let outcome = staged_core::run(
            &repo.options(),
            &TwoStepResolver {
                succeed,
                second_ran: Arc::clone(&second_ran),
            },
            &staged_core::NoopEventSink,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            outcome.status,
            RunStatus::Cancelled,
            "succeed={succeed}: callback cancel must cancel the run"
        );
        assert!(cancel.is_cancelled(), "succeed={succeed}");
        assert!(outcome.task_results[0].cancelled, "succeed={succeed}");
        assert!(
            !second_ran.load(Ordering::Acquire),
            "succeed={succeed}: step 2 must not start after cancellation"
        );
        assert_eq!(repo.git(&["show", ":a.txt"]), STAGED, "succeed={succeed}");
        assert_eq!(
            fs::read_to_string(repo.root.join("a.txt")).unwrap(),
            format!("{STAGED}unstaged\n"),
            "succeed={succeed}"
        );
    }
}

#[test]
fn recovery_info_and_run_options_builders_cover_typed_api() {
    struct RewriteCallback;
    impl TaskCallback for RewriteCallback {
        fn run(&self, files: &[String], _cancel: &CancelToken) -> CallbackResult {
            for file in files {
                fs::write(file, "rewritten\n").unwrap();
            }
            CallbackResult::ok("")
        }
    }

    struct RewriteResolver;
    impl CommandResolver for RewriteResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let files: Vec<String> = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            let steps = vec![vec![TaskAction::callback(
                "rewrite",
                Arc::new(RewriteCallback),
            )]];
            Ok(vec![ResolvedTask::new("*.txt", steps, files)])
        }
    }

    let opts = RunOptions::new("/tmp/project")
        .with_repo_root("/tmp")
        .with_selection(FileSelection::diff_with_filter("main...HEAD", "AM"))
        .with_backup(BackupMode::StashOnly)
        .with_hide(HideMode::Unstaged)
        .with_change_policy(ChangePolicy::FailOnAny)
        .with_allow_empty(true)
        .with_relative(true)
        .with_continue_on_error(true)
        .with_concurrency(0)
        .with_cache(CacheMode::Off)
        .with_max_arg_length(4096);

    assert_eq!(opts.cwd, PathBuf::from("/tmp/project"));
    assert_eq!(opts.repo_root, Some(PathBuf::from("/tmp")));
    assert_eq!(opts.backup, BackupMode::StashOnly);
    assert_eq!(opts.hide, HideMode::Unstaged);
    assert_eq!(opts.change_policy, ChangePolicy::FailOnAny);
    assert!(opts.allow_empty);
    assert!(opts.relative);
    assert!(opts.continue_on_error);
    assert_eq!(opts.concurrency, 1);
    assert_eq!(opts.cache, CacheMode::Off);
    assert_eq!(opts.max_arg_length, Some(4096));

    // Also verify RecoveryInfo command helpers on a live `--no-revert` conflict (cross-platform).
    let repo = Repo::new("recovery-helpers");
    repo.stage_partial();
    let conflict_opts = repo
        .options()
        .with_change_policy(ChangePolicy::FailOnUnstaged)
        .with_backup(BackupMode::StashOnly);
    let outcome = staged_core::run(
        &conflict_opts,
        &RewriteResolver,
        &staged_core::NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    let recovery = outcome.recovery.expect("recovery info");
    let preserved = recovery.backup.as_ref().expect("preserved backup");
    let backup_ref = preserved.backup_ref.as_ref().expect("backup ref");
    assert!(preserved.stash_compatible);
    assert_eq!(
        recovery.stash_apply_command(),
        Some(format!("git stash apply --index {}", backup_ref.commit))
    );
    assert_eq!(
        recovery.delete_ref_command(),
        Some(format!(
            "git update-ref --no-deref -d {} {}",
            backup_ref.name, backup_ref.commit
        ))
    );
}

#[test]
fn resolver_finished_called_on_early_exit_and_errors() {
    use std::sync::atomic::AtomicUsize;

    struct LifecycleResolver {
        fail_resolve: bool,
        emit_task: bool,
        cancel_in_resolve: bool,
        started: AtomicUsize,
        finished: Mutex<Vec<bool>>,
    }

    impl LifecycleResolver {
        fn new(fail_resolve: bool, emit_task: bool) -> Self {
            Self {
                fail_resolve,
                emit_task,
                cancel_in_resolve: false,
                started: AtomicUsize::new(0),
                finished: Mutex::new(Vec::new()),
            }
        }
    }

    impl CommandResolver for LifecycleResolver {
        fn started(&self, _repo_root: &Path, _cancel: &CancelToken) {
            self.started.fetch_add(1, Ordering::Relaxed);
        }

        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if self.cancel_in_resolve {
                ctx.cancel.cancel();
                return Err(ResolveError::Custom("cancelled".to_owned()));
            }
            if self.fail_resolve {
                return Err(ResolveError::Custom("synthetic resolve failure".to_owned()));
            }
            if !self.emit_task {
                return Ok(Vec::new());
            }
            let files = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            Ok(vec![ResolvedTask::new(
                "*.txt",
                vec![vec![TaskAction::Command(sh("true"))]],
                files,
            )])
        }

        fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
            self.finished.lock().unwrap().push(succeeded);
            Ok(())
        }
    }

    // 1. NoStagedFiles -> started(1), finished([true]).
    let repo = Repo::new("resolver-lifecycle");
    let resolver = LifecycleResolver::new(false, true);
    let out = staged_core::run(
        &repo.options(),
        &resolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(out.status, RunStatus::NoStagedFiles);
    assert_eq!(resolver.started.load(Ordering::Relaxed), 1);
    assert_eq!(*resolver.finished.lock().unwrap(), vec![true]);

    // 2. NoMatchingTasks -> started(1), finished([true]).
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);
    let resolver = LifecycleResolver::new(false, false);
    let out = staged_core::run(
        &repo.options(),
        &resolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(out.status, RunStatus::NoMatchingTasks);
    assert_eq!(resolver.started.load(Ordering::Relaxed), 1);
    assert_eq!(*resolver.finished.lock().unwrap(), vec![true]);

    // 3. Pure resolve() error -> started(1), finished([false]).
    let resolver = LifecycleResolver::new(true, false);
    let err = staged_core::run(
        &repo.options(),
        &resolver,
        &NoopEventSink,
        &CancelToken::new(),
    );
    assert!(err.is_err());
    assert_eq!(resolver.started.load(Ordering::Relaxed), 1);
    assert_eq!(*resolver.finished.lock().unwrap(), vec![false]);

    // 4. plan() with NoStagedFiles -> started(1), finished([true]).
    let empty_repo = Repo::new("resolver-plan-lifecycle");
    let resolver = LifecycleResolver::new(false, true);
    let plan = staged_core::plan(&empty_repo.options(), &resolver, &CancelToken::new()).unwrap();
    assert_eq!(plan.staged_files.len(), 0);
    assert_eq!(resolver.started.load(Ordering::Relaxed), 1);
    assert_eq!(*resolver.finished.lock().unwrap(), vec![true]);

    // 5a. plan() with pre-cancelled token exits before `started()`, so `finished()` is not called.
    let resolver = LifecycleResolver::new(false, true);
    let cancel = CancelToken::new();
    cancel.cancel();
    let plan = staged_core::plan(&repo.options(), &resolver, &cancel).unwrap();
    assert!(plan.cancelled);
    assert_eq!(plan.tasks.len(), 0);
    assert_eq!(resolver.started.load(Ordering::Relaxed), 0);
    assert_eq!(*resolver.finished.lock().unwrap(), Vec::<bool>::new());

    // 5b. plan() cancelled during `resolve()` calls `finished(false)` and reports `cancelled`.
    let mut resolver = LifecycleResolver::new(false, true);
    resolver.cancel_in_resolve = true;
    let cancel = CancelToken::new();
    let plan = staged_core::plan(&repo.options(), &resolver, &cancel).unwrap();
    assert!(plan.cancelled);
    assert_eq!(plan.tasks.len(), 0);
    assert_eq!(resolver.started.load(Ordering::Relaxed), 1);
    assert_eq!(*resolver.finished.lock().unwrap(), vec![false]);
}

#[test]
fn plan_respects_cancel_and_reports_unusable_inputs_and_cache_unavailable() {
    use staged_core::Access;

    let repo = Repo::new("plan-cache-diagnostics");
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);

    // 1. Unusable `inputs` pattern matching no files is surfaced as CacheStatus::Unusable.
    let mut rule = StaticRule::new("*.txt", vec![sh("true")]);
    rule.access = Some(Access::Reads);
    rule.inputs = vec!["does-not-exist.cfg".to_owned()];
    let rules = StaticRules::new(vec![rule]);

    let plan = staged_core::plan(&repo.options(), &rules, &CancelToken::new()).unwrap();
    assert!(!plan.cancelled);
    assert_eq!(plan.tasks.len(), 1);
    assert!(
        matches!(&plan.tasks[0].cache_status, CacheStatus::Unusable(reason) if reason.contains("does-not-exist.cfg")),
        "expected Unusable status mentioning missing input, got {:?}",
        plan.tasks[0].cache_status
    );

    // 2. CacheMode::All in a repo containing a nested Git repository reports `cache_unavailable`.
    let nested = repo.root.join("nested-repo");
    fs::create_dir_all(&nested).unwrap();
    assert!(
        Command::new("git")
            .current_dir(&nested)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    let simple_rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![sh("true")])]);
    let plan = staged_core::plan(
        &repo.options().with_cache(CacheMode::All),
        &simple_rules,
        &CancelToken::new(),
    )
    .unwrap();
    assert!(
        plan.cache_unavailable
            .as_deref()
            .is_some_and(|r| r.contains("Git repository")),
        "expected cache_unavailable reason for nested repo, got {:?}",
        plan.cache_unavailable
    );
}

#[test]
fn plan_cancellation_in_finished_and_during_cache_scan_reports_cancelled() {
    use std::sync::atomic::AtomicBool;

    struct CancelInFinishedResolver {
        cancel: CancelToken,
        emit_task: bool,
        saw_finished: Arc<AtomicBool>,
    }

    impl CommandResolver for CancelInFinishedResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if !self.emit_task {
                return Ok(Vec::new());
            }
            let files = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            Ok(vec![ResolvedTask::new(
                "*.txt",
                vec![vec![TaskAction::Command(sh("true"))]],
                files,
            )])
        }

        fn finished(&self, _succeeded: bool) -> Result<(), ResolveError> {
            self.saw_finished.store(true, Ordering::Release);
            self.cancel.cancel();
            Ok(())
        }
    }

    // 1. Empty staged repo where `finished(true)` cancels the token -> `cancelled: true`.
    let empty_repo = Repo::new("plan-cancel-finished-empty");
    let cancel = CancelToken::new();
    let resolver = CancelInFinishedResolver {
        cancel: cancel.clone(),
        emit_task: true,
        saw_finished: Arc::new(AtomicBool::new(false)),
    };
    let plan = staged_core::plan(&empty_repo.options(), &resolver, &cancel).unwrap();
    assert!(
        plan.cancelled,
        "cancel in finished() must cancel empty plan"
    );
    assert_eq!(plan.tasks.len(), 0);

    // 2. Non-empty pure plan where `finished(true)` cancels the token -> `cancelled: true`.
    let repo = Repo::new("plan-cancel-finished-nonempty");
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);
    for emit_task in [false, true] {
        let cancel = CancelToken::new();
        let resolver = CancelInFinishedResolver {
            cancel: cancel.clone(),
            emit_task,
            saw_finished: Arc::new(AtomicBool::new(false)),
        };
        let plan = staged_core::plan(&repo.options(), &resolver, &cancel).unwrap();
        assert!(
            plan.cancelled,
            "emit_task={emit_task}: cancel in finished() must report cancelled"
        );
        assert_eq!(plan.tasks.len(), 0);
    }

    // 3. Cancellation with `CacheMode::All` cancels promptly and reports `cancelled: true`.
    let cancel = CancelToken::new();
    let saw_finished = Arc::new(AtomicBool::new(false));
    let resolver = CancelInFinishedResolver {
        cancel: cancel.clone(),
        emit_task: true,
        saw_finished: Arc::clone(&saw_finished),
    };
    let plan = staged_core::plan(
        &repo.options().with_cache(CacheMode::All),
        &resolver,
        &cancel,
    )
    .unwrap();
    assert!(saw_finished.load(Ordering::Acquire));
    assert!(plan.cancelled);
    assert_eq!(plan.tasks.len(), 0);
}

#[test]
fn panicking_impure_resolver_calls_finished_before_rollback_and_unlock() {
    use std::sync::atomic::AtomicUsize;

    struct PanickingResolver {
        repo_root: PathBuf,
        finished_calls: AtomicUsize,
        finished_with_lock_held: Mutex<Option<bool>>,
        finished_while_hidden: Mutex<Option<bool>>,
    }

    impl CommandResolver for PanickingResolver {
        fn is_pure(&self) -> bool {
            false
        }

        fn resolve(&self, _ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            panic!("synthetic panic inside impure resolver");
        }

        fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
            assert!(!succeeded, "panicking run must pass succeeded=false");
            self.finished_calls.fetch_add(1, Ordering::Relaxed);
            // Verify the unstaged edit is STILL hidden (rollback has not run yet).
            let content = fs::read_to_string(self.repo_root.join("a.txt")).unwrap();
            *self.finished_while_hidden.lock().unwrap() = Some(content == STAGED);
            // Verify RepoLock is STILL held (`clear_cache` acquires the same lock and must fail
            // with AlreadyLocked).
            let lock_busy = matches!(
                staged_core::clear_cache(&self.repo_root, None),
                Err(staged_core::GitError::AlreadyLocked(_))
            );
            *self.finished_with_lock_held.lock().unwrap() = Some(lock_busy);
            Ok(())
        }
    }

    let repo = Repo::new("panic-unwind-order");
    repo.stage_partial();
    let resolver = PanickingResolver {
        repo_root: repo.root.clone(),
        finished_calls: AtomicUsize::new(0),
        finished_with_lock_held: Mutex::new(None),
        finished_while_hidden: Mutex::new(None),
    };

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = staged_core::run(
            &repo.options(),
            &resolver,
            &NoopEventSink,
            &CancelToken::new(),
        );
    }))
    .is_err();
    assert!(panicked, "expected resolver panic to unwind");
    assert_eq!(resolver.finished_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        *resolver.finished_while_hidden.lock().unwrap(),
        Some(true),
        "finished(false) must run BEFORE GitSession rollback restores hidden edits"
    );
    assert_eq!(
        *resolver.finished_with_lock_held.lock().unwrap(),
        Some(true),
        "finished(false) must run BEFORE RepoLock is released"
    );

    // After unwinding finishes, rollback restored the unstaged edit and released the lock.
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        format!("{STAGED}unstaged\n")
    );
    assert!(
        staged_core::clear_cache(&repo.root, None).is_ok(),
        "RepoLock must be released after panic unwind"
    );
}

#[test]
fn plan_observes_cancellation_during_final_task_materialization() {
    struct CancelOnDropCallback {
        cancel: CancelToken,
    }

    impl Drop for CancelOnDropCallback {
        fn drop(&mut self) {
            self.cancel.cancel();
        }
    }

    impl TaskCallback for CancelOnDropCallback {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            CallbackResult::ok("")
        }
    }

    struct DroppingCallbackResolver {
        cancel: CancelToken,
    }

    impl CommandResolver for DroppingCallbackResolver {
        fn is_pure(&self) -> bool {
            true
        }

        fn resolve(&self, _ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            Ok(vec![ResolvedTask::new(
                "drop-cancels",
                vec![vec![TaskAction::callback(
                    "cb",
                    Arc::new(CancelOnDropCallback {
                        cancel: self.cancel.clone(),
                    }),
                )]],
                vec!["a.txt".to_owned()],
            )])
        }
    }

    let repo = Repo::new("plan-cancel-during-materialize");
    fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let cancel = CancelToken::new();
    let resolver = DroppingCallbackResolver {
        cancel: cancel.clone(),
    };
    let plan = staged_core::plan(&repo.options(), &resolver, &cancel).unwrap();
    assert!(
        plan.cancelled,
        "cancellation triggered while dropping resolved tasks during plan construction must report cancelled"
    );
    assert!(plan.tasks.is_empty());
}

#[cfg(unix)]
#[test]
fn relative_command_cwd_resolves_local_node_modules_bin_for_exec_and_cache() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Component;

    fn relative_path_from(base: &Path, target: &Path) -> PathBuf {
        let base_comps: Vec<Component<'_>> = base.components().collect();
        let target_comps: Vec<Component<'_>> = target.components().collect();
        let common = base_comps
            .iter()
            .zip(&target_comps)
            .take_while(|(a, b)| a == b)
            .count();
        let mut rel = PathBuf::new();
        for _ in common..base_comps.len() {
            rel.push("..");
        }
        for comp in &target_comps[common..] {
            rel.push(comp.as_os_str());
        }
        rel
    }

    struct RelativeCwdResolver {
        rel_cwd: PathBuf,
    }
    impl CommandResolver for RelativeCwdResolver {
        fn resolve(&self, _ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let mut spec = CommandSpec::new("my-pkg-check", Vec::new());
            spec.cwd = Some(self.rel_cwd.clone());
            Ok(vec![ResolvedTask::with_access(
                "pkg-check",
                vec![vec![TaskAction::Command(spec)]],
                vec!["pkg/a.ts".to_owned()],
                staged_core::Access::Reads,
            )])
        }
    }

    let repo = Repo::new("relative-command-cwd-bin");
    let pkg = repo.root.join("pkg");
    let bin_dir = pkg.join("node_modules").join(".bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let count_file = repo.root.join(".git").join("pkg-check-runs");
    let script = bin_dir.join("my-pkg-check");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf x >> '{}'\nexit 0\n",
            count_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(pkg.join("a.ts"), "export const x = 1;\n").unwrap();
    repo.git(&["add", "pkg/a.ts"]);

    let cur = std::env::current_dir().unwrap();
    let rel_pkg = relative_path_from(&cur, &pkg);
    assert!(
        rel_pkg.is_relative(),
        "expected relative path to pkg, got {}",
        rel_pkg.display()
    );

    let resolver = RelativeCwdResolver { rel_cwd: rel_pkg };
    let options = repo.options().with_cache(staged_core::CacheMode::All);

    // Run 1: must resolve and execute `<abs>/pkg/node_modules/.bin/my-pkg-check` (NOT
    // `<pkg>/<rel_pkg>/node_modules/.bin/my-pkg-check`) and record its cache key.
    let run1 = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(run1.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);

    // Run 2: must hit the cache because execution and cache hashing resolve the same absolute bin.
    let run2 = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(run2.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);

    // Updating the binary itself MUST invalidate the cache key.
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n# v2\nprintf x >> '{}'\nexit 0\n",
            count_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let run3 = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(run3.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 2);
}

#[test]
fn closure_and_builder_embedding_api_works_end_to_end() {
    use staged_core::{Access, FilePatterns, Inputs, resolver_fn};

    let repo = Repo::new("closure-builder-api");
    fs::write(repo.root.join("note.txt"), "hello\n").unwrap();
    repo.git(&["add", "note.txt"]);

    let seen_files: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_for_cb = Arc::clone(&seen_files);
    let resolver = resolver_fn(move |ctx: &ResolveContext<'_>| {
        let matched = ctx.matching_files(&FilePatterns::glob("*.txt"))?;
        let files: Vec<String> = matched.into_iter().map(|f| f.repo_path.clone()).collect();
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let seen = Arc::clone(&seen_for_cb);
        let cb = TaskAction::callback(
            "inspect",
            Arc::new(move |paths: &[String], _cancel: &CancelToken| {
                seen.lock().unwrap().extend(paths.iter().cloned());
                CallbackResult::ok("inspected")
            }),
        );
        let inputs = Inputs::new(ctx.repo_root, ctx.cwd, vec!["*.txt".to_owned()])?;
        Ok(vec![
            ResolvedTask::with_access("custom-check", vec![vec![cb]], files, Access::Reads)
                .with_inputs(inputs),
        ])
    });

    let events: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let sink = |event: Event<'_>| {
        if let Event::TaskFinished { label, .. } = event {
            events.lock().unwrap().push(label.to_owned());
        }
    };

    let outcome = staged_core::run(&repo.options(), &resolver, &sink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(outcome.task_results.len(), 1);
    assert_eq!(outcome.task_results[0].outputs[0].stdout, b"inspected");
    assert_eq!(*events.lock().unwrap(), vec!["custom-check".to_owned()]);
    assert_eq!(seen_files.lock().unwrap().len(), 1);

    let rule = StaticRule::named(
        "lint",
        FilePatterns::glob("*.txt"),
        vec![vec![
            CommandSpec::new("sh", vec!["-c".to_owned(), "true".to_owned()])
                .with_append_files(false)
                .with_cwd(&repo.root)
                .with_title("noop"),
        ]],
        Access::Reads,
        vec!["*.txt".to_owned()],
    );
    let plan = staged_core::plan(
        &repo.options(),
        &StaticRules::new(vec![rule]),
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(plan.tasks.len(), 1);
    assert_eq!(plan.tasks[0].label, "lint");
    assert_eq!(plan.tasks[0].commands, vec![vec!["noop".to_owned()]]);
}

#[test]
fn double_negation_in_file_patterns_rejected_except_extglob() {
    use staged_core::{FilePatterns, GlobError, ResolveError};

    let err = FilePatterns::list(["*.ts", "!!keep.ts"])
        .compile()
        .unwrap_err();
    assert!(
        matches!(
            err,
            ResolveError::InvalidGlob {
                source: GlobError::InvalidNegation(_),
                ..
            }
        ),
        "expected InvalidNegation for double negation, got: {err:?}"
    );

    // `!!(a|b).ts` is a negated extglob (`!` followed by `!(a|b).ts`), so it stays valid.
    let compiled = FilePatterns::list(["*.ts", "!!(a|b).ts"])
        .compile()
        .expect("negated extglob `!!(a|b).ts` should remain valid");
    assert!(compiled.matches("a.ts"));
    assert!(compiled.matches("b.ts"));
    assert!(!compiled.matches("c.ts"));
}

#[test]
fn on_cancel_fires_on_sibling_fail_fast_abort_and_exposes_rich_metadata() {
    use staged_core::{Access, Inputs, resolver_fn};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    let repo = Repo::new("fail-fast-on-cancel-and-meta");
    fs::write(repo.root.join("a.txt"), "hello\n").unwrap();
    fs::write(repo.root.join("b.md"), "world\n").unwrap();
    repo.git(&["add", "a.txt", "b.md"]);

    // Verify `Inputs` accessors directly.
    let inputs = Inputs::new(
        &repo.root,
        &repo.root,
        vec!["*.txt".to_owned(), "!ignored.txt".to_owned()],
    )
    .unwrap();
    assert_eq!(
        fs::canonicalize(inputs.dir()).unwrap(),
        fs::canonicalize(&repo.root).unwrap()
    );
    assert_eq!(inputs.include_patterns().collect::<Vec<_>>(), ["*.txt"]);
    assert_eq!(
        inputs.exclude_patterns().collect::<Vec<_>>(),
        ["!ignored.txt"]
    );
    assert!(inputs.covers("a.txt"));
    assert!(!inputs.covers("ignored.txt"));

    // Verify `CancelToken::on_cancel` fires inside a concurrent callback when a sibling task fails.
    let (started_tx, started_rx) = mpsc::channel();
    let started_rx = Arc::new(Mutex::new(started_rx));
    let (cancelled_tx, cancelled_rx) = mpsc::channel();
    let cancelled_rx = Arc::new(Mutex::new(cancelled_rx));
    let callback_saw_on_cancel = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&callback_saw_on_cancel);

    let resolver = resolver_fn(move |_ctx: &ResolveContext<'_>| {
        let tx = started_tx.clone();
        let ctx_cancel = cancelled_tx.clone();
        let c_rx = Arc::clone(&cancelled_rx);
        let flag = Arc::clone(&saw_flag);
        let waiter = TaskAction::callback(
            "waiter",
            Arc::new(move |_files: &[String], cancel: &CancelToken| {
                let c_tx = ctx_cancel.clone();
                let f = Arc::clone(&flag);
                let _guard = cancel.on_cancel(move || {
                    f.store(true, Ordering::SeqCst);
                    let _ = c_tx.send(());
                });
                let _ = tx.send(());
                let woke = c_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .is_ok();
                CallbackResult::new(!woke, "")
            }),
        );

        let s_rx = Arc::clone(&started_rx);
        let failer = TaskAction::callback(
            "failer",
            Arc::new(move |_files: &[String], _cancel: &CancelToken| {
                let _ = s_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                CallbackResult::failed("boom")
            }),
        );
        Ok(vec![
            ResolvedTask::with_access(
                "slow-task",
                vec![vec![waiter]],
                vec!["a.txt".to_owned()],
                Access::Reads,
            ),
            ResolvedTask::with_access(
                "fast-fail",
                vec![vec![failer]],
                vec!["b.md".to_owned()],
                Access::Reads,
            ),
        ])
    });

    let cancelled_events: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());
    let sink = |event: Event<'_>| {
        if let Event::TaskFinished {
            label, cancelled, ..
        } = event
        {
            cancelled_events
                .lock()
                .unwrap()
                .push((label.to_owned(), cancelled));
        }
    };

    let options = repo.options().with_concurrency(2);
    let outcome = staged_core::run(&options, &resolver, &sink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert!(outcome.duration > Duration::ZERO);
    assert!(
        callback_saw_on_cancel.load(Ordering::SeqCst),
        "expected sibling fail-fast abort to trigger CancelToken::on_cancel"
    );
    assert_eq!(outcome.task_results.len(), 2);
    let slow = outcome
        .task_results
        .iter()
        .find(|t| t.label == "slow-task")
        .unwrap();
    assert_eq!(slow.access, Access::Reads);
    assert_eq!(slow.files, vec!["a.txt"]);

    // Verify `CommandFinished` reports `chunk_index`, `chunk_total`, and `truncated` when output
    // exceeds the 16 MiB per-stream cap.
    let mut big = sh("dd if=/dev/zero bs=1048576 count=17 2>/dev/null");
    big.title = "big-output".into();
    let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![big])]);
    let cmd_meta: Mutex<Vec<(usize, usize, bool)>> = Mutex::new(Vec::new());
    let meta_sink = |event: Event<'_>| {
        if let Event::CommandFinished {
            chunk_index,
            chunk_total,
            truncated,
            ..
        } = event
        {
            cmd_meta
                .lock()
                .unwrap()
                .push((chunk_index, chunk_total, truncated));
        }
    };
    let meta_outcome =
        staged_core::run(&repo.options(), &rules, &meta_sink, &CancelToken::new()).unwrap();
    assert_eq!(meta_outcome.status, RunStatus::Success);
    assert_eq!(*cmd_meta.lock().unwrap(), vec![(0, 1, true)]);
    assert!(meta_outcome.task_results[0].outputs[0].truncated);
}

#[test]
fn callback_output_over_16_mib_is_truncated_with_notice_and_flag() {
    use staged_core::resolver_fn;

    let repo = Repo::new("callback-truncate-16m");
    fs::write(repo.root.join("a.txt"), "hello\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let resolver = resolver_fn(|ctx: &ResolveContext<'_>| {
        let files: Vec<String> = ctx
            .staged_files
            .iter()
            .map(|f| f.repo_path.clone())
            .collect();
        let huge_cb = TaskAction::callback(
            "huge-cb",
            Arc::new(|_files: &[String], _cancel: &CancelToken| {
                let mut big = String::with_capacity(32 * 1024 * 1024);
                big.push_str(&"x".repeat(20 * 1024 * 1024));
                CallbackResult::ok(big)
            }),
        );
        Ok(vec![ResolvedTask::new("cb", vec![vec![huge_cb]], files)])
    });

    let seen_truncated: Mutex<Vec<bool>> = Mutex::new(Vec::new());
    let sink = |event: Event<'_>| {
        if let Event::CommandFinished { truncated, .. } = event {
            seen_truncated.lock().unwrap().push(truncated);
        }
    };

    let outcome = staged_core::run(&repo.options(), &resolver, &sink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(*seen_truncated.lock().unwrap(), vec![true]);
    let cmd = &outcome.task_results[0].outputs[0];
    assert!(cmd.truncated);
    assert!(
        cmd.stdout.len() <= 16 * 1024 * 1024 + 64,
        "callback output was not capped: {} bytes",
        cmd.stdout.len()
    );
    assert!(
        cmd.stdout.capacity() <= 16 * 1024 * 1024 + 64,
        "truncated callback output retained oversized allocation: capacity {} bytes",
        cmd.stdout.capacity()
    );
    assert!(
        String::from_utf8_lossy(&cmd.stdout).ends_with("\n... [output truncated at 16 MiB]\n"),
        "missing truncation notice on callback output"
    );
}

#[cfg(unix)]
#[test]
fn parallel_step_sibling_sets_command_cancelled_while_independent_signal_death_does_not() {
    let repo = Repo::new("cmd-cancelled-flag");
    fs::write(repo.root.join("a.txt"), "hello\n").unwrap();
    repo.git(&["add", "a.txt"]);

    let mut fast_fail = sh("sleep 0.1; exit 1");
    fast_fail.title = "fast-fail".into();
    let mut slow_sib = sh("sleep 10");
    slow_sib.title = "slow-sib".into();
    let rules = StaticRules::new(vec![StaticRule::with_steps(
        "*.txt",
        vec![vec![fast_fail, slow_sib]],
    )]);

    let finished_cmds: Mutex<Vec<(String, Option<i32>, bool)>> = Mutex::new(Vec::new());
    let sink = |event: Event<'_>| {
        if let Event::CommandFinished {
            command,
            exit_code,
            cancelled,
            ..
        } = event
        {
            finished_cmds
                .lock()
                .unwrap()
                .push((command.to_owned(), exit_code, cancelled));
        }
    };

    let outcome = staged_core::run(
        &repo.options().with_concurrency(2),
        &rules,
        &sink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    let cmds = finished_cmds.lock().unwrap();
    let fast = cmds.iter().find(|(c, _, _)| c == "fast-fail").unwrap();
    let slow = cmds.iter().find(|(c, _, _)| c == "slow-sib").unwrap();
    assert_eq!((fast.1, fast.2), (Some(1), false));
    assert_eq!((slow.1, slow.2), (None, true));

    // Independent signal death (`kill -9 $$`) must report `cancelled == false` and `exit_code == None`.
    let mut self_kill = sh("kill -9 $$");
    self_kill.title = "self-kill".into();
    let rules2 = StaticRules::new(vec![StaticRule::new("*.txt", vec![self_kill])]);
    let sig_cmds: Mutex<Vec<(Option<i32>, bool)>> = Mutex::new(Vec::new());
    let sink2 = |event: Event<'_>| {
        if let Event::CommandFinished {
            exit_code,
            cancelled,
            ..
        } = event
        {
            sig_cmds.lock().unwrap().push((exit_code, cancelled));
        }
    };
    let outcome2 = staged_core::run(&repo.options(), &rules2, &sink2, &CancelToken::new()).unwrap();
    assert_eq!(outcome2.status, RunStatus::TaskFailed);
    assert_eq!(*sig_cmds.lock().unwrap(), vec![(None, false)]);
    assert!(!outcome2.task_results[0].outputs[0].cancelled);
}

#[test]
fn in_flight_guard_drop_catches_panicking_cancel_listener_without_aborting_process() {
    let exe = std::env::current_exe().expect("locate test binary");
    let out = Command::new(exe)
        .args([
            "--exact",
            "in_flight_guard_double_panic_child",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .expect("spawn child test process");
    assert!(
        out.status.success(),
        "double panic during InFlightGuard::drop aborted child (status {:?}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "child helper invoked by in_flight_guard_drop_catches_panicking_cancel_listener_without_aborting_process"]
fn in_flight_guard_double_panic_child() {
    use staged_core::{Access, resolver_fn};
    use std::sync::mpsc;
    use std::time::Duration;

    let repo = Repo::new("in-flight-double-panic");
    fs::write(repo.root.join("a.txt"), "hello\n").unwrap();
    fs::write(repo.root.join("b.md"), "world\n").unwrap();
    repo.git(&["add", "a.txt", "b.md"]);

    let (armed_tx, armed_rx) = mpsc::channel();
    let armed_rx = Arc::new(Mutex::new(armed_rx));
    let (done_tx, done_rx) = mpsc::channel();
    let done_rx = Arc::new(Mutex::new(done_rx));

    let resolver = resolver_fn(move |_ctx: &ResolveContext<'_>| {
        let tx = armed_tx.clone();
        let d_tx = done_tx.clone();
        let d_rx = Arc::clone(&done_rx);
        let waiter = TaskAction::callback(
            "panicking-listener-task",
            Arc::new(move |_files: &[String], cancel: &CancelToken| {
                let _panicker = cancel.on_cancel(|| panic!("listener panic during unwind"));
                let d_tx_inner = d_tx.clone();
                let _waker = cancel.on_cancel(move || {
                    let _ = d_tx_inner.send(());
                });
                let _ = tx.send(());
                let _ = d_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                CallbackResult::failed("cancelled")
            }),
        );
        let peer = TaskAction::callback(
            "peer-task",
            Arc::new(|_files: &[String], _cancel: &CancelToken| CallbackResult::ok("ok")),
        );
        Ok(vec![
            ResolvedTask::with_access(
                "task-wait",
                vec![vec![waiter]],
                vec!["a.txt".to_owned()],
                Access::Reads,
            ),
            ResolvedTask::with_access(
                "task-panic-sink",
                vec![vec![peer]],
                vec!["b.md".to_owned()],
                Access::Reads,
            ),
        ])
    });

    let sink = move |event: Event<'_>| {
        if let Event::TaskStarted { label, .. } = event
            && label == "task-panic-sink"
        {
            let _ = armed_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            panic!("sink panic inside TaskStarted");
        }
    };

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = staged_core::run(
            &repo.options().with_concurrency(2),
            &resolver,
            &sink,
            &CancelToken::new(),
        );
    }))
    .is_err();
    assert!(
        panicked,
        "expected sink panic to unwind cleanly without aborting"
    );
}

#[test]
fn cancelled_prepare_run_and_plan_return_cancelled_instead_of_error() {
    struct TrackingResolver(Arc<Mutex<Vec<bool>>>);
    impl CommandResolver for TrackingResolver {
        fn resolve(&self, _ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            Ok(Vec::new())
        }
        fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
            self.0.lock().unwrap().push(succeeded);
            Ok(())
        }
    }

    // 1. Pre-cancelled `run()` in a directory where `resolve_repo_paths` fails returns
    //    `RunStatus::Cancelled` (and emits `Event::Completed { status: Cancelled }`), not `Err`.
    let not_a_repo = std::env::temp_dir().join(format!("staged-not-repo-{}", std::process::id()));
    let _ = fs::remove_dir_all(&not_a_repo);
    fs::create_dir_all(&not_a_repo).unwrap();

    let cancel = CancelToken::new();
    cancel.cancel();
    let completed = Mutex::new(Vec::<RunStatus>::new());
    let sink = |event: Event<'_>| {
        if let Event::Completed { status, .. } = event {
            completed.lock().unwrap().push(status);
        }
    };
    let outcome = staged_core::run(
        &RunOptions::new(&not_a_repo),
        &StaticRules::new(Vec::new()),
        &sink,
        &cancel,
    )
    .expect("cancelled prepare_run should return Ok(Cancelled)");
    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert_eq!(*completed.lock().unwrap(), vec![RunStatus::Cancelled]);

    let plan = staged_core::plan(
        &RunOptions::new(&not_a_repo),
        &StaticRules::new(Vec::new()),
        &cancel,
    )
    .expect("cancelled plan prepare_run should return Ok(cancelled)");
    assert!(plan.cancelled);
    let _ = fs::remove_dir_all(&not_a_repo);

    // 2. Cancelled `run()` when `inspect_repo` fails (e.g. invalid diff range) still returns
    //    `RunStatus::Cancelled` and shuts down the resolver cleanly.
    let repo = Repo::new("cancelled-inspect");
    let finished = Arc::new(Mutex::new(Vec::<bool>::new()));
    let outcome = staged_core::run(
        &repo
            .options()
            .with_selection(staged_core::FileSelection::diff("nonexistent..range")),
        &TrackingResolver(Arc::clone(&finished)),
        &NoopEventSink,
        &cancel,
    )
    .expect("cancelled inspect_repo should return Ok(Cancelled)");
    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert_eq!(*finished.lock().unwrap(), vec![false]);
}
