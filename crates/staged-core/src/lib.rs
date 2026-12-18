pub mod events;
pub mod exec;
pub mod git;
pub mod glob;
pub mod resolver;
pub mod scheduler;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use thiserror::Error;

pub use crate::events::{Event, EventSink, NoopEventSink, RollbackReason};
pub use crate::exec::{CommandOutput, DEFAULT_MAX_ARG_LENGTH};
pub use crate::git::GitError;
pub use crate::git::inspect::{RepoSnapshot, StagedFile, StagedState, inspect_repo};
pub use crate::git::state::{ApplyOutcome, GitSession, RecoveryInfo};
pub use crate::glob::{GlobError, GlobMatcher, GlobPattern};
pub use crate::resolver::{
    CommandResolver, CommandSpec, ResolveContext, ResolveError, ResolvedTask, StaticRule,
    StaticRules,
};
pub use crate::scheduler::TaskResult;

/// Shared cancellation flag wired to SIGINT/SIGTERM by the CLI or an embedding host (`vite-plus`).
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Working directory where glob patterns and relative paths are anchored.
    pub cwd: PathBuf,
    /// Optional explicit repo root (for monorepo sub-package invocations, e.g. vite-plus#2177).
    pub repo_root: Option<PathBuf>,
    /// Create backup & hide unstaged hunks before running tasks (`false` for `--no-stash`).
    pub stash: bool,
    /// Roll back to pre-run snapshot on task failure, conflict, or SIGINT.
    pub revert: bool,
    /// Fail the run if any task modifies a targeted staged file (`--fail-on-changes`).
    pub fail_on_changes: bool,
    /// Allow tasks to produce an empty staged diff without failing.
    pub allow_empty: bool,
    /// Max parallel tasks for disjoint file sets (defaults to available parallelism).
    pub concurrency: usize,
    /// Max command-line length before chunking file arguments (24KB Win / 128KB Unix).
    pub max_arg_length: Option<usize>,
    /// Emit full task stdout/stderr even on success (`--verbose`).
    pub verbose: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        let concurrency =
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            repo_root: None,
            stash: true,
            revert: true,
            fail_on_changes: false,
            allow_empty: false,
            concurrency,
            max_arg_length: None,
            verbose: false,
        }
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
pub struct RunOutcome {
    pub status: RunStatus,
    pub modified_files: Vec<String>,
    pub recovery: Option<RecoveryInfo>,
    pub task_results: Vec<TaskResult>,
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Resolve(#[from] ResolveError),
}

/// Execute the full staged-file task pipeline.
pub fn run(
    options: &RunOptions,
    resolver: &dyn CommandResolver,
    sink: &dyn EventSink,
    cancel: &CancelToken,
) -> Result<RunOutcome, EngineError> {
    let run_started = Instant::now();
    let search_dir = options.repo_root.as_deref().unwrap_or(&options.cwd);

    // Phase 1: Resolve repo topology, acquire exclusive lock, and inspect status.
    let (repo_root, git_dir) = git::inspect::resolve_repo_paths(search_dir)?;
    let lock = git::inspect::RepoLock::acquire(&git_dir)?;
    let snapshot = git::inspect::inspect_repo_locked(repo_root, git_dir, &options.cwd)?;

    let partial_count = snapshot
        .staged_files
        .iter()
        .filter(|f| f.state == StagedState::PartiallyStaged)
        .count();

    sink.on_event(Event::RepoInspected {
        staged_count: snapshot.staged_files.len(),
        partial_count,
    });

    let mut session = GitSession::begin(snapshot, lock, options.stash);

    if session.snapshot().staged_files.is_empty() {
        session.mark_finalized();
        sink.on_event(Event::NoStagedFiles);
        sink.on_event(Event::Completed {
            status: RunStatus::NoStagedFiles,
            duration: run_started.elapsed(),
        });
        return Ok(RunOutcome {
            status: RunStatus::NoStagedFiles,
            modified_files: Vec::new(),
            recovery: None,
            task_results: Vec::new(),
        });
    }

    let matcher = GlobMatcher;

    // Fast path for pure resolvers: match rules BEFORE creating backups or touching disk,
    // so commits with zero matching rules exit in ~5ms with zero repo mutation.
    let mut resolved_tasks: Option<Vec<ResolvedTask>> = None;
    if resolver.is_pure() {
        let ctx = ResolveContext {
            repo_root: &session.snapshot().repo_root,
            cwd: &options.cwd,
            staged_files: &session.snapshot().staged_files,
            matcher: &matcher,
        };
        let tasks = resolver.resolve(&ctx)?;
        if tasks.is_empty() {
            session.mark_finalized();
            sink.on_event(Event::NoMatchingTasks);
            sink.on_event(Event::Completed {
                status: RunStatus::NoMatchingTasks,
                duration: run_started.elapsed(),
            });
            return Ok(RunOutcome {
                status: RunStatus::NoMatchingTasks,
                modified_files: Vec::new(),
                recovery: None,
                task_results: Vec::new(),
            });
        }
        resolved_tasks = Some(tasks);
    }

    // Phase 2 & 3: Backup O + B and hide unstaged working-tree edits.
    if options.stash {
        if let Some(backup_ref) = session.create_backup()? {
            sink.on_event(Event::BackupCreated {
                backup_ref: &backup_ref,
            });
        }
        let hidden_count = session.hide_unstaged(true, true)?;
        sink.on_event(Event::UnstagedHidden {
            file_count: hidden_count,
        });
    }

    // Phase 4a: Impure resolvers (e.g. arbitrary JS functions) execute after unstaged work
    // is safely backed up and hidden.
    let tasks = if let Some(t) = resolved_tasks {
        t
    } else {
        let ctx = ResolveContext {
            repo_root: &session.snapshot().repo_root,
            cwd: &options.cwd,
            staged_files: &session.snapshot().staged_files,
            matcher: &matcher,
        };
        match resolver.resolve(&ctx) {
            Ok(tasks) if tasks.is_empty() => {
                if options.stash {
                    session.rollback(false)?;
                } else {
                    session.mark_finalized();
                }
                sink.on_event(Event::NoMatchingTasks);
                sink.on_event(Event::Completed {
                    status: RunStatus::NoMatchingTasks,
                    duration: run_started.elapsed(),
                });
                return Ok(RunOutcome {
                    status: RunStatus::NoMatchingTasks,
                    modified_files: Vec::new(),
                    recovery: None,
                    task_results: Vec::new(),
                });
            }
            Ok(tasks) => tasks,
            Err(err) => {
                if options.stash && options.revert {
                    sink.on_event(Event::RollbackStarted {
                        reason: RollbackReason::ResolveFailed,
                    });
                    session.rollback(false)?;
                    sink.on_event(Event::RollbackFinished {
                        preserved_recovery: false,
                    });
                } else {
                    session.restore_hidden_preserving_task_edits()?;
                }
                return Err(EngineError::Resolve(err));
            }
        }
    };

    // Phase 4b: Execute tasks across the overlap dependency DAG.
    let targeted_files: BTreeSet<String> =
        tasks.iter().flat_map(|t| t.files.iter().cloned()).collect();
    session.snapshot_pre_task_worktree(&targeted_files);

    let repo_to_cwd_rel: HashMap<&str, &str> = session
        .snapshot()
        .staged_files
        .iter()
        .map(|f| (f.repo_path.as_str(), f.cwd_rel_path.as_str()))
        .collect();

    let max_arg_length = options.max_arg_length.unwrap_or(DEFAULT_MAX_ARG_LENGTH);
    let sched = scheduler::run_tasks(
        &tasks,
        &repo_to_cwd_rel,
        &options.cwd,
        options.concurrency,
        max_arg_length,
        cancel,
        sink,
    );

    if sched.cancelled {
        if options.stash && options.revert {
            sink.on_event(Event::RollbackStarted {
                reason: RollbackReason::Cancelled,
            });
            session.rollback(false)?;
            sink.on_event(Event::RollbackFinished {
                preserved_recovery: false,
            });
        } else {
            session.restore_hidden_preserving_task_edits()?;
        }
        sink.on_event(Event::Completed {
            status: RunStatus::Cancelled,
            duration: run_started.elapsed(),
        });
        return Ok(RunOutcome {
            status: RunStatus::Cancelled,
            modified_files: Vec::new(),
            recovery: None,
            task_results: sched.results,
        });
    }

    if sched.any_failed {
        if options.stash && options.revert {
            sink.on_event(Event::RollbackStarted {
                reason: RollbackReason::TaskFailed,
            });
            session.rollback(false)?;
            sink.on_event(Event::RollbackFinished {
                preserved_recovery: false,
            });
        } else {
            session.restore_hidden_preserving_task_edits()?;
        }
        sink.on_event(Event::Completed {
            status: RunStatus::TaskFailed,
            duration: run_started.elapsed(),
        });
        return Ok(RunOutcome {
            status: RunStatus::TaskFailed,
            modified_files: Vec::new(),
            recovery: None,
            task_results: sched.results,
        });
    }

    // Phase 5: Scoped re-staging + 3-way merge of partially-staged files.
    sink.on_event(Event::ApplyingChanges {
        targeted_count: targeted_files.len(),
    });

    let apply_outcome = session.apply_and_merge(
        &targeted_files,
        options.fail_on_changes,
        options.allow_empty,
        options.revert,
    )?;

    let outcome = match apply_outcome {
        ApplyOutcome::Clean { modified_files } => RunOutcome {
            status: RunStatus::Success,
            modified_files,
            recovery: None,
            task_results: sched.results,
        },
        ApplyOutcome::FailedOnChanges { modified_files } => {
            if options.stash && options.revert {
                sink.on_event(Event::RollbackStarted {
                    reason: RollbackReason::FailedOnChanges,
                });
                sink.on_event(Event::RollbackFinished {
                    preserved_recovery: false,
                });
            }
            RunOutcome {
                status: RunStatus::FailedOnChanges,
                modified_files,
                recovery: None,
                task_results: sched.results,
            }
        }
        ApplyOutcome::EmptyCommit => {
            if options.stash && options.revert {
                sink.on_event(Event::RollbackStarted {
                    reason: RollbackReason::EmptyCommit,
                });
                sink.on_event(Event::RollbackFinished {
                    preserved_recovery: false,
                });
            }
            RunOutcome {
                status: RunStatus::EmptyCommit,
                modified_files: Vec::new(),
                recovery: None,
                task_results: sched.results,
            }
        }
        ApplyOutcome::Conflict(recovery) => {
            sink.on_event(Event::MergeConflict {
                recovery: &recovery,
            });
            if options.stash && options.revert {
                sink.on_event(Event::RollbackStarted {
                    reason: RollbackReason::MergeConflict,
                });
                sink.on_event(Event::RollbackFinished {
                    preserved_recovery: true,
                });
            }
            RunOutcome {
                status: RunStatus::MergeConflict,
                modified_files: Vec::new(),
                recovery: Some(recovery),
                task_results: sched.results,
            }
        }
    };

    sink.on_event(Event::Completed {
        status: outcome.status,
        duration: run_started.elapsed(),
    });

    Ok(outcome)
}
