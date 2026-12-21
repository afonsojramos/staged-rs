use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

use staged_core::git::inspect::RepoLock;
use staged_core::{
    CallbackResult, CancelToken, CommandResolver, CommandSpec, EngineError, GitError,
    NoopEventSink, ResolveContext, ResolveError, ResolvedTask, RunOptions, RunStatus, StaticRule,
    StaticRules, TaskAction, TaskCallback,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    dir: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Self {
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
            if let Some(stripped) = s.strip_prefix(r"\\?\") {
                PathBuf::from(stripped)
            } else {
                c
            }
        };

        let repo = Self { dir };
        repo.git(&["init", "-b", "main"]);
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
        RunOptions {
            cwd: self.dir.clone(),
            ..RunOptions::default()
        }
    }

    fn assert_no_leftover_artifacts(&self) {
        let git_dir = self.git_dir();
        // The lock file persists by design; what matters is that nothing still holds it.
        drop(RepoLock::acquire(&git_dir).expect("run lock released after run"));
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
    fn run(&self, files: &[String]) -> CallbackResult {
        for f in files {
            let bytes = fs::read(f).expect("read file");
            let text = String::from_utf8(bytes).expect("utf8");
            fs::write(f, text.replace(self.from, self.to)).expect("write file");
        }
        CallbackResult {
            success: true,
            output: String::new(),
        }
    }
}

struct CallbackResolver {
    pattern: &'static str,
    callback: Arc<dyn TaskCallback>,
}

impl CommandResolver for CallbackResolver {
    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let matched = ctx.matching_files(self.pattern)?;
        if matched.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![ResolvedTask {
            label: self.pattern.to_owned(),
            steps: vec![vec![TaskAction::Callback {
                title: "replace".to_owned(),
                callback: Arc::clone(&self.callback),
                cwd: None,
            }]],
            files: matched.into_iter().map(|f| f.repo_path.clone()).collect(),
        }])
    }
}

fn sh_cmd(script: &str) -> CommandSpec {
    CommandSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()],
        append_files: true,
        cwd: None,
        title: script.to_owned(),
    }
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
    let patch_path = recovery.patch_path.expect("patch path");
    assert!(
        patch_path.exists(),
        "recovery patch was deleted before reporting: {}",
        patch_path.display()
    );
    let patch_text = fs::read_to_string(&patch_path).expect("read recovery patch");
    assert!(patch_text.contains("unstaged_change"));

    // Rollback restored everything, so only the patch remains; the backup is gone.
    assert!(recovery.restored);
    assert_eq!(recovery.backup_ref, None);
    assert_eq!(recovery.backup_dir, None);
    assert_eq!(patch_path, repo.git_dir().join("staged-unstaged.patch"));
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
// 6. Overlapping vs. disjoint globs
// ---------------------------------------------------------------------------
#[test]
fn overlapping_globs_serialize_and_disjoint_run_concurrently() {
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
        StaticRule::new("*.ts", vec![sh_cmd(&task0_script)]),
        StaticRule::new("*.ts", vec![sh_cmd(&task1_script)]),
        StaticRule::new("*.css", vec![sh_cmd(&task2_script)]),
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

    let opts = RunOptions {
        cwd: wt_path.clone(),
        ..RunOptions::default()
    };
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
    let mut foc = repo.options();
    foc.fail_on_changes = true;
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
    let mut hide_all = repo.options();
    hide_all.hide_unstaged = true;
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
    let mut allow_empty_opts = repo.options();
    allow_empty_opts.allow_empty = true;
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
    let mut no_stash = repo.options();
    no_stash.stash = false;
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
        for file in ctx.staged_files {
            // Unstaged hunks MUST already be hidden before impure resolvers execute!
            let on_disk = fs::read_to_string(&file.abs_path)
                .map_err(|e| ResolveError::Custom(e.to_string()))?;
            if on_disk.contains("unstaged") {
                return Err(ResolveError::Custom(
                    "impure resolver saw unhidden unstaged changes!".into(),
                ));
            }
            if ctx.matcher.is_match("!(*.md)", &file.cwd_rel_path).unwrap() {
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
        let _live_lock = RepoLock::acquire(&repo.git_dir()).unwrap();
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
    let mut opts = repo.options();
    opts.revert = false;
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
    let mut ns_opts = ns_repo.options();
    ns_opts.stash = false;
    ns_opts.fail_on_changes = true;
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
    let mut diff_opts = repo.options();
    diff_opts.diff = Some("HEAD~1..HEAD".to_owned());
    diff_opts.relative = true;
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
    let mut no_hide = repo.options();
    no_hide.hide_partially_staged = false;
    no_hide.fail_on_changes = true;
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
    let mut no_revert = repo.options();
    no_revert.revert = false;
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
