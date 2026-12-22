use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::{Git, GitError, join_scoped};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedState {
    FullyStaged,
    PartiallyStaged,
}

/// A single staged entry discovered from `git status --porcelain=v1 -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFile {
    /// Forward-slash normalized path relative to `repo_root`.
    pub repo_path: String,
    /// Absolute path on disk.
    pub abs_path: PathBuf,
    /// Path relative to `RunOptions::cwd` (forward-slash normalized).
    pub cwd_rel_path: String,
    pub state: StagedState,
}

#[derive(Debug, Clone)]
pub struct RepoSnapshot {
    pub repo_root: PathBuf,
    pub git_dir: PathBuf,
    /// Effective index file path (honors `GIT_INDEX_FILE` during `git commit -a` / `--only`).
    pub index_file: PathBuf,
    /// Set when `GIT_INDEX_FILE` was inherited from the environment so child `git`
    /// commands launched with `current_dir(repo_root)` keep targeting the exact same index.
    pub explicit_index_env: Option<PathBuf>,
    pub has_head: bool,
    /// Partially staged files, including any that the `MERGE_HEAD` filter removed from
    /// `staged_files`: their unstaged edits are hidden from tasks either way.
    pub partially_staged: Vec<String>,
    /// Commit `HEAD` resolved to during inspection. Backups use this OID rather than the name
    /// `HEAD`, so every backup commit shares one base even if `HEAD` moves mid-run.
    pub head_oid: Option<String>,
    pub in_merge_or_rebase: bool,
    /// Staged files that exist in the index (excludes staged deletions).
    pub staged_files: Vec<StagedFile>,
    /// All tracked files with unstaged working-tree edits or deletions (includes partially staged).
    pub unstaged_tracked: Vec<String>,
    /// Tracked files currently deleted in the working tree (`AD`, `MD`, ` D`).
    pub worktree_deleted: Vec<String>,
    /// Intent-to-add files (`git add -N`, porcelain ` A`) that `read-tree --reset` would strip.
    pub intent_to_add: Vec<String>,
    /// Untracked non-ignored files (`??`) present before the run. Only collected for `--hide-all`:
    /// finding them walks every directory, the slowest part of inspecting a large repository.
    pub untracked_files: Vec<String>,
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
/// Runs inside one process (an embedding host such as `vite-plus`) are also excluded through a
/// process-wide registry, because NFS emulates `flock` with per-process POSIX locks that never
/// conflict within a process.
#[derive(Debug)]
pub struct RepoLock {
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
    pub fn acquire(git_dir: &Path) -> Result<Self, GitError> {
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
pub const LOCK_FILE_NAME: &str = "staged.lock";
/// File name of the fallback lock marker inside `git_dir`, used only where advisory locks fail.
pub const MARKER_FILE_NAME: &str = "staged.lock.pid";

/// Resolve `repo_root` and `git_dir` without mutating repository state.
pub fn resolve_repo_paths(search_dir: &Path) -> Result<(PathBuf, PathBuf), GitError> {
    let probe = Git::new(search_dir);
    let rev = probe
        .run_string(&[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
        ])
        .map_err(|_| GitError::NotARepo)?;

    let mut lines = rev.lines();
    let repo_root = PathBuf::from(lines.next().ok_or(GitError::NotARepo)?);
    let git_dir = PathBuf::from(lines.next().ok_or(GitError::NotARepo)?);
    Ok((repo_root, git_dir))
}

/// Inspect repository layout and staged/unstaged status without mutating anything.
/// Callers should hold a [`RepoLock`] for `git_dir` before invoking this so concurrent
/// runs cannot observe a transiently hidden worktree. `include_untracked` also collects
/// [`RepoSnapshot::untracked_files`].
pub fn inspect_repo_locked(
    repo_root: PathBuf,
    git_dir: PathBuf,
    cwd: &Path,
    diff_filter: Option<&str>,
    include_untracked: bool,
) -> Result<RepoSnapshot, GitError> {
    let (index_file, explicit_index_env) = resolve_index_file(&git_dir, &repo_root);

    let mut git = Git::new(&repo_root);
    if let Some(ref idx) = explicit_index_env {
        git = git.with_index(idx);
    }

    let in_merge_or_rebase = [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "rebase-merge",
        "rebase-apply",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists());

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
        let status = git.run(&[
            "status",
            "--porcelain=v1",
            "-z",
            if include_untracked { "-uall" } else { "-uno" },
            "--no-renames",
            "--ignore-submodules=all",
        ]);
        (join_scoped(head), status, join_scoped(modes))
    });
    let head_oid = head_oid?;
    let raw_status = raw_status?;

    let canonical_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canonical_root = fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());

    let mut parsed = parse_porcelain_z(&raw_status, &repo_root, &canonical_root, &canonical_cwd)?;
    let partially_staged = parsed.partially_staged;

    // Authoritatively filter staged files by their Git index mode (excluding `120000` symlinks
    // and `160000` submodules, even for `AD`/`MD`/`AT`/`MT`/`TT` or Windows `core.symlinks=false`),
    // and apply `--diff-filter` when supplied.
    if !parsed.staged_files.is_empty() {
        let allowed: std::collections::HashSet<String> =
            if diff_filter.is_some() || head_oid.is_some() {
                parse_git_diff_raw_z(&raw_modes?)?.into_iter().collect()
            } else {
                let raw = git.run(&["ls-files", "--full-name", "--stage", "-z"])?;
                parse_ls_files_regular_stage_z(&raw)?
            };
        parsed
            .staged_files
            .retain(|file| allowed.contains(&file.repo_path));
    }

    // While a merge is in progress, run tasks only on files that also differ from MERGE_HEAD,
    // like lint-staged: a file taken unchanged from the merged branch was checked there.
    if !parsed.staged_files.is_empty() && git_dir.join("MERGE_HEAD").is_file() {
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
        let changed: std::collections::HashSet<&[u8]> = raw
            .split(|&b| b == 0)
            .filter(|path| !path.is_empty())
            .collect();
        parsed
            .staged_files
            .retain(|file| changed.contains(file.repo_path.as_bytes()));
    }

    Ok(RepoSnapshot {
        repo_root,
        git_dir,
        index_file,
        explicit_index_env,
        has_head: head_oid.is_some(),
        partially_staged,
        head_oid,
        in_merge_or_rebase,
        staged_files: parsed.staged_files,
        unstaged_tracked: parsed.unstaged_tracked,
        worktree_deleted: parsed.worktree_deleted,
        intent_to_add: parsed.intent_to_add,
        untracked_files: parsed.untracked_files,
    })
}

/// Inspect all files tracked in the Git index (`--all` mode, matching `lint-staged --all`).
/// Excludes submodules (`160000`) and symlinks (`120000`), and fails on unmerged entries.
pub fn inspect_all_locked(
    repo_root: PathBuf,
    git_dir: PathBuf,
    cwd: &Path,
) -> Result<RepoSnapshot, GitError> {
    let (index_file, explicit_index_env) = resolve_index_file(&git_dir, &repo_root);
    let mut git = Git::new(&repo_root);
    if let Some(ref idx) = explicit_index_env {
        git = git.with_index(idx);
    }

    let head_oid = resolve_head(&git)?;
    let raw = git.run(&["ls-files", "--full-name", "--stage", "-z"])?;

    let canonical_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canonical_root = fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());

    let mut staged_files = Vec::new();
    let mut unmerged = Vec::new();
    for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = std::str::from_utf8(&entry[..tab]).unwrap_or("");
        let mut parts = meta.split_whitespace();
        let mode = parts.next().unwrap_or("");
        let _oid = parts.next();
        let stage = parts.next().unwrap_or("0");
        let repo_path = String::from_utf8(entry[tab + 1..].to_vec())?;
        if stage != "0" {
            if !unmerged.contains(&repo_path) {
                unmerged.push(repo_path);
            }
            continue;
        }
        if mode == "160000" || mode == "120000" {
            continue;
        }
        let abs_path = repo_root.join(&repo_path);
        // Skip tracked files currently deleted in the working tree so tasks do not fail with ENOENT.
        if fs::symlink_metadata(&abs_path).is_err() {
            continue;
        }
        let canonical_abs = canonical_root.join(&repo_path);
        let cwd_rel_path = relative_slash_path(&canonical_abs, &canonical_cwd);
        staged_files.push(StagedFile {
            repo_path,
            abs_path,
            cwd_rel_path,
            state: StagedState::FullyStaged,
        });
    }

    if !unmerged.is_empty() {
        return Err(GitError::UnmergedEntries(unmerged));
    }

    Ok(RepoSnapshot {
        repo_root,
        git_dir,
        index_file,
        explicit_index_env,
        has_head: head_oid.is_some(),
        partially_staged: Vec::new(),
        head_oid,
        in_merge_or_rebase: false,
        staged_files,
        unstaged_tracked: Vec::new(),
        worktree_deleted: Vec::new(),
        intent_to_add: Vec::new(),
        untracked_files: Vec::new(),
    })
}

/// Inspect files changed in a `--diff <spec>` range (e.g. `origin/main...HEAD`) instead of the
/// Git index. Matches `lint-staged --diff` and `--diff-filter` (default `ACMR`).
pub fn inspect_diff_locked(
    repo_root: PathBuf,
    git_dir: PathBuf,
    cwd: &Path,
    diff_args: &[String],
    diff_filter: &str,
) -> Result<RepoSnapshot, GitError> {
    let (index_file, explicit_index_env) = resolve_index_file(&git_dir, &repo_root);
    let mut git = Git::new(&repo_root);
    if let Some(ref idx) = explicit_index_env {
        git = git.with_index(idx);
    }

    let head_oid = resolve_head(&git)?;

    let filter_flag = format!("--diff-filter={}", diff_filter.trim());
    let mut args: Vec<&str> = vec!["diff", "--raw", "-z", &filter_flag];
    args.extend(diff_args.iter().map(String::as_str));
    let raw = git.run(&args)?;

    let canonical_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canonical_root = fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());

    let mut staged_files = Vec::new();
    for repo_path in parse_git_diff_raw_z(&raw)? {
        let abs_path = repo_root.join(&repo_path);
        let canonical_abs = canonical_root.join(&repo_path);
        let cwd_rel_path = relative_slash_path(&canonical_abs, &canonical_cwd);
        staged_files.push(StagedFile {
            repo_path,
            abs_path,
            cwd_rel_path,
            state: StagedState::FullyStaged,
        });
    }

    Ok(RepoSnapshot {
        repo_root,
        git_dir,
        index_file,
        explicit_index_env,
        has_head: head_oid.is_some(),
        partially_staged: Vec::new(),
        head_oid,
        in_merge_or_rebase: false,
        staged_files,
        unstaged_tracked: Vec::new(),
        worktree_deleted: Vec::new(),
        intent_to_add: Vec::new(),
        untracked_files: Vec::new(),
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

/// Parse `git ls-files --full-name --stage -z` output into the set of regular (non-symlink,
/// non-submodule) index paths, used on initial commits with no `HEAD`.
fn parse_ls_files_regular_stage_z(
    raw: &[u8],
) -> Result<std::collections::HashSet<String>, GitError> {
    let mut paths = std::collections::HashSet::new();
    for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = std::str::from_utf8(&entry[..tab]).unwrap_or("");
        let mode = meta.split_whitespace().next().unwrap_or("");
        if mode == "160000" || mode == "120000" {
            continue;
        }
        paths.insert(String::from_utf8(entry[tab + 1..].to_vec())?);
    }
    Ok(paths)
}

/// Convenience helper that resolves repo paths and inspects without acquiring a lock
/// (useful for read-only inspection or unit tests).
pub fn inspect_repo(search_dir: &Path, cwd: &Path) -> Result<RepoSnapshot, GitError> {
    let (repo_root, git_dir) = resolve_repo_paths(search_dir)?;
    inspect_repo_locked(repo_root, git_dir, cwd, None, true)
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

struct ParsedStatus {
    staged_files: Vec<StagedFile>,
    partially_staged: Vec<String>,
    unstaged_tracked: Vec<String>,
    worktree_deleted: Vec<String>,
    intent_to_add: Vec<String>,
    untracked_files: Vec<String>,
}

fn parse_porcelain_z(
    raw: &[u8],
    repo_root: &Path,
    canonical_root: &Path,
    canonical_cwd: &Path,
) -> Result<ParsedStatus, GitError> {
    let mut staged_files = Vec::new();
    let mut partially_staged = Vec::new();
    let mut unstaged_tracked = Vec::new();
    let mut worktree_deleted = Vec::new();
    let mut intent_to_add = Vec::new();
    let mut untracked_files = Vec::new();
    let mut unmerged = Vec::new();

    let mut iter = raw.split(|&b| b == 0).filter(|entry| !entry.is_empty());

    while let Some(entry) = iter.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let repo_path = String::from_utf8(entry[3..].to_vec())?;

        // In porcelain v1 -z, renames/copies emit a second NUL-terminated original path.
        if matches!(x, b'R' | b'C') {
            let _orig_path = iter.next();
        }

        // Record untracked non-ignored files for `--hide-all` (skip nested git repos ending with
        // `/` and directory entries); skip ignored files.
        if (x, y) == (b'?', b'?') {
            if !repo_path.ends_with('/') {
                untracked_files.push(repo_path);
            }
            continue;
        }
        if (x, y) == (b'!', b'!') {
            continue;
        }

        // Unmerged index states block `git write-tree`; fail cleanly before mutating anything.
        if x == b'U' || y == b'U' || (x == b'A' && y == b'A') || (x == b'D' && y == b'D') {
            unmerged.push(repo_path);
            continue;
        }

        // Intent-to-add (`git add -N`): empty index placeholder with untracked worktree content.
        if x == b' ' && y == b'A' {
            intent_to_add.push(repo_path);
            continue;
        }

        let staged_present = matches!(x, b'M' | b'A' | b'R' | b'C' | b'T');
        let unstaged_modified = matches!(y, b'M' | b'T');
        let unstaged_deleted = y == b'D';

        if staged_present {
            let state = if unstaged_modified || unstaged_deleted {
                partially_staged.push(repo_path.clone());
                StagedState::PartiallyStaged
            } else {
                StagedState::FullyStaged
            };
            let abs_path = repo_root.join(&repo_path);
            let canonical_abs = canonical_root.join(&repo_path);
            let cwd_rel_path = relative_slash_path(&canonical_abs, canonical_cwd);
            staged_files.push(StagedFile {
                repo_path: repo_path.clone(),
                abs_path,
                cwd_rel_path,
                state,
            });
        }

        if unstaged_modified || unstaged_deleted {
            unstaged_tracked.push(repo_path.clone());
        }
        if unstaged_deleted {
            worktree_deleted.push(repo_path);
        }
    }

    if !unmerged.is_empty() {
        return Err(GitError::UnmergedEntries(unmerged));
    }

    Ok(ParsedStatus {
        staged_files,
        partially_staged,
        unstaged_tracked,
        worktree_deleted,
        intent_to_add,
        untracked_files,
    })
}

/// Compute a forward-slash relative path from `base` to `target`.
pub(crate) fn relative_slash_path(target: &Path, base: &Path) -> String {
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
}
