use std::path::PathBuf;
use std::time::Duration;

use crate::RunStatus;
use crate::git::settle::{BackupRef, RecoveryInfo};
use crate::resolver::ResolveError;

/// Why the engine is rolling back the working tree and index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RollbackReason {
    /// A task command or callback failed (or failed to spawn).
    TaskFailed,
    /// Tasks modified tracked files (or staged changes under `--check`).
    FailedOnChanges,
    /// Restoring hidden unstaged edits conflicted with task modifications.
    MergeConflict,
    /// The run was cancelled via [`crate::CancelToken`].
    Cancelled,
    /// An impure [`crate::CommandResolver`] returned an error.
    ResolveFailed,
}

/// Details of an interrupted or failed previous run whose backup still holds changes that differ
/// from the current working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InterruptedBackup {
    /// Per-run directory holding `backup.index` and any vaulted untracked files.
    pub run_dir: PathBuf,
    /// Directory storing vaulted untracked files when [`Self::untracked_files`] is non-empty.
    pub vault_dir: Option<PathBuf>,
    /// Manifest file mapping vault entry numbers to repo-relative paths, when present.
    pub vault_manifest: Option<PathBuf>,
    /// Pinned backup ref (`refs/staged-backup/<id>`) and its observed commit OID, or `None` for
    /// `--no-stash` runs or missing refs.
    pub backup_ref: Option<BackupRef>,
    /// Git object (pre-run index tree `O`, or parent commit in `git commit -a`) to diff
    /// [`Self::backup_ref`] against.
    pub diff_base: Option<String>,
    /// Tracked files that differ from the backup. Empty when unknown.
    pub files: Vec<String>,
    /// Hidden untracked files still stored in [`Self::vault_dir`].
    pub untracked_files: Vec<String>,
}

impl InterruptedBackup {
    /// Suggested Git command to inspect tracked differences against this backup, when available.
    pub fn diff_command(&self) -> Option<String> {
        let backup_ref = self.backup_ref.as_ref()?;
        let diff_base = self.diff_base.as_deref()?;
        (!self.files.is_empty() || self.untracked_files.is_empty())
            .then(|| format!("git diff {diff_base} {}", backup_ref.name))
    }

    /// Suggested Git command to dismiss this backup ref once recovery is complete, pinned to the
    /// observed commit OID so a repointed ref is never deleted.
    pub fn delete_ref_command(&self) -> Option<String> {
        self.backup_ref.as_ref().map(BackupRef::delete_command)
    }
}

/// Lifecycle events emitted during [`crate::run()`].
///
/// Both the enum and every struct variant are `#[non_exhaustive]`, so hosts should include `..`
/// when destructuring variants and a wildcard arm for future events.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event<'a> {
    /// Git status inspection finished.
    #[non_exhaustive]
    RepoInspected {
        /// Number of files selected for matching.
        staged_count: usize,
        /// Number of partially staged files with unstaged working-tree edits.
        partial_count: usize,
    },
    /// No files were selected for the run.
    NoStagedFiles,
    /// Selected files did not match any configured task.
    NoMatchingTasks,
    /// An earlier run was killed before it could restore the working tree, or its rollback failed.
    /// The unstaged edits it had hidden are now back.
    #[non_exhaustive]
    InterruptedRunRestored {
        /// Repo-relative paths whose hidden edits were automatically restored.
        files: &'a [String],
    },
    /// An earlier run was killed, or its rollback failed, and its backup has edits that are not on
    /// disk. The files changed since, so only the user can tell which version counts.
    #[non_exhaustive]
    InterruptedRunFound {
        /// Details and recovery commands for the preserved backup.
        backup: &'a InterruptedBackup,
    },
    /// `RunOptions::cache` has no effect on this run.
    #[non_exhaustive]
    CacheUnavailable {
        /// Human-readable reason whole-repository caching is disabled for this run.
        reason: &'a str,
    },
    /// The task declares inputs, but it can never be skipped.
    #[non_exhaustive]
    InputsUnusable {
        /// Zero-based index of the task in declaration order.
        task_index: usize,
        /// Display label of the task.
        label: &'a str,
        /// Human-readable explanation of why `inputs` cannot be digested.
        reason: &'a str,
    },
    /// The task was skipped because it already passed in exactly this state.
    #[non_exhaustive]
    TaskCached {
        /// Zero-based index of the task in declaration order.
        task_index: usize,
        /// Display label of the task.
        label: &'a str,
        /// Number of files matched by the task.
        file_count: usize,
    },
    /// Backup commit was pinned at a private ref under `refs/staged-backup/`.
    #[non_exhaustive]
    BackupCreated {
        /// Full Git ref name (for example `"refs/staged-backup/0123456789abcdef"`).
        backup_ref: &'a str,
    },
    /// Unstaged tracked and/or untracked edits were hidden before running tasks.
    #[non_exhaustive]
    UnstagedHidden {
        /// Total count of hidden tracked and untracked files.
        file_count: usize,
    },
    /// A task was queued for scheduling.
    #[non_exhaustive]
    TaskQueued {
        /// Zero-based index of the task in declaration order.
        task_index: usize,
        /// Display label of the task.
        label: &'a str,
        /// Number of files matched by the task.
        file_count: usize,
    },
    /// A worker started executing the task.
    #[non_exhaustive]
    TaskStarted {
        /// Zero-based index of the task in declaration order.
        task_index: usize,
        /// Display label of the task.
        label: &'a str,
        /// Number of files matched by the task.
        file_count: usize,
    },
    /// A command invocation (or argument chunk) started.
    #[non_exhaustive]
    CommandStarted {
        /// Zero-based index of the owning task.
        task_index: usize,
        /// Display title of the command or callback.
        command: &'a str,
        /// Zero-based index of this argument chunk.
        chunk_index: usize,
        /// Total number of argument chunks for this command.
        chunk_total: usize,
    },
    /// A command invocation (or callback) finished or was terminated.
    #[non_exhaustive]
    CommandFinished {
        /// Zero-based index of the owning task.
        task_index: usize,
        /// Display title of the command or callback.
        command: &'a str,
        /// Zero-based index of this argument chunk.
        chunk_index: usize,
        /// Total number of argument chunks for this command.
        chunk_total: usize,
        /// Process exit code, or `None` if terminated by a signal / cancellation.
        exit_code: Option<i32>,
        /// `true` when this invocation was stopped by caller cancellation or fail-fast abort
        /// (distinct from an independent crash such as `SIGSEGV`).
        cancelled: bool,
        /// Captured standard output bytes (bounded to 16 MiB per stream, plus a short truncation
        /// notice when exceeded; applies to callbacks as well).
        stdout: &'a [u8],
        /// Captured standard error bytes (bounded to 16 MiB per stream, plus a short truncation
        /// notice when exceeded).
        stderr: &'a [u8],
        /// `true` when `stdout` or `stderr` exceeded the 16 MiB capture limit and was truncated.
        truncated: bool,
        /// Elapsed execution time of this invocation.
        duration: Duration,
    },
    /// A command could not be started, for example because the program does not exist.
    #[non_exhaustive]
    CommandSpawnFailed {
        /// Zero-based index of the owning task.
        task_index: usize,
        /// Display title of the command.
        command: &'a str,
        /// Zero-based index of the chunk that failed to spawn.
        chunk_index: usize,
        /// Total number of argument chunks for this command.
        chunk_total: usize,
        /// Underlying OS spawn error.
        error: &'a std::io::Error,
    },
    /// A command or callback was skipped because an earlier step failed or the run was cancelled.
    #[non_exhaustive]
    CommandSkipped {
        /// Zero-based index of the owning task.
        task_index: usize,
        /// Display title of the command or callback.
        command: &'a str,
        /// Zero-based index of the skipped chunk.
        chunk_index: usize,
        /// Total number of argument chunks for this command.
        chunk_total: usize,
    },
    /// A task finished executing all its steps (or stopped early due to failure/cancellation).
    #[non_exhaustive]
    TaskFinished {
        /// Zero-based index of the task in declaration order.
        task_index: usize,
        /// Display label of the task.
        label: &'a str,
        /// `true` if every step in the task succeeded.
        success: bool,
        /// `true` if the task stopped because of cancellation or fail-fast abort.
        cancelled: bool,
        /// Elapsed wall-clock duration of the task.
        duration: Duration,
    },
    /// Code of a resolver failed when no task ran any more. The run fails as with a failed task.
    #[non_exhaustive]
    ResolverFailed {
        /// Error returned by [`crate::CommandResolver::finished`].
        error: &'a ResolveError,
    },
    /// Staging task modifications and merging hidden edits back.
    #[non_exhaustive]
    ApplyingChanges {
        /// Number of unique repo-relative files matched by executed tasks.
        targeted_count: usize,
    },
    /// Hidden edits overlap what the tasks changed. Emitted whenever a conflict produces recovery
    /// information, whether or not the run also failed for another reason or rolls back afterward.
    #[non_exhaustive]
    MergeConflict {
        /// Patch path, backup location, and conflicted file list.
        recovery: &'a RecoveryInfo,
    },
    /// Working tree and index rollback is starting.
    #[non_exhaustive]
    RollbackStarted {
        /// Reason the rollback was triggered.
        reason: RollbackReason,
    },
    /// Working tree and index rollback completed.
    #[non_exhaustive]
    RollbackFinished {
        /// `true` when a recovery patch or preserved backup was left on disk for the user.
        preserved_recovery: bool,
    },
    /// The pinned backup snapshot created by [`Event::BackupCreated`] was deleted because the
    /// repository no longer needs it.
    #[non_exhaustive]
    BackupDiscarded {
        /// Ref name (`refs/staged-backup/<id>`) that was deleted.
        backup_ref: &'a str,
    },
    /// The run finished with a final [`RunStatus`].
    #[non_exhaustive]
    Completed {
        /// Final status of the run.
        status: RunStatus,
        /// Total wall-clock duration of the run.
        duration: Duration,
    },
}

/// Structured lifecycle sink so callers (the standalone CLI or another host) own all
/// formatting, logging, and snapshot output without hardcoded stdout in `staged-core`.
pub trait EventSink: Send + Sync {
    /// Handle one lifecycle event emitted synchronously by the engine.
    fn on_event(&self, event: Event<'_>);
}

impl<F> EventSink for F
where
    F: Fn(Event<'_>) + Send + Sync,
{
    fn on_event(&self, event: Event<'_>) {
        self(event);
    }
}

/// Event sink that ignores all events.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn on_event(&self, _event: Event<'_>) {}
}
