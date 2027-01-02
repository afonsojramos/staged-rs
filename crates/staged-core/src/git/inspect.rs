use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::{Git, GitError, join_scoped};

/// Whether a selected file also has unstaged working-tree edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StagedState {
    /// Index and working tree match (no unstaged modifications on disk).
    FullyStaged,
    /// File has both staged changes in the index and additional unstaged changes on disk.
    PartiallyStaged,
}

/// A single staged entry discovered from `git status --porcelain=v1 -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StagedFile {
    /// Forward-slash normalized path relative to `repo_root`.
    pub repo_path: String,
    /// Absolute path on disk.
    pub abs_path: PathBuf,
    /// Path relative to `RunOptions::cwd` (forward-slash normalized).
    pub cwd_rel_path: String,
    /// Whether the file also has unstaged changes on disk.
    pub state: StagedState,
}

impl StagedFile {
    /// A fully staged file. `repo_path` is relative to `repo_root`, with forward slashes.
    pub fn new(repo_root: &Path, cwd: &Path, repo_path: impl Into<String>) -> Self {
        Paths::new(repo_root, cwd).file(repo_path.into(), StagedState::FullyStaged)
    }
}

/// The repository before the run.
#[derive(Debug, Clone)]
pub(crate) struct RepoSnapshot {
    pub repo_root: PathBuf,
    pub canonical_root: PathBuf,
    pub git_dir: PathBuf,
    /// Effective index file path (honors `GIT_INDEX_FILE` during `git commit -a` / `--only`).
    pub index_file: PathBuf,
    /// Set when `GIT_INDEX_FILE` was inherited from the environment so child `git`
    /// commands launched with `current_dir(repo_root)` keep targeting the exact same index.
    pub explicit_index_env: Option<PathBuf>,
    /// Commit `HEAD` resolved to during inspection. Backups use this OID rather than the name
    /// `HEAD`, so every backup commit shares one base even if `HEAD` moves mid-run.
    pub head_oid: Option<String>,
    pub in_merge_or_rebase: bool,
    pub status: Status,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Status {
    /// The files to check. Staged deletions are only among them when `--diff-filter` asks for them.
    pub staged_files: Vec<StagedFile>,
    /// Partially staged files, including any that the `MERGE_HEAD` filter removed from
    /// `staged_files`: their unstaged edits are hidden from tasks either way.
    pub partially_staged: Vec<String>,
    /// All tracked files with unstaged working-tree edits or deletions (includes partially staged).
    pub unstaged_tracked: Vec<String>,
    /// Tracked files currently deleted in the working tree (`AD`, `MD`, ` D`).
    pub worktree_deleted: Vec<String>,
    /// Intent-to-add files (`git add -N`, porcelain ` A`) that `read-tree --reset` would strip.
    pub intent_to_add: Vec<String>,
    /// Untracked non-ignored files (`??`) present before the run. Only collected for `--hide-all`:
    /// finding them walks every directory, the slowest part of inspecting a large repository.
    pub untracked_files: Vec<String>,
    /// Files with conflicts that nobody resolved. Only `--diff` accepts them, because it can check
    /// other files. Git can neither back up nor hide anything next to such a file.
    pub unmerged: Vec<String>,
    /// Every file with a staged change, also a deletion.
    pub staged: HashSet<String>,
    /// Files whose deletion is staged, and that are not on disk either.
    pub gone: Vec<String>,
    /// Files whose deletion is staged, and that the user kept on disk (`git rm --cached`). Git
    /// has their content nowhere.
    pub kept: Vec<String>,
    /// Raw repo-relative byte paths of pre-existing unrelated unstaged tracked files whose names
    /// are not valid UTF-8 and will neither be staged nor hidden by this run.
    pub ignored_non_utf8_unstaged: Vec<Vec<u8>>,
    /// Subset of [`Self::ignored_non_utf8_unstaged`] that were deleted in the working tree (` D`)
    /// before the run started.
    pub ignored_non_utf8_deleted: Vec<Vec<u8>>,
    /// Subset of [`Self::ignored_non_utf8_unstaged`] that were intent-to-add (` A`) before the
    /// run started.
    pub ignored_non_utf8_intent_to_add: Vec<Vec<u8>>,
}

impl Status {
    /// Fails cleanly when `git write-tree` would fail, before anything changes.
    pub(crate) fn merged(self) -> Result<Self, GitError> {
        if self.unmerged.is_empty() {
            Ok(self)
        } else {
            Err(GitError::UnmergedEntries(self.unmerged))
        }
    }
}

/// Exclusive per-worktree run lock on `<git_dir>/staged.lock`.
///
/// The lock is an OS advisory lock (`flock` on Unix, `LockFileEx` on Windows) held on an open
/// handle, not the existence of the file:
///
/// - The kernel releases it when the holder exits for any reason (including `SIGKILL` or a
///   crash), so there is no staleness heuristic. PID checks misfire when a PID is reused, and
///   cannot work on Windows at all.
/// - The file is never deleted. Unlinking a lock file opens a window where one process locks the
///   unlinked inode while another creates and locks a fresh file, so both believe they own it.
///
/// `git_dir` is per worktree, so runs in sibling worktrees never contend for this lock; they share
/// only the object database and `refs/`, which backups touch through unique ref names.
///
/// Runs inside one process (an embedding host) are also excluded through a
/// process-wide registry, because NFS emulates `flock` with per-process POSIX locks that never
/// conflict within a process.
#[derive(Debug)]
pub(crate) struct RepoLock {
    // Field order is drop order: release the OS lock before the in-process registration.
    held: Held,
    _registration: InProcessRegistration,
}

#[derive(Debug)]
enum Held {
    /// Advisory lock on the persistent lock file, explicitly unlocked on drop.
    Os(File),
    /// Fallback for filesystems without working advisory locks: an exclusively created marker
    /// file, deleted on release.
    Marker(PathBuf),
}

impl Drop for Held {
    fn drop(&mut self) {
        match self {
            Self::Os(file) => {
                // Explicitly unlock before closing the descriptor: on Unix a concurrent thread
                // between `fork()` and `exec()` transiently inherits the open file description
                // even with `O_CLOEXEC`, which can keep an `flock` held across `close()` alone.
                let _ = file.unlock();
            }
            Self::Marker(path) => {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl RepoLock {
    pub(crate) fn acquire(git_dir: &Path) -> Result<Self, GitError> {
        let path = git_dir.join(LOCK_FILE_NAME);
        let registration = InProcessRegistration::claim(git_dir, &path)?;

        let (mut file, writable) = open_lock_file(&path)?;
        let held = match try_lock_briefly(&file) {
            Ok(()) => {
                if writable {
                    // Record the holder for humans inspecting the file; correctness never reads it.
                    let _ = file.set_len(0);
                    let _ = writeln!(file, "pid={}", std::process::id());
                }
                Held::Os(file)
            }
            Err(TryLockError::WouldBlock) => return Err(GitError::AlreadyLocked(path)),
            // Advisory locks are unavailable here: `ENOLCK` on NFS without a lock manager,
            // `EOPNOTSUPP` on some FUSE and WebDAV mounts. Exclude runs with a marker file instead
            // of running unlocked.
            Err(TryLockError::Error(_)) => acquire_marker(git_dir)?,
        };
        Ok(Self {
            held,
            _registration: registration,
        })
    }

    /// The lock as an output for a child process, which then holds it too. Releasing the lock
    /// normally releases it for the child as well, so a child only keeps it when this process is
    /// killed. `None` where children cannot share it: with a marker file, and on Windows, where a
    /// lock belongs to one process.
    pub(crate) fn inheritable(&self) -> Option<Stdio> {
        match &self.held {
            Held::Os(file) if cfg!(unix) => file.try_clone().ok().map(Stdio::from),
            Held::Os(_) | Held::Marker(_) => None,
        }
    }
}

/// Wait a moment for a lock that is about to be free: a run that is ending, or a Git command that
/// still changes files for a killed run.
fn try_lock_briefly(file: &File) -> Result<(), TryLockError> {
    const PATIENCE: Duration = Duration::from_millis(500);
    let deadline = Instant::now() + PATIENCE;
    loop {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Open the persistent lock file, creating it on first use.
///
/// The file outlives every run, so it may belong to another user (for example after
/// `sudo git commit`). Advisory locks need no write access, so a read-only handle works then.
fn open_lock_file(path: &Path) -> Result<(File, bool), GitError> {
    let unavailable = |source| GitError::LockUnavailable {
        path: path.to_path_buf(),
        source,
    };
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => Ok((file, true)),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => File::open(path)
            .map(|file| (file, false))
            .map_err(unavailable),
        Err(err) => Err(unavailable(err)),
    }
}

/// Lock with an exclusively created marker file. A crashed run leaves the marker behind, and on
/// a network filesystem its holder may live on another host, so a PID check cannot tell whether
/// it is stale. The error names the file so the user can delete it.
fn acquire_marker(git_dir: &Path) -> Result<Held, GitError> {
    let marker = git_dir.join(MARKER_FILE_NAME);
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
    {
        Ok(mut file) => {
            let _ = writeln!(file, "pid={}", std::process::id());
            Ok(Held::Marker(marker))
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            Err(GitError::LockMarkerExists(marker))
        }
        Err(source) => Err(GitError::LockUnavailable {
            path: marker,
            source,
        }),
    }
}

/// Git dirs locked by runs in this process, keyed by canonical path so different spellings of
/// one git dir collide.
static LOCKED_IN_PROCESS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[derive(Debug)]
struct InProcessRegistration(PathBuf);

impl InProcessRegistration {
    fn claim(git_dir: &Path, lock_path: &Path) -> Result<Self, GitError> {
        let key = fs::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
        let mut locked = LOCKED_IN_PROCESS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if locked.contains(&key) {
            return Err(GitError::AlreadyLocked(lock_path.to_path_buf()));
        }
        locked.push(key.clone());
        Ok(Self(key))
    }
}

impl Drop for InProcessRegistration {
    fn drop(&mut self) {
        let mut locked = LOCKED_IN_PROCESS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        locked.retain(|key| key != &self.0);
    }
}

/// File name of the per-worktree run lock inside `git_dir`.
pub(crate) const LOCK_FILE_NAME: &str = "staged.lock";
/// File name of the fallback lock marker inside `git_dir`, used only where advisory locks fail.
pub(crate) const MARKER_FILE_NAME: &str = "staged.lock.pid";

/// Resolve `repo_root` and `git_dir` without mutating repository state.
pub(crate) fn resolve_repo_paths(search_dir: &Path) -> Result<(PathBuf, PathBuf), GitError> {
    let probe = Git::new(search_dir).with_c_locale();
    let rev = probe
        .run_string(&[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
        ])
        .map_err(|err| match err {
            GitError::CommandFailed { stderr, code, cmd } => {
                let lower = stderr.to_ascii_lowercase();
                if lower.contains("not a git repository")
                    || lower.contains("must be run in a work tree")
                {
                    GitError::NotARepo
                } else if lower.contains("unknown option") && lower.contains("path-format") {
                    GitError::CommandFailed {
                        cmd,
                        code,
                        stderr: format!(
                            "{stderr} (staged requires Git 2.32.0 or later with `--path-format=absolute`)"
                        ),
                    }
                } else {
                    GitError::CommandFailed { cmd, code, stderr }
                }
            }
            other => other,
        })?;

    let mut lines = rev.lines();
    let repo_root = PathBuf::from(lines.next().ok_or(GitError::NotARepo)?);
    let git_dir = PathBuf::from(lines.next().ok_or(GitError::NotARepo)?);
    Ok((repo_root, git_dir))
}

fn is_in_merge_or_rebase(git_dir: &Path) -> bool {
    [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "rebase-merge",
        "rebase-apply",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists())
}

/// Turns the paths that Git prints into [`StagedFile`]s.
struct Paths<'a> {
    repo_root: &'a Path,
    canonical_root: PathBuf,
    canonical_cwd: PathBuf,
}

impl<'a> Paths<'a> {
    fn new(repo_root: &'a Path, cwd: &Path) -> Self {
        // With only one of them resolved, a link in the other would make them unrelated.
        let resolved =
            fs::canonicalize(repo_root).and_then(|root| Ok((root, fs::canonicalize(cwd)?)));
        let (canonical_root, canonical_cwd) =
            resolved.unwrap_or_else(|_| (repo_root.to_path_buf(), cwd.to_path_buf()));
        Self {
            repo_root,
            canonical_root,
            canonical_cwd,
        }
    }

    fn file(&self, repo_path: String, state: StagedState) -> StagedFile {
        StagedFile {
            abs_path: self.repo_root.join(&repo_path),
            cwd_rel_path: relative_slash_path(
                &self.canonical_root.join(&repo_path),
                &self.canonical_cwd,
            ),
            repo_path,
            state,
        }
    }
}

fn read_status(git: &Git, include_untracked: bool) -> Result<Vec<u8>, GitError> {
    git.run(&[
        "status",
        "--porcelain=v1",
        "-z",
        if include_untracked { "-uall" } else { "-uno" },
        "--no-renames",
        "--ignore-submodules=all",
    ])
}

/// Read what is staged and what is not, without changing anything. The caller holds the [`RepoLock`]
/// of `git_dir`, so that no other run hides files in the meantime. `include_untracked` also collects
/// [`Status::untracked_files`].
pub(crate) fn inspect_staged(
    repo_root: PathBuf,
    git_dir: PathBuf,
    cwd: &Path,
    diff_filter: Option<&str>,
    hide_all_unstaged: bool,
    include_untracked: bool,
    no_optional_locks: bool,
) -> Result<RepoSnapshot, GitError> {
    let (index_file, explicit_index_env) = resolve_index_file(&git_dir, &repo_root);

    let mut git = Git::for_repo(&repo_root, &git_dir);
    if let Some(ref idx) = explicit_index_env {
        git = git.with_index(idx);
    }
    if no_optional_locks {
        git = git.with_no_optional_locks();
    }

    // Three independent reads, so run them at once. The staged modes are needed only when files
    // are staged and `HEAD` exists; reading them early costs nothing otherwise.
    let (head_oid, raw_status, raw_modes) = thread::scope(|scope| {
        let head = scope.spawn(|| resolve_head(&git));
        let modes = scope.spawn(|| {
            if let Some(filter) = diff_filter {
                let filter_flag = format!("--diff-filter={}", filter.trim());
                git.run(&["diff", "--staged", &filter_flag, "--raw", "-z"])
            } else {
                git.run(&["diff", "--cached", "--raw", "-z", "--no-renames"])
            }
        });
        let status = read_status(&git, include_untracked);
        (join_scoped(head), status, join_scoped(modes))
    });
    let head_oid = head_oid?;

    // Without a filter, a staged deletion leaves nothing to check.
    let with_deleted = diff_filter.is_some();
    let mut status = parse_porcelain_z(
        &raw_status?,
        &Paths::new(&repo_root, cwd),
        with_deleted,
        hide_all_unstaged,
        include_untracked,
    )?
    .merged()?;

    // Authoritatively filter staged files by their Git index mode (excluding `120000` symlinks
    // and `160000` submodules, even for `AD`/`MD`/`AT`/`MT`/`TT` or Windows `core.symlinks=false`),
    // and apply `--diff-filter` when supplied.
    if !status.staged_files.is_empty() {
        let allowed: HashSet<String> = if diff_filter.is_some() || head_oid.is_some() {
            parse_git_diff_raw_z(&raw_modes?)?.into_iter().collect()
        } else {
            let raw = git.run(&["ls-files", "--full-name", "--stage", "-z"])?;
            let staged_raw: HashSet<&[u8]> = status
                .staged_files
                .iter()
                .map(|file| file.repo_path.as_bytes())
                .collect();
            parse_ls_files_regular_stage_z_filtered(&raw, Some(&staged_raw))?
                .into_iter()
                .collect()
        };
        status
            .staged_files
            .retain(|file| allowed.contains(&file.repo_path));
    }

    // While a merge is in progress, run tasks only on files that also differ from MERGE_HEAD,
    // like lint-staged: a file taken unchanged from the merged branch was checked there.
    if !status.staged_files.is_empty() && git_dir.join("MERGE_HEAD").is_file() {
        // `--` keeps a file named MERGE_HEAD from making the revision ambiguous.
        let raw = git.run(&[
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
            "MERGE_HEAD",
            "--",
        ])?;
        let changed: HashSet<&[u8]> = raw
            .split(|&b| b == 0)
            .filter(|path| !path.is_empty())
            .collect();
        status
            .staged_files
            .retain(|file| changed.contains(file.repo_path.as_bytes()));
    }

    let canonical_root = fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    Ok(RepoSnapshot {
        in_merge_or_rebase: is_in_merge_or_rebase(&git_dir),
        repo_root,
        canonical_root,
        git_dir,
        index_file,
        explicit_index_env,
        head_oid,
        status,
    })
}

/// Like [`inspect_staged`], but the files to check are all that Git tracks (`--all`), without
/// submodules (`160000`) and symlinks (`120000`).
pub(crate) fn inspect_all(
    repo_root: PathBuf,
    git_dir: PathBuf,
    cwd: &Path,
    hide_all_unstaged: bool,
    include_untracked: bool,
    no_optional_locks: bool,
) -> Result<RepoSnapshot, GitError> {
    let list = ["ls-files", "--full-name", "--stage", "-z"];
    let mut snapshot = inspect_listed(
        repo_root,
        git_dir,
        cwd,
        &list,
        parse_ls_files_regular_stage_z,
        hide_all_unstaged,
        include_untracked,
        no_optional_locks,
    )?;
    snapshot.status = snapshot.status.merged()?;
    // Tasks would fail on a file that is not there. Hiding brings back one that is partially staged.
    snapshot.status.staged_files.retain(|file| {
        file.state == StagedState::PartiallyStaged || fs::symlink_metadata(&file.abs_path).is_ok()
    });
    Ok(snapshot)
}

/// Like [`inspect_staged`], but the files to check are those that changed in a range, for example
/// `origin/main...HEAD` (`--diff`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn inspect_diff(
    repo_root: PathBuf,
    git_dir: PathBuf,
    cwd: &Path,
    diff_args: &[String],
    diff_filter: &str,
    hide_all_unstaged: bool,
    include_untracked: bool,
    no_optional_locks: bool,
) -> Result<RepoSnapshot, GitError> {
    let filter_flag = format!("--diff-filter={}", diff_filter.trim());
    let mut args: Vec<&str> = vec!["diff", "--raw", "-z", &filter_flag];
    args.extend(diff_args.iter().map(String::as_str));
    inspect_listed(
        repo_root,
        git_dir,
        cwd,
        &args,
        parse_git_diff_raw_z,
        hide_all_unstaged,
        include_untracked,
        no_optional_locks,
    )
}

/// Inspect the repository, with the files that the Git command `list` prints.
#[allow(clippy::too_many_arguments)]
fn inspect_listed(
    repo_root: PathBuf,
    git_dir: PathBuf,
    cwd: &Path,
    list: &[&str],
    parse: impl Fn(&[u8]) -> Result<Vec<String>, GitError>,
    hide_all_unstaged: bool,
    include_untracked: bool,
    no_optional_locks: bool,
) -> Result<RepoSnapshot, GitError> {
    let (index_file, explicit_index_env) = resolve_index_file(&git_dir, &repo_root);
    let mut git = Git::for_repo(&repo_root, &git_dir);
    if let Some(ref idx) = explicit_index_env {
        git = git.with_index(idx);
    }
    if no_optional_locks {
        git = git.with_no_optional_locks();
    }

    let (head_oid, raw_status, raw_files) = thread::scope(|scope| {
        let head = scope.spawn(|| resolve_head(&git));
        let files = scope.spawn(|| git.run(list));
        let status = read_status(&git, include_untracked);
        (join_scoped(head), status, join_scoped(files))
    });
    let head_oid = head_oid?;
    let paths = Paths::new(&repo_root, cwd);
    let mut status = parse_porcelain_z(
        &raw_status?,
        &paths,
        false,
        hide_all_unstaged,
        include_untracked,
    )?;

    let partial: HashSet<&str> = status.partially_staged.iter().map(String::as_str).collect();
    let files = parse(&raw_files?)?
        .into_iter()
        .map(|repo_path| {
            let state = if partial.contains(repo_path.as_str()) {
                StagedState::PartiallyStaged
            } else {
                StagedState::FullyStaged
            };
            paths.file(repo_path, state)
        })
        // A task that gets a directory would work on files that nobody meant.
        .filter(|file| file.state == StagedState::PartiallyStaged || !file.abs_path.is_dir())
        .collect();
    status.staged_files = files;

    let canonical_root = fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    Ok(RepoSnapshot {
        in_merge_or_rebase: is_in_merge_or_rebase(&git_dir),
        repo_root,
        canonical_root,
        git_dir,
        index_file,
        explicit_index_env,
        head_oid,
        status,
    })
}

/// Parse `git diff --raw -z` output, returning destination repo-relative paths while
/// filtering out submodules (`160000`) and symlinks (`120000`), including deleted ones.
fn parse_git_diff_raw_z(raw: &[u8]) -> Result<Vec<String>, GitError> {
    let mut paths = Vec::new();
    let mut iter = raw.split(|&b| b == 0).filter(|entry| !entry.is_empty());

    while let Some(header_bytes) = iter.next() {
        let header = std::str::from_utf8(header_bytes).unwrap_or("");
        let Some(rest) = header.strip_prefix(':') else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let src_mode = parts.next().unwrap_or("");
        let dst_mode = parts.next().unwrap_or("");
        let _src_oid = parts.next();
        let _dst_oid = parts.next();
        let status = parts.next().unwrap_or("");

        let Some(src_bytes) = iter.next() else {
            break;
        };
        let target_bytes = if status.starts_with('R') || status.starts_with('C') {
            match iter.next() {
                Some(dst_bytes) => dst_bytes,
                None => break,
            }
        } else {
            src_bytes
        };

        let is_non_regular = matches!(dst_mode, "160000" | "120000")
            || (dst_mode == "000000" && matches!(src_mode, "160000" | "120000"));
        if is_non_regular {
            continue;
        }
        paths.push(String::from_utf8(target_bytes.to_vec())?);
    }

    Ok(paths)
}

/// Parse `git ls-files --full-name --stage -z` output into the regular (non-symlink,
/// non-submodule) index paths.
fn parse_ls_files_regular_stage_z(raw: &[u8]) -> Result<Vec<String>, GitError> {
    parse_ls_files_regular_stage_z_filtered(raw, None)
}

/// Like [`parse_ls_files_regular_stage_z`], optionally restricting decoding to paths in
/// `only_raw` so unrelated raw entries (such as non-UTF-8 intent-to-add placeholders on an
/// initial commit) are skipped before UTF-8 validation.
fn parse_ls_files_regular_stage_z_filtered(
    raw: &[u8],
    only_raw: Option<&HashSet<&[u8]>>,
) -> Result<Vec<String>, GitError> {
    let mut paths = Vec::new();
    for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let raw_path = &entry[tab + 1..];
        if let Some(allowed) = only_raw
            && !allowed.contains(raw_path)
        {
            continue;
        }
        let meta = std::str::from_utf8(&entry[..tab]).unwrap_or("");
        let mode = meta.split_whitespace().next().unwrap_or("");
        if mode == "160000" || mode == "120000" {
            continue;
        }
        paths.push(String::from_utf8(raw_path.to_vec())?);
    }
    Ok(paths)
}

fn resolve_head(git: &Git) -> Result<Option<String>, GitError> {
    let out = git.raw(&["rev-parse", "--verify", "-q", "HEAD"], None)?;
    if !out.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8(out.stdout)?.trim().to_owned();
    Ok((!oid.is_empty()).then_some(oid))
}

pub(crate) fn resolve_index_file(git_dir: &Path, repo_root: &Path) -> (PathBuf, Option<PathBuf>) {
    match std::env::var_os("GIT_INDEX_FILE") {
        Some(p) if !p.is_empty() => {
            let raw = PathBuf::from(p);
            // Git changes to the top of the worktree before it opens the index, so a relative
            // path is relative to `repo_root`, not to our working directory. A plain
            // `git commit` passes `.git/index` to hooks, which may `cd` into a package first.
            let abs = if raw.is_absolute() {
                raw
            } else {
                repo_root.join(raw)
            };
            (abs.clone(), Some(abs))
        }
        _ => (git_dir.join("index"), None),
    }
}

/// `with_deleted` counts a staged deletion as a staged file.
fn parse_porcelain_z(
    raw: &[u8],
    paths: &Paths<'_>,
    with_deleted: bool,
    hide_all_unstaged: bool,
    include_untracked: bool,
) -> Result<Status, GitError> {
    let mut status = Status::default();
    let mut iter = raw.split(|&b| b == 0).filter(|entry| !entry.is_empty());

    while let Some(entry) = iter.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let raw_path = &entry[3..];

        // In porcelain v1 -z, renames/copies emit a second NUL-terminated original path.
        if matches!(x, b'R' | b'C') {
            let _orig_path = iter.next();
        }

        if (x, y) == (b'!', b'!') {
            continue;
        }

        let is_untracked = (x, y) == (b'?', b'?');
        let is_unmerged =
            x == b'U' || y == b'U' || (x == b'A' && y == b'A') || (x == b'D' && y == b'D');
        let is_unstaged_only = x == b' ' && !is_unmerged;

        // An unrelated unstaged or ignored/untracked non-UTF-8 file that this run will neither
        // stage nor hide must not crash the entire run. Keep its raw path bytes so post-task diff
        // can distinguish pre-existing untouched dirt from new task mutations.
        let repo_path = match String::from_utf8(raw_path.to_vec()) {
            Ok(path) => path,
            Err(err) => {
                if is_untracked && !include_untracked {
                    continue;
                }
                if is_unstaged_only && !hide_all_unstaged {
                    if matches!(y, b'M' | b'T' | b'D' | b'A') {
                        status.ignored_non_utf8_unstaged.push(raw_path.to_vec());
                        if y == b'D' {
                            status.ignored_non_utf8_deleted.push(raw_path.to_vec());
                        } else if y == b'A' {
                            status
                                .ignored_non_utf8_intent_to_add
                                .push(raw_path.to_vec());
                        }
                    }
                    continue;
                }
                return Err(err.into());
            }
        };

        // Record untracked non-ignored files for `--hide-all` (skip nested git repos ending with
        // `/` and directory entries).
        if is_untracked {
            if !repo_path.ends_with('/') {
                status.untracked_files.push(repo_path);
            }
            continue;
        }

        if is_unmerged {
            status.unmerged.push(repo_path);
            continue;
        }

        // Intent-to-add (`git add -N`): empty index placeholder with untracked worktree content.
        if x == b' ' && y == b'A' {
            status.intent_to_add.push(repo_path);
            continue;
        }

        let is_deleted = x == b'D';
        let mut is_directory = false;
        if is_deleted {
            match fs::symlink_metadata(paths.repo_root.join(&repo_path)) {
                Err(_) => status.gone.push(repo_path.clone()),
                Ok(meta) if meta.is_file() || meta.is_symlink() => {
                    status.kept.push(repo_path.clone());
                }
                Ok(meta) => is_directory = meta.is_dir(),
            }
        }
        let is_changed = matches!(x, b'M' | b'A' | b'R' | b'C' | b'T');
        if is_changed || is_deleted {
            status.staged.insert(repo_path.clone());
        }

        // A task that gets a directory would work on files that nobody meant.
        let staged = is_changed || (with_deleted && is_deleted && !is_directory);
        let unstaged_modified = matches!(y, b'M' | b'T');
        let unstaged_deleted = y == b'D';

        if staged {
            let state = if unstaged_modified || unstaged_deleted {
                status.partially_staged.push(repo_path.clone());
                StagedState::PartiallyStaged
            } else {
                StagedState::FullyStaged
            };
            status
                .staged_files
                .push(paths.file(repo_path.clone(), state));
        }

        if unstaged_modified || unstaged_deleted {
            status.unstaged_tracked.push(repo_path.clone());
        }
        if unstaged_deleted {
            status.worktree_deleted.push(repo_path);
        }
    }

    Ok(status)
}

/// Compute a forward-slash relative path from `base` to `target`.
pub fn relative_slash_path(target: &Path, base: &Path) -> String {
    let target_comps: Vec<Component<'_>> = target.components().collect();
    let base_comps: Vec<Component<'_>> = base.components().collect();

    let mut common = 0;
    while common < target_comps.len()
        && common < base_comps.len()
        && target_comps[common] == base_comps[common]
    {
        common += 1;
    }

    let mut parts: Vec<String> = Vec::new();
    for comp in &base_comps[common..] {
        if matches!(comp, Component::Normal(_)) {
            parts.push("..".to_owned());
        }
    }
    for comp in &target_comps[common..] {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => parts.push("..".to_owned()),
            _ => {}
        }
    }

    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("staged-inspect-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn a_staged_file_in_a_missing_directory_has_the_right_path() {
        let dir = scratch_dir("staged-file");
        fs::create_dir(dir.join("real")).unwrap();
        let root = dir.join("link");
        std::os::unix::fs::symlink("real", &root).unwrap();
        let file = StagedFile::new(&root, &root.join("web"), "web/app.ts");
        assert_eq!(file.cwd_rel_path, "app.ts");
        assert_eq!(file.abs_path, root.join("web/app.ts"));
        fs::create_dir(root.join("web")).unwrap();
        assert_eq!(
            StagedFile::new(&root, &root.join("web"), "web/app.ts"),
            file
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_fallback_excludes_and_releases() {
        let dir = scratch_dir("marker");
        let held = acquire_marker(&dir).unwrap();
        assert!(matches!(
            acquire_marker(&dir),
            Err(GitError::LockMarkerExists(_))
        ));
        drop(held);
        assert!(!dir.join(MARKER_FILE_NAME).exists());
        drop(acquire_marker(&dir).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Exercises the registry on its own: on local filesystems a second `flock` in the same
    /// process already fails, which would hide a broken registry.
    #[test]
    fn same_git_dir_is_registered_once_per_process_under_any_spelling() {
        let dir = scratch_dir("in-process");
        fs::create_dir_all(dir.join("sub")).unwrap();
        let lock_path = dir.join(LOCK_FILE_NAME);
        let held = InProcessRegistration::claim(&dir, &lock_path).unwrap();
        let other_spelling = dir.join("sub").join("..");
        assert!(matches!(
            InProcessRegistration::claim(&other_spelling, &lock_path),
            Err(GitError::AlreadyLocked(_))
        ));
        drop(held);
        drop(InProcessRegistration::claim(&other_spelling, &lock_path).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Dropping `Held::Os` must explicitly unlock the OS lock, not rely on closing the last fd.
    /// On Unix a concurrent `fork()` before `exec()` transiently duplicates the open file
    /// description; `try_clone()` models that deterministically.
    #[test]
    fn dropping_os_lock_unlocks_even_with_duplicated_handle() {
        let dir = scratch_dir("dup-unlock");
        let lock_path = dir.join(LOCK_FILE_NAME);
        let (file, _) = open_lock_file(&lock_path).unwrap();
        file.try_lock().unwrap();
        let dup_handle = file.try_clone().unwrap();
        let held = Held::Os(file);

        let independent = File::open(&lock_path).unwrap();
        assert!(matches!(
            independent.try_lock(),
            Err(TryLockError::WouldBlock)
        ));

        drop(held);
        // `dup_handle` is still open (like a child between fork and exec), yet the lock must be
        // released immediately because `Held::drop` called `file.unlock()`.
        independent.try_lock().unwrap();
        let _ = independent.unlock();
        drop(dup_handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_repo_paths_distinguishes_spawn_failure_from_not_a_repo() {
        let dir = scratch_dir("resolve-repo-paths");
        let missing = dir.join("does-not-exist");
        assert!(matches!(
            resolve_repo_paths(&missing),
            Err(GitError::Spawn(_))
        ));
        // A real directory outside any Git repository returns `NotARepo`.
        assert!(matches!(resolve_repo_paths(&dir), Err(GitError::NotARepo)));
        let _ = fs::remove_dir_all(&dir);
    }
}
