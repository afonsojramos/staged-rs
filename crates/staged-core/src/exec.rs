use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{
    Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio,
};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::events::{Event, EventSink};
use crate::platform;
use crate::resolver::CommandSpec;
use crate::{CancelInner, CancelToken};

/// Default maximum command-line byte budget before chunking file arguments.
///
/// Uses 4 KiB on Windows (leaving a safe margin below `cmd.exe`'s 8,191-character limit for
/// `node_modules/.bin/*.cmd` shims and batch argument quoting) and 128 KiB on Unix (well below
/// `ARG_MAX`).
pub const DEFAULT_MAX_ARG_LENGTH: usize = if cfg!(windows) { 4 * 1024 } else { 128 * 1024 };

/// Maximum bytes kept per stdout or stderr stream of one command invocation.
/// Excess output is still drained so the child never blocks on a full pipe.
const MAX_CAPTURED_OUTPUT: usize = 16 * 1024 * 1024;

const TRUNCATED_NOTICE_16MIB: &[u8] = b"\n... [output truncated at 16 MiB]\n";
const TRUNCATED_NOTICE_GENERIC: &[u8] = b"\n... [output truncated]\n";

fn read_bounded(mut reader: impl Read, limit: usize) -> (Vec<u8>, bool) {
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
        let notice = if limit == MAX_CAPTURED_OUTPUT {
            TRUNCATED_NOTICE_16MIB
        } else {
            TRUNCATED_NOTICE_GENERIC
        };
        buf.extend_from_slice(notice);
    }
    (buf, truncated)
}

/// Cap an in-memory byte buffer (such as [`crate::TaskCallback`] output) at
/// [`MAX_CAPTURED_OUTPUT`] bytes, appending [`TRUNCATED_NOTICE_16MIB`] when truncated and
/// releasing any oversized capacity.
pub(crate) fn truncate_output(bytes: Vec<u8>) -> (Vec<u8>, bool) {
    if bytes.len() <= MAX_CAPTURED_OUTPUT {
        return (bytes, false);
    }
    let mut end = MAX_CAPTURED_OUTPUT;
    while end > 0 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    let mut bounded = Vec::with_capacity(end + TRUNCATED_NOTICE_16MIB.len());
    bounded.extend_from_slice(&bytes[..end]);
    bounded.extend_from_slice(TRUNCATED_NOTICE_16MIB);
    (bounded, true)
}

fn read_pipe(mut reader: impl Read, max_output: Option<usize>) -> std::io::Result<(Vec<u8>, bool)> {
    if let Some(limit) = max_output {
        Ok(read_bounded(reader, limit))
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        Ok((buf, false))
    }
}

fn collect_pipe_output(
    stream: &str,
    joined: thread::Result<std::io::Result<(Vec<u8>, bool)>>,
) -> std::io::Result<(Vec<u8>, bool)> {
    joined.map_err(|_| std::io::Error::other(format!("process {stream} reader thread panicked")))?
}

/// Result of [`ProcessTree::collect_output`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ProcessOutput {
    /// The child process tree exited on its own.
    Exited(Output),
    /// `should_stop` returned `true`, so the process tree was terminated and reaped.
    #[non_exhaustive]
    Stopped {
        /// Captured standard output bytes collected before termination.
        stdout: Vec<u8>,
        /// Captured standard error bytes collected before termination.
        stderr: Vec<u8>,
    },
}

/// Captured output and timing from one command invocation (or argument chunk) or callback step.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CommandOutput {
    /// Display title of the command or callback.
    pub command: String,
    /// Process exit code, or `None` if terminated by a signal or cancellation.
    pub exit_code: Option<i32>,
    /// `true` when this invocation was stopped by caller cancellation or fail-fast abort.
    pub cancelled: bool,
    /// Captured standard output bytes (bounded to 16 MiB, plus a short truncation notice when
    /// exceeded; applies to callbacks as well).
    pub stdout: Vec<u8>,
    /// Captured standard error bytes (bounded to 16 MiB, plus a short truncation notice when
    /// exceeded).
    pub stderr: Vec<u8>,
    /// `true` when `stdout` or `stderr` exceeded the 16 MiB capture cap and was truncated.
    pub truncated: bool,
    /// Elapsed wall-clock duration of this invocation.
    pub duration: Duration,
}

#[derive(Debug)]
pub(crate) enum ExecOutcome {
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
///
/// A `max_arg_length` of `0` disables chunking (matching `lint-staged` 17).
pub(crate) fn chunk_files(
    base_len: usize,
    files: &[String],
    max_arg_length: usize,
) -> Vec<&[String]> {
    chunk_files_with_cost(base_len, files, max_arg_length, |file| {
        file.len().saturating_add(3)
    })
}

fn chunk_files_with_cost(
    base_len: usize,
    files: &[String],
    max_arg_length: usize,
    arg_cost: impl Fn(&str) -> usize,
) -> Vec<&[String]> {
    if files.is_empty() {
        return Vec::new();
    }
    if max_arg_length == 0 {
        return vec![files];
    }

    let mut chunks = Vec::new();
    let mut start = 0;

    while start < files.len() {
        let mut end = start + 1;
        let mut current_len = base_len.saturating_add(arg_cost(&files[start]));

        while end < files.len() {
            let next_cost = arg_cost(&files[end]);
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

/// Whether `program` invokes `cmd.exe` (directly or through a `.cmd`/`.bat` batch shim) on
/// Windows, where command lines are subject to `cmd.exe`'s 8,191-character cap and `^` escaping.
fn is_windows_batch_program(program: &OsStr) -> bool {
    let path = Path::new(program);
    let has_batch_ext = path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    if has_batch_ext {
        return true;
    }
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("cmd.exe")
        })
}

/// Conservative command-line byte estimate for one argument passed to a Windows `.cmd`/`.bat`
/// shim, accounting for `^`-escaped metacharacters (`&`, `|`, `<`, `>`, `^`, `(`, `)`, `%`, `!`,
/// `"`, `;`, `,`, `=`) plus quoting and spaces.
fn windows_batch_arg_cost(arg: &str) -> usize {
    let extra_escapes = arg
        .bytes()
        .filter(|&b| {
            matches!(
                b,
                b'&' | b'|'
                    | b'<'
                    | b'>'
                    | b'^'
                    | b'('
                    | b')'
                    | b'%'
                    | b'!'
                    | b'"'
                    | b';'
                    | b','
                    | b'='
            )
        })
        .count();
    arg.len().saturating_add(extra_escapes).saturating_add(4)
}

/// Shared inputs for running the actions of one run.
pub(crate) struct ExecContext<'a> {
    pub repo_root: &'a Path,
    pub canonical_root: &'a Path,
    pub default_cwd: &'a Path,
    pub max_arg_length: usize,
    pub continue_on_error: bool,
    /// Extra environment variable overrides for every spawned command.
    pub task_env: &'a [(OsString, Option<OsString>)],
    pub cancel: &'a CancelToken,
    /// Triggered when another action fails and the run is stopping.
    pub abort: &'a Arc<CancelInner>,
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
        canonical_root,
        default_cwd,
        max_arg_length,
        continue_on_error,
        task_env,
        cancel,
        abort,
        sink,
        ..
    } = *ctx;
    let cwd = command_cwd(spec, repo_root, default_cwd);
    let display = spec.title.clone();
    let abs_cwd = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let bin_dirs = collect_node_modules_bins(&abs_cwd, repo_root, Some(canonical_root));
    let resolved = resolve_program_and_path(&spec.program, &abs_cwd, &bin_dirs, task_env);
    let (resolved_program, augmented_path) = match resolved {
        Ok(pair) => pair,
        Err(error) => {
            if cancel.is_cancelled() || abort.is_triggered() {
                sink.on_event(Event::CommandSkipped {
                    task_index,
                    command: &display,
                    chunk_index: 0,
                    chunk_total: 1,
                });
                return ExecOutcome::Cancelled(Vec::new());
            }
            sink.on_event(Event::CommandStarted {
                task_index,
                command: &display,
                chunk_index: 0,
                chunk_total: 1,
            });
            sink.on_event(Event::CommandSpawnFailed {
                task_index,
                command: &display,
                chunk_index: 0,
                chunk_total: 1,
                error: &error,
            });
            return ExecOutcome::SpawnError {
                command: display,
                error,
                outputs: Vec::new(),
            };
        }
    };

    let batch_shim = cfg!(windows) && is_windows_batch_program(&resolved_program);
    let program_len = resolved_program
        .as_encoded_bytes()
        .len()
        .max(spec.program.len());
    let base_len = if batch_shim {
        // Reserve room for `cmd.exe /d /c ""` plus npm shim expansion (`node "%~dp0\..." %*`).
        program_len.saturating_add(64).saturating_add(
            spec.args
                .iter()
                .map(|a| windows_batch_arg_cost(a))
                .sum::<usize>(),
        )
    } else {
        program_len.saturating_add(
            spec.args
                .iter()
                .map(|a| a.len().saturating_add(3))
                .sum::<usize>(),
        )
    };

    let chunks: Vec<&[String]> = if spec.append_files && !files.is_empty() {
        if batch_shim {
            chunk_files_with_cost(base_len, files, max_arg_length, windows_batch_arg_cost)
        } else {
            chunk_files(base_len, files, max_arg_length)
        }
    } else {
        vec![&[]]
    };

    let chunk_total = chunks.len();
    let mut outputs = Vec::with_capacity(chunk_total);
    let mut any_failed = false;
    let mut first_spawn_error: Option<std::io::Error> = None;

    for (chunk_index, chunk) in chunks.into_iter().enumerate() {
        if cancel.is_cancelled() || abort.is_triggered() {
            for skipped_index in chunk_index..chunk_total {
                sink.on_event(Event::CommandSkipped {
                    task_index,
                    command: &display,
                    chunk_index: skipped_index,
                    chunk_total,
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
        let run_res = spawn_and_wait_cancellable(
            spec,
            &resolved_program,
            augmented_path.as_deref(),
            chunk,
            &abs_cwd,
            ctx,
        );
        let duration = started.elapsed();

        match run_res {
            Ok(SpawnWaitResult::Exited {
                exit_code,
                stdout,
                stderr,
                truncated,
            }) => {
                sink.on_event(Event::CommandFinished {
                    task_index,
                    command: &display,
                    chunk_index,
                    chunk_total,
                    exit_code,
                    cancelled: false,
                    stdout: &stdout,
                    stderr: &stderr,
                    truncated,
                    duration,
                });
                let success = exit_code == Some(0);
                outputs.push(CommandOutput {
                    command: display.clone(),
                    exit_code,
                    cancelled: false,
                    stdout,
                    stderr,
                    truncated,
                    duration,
                });
                if !success {
                    any_failed = true;
                    if !continue_on_error {
                        for skipped_index in (chunk_index + 1)..chunk_total {
                            sink.on_event(Event::CommandSkipped {
                                task_index,
                                command: &display,
                                chunk_index: skipped_index,
                                chunk_total,
                            });
                        }
                        return ExecOutcome::Failed(outputs);
                    }
                }
            }
            Ok(SpawnWaitResult::Cancelled {
                stdout,
                stderr,
                truncated,
            }) => {
                sink.on_event(Event::CommandFinished {
                    task_index,
                    command: &display,
                    chunk_index,
                    chunk_total,
                    exit_code: None,
                    cancelled: true,
                    stdout: &stdout,
                    stderr: &stderr,
                    truncated,
                    duration,
                });
                outputs.push(CommandOutput {
                    command: display.clone(),
                    exit_code: None,
                    cancelled: true,
                    stdout,
                    stderr,
                    truncated,
                    duration,
                });
                for skipped_index in (chunk_index + 1)..chunk_total {
                    sink.on_event(Event::CommandSkipped {
                        task_index,
                        command: &display,
                        chunk_index: skipped_index,
                        chunk_total,
                    });
                }
                return ExecOutcome::Cancelled(outputs);
            }
            Err(error) => {
                sink.on_event(Event::CommandSpawnFailed {
                    task_index,
                    command: &display,
                    chunk_index,
                    chunk_total,
                    error: &error,
                });
                if !continue_on_error {
                    for skipped_index in (chunk_index + 1)..chunk_total {
                        sink.on_event(Event::CommandSkipped {
                            task_index,
                            command: &display,
                            chunk_index: skipped_index,
                            chunk_total,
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
        truncated: bool,
    },
    Cancelled {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        truncated: bool,
    },
}

fn spawn_and_wait_cancellable(
    spec: &CommandSpec,
    resolved_program: &OsStr,
    augmented_path: Option<&OsStr>,
    extra_files: &[String],
    abs_cwd: &Path,
    ctx: &ExecContext<'_>,
) -> std::io::Result<SpawnWaitResult> {
    let ExecContext {
        task_env,
        cancel,
        abort,
        index_lock,
        ..
    } = *ctx;

    let mut cmd = Command::new(resolved_program);
    cmd.current_dir(abs_cwd)
        .args(&spec.args)
        .args(extra_files)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Pin inherited relative `GIT_DIR` / `GIT_WORK_TREE` against the process working directory
    // before moving the child to `abs_cwd` (for example `repo_root` for `git` tasks or a monorepo
    // package directory). Explicit overrides in `task_env` below take precedence.
    for key in ["GIT_DIR", "GIT_WORK_TREE"] {
        if let Some(val) = std::env::var_os(key)
            && !val.is_empty()
        {
            let path = Path::new(&val);
            if path.is_relative()
                && let Ok(abs) = std::path::absolute(path)
            {
                cmd.env(key, abs);
            }
        }
    }

    for (key, value) in task_env {
        if augmented_path.is_some() && is_env_key_eq(key, "PATH") {
            continue;
        }
        match value {
            Some(val) => {
                cmd.env(key, val);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    if let Some(path_val) = augmented_path {
        cmd.env("PATH", path_val);
    }

    let tree = ProcessTree::spawn(&mut cmd)?;
    let (output, truncated) = tree.collect_output_with_truncation(
        None,
        Some(MAX_CAPTURED_OUTPUT),
        |_| {
            if cancel.is_cancelled() || abort.is_triggered() {
                if cfg!(windows) {
                    let_git_write_the_index(index_lock);
                }
                true
            } else {
                false
            }
        },
        usize::MAX,
    )?;
    match output {
        ProcessOutput::Exited(output) => Ok(SpawnWaitResult::Exited {
            exit_code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
            truncated,
        }),
        ProcessOutput::Stopped { stdout, stderr } => Ok(SpawnWaitResult::Cancelled {
            stdout,
            stderr,
            truncated,
        }),
    }
}

fn spawn_limited<'scope, 'env, F, T>(
    scope: &'scope thread::Scope<'scope, 'env>,
    spawns_left: &mut usize,
    f: F,
) -> std::io::Result<thread::ScopedJoinHandle<'scope, T>>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    if *spawns_left == 0 {
        return Err(std::io::Error::other("simulated thread spawn failure"));
    }
    *spawns_left -= 1;
    thread::Builder::new().spawn_scoped(scope, f)
}

/// A child process, and everything that it starts: a process group on Unix, and a Job Object on
/// Windows.
pub struct ProcessTree {
    child: Child,
    job: Option<platform::Job>,
    /// Another process can have the ID of the child after somebody waited for it, so nothing may
    /// send a signal to its group any more.
    is_over: bool,
}

impl fmt::Debug for ProcessTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessTree")
            .field("pid", &self.child.id())
            .field("is_over", &self.is_over)
            .finish_non_exhaustive()
    }
}

impl ProcessTree {
    /// Spawn `cmd` inside its own Unix process group or Windows Job Object.
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        Self::spawn_inner(cmd, false)
    }

    #[cfg(windows)]
    pub(crate) fn spawn_shielded(cmd: &mut Command) -> std::io::Result<Self> {
        Self::spawn_inner(cmd, true)
    }

    fn spawn_inner(cmd: &mut Command, shielded: bool) -> std::io::Result<Self> {
        platform::configure_process_group(cmd, shielded);
        let mut child = cmd.spawn()?;
        // Never resume a child that could not be placed in the Job Object: `kill` would otherwise
        // leave grandchildren behind that hold inherited pipes.
        match platform::attach_and_resume_job(&mut child) {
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

    /// OS process identifier of the root child process.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Take the child's piped standard input handle, if configured with [`Stdio::piped`].
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Take the child's piped standard output handle, if configured with [`Stdio::piped`].
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Take the child's piped standard error handle, if configured with [`Stdio::piped`].
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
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
            match platform::unix::has_exited_unreaped(self.child.id()) {
                Ok(false) => Ok(None),
                Ok(true) => {
                    self.is_over = true;
                    platform::unix::signal_group(self.child.id(), platform::unix::SIGKILL);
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

    /// Drain piped `stdin`, `stdout`, and `stderr` in scoped threads while polling until the
    /// process exits or `should_stop(elapsed)` returns `true`, in which case the process tree is
    /// terminated and reaped before pipe threads are joined.
    ///
    /// Keeping `self` owned inside the thread scope guarantees that any thread-spawn failure,
    /// wait error, or panic kills and reaps the child group (closing child pipe ends) before
    /// already-spawned pipe threads are joined.
    ///
    /// When `max_output` is `Some(limit)`, at most `limit` bytes are retained per stream while
    /// draining the rest so the child cannot block on a full pipe; truncation appends a notice.
    /// When `None`, streams are read to EOF without a cap and I/O read errors are returned.
    pub fn collect_output(
        self,
        stdin: Option<&[u8]>,
        max_output: Option<usize>,
        should_stop: impl FnMut(Duration) -> bool,
    ) -> std::io::Result<ProcessOutput> {
        self.collect_output_with_limit(stdin, max_output, should_stop, usize::MAX)
    }

    fn collect_output_with_limit(
        self,
        stdin: Option<&[u8]>,
        max_output: Option<usize>,
        should_stop: impl FnMut(Duration) -> bool,
        spawns_left: usize,
    ) -> std::io::Result<ProcessOutput> {
        self.collect_output_with_truncation(stdin, max_output, should_stop, spawns_left)
            .map(|(output, _)| output)
    }

    fn collect_output_with_truncation(
        self,
        stdin: Option<&[u8]>,
        max_output: Option<usize>,
        mut should_stop: impl FnMut(Duration) -> bool,
        mut spawns_left: usize,
    ) -> std::io::Result<(ProcessOutput, bool)> {
        thread::scope(|scope| {
            // Keep `tree` owned inside the scope so any early return or panic kills and reaps
            // the child tree (closing child pipe ends) BEFORE `thread::scope` joins already-spawned
            // pipe threads.
            let mut tree = self;
            let child_stdin = tree.take_stdin();
            let child_stdout = tree.take_stdout();
            let child_stderr = tree.take_stderr();

            let writer_handle = match (child_stdin, stdin) {
                (Some(mut pipe), Some(bytes)) => {
                    Some(spawn_limited(scope, &mut spawns_left, move || {
                        let _ = pipe.write_all(bytes);
                    })?)
                }
                _ => None,
            };
            let out_handle = match child_stdout {
                Some(pipe) => Some(spawn_limited(scope, &mut spawns_left, move || {
                    read_pipe(pipe, max_output)
                })?),
                None => None,
            };
            let err_handle = match child_stderr {
                Some(pipe) => Some(spawn_limited(scope, &mut spawns_left, move || {
                    read_pipe(pipe, max_output)
                })?),
                None => None,
            };

            let started = Instant::now();
            let exited_status = loop {
                if let Some(status) = tree.try_wait()? {
                    break Some(status);
                }
                if should_stop(started.elapsed()) {
                    let _ = tree.kill()?;
                    break None;
                }
                thread::sleep(poll_interval(started.elapsed()));
            };

            let out_joined = out_handle.map(thread::ScopedJoinHandle::join);
            let err_joined = err_handle.map(thread::ScopedJoinHandle::join);
            let writer_joined = writer_handle.map(thread::ScopedJoinHandle::join);

            let stdout = match out_joined {
                Some(joined) => collect_pipe_output("stdout", joined),
                None => Ok((Vec::new(), false)),
            };
            let stderr = match err_joined {
                Some(joined) => collect_pipe_output("stderr", joined),
                None => Ok((Vec::new(), false)),
            };
            if let Some(Err(_)) = writer_joined {
                return Err(std::io::Error::other(
                    "process stdin writer thread panicked",
                ));
            }

            if let Some(status) = exited_status {
                let (stdout, out_trunc) = stdout?;
                let (stderr, err_trunc) = stderr?;
                Ok((
                    ProcessOutput::Exited(Output {
                        status,
                        stdout,
                        stderr,
                    }),
                    out_trunc || err_trunc,
                ))
            } else {
                let (stdout, out_trunc) = stdout.unwrap_or_default();
                let (stderr, err_trunc) = stderr.unwrap_or_default();
                Ok((
                    ProcessOutput::Stopped { stdout, stderr },
                    out_trunc || err_trunc,
                ))
            }
        })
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
            platform::terminate_process_tree(&mut self.child);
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

/// Collect existing `node_modules/.bin` directories walking upward from `cwd` through `repo_root`
/// (nearest first), matching npm/pnpm/yarn and `lint-staged` executable discovery.
fn collect_node_modules_bins(
    cwd: &Path,
    repo_root: &Path,
    canonical_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut bins = Vec::new();
    let owned_canonical;
    let canonical_root = if let Some(root) = canonical_root {
        Some(root)
    } else {
        owned_canonical = std::fs::canonicalize(repo_root).ok();
        owned_canonical.as_deref()
    };
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        let candidate = dir.join("node_modules").join(".bin");
        if candidate.is_dir() {
            bins.push(candidate);
        }
        if dir == repo_root
            || canonical_root.is_some_and(|root| {
                dir == root || std::fs::canonicalize(dir).ok().as_deref() == Some(root)
            })
        {
            break;
        }
        cur = dir.parent();
    }
    bins
}

/// Case-insensitive on Windows, exact on Unix.
pub(crate) fn is_env_key_eq(key: &OsStr, expected_ascii: &str) -> bool {
    #[cfg(windows)]
    {
        key.to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(expected_ascii))
    }
    #[cfg(not(windows))]
    {
        key == OsStr::new(expected_ascii)
    }
}

/// Effective value of `key_ascii` after applying `task_env` overrides (last-entry-wins,
/// case-insensitive on Windows), plus whether `task_env` explicitly touched the key.
fn effective_env(
    task_env: &[(OsString, Option<OsString>)],
    key_ascii: &str,
) -> (Option<OsString>, bool) {
    let mut overridden = false;
    let mut last: Option<&OsStr> = None;
    for (key, value) in task_env {
        if is_env_key_eq(key, key_ascii) {
            overridden = true;
            last = value.as_deref();
        }
    }
    if overridden {
        (last.map(OsStr::to_os_string), true)
    } else {
        (std::env::var_os(key_ascii), false)
    }
}

/// Split `base_path` into concrete search directories resolved against the task's working
/// directory `cwd`. Preserves POSIX Unix empty-segment (`:` -> `cwd`) semantics when `base_path`
/// is non-empty, skips empty segments on Windows (`;;`), and treats completely empty `PATH=""` as
/// searching no directories.
fn search_path_dirs(cwd: &Path, base_path: &OsStr) -> Vec<PathBuf> {
    if base_path.is_empty() {
        return Vec::new();
    }
    let mut dirs = Vec::new();
    for entry in std::env::split_paths(base_path) {
        if entry.as_os_str().is_empty() {
            #[cfg(unix)]
            dirs.push(cwd.to_path_buf());
        } else if entry.is_relative() {
            dirs.push(cwd.join(entry));
        } else {
            dirs.push(entry);
        }
    }
    dirs
}

/// Shared executable lookup used by both command spawning and cache program hashing.
/// Returns `Some(path)` only when an actual executable/file target is identified on disk.
fn find_program_in_dirs(
    program: &str,
    cwd: &Path,
    bin_dirs: &[PathBuf],
    base_path: Option<&OsStr>,
    task_env: &[(OsString, Option<OsString>)],
) -> Option<PathBuf> {
    if program.contains('/') || program.contains('\\') {
        let path = cwd.join(program);
        if let Some(found) = path
            .parent()
            .zip(path.file_name().and_then(|name| name.to_str()))
            .and_then(|(dir, name)| find_executable_in_dir(dir, name, task_env))
        {
            return Some(found);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&path)
                && meta.is_file()
                && (meta.permissions().mode() & 0o111 != 0)
            {
                return Some(path);
            }
        }
        #[cfg(windows)]
        {
            // On Windows, `CreateProcessW` implicitly appends `.exe` for an extensionless
            // path-qualified executable even when `PATHEXT` omits `.EXE`. Check `.exe` before
            // an extensionless file (which may be an unrunnable POSIX shim).
            if path.extension().is_none() {
                let mut exe = path.clone().into_os_string();
                exe.push(".exe");
                let exe_path = PathBuf::from(exe);
                if exe_path.is_file() {
                    return Some(exe_path);
                }
            }
            if path.is_file() {
                return Some(path);
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            if path.is_file() {
                return Some(path);
            }
        }
        return None;
    }
    for dir in bin_dirs {
        if let Some(found) = find_executable_in_dir(dir, program, task_env) {
            return Some(found);
        }
    }
    if let Some(existing) = base_path {
        for dir in search_path_dirs(cwd, existing) {
            if let Some(found) = find_executable_in_dir(&dir, program, task_env) {
                return Some(found);
            }
        }
    }
    None
}

/// Resolve bare program names (and Windows path-qualified commands honoring overridden `PATHEXT`)
/// against `node_modules/.bin` first, then the effective `PATH` relative to the task's working
/// directory `abs_cwd`, while returning an augmented `PATH` for child subprocesses.
fn resolve_program_and_path(
    program: &str,
    abs_cwd: &Path,
    bin_dirs: &[PathBuf],
    task_env: &[(OsString, Option<OsString>)],
) -> std::io::Result<(OsString, Option<OsString>)> {
    let (base_path, path_overridden) = effective_env(task_env, "PATH");
    let augmented_path = if bin_dirs.is_empty() {
        None
    } else {
        let mut entries: Vec<PathBuf> = bin_dirs.to_vec();
        if let Some(ref existing) = base_path
            && !existing.is_empty()
        {
            entries.extend(std::env::split_paths(existing));
        }
        std::env::join_paths(entries).ok()
    };

    let has_separator = program.contains('/') || program.contains('\\');
    if !has_separator {
        let search_path = (cfg!(windows) || path_overridden)
            .then_some(base_path.as_deref())
            .flatten();
        if let Some(found) = find_program_in_dirs(program, abs_cwd, bin_dirs, search_path, task_env)
        {
            return Ok((found.into_os_string(), augmented_path));
        }
        // `PATH=""` explicitly means "search no PATH directories". Return `NotFound` instead of
        // falling through to OS `execvp`, because glibc `execvp` with `PATH=""` searches the
        // current working directory.
        if base_path.as_deref() == Some(OsStr::new("")) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("program not found: {program}"),
            ));
        }
    } else if cfg!(windows)
        && let Some(found) = find_program_in_dirs(program, abs_cwd, &[], None, task_env)
    {
        return Ok((found.into_os_string(), augmented_path));
    }

    Ok((OsString::from(program), augmented_path))
}

/// The file that running `program` from `cwd` starts, if it can be found.
pub(crate) fn program_file(
    program: &str,
    cwd: &Path,
    repo_root: &Path,
    task_env: &[(OsString, Option<OsString>)],
) -> Option<PathBuf> {
    let abs_cwd = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let (base_path, _) = effective_env(task_env, "PATH");
    let bin_dirs = collect_node_modules_bins(&abs_cwd, repo_root, None);
    find_program_in_dirs(program, &abs_cwd, &bin_dirs, base_path.as_deref(), task_env)
}

#[cfg(unix)]
fn find_executable_in_dir(
    dir: &Path,
    program: &str,
    _task_env: &[(OsString, Option<OsString>)],
) -> Option<PathBuf> {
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
fn effective_pathext(task_env: &[(OsString, Option<OsString>)]) -> Vec<String> {
    let raw = effective_env(task_env, "PATHEXT")
        .0
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_owned());
    raw.split(';')
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(windows)]
fn find_executable_in_dir(
    dir: &Path,
    program: &str,
    task_env: &[(OsString, Option<OsString>)],
) -> Option<PathBuf> {
    let pathext_entries = effective_pathext(task_env);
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
fn find_executable_in_dir(
    dir: &Path,
    program: &str,
    _task_env: &[(OsString, Option<OsString>)],
) -> Option<PathBuf> {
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
        let (out, truncated) = read_bounded(&mut cursor, 40);
        assert!(truncated);
        assert_eq!(cursor.position(), 150, "reader must be drained to EOF");
        assert!(out.starts_with(&[b'a'; 40]));
        assert!(out.ends_with(TRUNCATED_NOTICE_GENERIC));
    }

    #[test]
    fn collect_pipe_output_propagates_read_errors_and_panics() {
        let read_err =
            collect_pipe_output("stdout", Ok(Err(std::io::Error::other("pipe read failed"))))
                .unwrap_err();
        assert!(
            read_err.to_string().contains("pipe read failed"),
            "{read_err}"
        );

        let panic_err = collect_pipe_output("stderr", Err(Box::new("boom"))).unwrap_err();
        assert!(
            panic_err
                .to_string()
                .contains("process stderr reader thread panicked"),
            "{panic_err}"
        );

        let (ok, truncated) =
            collect_pipe_output("stdout", Ok(Ok((b"hello".to_vec(), false)))).unwrap();
        assert_eq!(ok, b"hello");
        assert!(!truncated);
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
        let stdout = BufReader::new(tree.take_stdout().unwrap());
        let grandchild_pid: i32 = stdout.lines().next().unwrap().unwrap().parse().unwrap();
        assert!(platform::unix::process_exists(grandchild_pid));
        drop(tree);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && platform::unix::process_exists(grandchild_pid) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!platform::unix::process_exists(grandchild_pid));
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
        let stdout = BufReader::new(tree.take_stdout().unwrap());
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
    fn collect_output_unblocks_reader_on_unwind() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let tree = ProcessTree::spawn(&mut command).unwrap();
        let pid = i32::try_from(tree.id()).unwrap();

        let started = Instant::now();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _ = tree.collect_output(None, Some(MAX_CAPTURED_OUTPUT), |_| {
                panic!("simulated poll panic");
            });
        }));
        assert!(outcome.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "collect_output hung waiting on pipe reader: {:?}",
            started.elapsed()
        );
        assert!(
            !platform::unix::process_exists(pid),
            "hung child {pid} must be killed and reaped on unwind"
        );
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    ))]
    #[test]
    fn has_stopped_reports_child_stop_once_and_allows_reaping_after_continue() {
        let mut command = Command::new("sh");
        command.args(["-c", "kill -STOP $$"]);
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let pid = tree.id();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_stop = false;
        while Instant::now() < deadline {
            if platform::unix::has_stopped(pid) {
                saw_stop = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_stop, "expected has_stopped to detect SIGSTOP");
        assert!(
            !platform::unix::has_stopped(pid),
            "expected has_stopped to report a single stop only once"
        );

        platform::unix::signal_group(pid, platform::unix::SIGCONT);
        let status = loop {
            if let Some(status) = tree.try_wait().unwrap() {
                break status;
            }
            thread::sleep(Duration::from_millis(5));
        };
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
        assert!(platform::windows::attach_job_to_handle(0).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_find_executable_prefers_cmd_over_extensionless_posix_shim() {
        let dir = std::env::temp_dir().join(format!("staged-pathext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("my-tool"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::write(dir.join("my-tool.cmd"), "@ECHO OFF\r\n").unwrap();
        let found = find_executable_in_dir(&dir, "my-tool", &[]).expect("should find .cmd");
        assert!(
            found
                .file_name()
                .unwrap()
                .to_string_lossy()
                .eq_ignore_ascii_case("my-tool.cmd"),
            "expected my-tool.cmd, got {}",
            found.display()
        );
        // Reversed PATHEXT override in `task_env` must win over the host default order.
        std::fs::write(dir.join("my-tool.exe"), "MZ").unwrap();
        let cmd_first = vec![(OsString::from("pathext"), Some(OsString::from(".CMD;.EXE")))];
        let found_cmd =
            find_executable_in_dir(&dir, "my-tool", &cmd_first).expect("should honor PATHEXT");
        assert!(
            found_cmd
                .file_name()
                .unwrap()
                .to_string_lossy()
                .eq_ignore_ascii_case("my-tool.cmd"),
            "expected my-tool.cmd with reversed PATHEXT, got {}",
            found_cmd.display()
        );
        let exe_first = vec![(OsString::from("PATHEXT"), Some(OsString::from(".EXE;.CMD")))];
        let found_exe =
            find_executable_in_dir(&dir, "my-tool", &exe_first).expect("should honor PATHEXT");
        assert!(
            found_exe
                .file_name()
                .unwrap()
                .to_string_lossy()
                .eq_ignore_ascii_case("my-tool.exe"),
            "expected my-tool.exe with .EXE;.CMD PATHEXT, got {}",
            found_exe.display()
        );
        // Path-qualified lookup when PATHEXT excludes `.EXE`: must still find `.exe` rather than
        // returning a missing unsuffixed path, and must return `None` when no file exists.
        let tools_dir = dir.join("tools");
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::write(tools_dir.join("check.exe"), "MZ").unwrap();
        let cmd_only = vec![(OsString::from("PATHEXT"), Some(OsString::from(".CMD")))];
        let resolved_exe = program_file(r"tools\check", &dir, &dir, &cmd_only)
            .expect("should resolve implicit .exe when PATHEXT omits .EXE");
        assert!(
            resolved_exe
                .file_name()
                .unwrap()
                .to_string_lossy()
                .eq_ignore_ascii_case("check.exe"),
            "expected check.exe, got {}",
            resolved_exe.display()
        );
        assert_eq!(
            program_file(r"tools\missing", &dir, &dir, &cmd_only),
            None,
            "missing path-qualified command must return None instead of a nonexistent path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunk_files_zero_limit_disables_chunking_and_batch_cost_counts_metachars() {
        let files: Vec<String> = (0..50).map(|i| format!("src/file_{i}.ts")).collect();
        let chunks = chunk_files(100, &files, 0);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 50);

        // Windows batch cost accounts for escaping `&`, `^`, `%`, and quoting spaces.
        assert!(windows_batch_arg_cost("a&b^c%d.ts") > "a&b^c%d.ts".len() + 3);
        let batch_chunks = chunk_files_with_cost(100, &files, 300, windows_batch_arg_cost);
        assert!(batch_chunks.len() > 1);
        assert_eq!(
            batch_chunks.iter().map(|c| c.len()).sum::<usize>(),
            files.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn relative_and_empty_path_entries_resolve_against_task_cwd() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("staged-rel-path-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("pkg");
        let pkg_bin = pkg.join("bin");
        std::fs::create_dir_all(&pkg_bin).unwrap();
        let rel_tool = pkg_bin.join("my-local-tool");
        std::fs::write(&rel_tool, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&rel_tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cwd_tool = pkg.join("cwd-only-tool");
        std::fs::write(&cwd_tool, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&cwd_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let rel_env = vec![(OsString::from("PATH"), Some(OsString::from("bin:/usr/bin")))];
        let (spawned, _) = resolve_program_and_path("my-local-tool", &pkg, &[], &rel_env).unwrap();
        assert_eq!(PathBuf::from(&spawned), rel_tool);
        assert_eq!(
            program_file("my-local-tool", &pkg, &dir, &rel_env).as_deref(),
            Some(rel_tool.as_path())
        );

        let empty_seg_env = vec![(OsString::from("PATH"), Some(OsString::from(":/usr/bin")))];
        let (spawned_cwd, _) =
            resolve_program_and_path("cwd-only-tool", &pkg, &[], &empty_seg_env).unwrap();
        assert_eq!(PathBuf::from(&spawned_cwd), cwd_tool);
        assert_eq!(
            program_file("cwd-only-tool", &pkg, &dir, &empty_seg_env).as_deref(),
            Some(cwd_tool.as_path())
        );

        // Completely empty PATH="" must not fall back to cwd in lookup OR process execution.
        let empty_path = vec![(OsString::from("PATH"), Some(OsString::from("")))];
        assert_eq!(program_file("cwd-only-tool", &pkg, &dir, &empty_path), None);
        let err = resolve_program_and_path("cwd-only-tool", &pkg, &[], &empty_path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        let spec = CommandSpec::new("cwd-only-tool", Vec::new());
        let abort = Arc::new(CancelInner::default());
        let cancel = CancelToken::new();
        let lock_path = dir.join("index.lock");
        let ctx = ExecContext {
            repo_root: &dir,
            canonical_root: &dir,
            default_cwd: &pkg,
            max_arg_length: DEFAULT_MAX_ARG_LENGTH,
            continue_on_error: false,
            task_env: &empty_path,
            cancel: &cancel,
            abort: &abort,
            index_lock: &lock_path,
            sink: &crate::NoopEventSink,
        };
        let outcome = execute_command_spec(&spec, &[], 0, &ctx);
        assert!(
            matches!(
                outcome,
                ExecOutcome::SpawnError { ref error, .. }
                    if error.kind() == std::io::ErrorKind::NotFound
            ),
            "empty PATH must fail spawn instead of executing cwd binary: {outcome:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn collect_output_spawn_failure_kills_hung_child() {
        let big_stdin = vec![b'x'; 512 * 1024];
        for (label, stdin_bytes, max_spawns) in [
            ("stdout_started_stderr_failed", None, 1usize),
            (
                "stdin_and_stdout_started_stderr_failed",
                Some(big_stdin.as_slice()),
                2usize,
            ),
        ] {
            let mut command = Command::new("sh");
            command
                .args(["-c", "exec sleep 30"])
                .stdin(if stdin_bytes.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let tree = ProcessTree::spawn(&mut command).unwrap();
            let pid = i32::try_from(tree.id()).unwrap();
            assert!(platform::unix::process_exists(pid));

            let started = Instant::now();
            let err = tree
                .collect_output_with_limit(stdin_bytes, None, |_| false, max_spawns)
                .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "{label}: pipe spawn failure hung instead of killing child"
            );
            assert!(
                err.to_string().contains("simulated thread spawn failure"),
                "{label}: {err}"
            );
            assert!(
                !platform::unix::process_exists(pid),
                "{label}: hung child {pid} must be killed and reaped"
            );
        }
    }
}
