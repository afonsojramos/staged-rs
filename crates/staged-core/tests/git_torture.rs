use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use staged_core::{
    Access, BackupMode, CallbackResult, CancelToken, ChangePolicy, CommandResolver, CommandSpec,
    EngineError, Event, EventSink, FilePatterns, FileSelection, GitError, HideMode, NoopEventSink,
    ResolveContext, ResolveError, ResolvedTask, RunOptions, RunOutcome, RunStatus, StaticRule,
    StaticRules, TaskAction, TaskCallback,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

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

struct TempRepo {
    dir: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Self {
        Self::new_with_init_args(label, &["init", "-b", "main"])
    }

    fn new_sha256(label: &str) -> Self {
        Self::new_with_init_args(label, &["init", "--object-format=sha256", "-b", "main"])
    }

    fn new_with_init_args(label: &str, init_args: &[&str]) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "staged-torture-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp repo dir");
        #[cfg(unix)]
        let dir = fs::canonicalize(&dir).unwrap_or(dir);
        #[cfg(windows)]
        let dir = {
            let c = fs::canonicalize(&dir).unwrap_or(dir);
            let s = c.to_string_lossy();
            if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                PathBuf::from(format!(r"\\{unc}"))
            } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
                PathBuf::from(stripped)
            } else {
                c
            }
        };

        let repo = Self { dir };
        repo.git(init_args);
        repo.git(&["config", "user.name", "Test User"]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn git_dir(&self) -> PathBuf {
        let out = self.git(&["rev-parse", "--path-format=absolute", "--git-dir"]);
        PathBuf::from(out.trim())
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(p, content).expect("write file");
    }

    fn write_bytes(&self, rel: &str, content: &[u8]) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(p, content).expect("write bytes");
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.dir.join(rel)).expect("read file")
    }

    fn read_bytes(&self, rel: &str) -> Vec<u8> {
        fs::read(self.dir.join(rel)).expect("read bytes")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {} failed (status {:?}):\nstdout: {}\nstderr: {}",
            args.join(" "),
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn git_index_content(&self, rel: &str) -> String {
        self.git(&["show", &format!(":{rel}")])
    }

    fn commit_all(&self, msg: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-m", msg]);
    }

    fn options(&self) -> RunOptions {
        RunOptions::new(&self.dir)
    }

    fn assert_no_leftover_artifacts(&self) {
        let git_dir = self.git_dir();
        // The lock file persists by design; what matters is that nothing still holds it.
        hold_run_lock(&git_dir);
        let refs = self.git(&["for-each-ref", "refs/staged-backup/"]);
        assert!(
            refs.trim().is_empty(),
            "backup refs leaked after clean run: {refs}"
        );
        for entry in fs::read_dir(&git_dir).expect("read git_dir").flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("staged-run-"),
                "staged-run dir leaked after clean run: {name}"
            );
        }
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn sh_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

struct ReplaceTextCallback {
    from: &'static str,
    to: &'static str,
}

impl TaskCallback for ReplaceTextCallback {
    fn run(&self, files: &[String], _cancel: &CancelToken) -> CallbackResult {
        for f in files {
            let bytes = fs::read(f).expect("read file");
            let text = String::from_utf8(bytes).expect("utf8");
            fs::write(f, text.replace(self.from, self.to)).expect("write file");
        }
        CallbackResult::ok("")
    }
}

struct CallbackResolver {
    pattern: &'static str,
    callback: Arc<dyn TaskCallback>,
}

impl CommandResolver for CallbackResolver {
    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let matched = ctx.matching_files(&FilePatterns::glob(self.pattern))?;
        if matched.is_empty() {
            return Ok(Vec::new());
        }
        let steps = vec![vec![TaskAction::callback(
            "replace",
            Arc::clone(&self.callback),
        )]];
        let files = matched.into_iter().map(|f| f.repo_path.clone()).collect();
        Ok(vec![ResolvedTask::new(self.pattern, steps, files)])
    }
}

/// A rule that says that it writes.
fn writer(pattern: &str, script: &str) -> StaticRule {
    StaticRule::new(pattern, vec![sh_cmd(script)]).with_access(Access::Writes)
}

fn sh_cmd(script: &str) -> CommandSpec {
    CommandSpec::new(
        "sh",
        vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()],
    )
    .with_title(script)
}

fn make_numbered_lines(count: usize) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for i in 1..=count {
        let _ = writeln!(out, "line {i:02}: original");
    }
    out
}

// ---------------------------------------------------------------------------
// 1. Partial staging (git add -p), non-overlapping fix
// ---------------------------------------------------------------------------
#[test]
fn partial_staging_non_overlapping_fix() {
    let repo = TempRepo::new("partial-clean");
    let base = make_numbered_lines(60);
    repo.write("app.ts", &base);
    repo.commit_all("initial");

    // Stage edit on line 2.
    let staged_v = base.replace("line 02: original", "line 02: staged");
    repo.write("app.ts", &staged_v);
    repo.git(&["add", "app.ts"]);

    // Add unstaged edit on line 50.
    let worktree_v = staged_v.replace("line 50: original", "line 50: unstaged");
    repo.write("app.ts", &worktree_v);

    // Formatter rewrites line 2 from "staged" -> "FORMATTED".
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(
            r#"for f in "$@"; do sed 's/line 02: staged/line 02: FORMATTED/' "$f" > "$f.tmp" && mv "$f.tmp" "$f"; done"#,
        )],
    )]);

    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(outcome.modified_files, vec!["app.ts"]);
    assert!(outcome.recovery.is_none());

    // Index must contain ONLY the line 2 fix (NOT line 50 unstaged edit).
    let index_text = repo.git_index_content("app.ts");
    assert!(index_text.contains("line 02: FORMATTED"));
    assert!(index_text.contains("line 50: original"));
    assert!(!index_text.contains("line 50: unstaged"));

    // Working tree must contain BOTH the line 2 fix AND the line 50 unstaged edit.
    let disk_text = repo.read("app.ts");
    assert!(disk_text.contains("line 02: FORMATTED"));
    assert!(disk_text.contains("line 50: unstaged"));

    repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 2. Partial staging (git add -p), overlapping conflict (vite-plus#3356)
// ---------------------------------------------------------------------------
#[test]
fn partial_staging_overlapping_conflict_preserves_patch() {
    let repo = TempRepo::new("partial-conflict");
    let base = make_numbered_lines(10);
    repo.write("app.ts", &base);
    repo.commit_all("initial");

    let staged_v = base.replace("line 05: original", "line 05: staged_change");
    repo.write("app.ts", &staged_v);
    repo.git(&["add", "app.ts"]);

    let worktree_v = base.replace("line 05: original", "line 05: unstaged_change");
    repo.write("app.ts", &worktree_v);

    // Formatter mutates the exact same line 5.
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(
            r#"for f in "$@"; do sed 's/line 05: staged_change/line 05: formatter_change/' "$f" > "$f.tmp" && mv "$f.tmp" "$f"; done"#,
        )],
    )]);

    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::MergeConflict);

    // Exact pre-run index and working tree must be restored.
    assert_eq!(repo.git_index_content("app.ts"), staged_v);
    assert_eq!(repo.read("app.ts"), worktree_v);

    // Recovery patch MUST exist on disk (never deleted before reporting, #3356).
    let recovery = outcome.recovery.expect("recovery info on conflict");
    assert_eq!(recovery.conflicted_files, vec!["app.ts"]);
    let patch_path = recovery.patch_path.as_ref().expect("patch path");
    assert!(
        patch_path.exists(),
        "recovery patch was deleted before reporting: {}",
        patch_path.display()
    );
    let patch_text = fs::read_to_string(patch_path).expect("read recovery patch");
    assert!(patch_text.contains("unstaged_change"));

    // Rollback restored everything, so only the patch remains; the backup is gone.
    assert!(recovery.restored);
    assert_eq!(recovery.backup, None);
    assert_eq!(recovery.stash_apply_command(), None);
    assert_eq!(recovery.delete_ref_command(), None);
    assert_eq!(*patch_path, repo.git_dir().join("staged-unstaged.patch"));
    repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 3. Initial commit (no HEAD)
// ---------------------------------------------------------------------------
#[test]
fn initial_commit_no_head_format_and_rollback() {
    let repo = TempRepo::new("no-head");
    let v1 = make_numbered_lines(20);
    repo.write("first.ts", &v1);
    repo.git(&["add", "first.ts"]);

    // Add an unstaged edit on line 18 while HEAD does not exist.
    let v2 = v1.replace("line 18: original", "line 18: unstaged");
    repo.write("first.ts", &v2);

    // Part A: Failing task rolls back cleanly with no HEAD.
    let fail_rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(
            r#"for f in "$@"; do echo "corrupted" > "$f"; done; exit 1"#,
        )],
    )]);
    let failed = staged_core::run(
        &repo.options(),
        &fail_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(failed.status, RunStatus::TaskFailed);
    assert_eq!(repo.git_index_content("first.ts"), v1);
    assert_eq!(repo.read("first.ts"), v2);
    repo.assert_no_leftover_artifacts();

    // Part B: Successful formatter + 3-way merge with no HEAD.
    let ok_rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(
            r#"for f in "$@"; do sed 's/line 02: original/line 02: FIXED/' "$f" > "$f.tmp" && mv "$f.tmp" "$f"; done"#,
        )],
    )]);
    let ok = staged_core::run(
        &repo.options(),
        &ok_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(ok.status, RunStatus::Success);
    assert!(
        repo.git_index_content("first.ts")
            .contains("line 02: FIXED")
    );
    assert!(
        !repo
            .git_index_content("first.ts")
            .contains("line 18: unstaged")
    );
    assert!(repo.read("first.ts").contains("line 02: FIXED"));
    assert!(repo.read("first.ts").contains("line 18: unstaged"));
    repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 4. Active merge (MERGE_HEAD) + failing linter
// ---------------------------------------------------------------------------
#[test]
fn active_merge_head_survives_rollback() {
    let repo = TempRepo::new("merge-head");
    repo.write("shared.ts", "const x = 1;\n");
    repo.commit_all("base");

    repo.git(&["checkout", "-b", "feature"]);
    repo.write("shared.ts", "const x = 2;\n");
    repo.commit_all("feature edit");

    repo.git(&["checkout", "main"]);
    repo.write("shared.ts", "const x = 3;\n");
    repo.commit_all("main edit");

    // Start merge that produces a conflict.
    let merge_out = Command::new("git")
        .current_dir(repo.path())
        .args(["merge", "feature"])
        .output()
        .unwrap();
    assert!(!merge_out.status.success(), "expected merge conflict");
    assert!(repo.git_dir().join("MERGE_HEAD").exists());

    // Resolve conflict and stage resolution.
    repo.write("shared.ts", "const x = 23;\n");
    repo.git(&["add", "shared.ts"]);

    let rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(
            r#"for f in "$@"; do echo "broken" > "$f"; done; exit 1"#,
        )],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);

    // MERGE_HEAD MUST still be intact and resolution preserved!
    assert!(
        repo.git_dir().join("MERGE_HEAD").exists(),
        "MERGE_HEAD was destroyed during rollback!"
    );
    assert_eq!(repo.read("shared.ts"), "const x = 23;\n");
    assert_eq!(repo.git_index_content("shared.ts"), "const x = 23;\n");
    repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 5. Staged + worktree-deleted (AD / MD)
// ---------------------------------------------------------------------------
#[test]
fn staged_plus_worktree_deleted_preserves_deletion() {
    let repo = TempRepo::new("worktree-deleted");
    repo.write("existing.ts", "v0\n");
    repo.commit_all("init");

    // MD: modify existing.ts, stage it, then delete from disk.
    repo.write("existing.ts", "v1\n");
    repo.git(&["add", "existing.ts"]);
    fs::remove_file(repo.path().join("existing.ts")).unwrap();

    // AD: add brand_new.ts, stage it, then delete from disk.
    repo.write("brand_new.ts", "new\n");
    repo.git(&["add", "brand_new.ts"]);
    fs::remove_file(repo.path().join("brand_new.ts")).unwrap();

    // Case A: Clean no-op linter should preserve deletions on disk.
    let noop = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd("true")])]);
    let ok = staged_core::run(&repo.options(), &noop, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(ok.status, RunStatus::Success);
    assert!(!repo.path().join("existing.ts").exists());
    assert!(!repo.path().join("brand_new.ts").exists());
    assert_eq!(repo.git_index_content("existing.ts"), "v1\n");
    assert_eq!(repo.git_index_content("brand_new.ts"), "new\n");

    // Case B: Failing linter rollback must NOT resurrect deleted files.
    let fail = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd("exit 1")])]);
    let failed =
        staged_core::run(&repo.options(), &fail, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(failed.status, RunStatus::TaskFailed);
    assert!(!repo.path().join("existing.ts").exists());
    assert!(!repo.path().join("brand_new.ts").exists());

    // Case C: Formatter editing a worktree-deleted staged file triggers modify/delete conflict.
    let mutate = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(r#"for f in "$@"; do echo "edited" > "$f"; done"#)],
    )]);
    let conflict = staged_core::run(
        &repo.options(),
        &mutate,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(conflict.status, RunStatus::MergeConflict);
    assert!(!repo.path().join("existing.ts").exists());
    assert!(!repo.path().join("brand_new.ts").exists());
    let recovery = conflict.recovery.unwrap();
    assert!(recovery.patch_path.unwrap().exists());
}

// ---------------------------------------------------------------------------
// 6. Rules that write the same file, and rules that do not
// ---------------------------------------------------------------------------
#[test]
fn writers_of_a_file_take_turns_while_others_run_concurrently() {
    let repo = TempRepo::new("overlap-dag");
    repo.write("app.ts", "raw\n");
    repo.write("style.css", "body {}\n");
    repo.commit_all("init");

    repo.write("app.ts", "step0\n");
    repo.write("style.css", "body { color: red; }\n");
    repo.git(&["add", "app.ts", "style.css"]);

    // Use a rendezvous directory outside the repo so untracked repo state isn't involved.
    let sync_dir = std::env::temp_dir().join(format!("staged-sync-{}", std::process::id()));
    let _ = fs::remove_dir_all(&sync_dir);
    fs::create_dir_all(&sync_dir).unwrap();
    let ts1_started = sync_dir.join("ts1.started");
    let css_started = sync_dir.join("css.started");
    let order_log = sync_dir.join("order.log");

    // Task 0 (*.ts): signal start, wait for css_started (proving concurrent execution with Task 2!),
    // then rewrite app.ts to "step1" and log "ts1".
    let task0_script = format!(
        r#"touch "{ts1}"; i=0; while [ ! -f "{css}" ] && [ $i -lt 100 ]; do sleep 0.02; i=$((i+1)); done; echo "step1" > app.ts; echo "ts1" >> "{log}""#,
        ts1 = sh_path(&ts1_started),
        css = sh_path(&css_started),
        log = sh_path(&order_log),
    );
    // Task 1 (*.ts): must run strictly AFTER Task 0; asserts app.ts is "step1", writes "step2", logs "ts2".
    let task1_script = format!(
        r#"grep -q "step1" app.ts || exit 42; echo "step2" > app.ts; echo "ts2" >> "{log}""#,
        log = sh_path(&order_log),
    );
    // Task 2 (*.css): disjoint from *.ts; signals css_started and waits for ts1_started!
    // If Task 0 and Task 2 did NOT run concurrently, this rendezvous would time out.
    let task2_script = format!(
        r#"touch "{css}"; i=0; while [ ! -f "{ts1}" ] && [ $i -lt 100 ]; do sleep 0.02; i=$((i+1)); done; test -f "{ts1}""#,
        css = sh_path(&css_started),
        ts1 = sh_path(&ts1_started),
    );

    let rules = StaticRules::new(vec![
        writer("*.ts", &task0_script),
        writer("*.ts", &task1_script),
        writer("*.css", &task2_script),
    ]);

    let mut opts = repo.options();
    opts.concurrency = 4;
    let outcome = staged_core::run(&opts, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("app.ts"), "step2\n");
    assert_eq!(fs::read_to_string(&order_log).unwrap(), "ts1\nts2\n");

    let _ = fs::remove_dir_all(&sync_dir);
    repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 7. Non-ASCII, spaces, symlinks, submodules
// ---------------------------------------------------------------------------
#[test]
fn non_ascii_spaces_symlinks_and_submodules() {
    let repo = TempRepo::new("paths-special");
    repo.write("base.txt", "init\n");
    repo.commit_all("init");

    // Non-ASCII + spaces + parentheses filename.
    let fancy = "café file (1).ts";
    repo.write(fancy, "hello\n");
    repo.git(&["add", fancy]);

    // Symlink (mode 120000).
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("base.txt", repo.path().join("link.ts")).unwrap();
        repo.git(&["add", "link.ts"]);
    }

    // Submodule (mode 160000).
    let sub_origin = TempRepo::new("sub-origin");
    sub_origin.write("sub.ts", "sub\n");
    sub_origin.commit_all("sub init");
    repo.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        &sub_origin.path().to_string_lossy(),
        "vendor/sub",
    ]);

    let received_log = repo.path().join("received.log");
    let script = format!(
        r#"for f in "$@"; do printf '%s\n' "$f" >> "{}"; done; sed 's/hello/HELLO/' "café file (1).ts" > "café file (1).ts.tmp" && mv "café file (1).ts.tmp" "café file (1).ts""#,
        sh_path(&received_log)
    );
    let rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd(&script)])]);

    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(repo.git_index_content(fancy), "HELLO\n");

    let seen = fs::read_to_string(&received_log).unwrap();
    let expected_abs = sh_path(&repo.path().join(fancy));
    assert!(
        seen.lines().any(|l| l.replace('\\', "/") == expected_abs),
        "missing fancy absolute path `{expected_abs}` in: {seen}"
    );
    assert!(
        !seen.contains("vendor/sub"),
        "submodule should have been ignored: {seen}"
    );
    #[cfg(unix)]
    {
        let meta = fs::symlink_metadata(repo.path().join("link.ts")).unwrap();
        assert!(meta.file_type().is_symlink(), "symlink was corrupted");
    }

    // Also verify `--relative` passes exact unquoted relative path.
    let _ = fs::remove_file(&received_log);
    let mut rel_opts = repo.options();
    rel_opts.relative = true;
    let rel_script = format!(
        r#"for f in "$@"; do printf '%s\n' "$f" >> "{}"; done"#,
        sh_path(&received_log)
    );
    let rel_rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd(&rel_script)])]);
    let rel_out =
        staged_core::run(&rel_opts, &rel_rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(rel_out.status, RunStatus::Success);
    let rel_seen = fs::read_to_string(&received_log).unwrap();
    assert!(
        rel_seen.lines().any(|l| l == fancy),
        "missing fancy relative path `{fancy}` in: {rel_seen}"
    );

    let _ = fs::remove_file(received_log);
    repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 8. CRLF + >32KB arg list chunking (1,500 files)
// ---------------------------------------------------------------------------
#[test]
fn crlf_partial_merge_and_1500_file_chunking() {
    // Part A: core.autocrlf=true must cause zero false conflicts during 3-way merge.
    let crlf_repo = TempRepo::new("crlf");
    crlf_repo.git(&["config", "core.autocrlf", "true"]);
    let mut base = String::new();
    for i in 1..=20 {
        use std::fmt::Write;
        let _ = write!(base, "line {i:02}: orig\r\n");
    }
    crlf_repo.write_bytes("win.ts", base.as_bytes());
    crlf_repo.commit_all("init crlf");

    let staged = base.replace("line 02: orig", "line 02: staged");
    crlf_repo.write_bytes("win.ts", staged.as_bytes());
    crlf_repo.git(&["add", "win.ts"]);

    let worktree = staged.replace("line 18: orig", "line 18: unstaged");
    crlf_repo.write_bytes("win.ts", worktree.as_bytes());

    // Use an in-process callback so CRLF bytes stay untouched (MSYS2 `sed` on Windows strips `\r`).
    let fmt_rules = CallbackResolver {
        pattern: "*.ts",
        callback: Arc::new(ReplaceTextCallback {
            from: "line 02: staged",
            to: "line 02: FIXED",
        }),
    };
    let outcome = staged_core::run(
        &crlf_repo.options(),
        &fmt_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    let disk = String::from_utf8_lossy(&crlf_repo.read_bytes("win.ts")).into_owned();
    assert!(disk.contains("line 02: FIXED"));
    assert!(disk.contains("line 18: unstaged"));
    crlf_repo.assert_no_leftover_artifacts();

    // Part B: 1,500 staged files chunk cleanly under Windows-sized (24KB) and smaller caps.
    let big_repo = TempRepo::new("chunk-1500");
    big_repo.write("init.txt", "0\n");
    big_repo.commit_all("init");

    fs::create_dir_all(big_repo.path().join("src")).unwrap();
    for i in 0..1500 {
        let name = format!("src/long_module_filename_number_{i:04}.ts");
        fs::write(
            big_repo.path().join(&name),
            format!("export const v = {i};\n"),
        )
        .unwrap();
    }
    big_repo.git(&["add", "src"]);

    let count_file = std::env::temp_dir().join(format!("staged-count-{}", std::process::id()));
    let _ = fs::remove_file(&count_file);
    let count_script = format!(
        r#"for f in "$@"; do echo "$f" >> "{}"; done"#,
        sh_path(&count_file)
    );
    let chunk_rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd(&count_script)])]);

    let mut opts = big_repo.options();
    opts.max_arg_length = Some(16 * 1024); // force multiple chunks even on Unix
    let res = staged_core::run(&opts, &chunk_rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(res.status, RunStatus::Success);
    assert!(
        res.task_results[0].outputs.len() > 1,
        "expected multiple chunks for 1500 files, got {}",
        res.task_results[0].outputs.len()
    );

    let recorded_count = fs::read_to_string(&count_file).unwrap().lines().count();
    assert_eq!(recorded_count, 1500);
    let _ = fs::remove_file(&count_file);
    big_repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 9. SIGINT / CancelToken mid-task kills process tree and restores O + B
// ---------------------------------------------------------------------------
#[cfg(unix)]
#[test]
fn cancel_mid_task_kills_grandchild_and_rolls_back() {
    let repo = TempRepo::new("cancel-sigint");
    repo.write("app.ts", "base\n");
    repo.commit_all("init");

    repo.write("app.ts", "staged\n");
    repo.git(&["add", "app.ts"]);
    repo.write("app.ts", "staged\nunstaged\n");

    let pid_file =
        std::env::temp_dir().join(format!("staged-grandchild-{}.pid", std::process::id()));
    let _ = fs::remove_file(&pid_file);

    // Mutate app.ts, spawn a long-sleeping grandchild, record its PID, then wait.
    let slow_script = format!(
        r#"echo "dirty-by-task" > app.ts; sleep 30 & echo $! > "{}"; wait"#,
        pid_file.display()
    );
    let rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd(&slow_script)])]);

    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    let pid_file_watch = pid_file.clone();

    let watcher = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(text) = fs::read_to_string(&pid_file_watch)
                && text.trim().parse::<u32>().is_ok()
            {
                cancel_trigger.cancel();
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        cancel_trigger.cancel();
    });

    let started = Instant::now();
    let outcome = staged_core::run(&repo.options(), &rules, &NoopEventSink, &cancel).unwrap();
    let elapsed = started.elapsed();
    watcher.join().unwrap();

    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert!(
        elapsed < Duration::from_secs(5),
        "cancellation took too long: {elapsed:?}"
    );

    // Exact pre-run index O and worktree B must be restored.
    assert_eq!(repo.git_index_content("app.ts"), "staged\n");
    assert_eq!(repo.read("app.ts"), "staged\nunstaged\n");

    // Verify grandchild process was terminated (allow brief OS reaping window).
    if let Ok(text) = fs::read_to_string(&pid_file)
        && let Ok(gpid) = text.trim().parse::<i32>()
    {
        let mut alive = true;
        for _ in 0..20 {
            let status = Command::new("kill")
                .args(["-0", &gpid.to_string()])
                .status()
                .unwrap();
            if !status.success() {
                alive = false;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(!alive, "grandchild pid {gpid} survived cancellation");
    }

    let _ = fs::remove_file(&pid_file);
    repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 10. Git worktrees & detached HEAD
// ---------------------------------------------------------------------------
#[test]
fn worktree_and_detached_head_support() {
    let main_repo = TempRepo::new("worktree-main");
    let base = make_numbered_lines(15);
    main_repo.write("lib.ts", &base);
    main_repo.commit_all("init");

    let wt_path = std::env::temp_dir().join(format!("staged-wt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&wt_path);
    main_repo.git(&[
        "worktree",
        "add",
        "--detach",
        &wt_path.to_string_lossy(),
        "HEAD",
    ]);

    // Inside detached-HEAD worktree: partially stage lib.ts and format line 2.
    let staged = base.replace("line 02: original", "line 02: wt-staged");
    fs::write(wt_path.join("lib.ts"), &staged).unwrap();
    Command::new("git")
        .current_dir(&wt_path)
        .args(["add", "lib.ts"])
        .status()
        .unwrap();
    let worktree = staged.replace("line 14: original", "line 14: wt-unstaged");
    fs::write(wt_path.join("lib.ts"), &worktree).unwrap();

    let rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(
            r#"for f in "$@"; do sed 's/line 02: wt-staged/line 02: WT-FIXED/' "$f" > "$f.tmp" && mv "$f.tmp" "$f"; done"#,
        )],
    )]);

    let opts = RunOptions::new(&wt_path);
    let outcome = staged_core::run(&opts, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);

    let wt_index = String::from_utf8(
        Command::new("git")
            .current_dir(&wt_path)
            .args(["show", ":lib.ts"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(wt_index.contains("line 02: WT-FIXED"));
    assert!(!wt_index.contains("line 14: wt-unstaged"));

    let wt_disk = fs::read_to_string(wt_path.join("lib.ts")).unwrap();
    assert!(wt_disk.contains("line 02: WT-FIXED"));
    assert!(wt_disk.contains("line 14: wt-unstaged"));

    let _ = fs::remove_dir_all(&wt_path);
}

// ---------------------------------------------------------------------------
// 11. --fail-on-changes, --no-stash, allow_empty, scoped re-staging
// ---------------------------------------------------------------------------
#[test]
fn fail_on_changes_no_stash_empty_commit_and_scoped_restaging() {
    let repo = TempRepo::new("options-parity");
    repo.write("a.ts", "orig\n");
    repo.write("b.ts", "b-orig\n");
    repo.commit_all("init");

    repo.write("a.ts", "changed\n");
    repo.git(&["add", "a.ts"]);
    repo.write("b.ts", "b-unstaged\n");
    repo.write("untracked.txt", "keep-me\n");

    // 1. --fail-on-changes reverts modifications and fails.
    let mutate_a = StaticRules::new(vec![StaticRule::new(
        "a.ts",
        vec![sh_cmd(r#"echo "formatted" > a.ts"#)],
    )]);
    let foc = repo
        .options()
        .with_change_policy(ChangePolicy::FailOnUnstaged);
    let res = staged_core::run(&foc, &mutate_a, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(res.status, RunStatus::FailedOnChanges);
    assert_eq!(res.modified_files, vec!["a.ts"]);
    assert_eq!(repo.git_index_content("a.ts"), "changed\n");
    assert_eq!(repo.read("b.ts"), "b-unstaged\n");
    assert_eq!(repo.read("untracked.txt"), "keep-me\n");

    // 2. --hide-unstaged: the task rewrites a.ts, rewrites the hidden b.ts, and creates
    // temp.log. Like lint-staged, the change to b.ts is staged too, so it is merged with the
    // hidden unstaged edit. The two edits overlap, so the run reports a conflict and restores
    // the original state instead of dropping either edit. Untracked files are never staged.
    let sneaky = StaticRules::new(vec![StaticRule::new(
        "a.ts",
        vec![sh_cmd(
            r#"echo "formatted-a" > a.ts; echo "sneaky-b" > b.ts; echo "tmp" > temp.log"#,
        )],
    )]);
    let hide_all = repo.options().with_hide(HideMode::Unstaged);
    let res = staged_core::run(&hide_all, &sneaky, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(res.status, RunStatus::MergeConflict);
    assert_eq!(res.recovery.unwrap().conflicted_files, ["b.ts"]);
    assert_eq!(repo.git_index_content("a.ts"), "changed\n");
    assert_eq!(repo.git_index_content("b.ts"), "b-orig\n");
    assert_eq!(repo.read("b.ts"), "b-unstaged\n");
    assert_eq!(repo.read("untracked.txt"), "keep-me\n");

    // Without the overlap, the task's edit to the other file is staged.
    let format_a = StaticRules::new(vec![StaticRule::new(
        "a.ts",
        vec![sh_cmd(
            r#"echo "formatted-a" > a.ts; echo "tmp" > temp.log"#,
        )],
    )]);
    let res = staged_core::run(&hide_all, &format_a, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(res.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("a.ts"), "formatted-a\n");
    assert_eq!(repo.git_index_content("b.ts"), "b-orig\n");
    assert_eq!(repo.read("b.ts"), "b-unstaged\n");
    assert!(
        !repo
            .git(&["ls-files", "--", "temp.log"])
            .contains("temp.log")
    );

    // 3. Empty commit rejection when formatter reverts staged file back to HEAD.
    // Like lint-staged, the formatter's revert stays staged (no rollback) so the user is not
    // trapped re-committing the same formatting-only diff, and unstaged edits stay intact.
    let revert_to_head = StaticRules::new(vec![StaticRule::new(
        "a.ts",
        vec![sh_cmd(r#"echo "orig" > a.ts"#)],
    )]);
    let empty_res = staged_core::run(
        &repo.options(),
        &revert_to_head,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(empty_res.status, RunStatus::EmptyCommit);
    assert_eq!(repo.git_index_content("a.ts"), "orig\n");
    assert_eq!(repo.read("b.ts"), "b-unstaged\n");
    repo.assert_no_leftover_artifacts();

    // With allow_empty: true, re-stage a change and verify reverting it succeeds.
    repo.write("a.ts", "formatted-a\n");
    repo.git(&["add", "a.ts"]);
    let allow_empty_opts = repo.options().with_allow_empty(true);
    let ok_empty = staged_core::run(
        &allow_empty_opts,
        &revert_to_head,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(ok_empty.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("a.ts"), "orig\n");

    // 4. --no-stash mode: re-stages targeted edits directly.
    repo.write("a.ts", "v2\n");
    repo.git(&["add", "a.ts"]);
    let no_stash = repo.options().with_backup(BackupMode::None);
    let ns_res =
        staged_core::run(&no_stash, &mutate_a, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(ns_res.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("a.ts"), "formatted\n");
}

// ---------------------------------------------------------------------------
// 12. Impure CommandResolver (dynamic JS callback contract) + lockfile recovery
// ---------------------------------------------------------------------------
struct ImpureCallbackResolver;

impl CommandResolver for ImpureCallbackResolver {
    fn is_pure(&self) -> bool {
        false
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let mut tasks = Vec::new();
        let not_markdown = FilePatterns::glob("!(*.md)").compile()?;
        for file in ctx.staged_files {
            // Unstaged hunks MUST already be hidden before impure resolvers execute!
            let on_disk = fs::read_to_string(&file.abs_path)
                .map_err(|e| ResolveError::Custom(e.to_string()))?;
            if on_disk.contains("unstaged") {
                return Err(ResolveError::Custom(
                    "impure resolver saw unhidden unstaged changes!".into(),
                ));
            }
            if not_markdown.matches(&file.cwd_rel_path) {
                // Dynamic JS functions typically interpolate filenames and set append_files = false.
                let mut cmd = sh_cmd(&format!(
                    r#"sed 's/line 02: staged/line 02: DYNAMIC/' "{}" > "{}.tmp" && mv "{}.tmp" "{}""#,
                    file.cwd_rel_path, file.cwd_rel_path, file.cwd_rel_path, file.cwd_rel_path
                ));
                cmd.append_files = false;
                tasks.push(ResolvedTask::sequential(
                    "dynamic-js",
                    vec![cmd],
                    vec![file.repo_path.clone()],
                ));
            }
        }
        Ok(tasks)
    }
}

#[test]
fn impure_resolver_and_stale_lock_recovery() {
    let repo = TempRepo::new("impure-and-lock");
    let base = make_numbered_lines(15);
    repo.write("dyn.ts", &base);
    repo.commit_all("init");

    let staged = base.replace("line 02: original", "line 02: staged");
    repo.write("dyn.ts", &staged);
    repo.git(&["add", "dyn.ts"]);
    let worktree = staged.replace("line 14: original", "line 14: unstaged");
    repo.write("dyn.ts", &worktree);

    // 1. Live lock blocks concurrent run with AlreadyLocked.
    {
        let _live_lock = hold_run_lock(&repo.git_dir());
        let err = staged_core::run(
            &repo.options(),
            &ImpureCallbackResolver,
            &NoopEventSink,
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(matches!(err, EngineError::Git(GitError::AlreadyLocked(_))));
    }

    // 2. A lock file left by a dead run is not held by anyone, so it never blocks.
    fs::write(
        repo.git_dir().join("staged.lock"),
        "pid=9999999\nstarted_at=1\n",
    )
    .unwrap();

    let outcome = staged_core::run(
        &repo.options(),
        &ImpureCallbackResolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert!(
        repo.git_index_content("dyn.ts")
            .contains("line 02: DYNAMIC")
    );
    assert!(repo.read("dyn.ts").contains("line 02: DYNAMIC"));
    assert!(repo.read("dyn.ts").contains("line 14: unstaged"));
    repo.assert_no_leftover_artifacts();
}

// ---------------------------------------------------------------------------
// 13. Regression tests from independent review:
//     - --no-revert with stash preserves unrelated hidden unstaged edits
//     - GIT_LITERAL_PATHSPECS protects bracket route filenames ([id])
//     - --no-stash does not misidentify pre-existing partial unstaged edits
//     - partially-staged binary conflict returns MergeConflict with recovery patch
// ---------------------------------------------------------------------------
#[test]
fn review_regressions_no_revert_literal_pathspecs_no_stash_and_binary() {
    // A. `stash: true, revert: false` on TaskFailed restores unrelated hidden unstaged edits!
    let repo = TempRepo::new("no-revert-safe");
    repo.write("a.ts", "orig-a\n");
    repo.write("other.ts", "orig-other\n");
    repo.commit_all("init");

    repo.write("a.ts", "staged-a\n");
    repo.git(&["add", "a.ts"]);
    repo.write("other.ts", "precious-unstaged-work\n");

    let fail_rules = StaticRules::new(vec![StaticRule::new(
        "a.ts",
        vec![sh_cmd(r#"echo "task-edit" > a.ts; exit 1"#)],
    )]);
    let opts = repo.options().with_backup(BackupMode::StashOnly);
    let res = staged_core::run(&opts, &fail_rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(res.status, RunStatus::TaskFailed);
    // Task edit kept and staged on a.ts because revert=false (matching lint-staged), AND
    // unrelated unstaged work on other.ts restored!
    assert_eq!(repo.read("a.ts"), "task-edit\n");
    assert_eq!(repo.git_index_content("a.ts"), "task-edit\n");
    assert_eq!(repo.read("other.ts"), "precious-unstaged-work\n");

    // B. Literal pathspecs: staging `src/routes/[id]/page.tsx` must NEVER stage `src/routes/i/page.tsx`.
    let bracket_repo = TempRepo::new("literal-pathspec");
    bracket_repo.write("src/routes/[id]/page.tsx", "base\n");
    bracket_repo.write("src/routes/i/page.tsx", "sibling-base\n");
    bracket_repo.commit_all("init");

    bracket_repo.write("src/routes/[id]/page.tsx", "raw\n");
    bracket_repo.git(&["add", "src/routes/[id]/page.tsx"]);
    bracket_repo.write("src/routes/i/page.tsx", "sibling-unstaged\n");

    // Use an in-process callback so MSYS2 `sh.exe` on Windows does not glob-expand `[id]` in argv.
    let bracket_rules = CallbackResolver {
        pattern: "*.tsx",
        callback: Arc::new(ReplaceTextCallback {
            from: "raw",
            to: "FORMATTED",
        }),
    };
    let b_res = staged_core::run(
        &bracket_repo.options(),
        &bracket_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(b_res.status, RunStatus::Success);
    assert_eq!(
        bracket_repo.git_index_content("src/routes/[id]/page.tsx"),
        "FORMATTED\n"
    );
    assert_eq!(
        bracket_repo.git_index_content("src/routes/i/page.tsx"),
        "sibling-base\n"
    );
    assert_eq!(
        bracket_repo.read("src/routes/i/page.tsx"),
        "sibling-unstaged\n"
    );

    // C. `--no-stash` with a read-only task on a partially-staged file must NOT stage pre-existing
    // unstaged hunks or falsely trip `--fail-on-changes`.
    let ns_repo = TempRepo::new("no-stash-partial");
    ns_repo.write("p.ts", "base\n");
    ns_repo.commit_all("init");
    ns_repo.write("p.ts", "staged-hunk\n");
    ns_repo.git(&["add", "p.ts"]);
    ns_repo.write("p.ts", "staged-hunk\nunstaged-hunk\n");

    let noop = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd("true")])]);
    let ns_opts = ns_repo
        .options()
        .with_backup(BackupMode::None)
        .with_change_policy(ChangePolicy::FailOnUnstaged);
    let ns_res = staged_core::run(&ns_opts, &noop, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(ns_res.status, RunStatus::Success);
    assert_eq!(ns_res.modified_files, Vec::<String>::new());
    assert_eq!(ns_repo.git_index_content("p.ts"), "staged-hunk\n");
    assert_eq!(ns_repo.read("p.ts"), "staged-hunk\nunstaged-hunk\n");

    // D. Partially-staged binary file modified by task returns MergeConflict with recovery patch.
    let bin_repo = TempRepo::new("binary-partial");
    bin_repo.write_bytes("blob.bin", &[0, 1, 2, 3, 4]);
    bin_repo.commit_all("init");
    bin_repo.write_bytes("blob.bin", &[0, 1, 9, 3, 4]);
    bin_repo.git(&["add", "blob.bin"]);
    bin_repo.write_bytes("blob.bin", &[0, 1, 9, 3, 8]);

    let bin_rules = StaticRules::new(vec![StaticRule::new(
        "*.bin",
        vec![sh_cmd(r"printf '\000\001\007\003\004' > blob.bin")],
    )]);
    let bin_res = staged_core::run(
        &bin_repo.options(),
        &bin_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(bin_res.status, RunStatus::MergeConflict);
    let rec = bin_res.recovery.expect("binary conflict recovery info");
    assert!(rec.patch_path.unwrap().exists());
    assert_eq!(bin_repo.read_bytes("blob.bin"), vec![0, 1, 9, 3, 8]);
}

// ---------------------------------------------------------------------------
// 14. Hardened Git invariants:
//     - `git add -N` (intent-to-add) survives rollback intact
//     - Unstaged `chmod +x` on a partially-staged file survives 3-way merge
//     - Targeted rollback leaves unrelated tracked file mtimes untouched
// ---------------------------------------------------------------------------
#[cfg(unix)]
#[test]
fn intent_to_add_exec_bit_and_targeted_rollback_invariants() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TempRepo::new("hardened-invariants");
    let base = make_numbered_lines(20);
    repo.write("script.sh", &base);
    repo.write("untouched.txt", "do not rewrite me\n");
    repo.commit_all("init");

    // Record mtime of an unrelated tracked file (wait briefly so a rewrite would show up).
    let untouched_path = repo.path().join("untouched.txt");
    let orig_mtime = fs::metadata(&untouched_path).unwrap().modified().unwrap();
    thread::sleep(Duration::from_millis(50));

    // Add an intent-to-add file (`git add -N`).
    repo.write("intent.txt", "intent content\n");
    repo.git(&["add", "-N", "intent.txt"]);

    // Partially stage script.sh AND apply an unstaged `chmod +x` in the working tree.
    let staged = base.replace("line 02: original", "line 02: staged");
    repo.write("script.sh", &staged);
    repo.git(&["add", "script.sh"]);
    let worktree = staged.replace("line 18: original", "line 18: unstaged");
    repo.write("script.sh", &worktree);
    let mut perms = fs::metadata(repo.path().join("script.sh"))
        .unwrap()
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(repo.path().join("script.sh"), perms).unwrap();

    // Part A: Failing run rolls back without rewriting untouched.txt and preserves `git add -N`.
    let fail_rules = StaticRules::new(vec![StaticRule::new(
        "*.sh",
        vec![sh_cmd(r#"echo "dirty" > script.sh; exit 1"#)],
    )]);
    let failed = staged_core::run(
        &repo.options(),
        &fail_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(failed.status, RunStatus::TaskFailed);
    assert_eq!(
        fs::metadata(&untouched_path).unwrap().modified().unwrap(),
        orig_mtime,
        "targeted rollback should not rewrite untouched tracked files"
    );
    let status = repo.git(&["status", "--porcelain=v1"]);
    assert!(
        status.lines().any(|l| l == " A intent.txt"),
        "intent-to-add status lost on rollback: {status}"
    );
    assert_eq!(repo.read("intent.txt"), "intent content\n");
    assert_ne!(
        fs::metadata(repo.path().join("script.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0,
        "unstaged +x lost on rollback"
    );

    // Part B: Clean 3-way merge preserves unstaged +x on disk while keeping index 100644.
    let fmt_rules = StaticRules::new(vec![StaticRule::new(
        "*.sh",
        vec![sh_cmd(
            r#"for f in "$@"; do sed 's/line 02: staged/line 02: FIXED/' "$f" > "$f.tmp" && mv "$f.tmp" "$f"; done"#,
        )],
    )]);
    let ok = staged_core::run(
        &repo.options(),
        &fmt_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(ok.status, RunStatus::Success);
    assert!(repo.read("script.sh").contains("line 02: FIXED"));
    assert!(repo.read("script.sh").contains("line 18: unstaged"));
    assert_ne!(
        fs::metadata(repo.path().join("script.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0,
        "unstaged +x lost after 3-way merge"
    );
    let idx_mode = repo.git(&["ls-files", "--stage", "script.sh"]);
    assert!(
        idx_mode.starts_with("100644 "),
        "index mode unexpectedly changed: {idx_mode}"
    );
}

// ---------------------------------------------------------------------------
// 15. lint-staged 17 / vp staged option parity:
//     --diff / --diff-filter, --continue-on-error, --no-hide-partially-staged
// ---------------------------------------------------------------------------
#[test]
fn diff_mode_continue_on_error_and_hide_partially_staged_parity() {
    let repo = TempRepo::new("parity-opts");
    repo.write("one.ts", "v1\n");
    repo.write("two.ts", "v1\n");
    repo.commit_all("c1");

    repo.write("one.ts", "v2\n");
    repo.commit_all("c2");

    // 1. `--diff HEAD~1..HEAD` runs on files changed between commits without requiring staged files.
    let diff_log = repo.path().join("diff.log");
    let diff_rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(&format!(
            r#"for f in "$@"; do printf '%s\n' "$f" >> "{}"; done"#,
            sh_path(&diff_log)
        ))],
    )]);
    let diff_opts = repo
        .options()
        .with_selection(FileSelection::diff("HEAD~1..HEAD"))
        .with_relative(true);
    let diff_res =
        staged_core::run(&diff_opts, &diff_rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(diff_res.status, RunStatus::Success);
    assert_eq!(fs::read_to_string(&diff_log).unwrap(), "one.ts\n");
    let _ = fs::remove_file(&diff_log);

    // 2. `--continue-on-error` executes ALL tasks to completion before failing & rolling back.
    repo.write("one.ts", "staged-one\n");
    repo.write("two.ts", "staged-two\n");
    repo.git(&["add", "one.ts", "two.ts"]);

    let ran_log = std::env::temp_dir().join(format!("staged-coe-{}.log", std::process::id()));
    let _ = fs::remove_file(&ran_log);
    let coe_rules = StaticRules::new(vec![
        StaticRule::new(
            "one.ts",
            vec![sh_cmd(&format!(
                r#"echo "task0" >> "{}"; exit 1"#,
                sh_path(&ran_log)
            ))],
        ),
        StaticRule::new(
            "two.ts",
            vec![sh_cmd(&format!(
                r#"echo "task1" >> "{}""#,
                sh_path(&ran_log)
            ))],
        ),
    ]);
    let mut coe_opts = repo.options();
    coe_opts.continue_on_error = true;
    coe_opts.concurrency = 1; // deterministic order: task0 fails, task1 MUST still run!
    let coe_res =
        staged_core::run(&coe_opts, &coe_rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(coe_res.status, RunStatus::TaskFailed);
    assert_eq!(fs::read_to_string(&ran_log).unwrap(), "task0\ntask1\n");
    let _ = fs::remove_file(&ran_log);

    // 3. `--no-hide-partially-staged`: task sees unstaged hunk on disk, read-only task does not
    // falsely re-stage it, and `--fail-on-changes` passes when untouched.
    repo.write("one.ts", "staged-one\nunstaged-extra\n");
    let seen_unstaged = StaticRules::new(vec![StaticRule::new(
        "one.ts",
        vec![sh_cmd(r#"grep -q "unstaged-extra" one.ts"#)],
    )]);
    let no_hide = repo
        .options()
        .with_hide(HideMode::None)
        .with_change_policy(ChangePolicy::FailOnUnstaged);
    let nh_res = staged_core::run(
        &no_hide,
        &seen_unstaged,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(nh_res.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("one.ts"), "staged-one\n");
    assert_eq!(repo.read("one.ts"), "staged-one\nunstaged-extra\n");
    repo.assert_no_leftover_artifacts();
}

#[test]
fn batched_parallel_partial_merge_preserves_contents_exec_bits_and_conflicts() {
    let repo = TempRepo::new("batched-partial-merge");
    let paths = [
        "src/a.ts",
        "src/sub dir/b [1].ts",
        "scripts/run.sh",
        "src/c.ts",
    ];
    for p in paths {
        repo.write(p, "line1\nline2\nline3\nline4\nline5\n");
    }
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-m", "init"]);

    // Stage top-line edits and leave non-overlapping bottom-line unstaged edits across all 4 files
    // (plus an unstaged chmod +x on scripts/run.sh).
    for p in paths {
        repo.write(p, "STAGED\nline2\nline3\nline4\nline5\n");
    }
    repo.git(&["add", "-A"]);
    for p in paths {
        repo.write(p, "STAGED\nline2\nline3\nline4\nUNSTAGED\n");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = repo.path().join("scripts/run.sh");
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }

    // Formatter mutates line 1 of all 4 files -> exercises the multi-file batched merge path.
    let fmt_rules = StaticRules::new(vec![StaticRule::new(
        "*.{ts,sh}",
        vec![sh_cmd(
            r#"for f in "$@"; do sed '1s/STAGED/FORMATTED/' "$f" > "$f.tmp" && mv "$f.tmp" "$f"; done"#,
        )],
    )]);
    let outcome = staged_core::run(
        &repo.options(),
        &fmt_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    for p in paths {
        assert_eq!(
            repo.git_index_content(p),
            "FORMATTED\nline2\nline3\nline4\nline5\n",
            "index mismatch for {p}"
        );
        assert_eq!(
            repo.read(p),
            "FORMATTED\nline2\nline3\nline4\nUNSTAGED\n",
            "worktree mismatch for {p}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(repo.path().join("scripts/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "unstaged executable bit should survive");
    }

    // Now test a mixed batch: src/a.ts merges cleanly while src/c.ts has an overlapping conflict
    // under `--no-revert` (clean merge written, conflict patch saved for src/c.ts).
    repo.write("src/a.ts", "STAGED_A\nline2\nline3\nline4\nline5\n");
    repo.write("src/c.ts", "STAGED_C\nline2\nline3\nline4\nline5\n");
    repo.git(&["add", "src/a.ts", "src/c.ts"]);
    repo.write("src/a.ts", "STAGED_A\nline2\nline3\nline4\nUNSTAGED_A\n");
    repo.write(
        "src/c.ts",
        "UNSTAGED_CONFLICT_C\nline2\nline3\nline4\nline5\n",
    );

    let conflict_rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(
            r#"for f in "$@"; do sed '1s/STAGED_/FMT_/' "$f" > "$f.tmp" && mv "$f.tmp" "$f"; done"#,
        )],
    )]);
    let no_revert = repo.options().with_backup(BackupMode::StashOnly);
    let res = staged_core::run(
        &no_revert,
        &conflict_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(res.status, RunStatus::MergeConflict);
    let recovery = res.recovery.expect("recovery info");
    assert_eq!(recovery.conflicted_files, vec!["src/c.ts"]);
    assert!(recovery.patch_path.as_ref().is_some_and(|p| p.is_file()));
    assert_eq!(
        repo.read("src/a.ts"),
        "FMT_A\nline2\nline3\nline4\nUNSTAGED_A\n"
    );
    assert_eq!(repo.read("src/c.ts"), "FMT_C\nline2\nline3\nline4\nline5\n");
}

#[test]
fn hide_all_hides_and_restores_untracked_files_and_handles_collisions() {
    struct CheckUntrackedHiddenCallback {
        untracked_abs: PathBuf,
        fail: bool,
        recreate_collision: bool,
    }
    impl TaskCallback for CheckUntrackedHiddenCallback {
        fn run(&self, files: &[String], _cancel: &CancelToken) -> CallbackResult {
            assert!(
                !self.untracked_abs.exists(),
                "untracked file should be hidden during --hide-all: {}",
                self.untracked_abs.display()
            );
            for f in files {
                let text = fs::read_to_string(f).expect("read staged");
                fs::write(f, text.replace("staged", "FORMATTED")).expect("write staged");
            }
            if self.recreate_collision {
                if let Some(parent) = self.untracked_abs.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(&self.untracked_abs, "task-generated\n").unwrap();
            }
            CallbackResult::new(!self.fail, "")
        }
    }

    let repo = TempRepo::new("hide-all-untracked");
    repo.write("a.ts", "base\n");
    repo.write("other.ts", "other-base\n");
    repo.commit_all("init");

    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    // Unstaged edit to another tracked file + nested untracked file.
    repo.write("other.ts", "other-unstaged\n");
    repo.write("scratch/draft.ts", "untracked-precious\n");

    // 1. Success path: untracked file is hidden while task runs, then restored cleanly.
    let opts = repo.options().with_hide(HideMode::All);
    let res = staged_core::run(
        &opts,
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(CheckUntrackedHiddenCallback {
                untracked_abs: repo.path().join("scratch/draft.ts"),
                fail: false,
                recreate_collision: false,
            }),
        },
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(res.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("a.ts"), "FORMATTED\n");
    assert_eq!(repo.read("other.ts"), "other-unstaged\n");
    assert_eq!(repo.read("scratch/draft.ts"), "untracked-precious\n");
    repo.assert_no_leftover_artifacts();

    // 2. Failure rollback path: task fails after hiding untracked file -> rollback restores it.
    repo.write("a.ts", "staged-2\n");
    repo.git(&["add", "a.ts"]);
    let fail_res = staged_core::run(
        &opts,
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(CheckUntrackedHiddenCallback {
                untracked_abs: repo.path().join("scratch/draft.ts"),
                fail: true,
                recreate_collision: false,
            }),
        },
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(fail_res.status, RunStatus::TaskFailed);
    assert_eq!(repo.git_index_content("a.ts"), "staged-2\n");
    assert_eq!(repo.read("other.ts"), "other-unstaged\n");
    assert_eq!(repo.read("scratch/draft.ts"), "untracked-precious\n");
    repo.assert_no_leftover_artifacts();

    // 3. Collision path: task creates a file at the same path as a hidden untracked file ->
    //    reports MergeConflict with a recovery patch containing the original untracked file and
    //    rolls back cleanly.
    let col_res = staged_core::run(
        &opts,
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(CheckUntrackedHiddenCallback {
                untracked_abs: repo.path().join("scratch/draft.ts"),
                fail: false,
                recreate_collision: true,
            }),
        },
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(col_res.status, RunStatus::MergeConflict);
    let recovery = col_res.recovery.expect("recovery info");
    assert_eq!(recovery.conflicted_files, vec!["scratch/draft.ts"]);
    let patch_path = recovery.patch_path.expect("conflict patch");
    let patch_text = fs::read_to_string(&patch_path).unwrap();
    assert!(
        patch_text.contains("untracked-precious"),
        "expected untracked content in conflict patch: {patch_text}"
    );
    assert_eq!(repo.read("scratch/draft.ts"), "untracked-precious\n");
}

// ---------------------------------------------------------------------------
// Hardening review regressions (P1 #1..#7, P2 #1..#2)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn hide_all_preserves_raw_crlf_permissions_and_symlinks_under_filters_and_config() {
    use std::os::unix::fs::PermissionsExt;

    struct NoopOrFail(bool);
    impl TaskCallback for NoopOrFail {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            CallbackResult::new(!self.0, "")
        }
    }

    // 1. `*.txt text eol=lf` + CRLF untracked file at mode 0600 (success + failure rollback).
    let repo = TempRepo::new("p1-1-filters");
    repo.write(".gitattributes", "*.txt text eol=lf\n");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");

    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);

    let crlf_bytes = b"line1\r\nline2\r\n";
    let secret_path = repo.path().join("secret.txt");
    fs::write(&secret_path, crlf_bytes).unwrap();
    fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o600)).unwrap();

    // 2. `core.filemode=false` + untracked 0755 script.
    repo.git(&["config", "core.filemode", "false"]);
    let script_path = repo.path().join("run.sh");
    fs::write(&script_path, "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();

    // 3. `core.symlinks=false` + untracked symlink to `a.ts`.
    repo.git(&["config", "core.symlinks", "false"]);
    let link_path = repo.path().join("alias.link");
    std::os::unix::fs::symlink("a.ts", &link_path).unwrap();

    let opts = repo.options().with_hide(HideMode::All);

    for fail in [false, true] {
        let outcome = staged_core::run(
            &opts,
            &CallbackResolver {
                pattern: "*.ts",
                callback: Arc::new(NoopOrFail(fail)),
            },
            &NoopEventSink,
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(
            outcome.status,
            if fail {
                RunStatus::TaskFailed
            } else {
                RunStatus::Success
            }
        );
        assert_eq!(fs::read(&secret_path).unwrap(), crlf_bytes);
        assert_eq!(
            fs::symlink_metadata(&secret_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::symlink_metadata(&script_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        let link_meta = fs::symlink_metadata(&link_path).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(fs::read_link(&link_path).unwrap(), PathBuf::from("a.ts"));
        repo.assert_no_leftover_artifacts();
    }
}

#[test]
fn hide_refuses_tracked_deletion_obstructed_by_directory_with_ignored_files() {
    struct NoopCb;
    impl TaskCallback for NoopCb {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            CallbackResult::ok("")
        }
    }

    for with_non_ignored_sibling in [false, true] {
        let label = if with_non_ignored_sibling {
            "p1-2-dir-sibling"
        } else {
            "p1-2-dir-ignored"
        };
        let repo = TempRepo::new(label);
        repo.write(".gitignore", "*.cache\n");
        repo.write("a.ts", "base\n");
        repo.write("thing", "original tracked file\n");
        repo.commit_all("init");

        repo.write("a.ts", "staged\n");
        repo.git(&["add", "a.ts"]);

        // Replace tracked file `thing` on disk with directory `thing/` containing `ignored.cache`.
        fs::remove_file(repo.path().join("thing")).unwrap();
        fs::create_dir(repo.path().join("thing")).unwrap();
        fs::write(
            repo.path().join("thing/ignored.cache"),
            "precious-ignored\n",
        )
        .unwrap();
        if with_non_ignored_sibling {
            fs::write(repo.path().join("thing/sibling.txt"), "precious-sibling\n").unwrap();
        }

        let opts = repo.options().with_hide(HideMode::All);

        let err = staged_core::run(
            &opts,
            &CallbackResolver {
                pattern: "*.ts",
                callback: Arc::new(NoopCb),
            },
            &NoopEventSink,
            &CancelToken::new(),
        )
        .expect_err("hiding must refuse to clobber a directory occupying a tracked path");
        assert!(
            matches!(err, EngineError::Git(GitError::UnsafeHideObstruction { ref path, .. }) if path == "thing"),
            "unexpected error: {err:?}"
        );
        assert!(repo.path().join("thing").is_dir());
        assert_eq!(repo.read("thing/ignored.cache"), "precious-ignored\n");
        if with_non_ignored_sibling {
            assert_eq!(repo.read("thing/sibling.txt"), "precious-sibling\n");
        }
        repo.assert_no_leftover_artifacts();
    }
}

#[test]
fn hide_all_preserves_untracked_save_between_backup_and_hide_and_partial_hide_failure() {
    struct SaveOnBackupSink {
        draft_path: PathBuf,
    }
    impl EventSink for SaveOnBackupSink {
        fn on_event(&self, event: Event<'_>) {
            if matches!(event, Event::BackupCreated { .. }) {
                fs::write(&self.draft_path, "updated\n").unwrap();
            }
        }
    }
    struct ShouldNotRunCb;
    impl TaskCallback for ShouldNotRunCb {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            panic!("tasks must not run after concurrent modification during hide");
        }
    }

    // Part A: Editor saves `draft` between `BackupCreated` and `hide_unstaged()`.
    let repo = TempRepo::new("p1-3-save-between");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    repo.write("draft", "original\n");

    let opts = repo.options().with_hide(HideMode::All);
    let sink = SaveOnBackupSink {
        draft_path: repo.path().join("draft"),
    };
    let err = staged_core::run(
        &opts,
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(ShouldNotRunCb),
        },
        &sink,
        &CancelToken::new(),
    )
    .expect_err("expected concurrent modification error");
    assert!(
        matches!(err, EngineError::Git(GitError::ConcurrentModification { ref path, .. }) if path == "draft"),
        "unexpected error: {err:?}"
    );
    assert_eq!(repo.read("draft"), "updated\n");
    repo.assert_no_leftover_artifacts();

    // Part B: Failure halfway through hiding untracked files restores only the hidden entry and
    // leaves the unhidden file untouched (Unix read-only parent dir).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let repo2 = TempRepo::new("p1-3-partial-hide");
        repo2.write("a.ts", "base\n");
        repo2.commit_all("init");
        repo2.write("a.ts", "staged\n");
        repo2.git(&["add", "a.ts"]);
        repo2.write("a_first.txt", "first-precious\n");
        repo2.write("locked_dir/z_second.txt", "second-precious\n");

        let locked_dir = repo2.path().join("locked_dir");
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o555)).unwrap();
        // Skip if running as root (where 0555 still allows rename).
        let can_unlink_in_readonly = fs::rename(
            locked_dir.join("z_second.txt"),
            locked_dir.join("z_second.txt"),
        )
        .is_ok();
        if can_unlink_in_readonly {
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
        } else {
            let opts = repo2.options().with_hide(HideMode::All);
            staged_core::run(
                &opts,
                &CallbackResolver {
                    pattern: "*.ts",
                    callback: Arc::new(ShouldNotRunCb),
                },
                &NoopEventSink,
                &CancelToken::new(),
            )
            .expect_err("hiding inside 0555 directory should fail");
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(repo2.read("a_first.txt"), "first-precious\n");
            assert_eq!(repo2.read("locked_dir/z_second.txt"), "second-precious\n");
            repo2.assert_no_leftover_artifacts();
        }
    }
}

#[cfg(unix)]
#[test]
fn hide_all_detects_post_index_change_hook_collision_without_losing_original() {
    use std::os::unix::fs::PermissionsExt;

    struct EditAndMarkCb {
        marker: PathBuf,
    }
    impl TaskCallback for EditAndMarkCb {
        fn run(&self, files: &[String], _cancel: &CancelToken) -> CallbackResult {
            for f in files {
                let text = fs::read_to_string(f).unwrap();
                fs::write(f, text.replace("staged", "FORMATTED")).unwrap();
            }
            fs::write(&self.marker, "ready\n").unwrap();
            CallbackResult::ok("")
        }
    }

    for revert in [true, false] {
        let label = if revert {
            "p1-4-hook-revert"
        } else {
            "p1-4-hook-no-revert"
        };
        let repo = TempRepo::new(label);
        repo.write("a.ts", "base\n");
        repo.commit_all("init");

        // Install a `post-index-change` hook that creates `draft` during `stage_paths()`.
        let marker = repo.git_dir().join("trigger-hook");
        let hook_path = repo.git_dir().join("hooks/post-index-change");
        fs::create_dir_all(hook_path.parent().unwrap()).unwrap();
        fs::write(
            &hook_path,
            format!(
                "#!/bin/sh\nif [ -f '{}' ]; then\n  printf 'hook\\n' > draft\nfi\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        repo.write("a.ts", "staged\n");
        repo.git(&["add", "a.ts"]);
        repo.write("draft", "user\n");

        let opts = repo
            .options()
            .with_hide(HideMode::All)
            .with_backup(if revert {
                BackupMode::StashAndRevert
            } else {
                BackupMode::StashOnly
            });

        let outcome = staged_core::run(
            &opts,
            &CallbackResolver {
                pattern: "*.ts",
                callback: Arc::new(EditAndMarkCb { marker }),
            },
            &NoopEventSink,
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(outcome.status, RunStatus::MergeConflict);
        let recovery = outcome.recovery.expect("recovery info");
        assert_eq!(recovery.conflicted_files, vec!["draft"]);
        let patch_path = recovery.patch_path.expect("patch path");
        assert!(patch_path.is_file());
        let patch = fs::read_to_string(&patch_path).unwrap();
        assert!(patch.contains("user"), "patch missing original:\n{patch}");

        if revert {
            assert!(recovery.restored);
            assert_eq!(repo.read("draft"), "user\n");
            assert_eq!(repo.git_index_content("a.ts"), "staged\n");
        } else {
            assert!(!recovery.restored);
            assert_eq!(repo.read("draft"), "hook\n");
            let backup = recovery.backup.expect("backup preserved");
            assert!(backup.dir.join("untracked-vault").is_dir());
            assert!(patch_path.starts_with(&backup.dir));
        }
    }
}

#[test]
fn conflict_patch_ignores_textconv_and_applies_cleanly_including_binary() {
    struct RecreateFilesCb {
        repo_root: PathBuf,
    }
    impl TaskCallback for RecreateFilesCb {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            fs::write(self.repo_root.join("draft.txt"), "task-text\n").unwrap();
            fs::write(self.repo_root.join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
            CallbackResult::ok("")
        }
    }

    let repo = TempRepo::new("p1-5-textconv");
    repo.write(".gitattributes", "*.txt diff=wc\n");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    repo.git(&["config", "diff.wc.textconv", "wc -c"]);

    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);

    let orig_txt = b"precious\n";
    let orig_bin: Vec<u8> = vec![0x00, 0xff, 0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    fs::write(repo.path().join("draft.txt"), orig_txt).unwrap();
    fs::write(repo.path().join("blob.bin"), &orig_bin).unwrap();

    let opts = repo
        .options()
        .with_hide(HideMode::All)
        .with_backup(BackupMode::None);

    let outcome = staged_core::run(
        &opts,
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(RecreateFilesCb {
                repo_root: repo.path().to_path_buf(),
            }),
        },
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::MergeConflict);
    let recovery = outcome.recovery.expect("recovery");
    let patch_path = recovery.patch_path.expect("patch path");
    assert!(patch_path.is_file());

    // Apply the patch inside a clean disposable Git repo and verify exact byte-for-byte recovery.
    let verify = TempRepo::new("p1-5-verify-apply");
    verify.git(&["apply", &patch_path.to_string_lossy()]);
    assert_eq!(fs::read(verify.path().join("draft.txt")).unwrap(), orig_txt);
    assert_eq!(fs::read(verify.path().join("blob.bin")).unwrap(), orig_bin);
}

#[test]
fn repeated_no_stash_collisions_preserve_each_unique_recovery_patch() {
    struct WriteDraftCb {
        path: PathBuf,
        content: &'static str,
    }
    impl TaskCallback for WriteDraftCb {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            fs::write(&self.path, self.content).unwrap();
            CallbackResult::ok("")
        }
    }

    let repo = TempRepo::new("p1-6-unique-patches");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    repo.write("draft", "precious1\n");

    let opts = repo
        .options()
        .with_hide(HideMode::All)
        .with_backup(BackupMode::None);

    let run1 = staged_core::run(
        &opts,
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(WriteDraftCb {
                path: repo.path().join("draft"),
                content: "task1\n",
            }),
        },
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(run1.status, RunStatus::MergeConflict);
    let rec1 = run1.recovery.expect("recovery 1");
    let patch1 = rec1.patch_path.expect("patch 1");
    assert!(rec1.backup.is_some());
    assert_eq!(repo.read("draft"), "task1\n");

    let run2 = staged_core::run(
        &opts,
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(WriteDraftCb {
                path: repo.path().join("draft"),
                content: "task2\n",
            }),
        },
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(run2.status, RunStatus::MergeConflict);
    let rec2 = run2.recovery.expect("recovery 2");
    let patch2 = rec2.patch_path.expect("patch 2");
    assert!(rec2.backup.is_some());
    assert_ne!(
        patch1, patch2,
        "repeated --no-stash runs must not overwrite"
    );

    assert!(patch1.is_file(), "first patch disappeared");
    assert!(patch2.is_file(), "second patch missing");

    let v1 = TempRepo::new("p1-6-apply-1");
    v1.git(&["apply", &patch1.to_string_lossy()]);
    assert_eq!(v1.read("draft"), "precious1\n");

    let v2 = TempRepo::new("p1-6-apply-2");
    v2.git(&["apply", &patch2.to_string_lossy()]);
    assert_eq!(v2.read("draft"), "task1\n");
}

/// A panic in code of the host goes through `run`, and only the drop of the session can restore the
/// files then.
#[test]
fn a_panic_in_the_event_sink_brings_hidden_edits_back() {
    struct PanicWhenHidden;
    impl EventSink for PanicWhenHidden {
        fn on_event(&self, event: Event<'_>) {
            if let Event::UnstagedHidden { file_count, .. } = event {
                panic!("{file_count} hidden");
            }
        }
    }

    let repo = TempRepo::new("panic");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    repo.write("a.ts", "staged\nunstaged\n");
    repo.write("draft", "precious\n");
    let options = repo.options().with_hide(HideMode::All);
    let rules = StaticRules::new(vec![writer("*.ts", "true")]);

    let run = || staged_core::run(&options, &rules, &PanicWhenHidden, &CancelToken::new());
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_err();
    assert_eq!(panic.downcast_ref::<String>().unwrap(), "2 hidden");
    assert_eq!(repo.read("a.ts"), "staged\nunstaged\n");
    assert_eq!(repo.git_index_content("a.ts"), "staged\n");
    assert_eq!(repo.read("draft"), "precious\n");
    repo.assert_no_leftover_artifacts();
}

#[test]
fn no_revert_detects_obstructing_parent_file_symlink_and_inaccessible_dir() {
    enum Obstruction {
        RegularFile,
        #[cfg(unix)]
        Symlink,
        #[cfg(unix)]
        InaccessibleDir,
    }
    struct ObstructParentCb {
        data_path: PathBuf,
        kind: Obstruction,
    }
    impl TaskCallback for ObstructParentCb {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            match self.kind {
                Obstruction::RegularFile => {
                    fs::write(&self.data_path, "task-file\n").unwrap();
                }
                #[cfg(unix)]
                Obstruction::Symlink => {
                    std::os::unix::fs::symlink("a.ts", &self.data_path).unwrap();
                }
                #[cfg(unix)]
                Obstruction::InaccessibleDir => {
                    use std::os::unix::fs::PermissionsExt;
                    fs::create_dir(&self.data_path).unwrap();
                    fs::set_permissions(&self.data_path, fs::Permissions::from_mode(0o000))
                        .unwrap();
                }
            }
            CallbackResult::ok("")
        }
    }

    let cases = [
        ("p2-1-file", Obstruction::RegularFile),
        #[cfg(unix)]
        ("p2-1-symlink", Obstruction::Symlink),
        #[cfg(unix)]
        ("p2-1-inaccessible", Obstruction::InaccessibleDir),
    ];

    for (label, kind) in cases {
        let repo = TempRepo::new(label);
        repo.write("a.ts", "base\n");
        repo.commit_all("init");
        repo.write("a.ts", "staged\n");
        repo.git(&["add", "a.ts"]);
        repo.write("data/draft", "original-draft\n");

        // Skip inaccessible dir check when running as root (chmod 000 still allows access).
        #[cfg(unix)]
        let check_inaccessible = matches!(kind, Obstruction::InaccessibleDir);
        #[cfg(unix)]
        if check_inaccessible {
            use std::os::unix::fs::PermissionsExt;
            let probe = repo.path().join("_probe_000");
            fs::create_dir(&probe).unwrap();
            fs::set_permissions(&probe, fs::Permissions::from_mode(0o000)).unwrap();
            let root_bypass = fs::write(probe.join("x"), "y").is_ok();
            fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = fs::remove_dir_all(&probe);
            if root_bypass {
                continue;
            }
        }

        let opts = repo
            .options()
            .with_hide(HideMode::All)
            .with_backup(BackupMode::StashOnly);

        let is_file = matches!(kind, Obstruction::RegularFile);
        #[cfg(unix)]
        let is_symlink = matches!(kind, Obstruction::Symlink);
        let outcome = staged_core::run(
            &opts,
            &CallbackResolver {
                pattern: "*.ts",
                callback: Arc::new(ObstructParentCb {
                    data_path: repo.path().join("data"),
                    kind,
                }),
            },
            &NoopEventSink,
            &CancelToken::new(),
        )
        .unwrap();

        // Restore permissions before drop so TempRepo cleanup always succeeds.
        #[cfg(unix)]
        if check_inaccessible {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                fs::set_permissions(repo.path().join("data"), fs::Permissions::from_mode(0o755));
        }

        assert_eq!(outcome.status, RunStatus::MergeConflict, "case {label}");
        let recovery = outcome.recovery.expect("recovery");
        assert_eq!(recovery.conflicted_files, vec!["data/draft"]);
        let patch_path = recovery.patch_path.expect("patch path");
        assert!(patch_path.is_file());
        let patch = fs::read_to_string(&patch_path).unwrap();
        assert!(patch.contains("original-draft"));
        let backup = recovery.backup.expect("backup preserved");
        assert!(backup.dir.join("untracked-vault").is_dir());

        if is_file {
            assert_eq!(repo.read("data"), "task-file\n");
        }
        #[cfg(unix)]
        if is_symlink {
            assert!(
                fs::symlink_metadata(repo.path().join("data"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn unix_batched_partial_merge_handles_overlong_prefixed_paths() {
    struct FormatTwoCb;
    impl TaskCallback for FormatTwoCb {
        fn run(&self, files: &[String], _cancel: &CancelToken) -> CallbackResult {
            for f in files {
                let text = fs::read_to_string(f).unwrap();
                fs::write(f, text.replace("STAGED", "FORMATTED")).unwrap();
            }
            CallbackResult::ok("")
        }
    }

    let repo = TempRepo::new("p2-2-unix-long");
    // Size two partially-staged files so their working paths fit under the OS PATH_MAX while
    // `<git_dir>/staged-run-<id>/merge/b/<repo_path>` exceeds PATH_MAX (4096 on Linux, 1024 on
    // macOS), exercising the flat merge fallback on Unix.
    let target_live_len: usize = if cfg!(target_os = "macos") { 995 } else { 4065 };
    let root_len = repo.path().as_os_str().len();
    let filename = "file_1.ts";
    let needed_dir_len = target_live_len.saturating_sub(root_len + 1 + filename.len() + 1);
    let mut segments = Vec::new();
    let mut current = 0usize;
    let mut idx = 0usize;
    while current < needed_dir_len {
        let remaining = needed_dir_len - current;
        let seg_len = remaining.min(180);
        let seg = format!("d{idx:03}_{}", "x".repeat(seg_len.saturating_sub(5)));
        current += seg.len() + 1;
        segments.push(seg);
        idx += 1;
    }
    let deep_dir = segments.join("/");
    let paths = [
        format!("{deep_dir}/file_1.ts"),
        format!("{deep_dir}/file_2.ts"),
    ];

    let live_len = repo.path().join(&paths[0]).as_os_str().len();
    let prefixed_len = repo
        .git_dir()
        .join("staged-run-0123456789abcdef")
        .join("merge")
        .join("b")
        .join(&paths[0])
        .as_os_str()
        .len();
    let os_limit = if cfg!(target_os = "macos") {
        1024
    } else {
        4096
    };
    assert!(live_len < os_limit, "live_len={live_len} >= {os_limit}");
    assert!(
        prefixed_len > os_limit,
        "prefixed_len={prefixed_len} <= {os_limit}"
    );

    for p in &paths {
        repo.write(p, "line1\nline2\nline3\nline4\nline5\n");
    }
    repo.commit_all("init long unix");

    for p in &paths {
        repo.write(p, "STAGED\nline2\nline3\nline4\nline5\n");
    }
    repo.git(&["add", "-A"]);
    for p in &paths {
        repo.write(p, "STAGED\nline2\nline3\nline4\nUNSTAGED\n");
    }

    let outcome = staged_core::run(
        &repo.options(),
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(FormatTwoCb),
        },
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Success, "{outcome:?}");
    for p in &paths {
        assert_eq!(
            repo.git_index_content(p),
            "FORMATTED\nline2\nline3\nline4\nline5\n"
        );
        assert_eq!(repo.read(p), "FORMATTED\nline2\nline3\nline4\nUNSTAGED\n");
    }
    repo.assert_no_leftover_artifacts();
}

#[cfg(unix)]
#[test]
fn refusing_symlink_obstructed_hide_preserves_outside_file() {
    struct ShouldNotRunCb;
    impl TaskCallback for ShouldNotRunCb {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            panic!("tasks must not run when tracked hide is obstructed by a symlink");
        }
    }

    let parent = std::env::temp_dir().join(format!(
        "staged-recheck-p1-1-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&parent);
    let outside = parent.join("outside");
    let repo_dir = parent.join("repo");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(outside.join("x"), "precious-outside\n").unwrap();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo_dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["config", "user.email", "t@e.com"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    fs::create_dir_all(repo_dir.join("sub")).unwrap();
    fs::write(repo_dir.join("sub/x"), "tracked\n").unwrap();
    fs::write(repo_dir.join("a.ts"), "base\n").unwrap();
    run_git(&["add", "-A"]);
    run_git(&["commit", "-m", "init"]);

    fs::write(repo_dir.join("a.ts"), "staged\n").unwrap();
    run_git(&["add", "a.ts"]);

    // Replace tracked directory `sub` with a symlink pointing outside the repo.
    fs::remove_dir_all(repo_dir.join("sub")).unwrap();
    std::os::unix::fs::symlink("../outside", repo_dir.join("sub")).unwrap();

    let opts = RunOptions::new(&repo_dir)
        .with_hide(HideMode::All)
        .with_backup(BackupMode::StashAndRevert);

    let err = staged_core::run(
        &opts,
        &CallbackResolver {
            pattern: "*.ts",
            callback: Arc::new(ShouldNotRunCb),
        },
        &NoopEventSink,
        &CancelToken::new(),
    )
    .expect_err("expected UnsafeHideObstruction");
    assert!(
        matches!(
            err,
            EngineError::Git(GitError::UnsafeHideObstruction { ref path, ref obstruction, .. })
                if path == "sub/x" && obstruction == "sub"
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(outside.join("x")).unwrap(),
        "precious-outside\n",
        "rollback must never delete a file outside the repository through a symlink"
    );
    let _ = fs::remove_dir_all(&parent);
}

#[cfg(unix)]
#[test]
fn hide_all_rejects_unreadable_untracked_file_and_cross_device_remove_failure() {
    use std::os::unix::fs::PermissionsExt;

    struct ShouldNotRunCb;
    impl TaskCallback for ShouldNotRunCb {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            panic!("tasks must not run when hiding an untracked file fails");
        }
    }

    // Part A: Unreadable `0000` untracked file must fail instead of silently bypassing hiding.
    let repo = TempRepo::new("recheck-unreadable");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    let secret = repo.path().join("secret.txt");
    fs::write(&secret, "top-secret\n").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

    let root_can_read = fs::read(&secret).is_ok();
    if !root_can_read {
        let opts = repo.options().with_hide(HideMode::All);
        let err = staged_core::run(
            &opts,
            &CallbackResolver {
                pattern: "*.ts",
                callback: Arc::new(ShouldNotRunCb),
            },
            &NoopEventSink,
            &CancelToken::new(),
        );
        assert!(err.is_err(), "expected unreadable untracked file to fail");
    }
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fs::read_to_string(&secret).unwrap(), "top-secret\n");

    // Part B: Cross-device `--separate-git-dir` under `/dev/shm` (when mounted separately from
    // `/tmp`) must fail BEFORE launching tasks when removing the source from a `0555` dir fails.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        if let (Ok(tmp_meta), Ok(shm_meta)) =
            (fs::metadata(std::env::temp_dir()), fs::metadata(shm))
            && tmp_meta.dev() != shm_meta.dev()
            && !root_can_read
        {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let work =
                std::env::temp_dir().join(format!("staged-xdev-work-{}-{id}", std::process::id()));
            let git_dir = shm.join(format!("staged-xdev-git-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&work);
            let _ = fs::remove_dir_all(&git_dir);
            fs::create_dir_all(&work).unwrap();

            let init = Command::new("git")
                .current_dir(&work)
                .args([
                    "init",
                    "-b",
                    "main",
                    &format!("--separate-git-dir={}", git_dir.display()),
                ])
                .output()
                .unwrap();
            assert!(init.status.success());
            for args in [
                &["config", "user.name", "Test"][..],
                &["config", "user.email", "t@e.com"],
                &["config", "commit.gpgsign", "false"],
            ] {
                let out = Command::new("git")
                    .current_dir(&work)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success());
            }
            fs::write(work.join("a.ts"), "base\n").unwrap();
            assert!(
                Command::new("git")
                    .current_dir(&work)
                    .args(["add", "-A"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .current_dir(&work)
                    .args(["commit", "-m", "init"])
                    .status()
                    .unwrap()
                    .success()
            );
            fs::write(work.join("a.ts"), "staged\n").unwrap();
            assert!(
                Command::new("git")
                    .current_dir(&work)
                    .args(["add", "a.ts"])
                    .status()
                    .unwrap()
                    .success()
            );
            fs::create_dir_all(work.join("sub")).unwrap();
            fs::write(work.join("sub/draft"), "precious\n").unwrap();
            fs::set_permissions(work.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();

            let opts = RunOptions::new(&work).with_hide(HideMode::All);
            let err = staged_core::run(
                &opts,
                &CallbackResolver {
                    pattern: "*.ts",
                    callback: Arc::new(ShouldNotRunCb),
                },
                &NoopEventSink,
                &CancelToken::new(),
            );
            fs::set_permissions(work.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                err.is_err(),
                "expected cross-device source removal failure to abort before tasks"
            );
            assert_eq!(
                fs::read_to_string(work.join("sub/draft")).unwrap(),
                "precious\n"
            );
            let _ = fs::remove_dir_all(&work);
            let _ = fs::remove_dir_all(&git_dir);
        }
    }
}

// ---------------------------------------------------------------------------
// Index and attribute setups where a faster backup once lost or staged the wrong content
// ---------------------------------------------------------------------------

/// With a split index, Git stores most entries in a shared file named after its checksum, and a
/// backup index can trigger writing a new one.
#[test]
fn split_index_backup_keeps_unstaged_edits() {
    let repo = TempRepo::new("split-index");
    for i in 0..10 {
        repo.write(&format!("f{i}.ts"), &make_numbered_lines(12));
    }
    repo.commit_all("init");
    repo.git(&["update-index", "--split-index"]);
    repo.write("new1.ts", "new\n");
    repo.write("new2.ts", "new\n");
    let staged = make_numbered_lines(12).replace("line 01: original", "line 01: staged");
    repo.write("f1.ts", &staged);
    repo.git(&["add", "new1.ts", "new2.ts", "f1.ts"]);
    let unstaged = format!("{staged}unstaged\n");
    repo.write("f1.ts", &unstaged);
    // Enough unstaged deletions that Git rewrites the shared index for the backup.
    for i in 5..8 {
        fs::remove_file(repo.path().join(format!("f{i}.ts"))).unwrap();
    }

    for (script, status) in [
        ("exit 0", RunStatus::Success),
        ("echo broken > f1.ts; exit 1", RunStatus::TaskFailed),
    ] {
        let rules = StaticRules::new(vec![StaticRule::new("f1.ts", vec![sh_cmd(script)])]);
        let outcome =
            staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(outcome.status, status);
        assert_eq!(repo.read("f1.ts"), unstaged, "{script}");
        assert_eq!(repo.git_index_content("f1.ts"), staged, "{script}");
        assert!(!repo.path().join("f5.ts").exists());
        repo.assert_no_leftover_artifacts();
    }
}

/// Hiding a partially staged `.gitattributes` changes which files Git reports as modified. A file
/// that differs only under the staged attributes was not changed by a task.
#[test]
fn hiding_gitattributes_does_not_stage_other_files() {
    let repo = TempRepo::new("hidden-attributes");
    repo.write(".gitattributes", "# attributes\n");
    repo.write("f.txt", "one\ntwo\n");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    repo.write(".gitattributes", "# staged attributes\n");
    repo.write("a.ts", "staged\n");
    repo.git(&["add", ".gitattributes", "a.ts"]);
    repo.write(".gitattributes", "# staged attributes\n*.txt text\n");
    repo.write("f.txt", "one\r\ntwo\r\n");

    let rules = StaticRules::new(vec![StaticRule::new("a.ts", vec![sh_cmd("true")])]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("f.txt"), "one\ntwo\n");
    assert_eq!(repo.read("f.txt"), "one\r\ntwo\r\n");
}

/// A task that asks Git what changed must not see the files whose edits were just hidden.
#[test]
fn hidden_files_look_unmodified_to_tasks() {
    let repo = TempRepo::new("hidden-stat");
    repo.write("a.ts", &make_numbered_lines(12));
    repo.commit_all("init");
    let staged = make_numbered_lines(12).replace("line 01: original", "line 01: staged");
    repo.write("a.ts", &staged);
    repo.git(&["add", "a.ts"]);
    repo.write("a.ts", &format!("{staged}unstaged\n"));

    let rules = StaticRules::new(vec![StaticRule::new(
        "a.ts",
        vec![sh_cmd("git diff-files --quiet")],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
}

/// Many changed files are staged with a direct lookup instead of `git add`. Deletions, mode
/// changes, symlinks, and a file that became a directory must end up the same.
#[cfg(unix)]
#[test]
fn staging_many_files_matches_git_add() {
    let repo = TempRepo::new("bulk-staging");
    for i in 0..150 {
        repo.write(&format!("src/f{i}.ts"), "base\n");
    }
    repo.commit_all("init");
    for i in 0..150 {
        repo.write(&format!("src/f{i}.ts"), "staged\n");
    }
    repo.git(&["add", "-A"]);

    let script = "cd src && for f in *.ts; do echo fixed > $f; done; rm f0.ts f1.ts; \
                  chmod +x f2.ts; ln -sf f3.ts f4.ts; rm f5.ts; mkdir f5.ts; echo in > f5.ts/a.ts; \
                  echo new > untracked.ts";
    let mut command = sh_cmd(script);
    command.append_files = false;
    let rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![command])]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);

    // `git add -u` plus the directory's file describes the same working tree.
    let staged = repo.git(&["ls-files", "-s"]);
    repo.git(&["add", "-u"]);
    repo.git(&["add", "src/f5.ts/a.ts"]);
    assert_eq!(staged, repo.git(&["ls-files", "-s"]));
    assert!(!staged.contains("f0.ts") && !staged.contains("untracked"));
    assert!(staged.contains("100755") && staged.contains("120000"));
}

/// An editor can save a file right after it was hidden, for example while a JavaScript config loads.
/// That save is merged like one that happens while the tasks run, instead of being overwritten.
#[test]
fn a_hidden_file_saved_before_the_tasks_start_keeps_the_save() {
    struct SaveAfterHiding<'a>(&'a TempRepo);
    impl EventSink for SaveAfterHiding<'_> {
        fn on_event(&self, event: Event<'_>) {
            if let Event::UnstagedHidden { .. } = event {
                self.0
                    .write("a.ts", "staged\n1\n2\n3\nunstaged\n4\n5\n6\nsaved\n");
            }
        }
    }
    let repo = TempRepo::new("save-after-hiding");
    repo.write("a.ts", "base\n1\n2\n3\n");
    repo.commit_all("init");
    repo.write("a.ts", "staged\n1\n2\n3\n4\n5\n6\n");
    repo.git(&["add", "a.ts"]);
    repo.write("a.ts", "staged\n1\n2\n3\nunstaged\n4\n5\n6\n");
    let rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd("true")])]);
    let outcome = staged_core::run(
        &repo.options(),
        &rules,
        &SaveAfterHiding(&repo),
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(
        repo.read("a.ts"),
        "staged\n1\n2\n3\nunstaged\n4\n5\n6\nsaved\n"
    );
}

/// `git add -u` skips files outside a sparse checkout, but they can be on disk with unstaged edits.
#[test]
fn unstaged_edits_outside_a_sparse_checkout_survive() {
    for (script, status) in [
        ("true", RunStatus::Success),
        // Damages a visible edit, which the rollback has to undo.
        (
            "echo damaged > out/visible.ts; exit 1",
            RunStatus::TaskFailed,
        ),
    ] {
        let repo = TempRepo::new("sparse-edits");
        repo.write("in/a.ts", "base\n");
        repo.write("out/partial.ts", "base\n");
        repo.write("out/visible.ts", "base\n");
        repo.commit_all("init");
        repo.git(&["sparse-checkout", "set", "in"]);
        repo.write("out/partial.ts", "staged\n");
        repo.git(&["add", "--sparse", "out/partial.ts"]);
        repo.write("out/partial.ts", "staged\nunstaged\n");
        repo.write("out/visible.ts", "base\nvisible\n");

        let rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd(script)])]);
        let outcome =
            staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(outcome.status, status);
        assert_eq!(
            repo.read("out/partial.ts"),
            "staged\nunstaged\n",
            "{script}"
        );
        assert_eq!(repo.read("out/visible.ts"), "base\nvisible\n", "{script}");
        assert_eq!(repo.git_index_content("out/partial.ts"), "staged\n");
    }
}

/// `git add` refuses files outside a sparse checkout, also when there are many of them.
#[test]
fn files_outside_a_sparse_checkout_are_not_staged() {
    for count in [1, 150] {
        let repo = TempRepo::new("sparse");
        for i in 0..count {
            repo.write(&format!("out/o{i}.ts"), "base\n");
        }
        repo.write("in/a.ts", "base\n");
        repo.commit_all("init");
        repo.git(&["sparse-checkout", "set", "in"]);
        repo.write("in/a.ts", "staged\n");
        repo.git(&["add", "in/a.ts"]);

        let script = format!(
            "mkdir -p out; i=0; while [ $i -lt {count} ]; do echo generated > out/o$i.ts; i=$((i+1)); done"
        );
        let mut command = sh_cmd(&script);
        command.append_files = false;
        let rules = StaticRules::new(vec![StaticRule::new("a.ts", vec![command])]);
        let _ = staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new());
        assert_eq!(repo.git_index_content("out/o0.ts"), "base\n", "{count}");
        assert_eq!(repo.git_index_content("in/a.ts"), "staged\n", "{count}");
    }
}

/// After `git add -N`, the content of a file is only on disk.
#[test]
fn edits_in_a_file_after_git_add_n_survive_a_failed_run() {
    for (script, another_edit) in [
        ("echo corrupted > wip.ts; exit 1", false),
        ("echo corrupted > wip.ts; exit 1", true),
        ("rm wip.ts; exit 1", false),
    ] {
        let repo = TempRepo::new("intent-to-add");
        repo.write("a.txt", "a\n");
        repo.write("other.md", "other\n");
        repo.commit_all("init");
        repo.write("wip.ts", "precious\n");
        repo.write("second.ts", "second\n");
        repo.git(&["add", "-N", "wip.ts", "second.ts"]);
        repo.write("a.txt", "staged\n");
        repo.git(&["add", "a.txt"]);
        if another_edit {
            repo.write("other.md", "unstaged\n");
        }
        let status = repo.git(&["status", "--porcelain=v1"]);
        let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![sh_cmd(script)])]);
        let outcome =
            staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(outcome.status, RunStatus::TaskFailed);
        assert_eq!(repo.read("wip.ts"), "precious\n", "{script}");
        assert_eq!(repo.git(&["status", "--porcelain=v1"]), status, "{script}");
        repo.assert_no_leftover_artifacts();
    }
}

/// Many lint-staged configs end with `git add`. Then the file equals the index after the task, but
/// it did change.
#[test]
fn a_fix_that_the_task_stages_itself_is_merged_with_the_unstaged_edits() {
    let repo = TempRepo::new("self-staged");
    let base = make_numbered_lines(12);
    repo.write("a.txt", &base);
    repo.write("b.txt", &base);
    repo.commit_all("init");
    let staged = base.replace("line 02: original", "line 02: raw");
    for file in ["a.txt", "b.txt"] {
        repo.write(file, &staged);
        repo.git(&["add", file]);
        repo.write(
            file,
            &staged.replace("line 11: original", "line 11: unstaged"),
        );
    }
    let fix = r#"for f in "$@"; do sed 's/raw/fixed/' "$f" > "$f.new" && mv "$f.new" "$f"; done"#;
    let rules = StaticRules::new(vec![StaticRule::new(
        "a.txt",
        vec![sh_cmd(fix), sh_cmd(r#"git add -- "$@""#)],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(outcome.modified_files, ["a.txt"]);
    let fixed = staged.replace("line 02: raw", "line 02: fixed");
    assert_eq!(repo.git_index_content("a.txt"), fixed);
    assert_eq!(
        repo.read("a.txt"),
        fixed.replace("line 11: original", "line 11: unstaged")
    );
    assert_eq!(repo.git_index_content("b.txt"), staged);
    assert_eq!(
        repo.read("b.txt"),
        staged.replace("line 11: original", "line 11: unstaged")
    );
    repo.assert_no_leftover_artifacts();
}

/// `--check` promises to fail when a tracked file changes. A task that stages its change, or a
/// deletion, leaves nothing for `git diff` to show.
#[test]
fn fail_on_changes_sees_what_a_task_stages() {
    for script in [
        "echo changed > other.md && git add other.md",
        "git rm -q other.md",
        "echo new > new.md && git add new.md",
    ] {
        for (backup, selection) in [
            (BackupMode::StashAndRevert, FileSelection::staged()),
            (BackupMode::None, FileSelection::staged()),
            (BackupMode::None, FileSelection::All),
        ] {
            let repo = TempRepo::new("staged-change");
            repo.write("a.txt", "a\n");
            repo.write("other.md", "other\n");
            repo.commit_all("init");
            repo.write("a.txt", "staged\n");
            repo.git(&["add", "a.txt"]);
            let index = repo.git(&["ls-files", "--stage"]);
            let mut command = sh_cmd(script);
            command.append_files = false;
            let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![command])]);
            let options = repo
                .options()
                .with_change_policy(ChangePolicy::FailOnAny)
                .with_backup(backup)
                .with_selection(selection.clone());
            let outcome =
                staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
            let context = format!("{script}, backup: {backup:?}, selection: {selection:?}");
            assert_eq!(outcome.status, RunStatus::FailedOnChanges, "{context}");
            assert_eq!(outcome.modified_files.len(), 1, "{context}");
            if backup == BackupMode::StashAndRevert {
                assert_eq!(repo.git(&["ls-files", "--stage"]), index, "{context}");
                assert_eq!(repo.read("other.md"), "other\n", "{context}");
                // lint-staged accepts what a task stages with `--fail-on-changes`.
                let lenient = options.with_change_policy(ChangePolicy::FailOnUnstaged);
                let outcome =
                    staged_core::run(&lenient, &rules, &NoopEventSink, &CancelToken::new())
                        .unwrap();
                assert_eq!(outcome.status, RunStatus::Success, "{context}");
                assert_ne!(repo.git(&["ls-files", "--stage"]), index, "{context}");
            }
            repo.assert_no_leftover_artifacts();
        }
    }
}

/// `git add` refuses a file outside a sparse checkout that the task staged with `--sparse`.
#[test]
fn a_task_can_stage_files_outside_a_sparse_checkout() {
    let repo = TempRepo::new("sparse-self-staged");
    repo.write("in/a.txt", "a\n");
    repo.write("out/b.txt", "b\n");
    repo.commit_all("init");
    repo.git(&["sparse-checkout", "set", "in"]);
    repo.write("in/a.txt", "staged\n");
    repo.git(&["add", "in/a.txt"]);
    let mut command =
        sh_cmd("mkdir -p out && echo generated > out/b.txt && git add --sparse out/b.txt");
    command.append_files = false;
    let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![command])]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("out/b.txt"), "generated\n");
}

/// `index.skipHash` leaves the checksum out of the index, which otherwise shows whether it changed.
#[test]
fn staged_changes_are_noticed_without_a_checksum_in_the_index() {
    let repo = TempRepo::new("skip-hash");
    repo.git(&["config", "index.skipHash", "true"]);
    repo.write("a.txt", "a\n");
    repo.write("other.md", "old\n");
    repo.commit_all("init");
    repo.write("a.txt", "b\n");
    repo.git(&["add", "a.txt"]);
    // The index keeps its size.
    let mut command = sh_cmd("echo new > other.md && git add other.md");
    command.append_files = false;
    let rules = StaticRules::new(vec![StaticRule::new("*.txt", vec![command])]);
    let options = repo.options().with_change_policy(ChangePolicy::FailOnAny);
    let outcome = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::FailedOnChanges);
    assert_eq!(repo.git_index_content("other.md"), "old\n");
}

/// A task can change only the executable bit of a file with hidden unstaged edits. That never
/// conflicts, and the change stays on disk unless the user changed the bit too.
#[cfg(unix)]
#[test]
fn an_executable_bit_from_a_task_is_merged_with_unstaged_edits() {
    use std::os::unix::fs::PermissionsExt;

    type Unstage = fn(&Path);
    let edit: Unstage = |file| fs::write(file, "staged\n2\n3\n4\nunstaged\n").unwrap();
    let delete: Unstage = |file| fs::remove_file(file).unwrap();
    let link: Unstage = |file| {
        fs::remove_file(file).unwrap();
        std::os::unix::fs::symlink("other.txt", file).unwrap();
    };
    for (name, unstage) in [("edit", edit), ("delete", delete), ("link", link)] {
        for stages_itself in [false, true] {
            let context = format!("{name}, stages itself: {stages_itself}");
            let repo = TempRepo::new("exec-bit");
            repo.write("a.sh", "base\n2\n3\n4\n5\n");
            repo.write("other.txt", "other\n");
            repo.commit_all("init");
            repo.write("a.sh", "staged\n2\n3\n4\n5\n");
            repo.git(&["add", "a.sh"]);
            let file = repo.path().join("a.sh");
            unstage(&file);
            let mut commands = vec![sh_cmd(r#"chmod +x "$@""#)];
            if stages_itself {
                commands.push(sh_cmd(r#"git add -- "$@""#));
            }
            let rules = StaticRules::new(vec![StaticRule::new("*.sh", commands)]);
            let outcome =
                staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new())
                    .unwrap();
            assert_eq!(outcome.status, RunStatus::Success, "{context}");
            let index = repo.git(&["ls-files", "--stage", "a.sh"]);
            assert!(index.starts_with("100755 "), "{context}: {index}");
            assert_eq!(
                repo.git_index_content("a.sh"),
                "staged\n2\n3\n4\n5\n",
                "{context}"
            );
            match name {
                "edit" => {
                    assert_eq!(repo.read("a.sh"), "staged\n2\n3\n4\nunstaged\n");
                    let mode = fs::metadata(&file).unwrap().permissions().mode();
                    assert_ne!(mode & 0o111, 0, "{context}");
                }
                "delete" => assert!(fs::symlink_metadata(&file).is_err(), "{context}"),
                _ => assert_eq!(fs::read_link(&file).unwrap(), Path::new("other.txt")),
            }
            repo.assert_no_leftover_artifacts();
        }
    }
}

/// What a run reports about its end, with the last line of `a.ts` at that moment.
struct EndReport {
    path: PathBuf,
    seen: Mutex<Vec<String>>,
    /// Cancelled when the first command is done.
    cancel: Option<CancelToken>,
}

impl EventSink for EndReport {
    fn on_event(&self, event: Event<'_>) {
        let moment = match event {
            Event::CommandFinished { .. } => {
                self.cancel.iter().for_each(CancelToken::cancel);
                return;
            }
            Event::RollbackStarted { reason, .. } => format!("{reason:?} started"),
            Event::RollbackFinished {
                preserved_recovery, ..
            } => {
                format!("finished, patch: {preserved_recovery}")
            }
            Event::MergeConflict { .. } => "conflict".to_owned(),
            Event::Completed { status, .. } => format!("{status:?}"),
            _ => return,
        };
        let content = fs::read_to_string(&self.path).unwrap();
        let last = content.lines().last().unwrap();
        self.seen.lock().unwrap().push(format!("{moment}: {last}"));
    }
}

/// A repository with a staged change in the third line of `a.ts`, and an unstaged one in the first. A
/// new last line can be merged with both.
fn repo_with_edits(label: &str) -> TempRepo {
    let repo = TempRepo::new(label);
    repo.write("a.ts", "one\ntwo\nthree\nend\n");
    repo.commit_all("init");
    repo.write("a.ts", "one\ntwo\nstaged\nend\n");
    repo.git(&["add", "a.ts"]);
    repo.write("a.ts", "mine\ntwo\nstaged\nend\n");
    repo
}

/// How a run ends when its tasks are over, for each reason, with and without `revert`. A rollback is
/// reported before it starts, and as finished when the files are back.
#[test]
fn a_run_ends_in_the_way_that_it_reports() {
    const PASSES: &str = "echo task >> a.ts";
    const FAILS: &str = "echo task >> a.ts; exit 1";
    const OVERLAPS: &str = "echo task > a.ts";
    const FAILS_AND_OVERLAPS: &str = "echo task > a.ts; exit 1";
    const RESETS: &str = "git show HEAD:a.ts > a.ts";
    const FAILS_AND_RESETS: &str = "git show HEAD:a.ts > a.ts; exit 1";
    let undone = |reason: &str, patch: bool| {
        let conflict = patch.then(|| "conflict: task".to_owned());
        let rest = [
            format!("{reason} started: task"),
            format!("finished, patch: {patch}: end"),
            format!("{reason}: end"),
        ];
        conflict.into_iter().chain(rest).collect::<Vec<_>>()
    };
    let kept = |events: &[&str]| events.iter().map(|&event| event.to_owned()).collect();
    let (revert, no_revert) = (true, false);
    let (refuse, allow) = (true, false);
    // The last column says whether the change of the task is staged.
    #[rustfmt::skip]
    let cases = [
        (PASSES, revert, allow, false, kept(&["Success: task"]), true),
        (PASSES, no_revert, allow, false, kept(&["Success: task"]), true),
        (OVERLAPS, revert, allow, false, undone("MergeConflict", true), false),
        (OVERLAPS, no_revert, allow, false, kept(&["conflict: task", "MergeConflict: task"]), true),
        (RESETS, revert, allow, false, kept(&["EmptyCommit: end"]), false),
        (RESETS, no_revert, allow, false, kept(&["EmptyCommit: end"]), false),
        (PASSES, revert, refuse, false, undone("FailedOnChanges", false), false),
        (PASSES, no_revert, refuse, false, kept(&["FailedOnChanges: task"]), false),
        (OVERLAPS, no_revert, refuse, false, kept(&["conflict: task", "FailedOnChanges: task"]), false),
        (FAILS, revert, allow, false, undone("TaskFailed", false), false),
        (FAILS, no_revert, allow, false, kept(&["TaskFailed: task"]), true),
        (FAILS, no_revert, refuse, false, kept(&["TaskFailed: task"]), false),
        (FAILS_AND_OVERLAPS, no_revert, allow, false, kept(&["conflict: task", "TaskFailed: task"]), true),
        (FAILS_AND_RESETS, no_revert, allow, false, kept(&["TaskFailed: end"]), false),
        (PASSES, revert, allow, true, undone("Cancelled", false), false),
        (PASSES, no_revert, allow, true, kept(&["Cancelled: task"]), false),
    ];
    for (script, reverts, fail_on_changes, cancels, expected, stages) in cases {
        let case = format!(
            "{script}, revert: {reverts}, fail on changes: {fail_on_changes}, cancel: {cancels}"
        );
        let repo = repo_with_edits("ends");
        let options = repo
            .options()
            .with_backup(if reverts {
                BackupMode::StashAndRevert
            } else {
                BackupMode::StashOnly
            })
            .with_change_policy(if fail_on_changes {
                ChangePolicy::FailOnUnstaged
            } else {
                ChangePolicy::Stage
            });
        // The second command never starts when the run is cancelled.
        let mut rule = writer("*.ts", script);
        rule.steps.push(vec![sh_cmd("true")]);
        let cancel = CancelToken::new();
        let sink = EndReport {
            path: repo.path().join("a.ts"),
            seen: Mutex::default(),
            cancel: cancels.then(|| cancel.clone()),
        };
        let outcome =
            staged_core::run(&options, &StaticRules::new(vec![rule]), &sink, &cancel).unwrap();
        assert_eq!(*sink.seen.lock().unwrap(), expected, "{case}");
        let is_staged = repo.git_index_content("a.ts").contains("task");
        assert_eq!(is_staged, stages, "{case}");
        // The files that a run changed, or that made it fail.
        let is_named = match outcome.status {
            RunStatus::MergeConflict | RunStatus::Cancelled => false,
            RunStatus::TaskFailed => !reverts && !fail_on_changes,
            _ => true,
        };
        assert_eq!(!outcome.modified_files.is_empty(), is_named, "{case}");

        // The unstaged change is back, or the outcome says where it is.
        let is_back = repo.read("a.ts").starts_with("mine\n");
        match outcome.recovery {
            None => assert!(is_back, "{case}"),
            Some(recovery) => {
                assert_eq!(recovery.restored, is_back, "{case}");
                assert_eq!(recovery.conflicted_files, ["a.ts"], "{case}");
                let patch = fs::read_to_string(recovery.patch_path.unwrap()).unwrap();
                assert!(patch.contains("+mine"), "{case}: {patch}");
            }
        }
        if is_back {
            repo.assert_no_leftover_artifacts();
        }
    }
}

/// No task ran, so a run with a backup undoes what the code of the config changed, also with
/// `--no-revert`. Without one, only the files with hidden edits are as before.
#[test]
fn a_run_whose_config_fails_ends_in_the_way_that_it_reports() {
    struct BreaksWhileResolving(PathBuf);
    impl CommandResolver for BreaksWhileResolving {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, _ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            for file in ["a.ts", "b.ts"] {
                fs::write(self.0.join(file), "task\n").unwrap();
            }
            Err(ResolveError::Custom("broken".to_owned()))
        }
    }
    for backup in [
        BackupMode::StashAndRevert,
        BackupMode::StashOnly,
        BackupMode::None,
    ] {
        let stash = backup != BackupMode::None;
        let repo = repo_with_edits("config-fails");
        repo.write("b.ts", "b\n");
        repo.git(&["add", "b.ts"]);
        repo.git(&["commit", "-q", "-m", "b", "b.ts"]);
        let options = repo.options().with_backup(backup);
        let sink = EndReport {
            path: repo.path().join("a.ts"),
            seen: Mutex::default(),
            cancel: None,
        };
        let resolver = BreaksWhileResolving(repo.path().to_path_buf());
        let error = staged_core::run(&options, &resolver, &sink, &CancelToken::new()).unwrap_err();
        assert!(
            matches!(error, EngineError::Resolve(ResolveError::Custom(_))),
            "{error}"
        );
        let (expected, other): (&[&str], _) = if stash {
            let events = &["ResolveFailed started: task", "finished, patch: false: end"];
            (events, "b\n")
        } else {
            (&[], "task\n")
        };
        assert_eq!(*sink.seen.lock().unwrap(), expected, "stash: {stash}");
        assert_eq!(
            repo.read("a.ts"),
            "mine\ntwo\nstaged\nend\n",
            "stash: {stash}"
        );
        assert_eq!(repo.read("b.ts"), other, "stash: {stash}");
        assert_eq!(repo.git_index_content("a.ts"), "one\ntwo\nstaged\nend\n");
        repo.assert_no_leftover_artifacts();
    }
}

/// Git stores uppercase, and lowercase is on disk.
const FILTER: &str = "case $1 in clean) exec tr a-z A-Z;; *) exec tr A-Z a-z;; esac\n";

/// A repository whose `*.bin` files need `tool.sh`, which Git does not track, like Git LFS.
fn repo_with_filter(label: &str) -> TempRepo {
    let repo = TempRepo::new(label);
    repo.write("tool.sh", FILTER);
    for command in ["clean", "smudge"] {
        repo.git(&[
            "config",
            &format!("filter.demo.{command}"),
            &format!("sh ./tool.sh {command}"),
        ]);
    }
    repo.git(&["config", "filter.demo.required", "true"]);
    repo.write(".gitignore", "tool.sh\n");
    repo.write(".gitattributes", "*.bin filter=demo\n");
    for file in ["a.ts", "b.ts", "c.bin", "d.bin", "z.ts"] {
        repo.write(file, "base\n");
        // Git reads a file again that is as new as the index.
        let file = fs::File::options()
            .write(true)
            .open(repo.path().join(file))
            .unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    }
    repo.commit_all("init");
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    repo
}

fn run_on_a(
    repo: &TempRepo,
    script: &str,
    mut options: RunOptions,
) -> Result<RunOutcome, EngineError> {
    let rules = StaticRules::new(vec![StaticRule::new("a.ts", vec![sh_cmd(script)])]);
    options.cwd = repo.path().to_path_buf();
    staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new())
}

const CHANGE_ALL: &str = "for f in a.ts b.ts c.bin z.ts; do echo task >> $f; done";

fn unknown_files(error: &GitError) -> &[String] {
    match error {
        GitError::ChangesUnknown { paths, .. } => paths,
        _ => panic!("{error}"),
    }
}

/// Without its filter, Git cannot tell whether a file changed. The others still come back, the error
/// names that file, and the backup stays.
#[test]
fn a_rollback_restores_what_does_not_need_the_broken_filter() {
    let repo = repo_with_filter("broken-filter");
    repo.write("z.ts", "staged\n");
    repo.git(&["add", "z.ts"]);
    repo.write("z.ts", "staged\nunstaged\n");

    let script = format!("{CHANGE_ALL}; git add b.ts; touch d.bin; rm tool.sh; exit 1");
    let error = run_on_a(&repo, &script, RunOptions::default()).expect_err("no filter");
    let message = error.to_string();
    let EngineError::Git(error) = error else {
        panic!("{message}");
    };
    assert_eq!(unknown_files(&error), ["c.bin", "d.bin"]);
    assert_eq!(
        repo.git(&["diff", "--cached", "--name-only"]),
        "a.ts\nz.ts\n"
    );
    for (file, content) in [
        ("a.ts", "staged\n"),
        ("b.ts", "base\n"),
        ("c.bin", "base\ntask\n"),
        ("d.bin", "base\n"),
        ("z.ts", "staged\nunstaged\n"),
    ] {
        assert_eq!(repo.read(file), content, "{file}");
    }
    let backups = repo.git(&["for-each-ref", "refs/staged-backup"]);
    assert_eq!(backups.lines().count(), 1);

    // The advice works once the filter does.
    let GitError::ChangesUnknown { tree, .. } = &error else {
        unreachable!();
    };
    repo.write("tool.sh", FILTER);
    for (advice, output) in [
        (["diff", "--name-only", tree], "c.bin\n"),
        (["restore", "--source", tree], ""),
    ] {
        let args = [&advice[..], &["--", "c.bin"]].concat();
        assert_eq!(repo.git(&args), output);
    }
    assert!(
        message.contains(&format!("git diff {tree} -- <file>")),
        "{message}"
    );
    assert!(
        message.contains(&format!("git restore --source={tree} -- <file>")),
        "{message}"
    );
    assert_eq!(repo.read("c.bin"), "base\n");
}

/// The clean filter of a notebook can remove its output, which then only exists on disk.
#[test]
fn a_file_that_may_be_unchanged_is_not_written_again() {
    let repo = repo_with_filter("only-on-disk");
    repo.git(&["config", "filter.demo.smudge", "cat"]);
    repo.write("tool.sh", "grep -v OUTPUT\n");
    repo.write("d.bin", "code\nOUTPUT\n");
    repo.git(&["add", "c.bin", "d.bin", "a.ts"]);
    let script = "echo task >> b.ts; touch d.bin; rm tool.sh; exit 1";
    let error = run_on_a(&repo, script, RunOptions::default()).expect_err("no filter");
    let EngineError::Git(error) = error else {
        panic!("{error}");
    };
    assert!(
        unknown_files(&error).contains(&"d.bin".to_owned()),
        "{error}"
    );
    assert_eq!(repo.read("d.bin"), "code\nOUTPUT\n");
    assert_eq!(repo.read("b.ts"), "base\n");
}

/// A file can have exactly the content that is in Git, although its filter would change it.
#[test]
fn a_file_with_the_content_from_git_is_not_taken_for_unchanged() {
    let repo = repo_with_filter("stored-content");
    let script = "git cat-file blob :c.bin > c.bin; rm tool.sh; exit 1";
    let error = run_on_a(&repo, script, RunOptions::default()).expect_err("no filter");
    let EngineError::Git(error) = error else {
        panic!("{error}");
    };
    assert_eq!(unknown_files(&error), ["c.bin"]);
    assert_eq!(repo.read("c.bin"), "BASE\n");
}

/// A task can change the program of a filter, when Git tracks it.
#[test]
fn a_rollback_restores_the_filter_before_the_files_that_need_it() {
    let repo = repo_with_filter("tracked-filter");
    repo.write(".gitignore", "\n");
    repo.git(&["add", "-f", ".gitignore", "tool.sh"]);
    let script = "echo 'cat > /dev/null; echo garbage' > tool.sh; echo task >> c.bin; exit 1";
    let outcome = run_on_a(&repo, script, RunOptions::default()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert_eq!(repo.read("c.bin"), "base\n");
    assert_eq!(repo.read("tool.sh"), FILTER);
    repo.assert_no_leftover_artifacts();

    // With the changed program, `d.bin` looks changed too. Writing it again would lose the output.
    let strip = "case $1 in clean) grep -v OUTPUT;; *) cat;; esac\n";
    repo.write("tool.sh", strip);
    repo.write("d.bin", "code\nOUTPUT\n");
    repo.git(&["add", "tool.sh", "c.bin", "d.bin"]);
    let script = "echo 'echo garbage' > tool.sh; touch d.bin; exit 1";
    let outcome = run_on_a(&repo, script, RunOptions::default()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert_eq!(repo.read("d.bin"), "code\nOUTPUT\n");
    assert_eq!(repo.read("tool.sh"), strip);
}

/// The rollback can bring back the program of a filter itself.
#[test]
fn a_rollback_tries_again_when_the_filter_is_back() {
    for hide_all in [false, true] {
        let repo = repo_with_filter("filter-is-back");
        // Either Git tracks the program, or `--hide-all` hides it.
        repo.write(".gitignore", "\n");
        repo.git(&["add", ".gitignore"]);
        if !hide_all {
            repo.git(&["add", "tool.sh"]);
        }
        let script = format!("rm -f tool.sh; {CHANGE_ALL}; exit 1");
        let options = RunOptions::default().with_hide(if hide_all {
            HideMode::All
        } else {
            HideMode::PartiallyStaged
        });
        let outcome = run_on_a(&repo, &script, options).unwrap();
        assert_eq!(outcome.status, RunStatus::TaskFailed);
        for file in ["b.ts", "c.bin", "z.ts"] {
            assert_eq!(repo.read(file), "base\n", "{file}");
        }
        assert_eq!(repo.read("tool.sh"), FILTER);
        repo.assert_no_leftover_artifacts();
    }
}

/// A signal can end Git in the middle of the rollback, here a filter that fails once.
#[test]
fn a_rollback_tries_a_failed_file_again() {
    let repo = repo_with_filter("fails-once");
    repo.write(
        ".git/smudge.sh",
        "if test -e .git/fail; then rm .git/fail; exit 1; fi; exec tr A-Z a-z\n",
    );
    repo.git(&["config", "filter.demo.smudge", "sh .git/smudge.sh"]);
    let script = format!("{CHANGE_ALL}; touch .git/fail; exit 1");
    let outcome = run_on_a(&repo, &script, RunOptions::default()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert!(!repo.path().join(".git/fail").exists());
    assert_eq!(repo.read("c.bin"), "base\n");
    repo.assert_no_leftover_artifacts();
}

/// `--no-revert` keeps what the tasks did, also when the run ends with an error.
#[test]
fn an_error_undoes_nothing_without_revert() {
    let repo = repo_with_filter("no-revert-error");
    repo.write("z.ts", "staged\n");
    repo.git(&["add", "z.ts"]);
    repo.write("z.ts", "staged\nunstaged\n");
    let script = "rm tool.sh; for f in a.ts b.ts c.bin; do echo task >> $f; done; exit 1";
    let options = RunOptions::default().with_backup(BackupMode::StashOnly);
    run_on_a(&repo, script, options).expect_err("Git cannot compare `c.bin`");
    for (file, content) in [
        ("a.ts", "staged\ntask\n"),
        ("b.ts", "base\ntask\n"),
        ("c.bin", "base\ntask\n"),
        ("z.ts", "staged\nunstaged\n"),
    ] {
        assert_eq!(repo.read(file), content, "{file}");
    }
}

/// Git deletes a file before it runs the filter for the new version. When Git cannot hide a file,
/// only the backup has the edit then, and the user must learn that.
#[test]
fn a_file_that_git_lost_while_hiding_is_named() {
    let repo = repo_with_filter("cannot-hide");
    for file in ["b.ts", "c.bin", "z.ts"] {
        repo.write(file, "staged\n");
        repo.git(&["add", file]);
        repo.write(file, "staged\nunstaged\n");
    }
    repo.git(&["config", "filter.demo.smudge", "false"]);
    let error = run_on_a(&repo, "true", RunOptions::default()).expect_err("Git cannot hide it");
    let message = error.to_string();
    let EngineError::RollbackFailed { rollback, .. } = error else {
        panic!("{message}");
    };
    let GitError::FilesNotRestored { tree, paths, .. } = rollback else {
        panic!("{message}");
    };
    assert_eq!(paths, ["c.bin"]);
    for file in ["b.ts", "z.ts"] {
        assert_eq!(repo.read(file), "staged\nunstaged\n", "{file}");
    }
    repo.git(&["config", "filter.demo.smudge", "sh ./tool.sh smudge"]);
    repo.git(&["restore", &format!("--source={tree}"), "--", "c.bin"]);
    assert_eq!(repo.read("c.bin"), "staged\nunstaged\n");
}

/// The user has to know about both, because the next commit takes the index.
#[test]
fn a_rollback_reports_every_part_that_failed() {
    let repo = repo_with_filter("two-errors");
    let script = "echo task >> b.ts; git add b.ts; echo task >> c.bin; rm tool.sh; \
                  echo other > .git/index.lock; exit 1";
    let error = run_on_a(&repo, script, RunOptions::default()).expect_err("two parts failed");
    let message = error.to_string();
    let EngineError::Git(GitError::Several(errors)) = error else {
        panic!("{message}");
    };
    let [files, GitError::IndexNotRestored { paths: staged, .. }] = errors.as_slice() else {
        panic!("{message}");
    };
    assert_eq!(unknown_files(files), ["c.bin"]);
    assert_eq!(staged, &["b.ts"]);
    assert_eq!(repo.read("b.ts"), "base\n");
}

/// The first error says why the run failed, and the second one what is left to do.
#[test]
fn a_failed_rollback_does_not_replace_the_first_error() {
    let repo = repo_with_filter("staging-fails");
    let script = "echo task >> b.ts; git add b.ts; echo more >> b.ts; echo other > .git/index.lock";
    let error = run_on_a(&repo, script, RunOptions::default()).expect_err("the index is locked");
    let message = error.to_string();
    let EngineError::RollbackFailed {
        error, rollback, ..
    } = error
    else {
        panic!("{message}");
    };
    assert!(
        matches!(*error, EngineError::Git(GitError::CommandFailed { .. })),
        "{message}"
    );
    assert!(
        matches!(rollback, GitError::IndexNotRestored { .. }),
        "{message}"
    );
    assert_eq!(repo.read("b.ts"), "base\n");
}

/// Git takes the attributes of the other files from the `.gitattributes` on disk.
#[test]
fn a_rollback_restores_attributes_first() {
    let repo = TempRepo::new("attributes-first");
    // This name comes before `.gitattributes`.
    repo.write("+.txt", "base\n");
    repo.write(".gitattributes", "*.txt eol=crlf\n");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    repo.write("+.txt", "base\r\n");
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    let script = "echo > .gitattributes; echo task > +.txt; exit 1";
    let outcome = run_on_a(&repo, script, RunOptions::default()).unwrap();
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert_eq!(repo.read("+.txt"), "base\r\n");
    assert_eq!(repo.read(".gitattributes"), "*.txt eol=crlf\n");
}

/// Without the backup index, nothing tells what the task changed. That is not a restored state.
#[test]
fn a_rollback_that_cannot_find_the_changes_says_so() {
    let repo = repo_with_filter("unknown-changes");
    let script = "echo task >> b.ts; for index in .git/staged-run-*/backup.index; \
                  do echo broken > $index; done; exit 1";
    let error = run_on_a(&repo, script, RunOptions::default()).expect_err("`b.ts` is not restored");
    let message = error.to_string();
    let EngineError::Git(GitError::Several(errors)) = error else {
        panic!("{message}");
    };
    let [any, edited] = errors.as_slice() else {
        panic!("{message}");
    };
    assert_eq!(unknown_files(any), [""; 0]);
    assert_eq!(unknown_files(edited), ["a.ts"]);
    assert!(message.contains("some files"), "{message}");
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_modified_file_surfaces_invalid_utf8_instead_of_silently_skipping() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let repo = TempRepo::new("non-utf8-change");
    let bad_name = OsStr::from_bytes(b"bad-\xff.txt");
    let bad_path = repo.dir.join(bad_name);
    fs::write(&bad_path, "base\n").unwrap();
    repo.write("a.ts", "base\n");
    repo.write("b.ts", "clean-b\n");
    repo.write("z.ts", "clean-z\n");
    repo.commit_all("init");

    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    let script = "LC_ALL=C sh -c 'printf \"mutated-b\\n\" > b.ts; printf \"mutated-z\\n\" > z.ts; for f in bad-*; do printf \"mutated\\n\" > \"$f\"; done'";
    let err = run_on_a(&repo, script, RunOptions::default())
        .expect_err("non-UTF-8 modified tracked file must not be silently dropped");
    let message = err.to_string();
    let EngineError::RollbackFailed {
        error, rollback, ..
    } = &err
    else {
        panic!("expected RollbackFailed with ChangesUnknown, got: {message}");
    };
    assert!(
        matches!(error.as_ref(), EngineError::Git(GitError::InvalidUtf8(_))),
        "expected original InvalidUtf8 error, got: {error}"
    );
    let GitError::ChangesUnknown { source, .. } = rollback else {
        panic!("expected rollback ChangesUnknown, got: {rollback}");
    };
    assert!(
        matches!(source.as_ref(), GitError::InvalidUtf8(_)),
        "expected rollback source InvalidUtf8, got: {source}"
    );
    // Unrelated valid UTF-8 tracked files both before and after the invalid path must still be
    // restored, while the backup ref is retained for recovery.
    assert_eq!(
        fs::read_to_string(repo.dir.join("b.ts")).unwrap(),
        "clean-b\n"
    );
    assert_eq!(
        fs::read_to_string(repo.dir.join("z.ts")).unwrap(),
        "clean-z\n"
    );
    let backups = repo.git(&["for-each-ref", "refs/staged-backup"]);
    assert_eq!(backups.lines().count(), 1, "backup ref must be retained");
}

#[test]
fn broken_git_config_surfaces_command_failed_instead_of_not_a_repo() {
    let repo = TempRepo::new("broken-git-config");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);

    // Corrupt `.git/config` so `git rev-parse` fails with a config parse error instead of
    // "not a git repository".
    fs::write(repo.git_dir().join("config"), "[broken\n").unwrap();

    let rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd("true")])]);
    let err = staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new())
        .expect_err("corrupt .git/config must fail");
    assert!(
        matches!(err, EngineError::Git(GitError::CommandFailed { .. })),
        "expected GitError::CommandFailed for broken .git/config, got: {err:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn unrelated_unstaged_non_utf8_tracked_file_does_not_fail_run() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let repo = TempRepo::new("unrelated-non-utf8");
    let bad_name = OsStr::from_bytes(b"unrelated-\xff.txt");
    let bad_path = repo.dir.join(bad_name);
    fs::write(&bad_path, "base\n").unwrap();
    repo.write("a.ts", "base\n");
    repo.commit_all("init");

    // Leave an unrelated unstaged modification on the non-UTF-8 file, while staging `a.ts`.
    fs::write(&bad_path, "unstaged-user-edit\n").unwrap();
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);

    let outcome = run_on_a(&repo, "printf 'formatted\\n' > a.ts", RunOptions::default())
        .expect("unrelated unstaged non-UTF-8 file must not fail run");
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(repo.git_index_content("a.ts"), "formatted\n");
    assert_eq!(
        fs::read_to_string(&bad_path).unwrap(),
        "unstaged-user-edit\n"
    );
    repo.assert_no_leftover_artifacts();
}

#[cfg(target_os = "linux")]
#[test]
fn dirty_non_utf8_file_survives_task_failure_cancellation_deletion_and_crash_recovery() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let bad_name = OsStr::from_bytes(b"dirty-\xff.txt");

    // 1. Failing task leaves dirty non-UTF-8 file untouched -> clean rollback with zero errors.
    let repo = TempRepo::new("dirty-non-utf8-untouched-fail");
    let bad_path = repo.dir.join(bad_name);
    fs::write(&bad_path, "base\n").unwrap();
    repo.write("a.ts", "base\n");
    repo.commit_all("init");
    fs::write(&bad_path, "precious-user-bytes\n").unwrap();
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);

    let outcome = run_on_a(
        &repo,
        "printf 'mutated\\n' > a.ts; exit 1",
        RunOptions::default(),
    )
    .expect("untouched dirty non-UTF-8 file must not produce rollback error");
    assert_eq!(outcome.status, RunStatus::TaskFailed);
    assert_eq!(
        fs::read_to_string(&bad_path).unwrap(),
        "precious-user-bytes\n"
    );
    assert_eq!(repo.read("a.ts"), "staged\n");
    repo.assert_no_leftover_artifacts();

    // 2. Failing task OVERWRITES dirty non-UTF-8 file -> rollback restores original user bytes.
    let outcome2 = run_on_a(
        &repo,
        "LC_ALL=C sh -c 'for f in dirty-*; do printf \"clobbered\\n\" > \"$f\"; done'; exit 1",
        RunOptions::default(),
    )
    .expect("overwritten dirty non-UTF-8 file must be restored from backup");
    assert_eq!(outcome2.status, RunStatus::TaskFailed);
    assert_eq!(
        fs::read_to_string(&bad_path).unwrap(),
        "precious-user-bytes\n"
    );
    repo.assert_no_leftover_artifacts();

    // 3. Cancelled task overwrites dirty non-UTF-8 file -> rollback restores original user bytes.
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let bad_for_thread = bad_path.clone();
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![sh_cmd(
            "LC_ALL=C sh -c 'for f in dirty-*; do printf \"cancelled-clobber\\n\" > \"$f\"; done'; sleep 10",
        )],
    )]);
    let watcher = std::thread::spawn(move || {
        for _ in 0..200 {
            if fs::read_to_string(&bad_for_thread).ok().as_deref() == Some("cancelled-clobber\n") {
                trigger.cancel();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        trigger.cancel();
    });
    let outcome3 = staged_core::run(&repo.options(), &rules, &NoopEventSink, &cancel)
        .expect("cancelled run must restore dirty non-UTF-8 file");
    watcher.join().unwrap();
    assert_eq!(outcome3.status, RunStatus::Cancelled);
    assert_eq!(
        fs::read_to_string(&bad_path).unwrap(),
        "precious-user-bytes\n"
    );
    repo.assert_no_leftover_artifacts();

    // 4. Pre-existing deleted non-UTF-8 file recreated by a failing task is removed on rollback.
    fs::remove_file(&bad_path).unwrap();
    let outcome4 = run_on_a(
        &repo,
        "LC_ALL=C sh -c 'printf \"recreated\\n\" > \"$(printf \"dirty-\\377.txt\")\"'; exit 1",
        RunOptions::default(),
    )
    .expect("recreated deleted non-UTF-8 file must be removed cleanly on rollback");
    assert_eq!(outcome4.status, RunStatus::TaskFailed);
    assert!(!bad_path.exists());
    repo.assert_no_leftover_artifacts();

    // 5. Interrupted (leftover) run whose backup recorded `visible_raw` reports damaged non-UTF-8
    //    edits and preserves the backup ref on the next run.
    fs::write(&bad_path, "precious-crash-bytes\n").unwrap();
    let saved_run_dir: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let saved_copy = Arc::clone(&saved_run_dir);
    let git_dir_clone = repo.git_dir();
    let bad_clone = bad_path.clone();
    // Simulate a run that backed up `dirty-\xff.txt` then crashed after the file was overwritten
    // by copying the run_dir & pinning a backup ref while the backup is live.
    let sink = move |event: Event<'_>| {
        if let Event::BackupCreated { backup_ref, .. } = event {
            let id = backup_ref.strip_prefix("refs/staged-backup/").unwrap();
            let src_dir = git_dir_clone.join(format!("staged-run-{id}"));
            let cloned_id = format!("{id}dead");
            let dst_dir = git_dir_clone.join(format!("staged-run-{cloned_id}"));
            fs::create_dir_all(&dst_dir).unwrap();
            let commit = String::from_utf8_lossy(
                &Command::new("git")
                    .current_dir(git_dir_clone.parent().unwrap())
                    .args(["rev-parse", backup_ref])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .trim()
            .to_owned();
            let cloned_ref = format!("refs/staged-backup/{cloned_id}");
            assert!(
                Command::new("git")
                    .current_dir(git_dir_clone.parent().unwrap())
                    .args(["update-ref", "--no-deref", &cloned_ref, &commit])
                    .status()
                    .unwrap()
                    .success()
            );
            fs::copy(src_dir.join("backup.index"), dst_dir.join("backup.index")).unwrap();
            let state = fs::read_to_string(src_dir.join("state")).unwrap();
            fs::write(
                dst_dir.join("state"),
                state.replace(backup_ref, &cloned_ref),
            )
            .unwrap();
            *saved_copy.lock().unwrap() = Some(dst_dir);
            // Overwrite the dirty non-UTF-8 file after the snapshot was taken.
            let _ = &bad_clone;
        }
    };
    let noop_rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![sh_cmd("true")])]);
    let ok = staged_core::run(&repo.options(), &noop_rules, &sink, &CancelToken::new()).unwrap();
    assert_eq!(ok.status, RunStatus::Success);
    assert!(saved_run_dir.lock().unwrap().is_some());

    // Simulate damage left behind by the crashed run, then run staged again to trigger recovery.
    fs::write(&bad_path, "damaged-after-crash\n").unwrap();
    let found_interrupted: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let found_copy = Arc::clone(&found_interrupted);
    let rec_sink = move |event: Event<'_>| {
        if let Event::InterruptedRunFound { backup, .. } = event {
            found_copy.lock().unwrap().push(backup.files.clone());
        }
    };
    let _ = staged_core::run(&repo.options(), &noop_rules, &rec_sink, &CancelToken::new()).unwrap();
    let reported = found_interrupted.lock().unwrap();
    assert_eq!(reported.len(), 1, "expected interrupted run to be reported");
    assert!(
        reported[0].iter().any(|p| p.starts_with("dirty-")),
        "expected damaged non-UTF-8 file in InterruptedRunFound: {:?}",
        reported[0]
    );
    let refs = repo.git(&["for-each-ref", "refs/staged-backup"]);
    assert_eq!(refs.lines().count(), 1, "crashed backup ref must be kept");
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_overwrite_to_index_and_resolver_overwrite_fail_and_restore() {
    use staged_core::{
        BackupMode, ChangePolicy, CommandResolver, ResolveContext, ResolveError, ResolvedTask,
        TaskAction,
    };
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    struct ClobberingResolver {
        bad_path: std::path::PathBuf,
    }
    impl CommandResolver for ClobberingResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            fs::write(&self.bad_path, "base\n").unwrap();
            let files = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            Ok(vec![ResolvedTask::new(
                "*.ts",
                vec![vec![TaskAction::Command(sh_cmd("true"))]],
                files,
            )])
        }
    }

    let repo = TempRepo::new("non-utf8-check-and-resolver");
    let bad_name = OsStr::from_bytes(b"watch-\xff.txt");
    let bad_path = repo.dir.join(bad_name);
    fs::write(&bad_path, "base\n").unwrap();
    repo.write("a.ts", "base\n");
    repo.write("sibling.ts", "clean\n");
    repo.commit_all("init");

    fs::write(&bad_path, "user-edit\n").unwrap();
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);

    // 1. Under `--check` (both with backup and `--no-stash`), a task that overwrites the dirty
    //    non-UTF-8 file with its index content ("base\n") disappears from `git diff`, yet MUST
    //    still fail instead of reporting success. With backup enabled, user bytes are restored.
    let overwrite_to_index =
        "LC_ALL=C sh -c 'for f in watch-*; do printf \"base\\n\" > \"$f\"; done'";
    let err = run_on_a(
        &repo,
        overwrite_to_index,
        RunOptions::default().with_change_policy(ChangePolicy::FailOnAny),
    )
    .expect_err("task erasing dirty non-UTF-8 edit back to index content must fail");
    assert!(
        matches!(err, EngineError::Git(GitError::InvalidUtf8(_))),
        "expected InvalidUtf8, got: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(&bad_path).unwrap(),
        "user-edit\n",
        "rollback must restore dirty non-UTF-8 bytes after --check failure"
    );
    repo.assert_no_leftover_artifacts();

    let err_no_backup = run_on_a(
        &repo,
        overwrite_to_index,
        RunOptions::default()
            .with_change_policy(ChangePolicy::FailOnAny)
            .with_backup(BackupMode::None),
    )
    .expect_err("task erasing dirty non-UTF-8 edit under --check --no-stash must still fail");
    assert!(matches!(
        err_no_backup,
        EngineError::Git(GitError::InvalidUtf8(_))
    ));
    // Restore user-edit for part 2.
    fs::write(&bad_path, "user-edit\n").unwrap();

    // 2. Impure resolver overwriting the dirty non-UTF-8 file fails with `ChangedEdits`,
    //    restores the non-UTF-8 bytes, AND does not lose concurrent saves on sibling UTF-8 files.
    let sibling_path = repo.dir.join("sibling.ts");
    let sink = move |event: Event<'_>| {
        if matches!(event, Event::BackupCreated { .. }) {
            // Concurrent user save on a UTF-8 file right after backup and before `watch_resolver`.
            fs::write(&sibling_path, "concurrent-user-save\n").unwrap();
        }
    };
    let err_resolver = staged_core::run(
        &repo.options(),
        &ClobberingResolver {
            bad_path: bad_path.clone(),
        },
        &sink,
        &CancelToken::new(),
    )
    .expect_err("impure resolver overwriting dirty non-UTF-8 file must fail");
    assert!(
        matches!(
            err_resolver,
            EngineError::Resolve(ResolveError::ChangedEdits(_))
        ),
        "expected ResolveError::ChangedEdits, got: {err_resolver:?}"
    );
    assert_eq!(
        fs::read_to_string(&bad_path).unwrap(),
        "user-edit\n",
        "dirty non-UTF-8 edit clobbered by resolver must be restored"
    );
    assert_eq!(
        repo.read("sibling.ts"),
        "concurrent-user-save\n",
        "concurrent save on sibling UTF-8 file must not be lost when dirty non-UTF-8 file exists"
    );
    repo.assert_no_leftover_artifacts();
}

#[cfg(target_os = "linux")]
#[test]
fn concurrent_saves_to_raw_and_utf8_files_survive_no_op_resolver_and_rollback() {
    use staged_core::{CommandResolver, ResolveContext, ResolveError, ResolvedTask, TaskAction};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    struct NoOpImpureResolver {
        script: &'static str,
    }
    impl CommandResolver for NoOpImpureResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let files = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            Ok(vec![ResolvedTask::new(
                "*.ts",
                vec![vec![TaskAction::Command(sh_cmd(self.script))]],
                files,
            )])
        }
    }

    let dirty_name = OsStr::from_bytes(b"raw-dirty-\xff.txt");
    let gone_name = OsStr::from_bytes(b"raw-gone-\xff.txt");

    // Part A: Saving dirty raw file, recreating deleted raw file, AND saving sibling UTF-8 file
    // in `BackupCreated` with a no-op impure resolver must succeed and keep all 3 saves.
    let repo = TempRepo::new("raw-utf8-pre-resolve-saves");
    let dirty_path = repo.dir.join(dirty_name);
    let gone_path = repo.dir.join(gone_name);
    fs::write(&dirty_path, "base\n").unwrap();
    fs::write(&gone_path, "base-gone\n").unwrap();
    repo.write("a.ts", "base\n");
    repo.write("sibling.ts", "clean\n");
    repo.commit_all("init");

    fs::write(&dirty_path, "v1-dirty\n").unwrap();
    fs::remove_file(&gone_path).unwrap();
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);

    let d_cb = dirty_path.clone();
    let g_cb = gone_path.clone();
    let s_cb = repo.dir.join("sibling.ts");
    let save_sink = move |event: Event<'_>| {
        if matches!(event, Event::BackupCreated { .. }) {
            fs::write(&d_cb, "v2-saved-after-backup\n").unwrap();
            fs::write(&g_cb, "recreated-after-backup\n").unwrap();
            fs::write(&s_cb, "sibling-saved-after-backup\n").unwrap();
        }
    };
    let ok = staged_core::run(
        &repo.options(),
        &NoOpImpureResolver { script: "true" },
        &save_sink,
        &CancelToken::new(),
    )
    .expect("concurrent saves during BackupCreated must not fail no-op impure resolver");
    assert_eq!(ok.status, RunStatus::Success);
    assert_eq!(
        fs::read_to_string(&dirty_path).unwrap(),
        "v2-saved-after-backup\n"
    );
    assert_eq!(
        fs::read_to_string(&gone_path).unwrap(),
        "recreated-after-backup\n"
    );
    assert_eq!(repo.read("sibling.ts"), "sibling-saved-after-backup\n");
    repo.assert_no_leftover_artifacts();

    // Part B: Same concurrent saves followed by a failing task that clobbers all 3 files ->
    // rollback must preserve all 3 v2 saves (never rolling back to v1 or deleting recreated raw).
    fs::write(&dirty_path, "v1-dirty\n").unwrap();
    fs::remove_file(&gone_path).unwrap();
    repo.write("sibling.ts", "clean\n");
    let d_cb2 = dirty_path.clone();
    let g_cb2 = gone_path.clone();
    let s_cb2 = repo.dir.join("sibling.ts");
    let save_sink2 = move |event: Event<'_>| {
        if matches!(event, Event::BackupCreated { .. }) {
            fs::write(&d_cb2, "v2-keep-on-rollback\n").unwrap();
            fs::write(&g_cb2, "recreated-keep-on-rollback\n").unwrap();
            fs::write(&s_cb2, "sibling-keep-on-rollback\n").unwrap();
        }
    };
    let fail = staged_core::run(
        &repo.options(),
        &NoOpImpureResolver {
            script: "LC_ALL=C sh -c 'for f in raw-*; do printf \"clobber\\n\" > \"$f\"; done; printf \"clobber\\n\" > sibling.ts'; exit 1",
        },
        &save_sink2,
        &CancelToken::new(),
    )
    .expect("rollback with concurrent raw + UTF-8 saves must succeed cleanly");
    assert_eq!(fail.status, RunStatus::TaskFailed);
    assert_eq!(
        fs::read_to_string(&dirty_path).unwrap(),
        "v2-keep-on-rollback\n"
    );
    assert_eq!(
        fs::read_to_string(&gone_path).unwrap(),
        "recreated-keep-on-rollback\n"
    );
    assert_eq!(repo.read("sibling.ts"), "sibling-keep-on-rollback\n");
    repo.assert_no_leftover_artifacts();
}

#[cfg(target_os = "linux")]
#[test]
fn dirty_non_utf8_with_lossy_and_broken_filter_keeps_exact_user_bytes_on_rollback() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    let repo = TempRepo::new("non-utf8-lossy-filter");
    let gate = repo.dir.join(".break-filter");
    let clean_sh = repo.dir.join("clean.sh");
    let smudge_sh = repo.dir.join("smudge.sh");
    fs::write(
        &clean_sh,
        format!(
            "#!/bin/sh\nif [ -f '{}' ]; then exit 1; fi\ngrep -v '^OUTPUT:' || true\n",
            gate.display()
        ),
    )
    .unwrap();
    fs::write(
        &smudge_sh,
        format!(
            "#!/bin/sh\nif [ -f '{}' ]; then exit 1; fi\ncat\n",
            gate.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&clean_sh, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&smudge_sh, fs::Permissions::from_mode(0o755)).unwrap();
    repo.git(&[
        "config",
        "filter.nb.clean",
        &format!("sh '{}'", clean_sh.display()),
    ]);
    repo.git(&[
        "config",
        "filter.nb.smudge",
        &format!("sh '{}'", smudge_sh.display()),
    ]);
    repo.git(&["config", "filter.nb.required", "true"]);

    repo.write(".gitattributes", "*.nb filter=nb\n");
    let nb_name = OsStr::from_bytes(b"note-\xff.nb");
    let nb_path = repo.dir.join(nb_name);
    fs::write(&nb_path, "cell1\n").unwrap();
    repo.write("a.ts", "base\n");
    repo.commit_all("init");

    // On-disk file has both code and notebook output that the clean filter strips.
    let precious = "cell1\ncell2\nOUTPUT: precious-only-on-disk\n";
    fs::write(&nb_path, precious).unwrap();
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);

    // Part A: Failing task touches `note-\xff.nb` mtime (without modifying bytes) and breaks
    // required clean + smudge filters. Rollback must leave the exact on-disk bytes untouched.
    let touch_script = format!(
        "LC_ALL=C sh -c 'for f in note-*; do touch \"$f\"; done; touch \"{}\"' ; exit 1",
        gate.display()
    );
    let outcome_a = run_on_a(&repo, &touch_script, RunOptions::default())
        .expect("touched unchanged raw file with broken filter must not fail rollback");
    assert_eq!(outcome_a.status, RunStatus::TaskFailed);
    assert_eq!(fs::read_to_string(&nb_path).unwrap(), precious);
    let _ = fs::remove_file(&gate);
    repo.assert_no_leftover_artifacts();

    // Part B: Failing task OVERWRITES `note-\xff.nb` AND breaks required clean + smudge filters.
    // Rollback must restore exact on-disk bytes (including stripped OUTPUT) from the raw copy.
    let clobber_script = format!(
        "LC_ALL=C sh -c 'for f in note-*; do printf \"clobbered\\n\" > \"$f\"; done; touch \"{}\"' ; exit 1",
        gate.display()
    );
    let outcome_b = run_on_a(&repo, &clobber_script, RunOptions::default())
        .expect("overwritten raw file with broken filter must restore from raw copy");
    assert_eq!(outcome_b.status, RunStatus::TaskFailed);
    assert_eq!(fs::read_to_string(&nb_path).unwrap(), precious);
    let _ = fs::remove_file(&gate);
    repo.assert_no_leftover_artifacts();
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_file_symlink_type_swap_with_matching_bytes_fails_check_and_restores() {
    use staged_core::ChangePolicy;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let repo = TempRepo::new("non-utf8-type-swap");
    let swap_name = OsStr::from_bytes(b"swap-\xff.txt");
    let swap_path = repo.dir.join(swap_name);
    fs::write(&swap_path, "base\n").unwrap();
    repo.write("a.ts", "base\n");
    repo.commit_all("init");

    // Direction 1: Dirty regular file containing "target" replaced by symlink -> "target".
    fs::write(&swap_path, "target").unwrap();
    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    let to_symlink = "LC_ALL=C sh -c 'for f in swap-*; do rm \"$f\"; ln -s target \"$f\"; done'";
    let err1 = run_on_a(
        &repo,
        to_symlink,
        RunOptions::default().with_change_policy(ChangePolicy::FailOnAny),
    )
    .expect_err("file->symlink swap with identical bytes must fail --check");
    assert!(matches!(err1, EngineError::Git(GitError::InvalidUtf8(_))));
    let meta1 = fs::symlink_metadata(&swap_path).unwrap();
    assert!(meta1.file_type().is_file(), "must restore regular file");
    assert_eq!(fs::read_to_string(&swap_path).unwrap(), "target");
    repo.assert_no_leftover_artifacts();

    // Direction 2: Dirty symlink -> "target" replaced by regular file containing "target".
    fs::remove_file(&swap_path).unwrap();
    symlink("target", &swap_path).unwrap();
    let to_file =
        "LC_ALL=C sh -c 'for f in swap-*; do rm \"$f\"; printf \"target\" > \"$f\"; done'";
    let err2 = run_on_a(
        &repo,
        to_file,
        RunOptions::default().with_change_policy(ChangePolicy::FailOnAny),
    )
    .expect_err("symlink->file swap with identical bytes must fail --check");
    assert!(matches!(err2, EngineError::Git(GitError::InvalidUtf8(_))));
    let meta2 = fs::symlink_metadata(&swap_path).unwrap();
    assert!(meta2.file_type().is_symlink(), "must restore symlink");
    assert_eq!(fs::read_link(&swap_path).unwrap().to_str(), Some("target"));
    repo.assert_no_leftover_artifacts();
}

#[cfg(target_os = "linux")]
#[test]
fn rollback_restores_utf8_and_forced_ignored_non_utf8_intent_to_add_entries_and_initial_commit() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    // 1. Initial commit (no HEAD) with staged UTF-8 file + unrelated non-UTF-8 intent-to-add.
    let init_repo = TempRepo::new("initial-commit-raw-ita");
    let init_raw = init_repo.dir.join(OsStr::from_bytes(b"init-ita-\xff.txt"));
    fs::write(&init_raw, "draft\n").unwrap();
    init_repo.write("a.ts", "hello\n");
    init_repo.git(&["add", "a.ts"]);
    assert!(
        Command::new("git")
            .current_dir(&init_repo.dir)
            .arg("add")
            .arg("-N")
            .arg(OsStr::from_bytes(b"init-ita-\xff.txt"))
            .status()
            .unwrap()
            .success()
    );
    let ok = run_on_a(&init_repo, "true", RunOptions::default())
        .expect("initial commit with unrelated raw ITA entry must succeed");
    assert_eq!(ok.status, RunStatus::Success);
    init_repo.assert_no_leftover_artifacts();

    // 2. Rollback restores both a regular UTF-8 ITA entry and a forced gitignored raw ITA entry.
    let repo = TempRepo::new("rollback-forced-raw-ita");
    repo.write(".gitignore", "ign-*\n");
    repo.write("a.ts", "base\n");
    repo.commit_all("init");

    repo.write("a.ts", "staged\n");
    repo.git(&["add", "a.ts"]);
    repo.write("normal-ita.txt", "utf8-ita\n");
    repo.git(&["add", "-N", "normal-ita.txt"]);
    let raw_ign = OsStr::from_bytes(b"ign-\xff.txt");
    fs::write(repo.dir.join(raw_ign), "ignored-raw-ita\n").unwrap();
    assert!(
        Command::new("git")
            .current_dir(&repo.dir)
            .arg("add")
            .arg("-f")
            .arg("-N")
            .arg(raw_ign)
            .status()
            .unwrap()
            .success()
    );

    let failed = run_on_a(&repo, "echo broken > a.ts; exit 1", RunOptions::default())
        .expect("rollback with forced ignored raw ITA entry must succeed");
    assert_eq!(failed.status, RunStatus::TaskFailed);
    let raw_status = Command::new("git")
        .current_dir(&repo.dir)
        .args(["status", "--porcelain=v1", "-z"])
        .output()
        .unwrap()
        .stdout;
    let entries: Vec<&[u8]> = raw_status
        .split(|&b| b == 0)
        .filter(|e| !e.is_empty())
        .collect();
    assert!(
        entries.contains(&b" A normal-ita.txt".as_slice()),
        "normal ITA entry missing after rollback: {entries:?}"
    );
    assert!(
        entries.contains(&b" A ign-\xff.txt".as_slice()),
        "forced ignored raw ITA entry missing after rollback: {entries:?}"
    );
    repo.assert_no_leftover_artifacts();
}

#[test]
fn sha256_repository_full_lifecycle_backup_merge_rollback_and_cache() {
    let repo = TempRepo::new_sha256("sha256-lifecycle");
    assert_eq!(
        repo.git(&["rev-parse", "--show-object-format"]).trim(),
        "sha256"
    );

    // 1. Initial commit (unborn HEAD): task formats staged file and stages the result.
    repo.write("app.txt", "raw\n");
    repo.git(&["add", "app.txt"]);
    let fmt_resolver = staged_core::resolver_fn(|ctx| {
        let files: Vec<String> = ctx
            .matching_files(&FilePatterns::glob("*.txt"))?
            .into_iter()
            .map(|f| f.repo_path.clone())
            .collect();
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let cb = TaskAction::callback(
            "fmt",
            Arc::new(|paths: &[String], _cancel: &CancelToken| {
                for p in paths {
                    let s = fs::read_to_string(p).unwrap();
                    fs::write(p, s.replace("raw", "FORMATTED")).unwrap();
                }
                CallbackResult::ok("")
            }),
        );
        Ok(vec![ResolvedTask::with_access(
            "fmt",
            vec![vec![cb]],
            files,
            Access::Writes,
        )])
    });
    let init_outcome = staged_core::run(
        &repo.options(),
        &fmt_resolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(init_outcome.status, RunStatus::Success, "{init_outcome:?}");
    assert_eq!(repo.git_index_content("app.txt"), "FORMATTED\n");
    repo.assert_no_leftover_artifacts();
    repo.git(&["commit", "-m", "initial sha256"]);
    assert_eq!(repo.git(&["rev-parse", "HEAD"]).trim().len(), 64);

    // 2. Partial staging 3-way clean merge.
    repo.write("app.txt", "line1\nline2\nline3\nline4\nline5\n");
    repo.git(&["add", "app.txt"]);
    repo.git(&["commit", "-m", "five lines"]);

    repo.write("app.txt", "raw\nline2\nline3\nline4\nline5\n");
    repo.git(&["add", "app.txt"]);
    repo.write("app.txt", "raw\nline2\nline3\nline4\nUNSTAGED\n");

    let merge_outcome = staged_core::run(
        &repo.options(),
        &fmt_resolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(
        merge_outcome.status,
        RunStatus::Success,
        "{merge_outcome:?}"
    );
    assert_eq!(
        repo.git_index_content("app.txt"),
        "FORMATTED\nline2\nline3\nline4\nline5\n"
    );
    assert_eq!(
        repo.read("app.txt"),
        "FORMATTED\nline2\nline3\nline4\nUNSTAGED\n"
    );
    repo.assert_no_leftover_artifacts();

    // 3. Task failure rollback preserves both index and unstaged edits.
    let fail_resolver = staged_core::resolver_fn(|ctx| {
        let files: Vec<String> = ctx
            .matching_files(&FilePatterns::glob("*.txt"))?
            .into_iter()
            .map(|f| f.repo_path.clone())
            .collect();
        let cb = TaskAction::callback(
            "mutate-and-fail",
            Arc::new(|paths: &[String], _cancel: &CancelToken| {
                for p in paths {
                    fs::write(p, "CORRUPTED\n").unwrap();
                }
                CallbackResult::failed("boom")
            }),
        );
        Ok(vec![ResolvedTask::with_access(
            "fail",
            vec![vec![cb]],
            files,
            Access::Writes,
        )])
    });
    let fail_outcome = staged_core::run(
        &repo.options(),
        &fail_resolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(fail_outcome.status, RunStatus::TaskFailed);
    assert_eq!(
        repo.git_index_content("app.txt"),
        "FORMATTED\nline2\nline3\nline4\nline5\n"
    );
    assert_eq!(
        repo.read("app.txt"),
        "FORMATTED\nline2\nline3\nline4\nUNSTAGED\n"
    );
    repo.assert_no_leftover_artifacts();

    // 4. Merge conflict writes recovery patch and rolls back cleanly.
    repo.write("app.txt", "raw\nline2\nline3\nline4\nline5\n");
    repo.git(&["add", "app.txt"]);
    repo.write("app.txt", "USER_CONFLICT\nline2\nline3\nline4\nline5\n");
    let conflict_outcome = staged_core::run(
        &repo.options(),
        &fmt_resolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(conflict_outcome.status, RunStatus::MergeConflict);
    let recovery = conflict_outcome
        .recovery
        .expect("expected conflict recovery");
    assert!(recovery.restored);
    assert!(recovery.patch_path.as_deref().is_some_and(Path::is_file));
    assert_eq!(
        repo.git_index_content("app.txt"),
        "raw\nline2\nline3\nline4\nline5\n"
    );
    assert_eq!(
        repo.read("app.txt"),
        "USER_CONFLICT\nline2\nline3\nline4\nline5\n"
    );

    // 5. CacheMode::Inputs and CacheMode::All work with 32-byte SHA-256 index checksums.
    repo.write("app.txt", "clean\n");
    repo.git(&["add", "app.txt"]);
    let check_rule = StaticRule::named(
        "check",
        FilePatterns::glob("*.txt"),
        vec![vec![
            CommandSpec::new("git", vec!["--version".to_owned()]).with_append_files(false),
        ]],
        Access::Reads,
        vec!["*.txt".to_owned()],
    );
    let check_rules = StaticRules::new(vec![check_rule]);
    let first = staged_core::run(
        &repo.options().with_cache(staged_core::CacheMode::All),
        &check_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(first.status, RunStatus::Success);
    assert!(!first.task_results[0].cached);

    let second = staged_core::run(
        &repo.options().with_cache(staged_core::CacheMode::All),
        &check_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(second.status, RunStatus::Success);
    assert!(
        second.task_results[0].cached,
        "second run in SHA-256 repo should hit cache"
    );

    repo.write("app.txt", "changed\n");
    repo.git(&["add", "app.txt"]);
    let third = staged_core::run(
        &repo.options().with_cache(staged_core::CacheMode::Inputs),
        &check_rules,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(third.status, RunStatus::Success);
    assert!(
        !third.task_results[0].cached,
        "content change in SHA-256 repo must invalidate cache"
    );
}

#[test]
fn case_only_rename_preserves_staging_and_rollback() {
    let repo = TempRepo::new("case-only-rename");
    repo.write("foo.txt", "raw\n");
    repo.write("bar.txt", "original\n");
    repo.git(&["add", "foo.txt", "bar.txt"]);
    repo.git(&["commit", "-m", "init"]);

    // Two-step rename works identically on case-sensitive (Linux) and case-insensitive (macOS/Windows) filesystems.
    repo.git(&["mv", "foo.txt", "foo.tmp"]);
    repo.git(&["mv", "foo.tmp", "Foo.txt"]);

    let fmt_resolver = staged_core::resolver_fn(|ctx| {
        let files: Vec<String> = ctx
            .matching_files(&FilePatterns::glob("*.txt"))?
            .into_iter()
            .map(|f| f.repo_path.clone())
            .collect();
        let cb = TaskAction::callback(
            "fmt",
            Arc::new(|paths: &[String], _cancel: &CancelToken| {
                for p in paths {
                    let s = fs::read_to_string(p).unwrap();
                    fs::write(p, s.replace("raw", "FORMATTED")).unwrap();
                }
                CallbackResult::ok("")
            }),
        );
        Ok(vec![ResolvedTask::with_access(
            "fmt",
            vec![vec![cb]],
            files,
            Access::Writes,
        )])
    });
    let ok_outcome = staged_core::run(
        &repo.options(),
        &fmt_resolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(ok_outcome.status, RunStatus::Success, "{ok_outcome:?}");
    let ls_out = repo.git(&["ls-files"]);
    let listed: Vec<&str> = ls_out.lines().collect();
    assert!(
        listed.contains(&"Foo.txt") && !listed.contains(&"foo.txt"),
        "expected Foo.txt in index after case-only rename, got {listed:?}"
    );
    assert_eq!(repo.git_index_content("Foo.txt"), "FORMATTED\n");
    assert_eq!(repo.read("Foo.txt"), "FORMATTED\n");
    repo.assert_no_leftover_artifacts();
    repo.git(&["commit", "-m", "rename foo"]);

    // Failure rollback must preserve a staged case-only rename in both index and worktree.
    repo.git(&["mv", "bar.txt", "bar.tmp"]);
    repo.git(&["mv", "bar.tmp", "Bar.txt"]);
    let fail_resolver = staged_core::resolver_fn(|ctx| {
        let files: Vec<String> = ctx
            .matching_files(&FilePatterns::glob("*.txt"))?
            .into_iter()
            .map(|f| f.repo_path.clone())
            .collect();
        let cb = TaskAction::callback(
            "fail",
            Arc::new(|paths: &[String], _cancel: &CancelToken| {
                for p in paths {
                    fs::write(p, "DIRTY\n").unwrap();
                }
                CallbackResult::failed("fail")
            }),
        );
        Ok(vec![ResolvedTask::with_access(
            "fail",
            vec![vec![cb]],
            files,
            Access::Writes,
        )])
    });
    let fail_outcome = staged_core::run(
        &repo.options(),
        &fail_resolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(fail_outcome.status, RunStatus::TaskFailed);
    let ls_after_out = repo.git(&["ls-files"]);
    let listed_after: Vec<&str> = ls_after_out.lines().collect();
    assert!(
        listed_after.contains(&"Bar.txt") && !listed_after.contains(&"bar.txt"),
        "rollback must preserve staged case-only rename Bar.txt, got {listed_after:?}"
    );
    assert_eq!(repo.git_index_content("Bar.txt"), "original\n");
    assert_eq!(repo.read("Bar.txt"), "original\n");
    repo.assert_no_leftover_artifacts();
}
