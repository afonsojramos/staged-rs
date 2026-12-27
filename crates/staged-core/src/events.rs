use std::path::PathBuf;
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
    /// Backup ref name (`refs/staged-backup/<id>`), or `None` for `--no-stash` runs.
    pub backup_ref: Option<String>,
    /// Commit OID observed at [`Self::backup_ref`] during recovery, used to guard ref deletion.
    pub backup_commit: Option<String>,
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
        let backup_ref = self.backup_ref.as_deref()?;
        let diff_base = self.diff_base.as_deref()?;
        (!self.files.is_empty() || self.untracked_files.is_empty())
            .then(|| format!("git diff {diff_base} {backup_ref}"))
    }

    /// Suggested Git command to dismiss this backup ref once recovery is complete, pinned to the
    /// observed commit OID so a repointed ref is never deleted.
    pub fn delete_ref_command(&self) -> Option<String> {
        let backup_ref = self.backup_ref.as_deref()?;
        let backup_commit = self.backup_commit.as_deref()?;
        Some(format!(
            "git update-ref --no-deref -d {backup_ref} {backup_commit}"
        ))
    }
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
        backup: &'a InterruptedBackup,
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
    /// Hidden edits overlap what the tasks changed. Emitted whenever a conflict produces recovery
    /// information, whether or not the run also failed for another reason or rolls back afterward.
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
