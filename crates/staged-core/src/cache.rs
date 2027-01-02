//! Remembers which tasks passed, so a later run can skip them.
//!
//! A task that declares its inputs is remembered by their content; see [`inputs`]. The rest of
//! this module is about tasks that do not ([`CacheMode::All`]), whose result can depend on
//! anything. They are remembered by the state of the whole repository, which mostly helps when a
//! commit is retried.
//!
//! A wrong skip lets a bad commit through, so everything here errs towards running the task:
//!
//! - A task is skipped only when a digest of what it could observe matches a recorded pass: the
//!   index, every visible file on disk, refs, Git configuration, the command, the program file,
//!   the `node_modules` install state, and the environment variables in [`ENV_KEYS`].
//! - Tasks are skipped only when every task that has to run is one that reads. Any other could
//!   change what a skipped task depends on.
//! - Files on disk are identified by their metadata, also when Git calls them unmodified. Git does
//!   not report edits to `assume-unchanged` files, or differences that a filter hides.
//! - The state is captured again after the tasks. A pass is recorded only when nothing changed in
//!   between, because otherwise the task saw something other than the digest describes.
//! - A failure removes an earlier pass, and host callbacks (JavaScript tasks) are never skipped,
//!   because their code and captured state are not visible here.
//! - Entries expire after [`MAX_AGE`], which bounds the effect of inputs nothing here can see:
//!   ignored files, files outside the repository, the network, and the clock.
//!
//! The store is one small text file per worktree, written while the run lock is held. A missing,
//! unreadable, or unwritable store only costs a skip.

pub(crate) mod inputs;
pub(crate) mod plan;

use crate::parallel;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::CancelToken;
use crate::exec::{command_cwd, is_env_key_eq, program_file};
use crate::git::backup::BACKUP_REF_PREFIX;
use crate::git::inspect::RepoSnapshot;
use crate::git::{Git, join_scoped};
use crate::hash::{Sha256, hash_reader};
use crate::resolver::{CommandSpec, ResolvedTask, TaskAction};

/// File name of the store inside `git_dir`.
const STORE_FILE_NAME: &str = "staged-cache";
const STORE_HEADER: &str = "staged-cache 4";
/// Hex length of a SHA-256 digest stored in [`STORE_FILE_NAME`].
const DIGEST_HEX_LEN: usize = 64;
/// How long a recorded pass counts.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// The same for a task that declares its inputs.
const MAX_INPUTS_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Marks the digest of a task that declares its inputs.
const INPUTS_KEY_PREFIX: char = 'i';
/// Recorded passes kept, newest first.
const MAX_ENTRIES: usize = 512;
/// Two writes closer together than this can leave the same file times, because the kernel takes
/// them from a clock that ticks every few milliseconds.
const CLOCK_TICK: Duration = Duration::from_millis(20);
/// Environment variables that commonly change what a tool does or which toolchain version runs.
const ENV_KEYS: [&str; 12] = [
    "PATH",
    "NODE_ENV",
    "NODE_OPTIONS",
    "CI",
    "RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "RUSTUP_TOOLCHAIN",
    "VIRTUAL_ENV",
    "PYTHONPATH",
    "UV_PYTHON",
    "GOFLAGS",
    "GOEXPERIMENT",
];
/// Color settings only change how output looks, and differ between a terminal and an IDE.
const COLOR_KEYS: [&str; 3] = ["FORCE_COLOR", "NO_COLOR", "NODE_DISABLE_COLORS"];
/// Entries in a `node_modules` directory that package managers rewrite on every install.
const INSTALL_MARKERS: [&str; 6] = [
    ".bin",
    ".package-lock.json",
    ".modules.yaml",
    ".yarn-state.yml",
    ".yarn-integrity",
    // With isolated installs, bun writes changed transitive dependencies only here.
    ".bun/node_modules",
];
/// Files in `git_dir` that hold the other side of an operation in progress.
const OPERATION_HEADS: [&str; 3] = ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"];
/// Lists the whole index and all untracked files that are not ignored; see [`parse_listed_file`].
const LIST_FILES: &[&str] = &[
    "ls-files",
    "-z",
    "-t",
    "--stage",
    "--cached",
    "--others",
    "--exclude-standard",
];
/// Lists ignored files and ignored directories without descending into ignored directories.
const LIST_IGNORED: &[&str] = &[
    "ls-files",
    "-z",
    "--others",
    "--ignored",
    "--exclude-standard",
    "--directory",
];

/// Snapshot of `git ls-files` outputs shared across cache queries in one quiescent phase.
pub(crate) struct RepoListing {
    pub listed: Vec<u8>,
    pub ignored: Vec<u8>,
}

impl RepoListing {
    pub(crate) fn capture(git: &Git, cancel: Option<&CancelToken>) -> Option<Self> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return None;
        }
        let (listed, ignored) = thread::scope(|scope| {
            let ignored = scope.spawn(|| git.run_cancellable(LIST_IGNORED, cancel));
            (
                git.run_cancellable(LIST_FILES, cancel),
                join_scoped(ignored),
            )
        });
        let (Ok(listed), Ok(ignored)) = (listed, ignored) else {
            return None;
        };
        Some(Self { listed, ignored })
    }
}

/// Which tasks a run may skip because they already passed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CacheMode {
    /// None. A failure forgets every earlier pass.
    Off,
    /// Tasks that declare their inputs, until one of them changes.
    #[default]
    Inputs,
    /// Also the other tasks, when nothing in the repository changed since they passed, and only
    /// tasks that read have to run. A change to an ignored file, a file outside the repository,
    /// most environment variables, or the network goes unnoticed, so those passes count for one
    /// day. Has no effect on them with [`crate::FileSelection::All`] and [`crate::FileSelection::Diff`].
    All,
}

/// Deterministic, toolchain-stable SHA-256 digest stream.
#[derive(Clone)]
struct Digest(Sha256);

/// Streaming content identity of a file or symlink on disk.
#[derive(Clone)]
pub(crate) enum ContentDigest {
    Missing,
    File {
        #[cfg(unix)]
        executable: bool,
        len: u64,
        sha256: [u8; 32],
    },
    Symlink {
        target: OsString,
        target_file: Option<(u64, [u8; 32])>,
    },
}

impl ContentDigest {
    /// Read and stream-hash `path` in constant memory. Returns `None` for directories, special
    /// files, or unreadable paths.
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Some(Self::Missing),
            Err(_) => return None,
        };
        if meta.is_symlink() {
            let target = fs::read_link(path).ok()?.into_os_string();
            // The target can be missing, or a directory, whose content is unknown.
            let target_file = match fs::metadata(path) {
                Ok(target_meta) if target_meta.is_file() => {
                    Some(hash_reader(File::open(path).ok()?).ok()?)
                }
                Ok(_) => return None,
                Err(_) => None,
            };
            return Some(Self::Symlink {
                target,
                target_file,
            });
        }
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        let (len, sha256) = hash_reader(File::open(path).ok()?).ok()?;
        Some(Self::File {
            #[cfg(unix)]
            executable,
            len,
            sha256,
        })
    }
}

impl Digest {
    fn new() -> Self {
        Self(Sha256::new())
    }

    /// Add one field. The length prefix keeps adjacent fields from running together.
    fn field(&mut self, bytes: impl AsRef<[u8]>) {
        self.0.update_field(bytes.as_ref());
    }

    fn os_field(&mut self, value: Option<&OsStr>) {
        self.field([u8::from(value.is_some())]);
        self.field(value.unwrap_or_default().as_encoded_bytes());
    }

    /// Identity of a file from its metadata: enough to notice any rewrite without reading it.
    fn stat(&mut self, meta: Option<&Metadata>) {
        let Some(meta) = meta else {
            self.field("missing");
            return;
        };
        let mut identity = Vec::with_capacity(48);
        identity.extend(meta.len().to_le_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // `ctime` catches a rewrite that restores the modification time.
            for value in [
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            ] {
                identity.extend(value.to_le_bytes());
            }
            identity.extend(meta.mode().to_le_bytes());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            identity.extend(meta.last_write_time().to_le_bytes());
            identity.extend(meta.creation_time().to_le_bytes());
            identity.extend(meta.file_attributes().to_le_bytes());
        }
        self.field(identity);
    }

    /// Notice a new installation in the `node_modules` directory of `package`.
    fn installation(&mut self, package: &Path) {
        let modules = package.join("node_modules");
        let Ok(meta) = fs::metadata(&modules) else {
            return;
        };
        self.stat(Some(&meta));
        for marker in INSTALL_MARKERS {
            self.stat(fs::metadata(modules.join(marker)).ok().as_ref());
        }
    }

    /// The variables that commonly change what a tool does, and those that the host sets.
    fn environment(&mut self, task_env: &[(OsString, Option<OsString>)]) {
        for key in ENV_KEYS {
            self.os_field(std::env::var_os(key).as_deref());
        }
        for (key, value) in task_env {
            if !COLOR_KEYS.iter().any(|color| is_env_key_eq(key, color)) {
                self.os_field(Some(key));
                self.os_field(value.as_deref());
            }
        }
    }

    /// Mix a precomputed [`ContentDigest`] into the stream.
    fn content_digest(&mut self, content: &ContentDigest) {
        match content {
            ContentDigest::Missing => self.field("missing"),
            ContentDigest::Symlink {
                target,
                target_file,
            } => {
                self.field("link");
                self.os_field(Some(target.as_os_str()));
                if let Some((len, sha256)) = target_file {
                    self.field("target-file");
                    self.field(len.to_le_bytes());
                    self.field(sha256);
                } else {
                    self.field("target-missing");
                }
            }
            ContentDigest::File {
                #[cfg(unix)]
                executable,
                len,
                sha256,
            } => {
                self.field("file");
                #[cfg(unix)]
                self.field([u8::from(*executable)]);
                self.field(len.to_le_bytes());
                self.field(sha256);
            }
        }
    }

    fn finish(&self) -> String {
        self.0.clone().finalize_hex()
    }
}

/// Last time the content or metadata of a file changed.
fn changed_at(meta: &Metadata) -> Option<SystemTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let nanos = u32::try_from(meta.ctime_nsec()).ok()?;
        UNIX_EPOCH.checked_add(Duration::new(u64::try_from(meta.ctime()).ok()?, nanos))
    }
    #[cfg(not(unix))]
    {
        meta.modified().ok()
    }
}

/// How the run hides files from tasks, which decides what a task can observe.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Visibility<'a> {
    /// Tracked paths whose unstaged edits are hidden while tasks run.
    pub hidden: &'a [String],
    /// Untracked files that are on disk now, but hidden while tasks run. Tasks see every other
    /// untracked file that Git lists, also one that appeared after the run started.
    pub hidden_untracked: &'a [String],
}

/// Part of the files that `git ls-files` lists.
struct Files {
    visible: Digest,
    newest: SystemTime,
}

impl Files {
    fn new() -> Self {
        Self {
            visible: Digest::new(),
            newest: UNIX_EPOCH,
        }
    }

    fn add(
        &mut self,
        entry: &[u8],
        repo_root: &Path,
        hidden: &HashSet<&[u8]>,
        hidden_untracked: &HashSet<&[u8]>,
    ) -> Result<(), &'static str> {
        let Some(ListedFile {
            path,
            is_tracked,
            is_repository,
            is_symlink: _,
        }) = parse_listed_file(entry)
        else {
            return Ok(());
        };
        if is_repository {
            // Git does not report what is inside, and no option hides it from tasks.
            return Err(if is_tracked {
                "the repository has submodules"
            } else {
                "the working tree contains another Git repository"
            });
        }
        if !is_tracked && hidden_untracked.contains(path) {
            return Ok(());
        }
        self.visible.field(entry);
        let is_hidden = hidden.contains(path);
        let path = repo_root.join(path_from_git(path).ok_or("a file name is not valid UTF-8")?);
        if path.file_name() == Some(OsStr::new("package.json"))
            && let Some(package) = path.parent()
            && package != repo_root
        {
            self.visible.installation(package);
        }
        if is_hidden {
            self.visible.field("hidden");
            return Ok(());
        }
        let meta = fs::symlink_metadata(&path).ok();
        self.visible.stat(meta.as_ref());
        if let Some(meta) = &meta {
            self.newest = self.newest.max(changed_at(meta).unwrap_or(UNIX_EPOCH));
            if meta.is_symlink() {
                self.visible.stat(fs::metadata(&path).ok().as_ref());
            }
        }
        Ok(())
    }
}

/// Everything the tasks of one run have in common.
pub(crate) struct RunState {
    base: Digest,
    /// Latest change to a visible file.
    newest: SystemTime,
}

impl RunState {
    /// Describe the state the tasks see. Works before and after hiding, because the index covers
    /// what a hidden file looks like. Only reads, so it never re-creates an index that Git
    /// dropped.
    ///
    /// Returns the reason when the state cannot be described completely.
    pub(crate) fn capture(
        git: &Git,
        snapshot: &RepoSnapshot,
        visibility: Visibility<'_>,
        task_env: &[(OsString, Option<OsString>)],
        prelisted_files: Option<&[u8]>,
        cancel: Option<&CancelToken>,
    ) -> Result<Self, &'static str> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err("cancelled");
        }
        let list_refs = || {
            git.run_cancellable(
                &["for-each-ref", "--format=%(refname) %(objectname)"],
                cancel,
            )
        };
        let (owned_files, refs, config, head) = thread::scope(|scope| {
            let refs = scope.spawn(list_refs);
            let config = scope.spawn(|| git.run_cancellable(&["config", "--list", "-z"], cancel));
            // The refs show the commit of a branch, but not the commit of a detached `HEAD`.
            let head = scope.spawn(|| {
                git.run_cancellable(&["symbolic-ref", "-q", "HEAD"], cancel)
                    .or_else(|err| {
                        if cancel.is_some_and(CancelToken::is_cancelled) {
                            return Err(err);
                        }
                        git.run_cancellable(&["rev-parse", "HEAD"], cancel)
                    })
            });
            let files = if prelisted_files.is_some() {
                Ok(Vec::new())
            } else {
                git.run_cancellable(LIST_FILES, cancel)
            };
            (
                files,
                join_scoped(refs),
                join_scoped(config),
                join_scoped(head),
            )
        });
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err("cancelled");
        }
        let (Ok(owned_files), Ok(refs), Ok(config), Ok(head)) = (owned_files, refs, config, head)
        else {
            return Err("Git could not list the files and refs");
        };
        let files = prelisted_files.unwrap_or(&owned_files);

        let mut base = Digest::new();
        base.field(env!("CARGO_PKG_VERSION"));
        base.field(snapshot.repo_root.as_os_str().as_encoded_bytes());
        base.field(head);
        for line in refs.split(|&byte| byte == b'\n') {
            // This run's own backup, and those of runs in other worktrees.
            if !line.starts_with(BACKUP_REF_PREFIX.as_bytes()) {
                base.field(line);
            }
        }
        base.field(config);
        // Decides how Git checks out the staged content of a hidden file.
        let attributes = common_dir(&snapshot.git_dir).join("info/attributes");
        base.field(fs::read(attributes).unwrap_or_default());
        base.field([u8::from(snapshot.in_merge_or_rebase)]);
        for name in OPERATION_HEADS {
            base.field(fs::read(snapshot.git_dir.join(name)).unwrap_or_default());
        }
        base.environment(task_env);

        let mut state = Self {
            base,
            newest: UNIX_EPOCH,
        };
        // An intent-to-add entry looks like a staged empty file.
        for path in &snapshot.status.intent_to_add {
            state.base.field(path);
        }
        state.base.installation(&snapshot.repo_root);
        state.add_files(files, &snapshot.repo_root, visibility, cancel)?;
        Ok(state)
    }

    /// Add every file that `git ls-files` listed.
    fn add_files(
        &mut self,
        files: &[u8],
        repo_root: &Path,
        visibility: Visibility<'_>,
        cancel: Option<&CancelToken>,
    ) -> Result<(), &'static str> {
        let entries: Vec<&[u8]> = files.split(|&byte| byte == 0).collect();
        let set =
            |paths| -> HashSet<&[u8]> { <[String]>::iter(paths).map(String::as_bytes).collect() };
        let hidden = set(visibility.hidden);
        let hidden_untracked = set(visibility.hidden_untracked);
        let parts = in_chunks(&entries, 1024, |chunk| {
            let mut part = Files::new();
            for entry in chunk {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err("cancelled");
                }
                part.add(entry, repo_root, &hidden, &hidden_untracked)?;
            }
            Ok(part)
        });
        for part in parts {
            let part = part?;
            self.base.field(part.visible.finish());
            self.newest = self.newest.max(part.newest);
        }
        Ok(())
    }

    /// Whether `capture` with the same arguments still describes the same state.
    pub(crate) fn still_holds(
        &self,
        git: &Git,
        snapshot: &RepoSnapshot,
        visibility: Visibility<'_>,
        task_env: &[(OsString, Option<OsString>)],
    ) -> bool {
        // Any write after this returns must leave other file times than the recorded ones.
        if let Ok(since) = SystemTime::now().duration_since(self.newest)
            && let Some(rest) = CLOCK_TICK.checked_sub(since)
        {
            thread::sleep(rest);
        }
        Self::capture(git, snapshot, visibility, task_env, None, None)
            .is_ok_and(|now| now.base.finish() == self.base.finish())
    }

    /// Digest of one task in this state, or `None` when the task must always run.
    pub(crate) fn task_key(
        &self,
        task: &ResolvedTask,
        repo_root: &Path,
        default_cwd: &Path,
        relative: bool,
        max_arg_length: usize,
        task_env: &[(OsString, Option<OsString>)],
    ) -> Option<String> {
        let mut digest = self.base.clone();
        add_commands(
            &mut digest,
            &task.steps,
            &task.files,
            repo_root,
            default_cwd,
            relative,
            max_arg_length,
            task_env,
        )?;
        Some(digest.finish())
    }
}

/// One entry of [`LIST_FILES`].
struct ListedFile<'a> {
    path: &'a [u8],
    is_tracked: bool,
    /// A submodule, or an untracked repository inside this one.
    is_repository: bool,
    /// The index says so. For an untracked file, Git does not tell.
    is_symlink: bool,
}

/// Parse `<tag> <mode> <object> <stage>\t<path>` or `? <path>`.
fn parse_listed_file(entry: &[u8]) -> Option<ListedFile<'_>> {
    let (&tag, rest) = entry.split_first()?;
    let rest = rest.strip_prefix(b" ").unwrap_or(rest);
    if tag == b'?' {
        return Some(ListedFile {
            path: rest,
            is_tracked: false,
            is_repository: rest.ends_with(b"/"),
            is_symlink: false,
        });
    }
    let tab = rest.iter().position(|&byte| byte == b'\t')?;
    Some(ListedFile {
        path: &rest[tab + 1..],
        is_tracked: true,
        is_repository: rest.starts_with(b"160000 "),
        is_symlink: rest.starts_with(b"120000 "),
    })
}

/// Run `work` on chunks of `items`, on several threads, and return the results in order. The size
/// of a chunk is fixed, which keeps a digest independent of the number of threads.
fn in_chunks<T: Sync, R: Send>(
    items: &[T],
    size: usize,
    work: impl Fn(&[T]) -> R + Sync,
) -> Vec<R> {
    let chunks: Vec<&[T]> = items.chunks(size).collect();
    parallel::map(&chunks, parallel::DEFAULT_MAX_WORKERS, |chunk| work(chunk))
}

/// What a task runs, and how. `None` when it runs host code, which cannot be compared.
#[allow(clippy::too_many_arguments)]
fn add_commands(
    digest: &mut Digest,
    steps: &[Vec<TaskAction>],
    files: &[String],
    repo_root: &Path,
    default_cwd: &Path,
    relative: bool,
    max_arg_length: usize,
    task_env: &[(OsString, Option<OsString>)],
) -> Option<()> {
    digest.field([u8::from(relative)]);
    // Decides how many processes share the files.
    digest.field(max_arg_length.to_le_bytes());
    for file in files {
        digest.field(file);
    }
    for step in steps {
        digest.field("step");
        for action in step {
            let TaskAction::Command(spec) = action else {
                return None;
            };
            command(digest, spec, repo_root, default_cwd, task_env)?;
        }
    }
    Some(())
}

/// The directory that all worktrees of a repository share.
fn common_dir(git_dir: &Path) -> PathBuf {
    fs::read_to_string(git_dir.join("commondir")).map_or_else(
        |_| git_dir.to_path_buf(),
        |common| git_dir.join(common.trim_end()),
    )
}

/// `None` when the working directory cannot be resolved.
fn command(
    digest: &mut Digest,
    spec: &CommandSpec,
    repo_root: &Path,
    default_cwd: &Path,
    task_env: &[(OsString, Option<OsString>)],
) -> Option<()> {
    digest.field("command");
    digest.field(&spec.program);
    for arg in &spec.args {
        digest.field(arg);
    }
    digest.field([u8::from(spec.append_files)]);
    let cwd = std::path::absolute(command_cwd(spec, repo_root, default_cwd)).ok()?;
    digest.field(cwd.as_os_str().as_encoded_bytes());
    let program = program_file(&spec.program, &cwd, repo_root, task_env)?;
    let meta = fs::metadata(&program).ok()?;
    digest.field(program.as_os_str().as_encoded_bytes());
    digest.stat(Some(&meta));
    Some(())
}

/// A path as Git prints it, or `None` when this platform cannot represent it.
#[cfg_attr(unix, allow(clippy::unnecessary_wraps))]
fn path_from_git(bytes: &[u8]) -> Option<&Path> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(Path::new)
    }
}

/// Recorded passes of one worktree. Callers hold the run lock.
pub(crate) struct Store {
    path: PathBuf,
    /// Digest to the time of the pass, in seconds since the Unix epoch.
    passes: HashMap<String, u64>,
}

impl Store {
    pub(crate) fn open(git_dir: &Path) -> Self {
        let path = git_dir.join(STORE_FILE_NAME);
        let now = now_secs();
        let text = fs::read_to_string(&path).unwrap_or_default();
        let mut lines = text.lines();
        let passes = if lines.next() == Some(STORE_HEADER) {
            lines
                .filter_map(|line| {
                    let (key, time) = line.split_once(' ')?;
                    let time: u64 = time.parse().ok()?;
                    // A time in the future means the clock moved back; do not trust it.
                    let age = now.checked_sub(time)?;
                    let (length, max_age) = if key.starts_with(INPUTS_KEY_PREFIX) {
                        (DIGEST_HEX_LEN + 1, MAX_INPUTS_AGE)
                    } else {
                        (DIGEST_HEX_LEN, MAX_AGE)
                    };
                    (key.len() == length && age < max_age.as_secs()).then(|| (key.to_owned(), time))
                })
                .collect()
        } else {
            HashMap::new()
        };
        Self { path, passes }
    }

    pub(crate) fn contains(&self, key: &str) -> bool {
        self.passes.contains_key(key)
    }

    /// Forget everything recorded for the worktree. Returns `Ok(true)` if a cache file existed
    /// and was removed, `Ok(false)` if no cache file existed, or `Err` if removal failed.
    pub(crate) fn clear(git_dir: &Path) -> std::io::Result<bool> {
        let path = git_dir.join(STORE_FILE_NAME);
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Forget the tasks that were remembered by the state of the whole repository.
    pub(crate) fn forget_states(&mut self) {
        let states = |key: &String| !key.starts_with(INPUTS_KEY_PREFIX);
        let states: Vec<String> = self
            .passes
            .keys()
            .filter(|key| states(key))
            .cloned()
            .collect();
        self.update(Vec::new(), &states);
    }

    /// Record tasks that passed, and forget tasks that failed. Two rules can run the same command
    /// on the same files. When only one of them passes, that is a failure.
    pub(crate) fn update(&mut self, passed: Vec<String>, failed: &[String]) {
        let before = self.passes.len();
        self.passes.retain(|key, _| !failed.contains(key));
        if passed.is_empty() && self.passes.len() == before {
            return;
        }
        let now = now_secs();
        let passed = passed.into_iter().filter(|key| !failed.contains(key));
        self.passes.extend(passed.map(|key| (key, now)));
        let mut entries: Vec<(&String, &u64)> = self.passes.iter().collect();
        entries.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let mut text = format!("{STORE_HEADER}\n");
        for (key, time) in entries.into_iter().take(MAX_ENTRIES) {
            text.push_str(key);
            text.push(' ');
            text.push_str(&time.to_string());
            text.push('\n');
        }
        // Replace the file in one step so a crash never leaves half an entry.
        let temporary = self.path.with_extension("tmp");
        if fs::write(&temporary, text).is_ok() {
            let _ = fs::rename(&temporary, &self.path);
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("staged-cache-unit-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn adjacent_fields_do_not_run_together() {
        let digest = |fields: &[&str]| {
            let mut digest = Digest::new();
            for field in fields {
                digest.field(field);
            }
            digest.finish()
        };
        assert_ne!(digest(&["ab", "c"]), digest(&["a", "bc"]));
        assert_ne!(digest(&["a"]), digest(&["a", ""]));
        assert_eq!(digest(&["a", "b"]), digest(&["a", "b"]));
    }

    #[test]
    fn store_round_trips_and_drops_expired_future_and_malformed_entries() {
        let dir = scratch("store");
        let key = |c: char| c.to_string().repeat(DIGEST_HEX_LEN);
        let mut store = Store::open(&dir);
        assert!(!store.contains(&key('a')));
        store.update(vec![key('a')], &[]);
        assert!(Store::open(&dir).contains(&key('a')));
        store.update(Vec::new(), &[key('a')]);
        assert!(!Store::open(&dir).contains(&key('a')));

        let now = now_secs();
        let old = now - MAX_AGE.as_secs() - 1;
        let future = now + 60;
        fs::write(
            dir.join(STORE_FILE_NAME),
            format!(
                "{STORE_HEADER}\n{} {now}\n{} {old}\n{} {future}\nshort {now}\n{} soon\n",
                key('b'),
                key('c'),
                key('d'),
                key('e'),
            ),
        )
        .unwrap();
        let store = Store::open(&dir);
        assert!(store.contains(&key('b')));
        assert_eq!(store.passes.len(), 1);

        // Another format version is ignored rather than guessed at.
        fs::write(
            dir.join(STORE_FILE_NAME),
            format!("staged-cache 2\n{} {now}\n", key('b')),
        )
        .unwrap();
        assert!(!Store::open(&dir).contains(&key('b')));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_keeps_the_newest_entries() {
        let dir = scratch("cap");
        let mut store = Store::open(&dir);
        let keys = (0..MAX_ENTRIES + 10).map(|i| format!("{i:064x}")).collect();
        store.update(keys, &[]);
        assert_eq!(Store::open(&dir).passes.len(), MAX_ENTRIES);
        let _ = fs::remove_dir_all(&dir);
    }
}
