//! One run, from the lock to the result.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use crate::cache::plan::{CachePlan, hidden_paths};
use crate::exec::{DEFAULT_MAX_ARG_LENGTH, ExecContext};
use crate::git::interrupted::Interrupted;
use crate::git::session::GitSession;
use crate::git::settle::{ApplyOptions, ApplyOutcome};
use crate::git::{self, GitError};
use crate::{
    CancelToken, CommandResolver, EngineError, Event, EventSink, ResolveContext, ResolveError,
    ResolvedTask, RollbackReason, RunOptions, RunOutcome, RunStatus, StagedFile, resolver,
    scheduler,
};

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

    let mut snapshot = if options.all {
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
        snapshot.status.untracked_files = git::inspect::list_untracked(&snapshot)?;
    }
    // Git can neither back up, hide, nor stage anything next to a file with conflicts.
    if options.stash || options.hide_unstaged || options.hide_all {
        snapshot.status = snapshot.status.merged()?;
    }
    let is_merged = snapshot.status.unmerged.is_empty();
    let nothing_staged = snapshot.status.staged.is_empty();
    let chooses_files = options.all || options.diff.is_some();

    let partial_count = snapshot.status.partially_staged.len();

    sink.on_event(Event::RepoInspected {
        staged_count: snapshot.status.staged_files.len(),
        partial_count,
    });

    let mut session = GitSession::begin(snapshot, lock, options.stash)
        .with_chosen_files(chooses_files)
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

    if session.snapshot().status.staged_files.is_empty() {
        session.mark_finalized();
        sink.on_event(Event::NoStagedFiles);
        sink.on_event(Event::Completed {
            status: RunStatus::NoStagedFiles,
            duration: run_started.elapsed(),
        });
        return Ok(RunOutcome::new(RunStatus::NoStagedFiles));
    }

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
        staged_files: &session.snapshot().status.staged_files,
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
            return Ok(RunOutcome::new(RunStatus::NoMatchingTasks));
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
            staged_files: &session.snapshot().status.staged_files,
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
                return Ok(RunOutcome::new(RunStatus::NoMatchingTasks));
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
        .status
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
