//! Embeddable, zero-dependency Rust engine for running tasks on Git staged files.
//!
//! Call [`run()`] with [`RunOptions`], a [`CommandResolver`] (such as [`StaticRules`] or a host
//! callback bridge), an [`EventSink`] for structured progress events, and a [`CancelToken`] wired
//! to signal handling.
//!
//! `staged-core` uses low-level Git plumbing (`write-tree`, an isolated `GIT_INDEX_FILE`,
//! `checkout-index`, batched parallel `git merge-file`, and `read-tree --reset`) instead of
//! `git stash` or `git reset --hard`, keeping `MERGE_HEAD`, `REBASE_HEAD`, untracked files, and
//! concurrent worktrees safe.

mod access;
mod cache;
mod events;
mod exec;
mod git;
mod glob;
mod hash;
mod inputs;
mod parallel;
mod platform;
mod resolver;
mod run;
mod scheduler;

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub use crate::access::Access;
pub use crate::cache::CacheMode;
pub use crate::events::{Event, EventSink, InterruptedBackup, NoopEventSink, RollbackReason};
pub use crate::exec::{CommandOutput, DEFAULT_MAX_ARG_LENGTH, ProcessOutput, ProcessTree};
pub use crate::git::GitError;
pub use crate::git::inspect::{StagedFile, StagedState, relative_slash_path};
pub use crate::git::settle::{BackupRef, PreservedBackup, RecoveryInfo};
pub use crate::glob::GlobError;
pub use crate::inputs::Inputs;
pub use crate::resolver::{
    CallbackResult, CommandResolver, CommandSpec, CompiledPatterns, FilePatterns, FnResolver,
    ResolveContext, ResolveError, ResolvedTask, StaticRule, StaticRules, TaskAction, TaskCallback,
    resolver_fn,
};
pub use crate::run::{CacheStatus, PlannedTask, RunPlan, clear_cache, plan, run};
pub use crate::scheduler::TaskResult;

/// Cancels a run. The CLI does this on SIGINT, SIGTERM, or SIGHUP, and an embedding host does it from
/// its own signal handling.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    /// Caller/run cancellation counter. Calling [`Self::cancel`] always increments this shared
    /// counter, including from inside a [`TaskCallback`].
    signals: Arc<AtomicU32>,
    /// Optional read-only fail-fast abort signal observed by [`Self::is_cancelled`] without
    /// mutating [`Self::signals`].
    abort: Option<Arc<AtomicBool>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call this once for every signal. The first one ends the tasks, and then the run puts the files in
    /// order. It waits up to 30 seconds for a Git command that hangs, and less after a few more signals.
    pub fn cancel(&self) {
        self.signals.fetch_add(1, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.signals() > 0
            || self
                .abort
                .as_deref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    pub(crate) fn signals(&self) -> u32 {
        self.signals.load(Ordering::Acquire)
    }

    /// Create a view of `self` that also observes `abort` in [`Self::is_cancelled`]. Calling
    /// [`Self::cancel`] on the returned token still cancels the shared caller token.
    pub(crate) fn with_abort(&self, abort: Arc<AtomicBool>) -> Self {
        Self {
            signals: Arc::clone(&self.signals),
            abort: Some(abort),
        }
    }
}

/// Which repository files a run inspects and matches against rules.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileSelection {
    /// Staged files in the Git index (default pre-commit mode).
    /// When `diff_filter` is set, overrides Git's default `--diff-filter` (with `D`, tasks receive
    /// deleted paths too).
    Staged { diff_filter: Option<String> },
    /// All tracked regular files in the repository (`--all`).
    ///
    /// Tasks can then change files that only have unstaged changes. When tasks see those changes,
    /// the file is not staged, even if a task runs `git add` on it.
    All,
    /// Files changed across a `git diff` range such as `"origin/main...HEAD"` (`--diff`).
    /// `diff_filter` defaults to `"ACMR"` when `None`.
    ///
    /// Note: `range` is split on whitespace and quotes (matching `lint-staged`'s `--diff` option)
    /// and forwarded directly as arguments to `git diff`. Embedders accepting untrusted ref names
    /// should validate them (for example rejecting leading `-` flags or whitespace) before passing
    /// them here.
    Diff {
        range: String,
        diff_filter: Option<String>,
    },
}

impl Default for FileSelection {
    fn default() -> Self {
        Self::Staged { diff_filter: None }
    }
}

impl FileSelection {
    pub fn staged() -> Self {
        Self::Staged { diff_filter: None }
    }

    pub fn staged_with_filter(filter: impl Into<String>) -> Self {
        Self::Staged {
            diff_filter: Some(filter.into()),
        }
    }

    pub fn all() -> Self {
        Self::All
    }

    pub fn diff(range: impl Into<String>) -> Self {
        Self::Diff {
            range: range.into(),
            diff_filter: None,
        }
    }

    pub fn diff_with_filter(range: impl Into<String>, filter: impl Into<String>) -> Self {
        Self::Diff {
            range: range.into(),
            diff_filter: Some(filter.into()),
        }
    }

    /// Whether the selection explicitly chooses files (`--all` or `--diff`) rather than the staged
    /// index.
    pub(crate) fn chooses_files(&self) -> bool {
        matches!(self, Self::All | Self::Diff { .. })
    }
}

/// Whether to create a backup snapshot before running tasks and roll back on failure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackupMode {
    /// No backup ref and no rollback (`--no-stash`). Hidden unstaged edits still use an unpinned
    /// temporary snapshot so tasks see only staged content and unstaged edits are restored.
    None,
    /// Create a backup ref (`refs/staged-backup/<id>`), but keep task edits on disk when a task
    /// fails (`--no-revert`).
    StashOnly,
    /// Create a backup ref and roll back working tree and index on failure, conflict, or
    /// cancellation (default).
    #[default]
    StashAndRevert,
}

impl BackupMode {
    pub(crate) fn creates_backup(self) -> bool {
        matches!(self, Self::StashOnly | Self::StashAndRevert)
    }

    pub(crate) fn reverts(self) -> bool {
        matches!(self, Self::StashAndRevert)
    }
}

/// Which unstaged changes are hidden while tasks execute.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HideMode {
    /// Leave all unstaged changes visible to tasks (`--no-hide-partially-staged`).
    None,
    /// Hide unstaged changes only on partially-staged files (default, matching `lint-staged`).
    #[default]
    PartiallyStaged,
    /// Hide all unstaged tracked changes (`--hide-unstaged`).
    Unstaged,
    /// Hide all unstaged tracked changes and all non-ignored untracked files (`--hide-all`).
    All,
}

impl HideMode {
    pub(crate) fn hides_partially_staged(self) -> bool {
        matches!(self, Self::PartiallyStaged)
    }

    pub(crate) fn hides_all_unstaged(self) -> bool {
        matches!(self, Self::Unstaged | Self::All)
    }

    pub(crate) fn hides_untracked(self) -> bool {
        matches!(self, Self::All)
    }
}

/// How the engine handles tracked file modifications made by tasks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangePolicy {
    /// Stage task modifications into the index (default fix mode).
    #[default]
    Stage,
    /// Fail the run if tasks leave unstaged modifications on tracked files (`--fail-on-changes`).
    /// Changes that a task stages itself via `git add` are allowed, matching `lint-staged`.
    FailOnUnstaged,
    /// Fail the run if tasks modify any tracked file or stage any change (`--check`).
    FailOnAny,
}

impl ChangePolicy {
    pub(crate) fn fails_on_changes(self) -> bool {
        matches!(self, Self::FailOnUnstaged | Self::FailOnAny)
    }

    pub(crate) fn fails_on_staged_changes(self) -> bool {
        matches!(self, Self::FailOnAny)
    }
}

/// Configuration for [`run()`] and [`plan()`].
///
/// Construct with [`RunOptions::new`] or [`RunOptions::default`] and customize with builder
/// methods or field mutation.
#[derive(Debug, Clone)]
#[must_use]
#[non_exhaustive]
pub struct RunOptions {
    /// Working directory where glob patterns and relative paths are anchored.
    pub cwd: PathBuf,
    /// Optional explicit repo root (for monorepo sub-package invocations, e.g. vite-plus#2177).
    pub repo_root: Option<PathBuf>,
    /// Which repository files to inspect and match against rules.
    pub selection: FileSelection,
    /// Whether to pin a backup ref and whether to roll back on failure.
    pub backup: BackupMode,
    /// Which unstaged changes to hide before running tasks.
    pub hide: HideMode,
    /// How task modifications to tracked files are handled.
    pub change_policy: ChangePolicy,
    /// Allow tasks to undo everything that is staged. Without it, the run fails, because the commit
    /// would be empty.
    pub allow_empty: bool,
    /// Pass file paths relative to each command's cwd instead of absolute paths (`--relative`).
    pub relative: bool,
    /// Run all tasks to completion even if one fails before rolling back (`--continue-on-error`).
    pub continue_on_error: bool,
    /// Max tasks that run in parallel (defaults to available parallelism).
    pub concurrency: usize,
    /// Which tasks to skip because they already passed (`--cache`, `--no-cache`).
    pub cache: CacheMode,
    /// Max command-line length before chunking file arguments (24KB Win / 128KB Unix).
    pub max_arg_length: Option<usize>,
    /// Extra environment variable overrides for every spawned task command, such as `FORCE_COLOR`,
    /// `NO_COLOR`, or a host-managed `PATH`.
    ///
    /// `Some(value)` sets the variable (including `Some("")` for an empty value); `None` removes
    /// the variable from the child environment. Entries are applied in order, so later entries for
    /// the same key win. Any `node_modules/.bin` directories between the task's cwd and
    /// `repo_root` are prepended ahead of the effective `PATH`.
    pub task_env: Vec<(OsString, Option<OsString>)>,
}

impl Default for RunOptions {
    fn default() -> Self {
        let concurrency =
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            repo_root: None,
            selection: FileSelection::default(),
            backup: BackupMode::default(),
            hide: HideMode::default(),
            change_policy: ChangePolicy::default(),
            allow_empty: false,
            relative: false,
            continue_on_error: false,
            concurrency,
            cache: CacheMode::default(),
            max_arg_length: None,
            task_env: Vec::new(),
        }
    }
}

impl RunOptions {
    /// Create default options anchored at `cwd`.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            ..Self::default()
        }
    }

    pub fn with_repo_root(mut self, repo_root: impl Into<PathBuf>) -> Self {
        self.repo_root = Some(repo_root.into());
        self
    }

    pub fn with_selection(mut self, selection: FileSelection) -> Self {
        self.selection = selection;
        self
    }

    pub fn with_backup(mut self, backup: BackupMode) -> Self {
        self.backup = backup;
        self
    }

    pub fn with_hide(mut self, hide: HideMode) -> Self {
        self.hide = hide;
        self
    }

    pub fn with_change_policy(mut self, change_policy: ChangePolicy) -> Self {
        self.change_policy = change_policy;
        self
    }

    pub fn with_allow_empty(mut self, allow_empty: bool) -> Self {
        self.allow_empty = allow_empty;
        self
    }

    pub fn with_relative(mut self, relative: bool) -> Self {
        self.relative = relative;
        self
    }

    pub fn with_continue_on_error(mut self, continue_on_error: bool) -> Self {
        self.continue_on_error = continue_on_error;
        self
    }

    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.max(1);
        self
    }

    pub fn with_cache(mut self, cache: CacheMode) -> Self {
        self.cache = cache;
        self
    }

    pub fn with_max_arg_length(mut self, max_arg_length: usize) -> Self {
        self.max_arg_length = Some(max_arg_length);
        self
    }

    pub fn with_task_env(mut self, task_env: Vec<(OsString, Option<OsString>)>) -> Self {
        self.task_env = task_env;
        self
    }

    /// Set one environment variable on every spawned task command (preserving earlier overrides).
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.task_env.push((key.into(), Some(value.into())));
        self
    }

    /// Remove one environment variable from every spawned task command.
    pub fn without_env(mut self, key: impl Into<OsString>) -> Self {
        self.task_env.push((key.into(), None));
        self
    }

    /// Whether a failed run undoes what its tasks changed, which needs the backup.
    pub(crate) fn reverts(&self) -> bool {
        self.backup.reverts()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunStatus {
    Success,
    NoStagedFiles,
    NoMatchingTasks,
    TaskFailed,
    FailedOnChanges,
    EmptyCommit,
    MergeConflict,
    Cancelled,
}

impl RunStatus {
    pub fn is_success(self) -> bool {
        matches!(
            self,
            Self::Success | Self::NoStagedFiles | Self::NoMatchingTasks
        )
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RunOutcome {
    pub status: RunStatus,
    pub modified_files: Vec<String>,
    pub recovery: Option<RecoveryInfo>,
    pub task_results: Vec<TaskResult>,
}

impl RunOutcome {
    /// An outcome without files and tasks.
    pub fn new(status: RunStatus) -> Self {
        Self {
            status,
            modified_files: Vec::new(),
            recovery: None,
            task_results: Vec::new(),
        }
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum EngineError {
    Git(GitError),
    Resolve(ResolveError),
    /// The run failed, and then its rollback did too.
    RollbackFailed {
        error: Box<Self>,
        rollback: GitError,
    },
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git(err) => fmt::Display::fmt(err, f),
            Self::Resolve(err) => fmt::Display::fmt(err, f),
            Self::RollbackFailed { error, rollback } => write!(f, "{error}\n{rollback}"),
        }
    }
}

impl std::error::Error for EngineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Git(err) => err.source(),
            Self::Resolve(err) => err.source(),
            Self::RollbackFailed { error, .. } => Some(error.as_ref()),
        }
    }
}

impl From<GitError> for EngineError {
    fn from(err: GitError) -> Self {
        Self::Git(err)
    }
}

impl From<ResolveError> for EngineError {
    fn from(err: ResolveError) -> Self {
        Self::Resolve(err)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::io;
    use std::path::PathBuf;

    use super::*;

    fn chain_len(err: &dyn std::error::Error) -> usize {
        let mut len = 1;
        let mut cur = err.source();
        while let Some(next) = cur {
            len += 1;
            cur = next.source();
        }
        len
    }

    #[test]
    fn error_source_chains_and_downcasts_match_transparent_semantics() {
        // Transparent EngineError::Git forwards GitError's source directly.
        let spawn = EngineError::from(GitError::from(io::Error::other("boom")));
        assert_eq!(chain_len(&spawn), 2);
        assert!(spawn.source().unwrap().is::<io::Error>());

        // Leaf GitError has no source through transparent EngineError::Git.
        let not_repo = EngineError::from(GitError::NotARepo);
        assert_eq!(chain_len(&not_repo), 1);
        assert!(not_repo.source().is_none());

        // Transparent EngineError::Resolve forwards ResolveError::InvalidGlob's GlobError source.
        let invalid_glob =
            EngineError::from(FilePatterns::glob("[unclosed").compile().unwrap_err());
        assert_eq!(chain_len(&invalid_glob), 2);
        assert!(invalid_glob.source().unwrap().is::<GlobError>());

        // EngineError::RollbackFailed exposes the original underlying error via source().
        let rollback_failed = EngineError::RollbackFailed {
            error: Box::new(EngineError::Git(GitError::NotARepo)),
            rollback: GitError::NotARepo,
        };
        assert_eq!(chain_len(&rollback_failed), 2);
        assert!(rollback_failed.source().unwrap().is::<EngineError>());

        // Boxed GitError sources downcast directly to GitError (not Box<GitError>).
        let index_err = GitError::IndexNotRestored {
            lock: PathBuf::from(".git/index.lock"),
            index_tree: "abc123".to_owned(),
            paths: vec!["a.ts".to_owned()],
            source: Box::new(GitError::NotARepo),
        };
        assert_eq!(chain_len(&index_err), 2);
        assert!(index_err.source().unwrap().is::<GitError>());
        let wrapped = EngineError::from(index_err);
        assert_eq!(chain_len(&wrapped), 2);
        assert!(wrapped.source().unwrap().is::<GitError>());
    }
}
