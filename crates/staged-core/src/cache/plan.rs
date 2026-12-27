//! Decides which tasks of a run to skip, and remembers the ones that pass.

use std::collections::HashSet;
use std::sync::Arc;

use crate::git::session::GitSession;
use crate::{
    Access, CacheMode, Event, EventSink, ResolvedTask, RunOptions, TaskResult, cache, scheduler,
};

/// Which tasks a run can skip, how to remember the ones that pass, and which ones wait for others.
pub(crate) struct CachePlan {
    store: cache::Store,
    /// State of the whole repository, for [`CacheMode::All`].
    state: Option<cache::RunState>,
    /// Per task: its digest in that state, or `None` when it is not remembered that way.
    keys: Vec<Option<String>>,
    pub cached: Vec<bool>,
    /// Per task: `inputs` lookup could not complete before hiding unstaged/untracked edits.
    pub deferred_by_hidden: Vec<bool>,
    pub order: Vec<scheduler::DagNode>,
}

impl CachePlan {
    pub fn new(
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
            deferred_by_hidden: vec![false; tasks.len()],
            order: scheduler::plan_order(tasks),
        };
        let needs_state = tasks.iter().any(|task| task.skippable_by().is_none());
        let has_inputs = tasks.iter().any(|task| task.skippable_by().is_some());
        let capture_state =
            options.cache == CacheMode::All && needs_state && !options.selection.chooses_files();
        // When both whole-repo state and `inputs` rules are checked in this plan, share one
        // `git ls-files` listing across both instead of spawning Git twice.
        let shared_snapshot = if capture_state && has_inputs {
            cache::RepoListing::capture(session.git())
                .map(|listing| Arc::new(cache::inputs::InputsSnapshot::from_listing(listing)))
        } else {
            None
        };
        if capture_state {
            let hidden = hidden_paths(options, session);
            match cache::RunState::capture(
                session.git(),
                snapshot,
                visibility(options, session, &hidden),
                &options.task_env,
                shared_snapshot.as_ref().map(|snap| snap.listed_bytes()),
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
        if let Some(inputs) =
            plan.inputs_cache_with_snapshot(options, session, max_arg_length, shared_snapshot)
        {
            let mut cached = vec![false; tasks.len()];
            let mut deferred = vec![false; tasks.len()];
            for (index, task) in tasks.iter().enumerate() {
                match inputs.key_shared(task, &not_visible) {
                    Ok(key) => cached[index] = inputs.passed_before(&key),
                    Err(cache::inputs::NoDigest::BlockedByHidden) => {
                        deferred[index] = true;
                    }
                    Err(_) => {}
                }
            }
            plan.cached = cached;
            plan.deferred_by_hidden = deferred;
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
    pub fn inputs_cache<'a>(
        &'a self,
        options: &'a RunOptions,
        session: &'a GitSession,
        max_arg_length: usize,
    ) -> Option<cache::inputs::InputsCache<'a>> {
        self.inputs_cache_with_snapshot(options, session, max_arg_length, None)
    }

    fn inputs_cache_with_snapshot<'a>(
        &'a self,
        options: &'a RunOptions,
        session: &'a GitSession,
        max_arg_length: usize,
        initial: Option<Arc<cache::inputs::InputsSnapshot>>,
    ) -> Option<cache::inputs::InputsCache<'a>> {
        (options.cache != CacheMode::Off).then(|| {
            cache::inputs::InputsCache::new(
                session.git(),
                &session.snapshot().repo_root,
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
            )
        })
    }

    /// Remember the tasks with inputs that passed, and forget those that failed. Call it before a
    /// rollback, which hides what the tasks changed.
    pub fn record_inputs(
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

    pub fn all_cached(&self) -> bool {
        self.cached.iter().all(|&hit| hit)
    }

    pub fn report_all_cached(tasks: &[ResolvedTask], sink: &dyn EventSink) -> Vec<TaskResult> {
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
    pub fn record(&mut self, options: &RunOptions, session: &GitSession, results: &[TaskResult]) {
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

pub(crate) fn hidden_paths(options: &RunOptions, session: &GitSession) -> Vec<String> {
    session.tracked_paths_to_hide(
        options.hide.hides_partially_staged(),
        options.hide.hides_all_unstaged(),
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
        hidden_untracked: if options.hide.hides_untracked() && !session.has_hidden_untracked() {
            &session.snapshot().status.untracked_files
        } else {
            &[]
        },
    }
}
