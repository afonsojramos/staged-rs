//! Embeddable, zero-C Rust engine for running tasks on Git staged files.
//!
//! Call [`run`] with [`RunOptions`], a [`CommandResolver`] (such as [`StaticRules`] or a host
//! callback bridge), an [`EventSink`] for structured progress events, and a [`CancelToken`] wired
//! to signal handling.
//!
//! `staged-core` uses low-level Git plumbing (`write-tree`, an isolated `GIT_INDEX_FILE`,
//! `checkout-index`, batched parallel `git merge-file`, and `read-tree --reset`) instead of
//! `git stash` or `git reset --hard`, keeping `MERGE_HEAD`, `REBASE_HEAD`, untracked files, and
//! concurrent worktrees safe.

mod access;
mod cache;
pub mod events;
pub mod exec;
pub mod git;
pub mod glob;
mod inputs;
pub mod resolver;
pub mod scheduler;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use thiserror::Error;

pub use crate::access::Access;
pub use crate::cache::CacheMode;
pub use crate::events::{Event, EventSink, NoopEventSink, RollbackReason};
use crate::exec::ExecContext;
pub use crate::exec::{CommandOutput, DEFAULT_MAX_ARG_LENGTH};
pub use crate::git::GitError;
pub use crate::git::inspect::{RepoSnapshot, StagedFile, StagedState, inspect_repo};
use crate::git::interrupted::Interrupted;
pub use crate::git::state::{ApplyOptions, ApplyOutcome, GitSession, RecoveryInfo};
pub use crate::glob::{GlobError, GlobMatcher, GlobPattern};
pub use crate::inputs::Inputs;
pub use crate::resolver::{
    CallbackResult, CommandResolver, CommandSpec, CompiledPatterns, FilePatterns, ResolveContext,
    ResolveError, ResolvedTask, StaticRule, StaticRules, TaskAction, TaskCallback,
};
pub use crate::scheduler::TaskResult;

/// Shared cancellation flag that the CLI sets on SIGINT, SIGTERM, or SIGHUP, and that an
/// embedding host (`vite-plus`) sets from its own signal handling.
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
    /// Emit full task stdout/stderr even on success (`--verbose`).
    pub verbose: bool,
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
            verbose: false,
            task_env: Vec::new(),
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
    report_interrupted_runs(&lock, &repo_root, &git_dir, sink);
    resolver.started(&repo_root);

    let (mut snapshot, details) = if options.all {
        git::inspect::inspect_all(repo_root, git_dir, &options.cwd)?
    } else if let Some(ref diff_spec) = options.diff {
        let diff_args = resolver::split_shell_words(diff_spec);
        let filter = options.diff_filter.as_deref().unwrap_or("ACMR");
        git::inspect::inspect_diff(repo_root, git_dir, &options.cwd, &diff_args, filter)?
    } else {
        git::inspect::inspect_staged(
            repo_root,
            git_dir,
            &options.cwd,
            options.diff_filter.as_deref(),
            options.hide_all,
        )?
    };
    if options.hide_all && (options.all || options.diff.is_some()) {
        snapshot.untracked_files = git::inspect::list_untracked(&snapshot)?;
    }
    // Git can neither back up, hide, nor stage anything next to a file with conflicts.
    let is_merged = details.unmerged.is_empty();
    if !is_merged && (options.stash || options.hide_unstaged || options.hide_all) {
        return Err(GitError::UnmergedEntries(details.unmerged).into());
    }
    let nothing_staged = details.staged.is_empty();
    let chooses_files = options.all || options.diff.is_some();

    let partial_count = snapshot.partially_staged.len();

    sink.on_event(Event::RepoInspected {
        staged_count: snapshot.staged_files.len(),
        partial_count,
    });

    let mut session = GitSession::begin(snapshot, lock, options.stash)
        .with_details(details, chooses_files)
        .with_revert(options.stash && options.revert)
        .with_hide_untracked(options.hide_all);
    let start = Start {
        run_started,
        is_merged,
        nothing_staged,
    };
    run_in_session(options, resolver, sink, cancel, &mut session, &start).map_err(|error| {
        // Nothing else reports what this cannot bring back.
        match session.abandon() {
            Ok(()) => error,
            Err(rollback) => EngineError::RollbackFailed {
                error: Box::new(error),
                rollback,
            },
        }
    })
}

/// What is known about a run before its session begins.
struct Start {
    run_started: Instant,
    /// Whether the index is free of conflicts.
    is_merged: bool,
    nothing_staged: bool,
}

/// After an error, the caller restores what is not restored yet.
fn run_in_session(
    options: &RunOptions,
    resolver: &dyn CommandResolver,
    sink: &dyn EventSink,
    cancel: &CancelToken,
    session: &mut GitSession,
    start: &Start,
) -> Result<RunOutcome, EngineError> {
    let &Start {
        run_started,
        is_merged,
        nothing_staged,
    } = start;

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
    let max_arg_length = options.max_arg_length.unwrap_or(DEFAULT_MAX_ARG_LENGTH);

    // Fast path for pure resolvers: match rules BEFORE creating backups or touching disk,
    // so commits with zero matching rules exit in ~5ms with zero repo mutation.
    let mut resolved_tasks: Option<Vec<ResolvedTask>> = None;
    let mut cache_plan: Option<CachePlan> = None;
    let hidden = if is_merged {
        hidden_paths(options, session)
    } else {
        Vec::new()
    };
    let pre_ctx = ResolveContext {
        repo_root: &session.snapshot().repo_root,
        cwd: &options.cwd,
        staged_files: &session.snapshot().staged_files,
        matcher: &matcher,
        max_arg_length,
        hidden: &hidden,
        hides_untracked: options.hide_all,
    };
    if resolver.is_pure_for(&pre_ctx) {
        let tasks = resolver.resolve(&pre_ctx)?;
        if tasks.is_empty() {
            resolver.finished(true)?;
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
        // Everything passed before: exit without a backup or touching the working tree.
        let plan = CachePlan::new(options, session, &tasks, max_arg_length, sink);
        if plan.all_cached() && !cancel.is_cancelled() {
            resolver.finished(true)?;
            let task_results = CachePlan::report_all_cached(&tasks, sink);
            session.mark_finalized();
            sink.on_event(Event::Completed {
                status: RunStatus::Success,
                duration: run_started.elapsed(),
            });
            return Ok(RunOutcome {
                status: RunStatus::Success,
                modified_files: Vec::new(),
                recovery: None,
                task_results,
            });
        }
        cache_plan = Some(plan);
        resolved_tasks = Some(tasks);
    }

    // Phase 2 & 3: Backup O + B (when stash is enabled) and hide unstaged working-tree edits.
    // Even with `--no-stash`, partially-staged unstaged edits are still hidden and restored
    // unless `--no-hide-partially-staged` is set, matching lint-staged 17.
    if options.stash
        && let Some(backup_ref) = session.create_backup()?
    {
        sink.on_event(Event::BackupCreated {
            backup_ref: &backup_ref,
        });
    }
    if is_merged {
        let hidden_count = session.hide_unstaged(
            options.hide_partially_staged,
            options.hide_unstaged || options.hide_all,
        )?;
        if options.stash || hidden_count > 0 {
            sink.on_event(Event::UnstagedHidden {
                file_count: hidden_count,
            });
        }
    }

    // Phase 4a: Impure resolvers (e.g. arbitrary JS functions) execute after unstaged work
    // is safely backed up and hidden.
    let tasks = if let Some(t) = resolved_tasks {
        t
    } else {
        session.watch_resolver(options.fail_on_changes);
        let ctx = ResolveContext {
            repo_root: &session.snapshot().repo_root,
            cwd: &options.cwd,
            staged_files: &session.snapshot().staged_files,
            matcher: &matcher,
            max_arg_length,
            hidden: &hidden,
            hides_untracked: options.hide_all,
        };
        let tasks = match resolver.resolve(&ctx) {
            Ok(tasks) => {
                // Without tasks, a rollback follows, which brings the edits back.
                let changed = if tasks.is_empty() && options.stash {
                    Vec::new()
                } else {
                    session.edits_changed_by_resolver()
                };
                if !changed.is_empty() {
                    let _ = resolver.finished(false);
                    Err(ResolveError::ChangedEdits(changed.join(", ")))
                } else if tasks.is_empty() {
                    resolver.finished(true).map(|()| tasks)
                } else {
                    Ok(tasks)
                }
            }
            Err(err) => {
                // The first error says more.
                let _ = resolver.finished(false);
                Err(err)
            }
        };
        match tasks {
            Ok(tasks) if tasks.is_empty() => {
                if options.stash || session.is_hidden() {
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
                let error = EngineError::Resolve(err);
                return Err(match undo_after_resolver_failure(options, session, sink) {
                    Ok(()) => error,
                    Err(rollback) => EngineError::RollbackFailed {
                        error: Box::new(error),
                        rollback,
                    },
                });
            }
        }
    };

    // Phase 4b: Execute tasks in parallel, except where one writes what another needs.
    let targeted_files: BTreeSet<String> =
        tasks.iter().flat_map(|t| t.files.iter().cloned()).collect();
    let mut cache_plan = match cache_plan {
        Some(plan) => plan,
        None => CachePlan::new(options, session, &tasks, max_arg_length, sink),
    };
    if let Err(err) = session.snapshot_pre_task_worktree(options.fail_on_staged_changes) {
        let _ = resolver.finished(false);
        return Err(err.into());
    }

    let repo_to_file: HashMap<&str, &StagedFile> = session
        .snapshot()
        .staged_files
        .iter()
        .map(|f| (f.repo_path.as_str(), f))
        .collect();

    let abort = AtomicBool::new(false);
    let index_lock = session.index_lock();
    let exec = ExecContext {
        repo_root: &session.snapshot().repo_root,
        default_cwd: &options.cwd,
        max_arg_length,
        continue_on_error: options.continue_on_error,
        task_env: &options.task_env,
        cancel,
        abort: &abort,
        index_lock: &index_lock,
        sink,
    };
    let inputs_cache = cache_plan.inputs_cache(options, session, max_arg_length);
    let schedule = scheduler::Schedule {
        relative_paths: options.relative,
        continue_on_error: options.continue_on_error,
        concurrency: options.concurrency,
        order: &cache_plan.order,
        cached: &cache_plan.cached,
        inputs: inputs_cache.as_ref(),
    };
    let mut sched = scheduler::run_tasks(&tasks, &repo_to_file, &schedule, &exec);
    if let Err(err) = resolver.finished(!sched.cancelled && !sched.any_failed) {
        if cancel.is_cancelled() {
            sched.cancelled = true;
        } else if !sched.any_failed {
            sink.on_event(Event::ResolverFailed { error: &err });
            sched.any_failed = true;
        }
    }
    #[cfg(windows)]
    if sched.cancelled || sched.any_failed {
        session.remove_lock_of_killed_task();
    }
    if let Some(results) = inputs_cache.map(|cache| cache.results) {
        let results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
        cache_plan.record_inputs(options, session, results);
    }

    if sched.cancelled {
        let recovery = if options.stash && options.revert {
            sink.on_event(Event::RollbackStarted {
                reason: RollbackReason::Cancelled,
            });
            session.rollback(false)?;
            sink.on_event(Event::RollbackFinished {
                preserved_recovery: false,
            });
            None
        } else {
            session.keep_task_changes()?
        };
        sink.on_event(Event::Completed {
            status: RunStatus::Cancelled,
            duration: run_started.elapsed(),
        });
        return Ok(RunOutcome {
            status: RunStatus::Cancelled,
            modified_files: Vec::new(),
            recovery,
            task_results: sched.results,
        });
    }

    if sched.any_failed {
        // Fixing one rule's failure usually changes files, but a retry of the same state (the
        // failure came from outside, or was a hook that runs after this one) can skip the rest.
        cache_plan.record(options, session, &sched.results);
        let (modified_files, recovery) = if options.stash && options.revert {
            sink.on_event(Event::RollbackStarted {
                reason: RollbackReason::TaskFailed,
            });
            session.rollback(false)?;
            sink.on_event(Event::RollbackFinished {
                preserved_recovery: false,
            });
            (Vec::new(), None)
        } else if is_merged && !options.fail_on_changes && session.discarded_index().is_none() {
            // Like lint-staged (`updateIndexSkipped`), when rollback is disabled (`--no-stash` or
            // `--no-revert`), still stage fixes from tasks that ran before the failure and restore
            // any hidden unstaged edits.
            sink.on_event(Event::ApplyingChanges {
                targeted_count: targeted_files.len(),
            });
            session.apply_after_task_failure(&targeted_files)?
        } else {
            (Vec::new(), session.keep_task_changes()?)
        };
        sink.on_event(Event::Completed {
            status: RunStatus::TaskFailed,
            duration: run_started.elapsed(),
        });
        return Ok(RunOutcome {
            status: RunStatus::TaskFailed,
            modified_files,
            recovery,
            task_results: sched.results,
        });
    }

    // Git dropped its index while tasks ran, so its commit is dead. Staging into that path would
    // re-create Git's lock file, and a commit that survived (its SIGHUP ignored) would record an
    // empty tree. Restore the working tree and fail instead.
    if let Some(index) = session.discarded_index().map(Path::to_path_buf) {
        if options.stash && options.revert {
            session.rollback(false)?;
        } else if options.stash || session.is_hidden() {
            session.keep_task_changes()?;
        } else {
            session.mark_finalized();
        }
        return Err(EngineError::Git(GitError::IndexDiscarded(index)));
    }

    // Phase 5: Stage the tasks' changes and merge hidden unstaged edits back.
    sink.on_event(Event::ApplyingChanges {
        targeted_count: targeted_files.len(),
    });

    let apply_outcome = session.apply_and_merge(
        &targeted_files,
        ApplyOptions {
            fail_on_changes: options.fail_on_changes,
            fail_on_staged_changes: options.fail_on_staged_changes,
            // With `all` or `diff`, a run does not need a commit.
            allow_empty: options.allow_empty || nothing_staged,
            revert_on_error: options.revert,
            stage_changes: is_merged,
        },
    );
    let apply_outcome = apply_outcome?;

    if let ApplyOutcome::Clean { .. } = &apply_outcome {
        cache_plan.record(options, session, &sched.results);
    }

    let outcome = match apply_outcome {
        ApplyOutcome::Clean { modified_files } => RunOutcome {
            status: RunStatus::Success,
            modified_files,
            recovery: None,
            task_results: sched.results,
        },
        ApplyOutcome::FailedOnChanges {
            modified_files,
            recovery,
        } => {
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
                recovery,
                task_results: sched.results,
            }
        }
        ApplyOutcome::EmptyCommit { modified_files } => RunOutcome {
            status: RunStatus::EmptyCommit,
            modified_files,
            recovery: None,
            task_results: sched.results,
        },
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

/// No task ran yet.
fn undo_after_resolver_failure(
    options: &RunOptions,
    session: &mut GitSession,
    sink: &dyn EventSink,
) -> Result<(), GitError> {
    if options.stash {
        sink.on_event(Event::RollbackStarted {
            reason: RollbackReason::ResolveFailed,
        });
        session.rollback(false)?;
        sink.on_event(Event::RollbackFinished {
            preserved_recovery: false,
        });
    } else if let Some(recovery) = session.keep_task_changes()? {
        sink.on_event(Event::MergeConflict {
            recovery: &recovery,
        });
    }
    Ok(())
}

/// Which tasks a run can skip, how to remember the ones that pass, and which ones wait for others.
struct CachePlan {
    store: cache::Store,
    /// State of the whole repository, for [`CacheMode::All`].
    state: Option<cache::RunState>,
    /// Per task: its digest in that state, or `None` when it is not remembered that way.
    keys: Vec<Option<String>>,
    cached: Vec<bool>,
    order: Vec<scheduler::DagNode>,
}

impl CachePlan {
    fn new(
        options: &RunOptions,
        session: &GitSession,
        tasks: &[ResolvedTask],
        max_arg_length: usize,
        sink: &dyn EventSink,
    ) -> Self {
        let snapshot = session.snapshot();
        let mut plan = Self {
            store: cache::Store::open(&snapshot.git_dir),
            state: None,
            keys: vec![None; tasks.len()],
            cached: vec![false; tasks.len()],
            order: scheduler::plan_order(tasks),
        };
        let needs_state = tasks.iter().any(|task| task.skippable_by().is_none());
        if options.cache == CacheMode::All && needs_state && !options.all && options.diff.is_none()
        {
            let hidden = hidden_paths(options, session);
            match cache::RunState::capture(
                session.git(),
                snapshot,
                visibility(options, session, &hidden),
                &options.task_env,
            ) {
                Ok(state) => plan.state = Some(state),
                Err(reason) => sink.on_event(Event::CacheUnavailable { reason }),
            }
        }
        // What a hidden file looks like to a task is unknown until it is hidden.
        let hidden = hidden_paths(options, session);
        let not_visible: HashSet<&str> = if session.is_hidden() {
            HashSet::new()
        } else {
            let untracked = visibility(options, session, &hidden).hidden_untracked;
            hidden.iter().chain(untracked).map(String::as_str).collect()
        };
        if let Some(inputs) = plan.inputs_cache(options, session, max_arg_length) {
            let cached: Vec<bool> = tasks
                .iter()
                .map(|task| {
                    let key = inputs.key(task, &not_visible);
                    key.is_ok_and(|key| inputs.passed_before(&key))
                })
                .collect();
            plan.cached = cached;
        }
        if let Some(state) = &plan.state {
            for (index, task) in tasks.iter().enumerate() {
                if task.skippable_by().is_none() {
                    let key = state.task_key(
                        task,
                        &snapshot.repo_root,
                        &options.cwd,
                        options.relative,
                        max_arg_length,
                    );
                    plan.cached[index] = key.as_ref().is_some_and(|key| plan.store.contains(key));
                    plan.keys[index] = key;
                }
            }
        }
        // Nothing tells what a task without inputs depends on, so it is only skipped when nothing
        // that runs can change a file. The scheduler looks again at the tasks with inputs.
        let mut running = tasks
            .iter()
            .zip(&plan.cached)
            .filter(|(_, cached)| !**cached);
        if running.any(|(task, _)| task.access != Access::Reads) {
            for (task, cached) in tasks.iter().zip(&mut plan.cached) {
                *cached &= task.skippable_by().is_some();
            }
        }
        plan
    }

    /// Decides about tasks that declare their inputs, unless the cache is off.
    fn inputs_cache<'a>(
        &'a self,
        options: &'a RunOptions,
        session: &'a GitSession,
        max_arg_length: usize,
    ) -> Option<cache::inputs::InputsCache<'a>> {
        (options.cache != CacheMode::Off).then(|| cache::inputs::InputsCache {
            git: session.git(),
            repo_root: &session.snapshot().repo_root,
            default_cwd: &options.cwd,
            relative: options.relative,
            max_arg_length,
            task_env: &options.task_env,
            fails_on: [options.fail_on_changes, options.fail_on_staged_changes],
            store: &self.store,
            results: Mutex::default(),
        })
    }

    /// Remember the tasks with inputs that passed, and forget those that failed. Call it before a
    /// rollback, which hides what the tasks changed.
    fn record_inputs(
        &mut self,
        options: &RunOptions,
        session: &GitSession,
        results: cache::inputs::Results,
    ) {
        // A check that changes a file passes, and the run fails because of the change. Nothing
        // tells which task it was. Without its index, the run was for nothing.
        let counts = session.discarded_index().is_none()
            && (!options.fail_on_changes
                || results.passed.is_empty()
                || session.tasks_changed_nothing());
        let passed = if counts { results.passed } else { Vec::new() };
        self.store.update(passed, &results.failed);
    }

    fn all_cached(&self) -> bool {
        self.cached.iter().all(|&hit| hit)
    }

    fn report_all_cached(tasks: &[ResolvedTask], sink: &dyn EventSink) -> Vec<TaskResult> {
        tasks
            .iter()
            .enumerate()
            .map(|(task_index, task)| {
                sink.on_event(Event::TaskCached {
                    task_index,
                    label: &task.label,
                    file_count: task.files.len(),
                });
                scheduler::cached_result(task_index, task)
            })
            .collect()
    }

    /// Remember the tasks that passed in the state of the whole repository, unless anything changed
    /// since it was captured: then they saw content that the digests do not describe. Forget the
    /// tasks that failed.
    fn record(&mut self, options: &RunOptions, session: &GitSession, results: &[TaskResult]) {
        // Without its index the run is over, and nothing it saw will be committed.
        if session.discarded_index().is_some() {
            return;
        }
        let any_failed = results.iter().any(|result| !result.success);
        let Some(state) = &self.state else {
            // Something that earlier passes did not depend on may be broken now.
            if any_failed && options.cache == CacheMode::Off {
                cache::Store::clear(&session.snapshot().git_dir);
            } else if any_failed {
                self.store.forget_states();
            }
            return;
        };
        let keys = |success: bool| -> Vec<String> {
            results
                .iter()
                .filter(|result| result.success == success && !result.cached)
                .filter_map(|result| self.keys.get(result.task_index).cloned().flatten())
                .collect()
        };
        let (passed, failed) = (keys(true), keys(false));
        let hidden = hidden_paths(options, session);
        let nothing_changed = !passed.is_empty()
            && session.tasks_changed_nothing()
            && state.still_holds(
                session.git(),
                session.snapshot(),
                visibility(options, session, &hidden),
                &options.task_env,
            );
        let passed = if nothing_changed { passed } else { Vec::new() };
        self.store.update(passed, &failed);
    }
}

fn hidden_paths(options: &RunOptions, session: &GitSession) -> Vec<String> {
    session.tracked_paths_to_hide(
        options.hide_partially_staged,
        options.hide_unstaged || options.hide_all,
    )
}

fn visibility<'a>(
    options: &RunOptions,
    session: &'a GitSession,
    hidden: &'a [String],
) -> cache::Visibility<'a> {
    cache::Visibility {
        hidden,
        // While they are hidden, Git lists only what the tasks can see.
        hidden_untracked: if options.hide_all && !session.has_hidden_untracked() {
            &session.snapshot().untracked_files
        } else {
            &[]
        },
    }
}

fn report_interrupted_runs(
    lock: &git::inspect::RepoLock,
    repo_root: &Path,
    git_dir: &Path,
    sink: &dyn EventSink,
) {
    let mut git = git::Git::new(repo_root);
    if let (_, Some(index)) = git::inspect::resolve_index_file(git_dir, repo_root) {
        git = git.with_index(index);
    }
    for interrupted in git::interrupted::recover(&git, lock, repo_root, git_dir) {
        match &interrupted {
            Interrupted::Restored { files } => {
                sink.on_event(Event::InterruptedRunRestored { files });
            }
            Interrupted::Kept(kept) => sink.on_event(Event::InterruptedRunFound {
                run_dir: &kept.run_dir,
                backup_ref: kept.backup_ref.as_deref(),
                index_tree: kept.index_tree.as_deref(),
                files: &kept.files,
                untracked_files: &kept.untracked,
            }),
        }
    }
}
