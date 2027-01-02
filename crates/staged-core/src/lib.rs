#![warn(missing_docs, missing_debug_implementations, unreachable_pub)]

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
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub use crate::access::Access;
pub use crate::cache::CacheMode;
pub use crate::events::{Event, EventSink, InterruptedBackup, NoopEventSink, RollbackReason};
pub use crate::exec::{CommandOutput, DEFAULT_MAX_ARG_LENGTH};
pub use crate::git::GitError;
pub use crate::git::inspect::{StagedFile, StagedState};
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

/// Workspace-internal utilities shared with `staged-cli` and platform integration tests.
///
/// Not part of `staged-core`'s SemVer-covered public API.
#[doc(hidden)]
pub mod __private {
    pub use crate::exec::{ProcessOutput, ProcessTree};
    pub use crate::git::inspect::relative_slash_path;
}

type CancelCallback = Box<dyn FnOnce() + Send>;
type CallbackSlot = Arc<Mutex<Option<CancelCallback>>>;

#[derive(Default)]
pub(crate) struct CancelInner {
    signals: AtomicU32,
    next_id: AtomicU64,
    listeners: Mutex<Vec<(u64, CallbackSlot)>>,
}

impl fmt::Debug for CancelInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelInner")
            .field("signals", &self.signals.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl CancelInner {
    /// Increment the signal counter and, on the first signal, notify every registered listener.
    /// Each listener is isolated so a panic in one does not prevent later listeners from running;
    /// if any listener panicked, the first panic payload is resumed after all listeners finish.
    pub(crate) fn trigger(&self) {
        if let Some(payload) = self.trigger_inner() {
            std::panic::resume_unwind(payload);
        }
    }

    /// Notify all listeners without unwinding out of internal fail-fast dispatch (for example,
    /// scheduler worker threads aborting siblings).
    pub(crate) fn trigger_catching_panics(&self) {
        let _ = self.trigger_inner();
    }

    fn trigger_inner(&self) -> Option<Box<dyn std::any::Any + Send>> {
        let prev = self.signals.fetch_add(1, Ordering::AcqRel);
        if prev != 0 {
            return None;
        }
        let callbacks = {
            let mut guard = self
                .listeners
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let mut first_panic: Option<Box<dyn std::any::Any + Send>> = None;
        for (_, slot) in callbacks {
            let maybe_cb = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(cb) = maybe_cb
                && let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cb))
                && first_panic.is_none()
            {
                first_panic = Some(payload);
            }
        }
        first_panic
    }

    pub(crate) fn is_triggered(&self) -> bool {
        self.signals.load(Ordering::Acquire) > 0
    }

    pub(crate) fn signals(&self) -> u32 {
        self.signals.load(Ordering::Acquire)
    }

    /// Register `slot` if not already triggered; returns `Ok(id)` when registered or `Err(slot)`
    /// when already triggered so the caller can claim and invoke it without holding the lock.
    fn register(&self, slot: CallbackSlot) -> Result<u64, CallbackSlot> {
        let mut guard = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.signals.load(Ordering::Acquire) > 0 {
            return Err(slot);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        guard.push((id, slot));
        Ok(id)
    }

    fn unregister(&self, id: u64) {
        // Move the removed slot out before releasing `listeners` so dropping any captured state
        // (such as another `CancelGuard`) never re-enters this mutex while it is locked.
        let removed = {
            let mut guard = self
                .listeners
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard
                .iter()
                .position(|(entry_id, _)| *entry_id == id)
                .map(|pos| guard.swap_remove(pos))
        };
        drop(removed);
    }
}

/// Guard returned by [`CancelToken::on_cancel`] that unregisters the callback when dropped.
///
/// Call [`Self::disarm`] to keep the callback registered for the lifetime of the [`CancelToken`].
#[must_use = "dropping a CancelGuard unregisters the cancellation callback; keep it alive or call disarm()"]
pub struct CancelGuard {
    registrations: Vec<(Arc<CancelInner>, u64)>,
    slot: Option<CallbackSlot>,
}

impl fmt::Debug for CancelGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelGuard")
            .field("active", &self.slot.is_some())
            .finish_non_exhaustive()
    }
}

impl CancelGuard {
    /// Keep the callback registered even after this guard is dropped.
    pub fn disarm(mut self) {
        self.registrations.clear();
        self.slot = None;
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        // Revoke the callback from its shared slot first (dropping the closure outside the lock)
        // so an in-flight `trigger()` that already drained `listeners` cannot still invoke it if
        // this guard is dropped before the callback starts.
        let taken = self
            .slot
            .take()
            .and_then(|slot| slot.lock().unwrap_or_else(PoisonError::into_inner).take());
        for (inner, id) in self.registrations.drain(..) {
            inner.unregister(id);
        }
        drop(taken);
    }
}

/// Cancels a run. The CLI does this on SIGINT, SIGTERM, or SIGHUP, and an embedding host does it from
/// its own signal handling.
///
/// ```
/// use std::sync::Arc;
/// use std::sync::atomic::{AtomicBool, Ordering};
/// use staged_core::CancelToken;
///
/// let token = CancelToken::new();
/// let notified = Arc::new(AtomicBool::new(false));
/// let flag = Arc::clone(&notified);
/// let _guard = token.on_cancel(move || flag.store(true, Ordering::Release));
///
/// assert!(!token.is_cancelled());
/// token.cancel();
/// assert!(token.is_cancelled());
/// assert!(notified.load(Ordering::Acquire));
/// ```
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    /// Caller/run cancellation state. Calling [`Self::cancel`] always increments this shared
    /// counter and fires registered listeners, including from inside a [`TaskCallback`].
    caller: Arc<CancelInner>,
    /// Optional read-only fail-fast abort signal observed by [`Self::is_cancelled`] and
    /// [`Self::on_cancel`] without mutating [`Self::caller`].
    abort: Option<Arc<CancelInner>>,
}

impl CancelToken {
    /// Create a fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Call this once for every signal. The first one ends the tasks, fires all registered
    /// [`Self::on_cancel`] callbacks, and then the run puts the files in order. It waits up to
    /// 30 seconds for a Git command that hangs, and less after a few more signals.
    pub fn cancel(&self) {
        self.caller.trigger();
    }

    /// Returns `true` if [`Self::cancel`] has been called or a sibling task triggered fail-fast
    /// cancellation on this callback view.
    pub fn is_cancelled(&self) -> bool {
        self.caller.is_triggered() || self.abort.as_deref().is_some_and(CancelInner::is_triggered)
    }

    /// Register a callback invoked at most once when this token is cancelled (either via
    /// [`Self::cancel`] or fail-fast abort).
    ///
    /// If the token is already cancelled, `callback` runs immediately before returning an inert
    /// [`CancelGuard`]. Dropping the returned guard revokes and unregisters the callback if it has
    /// not yet started. Callbacks must not call [`Self::on_cancel`] on the same token.
    pub fn on_cancel(&self, callback: impl FnOnce() + Send + 'static) -> CancelGuard {
        let slot: CallbackSlot = Arc::new(Mutex::new(Some(Box::new(callback))));
        let invoke_now = |slot: &CallbackSlot| {
            let maybe_cb = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(cb) = maybe_cb {
                cb();
            }
        };

        let mut registrations = Vec::with_capacity(if self.abort.is_some() { 2 } else { 1 });
        match self.caller.register(Arc::clone(&slot)) {
            Ok(id) => registrations.push((Arc::clone(&self.caller), id)),
            Err(slot) => {
                invoke_now(&slot);
                return CancelGuard {
                    registrations: Vec::new(),
                    slot: None,
                };
            }
        }
        if let Some(abort) = &self.abort {
            match abort.register(Arc::clone(&slot)) {
                Ok(id) => registrations.push((Arc::clone(abort), id)),
                Err(slot) => {
                    for (inner, id) in registrations {
                        inner.unregister(id);
                    }
                    invoke_now(&slot);
                    return CancelGuard {
                        registrations: Vec::new(),
                        slot: None,
                    };
                }
            }
        }

        CancelGuard {
            registrations,
            slot: Some(slot),
        }
    }

    pub(crate) fn signals(&self) -> u32 {
        self.caller.signals()
    }

    /// Create a view of `self` that also observes `abort` in [`Self::is_cancelled`] and
    /// [`Self::on_cancel`]. Calling [`Self::cancel`] on the returned token still cancels the
    /// shared caller token.
    pub(crate) fn with_abort(&self, abort: Arc<CancelInner>) -> Self {
        Self {
            caller: Arc::clone(&self.caller),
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
    #[non_exhaustive]
    Staged {
        /// Optional `git diff --diff-filter` override (for example `"ACMRD"`).
        diff_filter: Option<String>,
    },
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
    #[non_exhaustive]
    Diff {
        /// Git diff range passed to `git diff` (for example `"origin/main...HEAD"`).
        range: String,
        /// Optional `git diff --diff-filter` override (defaults to `"ACMR"` when `None`).
        diff_filter: Option<String>,
    },
}

impl Default for FileSelection {
    fn default() -> Self {
        Self::Staged { diff_filter: None }
    }
}

impl FileSelection {
    /// Select staged files using Git's default diff filter.
    pub fn staged() -> Self {
        Self::Staged { diff_filter: None }
    }

    /// Select staged files using an explicit `--diff-filter` value (for example `"ACMRD"`).
    pub fn staged_with_filter(filter: impl Into<String>) -> Self {
        Self::Staged {
            diff_filter: Some(filter.into()),
        }
    }

    /// Select all tracked regular files in the repository.
    pub fn all() -> Self {
        Self::All
    }

    /// Select files changed across `range` with the default `"ACMR"` diff filter.
    pub fn diff(range: impl Into<String>) -> Self {
        Self::Diff {
            range: range.into(),
            diff_filter: None,
        }
    }

    /// Select files changed across `range` using an explicit `--diff-filter` value.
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
///
/// ```
/// use staged_core::{BackupMode, ChangePolicy, FileSelection, RunOptions};
///
/// let options = RunOptions::new(".")
///     .with_selection(FileSelection::diff("origin/main...HEAD"))
///     .with_backup(BackupMode::None)
///     .with_change_policy(ChangePolicy::FailOnAny)
///     .with_concurrency(4);
///
/// assert_eq!(options.concurrency, 4);
/// assert_eq!(options.change_policy, ChangePolicy::FailOnAny);
/// ```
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
    /// Max tasks that run in parallel (defaults to available parallelism; values `< 1` run serially).
    pub concurrency: usize,
    /// Which tasks to skip because they already passed (`--cache`, `--no-cache`).
    pub cache: CacheMode,
    /// Max command-line length before chunking file arguments (defaults to [`DEFAULT_MAX_ARG_LENGTH`];
    /// `Some(0)` disables chunking).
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

    /// Override automatic Git repository root discovery.
    pub fn with_repo_root(mut self, repo_root: impl Into<PathBuf>) -> Self {
        self.repo_root = Some(repo_root.into());
        self
    }

    /// Choose which files the run inspects ([`FileSelection::Staged`], [`FileSelection::All`], or
    /// [`FileSelection::Diff`]).
    pub fn with_selection(mut self, selection: FileSelection) -> Self {
        self.selection = selection;
        self
    }

    /// Configure whether a backup ref is created and whether failures roll back.
    pub fn with_backup(mut self, backup: BackupMode) -> Self {
        self.backup = backup;
        self
    }

    /// Configure which unstaged and untracked files are hidden while tasks run.
    pub fn with_hide(mut self, hide: HideMode) -> Self {
        self.hide = hide;
        self
    }

    /// Configure how task modifications to tracked files are handled.
    pub fn with_change_policy(mut self, change_policy: ChangePolicy) -> Self {
        self.change_policy = change_policy;
        self
    }

    /// Allow tasks to undo all staged changes without failing with [`RunStatus::EmptyCommit`].
    pub fn with_allow_empty(mut self, allow_empty: bool) -> Self {
        self.allow_empty = allow_empty;
        self
    }

    /// Pass matched file paths relative to each command's working directory instead of absolute
    /// paths.
    pub fn with_relative(mut self, relative: bool) -> Self {
        self.relative = relative;
        self
    }

    /// Continue running remaining tasks after a failure instead of failing fast.
    pub fn with_continue_on_error(mut self, continue_on_error: bool) -> Self {
        self.continue_on_error = continue_on_error;
        self
    }

    /// Set the maximum number of tasks allowed to execute concurrently (clamped to at least `1`).
    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.max(1);
        self
    }

    /// Configure task pass caching ([`CacheMode::Off`], [`CacheMode::Inputs`], or
    /// [`CacheMode::All`]).
    pub fn with_cache(mut self, cache: CacheMode) -> Self {
        self.cache = cache;
        self
    }

    /// Override the command-line byte budget used for argument chunking (`0` disables chunking).
    pub fn with_max_arg_length(mut self, max_arg_length: usize) -> Self {
        self.max_arg_length = Some(max_arg_length);
        self
    }

    /// Replace all environment variable overrides applied to spawned task commands.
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

/// High-level terminal status of a completed [`run()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunStatus {
    /// All matching tasks succeeded and any task edits were settled cleanly.
    Success,
    /// No files were selected for the run (for example, nothing staged or empty diff).
    NoStagedFiles,
    /// Selected files did not match any configured task.
    NoMatchingTasks,
    /// At least one task command or callback failed (or failed to spawn), or resolver teardown
    /// failed after tasks finished.
    TaskFailed,
    /// Tasks modified tracked files (or staged changes under [`ChangePolicy::FailOnAny`]) in
    /// violation of [`RunOptions::change_policy`].
    FailedOnChanges,
    /// Tasks reverted all staged changes, leaving an empty commit while
    /// [`RunOptions::allow_empty`] was `false`.
    EmptyCommit,
    /// Hidden unstaged edits conflicted with task modifications during 3-way merge.
    MergeConflict,
    /// The run stopped because [`CancelToken::cancel`] was triggered.
    Cancelled,
}

impl RunStatus {
    /// Returns `true` for non-error completion statuses ([`Self::Success`],
    /// [`Self::NoStagedFiles`], or [`Self::NoMatchingTasks`]).
    pub fn is_success(self) -> bool {
        matches!(
            self,
            Self::Success | Self::NoStagedFiles | Self::NoMatchingTasks
        )
    }
}

/// Final summary returned by [`run()`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RunOutcome {
    /// Overall status of the run.
    pub status: RunStatus,
    /// Repo-relative paths of tracked files modified by tasks (staged on success, or offending
    /// paths under [`RunStatus::FailedOnChanges`]).
    pub modified_files: Vec<String>,
    /// Recovery instructions and patch/backup locations when a merge conflict occurred.
    pub recovery: Option<RecoveryInfo>,
    /// Per-task execution results in completion/index order.
    pub task_results: Vec<TaskResult>,
    /// Total wall-clock duration of the run.
    pub duration: Duration,
}

impl RunOutcome {
    /// Create an empty outcome with the given [`RunStatus`], zero duration, and no files or tasks.
    pub fn new(status: RunStatus) -> Self {
        Self {
            status,
            modified_files: Vec::new(),
            recovery: None,
            task_results: Vec::new(),
            duration: Duration::ZERO,
        }
    }
}

/// Error returned by [`run()`] or [`plan()`] when setup, Git plumbing, resolution, or rollback
/// fails.
#[derive(Debug)]
#[non_exhaustive]
pub enum EngineError {
    /// A Git command, lock acquisition, backup, or index operation failed.
    Git(GitError),
    /// The caller-supplied [`CommandResolver`] failed before tasks could run.
    Resolve(ResolveError),
    /// The run failed, and then its rollback did too.
    #[non_exhaustive]
    RollbackFailed {
        /// The original error that triggered rollback.
        error: Box<Self>,
        /// The Git error encountered while trying to restore the repository.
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

    #[test]
    fn on_cancel_fires_once_and_supports_already_cancelled_guard_and_disarm() {
        use std::sync::atomic::AtomicUsize;

        let token = CancelToken::new();
        let fired = Arc::new(AtomicUsize::new(0));

        // Guard dropped before cancel unregisters the callback.
        let dropped_flag = Arc::clone(&fired);
        let guard = token.on_cancel(move || {
            dropped_flag.fetch_add(10, Ordering::SeqCst);
        });
        drop(guard);

        // Disarmed guard stays registered.
        let disarmed_flag = Arc::clone(&fired);
        token
            .on_cancel(move || {
                disarmed_flag.fetch_add(1, Ordering::SeqCst);
            })
            .disarm();

        // Live guard fires once when cancelled, even on repeated cancel() calls.
        let live_flag = Arc::clone(&fired);
        let _live_guard = token.on_cancel(move || {
            live_flag.fetch_add(100, Ordering::SeqCst);
        });

        assert_eq!(fired.load(Ordering::SeqCst), 0);
        token.cancel();
        token.cancel();
        assert_eq!(fired.load(Ordering::SeqCst), 101);

        // Registering on an already-cancelled token invokes the callback immediately.
        let late_flag = Arc::clone(&fired);
        let _late_guard = token.on_cancel(move || {
            late_flag.fetch_add(1000, Ordering::SeqCst);
        });
        assert_eq!(fired.load(Ordering::SeqCst), 1101);

        // View with abort fires exactly once even if both abort and caller cancel trigger.
        let caller = CancelToken::new();
        let abort = Arc::new(CancelInner::default());
        let view = caller.with_abort(Arc::clone(&abort));
        let view_count = Arc::new(AtomicUsize::new(0));
        let vc = Arc::clone(&view_count);
        let _view_guard = view.on_cancel(move || {
            vc.fetch_add(1, Ordering::SeqCst);
        });
        abort.trigger();
        caller.cancel();
        assert_eq!(view_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn on_cancel_guard_drop_inside_captured_guard_does_not_deadlock() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let token = CancelToken::new();
            let guard_a = token.on_cancel(|| {});
            let guard_b = token.on_cancel(move || drop(guard_a));
            drop(guard_b);
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "dropping a CancelGuard that owns another CancelGuard deadlocked"
        );
        handle.join().unwrap();
    }

    #[test]
    fn on_cancel_dropping_guard_while_earlier_listener_blocks_prevents_callback() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::time::Duration;

        for use_abort_view in [false, true] {
            let caller = CancelToken::new();
            let abort = Arc::new(CancelInner::default());
            let token = if use_abort_view {
                caller.with_abort(Arc::clone(&abort))
            } else {
                caller.clone()
            };

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let _guard_a = token.on_cancel(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });

            let b_ran = Arc::new(AtomicUsize::new(0));
            let b_ran_cb = Arc::clone(&b_ran);
            let guard_b = token.on_cancel(move || {
                b_ran_cb.fetch_add(1, Ordering::SeqCst);
            });

            let trigger_thread = std::thread::spawn(move || {
                if use_abort_view {
                    abort.trigger();
                } else {
                    caller.cancel();
                }
            });

            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("first listener did not start");
            drop(guard_b);
            let _ = release_tx.send(());
            trigger_thread.join().unwrap();

            assert_eq!(
                b_ran.load(Ordering::SeqCst),
                0,
                "use_abort_view={use_abort_view}: dropped guard's pending callback must not run"
            );
        }
    }

    #[test]
    fn on_cancel_panicking_listener_still_notifies_later_listeners() {
        use std::sync::atomic::AtomicBool;

        let token = CancelToken::new();
        let _panicker = token.on_cancel(|| panic!("listener boom"));
        let waiter_woke = Arc::new(AtomicBool::new(false));
        let w = Arc::clone(&waiter_woke);
        let _waiter = token.on_cancel(move || {
            w.store(true, Ordering::SeqCst);
        });

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            token.cancel();
        }))
        .is_err();
        assert!(panicked, "first listener panic should propagate to caller");
        assert!(
            waiter_woke.load(Ordering::SeqCst),
            "later listener must still run when an earlier listener panics"
        );

        // `trigger_catching_panics` notifies every listener without unwinding the scheduler.
        let inner = Arc::new(CancelInner::default());
        let token2 = CancelToken {
            caller: Arc::clone(&inner),
            abort: None,
        };
        let _panicker2 = token2.on_cancel(|| panic!("scheduler listener boom"));
        let waiter_woke2 = Arc::new(AtomicBool::new(false));
        let w2 = Arc::clone(&waiter_woke2);
        let _waiter2 = token2.on_cancel(move || {
            w2.store(true, Ordering::SeqCst);
        });
        inner.trigger_catching_panics();
        assert!(waiter_woke2.load(Ordering::SeqCst));
    }
}
