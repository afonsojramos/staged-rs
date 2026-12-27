//! Embeddable, zero-C Rust engine for running tasks on Git staged files.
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
mod resolver;
mod run;
mod scheduler;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use thiserror::Error;

pub use crate::access::Access;
pub use crate::cache::CacheMode;
pub use crate::events::{Event, EventSink, NoopEventSink, RollbackReason};
pub use crate::exec::{CommandOutput, DEFAULT_MAX_ARG_LENGTH, ProcessTree};
pub use crate::git::GitError;
pub use crate::git::inspect::{StagedFile, StagedState};
pub use crate::git::settle::RecoveryInfo;
pub use crate::glob::GlobError;
pub use crate::inputs::Inputs;
pub use crate::resolver::{
    CallbackResult, CommandResolver, CommandSpec, CompiledPatterns, FilePatterns, ResolveContext,
    ResolveError, ResolvedTask, StaticRule, StaticRules, TaskAction, TaskCallback,
};
pub use crate::run::{CacheStatus, PlannedTask, RunPlan, clear_cache, plan, run};
pub use crate::scheduler::TaskResult;

/// Cancels a run. The CLI does this on SIGINT, SIGTERM, or SIGHUP, and an embedding host does it from
/// its own signal handling.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicU32>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call this once for every signal. The first one ends the tasks, and then the run puts the files in
    /// order. It waits up to 30 seconds for a Git command that hangs, and less after a few more signals.
    pub fn cancel(&self) {
        self.0.fetch_add(1, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.signals() > 0
    }

    pub(crate) fn signals(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Working directory where glob patterns and relative paths are anchored.
    pub cwd: PathBuf,
    /// Optional explicit repo root (for monorepo sub-package invocations, e.g. vite-plus#2177).
    pub repo_root: Option<PathBuf>,
    /// Run tasks against all tracked files in the repository instead of only staged files (`--all`).
    /// `lint-staged --all` also turns `stash` off and `allow_empty` on, unless the user says
    /// otherwise.
    ///
    /// Tasks can then change files that only have unstaged changes. When tasks see these changes,
    /// the file is not staged, also when a task runs `git add` on it.
    pub all: bool,
    /// Create backup snapshot before running tasks (`false` for `--no-stash`).
    pub stash: bool,
    /// Hide unstaged changes of partially-staged files before running tasks (`true` by default).
    pub hide_partially_staged: bool,
    /// Hide ALL unstaged tracked changes before running tasks (`--hide-unstaged`, `false` by default).
    pub hide_unstaged: bool,
    /// Hide ALL unstaged tracked changes AND untracked non-ignored files before running tasks
    /// (`--hide-all`, `false` by default). Supersedes `hide_partially_staged` and `hide_unstaged`.
    pub hide_all: bool,
    /// Roll back to pre-run snapshot on task failure, conflict, or SIGINT.
    pub revert: bool,
    /// Fail the run if any task changes a tracked file (`--fail-on-changes`). As in lint-staged, a
    /// change that the task stages itself does not count.
    pub fail_on_changes: bool,
    /// With `fail_on_changes`, changes that a task stages itself count too (`--check`).
    pub fail_on_staged_changes: bool,
    /// Allow tasks to undo everything that is staged. Without it, the run fails, because the commit
    /// would be empty.
    pub allow_empty: bool,
    /// Pass file paths relative to each command's cwd instead of absolute paths (`--relative`).
    pub relative: bool,
    /// Run all tasks to completion even if one fails before rolling back (`--continue-on-error`).
    pub continue_on_error: bool,
    /// Optional Git diff range (e.g. `"origin/main...HEAD"`) to run against instead of staged files.
    /// `lint-staged --diff` also turns `stash` off, unless the user passes `--stash`. As with `all`,
    /// files that only have unstaged changes are not staged.
    pub diff: Option<String>,
    /// Optional `--diff-filter` (defaults to `"ACMR"`). With `D`, tasks get the names of deleted
    /// files.
    pub diff_filter: Option<String>,
    /// Max tasks that run in parallel (defaults to available parallelism).
    pub concurrency: usize,
    /// Which tasks to skip because they already passed (`--cache`, `--no-cache`).
    pub cache: CacheMode,
    /// Max command-line length before chunking file arguments (24KB Win / 128KB Unix).
    pub max_arg_length: Option<usize>,
    /// Extra environment variables for every spawned task command, such as `FORCE_COLOR` or
    /// `NO_COLOR` to match the host's color support.
    pub task_env: Vec<(OsString, OsString)>,
}

impl Default for RunOptions {
    fn default() -> Self {
        let concurrency =
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            repo_root: None,
            all: false,
            stash: true,
            hide_partially_staged: true,
            hide_unstaged: false,
            hide_all: false,
            revert: true,
            fail_on_changes: false,
            fail_on_staged_changes: false,
            allow_empty: false,
            relative: false,
            continue_on_error: false,
            diff: None,
            diff_filter: None,
            concurrency,
            cache: CacheMode::default(),
            max_arg_length: None,
            task_env: Vec::new(),
        }
    }
}

impl RunOptions {
    /// Whether a failed run undoes what its tasks changed, which needs the backup.
    pub(crate) fn reverts(&self) -> bool {
        self.stash && self.revert
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum EngineError {
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Resolve(#[from] ResolveError),
    /// The run failed, and then its rollback did too.
    #[error("{error}\n{rollback}")]
    RollbackFailed {
        error: Box<Self>,
        rollback: GitError,
    },
}
