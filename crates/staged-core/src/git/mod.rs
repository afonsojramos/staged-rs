pub(crate) mod backup;
pub(crate) mod changes;
pub(crate) mod hide;
pub(crate) mod inspect;
pub(crate) mod interrupted;
mod merge;
mod restore;
mod rollback;
pub(crate) mod session;
pub(crate) mod settle;
#[cfg(unix)]
mod shield;
#[cfg(windows)]
#[path = "shield_windows.rs"]
mod shield;
mod stage;
pub(crate) mod vault;

use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(any(unix, windows))]
use std::sync::Arc;

use crate::CancelToken;

/// Overwrite the listed files with their content in the index.
const CHECK_OUT: &[&str] = &["checkout-index", "-f", "-z", "--stdin"];

#[derive(Debug)]
#[non_exhaustive]
pub enum GitError {
    Spawn(std::io::Error),
    NotARepo,
    AlreadyLocked(PathBuf),
    LockMarkerExists(PathBuf),
    LockUnavailable {
        path: PathBuf,
        source: std::io::Error,
    },
    IndexDiscarded(PathBuf),
    IndexNotWritten {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A task changed the index, and something kept it locked during the rollback.
    IndexNotRestored {
        lock: PathBuf,
        /// Tree of the index before the run.
        index_tree: String,
        /// Files whose index entry differs from that tree. Resetting the whole index instead could
        /// undo what another Git command commits in the meantime.
        paths: Vec<String>,
        source: Box<Self>,
    },
    /// Git could not write these files during the rollback, for example because of a broken filter.
    FilesNotRestored {
        /// Tree of the working tree before the run.
        tree: String,
        paths: Vec<String>,
        source: Box<Self>,
    },
    /// Git could not tell during the rollback whether the tasks changed these files, for example
    /// because of a broken filter. They are as the tasks left them.
    ChangesUnknown {
        /// Tree of the working tree before the run.
        tree: String,
        /// Empty when it can be any file that the user had not changed.
        paths: Vec<String>,
        source: Box<Self>,
    },
    /// The next run tries again.
    UntrackedNotRestored {
        vault: PathBuf,
        paths: Vec<String>,
        source: std::io::Error,
    },
    /// More than one part of a rollback failed.
    Several(Vec<Self>),
    UnmergedEntries(Vec<String>),
    UnsafeHideObstruction {
        path: String,
        obstruction: String,
    },
    ConcurrentModification {
        path: String,
    },
    CommandFailed {
        cmd: String,
        code: Option<i32>,
        stderr: String,
    },
    InvalidUtf8(std::string::FromUtf8Error),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(err) => write!(f, "failed to spawn git: {err}"),
            Self::NotARepo => f.write_str("not inside a git working tree"),
            Self::AlreadyLocked(path) => write!(
                f,
                "another staged run is already active in this worktree (lock: {})",
                path.display()
            ),
            Self::LockMarkerExists(path) => write!(
                f,
                "another staged run holds {}. This filesystem has no file locks, so a crashed run \
                 leaves that file behind. If no staged run is active, delete it",
                path.display()
            ),
            Self::LockUnavailable { path, source } => write!(
                f,
                "cannot open the run lock {}: {source}. Fix its permissions or delete it",
                path.display()
            ),
            Self::IndexDiscarded(path) => write!(
                f,
                "Git deleted the index it passed to this hook ({}), so its commit was aborted. \
                 Task changes were not staged",
                path.display()
            ),
            Self::IndexNotWritten { path, source } => write!(
                f,
                "cannot change the index {} that Git made for this commit: {source}",
                path.display()
            ),
            Self::IndexNotRestored {
                lock,
                index_tree,
                paths,
                source,
            } => write!(
                f,
                "the index is not back as it was, because it still has what a task staged for {}: \
                 {source}\nWhen no other Git command is running, delete {} if it still exists, and \
                 run for each of these files in the root of the repository: git reset -q \
                 {index_tree} -- <file>",
                shorten(paths),
                lock.display()
            ),
            Self::FilesNotRestored {
                tree,
                paths,
                source,
            } => write!(
                f,
                "the rollback could not restore {}: {source}\nGit still has the content from \
                 before the run. When Git can write these files again, run for each of them in \
                 the root of the repository: git restore --source={tree} -- <file>",
                shorten(paths)
            ),
            Self::ChangesUnknown {
                tree,
                paths,
                source,
            } => write!(
                f,
                "the rollback left {} as the tasks did, because Git cannot tell what changed: \
                 {source}\nWhen Git can read these files again, run for each of them in the root \
                 of the repository:\n  to see the changes: git diff {tree} -- <file>\n  to undo \
                 them: git restore --source={tree} -- <file>",
                some_files(paths)
            ),
            Self::UntrackedNotRestored {
                vault,
                paths,
                source,
            } => write!(
                f,
                "the rollback could not bring back the untracked files {}: {source}\nThey are in \
                 {} (names in manifest.txt)",
                shorten(paths),
                vault.display()
            ),
            Self::Several(errors) => f.write_str(&lines(errors)),
            Self::UnmergedEntries(paths) => write!(
                f,
                "repository has unmerged index entries; resolve conflicts before running: {paths:?}"
            ),
            Self::UnsafeHideObstruction { path, obstruction } => write!(
                f,
                "cannot hide tracked path `{path}` because `{obstruction}` obstructs it on disk; \
                 move or remove the obstruction before retrying"
            ),
            Self::ConcurrentModification { path } => write!(
                f,
                "untracked file `{path}` changed between backup and hiding; aborting to preserve \
                 the newer version"
            ),
            Self::CommandFailed { cmd, code, stderr } => {
                write!(
                    f,
                    "git command failed (`git {cmd}` {}): {stderr}",
                    ending(*code)
                )
            }
            Self::InvalidUtf8(err) => write!(f, "invalid UTF-8 in git output: {err}"),
        }
    }
}

impl std::error::Error for GitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(err) => Some(err),
            Self::LockUnavailable { source, .. }
            | Self::IndexNotWritten { source, .. }
            | Self::UntrackedNotRestored { source, .. } => Some(source),
            Self::IndexNotRestored { source, .. }
            | Self::FilesNotRestored { source, .. }
            | Self::ChangesUnknown { source, .. } => Some(source.as_ref()),
            Self::InvalidUtf8(err) => Some(err),
            Self::NotARepo
            | Self::AlreadyLocked(_)
            | Self::LockMarkerExists(_)
            | Self::IndexDiscarded(_)
            | Self::Several(_)
            | Self::UnmergedEntries(_)
            | Self::UnsafeHideObstruction { .. }
            | Self::ConcurrentModification { .. }
            | Self::CommandFailed { .. } => None,
        }
    }
}

impl From<std::io::Error> for GitError {
    fn from(err: std::io::Error) -> Self {
        Self::Spawn(err)
    }
}

impl From<std::string::FromUtf8Error> for GitError {
    fn from(err: std::string::FromUtf8Error) -> Self {
        Self::InvalidUtf8(err)
    }
}

/// The first files of a list that can be long.
fn shorten(paths: &[String]) -> String {
    const SHOWN: usize = 10;
    let mut text = paths[..paths.len().min(SHOWN)].join(", ");
    if paths.len() > SHOWN {
        let _ = write!(text, ", and {} more", paths.len() - SHOWN);
    }
    text
}

fn some_files(paths: &[String]) -> String {
    if paths.is_empty() {
        "some files".to_owned()
    } else {
        shorten(paths)
    }
}

/// How a command ended. Without a code, a signal ended it.
fn ending(code: Option<i32>) -> String {
    code.map_or_else(
        || "was killed".to_owned(),
        |code| format!("exited with {code}"),
    )
}

fn lines(errors: &[GitError]) -> String {
    let lines: Vec<String> = errors.iter().map(ToString::to_string).collect();
    lines.join("\n")
}

#[derive(Debug, Clone)]
pub(crate) struct Git {
    cwd: PathBuf,
    index_file: Option<PathBuf>,
    no_optional_locks: bool,
    #[cfg(any(unix, windows))]
    shield: Option<Arc<shield::Shield>>,
}

impl Git {
    pub(crate) fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            index_file: None,
            no_optional_locks: false,
            #[cfg(any(unix, windows))]
            shield: None,
        }
    }

    /// Return a clone targeting an alternate index file (`GIT_INDEX_FILE`).
    #[must_use]
    pub(crate) fn with_index(&self, index_file: impl Into<PathBuf>) -> Self {
        Self {
            index_file: Some(index_file.into()),
            ..self.clone()
        }
    }

    /// Return a clone that passes `--no-optional-locks` so read-only commands never refresh the
    /// index file on disk.
    #[must_use]
    pub(crate) fn with_no_optional_locks(&self) -> Self {
        Self {
            no_optional_locks: true,
            ..self.clone()
        }
    }

    /// From now on, no signal of the terminal ends a command; see `shield.rs` / `shield_windows.rs`.
    pub(crate) fn finish_despite_signals(&mut self, cancel: &CancelToken) {
        #[cfg(any(unix, windows))]
        self.shield
            .get_or_insert_with(|| shield::Shield::raise(cancel));
        #[cfg(not(any(unix, windows)))]
        let _ = (&self.cwd, cancel);
    }

    /// The index, when Git made it only for one commit. Git deletes it when that commit ends.
    pub(crate) fn temporary_index(&self) -> Option<&Path> {
        let index = self.index_file.as_deref()?;
        index
            .extension()
            .is_some_and(|ext| ext == "lock")
            .then_some(index)
    }

    fn build_cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.cwd)
            .env("GIT_LITERAL_PATHSPECS", "1")
            .arg("-c")
            .arg("core.quotepath=false");
        if self.no_optional_locks || self.temporary_index().is_some() {
            // `git status` writes what it found to the index, to save time later. A temporary one is
            // only written with `edit_index`, and `--dry-run` must not modify index metadata.
            cmd.arg("--no-optional-locks");
        }
        cmd.args(args);
        if let Some(ref idx) = self.index_file {
            cmd.env("GIT_INDEX_FILE", idx);
        }
        cmd
    }

    /// Run a git command and return raw output without failing on non-zero exit.
    pub(crate) fn raw(
        &self,
        args: &[&str],
        stdin_bytes: Option<&[u8]>,
    ) -> Result<Output, GitError> {
        self.output(self.build_cmd(args), stdin_bytes, Stdio::piped())
    }

    fn output(
        &self,
        mut cmd: Command,
        stdin_bytes: Option<&[u8]>,
        stdout: Stdio,
    ) -> Result<Output, GitError> {
        cmd.stdout(stdout).stderr(Stdio::piped());

        if stdin_bytes.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }

        #[cfg(any(unix, windows))]
        if let Some(shield) = &self.shield {
            return Ok(shield.output(cmd, stdin_bytes)?);
        }
        let mut child = cmd.spawn()?;
        if let Some(bytes) = stdin_bytes {
            let stdin = child.stdin.take();
            // Write stdin on a scoped thread concurrently with `wait_with_output()` so large
            // path lists (>64KB) cannot deadlock against stdout/stderr pipe buffers, and an early
            // git exit (BrokenPipe) still surfaces the real exit status and stderr.
            std::thread::scope(|scope| {
                let writer = match std::thread::Builder::new().spawn_scoped(scope, move || {
                    if let Some(mut pipe) = stdin {
                        let _ = pipe.write_all(bytes);
                    }
                }) {
                    Ok(handle) => handle,
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(err.into());
                    }
                };
                let out = child.wait_with_output();
                let writer_res = writer
                    .join()
                    .map_err(|_| std::io::Error::other("git stdin writer thread panicked"));
                let out = out?;
                writer_res?;
                Ok(out)
            })
        } else {
            Ok(child.wait_with_output()?)
        }
    }

    /// Run a git command and require exit code 0, returning stdout bytes.
    pub(crate) fn run(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        self.run_with_stdin(args, None)
    }

    /// Run a git command and require exit code 0, returning stdout bytes. When `cancel` is `Some`
    /// and signal shielding is not active, runs Git in a [`crate::exec::ProcessTree`] so
    /// cancellation kills and reaps Git promptly instead of blocking in `wait_with_output()`.
    pub(crate) fn run_cancellable(
        &self,
        args: &[&str],
        cancel: Option<&CancelToken>,
    ) -> Result<Vec<u8>, GitError> {
        let Some(cancel) = cancel else {
            return self.run(args);
        };
        #[cfg(any(unix, windows))]
        if self.shield.is_some() {
            return self.run(args);
        }
        if cancel.is_cancelled() {
            return Err(cancelled_git_error());
        }
        let mut cmd = self.build_cmd(args);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = output_tree_cancellable(cmd, cancel)?;
        checked(args, output)
    }

    /// Run a git command with optional stdin bytes and require exit code 0.
    pub(crate) fn run_with_stdin(
        &self,
        args: &[&str],
        stdin_bytes: Option<&[u8]>,
    ) -> Result<Vec<u8>, GitError> {
        checked(args, self.raw(args, stdin_bytes)?)
    }

    /// Run a git command that changes the working tree or the index, and that prints nothing to
    /// stdout. It keeps `lock` held until it exits, even when this process is killed first, so no
    /// other run sees its files half changed.
    pub(crate) fn run_locked(
        &self,
        args: &[&str],
        stdin_bytes: &[u8],
        lock: &inspect::RepoLock,
    ) -> Result<(), GitError> {
        let stdout = lock.inheritable().unwrap_or_else(Stdio::null);
        checked(
            args,
            self.output(self.build_cmd(args), Some(stdin_bytes), stdout)?,
        )
        .map(drop)
    }

    /// Run a git command only to see whether it works. Its output can be a large file.
    pub(crate) fn run_unread(&self, args: &[&str]) -> Result<(), GitError> {
        let output = self.output(self.build_cmd(args), None, Stdio::null())?;
        checked(args, output).map(drop)
    }

    /// Options that turn every filter off for one command. Git needs the clean filter of a file to
    /// compare it, and a task can have broken that. A file can then count as changed when it is not.
    pub(crate) fn filters_off(&self) -> Vec<String> {
        let names = self.run_string(&[
            "config",
            "--name-only",
            "-z",
            "--get-regexp",
            r"^filter\..*\.(clean|process|required)$",
        ]);
        names
            .unwrap_or_default()
            .split_terminator('\0')
            .flat_map(|name| {
                let is_required = name.ends_with(".required");
                let value = if is_required { "false" } else { "" };
                ["-c".to_owned(), format!("{name}={value}")]
            })
            .collect()
    }

    pub(crate) fn run_string(&self, args: &[&str]) -> Result<String, GitError> {
        let bytes = self.run(args)?;
        Ok(String::from_utf8(bytes)?
            .trim_end_matches(['\r', '\n'])
            .to_owned())
    }
}

fn cancelled_git_error() -> GitError {
    GitError::Spawn(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "cancelled",
    ))
}

fn output_tree_cancellable(mut cmd: Command, cancel: &CancelToken) -> Result<Output, GitError> {
    if cancel.is_cancelled() {
        return Err(cancelled_git_error());
    }
    let tree = crate::exec::ProcessTree::spawn(&mut cmd)?;
    std::thread::scope(|scope| {
        // Keep `tree` owned inside the scope so any early return or panic kills and reaps Git
        // (closing all child pipe ends) before `thread::scope` joins already-spawned readers.
        let mut tree = tree;
        let stdout = tree.take_stdout();
        let stderr = tree.take_stderr();

        let out_handle = std::thread::Builder::new().spawn_scoped(scope, move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stdout {
                std::io::Read::read_to_end(&mut reader, &mut buf)?;
            }
            Ok::<Vec<u8>, std::io::Error>(buf)
        })?;
        let err_handle = std::thread::Builder::new().spawn_scoped(scope, move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stderr {
                std::io::Read::read_to_end(&mut reader, &mut buf)?;
            }
            Ok::<Vec<u8>, std::io::Error>(buf)
        })?;

        let started = std::time::Instant::now();
        let status = loop {
            match tree.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(error) => {
                    let _ = tree.kill();
                    break Err(GitError::Spawn(error));
                }
            }
            if cancel.is_cancelled() {
                let _ = tree.kill();
                break Err(cancelled_git_error());
            }
            std::thread::sleep((started.elapsed() / 10).clamp(
                std::time::Duration::from_micros(200),
                std::time::Duration::from_millis(10),
            ));
        };
        let stdout = out_handle.join();
        let stderr = err_handle.join();
        let status = status?;
        let stdout = stdout
            .map_err(|_| GitError::Spawn(std::io::Error::other("git stdout reader panicked")))??;
        let stderr = stderr
            .map_err(|_| GitError::Spawn(std::io::Error::other("git stderr reader panicked")))??;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    })
}

/// Stdout of a command that succeeded.
fn checked(args: &[&str], out: Output) -> Result<Vec<u8>, GitError> {
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(GitError::CommandFailed {
            cmd: args.join(" "),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        })
    }
}

/// Copy an index file for a command that must not change the original.
fn copy_index(index: &mut File, copy: &Path) -> std::io::Result<()> {
    let mut copy = File::create(copy)?;
    std::io::copy(index, &mut copy)?;
    // Git looks closer at files that are as new as the index.
    copy.set_modified(index.metadata()?.modified()?)
}

pub(crate) use crate::parallel::join_scoped;

/// Encode repo-relative paths as a NUL-separated byte buffer for `-z --stdin`.
pub(crate) fn encode_nul_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    let mut buf = Vec::new();
    for p in paths {
        buf.extend_from_slice(p.as_bytes());
        buf.push(0);
    }
    buf
}
