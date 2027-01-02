//! Decides which tasks of a run to skip, and remembers the ones that pass.

use std::collections::HashSet;
use std::sync::Arc;

use crate::git::Git;
use crate::git::hide::tracked_paths_to_hide;
use crate::git::inspect::RepoSnapshot;
use crate::git::session::GitSession;
use crate::{
    Access, CacheMode, CancelToken, Event, EventSink, ResolvedTask, RunOptions, TaskResult, cache,
    scheduler,
};

/// Read-only view of the repository state needed to plan caching without requiring a mutable
/// [`GitSession`].
#[derive(Clone, Copy)]
pub(crate) struct CacheEnv<'a> {
    pub git: &'a Git,
    pub snapshot: &'a RepoSnapshot,
    pub cancel: &'a CancelToken,
    pub is_hidden: bool,
    pub has_hidden_untracked: bool,
}

impl<'a> CacheEnv<'a> {
    pub(crate) fn from_session(session: &'a GitSession) -> Self {
        Self {
            git: session.git(),
            snapshot: session.snapshot(),
            cancel: session.cancel(),
            is_hidden: session.is_hidden(),
            has_hidden_untracked: session.has_hidden_untracked(),
        }
    }

    pub(crate) fn read_only(
        git: &'a Git,
        snapshot: &'a RepoSnapshot,
        cancel: &'a CancelToken,
    ) -> Self {
        Self {
            git,
            snapshot,
            cancel,
            is_hidden: false,
            has_hidden_untracked: false,
        }
    }
}

/// How thoroughly [`CachePlan::new`] should evaluate task caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CachePlanMode {
    /// Inspect every task's cache status (used by [`crate::plan`] / `--dry-run`).
    AllTasks,
    /// Only compute what [`crate::run`] needs: skip `inputs` scanning once `all_cached()` is
    /// impossible, because the scheduler checks `inputs` tasks again after hiding and writers.
    ShortCircuit,
}

/// Which tasks a run can skip, how to remember the ones that pass, and which ones wait for others.
pub(crate) struct CachePlan {
    store: cache::Store,
    /// State of the whole repository, for [`CacheMode::All`].
    state: Option<cache::RunState>,
    /// Per task: its digest in that state, or `None` when it is not remembered that way.
    keys: Vec<Option<String>>,
    /// Whether more than one task in this plan declares `inputs`, so sharing file content hashes
    /// across tasks inside an [`InputsSnapshot`] pays off.
    share_inputs_contents: bool,
    pub cached: Vec<bool>,
    /// Per task: `inputs` lookup could not complete before hiding unstaged/untracked edits.
    pub deferred_by_hidden: Vec<bool>,
    /// Per task: reason why declared `inputs` could not be digested, if any.
    pub unusable_inputs: Vec<Option<String>>,
    /// Reason why `--cache` (`CacheMode::All`) was unavailable for this run, if any.
    pub cache_unavailable: Option<String>,
    pub order: Vec<scheduler::DagNode>,
}

impl CachePlan {
    pub(crate) fn new(
        options: &RunOptions,
        env: CacheEnv<'_>,
        tasks: &[ResolvedTask],
        max_arg_length: usize,
        mode: CachePlanMode,
        sink: &dyn EventSink,
    ) -> Self {
        let snapshot = env.snapshot;
        let inputs_task_count = tasks
            .iter()
            .filter(|task| task.skippable_by().is_some())
            .count();
        let share_inputs_contents = inputs_task_count > 1;
        let mut plan = Self {
            store: cache::Store::open(&snapshot.git_dir),
            state: None,
            keys: vec![None; tasks.len()],
            share_inputs_contents,
            cached: vec![false; tasks.len()],
            deferred_by_hidden: vec![false; tasks.len()],
            unusable_inputs: vec![None; tasks.len()],
            cache_unavailable: None,
            order: scheduler::plan_order(tasks),
        };
        if env.cancel.is_cancelled() {
            return plan;
        }
        let has_inputs = inputs_task_count > 0;
        let needs_state = inputs_task_count < tasks.len();
        let capture_state =
            options.cache == CacheMode::All && needs_state && !options.selection.chooses_files();
        let hidden = hidden_paths(options, snapshot);
        // When both whole-repo state and `inputs` rules are checked in this plan, share one
        // `git ls-files` listing across both instead of spawning Git twice.
        let shared_snapshot = if capture_state && has_inputs {
            cache::RepoListing::capture(env.git, Some(env.cancel)).map(|listing| {
                Arc::new(cache::inputs::InputsSnapshot::from_listing(
                    listing,
                    share_inputs_contents,
                ))
            })
        } else {
            None
        };
        if env.cancel.is_cancelled() {
            return plan;
        }
        if capture_state {
            match cache::RunState::capture(
                env.git,
                snapshot,
                visibility(options, env, &hidden),
                &options.task_env,
                shared_snapshot.as_ref().map(|snap| snap.listed_bytes()),
                Some(env.cancel),
            ) {
                Ok(state) => plan.state = Some(state),
                Err(_) if env.cancel.is_cancelled() => return plan,
                Err(reason) => {
                    plan.cache_unavailable = Some(reason.to_owned());
                    sink.on_event(Event::CacheUnavailable { reason });
                }
            }
        }
        if env.cancel.is_cancelled() {
            return plan;
        }
        if let Some(state) = &plan.state {
            for (index, task) in tasks.iter().enumerate() {
                if env.cancel.is_cancelled() {
                    return plan;
                }
                if task.skippable_by().is_none() {
                    let key = state.task_key(
                        task,
                        &snapshot.repo_root,
                        &options.cwd,
                        options.relative,
                        max_arg_length,
                        &options.task_env,
                    );
                    plan.cached[index] = key.as_ref().is_some_and(|key| plan.store.contains(key));
                    plan.keys[index] = key;
                }
            }
        }
        let non_inputs_all_cached = !needs_state
            || (plan.state.is_some()
                && tasks
                    .iter()
                    .enumerate()
                    .filter(|(_, task)| task.skippable_by().is_none())
                    .all(|(index, _)| plan.cached[index]));
        let check_inputs = has_inputs && (mode == CachePlanMode::AllTasks || non_inputs_all_cached);
        if check_inputs {
            // What a hidden file looks like to a task is unknown until it is hidden.
            let not_visible: HashSet<&str> = if env.is_hidden {
                HashSet::new()
            } else {
                let untracked = visibility(options, env, &hidden).hidden_untracked;
                hidden.iter().chain(untracked).map(String::as_str).collect()
            };
            let inputs_check = plan
                .inputs_cache_with_snapshot(
                    options,
                    env.git,
                    snapshot,
                    max_arg_length,
                    shared_snapshot,
                    Some(env.cancel),
                )
                .map(|inputs| {
                    let mut cached = plan.cached.clone();
                    let mut deferred = vec![false; tasks.len()];
                    let mut unusable = vec![None; tasks.len()];
                    for (index, task) in tasks.iter().enumerate() {
                        if env.cancel.is_cancelled() {
                            break;
                        }
                        if task.skippable_by().is_none() {
                            continue;
                        }
                        let hit = match inputs.key_shared(task, &not_visible) {
                            Ok(key) => {
                                let passed = inputs.passed_before(&key);
                                cached[index] = passed;
                                passed
                            }
                            Err(cache::inputs::NoDigest::BlockedByHidden) => {
                                deferred[index] = true;
                                false
                            }
                            Err(cache::inputs::NoDigest::Because(reason)) => {
                                unusable[index] = Some(reason);
                                false
                            }
                            Err(cache::inputs::NoDigest::NotRemembered) => false,
                            Err(cache::inputs::NoDigest::Cancelled) => break,
                        };
                        if !hit && mode == CachePlanMode::ShortCircuit {
                            break;
                        }
                    }
                    (cached, deferred, unusable)
                });
            if env.cancel.is_cancelled() {
                return plan;
            }
            if let Some((cached, deferred, unusable)) = inputs_check {
                plan.cached = cached;
                plan.deferred_by_hidden = deferred;
                plan.unusable_inputs = unusable;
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
    ///
    /// Always starts with an empty snapshot rather than reusing a planning-phase snapshot so
    /// edits made during `BackupCreated` / `UnstagedHidden` callbacks or concurrent saves cannot
    /// poison the starting digest of a task execution.
    pub(crate) fn inputs_cache<'a>(
        &'a self,
        options: &'a RunOptions,
        session: &'a GitSession,
        max_arg_length: usize,
        cancel: &'a CancelToken,
    ) -> Option<cache::inputs::InputsCache<'a>> {
        self.inputs_cache_with_snapshot(
            options,
            session.git(),
            session.snapshot(),
            max_arg_length,
            None,
            Some(cancel),
        )
    }

    fn inputs_cache_with_snapshot<'a>(
        &'a self,
        options: &'a RunOptions,
        git: &'a Git,
        snapshot: &'a RepoSnapshot,
        max_arg_length: usize,
        initial: Option<Arc<cache::inputs::InputsSnapshot>>,
        cancel: Option<&'a CancelToken>,
    ) -> Option<cache::inputs::InputsCache<'a>> {
        (options.cache != CacheMode::Off).then(|| {
            cache::inputs::InputsCache::new(
                git,
                &snapshot.repo_root,
                &options.cwd,
                options.relative,
                max_arg_length,
                &options.task_env,
                [
                    options.change_policy.fails_on_changes(),
                    options.change_policy.fails_on_staged_changes(),
                ],
                &self.store,
                initial,
                self.share_inputs_contents,
                cancel,
            )
        })
    }

    /// Remember the tasks with inputs that passed, and forget those that failed. Call it before a
    /// rollback, which hides what the tasks changed.
    pub(crate) fn record_inputs(
        &mut self,
        options: &RunOptions,
        session: &GitSession,
        results: cache::inputs::Results,
    ) {
        // A check that changes a file passes, and the run fails because of the change. Nothing
        // tells which task it was. Without its index, the run was for nothing.
        let counts = session.discarded_index().is_none()
            && (!options.change_policy.fails_on_changes()
                || results.passed.is_empty()
                || session.tasks_changed_nothing());
        let passed = if counts { results.passed } else { Vec::new() };
        self.store.update(passed, &results.failed);
    }

    pub(crate) fn all_cached(&self) -> bool {
        self.cached.iter().all(|&hit| hit)
    }

    pub(crate) fn report_all_cached(
        tasks: &[ResolvedTask],
        sink: &dyn EventSink,
    ) -> Vec<TaskResult> {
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
    pub(crate) fn record(
        &mut self,
        options: &RunOptions,
        session: &GitSession,
        results: &[TaskResult],
    ) {
        // Without its index the run is over, and nothing it saw will be committed.
        if session.discarded_index().is_some() {
            return;
        }
        let any_failed = results.iter().any(|result| !result.success);
        let Some(state) = &self.state else {
            // Something that earlier passes did not depend on may be broken now.
            if any_failed && options.cache == CacheMode::Off {
                let _ = cache::Store::clear(&session.snapshot().git_dir);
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
        let env = CacheEnv::from_session(session);
        let hidden = hidden_paths(options, env.snapshot);
        let nothing_changed = !passed.is_empty()
            && session.tasks_changed_nothing()
            && state.still_holds(
                env.git,
                env.snapshot,
                visibility(options, env, &hidden),
                &options.task_env,
            );
        let passed = if nothing_changed { passed } else { Vec::new() };
        self.store.update(passed, &failed);
    }
}

pub(crate) fn hidden_paths(options: &RunOptions, snapshot: &RepoSnapshot) -> Vec<String> {
    tracked_paths_to_hide(snapshot, options.hide)
}

fn visibility<'a>(
    options: &RunOptions,
    env: CacheEnv<'a>,
    hidden: &'a [String],
) -> cache::Visibility<'a> {
    cache::Visibility {
        hidden,
        // While they are hidden, Git lists only what the tasks can see.
        hidden_untracked: if options.hide.hides_untracked() && !env.has_hidden_untracked {
            &env.snapshot.status.untracked_files
        } else {
            &[]
        },
    }
}
