use std::time::Duration;

use crate::RunStatus;
use crate::git::state::RecoveryInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackReason {
    TaskFailed,
    FailedOnChanges,
    EmptyCommit,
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
    ApplyingChanges {
        targeted_count: usize,
    },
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

/// Structured lifecycle sink so callers (the standalone CLI or `vite-plus`) own all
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
