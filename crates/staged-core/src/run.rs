//! One run, from the lock to the result.
//!
//! [`Run::work`] does everything up to the last task and says why it stopped. [`Run::end`] is the
//! only place that ends a run. It decides whether the changes of the tasks stay, does it, and reports
//! it. After an error, [`GitSession::abandon`] restores what is not restored yet.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use crate::cache::Store;
use crate::cache::plan::{CacheEnv, CachePlan, CachePlanMode, hidden_paths};
use crate::exec::{DEFAULT_MAX_ARG_LENGTH, ExecContext};
use crate::git::changes::TaskChanges;
use crate::git::inspect::{self, RepoLock, RepoSnapshot};
use crate::git::interrupted::{self, Interrupted};
use crate::git::session::GitSession;
use crate::git::settle::{OnConflict, Settled, Staging};
use crate::git::vault::UNTRACKED_VAULT_DIR_NAME;
use crate::git::{Git, GitError};
use crate::{
    Access, BackupRef, CancelInner, CancelToken, CommandResolver, EngineError, Event, EventSink,
    FileSelection, InterruptedBackup, NoopEventSink, RecoveryInfo, ResolveContext, ResolveError,
    ResolvedTask, RollbackReason, RunOptions, RunOutcome, RunStatus, StagedFile, TaskResult,
    resolver, scheduler,
};

/// Whether a planned task will be skipped by the cache during execution.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CacheStatus {
    /// No recorded pass (or caching is off); the task will run.
    Miss,
    /// Will be skipped without running.
    Hit,
    /// Matches a recorded pass now, but execution will re-check its `inputs` digest after earlier
    /// tasks run (for example, if a fixer modifies an input file).
    Recheck,
    /// One or more `inputs` are obscured by unstaged or untracked edits that will be hidden before
    /// tasks run; execution will check the cache after hiding.
    PendingHide,
    /// The task declared `inputs`, but they cannot be digested (for example, a pattern matched no
    /// files or crossed a symlink to a directory). The task will always run.
    Unusable(String),
}

/// One task in a [`RunPlan`] returned by [`plan()`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PlannedTask {
    /// Zero-based index of the task in declaration order.
    pub task_index: usize,
    /// Display label (rule name or glob key) of the task.
    pub label: String,
    /// Declared or inferred file access mode (`Writes`, `Reads`, or `Unknown`).
    pub access: Access,
    /// Repo-relative paths (with forward slashes) matched by this rule.
    pub files: Vec<String>,
    /// Command titles grouped by sequential step; commands inside one step run in parallel.
    pub commands: Vec<Vec<String>>,
    /// Task indexes that must finish before this task starts (DAG dependency order).
    pub waits_for: Vec<usize>,
    /// Whether this task will be skipped by the cache or re-checked at runtime.
    pub cache_status: CacheStatus,
}

/// Non-destructive execution plan produced by [`plan()`] (`--dry-run` / `--explain`).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RunPlan {
    /// Absolute path to the Git repository root.
    pub repo_root: PathBuf,
    /// Files selected for this run (staged, `--all`, or `--diff`).
    pub staged_files: Vec<StagedFile>,
    /// True when the resolver needs to execute dynamic config code (skipped during dry-run).
    pub impure_config: bool,
    /// True when planning stopped early because `cancel` was triggered.
    pub cancelled: bool,
    /// Reason why `--cache` (`CacheMode::All`) cannot skip tasks without `inputs` on this repo.
    pub cache_unavailable: Option<String>,
    /// Planned tasks in declaration order, annotated with dependency and cache status.
    pub tasks: Vec<PlannedTask>,
}

/// Ensures [`CommandResolver::finished`] is called at most once and always called before rollback
/// or lock release whenever [`CommandResolver::started`] ran.
struct ResolverGuard<'a> {
    resolver: &'a dyn CommandResolver,
    finished: bool,
}

impl<'a> ResolverGuard<'a> {
    fn new(resolver: &'a dyn CommandResolver) -> Self {
        Self {
            resolver,
            finished: false,
        }
    }

    fn finish(&mut self, succeeded: bool) -> Result<(), ResolveError> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.resolver.finished(succeeded)
    }

    fn finish_ignored(&mut self) {
        if !self.finished {
            self.finished = true;
            let _ = self.resolver.finished(false);
        }
    }
}

impl Drop for ResolverGuard<'_> {
    fn drop(&mut self) {
        self.finish_ignored();
    }
}

/// Remove the worktree's cached task results while holding the repository run lock.
/// Returns `true` if a cache file existed and was removed.
pub fn clear_cache(cwd: &Path, repo_root: Option<&Path>) -> Result<bool, GitError> {
    let search_dir = repo_root.unwrap_or(cwd);
    let (_repo_root, git_dir) = inspect::resolve_repo_paths(search_dir)?;
    let _lock = RepoLock::acquire(&git_dir)?;
    Ok(Store::clear(&git_dir)?)
}

impl RunPlan {
    fn empty(
        repo_root: PathBuf,
        staged_files: Vec<StagedFile>,
        impure_config: bool,
        cancelled: bool,
    ) -> Self {
        Self {
            repo_root,
            staged_files,
            impure_config,
            cancelled,
            cache_unavailable: None,
            tasks: Vec::new(),
        }
    }
}

/// Shared repository setup produced by [`prepare_run`] for both [`plan()`] and [`run()`].
struct PreparedRun<'a> {
    lock: RepoLock,
    resolver_guard: ResolverGuard<'a>,
    snapshot: RepoSnapshot,
    max_arg_length: usize,
    is_merged: bool,
    nothing_staged: bool,
}

enum PrepareOutcome<'a> {
    Ready(Box<PreparedRun<'a>>),
    Cancelled(PathBuf),
}

fn prepare_run<'a>(
    options: &RunOptions,
    resolver: &'a dyn CommandResolver,
    cancel: &CancelToken,
    no_optional_locks: bool,
    abort_if_pre_cancelled: bool,
    on_locked: impl FnOnce(&RepoLock, &Path, &Path),
) -> Result<PrepareOutcome<'a>, EngineError> {
    let search_dir = options.repo_root.as_deref().unwrap_or(&options.cwd);

    // The lock comes first, so that nobody looks at a repository in which another run hides files.
    let (repo_root, git_dir) = match inspect::resolve_repo_paths(search_dir) {
        Ok(paths) => paths,
        Err(_) if cancel.is_cancelled() => {
            return Ok(PrepareOutcome::Cancelled(search_dir.to_path_buf()));
        }
        Err(err) => return Err(err.into()),
    };
    let lock = match RepoLock::acquire(&git_dir) {
        Ok(lock) => lock,
        Err(_) if cancel.is_cancelled() => return Ok(PrepareOutcome::Cancelled(repo_root)),
        Err(err) => return Err(err.into()),
    };
    if abort_if_pre_cancelled && cancel.is_cancelled() {
        return Ok(PrepareOutcome::Cancelled(repo_root));
    }
    on_locked(&lock, &repo_root, &git_dir);
    // Construct the guard before `started()` so a panic during startup or inspection still calls
    // `finished(false)` while `lock` is held.
    let mut resolver_guard = ResolverGuard::new(resolver);
    resolver.started(&repo_root, cancel);

    let snapshot = match inspect_repo(options, repo_root.clone(), git_dir, no_optional_locks) {
        Ok(snapshot) => snapshot,
        Err(_) if cancel.is_cancelled() => {
            resolver_guard.finish_ignored();
            return Ok(PrepareOutcome::Cancelled(repo_root));
        }
        Err(err) => return Err(err.into()),
    };
    let max_arg_length = options.max_arg_length.unwrap_or(DEFAULT_MAX_ARG_LENGTH);
    let is_merged = snapshot.status.unmerged.is_empty();
    let nothing_staged = snapshot.status.staged.is_empty();
    Ok(PrepareOutcome::Ready(Box::new(PreparedRun {
        lock,
        resolver_guard,
        snapshot,
        max_arg_length,
        is_merged,
        nothing_staged,
    })))
}

/// Inspect the repository and compute which tasks would run, in what dependency order, and which
/// would be skipped by the cache, without creating backups, hiding files, or running commands.
pub fn plan(
    options: &RunOptions,
    resolver: &dyn CommandResolver,
    cancel: &CancelToken,
) -> Result<RunPlan, EngineError> {
    let PreparedRun {
        lock: _lock,
        mut resolver_guard,
        snapshot,
        max_arg_length,
        is_merged,
        ..
    } = match prepare_run(options, resolver, cancel, true, true, |_, _, _| {})? {
        PrepareOutcome::Ready(prepared) => *prepared,
        PrepareOutcome::Cancelled(repo_root) => {
            return Ok(RunPlan::empty(repo_root, Vec::new(), false, true));
        }
    };
    let repo_root_out = snapshot.repo_root.clone();
    let staged_files_out = snapshot.status.staged_files.clone();
    if cancel.is_cancelled() {
        resolver_guard.finish_ignored();
        return Ok(RunPlan::empty(repo_root_out, staged_files_out, false, true));
    }
    if staged_files_out.is_empty() {
        let finished = resolver_guard.finish(true);
        if cancel.is_cancelled() {
            return Ok(RunPlan::empty(repo_root_out, staged_files_out, false, true));
        }
        finished?;
        return Ok(RunPlan::empty(
            repo_root_out,
            staged_files_out,
            false,
            false,
        ));
    }

    let mut git = Git::for_repo(&snapshot.repo_root, &snapshot.git_dir).with_no_optional_locks();
    if let Some(ref idx) = snapshot.explicit_index_env {
        git = git.with_index(idx);
    }
    let hidden = if is_merged {
        hidden_paths(options, &snapshot)
    } else {
        Vec::new()
    };
    let ctx = ResolveContext {
        repo_root: &snapshot.repo_root,
        cwd: &options.cwd,
        staged_files: &snapshot.status.staged_files,
        max_arg_length,
        hidden: &hidden,
        hides_untracked: options.hide.hides_untracked(),
        cancel,
    };

    if !resolver.is_pure_for(&ctx) {
        let finished = resolver_guard.finish(!cancel.is_cancelled());
        if cancel.is_cancelled() {
            return Ok(RunPlan::empty(repo_root_out, staged_files_out, true, true));
        }
        finished?;
        return Ok(RunPlan::empty(repo_root_out, staged_files_out, true, false));
    }

    let planned = match resolver.resolve(&ctx) {
        Ok(_) | Err(_) if cancel.is_cancelled() => {
            resolver_guard.finish_ignored();
            return Ok(RunPlan::empty(repo_root_out, staged_files_out, false, true));
        }
        Ok(planned) => planned,
        Err(error) => {
            resolver_guard.finish_ignored();
            return Err(error.into());
        }
    };
    let finished = resolver_guard.finish(true);
    if cancel.is_cancelled() {
        return Ok(RunPlan::empty(repo_root_out, staged_files_out, false, true));
    }
    finished?;
    if planned.is_empty() {
        return Ok(RunPlan::empty(
            repo_root_out,
            staged_files_out,
            false,
            false,
        ));
    }

    let mut cache_plan = CachePlan::new(
        options,
        CacheEnv::read_only(&git, &snapshot, cancel),
        &planned,
        max_arg_length,
        CachePlanMode::AllTasks,
        &NoopEventSink,
    );
    if cancel.is_cancelled() {
        return Ok(RunPlan::empty(repo_root_out, staged_files_out, false, true));
    }
    let all_cached = cache_plan.all_cached();
    let cache_unavailable = cache_plan.cache_unavailable.take();
    let mut waits_for = vec![Vec::new(); planned.len()];
    for (producer, node) in cache_plan.order.iter().enumerate() {
        for &dependent in &node.dependents {
            waits_for[dependent].push(producer);
        }
    }

    let tasks: Vec<PlannedTask> = planned
        .into_iter()
        .enumerate()
        .map(|(task_index, task)| {
            let cache_status = if cache_plan.cached.get(task_index).copied().unwrap_or(false) {
                if all_cached || task.skippable_by().is_none() {
                    CacheStatus::Hit
                } else {
                    CacheStatus::Recheck
                }
            } else if cache_plan
                .deferred_by_hidden
                .get(task_index)
                .copied()
                .unwrap_or(false)
            {
                CacheStatus::PendingHide
            } else if let Some(reason) = cache_plan
                .unusable_inputs
                .get_mut(task_index)
                .and_then(Option::take)
            {
                CacheStatus::Unusable(reason)
            } else {
                CacheStatus::Miss
            };
            PlannedTask {
                task_index,
                label: task.label,
                access: task.access,
                files: task.files,
                commands: task
                    .steps
                    .iter()
                    .map(|step| {
                        step.iter()
                            .map(|action| action.title().to_owned())
                            .collect()
                    })
                    .collect(),
                waits_for: std::mem::take(&mut waits_for[task_index]),
                cache_status,
            }
        })
        .collect();

    if cancel.is_cancelled() {
        return Ok(RunPlan::empty(repo_root_out, staged_files_out, false, true));
    }

    Ok(RunPlan {
        repo_root: repo_root_out,
        staged_files: staged_files_out,
        impure_config: false,
        cancelled: false,
        cache_unavailable,
        tasks,
    })
}

/// Execute the full staged-file task pipeline.
pub fn run(
    options: &RunOptions,
    resolver: &dyn CommandResolver,
    sink: &dyn EventSink,
    cancel: &CancelToken,
) -> Result<RunOutcome, EngineError> {
    let started = Instant::now();
    let prepared = match prepare_run(
        options,
        resolver,
        cancel,
        false,
        false,
        |lock, repo_root, git_dir| report_interrupted_runs(lock, repo_root, git_dir, sink),
    )? {
        PrepareOutcome::Ready(prepared) => prepared,
        PrepareOutcome::Cancelled(_) => {
            let duration = started.elapsed();
            sink.on_event(Event::Completed {
                status: RunStatus::Cancelled,
                duration,
            });
            return Ok(RunOutcome {
                duration,
                ..RunOutcome::new(RunStatus::Cancelled)
            });
        }
    };
    let PreparedRun {
        lock,
        resolver_guard,
        snapshot,
        max_arg_length,
        is_merged,
        nothing_staged,
    } = *prepared;
    sink.on_event(Event::RepoInspected {
        staged_count: snapshot.status.staged_files.len(),
        partial_count: snapshot.status.partially_staged.len(),
    });

    let run = Run {
        options,
        resolver,
        sink,
        cancel,
        max_arg_length,
        is_merged,
        nothing_staged,
    };
    let mut session = GitSession::begin(snapshot, lock, options, cancel);
    // Rebind `resolver_guard` AFTER `session` so on panic unwind Rust drops the guard first,
    // shutting down resolver workers while `RepoLock` is still held and before `session.abandon()`
    // rolls back the working tree.
    let mut resolver_guard = resolver_guard;
    let mut outcome = match run.work(&mut session, &mut resolver_guard) {
        Ok(Work {
            stop,
            results,
            targeted,
            mut plan,
            mut inputs_results,
        }) => {
            let outcome = run
                .end(
                    &mut session,
                    stop,
                    &targeted,
                    results,
                    plan.as_mut(),
                    &mut inputs_results,
                )
                .map_err(|error| {
                    resolver_guard.finish_ignored();
                    let rollback = session.abandon();
                    if let Some(backup_ref) = session.take_discarded_backup_ref() {
                        sink.on_event(Event::BackupDiscarded {
                            backup_ref: &backup_ref,
                        });
                    }
                    with_rollback(error, rollback)
                })?;
            if let Some(mut plan) = plan
                && outcome.status == RunStatus::Success
            {
                plan.record(options, &session, &outcome.task_results);
            }
            outcome
        }
        Err(error) => {
            resolver_guard.finish_ignored();
            let rollback = session.abandon();
            if let Some(backup_ref) = session.take_discarded_backup_ref() {
                sink.on_event(Event::BackupDiscarded {
                    backup_ref: &backup_ref,
                });
            }
            if rollback.is_ok() && cancel.is_cancelled() {
                RunOutcome::new(RunStatus::Cancelled)
            } else {
                return Err(with_rollback(error, rollback));
            }
        }
    };
    if let Some(backup_ref) = session.take_discarded_backup_ref() {
        sink.on_event(Event::BackupDiscarded {
            backup_ref: &backup_ref,
        });
    }
    resolver_guard.finish_ignored();
    let duration = started.elapsed();
    outcome.duration = duration;
    sink.on_event(Event::Completed {
        status: outcome.status,
        duration,
    });
    Ok(outcome)
}

/// What is staged, and which files to check.
fn inspect_repo(
    options: &RunOptions,
    repo_root: PathBuf,
    git_dir: PathBuf,
    no_optional_locks: bool,
) -> Result<RepoSnapshot, GitError> {
    let cwd = &options.cwd;
    let hide_all_unstaged = options.hide.hides_all_unstaged();
    let hide_all = options.hide.hides_untracked();
    let mut snapshot = match &options.selection {
        FileSelection::All => inspect::inspect_all(
            repo_root,
            git_dir,
            cwd,
            hide_all_unstaged,
            hide_all,
            no_optional_locks,
        )?,
        FileSelection::Diff { range, diff_filter } => {
            let range = resolver::split_shell_words(range);
            inspect::inspect_diff(
                repo_root,
                git_dir,
                cwd,
                &range,
                diff_filter.as_deref().unwrap_or("ACMR"),
                hide_all_unstaged,
                hide_all,
                no_optional_locks,
            )?
        }
        FileSelection::Staged { diff_filter } => inspect::inspect_staged(
            repo_root,
            git_dir,
            cwd,
            diff_filter.as_deref(),
            hide_all_unstaged,
            hide_all,
            no_optional_locks,
        )?,
    };
    // Git can neither back up, hide, nor stage anything next to a file with conflicts.
    if options.backup.creates_backup() || options.hide.hides_all_unstaged() {
        snapshot.status = snapshot.status.merged()?;
    }
    Ok(snapshot)
}

struct Run<'a> {
    options: &'a RunOptions,
    resolver: &'a dyn CommandResolver,
    sink: &'a dyn EventSink,
    cancel: &'a CancelToken,
    max_arg_length: usize,
    /// Whether the index is free of conflicts.
    is_merged: bool,
    nothing_staged: bool,
}

/// How far a run got. The repository is still as the tasks left it.
struct Work {
    stop: Stop,
    results: Vec<TaskResult>,
    /// The files that the tasks matched.
    targeted: BTreeSet<String>,
    /// To remember the tasks, when they all passed.
    plan: Option<CachePlan>,
    /// Digests of `inputs` tasks that finished in an uncancelled run, recorded once post-task
    /// changes are known (before settling or rolling back).
    inputs_results: Option<crate::cache::inputs::Results>,
}

/// Why a run is over.
enum Stop {
    /// No task had to run.
    Idle(RunStatus),
    /// Every resolved task hit the cache after backup/hiding, so no task ran. Hidden edits are
    /// merged back without staging anything, and conflicts preserve newer worktree saves alongside
    /// recovery info rather than rolling them back.
    Cached,
    /// Code of the resolver failed before any task ran.
    Unresolved(ResolveError),
    Cancelled {
        /// True when cancellation happened after backup/hiding but before any task ran, so any
        /// created backup must still be restored even under `BackupMode::StashOnly`.
        before_tasks: bool,
    },
    TaskFailed,
    /// Git dropped its index while tasks ran, so its commit is dead. Staging into that path would
    /// create Git's lock file again, and a commit that survived (its SIGHUP ignored) would record an
    /// empty tree.
    IndexDiscarded(PathBuf),
    Passed,
}

enum ImpureResolve {
    Tasks(Vec<ResolvedTask>),
    Cancelled,
}

/// Execution phase reached before [`Run::end_with`] settles or rolls back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EndPhase {
    /// Stopped before backup/hiding or with no matching work.
    Idle,
    /// Every task hit the cache after backup/hiding; no task executed.
    AllCached,
    /// Tasks executed and all passed.
    TasksPassed,
    /// Stopped after backup/hiding due to failure, cancellation, resolver error, or dropped index.
    Aborted,
}

impl EndPhase {
    fn from_stop(stop: &Stop) -> Self {
        match stop {
            Stop::Idle(_) => Self::Idle,
            Stop::Cached => Self::AllCached,
            Stop::Passed => Self::TasksPassed,
            Stop::TaskFailed
            | Stop::Cancelled { .. }
            | Stop::Unresolved(_)
            | Stop::IndexDiscarded(_) => Self::Aborted,
        }
    }

    fn passed(self) -> bool {
        matches!(self, Self::TasksPassed | Self::AllCached)
    }

    fn ran_tasks(self) -> bool {
        matches!(self, Self::TasksPassed | Self::Aborted)
    }
}

/// What happens to the changes of the tasks at the end of a run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// They are undone. The reason is for the report, when there is something to say.
    Undone(Option<RollbackReason>),
    /// They stay on disk, and hidden edits are merged into them.
    Kept,
    /// The same, and they are also staged.
    Staged,
}

/// What the end of a run adds to the result.
#[derive(Default)]
struct Ended {
    /// Why the run fails although all tasks passed.
    refused: Option<RunStatus>,
    modified_files: Vec<String>,
    recovery: Option<RecoveryInfo>,
}

impl Stop {
    fn without_tasks(self) -> Work {
        Work {
            stop: self,
            results: Vec::new(),
            targeted: BTreeSet::new(),
            plan: None,
            inputs_results: None,
        }
    }
}

impl Run<'_> {
    /// Find the tasks, hide what they must not see, and run them.
    fn work(
        &self,
        session: &mut GitSession,
        resolver_guard: &mut ResolverGuard<'_>,
    ) -> Result<Work, EngineError> {
        let &Self { options, sink, .. } = self;
        if session.snapshot().status.staged_files.is_empty() {
            let finished = resolver_guard.finish(true);
            if self.cancel.is_cancelled() {
                return Ok(Stop::Idle(RunStatus::Cancelled).without_tasks());
            }
            finished?;
            return Ok(Stop::Idle(RunStatus::NoStagedFiles).without_tasks());
        }
        let hidden = if self.is_merged {
            hidden_paths(options, session.snapshot())
        } else {
            Vec::new()
        };

        // A pure resolver matches the rules before the backup, so a commit without a match ends in
        // about 5 ms and touches nothing.
        let mut prepared = None;
        let ctx = self.context(session, &hidden);
        if self.resolver.is_pure_for(&ctx) {
            let tasks = match self.resolver.resolve(&ctx) {
                Ok(_) | Err(_) if self.cancel.is_cancelled() => {
                    resolver_guard.finish_ignored();
                    return Ok(Stop::Idle(RunStatus::Cancelled).without_tasks());
                }
                Ok(tasks) => tasks,
                Err(error) => {
                    resolver_guard.finish_ignored();
                    return Err(error.into());
                }
            };
            if tasks.is_empty() {
                let finished = resolver_guard.finish(true);
                if self.cancel.is_cancelled() {
                    return Ok(Stop::Idle(RunStatus::Cancelled).without_tasks());
                }
                finished?;
                return Ok(Stop::Idle(RunStatus::NoMatchingTasks).without_tasks());
            }
            let plan = CachePlan::new(
                options,
                CacheEnv::from_session(session),
                &tasks,
                self.max_arg_length,
                CachePlanMode::ShortCircuit,
                sink,
            );
            if self.cancel.is_cancelled() {
                resolver_guard.finish_ignored();
                return Ok(Stop::Idle(RunStatus::Cancelled).without_tasks());
            }
            if plan.all_cached() {
                let finished = resolver_guard.finish(true);
                if self.cancel.is_cancelled() {
                    return Ok(Stop::Idle(RunStatus::Cancelled).without_tasks());
                }
                finished?;
                return Ok(Work {
                    results: CachePlan::report_all_cached(&tasks, sink),
                    ..Stop::Idle(RunStatus::Success).without_tasks()
                });
            }
            prepared = Some((tasks, plan));
        }

        self.hide(session)?;

        // Any other resolver, such as functions in JavaScript, runs when the unstaged work is backed
        // up and hidden.
        let (tasks, plan) = match prepared {
            Some(prepared) => prepared,
            None => match self.resolve_impure(session, &hidden, resolver_guard) {
                Ok(ImpureResolve::Cancelled) => {
                    return Ok(Stop::Cancelled { before_tasks: true }.without_tasks());
                }
                Ok(ImpureResolve::Tasks(tasks)) if tasks.is_empty() => {
                    return Ok(Stop::Idle(RunStatus::NoMatchingTasks).without_tasks());
                }
                Ok(ImpureResolve::Tasks(tasks)) => {
                    let plan = CachePlan::new(
                        options,
                        CacheEnv::from_session(session),
                        &tasks,
                        self.max_arg_length,
                        CachePlanMode::ShortCircuit,
                        sink,
                    );
                    if self.cancel.is_cancelled() {
                        resolver_guard.finish_ignored();
                        return Ok(Stop::Cancelled { before_tasks: true }.without_tasks());
                    }
                    (tasks, plan)
                }
                Err(error) => return Ok(Stop::Unresolved(error).without_tasks()),
            },
        };
        self.run_tasks(session, &tasks, plan, resolver_guard)
    }

    fn context<'a>(&'a self, session: &'a GitSession, hidden: &'a [String]) -> ResolveContext<'a> {
        ResolveContext {
            repo_root: &session.snapshot().repo_root,
            cwd: &self.options.cwd,
            staged_files: &session.snapshot().status.staged_files,
            max_arg_length: self.max_arg_length,
            hidden,
            hides_untracked: self.options.hide.hides_untracked(),
            cancel: self.cancel,
        }
    }

    /// Back up everything, and hide unstaged changes. Even with `--no-stash`, those of partially
    /// staged files are hidden, unless `--no-hide-partially-staged` is set, as in lint-staged 17.
    fn hide(&self, session: &mut GitSession) -> Result<(), GitError> {
        let &Self { options, sink, .. } = self;
        let creates_backup = options.backup.creates_backup();
        if creates_backup && let Some(backup_ref) = session.create_backup()? {
            sink.on_event(Event::BackupCreated {
                backup_ref: &backup_ref,
            });
        }
        if self.is_merged {
            let file_count = session.hide_unstaged(
                options.hide.hides_partially_staged(),
                options.hide.hides_all_unstaged(),
            )?;
            if creates_backup || file_count > 0 {
                sink.on_event(Event::UnstagedHidden { file_count });
            }
        }
        Ok(())
    }

    /// Without tasks, or after an error, the resolver is finished.
    fn resolve_impure(
        &self,
        session: &mut GitSession,
        hidden: &[String],
        resolver_guard: &mut ResolverGuard<'_>,
    ) -> Result<ImpureResolve, ResolveError> {
        session.watch_resolver(
            self.options.change_policy.fails_on_changes(),
            self.options.change_policy.fails_on_staged_changes(),
        );
        let resolved = self.resolver.resolve(&self.context(session, hidden));
        if self.cancel.is_cancelled() {
            resolver_guard.finish_ignored();
            return Ok(ImpureResolve::Cancelled);
        }
        let tasks = resolved.and_then(|tasks| {
            // Without tasks, a rollback follows, which brings the edits back.
            if tasks.is_empty() && self.options.backup.creates_backup() {
                return Ok(tasks);
            }
            let changed = session.edits_changed_by_resolver();
            if changed.is_empty() {
                Ok(tasks)
            } else {
                Err(ResolveError::ChangedEdits(changed.join(", ")))
            }
        });
        match tasks {
            Ok(tasks) if tasks.is_empty() => {
                let finished = resolver_guard.finish(true);
                if self.cancel.is_cancelled() {
                    return Ok(ImpureResolve::Cancelled);
                }
                finished.map(|()| ImpureResolve::Tasks(tasks))
            }
            Ok(tasks) => Ok(ImpureResolve::Tasks(tasks)),
            Err(error) => {
                // The first error says more.
                resolver_guard.finish_ignored();
                Err(error)
            }
        }
    }

    /// Run the tasks in parallel, except where one writes what another needs.
    fn run_tasks(
        &self,
        session: &mut GitSession,
        tasks: &[ResolvedTask],
        mut plan: CachePlan,
        resolver_guard: &mut ResolverGuard<'_>,
    ) -> Result<Work, EngineError> {
        let &Self { options, sink, .. } = self;
        if let Err(error) =
            session.snapshot_pre_task_worktree(options.change_policy.fails_on_staged_changes())
        {
            resolver_guard.finish_ignored();
            return Err(error.into());
        }

        let all_cached = plan.all_cached();
        let (mut done, inputs_cache) = if all_cached {
            // Every task already hit the cache (e.g. an impure resolver whose tasks all matched the
            // cache after hiding). Skip the scheduler and `InputsCache`, while preserving the
            // pre-task baseline, resolver teardown, discarded-index check, and change-aware
            // settlement so concurrent saves are preserved or merged instead of undone.
            let results = CachePlan::report_all_cached(tasks, sink);
            (
                scheduler::ScheduleOutcome {
                    results,
                    any_failed: false,
                    cancelled: self.cancel.is_cancelled(),
                },
                None,
            )
        } else {
            session.mark_tasks_started();
            let repo_to_file: HashMap<&str, &StagedFile> = session
                .snapshot()
                .status
                .staged_files
                .iter()
                .map(|file| (file.repo_path.as_str(), file))
                .collect();
            let abort = Arc::new(CancelInner::default());
            let index_lock = session.index_lock();
            let exec = ExecContext {
                repo_root: &session.snapshot().repo_root,
                canonical_root: &session.snapshot().canonical_root,
                default_cwd: &options.cwd,
                max_arg_length: self.max_arg_length,
                continue_on_error: options.continue_on_error,
                task_env: &options.task_env,
                cancel: self.cancel,
                abort: &abort,
                index_lock: &index_lock,
                sink,
            };
            let inputs_cache =
                plan.inputs_cache(options, session, self.max_arg_length, self.cancel);
            let schedule = scheduler::Schedule {
                relative_paths: options.relative,
                continue_on_error: options.continue_on_error,
                concurrency: options.concurrency,
                order: &plan.order,
                cached: &plan.cached,
                inputs: inputs_cache.as_ref(),
            };
            let done = scheduler::run_tasks(tasks, &repo_to_file, &schedule, &exec);
            (done, inputs_cache)
        };
        if let Err(error) = resolver_guard.finish(!done.cancelled && !done.any_failed) {
            if self.cancel.is_cancelled() {
                done.cancelled = true;
            } else if !done.any_failed {
                sink.on_event(Event::ResolverFailed { error: &error });
                done.any_failed = true;
            }
        }
        if self.cancel.is_cancelled() {
            done.cancelled = true;
        }
        #[cfg(windows)]
        if done.cancelled || done.any_failed {
            session.remove_lock_of_killed_task();
        }
        let inputs_results = (!done.cancelled)
            .then(|| {
                inputs_cache.map(|cache| {
                    cache
                        .results
                        .into_inner()
                        .unwrap_or_else(PoisonError::into_inner)
                })
            })
            .flatten();

        let stop = if done.cancelled {
            Stop::Cancelled {
                before_tasks: all_cached,
            }
        } else if done.any_failed {
            // Fixing one rule's failure usually changes files, but a retry of the same state (the
            // failure came from outside, or was a hook that runs after this one) can skip the rest.
            plan.record(options, session, &done.results);
            Stop::TaskFailed
        } else if let Some(index) = session.discarded_index() {
            Stop::IndexDiscarded(index.to_path_buf())
        } else if all_cached {
            Stop::Cached
        } else {
            Stop::Passed
        };
        Ok(Work {
            stop,
            results: done.results,
            targeted: tasks.iter().flat_map(|task| &task.files).cloned().collect(),
            plan: (!all_cached).then_some(plan),
            inputs_results,
        })
    }

    /// What `stop` means for the changes of the tasks. A look at them can still change that.
    fn fate(&self, stop: &Stop) -> Fate {
        let options = self.options;
        let reverts = options.reverts();
        match stop {
            Stop::Passed if self.is_merged => Fate::Staged,
            // No task ran, so there is nothing to keep, also with `--no-revert`.
            Stop::Idle(_) => Fate::Undone(None),
            Stop::Unresolved(_) if options.backup.creates_backup() => {
                Fate::Undone(Some(RollbackReason::ResolveFailed))
            }
            Stop::Cancelled { before_tasks: true } if options.backup.creates_backup() => {
                Fate::Undone(Some(RollbackReason::Cancelled))
            }
            Stop::Cancelled {
                before_tasks: false,
            } if reverts => Fate::Undone(Some(RollbackReason::Cancelled)),
            Stop::TaskFailed if reverts => Fate::Undone(Some(RollbackReason::TaskFailed)),
            Stop::IndexDiscarded(_) if reverts => Fate::Undone(None),
            // Like lint-staged (`updateIndexSkipped`), still stage the fixes of the tasks that ran
            // before the failure.
            Stop::TaskFailed if self.is_merged && !options.change_policy.fails_on_changes() => {
                Fate::Staged
            }
            Stop::Passed
            | Stop::Cached
            | Stop::Unresolved(_)
            | Stop::Cancelled { .. }
            | Stop::TaskFailed
            | Stop::IndexDiscarded(_) => Fate::Kept,
        }
    }

    /// End the run, whatever happened before.
    fn end(
        &self,
        session: &mut GitSession,
        stop: Stop,
        targeted: &BTreeSet<String>,
        task_results: Vec<TaskResult>,
        mut plan: Option<&mut CachePlan>,
        inputs_results: &mut Option<crate::cache::inputs::Results>,
    ) -> Result<RunOutcome, EngineError> {
        if !matches!(stop, Stop::Idle(_)) || session.needs_cleanup() {
            session.start_to_end();
        }
        let fate = self.fate(&stop);
        let phase = EndPhase::from_stop(&stop);
        let ended = match self.end_with(
            session,
            fate,
            phase,
            targeted,
            plan.as_deref_mut(),
            inputs_results,
        ) {
            // Git dropped its index since the last look. Nothing is staged yet, so end like that.
            Err(GitError::IndexDiscarded(index)) if !matches!(stop, Stop::IndexDiscarded(_)) => {
                return self.end(
                    session,
                    Stop::IndexDiscarded(index),
                    targeted,
                    task_results,
                    plan,
                    inputs_results,
                );
            }
            ended => ended,
        };
        let status = match stop {
            Stop::Idle(status) => Ok(status),
            Stop::Passed | Stop::Cached => Ok(RunStatus::Success),
            Stop::Cancelled { .. } => Ok(RunStatus::Cancelled),
            Stop::TaskFailed => Ok(RunStatus::TaskFailed),
            Stop::Unresolved(error) => Err(error.into()),
            Stop::IndexDiscarded(index) => Err(GitError::IndexDiscarded(index).into()),
        };
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                return Err(with_rollback(error, ended.map(|_| ())));
            }
        };
        let ended = ended?;
        match status {
            RunStatus::NoStagedFiles => self.sink.on_event(Event::NoStagedFiles),
            RunStatus::NoMatchingTasks => self.sink.on_event(Event::NoMatchingTasks),
            _ => {}
        }
        Ok(RunOutcome {
            status: ended.refused.unwrap_or(status),
            modified_files: ended.modified_files,
            recovery: ended.recovery,
            task_results,
            duration: Duration::ZERO,
        })
    }

    /// Keep or undo what the tasks changed. When all tasks passed, what they changed can still make
    /// the run fail, and then its fate is another one.
    fn end_with(
        &self,
        session: &mut GitSession,
        mut fate: Fate,
        phase: EndPhase,
        targeted: &BTreeSet<String>,
        plan: Option<&mut CachePlan>,
        inputs_results: &mut Option<crate::cache::inputs::Results>,
    ) -> Result<Ended, GitError> {
        let &Self { options, sink, .. } = self;
        let mut ended = Ended::default();

        let resolver_watched = session.resolver_watched_changes();
        let checks_changes = options.change_policy.fails_on_changes()
            && (phase == EndPhase::TasksPassed
                || (phase == EndPhase::AllCached && resolver_watched));
        let mut changes = TaskChanges::default();
        if phase == EndPhase::Aborted
            && !session.has_pre_task_baseline()
            && !matches!(fate, Fate::Undone(_))
        {
            // Under `--no-stash`, an abort before `run_tasks` settles without calling `undo()`.
            // Restore any pre-resolve saves clobbered by the resolver and include hidden saves in
            // `changes.unstaged` so `settle()` merges them instead of overwriting with the backup.
            session.restore_clobbered_pre_resolve_saves()?;
            changes.unstaged = session.hidden_pre_resolve_save_paths();
        } else if phase == EndPhase::TasksPassed
            || (phase == EndPhase::Aborted && fate == Fate::Staged)
        {
            sink.on_event(Event::ApplyingChanges {
                targeted_count: targeted.len(),
            });
            changes = session.task_changes()?;
            let task_files: Vec<String> = changes
                .files()
                .into_iter()
                .filter(|path| !session.is_unchanged_pre_resolve_save(path))
                .collect();
            ended.modified_files = session.part_of_commit(&task_files, targeted);
        } else if checks_changes || (fate == Fate::Kept && session.is_hidden()) {
            changes = session.task_changes()?;
        }

        // Record `inputs` results once post-task changes are known (reusing `changes` above so
        // `--check` / `--fail-on-changes` never runs `git diff --name-only` twice) and before
        // settling or rolling back.
        if let (Some(plan), Some(results)) = (plan, inputs_results.take()) {
            plan.record_inputs(options, session, results);
        }

        if checks_changes {
            // Exclude files that already held their exact on-disk content before `resolve()`
            // (such as a concurrent save to a hidden file during `UnstagedHidden`) so neither
            // warm-cache nor cold-check runs refuse them, while `settle()` still merges them.
            let unstaged: Vec<String> = changes
                .unstaged
                .iter()
                .filter(|path| !session.is_unchanged_pre_resolve_save(path))
                .cloned()
                .collect();
            let refused = if options.change_policy.fails_on_staged_changes() {
                changes.paths_with_unstaged(&unstaged)
            } else {
                session.part_of_commit(&unstaged, targeted)
            };
            if !refused.is_empty() {
                ended.modified_files = refused;
                ended.refused = Some(RunStatus::FailedOnChanges);
                fate = if options.reverts() {
                    Fate::Undone(Some(RollbackReason::FailedOnChanges))
                } else {
                    Fate::Kept
                };
            }
        }

        if !matches!(fate, Fate::Undone(_)) {
            let staging = Staging {
                targeted,
                // With `all` or `diff`, a run does not need a commit.
                refuses_empty: phase.passed() && !options.allow_empty && !self.nothing_staged,
            };
            let staging = (fate == Fate::Staged).then_some(&staging);
            let only_pre_resolve_saves = changes
                .files()
                .iter()
                .all(|path| session.is_unchanged_pre_resolve_save(path));
            let on_conflict = if options.reverts() && phase.ran_tasks() && !only_pre_resolve_saves {
                OnConflict::Stop
            } else {
                OnConflict::Keep
            };
            let settled = session.settle(&changes, staging, on_conflict);
            if let Some(backup_ref) = session.take_discarded_backup_ref() {
                sink.on_event(Event::BackupDiscarded {
                    backup_ref: &backup_ref,
                });
            }
            match settled? {
                Settled::Done => {}
                Settled::Empty => ended.refused = Some(RunStatus::EmptyCommit),
                Settled::Conflict(recovery) => {
                    // Always emit `MergeConflict` so every conflict delivers recovery through
                    // the same event path (as well as `RunOutcome::recovery`).
                    if phase.passed() && ended.refused.is_none() {
                        ended.refused = Some(RunStatus::MergeConflict);
                        ended.modified_files = Vec::new();
                    }
                    sink.on_event(Event::MergeConflict {
                        recovery: &recovery,
                    });
                    if on_conflict == OnConflict::Stop {
                        fate = Fate::Undone(Some(RollbackReason::MergeConflict));
                    }
                    ended.recovery = Some(recovery);
                }
            }
        }

        if let Fate::Undone(reason) = fate {
            if let Some(reason) = reason {
                sink.on_event(Event::RollbackStarted { reason });
            }
            let undone = session.undo();
            if let Some(backup_ref) = session.take_discarded_backup_ref() {
                sink.on_event(Event::BackupDiscarded {
                    backup_ref: &backup_ref,
                });
            }
            if let Some(recovery) = undone? {
                sink.on_event(Event::MergeConflict {
                    recovery: &recovery,
                });
                ended.recovery = Some(recovery);
            } else if let Some(recovery) = ended.recovery.as_mut() {
                recovery.restored = true;
                recovery.backup = None;
            }
            if reason.is_some() {
                sink.on_event(Event::RollbackFinished {
                    preserved_recovery: ended.recovery.is_some(),
                });
            }
        }
        Ok(ended)
    }
}

/// The error of a run, and what its rollback could not restore.
fn with_rollback(error: EngineError, rollback: Result<(), GitError>) -> EngineError {
    match rollback {
        Ok(()) => error,
        Err(rollback) => EngineError::RollbackFailed {
            error: Box::new(error),
            rollback,
        },
    }
}

fn report_interrupted_runs(
    lock: &RepoLock,
    repo_root: &Path,
    git_dir: &Path,
    sink: &dyn EventSink,
) {
    let mut git = Git::for_repo(repo_root, git_dir);
    if let (_, Some(index)) = inspect::resolve_index_file(git_dir, repo_root) {
        git = git.with_index(index);
    }
    for interrupted in interrupted::recover(&git, lock, repo_root, git_dir) {
        match &interrupted {
            Interrupted::Restored { files } => {
                sink.on_event(Event::InterruptedRunRestored { files });
            }
            Interrupted::Kept(kept) => {
                let (vault_dir, vault_manifest) = if kept.untracked.is_empty() {
                    (None, None)
                } else {
                    let dir = kept.run_dir.join(UNTRACKED_VAULT_DIR_NAME);
                    let manifest = dir.join("manifest.txt");
                    let vault_manifest = manifest.is_file().then_some(manifest);
                    (Some(dir), vault_manifest)
                };
                let backup = InterruptedBackup {
                    run_dir: kept.run_dir.clone(),
                    vault_dir,
                    vault_manifest,
                    backup_ref: kept
                        .backup_ref
                        .as_ref()
                        .zip(kept.backup_commit.as_ref())
                        .map(|(name, commit)| BackupRef {
                            name: name.clone(),
                            commit: commit.clone(),
                        }),
                    diff_base: kept.diff_base.clone(),
                    files: kept.files.clone(),
                    untracked_files: kept.untracked.clone(),
                };
                sink.on_event(Event::InterruptedRunFound { backup: &backup });
            }
        }
    }
}
