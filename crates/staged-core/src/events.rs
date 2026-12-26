use std::path::Path;
use std::time::Duration;

use crate::RunStatus;
use crate::git::settle::RecoveryInfo;
use crate::resolver::ResolveError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackReason {
    TaskFailed,
    FailedOnChanges,
    MergeConflict,
    Cancelled,
    ResolveFailed,
}

/// Lifecycle events. New variants may be added in minor releases, so hosts should ignore the
/// ones they do not handle.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event<'a> {
    RepoInspected {
        staged_count: usize,
        partial_count: usize,
    },
    NoStagedFiles,
    NoMatchingTasks,
    /// An earlier run was killed before it could restore the working tree, or its rollback failed.
    /// The unstaged edits it had hidden are now back.
    InterruptedRunRestored {
        files: &'a [String],
    },
    /// An earlier run was killed, or its rollback failed, and its backup has edits that are not on
    /// disk. The files changed since, so only the user can tell which version counts.
    InterruptedRunFound {
        /// Holds `backup.index` with the working tree as it was, and hidden untracked files in
        /// `untracked-vault`.
        run_dir: &'a Path,
        /// `git diff <index_tree> <backup_ref>` shows the edits. Delete the ref to stop
        /// this event. `None` for `--no-stash` runs: delete `run_dir` instead.
        backup_ref: Option<&'a str>,
        /// Tree of the index before that run. In `git commit -a`, every edit was staged, so this is
        /// the commit before.
        index_tree: Option<&'a str>,
        /// Tracked files that differ from the backup. Empty when that is unknown.
        files: &'a [String],
        /// Hidden untracked files that are still in `run_dir`, because something else is in
        /// their place.
        untracked_files: &'a [String],
    },
    /// `RunOptions::cache` has no effect on this run.
    CacheUnavailable {
        reason: &'a str,
    },
    /// The task declares inputs, but it can never be skipped.
    InputsUnusable {
        task_index: usize,
        label: &'a str,
        reason: &'a str,
    },
    /// The task was skipped because it already passed in exactly this state.
    TaskCached {
        task_index: usize,
        label: &'a str,
        file_count: usize,
    },
    BackupCreated {
        backup_ref: &'a str,
    },
    UnstagedHidden {
        file_count: usize,
    },
    TaskQueued {
        task_index: usize,
        label: &'a str,
        file_count: usize,
    },
    TaskStarted {
        task_index: usize,
        label: &'a str,
        file_count: usize,
    },
    CommandStarted {
        task_index: usize,
        command: &'a str,
        chunk_index: usize,
        chunk_total: usize,
    },
    CommandFinished {
        task_index: usize,
        command: &'a str,
        exit_code: Option<i32>,
        stdout: &'a [u8],
        stderr: &'a [u8],
        duration: Duration,
    },
    /// A command could not be started, for example because the program does not exist.
    CommandSpawnFailed {
        task_index: usize,
        command: &'a str,
        error: &'a std::io::Error,
    },
    /// A command or callback was skipped because an earlier step failed or the run was cancelled.
    CommandSkipped {
        task_index: usize,
        command: &'a str,
    },
    TaskFinished {
        task_index: usize,
        label: &'a str,
        success: bool,
        duration: Duration,
    },
    /// Code of a resolver failed when no task ran any more. The run fails as with a failed task.
    ResolverFailed {
        error: &'a ResolveError,
    },
    ApplyingChanges {
        targeted_count: usize,
    },
    /// Hidden edits overlap what the tasks changed. When the run reverts, the rollback follows. When
    /// `run` returns an error, only this event says where the edits are.
    MergeConflict {
        recovery: &'a RecoveryInfo,
    },
    RollbackStarted {
        reason: RollbackReason,
    },
    RollbackFinished {
        preserved_recovery: bool,
    },
    Completed {
        status: RunStatus,
        duration: Duration,
    },
}

/// Structured lifecycle sink so callers (the standalone CLI or another host) own all
/// formatting, logging, and snapshot output without hardcoded stdout in `staged-core`.
pub trait EventSink: Send + Sync {
    fn on_event(&self, event: Event<'_>);
}

/// Event sink that ignores all events.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn on_event(&self, _event: Event<'_>) {}
}
