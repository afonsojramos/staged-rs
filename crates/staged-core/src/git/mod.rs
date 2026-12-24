pub mod inspect;
pub(crate) mod interrupted;
pub mod merge;
pub mod state;

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use thiserror::Error;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GitError {
    #[error("failed to spawn git: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("not inside a git working tree")]
    NotARepo,
    #[error("another staged run is already active in this worktree (lock: {0})")]
    AlreadyLocked(PathBuf),
    #[error(
        "another staged run holds {0}. This filesystem has no file locks, so a crashed run leaves \
         that file behind. If no staged run is active, delete it"
    )]
    LockMarkerExists(PathBuf),
    #[error("cannot open the run lock {path}: {source}. Fix its permissions or delete it")]
    LockUnavailable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "Git deleted the index it passed to this hook ({0}), so its commit was aborted. Task \
         changes were not staged"
    )]
    IndexDiscarded(PathBuf),
    /// A task changed the index, and something kept it locked during the rollback.
    #[error(
        "your files are back as they were, but the index still has what a task staged for {}: \
         {source}\nWhen no other Git command is running, delete {lock} if it still exists, and \
         run for each of these files: git reset -q {index_tree} -- <file>",
        shorten(.paths)
    )]
    IndexNotRestored {
        lock: PathBuf,
        /// Tree of the index before the run.
        index_tree: String,
        /// Files whose index entry differs from that tree. Resetting the whole index instead could
        /// undo what another Git command commits in the meantime.
        paths: Vec<String>,
        source: Box<Self>,
    },
    #[error("repository has unmerged index entries; resolve conflicts before running: {0:?}")]
    UnmergedEntries(Vec<String>),
    #[error(
        "cannot hide tracked path `{path}` because `{obstruction}` obstructs it on disk; \
         move or remove the obstruction before retrying"
    )]
    UnsafeHideObstruction { path: String, obstruction: String },
    #[error(
        "untracked file `{path}` changed between backup and hiding; aborting to preserve the newer version"
    )]
    ConcurrentModification { path: String },
    #[error("git command failed (`git {cmd}` exited with {code:?}): {stderr}")]
    CommandFailed {
        cmd: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("invalid UTF-8 in git output: {0}")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),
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

#[derive(Debug, Clone)]
pub struct Git {
    cwd: PathBuf,
    index_file: Option<PathBuf>,
}

impl Git {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            index_file: None,
        }
    }

    /// Return a clone targeting an alternate index file (`GIT_INDEX_FILE`).
    #[must_use]
    pub fn with_index(&self, index_file: impl Into<PathBuf>) -> Self {
        Self {
            cwd: self.cwd.clone(),
            index_file: Some(index_file.into()),
        }
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn build_cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.cwd)
            .env("GIT_LITERAL_PATHSPECS", "1")
            .arg("-c")
            .arg("core.quotepath=false")
            .args(args);
        if let Some(ref idx) = self.index_file {
            cmd.env("GIT_INDEX_FILE", idx);
        }
        cmd
    }

    /// Run a git command and return raw output without failing on non-zero exit.
    pub fn raw(&self, args: &[&str], stdin_bytes: Option<&[u8]>) -> Result<Output, GitError> {
        Self::output(self.build_cmd(args), stdin_bytes, Stdio::piped())
    }

    /// The paths that Git ignores. This does not look at the index, so Git must not track them.
    pub fn ignored(&self, paths: &[String]) -> Result<HashSet<String>, GitError> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        // With the index, Git compares each path with every tracked file.
        let args = ["check-ignore", "-z", "--stdin", "--no-index"];
        let mut cmd = self.build_cmd(&args);
        // This command fails with literal pathspecs. A path that starts with `./` is always literal.
        cmd.env("GIT_LITERAL_PATHSPECS", "0");
        let input = format!("./{}", paths.join("\0./"));
        let output = Self::output(cmd, Some(input.as_bytes()), Stdio::piped())?;
        // It ignores none of them.
        if output.status.code() == Some(1) {
            return Ok(HashSet::new());
        }
        let ignored = String::from_utf8(checked(&args, output)?)?;
        let ignored = ignored
            .split('\0')
            .filter_map(|path| path.strip_prefix("./"));
        Ok(ignored.map(str::to_owned).collect())
    }

    fn output(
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

        let mut child = cmd.spawn()?;
        if let Some(bytes) = stdin_bytes {
            let stdin = child.stdin.take();
            // Write stdin on a scoped thread concurrently with `wait_with_output()` so large
            // path lists (>64KB) cannot deadlock against stdout/stderr pipe buffers, and an early
            // git exit (BrokenPipe) still surfaces the real exit status and stderr.
            std::thread::scope(|scope| {
                let writer = scope.spawn(move || {
                    if let Some(mut pipe) = stdin {
                        let _ = pipe.write_all(bytes);
                    }
                });
                let out = child.wait_with_output();
                let _ = writer.join();
                Ok(out?)
            })
        } else {
            Ok(child.wait_with_output()?)
        }
    }

    /// Run a git command and require exit code 0, returning stdout bytes.
    pub fn run(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        self.run_with_stdin(args, None)
    }

    /// Run a git command with optional stdin bytes and require exit code 0.
    pub fn run_with_stdin(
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
            Self::output(self.build_cmd(args), Some(stdin_bytes), stdout)?,
        )
        .map(drop)
    }

    pub fn run_string(&self, args: &[&str]) -> Result<String, GitError> {
        let bytes = self.run(args)?;
        Ok(String::from_utf8(bytes)?
            .trim_end_matches(['\r', '\n'])
            .to_owned())
    }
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

/// Join a scoped thread, forwarding its panic to the caller.
pub(crate) fn join_scoped<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

/// Encode repo-relative paths as a NUL-separated byte buffer for `-z --stdin`.
pub(crate) fn encode_nul_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    let mut buf = Vec::new();
    for p in paths {
        buf.extend_from_slice(p.as_bytes());
        buf.push(0);
    }
    buf
}
