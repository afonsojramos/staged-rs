//! Live Windows-only integration tests:
//! - npm-style `.cmd` shim resolution in `node_modules/.bin` beside an extensionless POSIX shell
//!   script, with spaces and real `&` characters in filenames
//! - Windows Job Object grandchild process-tree cancellation and rollback (measuring time from
//!   cancellation and waiting on a pre-opened process handle)
//! - Windows `MAX_PATH` (> 240 chars) flat fallback during batched multi-file partial merges, plus
//!   a short-path multi-file merge check
#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use staged_core::{
    CallbackResult, CancelToken, CommandResolver, CommandSpec, FilePatterns, NoopEventSink,
    ResolveContext, ResolveError, ResolvedTask, RunOptions, RunStatus, StaticRule, StaticRules,
    TaskAction, TaskCallback,
};

static WIN_COUNTER: AtomicU64 = AtomicU64::new(0);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit_handle: i32, pid: u32) -> isize;
    fn GetExitCodeProcess(process: isize, exit_code: *mut u32) -> i32;
    fn WaitForSingleObject(handle: isize, milliseconds: u32) -> u32;
    fn GetLastError() -> u32;
    fn CloseHandle(handle: isize) -> i32;
}

const SYNCHRONIZE: u32 = 0x0010_0000;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const STILL_ACTIVE: u32 = 259;
const WAIT_OBJECT_0: u32 = 0;

struct WinProcessHandle(isize);

impl WinProcessHandle {
    fn open_alive(pid: u32) -> Self {
        unsafe {
            let handle = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            assert!(
                handle != 0,
                "OpenProcess({pid}) failed with Win32 error {}",
                GetLastError()
            );
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &raw mut exit_code);
            assert!(
                ok != 0,
                "GetExitCodeProcess({pid}) failed with Win32 error {}",
                GetLastError()
            );
            assert_eq!(
                exit_code, STILL_ACTIVE,
                "grandchild pid {pid} exited before cancellation (exit_code={exit_code})"
            );
            Self(handle)
        }
    }

    fn wait_exit(&self, timeout_ms: u32) {
        unsafe {
            let res = WaitForSingleObject(self.0, timeout_ms);
            assert_eq!(
                res,
                WAIT_OBJECT_0,
                "WaitForSingleObject returned 0x{res:08x} (last_error={}) — grandchild survived termination",
                GetLastError()
            );
        }
    }
}

impl Drop for WinProcessHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

struct WinRepo {
    dir: PathBuf,
}

impl WinRepo {
    fn new(label: &str) -> Self {
        let id = WIN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let raw =
            std::env::temp_dir().join(format!("staged-win-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&raw);
        fs::create_dir_all(&raw).unwrap();
        let canonical = fs::canonicalize(&raw).unwrap_or(raw);
        let dir = strip_windows_verbatim_prefix(&canonical);
        let repo = Self { dir };
        repo.git(&["init", "-b", "main"]);
        repo.git(&["config", "user.name", "Win Test"]);
        repo.git(&["config", "user.email", "win@example.com"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.dir.join(rel)).unwrap()
    }

    fn index(&self, rel: &str) -> String {
        self.git(&["show", &format!(":{rel}")])
    }

    fn options(&self) -> RunOptions {
        RunOptions::new(&self.dir)
    }
}

impl Drop for WinRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn windows_cmd_shim_in_node_modules_bin_formats_spaced_and_special_files() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let repo = WinRepo::new("cmd-shim");
    let args_log = repo.path().join("node_modules/.bin/received-args.json");
    // Mirror real npm layout: an extensionless POSIX shell script alongside the `.cmd` shim.
    // The Windows resolver must pick `my-fmt.cmd`, never the POSIX script.
    repo.write(
        "node_modules/.bin/my-fmt",
        "#!/bin/sh\necho 'POSIX shim should never be invoked on Windows' >&2\nexit 1\n",
    );
    repo.write(
        "node_modules/.bin/my-fmt.mjs",
        &format!(
            "import fs from 'node:fs';\n\
             const args = process.argv.slice(2);\n\
             fs.writeFileSync({:?}, JSON.stringify(args));\n\
             for (const f of args) {{\n\
               const s = fs.readFileSync(f, 'utf8');\n\
               fs.writeFileSync(f, s.replace('raw', 'FORMATTED'));\n\
             }}\n",
            args_log.to_string_lossy()
        ),
    );
    repo.write(
        "node_modules/.bin/my-fmt.cmd",
        "@ECHO OFF\r\nnode \"%~dp0\\my-fmt.mjs\" %*\r\n",
    );
    repo.write(".gitignore", "node_modules/\n");
    repo.write("src/my file.ts", "base\n");
    repo.write("src/a&b (1).ts", "base\n");
    repo.git(&["add", ".gitignore", "src/my file.ts", "src/a&b (1).ts"]);
    repo.git(&["commit", "-m", "init"]);

    repo.write("src/my file.ts", "raw\n");
    repo.write("src/a&b (1).ts", "raw\n");
    repo.git(&["add", "src/my file.ts", "src/a&b (1).ts"]);

    let rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![CommandSpec::new("my-fmt", vec![])],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success, "{outcome:?}");
    assert_eq!(repo.index("src/my file.ts"), "FORMATTED\n");
    assert_eq!(repo.index("src/a&b (1).ts"), "FORMATTED\n");

    let received = fs::read_to_string(&args_log).expect("args log written by my-fmt.mjs");
    assert!(
        received.contains("a&b (1).ts"),
        "expected literal `a&b (1).ts` in received args: {received}"
    );
    assert!(
        received.contains("my file.ts"),
        "expected literal `my file.ts` in received args: {received}"
    );
}

#[test]
fn windows_job_object_kills_immediate_grandchild_and_rolls_back() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let repo = WinRepo::new("job-cancel");
    repo.write("app.ts", "base\n");
    repo.git(&["add", "app.ts"]);
    repo.git(&["commit", "-m", "init"]);

    repo.write("app.ts", "staged\n");
    repo.git(&["add", "app.ts"]);
    repo.write("app.ts", "staged\nunstaged\n");

    let parent_script = repo.path().join("parent.mjs");
    let grandchild_script = repo.path().join("grandchild.mjs");
    let pid_file =
        std::env::temp_dir().join(format!("staged-win-grandchild-{}.pid", std::process::id()));
    let _ = fs::remove_file(&pid_file);

    // Grandchild inherits parent's stdio pipes, mutates `app.ts`, atomically publishes its PID,
    // and sleeps for 30s. If the Job Object failed to kill it, reading stdout/stderr would block
    // for 30s instead of returning immediately on cancel.
    fs::write(
        &grandchild_script,
        "import fs from 'node:fs';\n\
         fs.writeFileSync('app.ts', 'dirty-by-task\\n');\n\
         const dst = process.argv[2];\n\
         const tmp = dst + '.tmp';\n\
         fs.writeFileSync(tmp, String(process.pid));\n\
         fs.renameSync(tmp, dst);\n\
         setTimeout(() => {}, 30000);\n",
    )
    .unwrap();

    // Parent immediately spawns grandchild on line 1 (exercising CREATE_SUSPENDED + job
    // assignment before the parent executes any instruction).
    fs::write(
        &parent_script,
        "import { spawn } from 'node:child_process';\n\
         const child = spawn(process.execPath, [process.argv[2], process.argv[3]], { stdio: 'inherit' });\n\
         child.on('exit', (code) => process.exit(code ?? 0));\n",
    )
    .unwrap();

    let mut cmd = CommandSpec::new(
        "node",
        vec![
            parent_script.to_string_lossy().into_owned(),
            grandchild_script.to_string_lossy().into_owned(),
            pid_file.to_string_lossy().into_owned(),
        ],
    );
    cmd.append_files = false;
    let rules = StaticRules::new(vec![StaticRule::new("*.ts", vec![cmd])]);

    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    let pid_watch = pid_file.clone();
    let watcher = thread::spawn(move || -> (WinProcessHandle, Instant) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(text) = fs::read_to_string(&pid_watch)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                // Open the grandchild handle while it is confirmed STILL_ACTIVE, THEN cancel.
                let handle = WinProcessHandle::open_alive(pid);
                let cancelled_at = Instant::now();
                cancel_trigger.cancel();
                return (handle, cancelled_at);
            }
            thread::sleep(Duration::from_millis(20));
        }
        cancel_trigger.cancel();
        panic!("grandchild did not publish its PID within 10s");
    });

    let outcome = staged_core::run(&repo.options(), &rules, &NoopEventSink, &cancel).unwrap();
    let (grandchild_handle, cancelled_at) = watcher.join().expect("watcher thread");
    let cancel_elapsed = cancelled_at.elapsed();

    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert!(
        cancel_elapsed < Duration::from_secs(10),
        "cancellation took {cancel_elapsed:?} — grandchild likely ran to natural 30s exit"
    );
    grandchild_handle.wait_exit(3_000);
    assert_eq!(repo.index("app.ts"), "staged\n");
    assert_eq!(repo.read("app.ts"), "staged\nunstaged\n");
    let _ = fs::remove_file(&pid_file);
}

#[test]
fn windows_batched_partial_merge_handles_short_and_overlong_prefixed_paths() {
    struct ReplaceCallback;
    impl TaskCallback for ReplaceCallback {
        fn run(&self, files: &[String], _cancel: &CancelToken) -> CallbackResult {
            for f in files {
                let text = fs::read_to_string(f).expect("read file");
                fs::write(f, text.replace("STAGED", "FORMATTED")).expect("write file");
            }
            CallbackResult::ok("")
        }
    }
    struct DeepResolver;
    impl CommandResolver for DeepResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let matched = ctx.matching_files(&FilePatterns::glob("*.ts"))?;
            let steps = vec![vec![TaskAction::callback(
                "deep-fmt",
                Arc::new(ReplaceCallback),
            )]];
            let files = matched.into_iter().map(|f| f.repo_path.clone()).collect();
            Ok(vec![ResolvedTask::new("*.ts", steps, files)])
        }
    }

    // Part A: Dynamically size relative paths from the actual temporary root so live paths fit
    // safely below MAX_PATH (< 242 chars) while `<git_dir>/staged-run-<id>/merge/b/<repo_path>`
    // exceeds both the 240-char guard and Windows' 260-char MAX_PATH.
    let repo = WinRepo::new("long-merge");
    let root_len = repo.path().as_os_str().len();
    let filename = "file_01.ts";
    let target_live_len = 232usize;
    let needed_dir_len = target_live_len.saturating_sub(root_len + 1 + filename.len() + 1);
    let mut segments = Vec::new();
    let mut current = 0usize;
    let mut idx = 0usize;
    while current < needed_dir_len {
        let remaining = needed_dir_len - current;
        let seg_len = remaining.min(32);
        let seg = format!("d{idx:02}_{}", "x".repeat(seg_len.saturating_sub(4)));
        current += seg.len() + 1;
        segments.push(seg);
        idx += 1;
    }
    let deep_dir = segments.join("/");
    let paths = [
        format!("{deep_dir}/file_01.ts"),
        format!("{deep_dir}/file_02.ts"),
        format!("{deep_dir}/file_03.ts"),
    ];

    let sample_live = repo.path().join(&paths[0]).as_os_str().len();
    let sample_prefixed = repo
        .path()
        .join(".git")
        .join("staged-run-0123456789abcdef")
        .join("merge")
        .join("b")
        .join(&paths[0])
        .as_os_str()
        .len()
        + 2;
    assert!(
        sample_live < 245,
        "live path should fit below MAX_PATH: len={sample_live}"
    );
    assert!(
        sample_prefixed > 260,
        "prefixed merge path must exceed both 240 guard and MAX_PATH: len={sample_prefixed}"
    );

    for p in &paths {
        repo.write(p, "line1\nline2\nline3\nline4\nline5\n");
    }
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-m", "init deep"]);

    for p in &paths {
        repo.write(p, "STAGED\nline2\nline3\nline4\nline5\n");
    }
    repo.git(&["add", "-A"]);
    for p in &paths {
        repo.write(p, "STAGED\nline2\nline3\nline4\nUNSTAGED\n");
    }

    let outcome = staged_core::run(
        &repo.options(),
        &DeepResolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Success, "{outcome:?}");
    for p in &paths {
        assert_eq!(repo.index(p), "FORMATTED\nline2\nline3\nline4\nline5\n");
        assert_eq!(repo.read(p), "FORMATTED\nline2\nline3\nline4\nUNSTAGED\n");
    }

    // Part B: Short paths exercise the batched `checkout-index --prefix` path on Windows too.
    let short_repo = WinRepo::new("short-merge");
    let short_paths = ["a.ts", "b.ts"];
    for p in short_paths {
        short_repo.write(p, "line1\nline2\nline3\nline4\nline5\n");
    }
    short_repo.git(&["add", "-A"]);
    short_repo.git(&["commit", "-m", "init short"]);
    for p in short_paths {
        short_repo.write(p, "STAGED\nline2\nline3\nline4\nline5\n");
    }
    short_repo.git(&["add", "-A"]);
    for p in short_paths {
        short_repo.write(p, "STAGED\nline2\nline3\nline4\nUNSTAGED\n");
    }
    let short_outcome = staged_core::run(
        &short_repo.options(),
        &DeepResolver,
        &NoopEventSink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(
        short_outcome.status,
        RunStatus::Success,
        "{short_outcome:?}"
    );
    for p in short_paths {
        assert_eq!(
            short_repo.index(p),
            "FORMATTED\nline2\nline3\nline4\nline5\n"
        );
        assert_eq!(
            short_repo.read(p),
            "FORMATTED\nline2\nline3\nline4\nUNSTAGED\n"
        );
    }
}

#[test]
fn windows_process_tree_resumes_repeated_spawns_cleanly() {
    use std::time::Duration;

    use staged_core::__private::{ProcessOutput, ProcessTree};

    let started = Instant::now();
    for iter in 0..20 {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "exit", "0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let tree = ProcessTree::spawn(&mut cmd).expect("spawn cmd inside Job Object");
        match tree
            .collect_output(None, None, |elapsed| elapsed > Duration::from_secs(10))
            .expect("collect output")
        {
            ProcessOutput::Exited(output) => assert!(output.status.success(), "{output:?}"),
            other => panic!("iteration {iter} timed out or failed to resume: {other:?}"),
        }
    }
    eprintln!(
        "windows ProcessTree spawn+attach+resume x20 elapsed: {:?}",
        started.elapsed()
    );
}

#[test]
fn windows_cmd_shim_chunks_250_files_within_cmd_exe_limit() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let repo = WinRepo::new("cmd-chunk-250");
    let count_log = repo.path().join("node_modules/.bin/chunk-count.log");
    repo.write(
        "node_modules/.bin/count-files.mjs",
        &format!(
            "import fs from 'node:fs';\n\
             const args = process.argv.slice(2);\n\
             fs.appendFileSync({:?}, args.join('\\n') + '\\n');\n",
            count_log.to_string_lossy()
        ),
    );
    repo.write(
        "node_modules/.bin/count-files.cmd",
        "@ECHO OFF\r\nnode \"%~dp0\\count-files.mjs\" %*\r\n",
    );
    repo.write(".gitignore", "node_modules/\n");
    repo.write("init.txt", "base\n");
    repo.git(&["add", ".gitignore", "init.txt"]);
    repo.git(&["commit", "-m", "init"]);

    for i in 0..250 {
        repo.write(
            &format!("src/components/long_component_name_{i:04} (a&b).ts"),
            &format!("export const n = {i};\n"),
        );
    }
    repo.git(&["add", "src"]);

    // Use the default Windows `DEFAULT_MAX_ARG_LENGTH` (no override!) to verify real `.cmd`
    // invocations chunk safely below cmd.exe's 8,191-character limit even with `&` and spaces.
    let rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![CommandSpec::new("count-files", vec![])],
    )]);
    let outcome =
        staged_core::run(&repo.options(), &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success, "{outcome:?}");
    assert!(
        outcome.task_results[0].outputs.len() > 1,
        "expected multiple chunks for 250 files through .cmd shim, got {}",
        outcome.task_results[0].outputs.len()
    );
    let recorded: Vec<String> = fs::read_to_string(&count_log)
        .expect("chunk-count.log")
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    assert_eq!(recorded.len(), 250);
}

#[test]
fn windows_crash_recovery_child() {
    struct SignalAndSleep(PathBuf);
    impl TaskCallback for SignalAndSleep {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            let tmp = self.0.with_extension("tmp");
            fs::write(&tmp, "ready").expect("write ready tmp");
            fs::rename(&tmp, &self.0).expect("publish ready file");
            thread::sleep(Duration::from_secs(30));
            CallbackResult::ok("")
        }
    }
    struct CrashResolver(PathBuf);
    impl CommandResolver for CrashResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let files: Vec<String> = ctx
                .staged_files
                .iter()
                .map(|f| f.repo_path.clone())
                .collect();
            Ok(vec![ResolvedTask::new(
                "crash-task",
                vec![vec![TaskAction::callback(
                    "sleep",
                    Arc::new(SignalAndSleep(self.0.clone())),
                )]],
                files,
            )])
        }
    }

    let Ok(repo_dir) = std::env::var("STAGED_WIN_CRASH_REPO") else {
        return;
    };
    let ready_file = PathBuf::from(std::env::var("STAGED_WIN_CRASH_READY").expect("ready path"));

    let options = RunOptions::new(&repo_dir).with_hide(staged_core::HideMode::All);
    let _ = staged_core::run(
        &options,
        &CrashResolver(ready_file),
        &NoopEventSink,
        &CancelToken::new(),
    );
}

#[test]
fn windows_crash_recovery_restores_hidden_tracked_and_untracked_files() {
    let repo = WinRepo::new("crash-recovery");
    repo.write("a.txt", "base\n");
    repo.write("other.txt", "base\n");
    repo.git(&["add", "a.txt", "other.txt"]);
    repo.git(&["commit", "-m", "init"]);

    // Partially staged `a.txt`, unstaged `other.txt`, and untracked `notes.txt`.
    repo.write("a.txt", "staged\n");
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", "staged\nunstaged\n");
    repo.write("other.txt", "other-unstaged\n");
    repo.write("notes.txt", "untracked-secret\n");

    let ready_file = std::env::temp_dir().join(format!(
        "staged-win-crash-ready-{}.flag",
        std::process::id()
    ));
    let _ = fs::remove_file(&ready_file);

    let exe = std::env::current_exe().expect("current test binary");
    let mut child = Command::new(exe)
        .args(["--exact", "windows_crash_recovery_child", "--nocapture"])
        .env("STAGED_WIN_CRASH_REPO", repo.path())
        .env("STAGED_WIN_CRASH_READY", &ready_file)
        .spawn()
        .expect("spawn crash child");

    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready_file.exists() {
        assert!(
            Instant::now() < deadline,
            "crash child did not enter task phase within 15s"
        );
        assert!(
            child.try_wait().expect("poll child").is_none(),
            "crash child exited before signaling readiness"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Confirm edits and untracked file were actually hidden before hard-killing the child.
    assert_eq!(repo.read("a.txt"), "staged\n");
    assert_eq!(repo.read("other.txt"), "base\n");
    assert!(
        !repo.path().join("notes.txt").exists(),
        "untracked file should be hidden in vault while child task runs"
    );

    // Hard-kill with TerminateProcess (Windows equivalent of SIGKILL).
    child.kill().expect("terminate crash child");
    let _ = child.wait();
    let _ = fs::remove_file(&ready_file);

    // Next run must automatically recover both hidden tracked edits and the vaulted untracked file.
    let restored_files = std::sync::Mutex::new(Vec::<String>::new());
    let sink = |event: staged_core::Event<'_>| {
        if let staged_core::Event::InterruptedRunRestored { files, .. } = event {
            restored_files.lock().unwrap().extend(files.iter().cloned());
        }
    };
    let outcome = staged_core::run(
        &repo.options(),
        &StaticRules::new(Vec::new()),
        &sink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(outcome.status, RunStatus::NoMatchingTasks, "{outcome:?}");
    let restored = restored_files.into_inner().unwrap();
    assert!(
        restored.iter().any(|f| f == "a.txt") && restored.iter().any(|f| f == "other.txt"),
        "expected InterruptedRunRestored to list hidden tracked files, got {restored:?}"
    );
    assert_eq!(repo.index("a.txt"), "staged\n");
    assert_eq!(repo.read("a.txt"), "staged\nunstaged\n");
    assert_eq!(repo.read("other.txt"), "other-unstaged\n");
    assert_eq!(repo.read("notes.txt"), "untracked-secret\n");
}
