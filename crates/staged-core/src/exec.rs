use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::CancelToken;
use crate::events::{Event, EventSink};
use crate::resolver::CommandSpec;

/// Default maximum command-line byte budget before chunking file arguments.
/// Conservative margin below Windows' 32,767-char `CreateProcessW` cap and Unix `ARG_MAX`.
#[cfg(windows)]
pub const DEFAULT_MAX_ARG_LENGTH: usize = 24 * 1024;
#[cfg(not(windows))]
pub const DEFAULT_MAX_ARG_LENGTH: usize = 128 * 1024;

/// Maximum bytes kept per stdout or stderr stream of one command invocation.
/// Excess output is still drained so the child never blocks on a full pipe.
const MAX_CAPTURED_OUTPUT: usize = 16 * 1024 * 1024;

const TRUNCATED_NOTICE: &[u8] = b"\n... [output truncated at 16 MiB]\n";

fn read_bounded(mut reader: impl Read, limit: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < limit {
                    let take = (limit - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if truncated {
        buf.extend_from_slice(TRUNCATED_NOTICE);
    }
    buf
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CommandOutput {
    pub command: String,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub duration: Duration,
}

#[derive(Debug)]
pub enum ExecOutcome {
    Success(Vec<CommandOutput>),
    Failed(Vec<CommandOutput>),
    Cancelled(Vec<CommandOutput>),
    SpawnError {
        command: String,
        error: std::io::Error,
        outputs: Vec<CommandOutput>,
    },
}

/// Partition `files` into sequential chunks whose combined command-line length stays
/// within `max_arg_length`. Always includes at least one file per chunk.
pub(crate) fn chunk_files(
    base_len: usize,
    files: &[String],
    max_arg_length: usize,
) -> Vec<&[String]> {
    if files.is_empty() {
        return Vec::new();
    }

    let mut chunks = Vec::new();
    let mut start = 0;

    while start < files.len() {
        let mut end = start + 1;
        // Reserve 3 extra bytes per arg (space + optional quoting slack).
        let mut current_len = base_len
            .saturating_add(files[start].len())
            .saturating_add(3);

        while end < files.len() {
            let next_cost = files[end].len().saturating_add(3);
            if current_len.saturating_add(next_cost) > max_arg_length {
                break;
            }
            current_len = current_len.saturating_add(next_cost);
            end += 1;
        }

        chunks.push(&files[start..end]);
        start = end;
    }

    chunks
}

/// Shared inputs for running the actions of one run.
pub(crate) struct ExecContext<'a> {
    pub repo_root: &'a Path,
    pub default_cwd: &'a Path,
    pub max_arg_length: usize,
    pub continue_on_error: bool,
    /// Extra environment variables for every spawned command.
    pub task_env: &'a [(OsString, OsString)],
    pub cancel: &'a CancelToken,
    /// Set when another action failed and the run is stopping.
    pub abort: &'a Arc<AtomicBool>,
    /// Exists while a Git command writes the index.
    pub index_lock: &'a Path,
    pub sink: &'a dyn EventSink,
}

/// Directory a command runs in. `git` always runs from the repository root, even for a
/// nested config, as in lint-staged, so its pathspecs are repository-relative. lint-staged
/// matches any program name starting with `git` (so `gitleaks` too); this matches only `git`
/// itself. Other commands run in their own `cwd`, else the run's cwd.
pub(crate) fn command_cwd<'a>(
    spec: &'a CommandSpec,
    repo_root: &'a Path,
    default_cwd: &'a Path,
) -> &'a Path {
    if spec.program.eq_ignore_ascii_case("git") || spec.program.eq_ignore_ascii_case("git.exe") {
        repo_root
    } else {
        spec.cwd.as_deref().unwrap_or(default_cwd)
    }
}

pub(crate) fn execute_command_spec(
    spec: &CommandSpec,
    files: &[String],
    task_index: usize,
    ctx: &ExecContext<'_>,
) -> ExecOutcome {
    let ExecContext {
        repo_root,
        default_cwd,
        max_arg_length,
        continue_on_error,
        cancel,
        abort,
        sink,
        ..
    } = *ctx;
    let cwd = command_cwd(spec, repo_root, default_cwd);
    let display = spec.title.clone();

    let base_len = spec.program.len()
        + spec
            .args
            .iter()
            .map(|a| a.len().saturating_add(3))
            .sum::<usize>();

    let chunks: Vec<&[String]> = if spec.append_files && !files.is_empty() {
        chunk_files(base_len, files, max_arg_length)
    } else {
        vec![&[]]
    };

    let chunk_total = chunks.len();
    let mut outputs = Vec::with_capacity(chunk_total);
    let mut any_failed = false;
    let mut first_spawn_error: Option<std::io::Error> = None;

    for (chunk_index, chunk) in chunks.into_iter().enumerate() {
        if cancel.is_cancelled() || abort.load(Ordering::Acquire) {
            for _ in chunk_index..chunk_total {
                sink.on_event(Event::CommandSkipped {
                    task_index,
                    command: &display,
                });
            }
            return ExecOutcome::Cancelled(outputs);
        }

        sink.on_event(Event::CommandStarted {
            task_index,
            command: &display,
            chunk_index,
            chunk_total,
        });

        let started = Instant::now();
        let run_res = spawn_and_wait_cancellable(spec, chunk, cwd, ctx);
        let duration = started.elapsed();

        match run_res {
            Ok(SpawnWaitResult::Exited {
                exit_code,
                stdout,
                stderr,
            }) => {
                sink.on_event(Event::CommandFinished {
                    task_index,
                    command: &display,
                    exit_code,
                    stdout: &stdout,
                    stderr: &stderr,
                    duration,
                });
                let success = exit_code == Some(0);
                outputs.push(CommandOutput {
                    command: display.clone(),
                    exit_code,
                    stdout,
                    stderr,
                    duration,
                });
                if !success {
                    any_failed = true;
                    if !continue_on_error {
                        for _ in (chunk_index + 1)..chunk_total {
                            sink.on_event(Event::CommandSkipped {
                                task_index,
                                command: &display,
                            });
                        }
                        return ExecOutcome::Failed(outputs);
                    }
                }
            }
            Ok(SpawnWaitResult::Cancelled { stdout, stderr }) => {
                sink.on_event(Event::CommandFinished {
                    task_index,
                    command: &display,
                    exit_code: None,
                    stdout: &stdout,
                    stderr: &stderr,
                    duration,
                });
                outputs.push(CommandOutput {
                    command: display.clone(),
                    exit_code: None,
                    stdout,
                    stderr,
                    duration,
                });
                for _ in (chunk_index + 1)..chunk_total {
                    sink.on_event(Event::CommandSkipped {
                        task_index,
                        command: &display,
                    });
                }
                return ExecOutcome::Cancelled(outputs);
            }
            Err(error) => {
                sink.on_event(Event::CommandSpawnFailed {
                    task_index,
                    command: &display,
                    error: &error,
                });
                if !continue_on_error {
                    for _ in (chunk_index + 1)..chunk_total {
                        sink.on_event(Event::CommandSkipped {
                            task_index,
                            command: &display,
                        });
                    }
                    return ExecOutcome::SpawnError {
                        command: display,
                        error,
                        outputs,
                    };
                }
                first_spawn_error.get_or_insert(error);
            }
        }
    }

    if let Some(error) = first_spawn_error {
        ExecOutcome::SpawnError {
            command: display,
            error,
            outputs,
        }
    } else if any_failed {
        ExecOutcome::Failed(outputs)
    } else {
        ExecOutcome::Success(outputs)
    }
}

enum SpawnWaitResult {
    Exited {
        exit_code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    Cancelled {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
}

fn spawn_and_wait_cancellable(
    spec: &CommandSpec,
    extra_files: &[String],
    cwd: &Path,
    ctx: &ExecContext<'_>,
) -> std::io::Result<SpawnWaitResult> {
    let ExecContext {
        repo_root,
        task_env,
        cancel,
        abort,
        index_lock,
        ..
    } = *ctx;
    let bin_dirs = collect_node_modules_bins(cwd, repo_root);
    let (resolved_program, augmented_path) = resolve_program_and_path(&spec.program, &bin_dirs);

    let mut cmd = Command::new(&resolved_program);
    cmd.current_dir(cwd)
        .args(&spec.args)
        .args(extra_files)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (key, value) in task_env {
        if value.is_empty() {
            cmd.env_remove(key);
        } else {
            cmd.env(key, value);
        }
    }
    if let Some(path_val) = augmented_path {
        cmd.env("PATH", path_val);
    }

    let tree = ProcessTree::spawn(&mut cmd)?;
    let ((status, was_cancelled), stdout, stderr) = drain_tree_pipes(tree, |tree| {
        let mut was_cancelled = false;
        let started = Instant::now();
        let status = loop {
            if let Some(status) = tree.try_wait()? {
                break status;
            }
            if cancel.is_cancelled() || abort.load(Ordering::Acquire) {
                was_cancelled = true;
                if cfg!(windows) {
                    let_git_write_the_index(index_lock);
                }
                break tree.kill()?;
            }
            thread::sleep(poll_interval(started.elapsed()));
        };
        Ok((status, was_cancelled))
    })?;

    if was_cancelled {
        Ok(SpawnWaitResult::Cancelled { stdout, stderr })
    } else {
        Ok(SpawnWaitResult::Exited {
            exit_code: status.code(),
            stdout,
            stderr,
        })
    }
}

/// Drain a [`ProcessTree`]'s piped stdout and stderr in scoped reader threads while `wait` runs.
///
/// Keeping `tree` owned inside `thread::scope` ensures that if spawning a reader thread panics or
/// `wait` returns an error or unwinds, `tree` drops (killing the child group and closing pipes)
/// BEFORE `thread::scope` joins the pipe reader threads.
fn drain_tree_pipes<R>(
    mut tree: ProcessTree,
    wait: impl FnOnce(&mut ProcessTree) -> std::io::Result<R>,
) -> std::io::Result<(R, Vec<u8>, Vec<u8>)> {
    let child_stdout = tree.child.stdout.take();
    let child_stderr = tree.child.stderr.take();

    thread::scope(|scope| {
        let mut tree = tree;
        let out_handle = scope.spawn(move || {
            child_stdout.map_or_else(Vec::new, |r| read_bounded(r, MAX_CAPTURED_OUTPUT))
        });
        let err_handle = scope.spawn(move || {
            child_stderr.map_or_else(Vec::new, |r| read_bounded(r, MAX_CAPTURED_OUTPUT))
        });

        let result = wait(&mut tree)?;

        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();
        Ok((result, stdout, stderr))
    })
}

/// A child process, and everything that it starts: a process group on Unix, and a Job Object on
/// Windows.
pub struct ProcessTree {
    child: Child,
    job: Option<Job>,
    /// Another process can have the ID of the child after somebody waited for it, so nothing may
    /// send a signal to its group any more.
    is_over: bool,
}

#[cfg(windows)]
type Job = WindowsJobGuard;
#[cfg(not(windows))]
type Job = ();

impl ProcessTree {
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        Self::spawn_inner(cmd, false)
    }

    #[cfg(windows)]
    pub(crate) fn spawn_shielded(cmd: &mut Command) -> std::io::Result<Self> {
        Self::spawn_inner(cmd, true)
    }

    fn spawn_inner(cmd: &mut Command, shielded: bool) -> std::io::Result<Self> {
        configure_process_group(cmd, shielded);
        let mut child = cmd.spawn()?;
        // Never resume a child that could not be placed in the Job Object: `kill` would otherwise
        // leave grandchildren behind that hold inherited pipes.
        let job = attach_windows_job(&child).and_then(|job| {
            resume_windows_process(&mut child)?;
            Ok(job)
        });
        match job {
            Ok(job) => Ok(Self {
                child,
                job: Some(job),
                is_over: false,
            }),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(err)
            }
        }
    }

    /// For its pipes. To wait for it, use [`Self::try_wait`].
    pub fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    /// How the child ended, if it did. This then also ends everything that it left running.
    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if self.is_over {
            return self.child.try_wait();
        }
        #[cfg(unix)]
        {
            // Peek without reaping (`WNOWAIT`) so the PID cannot be recycled before we kill any
            // lingering grandchildren in the process group. `SIGKILL` to an already-exited zombie
            // leader is a no-op and preserves its exit code.
            match has_exited_unreaped(self.child.id()) {
                Ok(false) => Ok(None),
                Ok(true) => {
                    self.is_over = true;
                    signal_group(self.child.id(), 9);
                    self.child.wait().map(Some)
                }
                Err(_) => {
                    // Fallback if `waitid` is unsupported: reap without signalling a recycled PID.
                    let status = self.child.try_wait()?;
                    if status.is_some() {
                        self.is_over = true;
                    }
                    Ok(status)
                }
            }
        }
        #[cfg(not(unix))]
        {
            let status = self.child.try_wait()?;
            if status.is_some() {
                self.end_all();
            }
            Ok(status)
        }
    }

    /// Ends all processes of the tree. The ones that do not react within 200 ms are killed.
    pub fn kill(&mut self) -> std::io::Result<ExitStatus> {
        self.end_all();
        self.child.wait()
    }

    fn end_all(&mut self) {
        if !std::mem::replace(&mut self.is_over, true) {
            // Close the job handle first (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE), so that
            // grandchildren release inherited pipes before anyone waits for these.
            let _ = self.job.take();
            terminate_process_tree(&mut self.child);
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        if !self.is_over {
            let _ = self.kill();
        }
    }
}

/// Windows gives a killed process no chance to clean up, so a `git add` would leave its lock behind
/// and block every later one. Writing the index takes milliseconds. When the lock stays for longer,
/// it probably belongs to a program that is not part of the task.
fn let_git_write_the_index(index_lock: &Path) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while index_lock.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

/// How long to sleep before checking a running command again: a tenth of its runtime so far, so
/// noticing its exit adds at most about 10%, between 0.1 ms and 10 ms. A fixed 10 ms interval
/// made every fast command cost 10 ms.
fn poll_interval(elapsed: Duration) -> Duration {
    (elapsed / 10).clamp(Duration::from_micros(100), Duration::from_millis(10))
}

#[cfg(unix)]
fn configure_process_group(cmd: &mut Command, _shielded: bool) {
    use std::os::unix::process::CommandExt;
    // Place child in its own process group (pgid == child pid) so cancellation kills
    // grandchildren as well as the direct child.
    cmd.process_group(0);
}

#[cfg(windows)]
fn configure_process_group(cmd: &mut Command, shielded: bool) {
    use std::os::windows::process::CommandExt;
    // Start the child with its primary thread suspended so `attach_windows_job` can place it in
    // the Job Object BEFORE the process can execute a single instruction or spawn grandchildren.
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    // Place shielded children in a new console process group so console Ctrl+C does not kill them
    // mid-rollback or mid-settle.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let flags = if shielded {
        CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP
    } else {
        CREATE_SUSPENDED
    };
    cmd.creation_flags(flags);
}

#[cfg(not(any(unix, windows)))]
fn configure_process_group(_cmd: &mut Command, _shielded: bool) {}

#[cfg(unix)]
fn terminate_process_tree(child: &mut Child) {
    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;

    let raw_pid = child.id();
    if let Ok(pid) = i32::try_from(raw_pid) {
        // SAFETY: sending signals to the negative process group id created by `process_group(0)`.
        // The caller has not reaped `child` yet, so `pid` cannot be recycled before `SIGKILL`.
        unsafe {
            unix_kill(-pid, SIGTERM);
        }
        // Keep the leader unreaped for the full 200 ms grace period so grandchildren that trap
        // SIGTERM (such as `git add` removing `.git/index.lock`) can finish cleanup even if the
        // shell leader exits immediately, while preventing PID reuse before `SIGKILL`.
        thread::sleep(Duration::from_millis(200));
        unsafe {
            unix_kill(-pid, SIGKILL);
        }
    } else {
        let _ = child.kill();
    }
}

/// Platform `id_t` passed to `waitid(2)`: 64-bit signed on FreeBSD/DragonFly, 32-bit unsigned
/// elsewhere.
#[cfg(all(unix, any(target_os = "freebsd", target_os = "dragonfly")))]
type WaitId = i64;
#[cfg(all(unix, not(any(target_os = "freebsd", target_os = "dragonfly"))))]
type WaitId = u32;

/// Whether `child` has exited and is waiting to be reaped (`WNOWAIT`), leaving its PID reserved.
#[cfg(unix)]
fn has_exited_unreaped(child: u32) -> std::io::Result<bool> {
    const P_PID: i32 = if cfg!(any(target_os = "freebsd", target_os = "dragonfly")) {
        0
    } else if cfg!(target_os = "openbsd") {
        2
    } else {
        1
    };
    const WNOHANG: i32 = 1;
    const WEXITED: i32 = if cfg!(any(target_os = "freebsd", target_os = "dragonfly")) {
        16
    } else if cfg!(target_os = "netbsd") {
        0x0000_0020
    } else {
        4
    };
    const WNOWAIT: i32 = if cfg!(target_vendor = "apple") {
        0x0000_0020
    } else if cfg!(any(target_os = "freebsd", target_os = "dragonfly")) {
        0x0000_0008
    } else if cfg!(target_os = "openbsd") {
        0x0000_0010
    } else if cfg!(target_os = "netbsd") {
        0x0001_0000
    } else {
        0x0100_0000
    };
    let mut info = SignalInfo([0; 64]);
    loop {
        // SAFETY: `info` is 256 bytes and 8-byte aligned, which exceeds `siginfo_t` on every
        // supported Unix system (including 136-byte 64-bit OpenBSD). `WNOWAIT` leaves the child
        // unreaped so `Child::wait` still collects its exit status.
        let result = unsafe {
            waitid(
                P_PID,
                WaitId::from(child),
                &raw mut info,
                WEXITED | WNOHANG | WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(info.0[0] != 0);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Send a signal to a process group. Its first process must still exist, or nobody has waited for it.
#[cfg(unix)]
pub(crate) fn signal_group(group: u32, signal: i32) {
    if let Ok(group) = i32::try_from(group) {
        // SAFETY: `kill` only takes numbers.
        unsafe {
            unix_kill(-group, signal);
        }
    }
}

/// The process group of this process.
#[cfg(unix)]
pub(crate) fn own_group() -> i32 {
    // SAFETY: `getpgrp` takes nothing, and always succeeds.
    unsafe { getpgrp() }
}

/// Whether a child of this process has stopped since the last call. The system stops a process that
/// reads from the terminal and is not in its foreground group.
#[cfg(unix)]
pub(crate) fn has_stopped(child: u32) -> bool {
    const P_PID: i32 = if cfg!(any(target_os = "freebsd", target_os = "dragonfly")) {
        0
    } else if cfg!(target_os = "openbsd") {
        2
    } else {
        1
    };
    const WNOHANG: i32 = 1;
    const WSTOPPED: i32 = if cfg!(target_vendor = "apple") { 8 } else { 2 };
    // `CLD_STOPPED` in DragonFly BSD `<sys/_siginfo.h>`.
    const DRAGONFLY_CLD_STOPPED: i32 = 5;
    let mut info = SignalInfo([0; 64]);
    loop {
        // SAFETY: `info` is 256 bytes and 8-byte aligned, exceeding `siginfo_t` on every system.
        // Without `WEXITED`, the child stays, so `Child::wait` still works.
        let result = unsafe {
            waitid(
                P_PID,
                WaitId::from(child),
                &raw mut info,
                WSTOPPED | WNOHANG,
            )
        };
        if result == 0 {
            // The first field is `si_signo`, which stays 0 when nothing has happened.
            // On DragonFly BSD, `waitid` for a stopped child leaves `si_signo` as 0 and sets
            // `si_code` (`info.0[2]`) to `CLD_STOPPED`.
            return info.0[0] != 0
                || (cfg!(target_os = "dragonfly") && info.0[2] == DRAGONFLY_CLD_STOPPED);
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// Storage for `siginfo_t` (256 bytes, 8-byte aligned; exceeds Linux's 128 bytes and 64-bit
/// OpenBSD's 136 bytes). `0[0]` is always `si_signo`.
#[cfg(unix)]
#[repr(C, align(8))]
struct SignalInfo([i32; 64]);

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "kill"]
    fn unix_kill(pid: i32, sig: i32) -> i32;
    fn getpgrp() -> i32;
    fn waitid(kind: i32, id: WaitId, info: *mut SignalInfo, options: i32) -> i32;
}

#[cfg(not(unix))]
fn terminate_process_tree(child: &mut Child) {
    let _ = child.kill();
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attrs: *const core::ffi::c_void, name: *const u16) -> isize;
    fn SetInformationJobObject(
        job: isize,
        class: u32,
        info: *const core::ffi::c_void,
        len: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
    fn Thread32First(snapshot: isize, entry: *mut ThreadEntry32) -> i32;
    fn Thread32Next(snapshot: isize, entry: *mut ThreadEntry32) -> i32;
    fn OpenThread(access: u32, inherit_handle: i32, thread_id: u32) -> isize;
    fn ResumeThread(thread: isize) -> u32;
    fn CloseHandle(handle: isize) -> i32;
}

#[cfg(windows)]
#[repr(C)]
struct ThreadEntry32 {
    dw_size: u32,
    cnt_usage: u32,
    th32_thread_id: u32,
    th32_owner_process_id: u32,
    tp_base_pri: i32,
    tp_delta_pri: i32,
    dw_flags: u32,
}

#[cfg(windows)]
struct WindowsJobGuard(isize);

#[cfg(windows)]
impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn attach_windows_job(child: &Child) -> std::io::Result<WindowsJobGuard> {
    use std::os::windows::io::AsRawHandle;
    attach_windows_job_to_handle(child.as_raw_handle() as isize)
}

#[cfg(windows)]
fn attach_windows_job_to_handle(proc_handle: isize) -> std::io::Result<WindowsJobGuard> {
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[repr(C)]
    struct IoCounters {
        read_op: u64,
        write_op: u64,
        other_op: u64,
        read_bytes: u64,
        write_bytes: u64,
        other_bytes: u64,
    }

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic: JobObjectBasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
        info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let info_len = u32::try_from(std::mem::size_of::<JobObjectExtendedLimitInformation>())
            .expect("JobObjectExtendedLimitInformation fits in u32");
        let ok = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            (&raw const info).cast(),
            info_len,
        );
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(err);
        }
        if AssignProcessToJobObject(job, proc_handle) == 0 {
            let err = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(err);
        }
        Ok(WindowsJobGuard(job))
    }
}

#[cfg(windows)]
fn resume_windows_process(child: &mut Child) -> std::io::Result<()> {
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const INVALID_HANDLE_VALUE: isize = -1;

    let pid = child.id();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == 0 || snap == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry: ThreadEntry32 = std::mem::zeroed();
        entry.dw_size =
            u32::try_from(std::mem::size_of::<ThreadEntry32>()).expect("ThreadEntry32 fits in u32");
        let mut resumed_any = false;
        let mut last_err = None;
        if Thread32First(snap, &raw mut entry) != 0 {
            loop {
                if entry.th32_owner_process_id == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id);
                    if thread != 0 {
                        if ResumeThread(thread) != u32::MAX {
                            resumed_any = true;
                        } else {
                            last_err = Some(std::io::Error::last_os_error());
                        }
                        CloseHandle(thread);
                    } else {
                        last_err = Some(std::io::Error::last_os_error());
                    }
                }
                if Thread32Next(snap, &raw mut entry) == 0 {
                    break;
                }
            }
        } else {
            last_err = Some(std::io::Error::last_os_error());
        }
        CloseHandle(snap);
        if resumed_any {
            Ok(())
        } else {
            Err(last_err.unwrap_or_else(|| {
                std::io::Error::other(format!("failed to resume suspended process {pid}"))
            }))
        }
    }
}

#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)]
fn attach_windows_job(_child: &Child) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)]
fn resume_windows_process(_child: &mut Child) -> std::io::Result<()> {
    Ok(())
}

/// Collect existing `node_modules/.bin` directories walking upward from `cwd` through `repo_root`
/// (nearest first), matching npm/pnpm/yarn and `lint-staged` executable discovery.
fn collect_node_modules_bins(cwd: &Path, repo_root: &Path) -> Vec<PathBuf> {
    let mut bins = Vec::new();
    let canonical_root = std::fs::canonicalize(repo_root).ok();
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        let candidate = dir.join("node_modules").join(".bin");
        if candidate.is_dir() {
            bins.push(candidate);
        }
        if dir == repo_root
            || canonical_root
                .as_ref()
                .is_some_and(|root| std::fs::canonicalize(dir).ok().as_ref() == Some(root))
        {
            break;
        }
        cur = dir.parent();
    }
    bins
}

/// Resolve bare program names against `node_modules/.bin` first (avoiding `posix_spawnp` ignoring
/// the child's modified `PATH` on Unix, and handling `.cmd`/`.exe` on Windows) while also
/// returning an augmented `PATH` for child sub-processes.
fn resolve_program_and_path(program: &str, bin_dirs: &[PathBuf]) -> (OsString, Option<OsString>) {
    let augmented_path = if bin_dirs.is_empty() {
        None
    } else {
        let mut entries: Vec<PathBuf> = bin_dirs.to_vec();
        if let Some(existing) = std::env::var_os("PATH") {
            entries.extend(std::env::split_paths(&existing));
        }
        std::env::join_paths(entries).ok()
    };

    let has_separator = program.contains('/') || program.contains('\\');
    if !has_separator {
        for dir in bin_dirs {
            if let Some(found) = find_executable_in_dir(dir, program) {
                return (found.into_os_string(), augmented_path);
            }
        }
        #[cfg(windows)]
        if let Some(existing) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&existing) {
                if let Some(found) = find_executable_in_dir(&dir, program) {
                    return (found.into_os_string(), augmented_path);
                }
            }
        }
    }

    (OsString::from(program), augmented_path)
}

/// The file that running `program` from `cwd` starts, if it can be found.
pub(crate) fn program_file(program: &str, cwd: &Path, repo_root: &Path) -> Option<PathBuf> {
    if program.contains('/') || program.contains('\\') {
        let path = cwd.join(program);
        // On Windows this adds the extension.
        let found = path
            .parent()
            .zip(path.file_name().and_then(|name| name.to_str()))
            .and_then(|(dir, name)| find_executable_in_dir(dir, name));
        return Some(found.unwrap_or(path));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    collect_node_modules_bins(cwd, repo_root)
        .into_iter()
        .chain(std::env::split_paths(&path))
        .find_map(|dir| find_executable_in_dir(&dir, program))
}

#[cfg(unix)]
fn find_executable_in_dir(dir: &Path, program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let candidate = dir.join(program);
    let meta = std::fs::metadata(&candidate).ok()?;
    if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(windows)]
fn find_executable_in_dir(dir: &Path, program: &str) -> Option<PathBuf> {
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    let pathext_entries: Vec<&str> = pathext.split(';').filter(|e| !e.is_empty()).collect();
    // npm installs an extensionless POSIX shell script (e.g. `node_modules/.bin/eslint`) beside
    // `eslint.cmd`. Prefer runnable `PATHEXT` entries unless `program` already carries one.
    let program_has_pathext = Path::new(program).extension().is_some_and(|ext| {
        let dotted = format!(".{}", ext.to_string_lossy());
        pathext_entries
            .iter()
            .any(|pe| pe.eq_ignore_ascii_case(&dotted))
    });
    if program_has_pathext {
        let direct = dir.join(program);
        if direct.is_file() {
            return Some(direct);
        }
    }
    for ext in &pathext_entries {
        let candidate = dir.join(format!("{program}{ext}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(not(any(unix, windows)))]
fn find_executable_in_dir(dir: &Path, program: &str) -> Option<PathBuf> {
    let candidate = dir.join(program);
    candidate.is_file().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_bounded_truncates_and_drains_excess_output() {
        let mut input = vec![b'a'; 100];
        input.extend_from_slice(&[b'b'; 50]);
        let mut cursor = std::io::Cursor::new(input);
        let out = read_bounded(&mut cursor, 40);
        assert_eq!(cursor.position(), 150, "reader must be drained to EOF");
        assert!(out.starts_with(&[b'a'; 40]));
        assert!(out.ends_with(TRUNCATED_NOTICE));
    }

    #[cfg(unix)]
    #[test]
    fn process_tree_drop_terminates_unfinished_group() {
        use std::io::{BufRead, BufReader};

        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdout(Stdio::piped());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let stdout = BufReader::new(tree.child().stdout.take().unwrap());
        let grandchild_pid: i32 = stdout.lines().next().unwrap().unwrap().parse().unwrap();
        assert_eq!(unsafe { unix_kill(grandchild_pid, 0) }, 0);
        drop(tree);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && unsafe { unix_kill(grandchild_pid, 0) } == 0 {
            thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(unsafe { unix_kill(grandchild_pid, 0) }, 0);
    }

    #[cfg(unix)]
    #[test]
    fn kill_preserves_grace_period_for_grandchild_after_fast_leader_exit() {
        use std::io::{BufRead, BufReader};

        let marker =
            std::env::temp_dir().join(format!("staged-term-grace-{}.marker", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let script = r#"sh -c 'trap "sleep 0.06; echo cleaned > \"\$STAGED_MARKER\"; exit 0" TERM; echo ready; sleep 30 & wait' & wait"#;
        let mut command = Command::new("sh");
        command
            .args(["-c", script])
            .env("STAGED_MARKER", &marker)
            .stdout(Stdio::piped());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let stdout = BufReader::new(tree.child().stdout.take().unwrap());
        assert_eq!(stdout.lines().next().unwrap().unwrap(), "ready");

        let _ = tree.kill().unwrap();
        assert!(
            marker.exists(),
            "grandchild TERM cleanup trap should finish during the 200ms grace window"
        );
        let _ = std::fs::remove_file(&marker);
    }

    #[cfg(unix)]
    #[test]
    fn drain_tree_pipes_unblocks_reader_on_unwind_and_error() {
        for should_panic in [true, false] {
            let mut command = Command::new("sh");
            command
                .args(["-c", "sleep 30"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let tree = ProcessTree::spawn(&mut command).unwrap();

            let started = Instant::now();
            if should_panic {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let _ = drain_tree_pipes::<()>(tree, |_| panic!("simulated scope panic"));
                }));
                assert!(outcome.is_err());
            } else {
                let err = drain_tree_pipes::<()>(tree, |_| {
                    Err(std::io::Error::other("simulated wait error"))
                })
                .unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::Other);
            }
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "drain_tree_pipes hung waiting on pipe reader (should_panic={should_panic}): {:?}",
                started.elapsed()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn has_stopped_reports_child_stop_once_and_allows_reaping_after_continue() {
        const SIGCONT: i32 = if cfg!(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "openbsd",
            target_os = "netbsd"
        )) {
            19
        } else {
            18
        };

        let mut command = Command::new("sh");
        command.args(["-c", "kill -STOP $$"]);
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let pid = tree.child().id();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_stop = false;
        while Instant::now() < deadline {
            if has_stopped(pid) {
                saw_stop = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_stop, "expected has_stopped to detect SIGSTOP");
        assert!(
            !has_stopped(pid),
            "expected has_stopped to report a single stop only once"
        );

        signal_group(pid, SIGCONT);
        let status = tree.child().wait().unwrap();
        assert!(
            status.success(),
            "child should exit cleanly after SIGCONT: {status}"
        );
    }

    #[test]
    fn poll_interval_scales_with_runtime_and_stays_bounded() {
        let ms = Duration::from_millis;
        assert_eq!(poll_interval(Duration::ZERO), Duration::from_micros(100));
        assert_eq!(poll_interval(ms(20)), ms(2));
        assert_eq!(poll_interval(ms(60_000)), ms(10));
    }

    #[test]
    fn chunks_respect_max_arg_length() {
        let files: Vec<String> = (0..10).map(|i| format!("file_{i:02}.ts")).collect();
        // Each file is 10 bytes + 3 slack = 13 bytes. Base len = 10.
        // Budget 40 => 10 + 13 + 13 = 36 <= 40, third would be 49 > 40 => chunks of 2.
        let chunks = chunk_files(10, &files, 40);
        assert_eq!(chunks.len(), 5);
        assert!(chunks.iter().all(|c| c.len() == 2));

        // Even if a single file exceeds max_arg_length, it still forms a 1-file chunk.
        let huge = vec!["a".repeat(200)];
        let single = chunk_files(10, &huge, 50);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_job_assignment_failure_returns_err() {
        // Assigning an invalid process handle (0) must fail with an OS error and close the job.
        assert!(attach_windows_job_to_handle(0).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_find_executable_prefers_cmd_over_extensionless_posix_shim() {
        let dir = std::env::temp_dir().join(format!("staged-pathext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("my-tool"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::write(dir.join("my-tool.cmd"), "@ECHO OFF\r\n").unwrap();
        let found = find_executable_in_dir(&dir, "my-tool").expect("should find .cmd");
        assert!(
            found
                .file_name()
                .unwrap()
                .to_string_lossy()
                .eq_ignore_ascii_case("my-tool.cmd"),
            "expected my-tool.cmd, got {}",
            found.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
