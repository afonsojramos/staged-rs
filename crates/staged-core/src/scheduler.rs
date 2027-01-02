use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::access::Access;
use crate::cache::inputs::{InputsCache, NoDigest};
use crate::events::Event;
use crate::exec::{CommandOutput, ExecContext, ExecOutcome, command_cwd, execute_command_spec};
use crate::git::inspect::{StagedFile, relative_slash_path};
use crate::resolver::{CallbackResult, ResolvedTask, TaskAction};
use crate::{CancelInner, CancelToken};

/// Execution summary for one resolved task.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TaskResult {
    /// Zero-based index of the task in declaration order.
    pub task_index: usize,
    /// Display label (rule name or glob key) of the task.
    pub label: String,
    /// Declared or inferred file access mode of the task.
    pub access: Access,
    /// Repo-relative paths (forward-slash normalized) matched by this task.
    pub files: Vec<String>,
    /// `true` if every command/callback step succeeded (or the task was skipped from cache).
    pub success: bool,
    /// `true` if the task stopped because of caller cancellation or a fail-fast sibling abort.
    pub cancelled: bool,
    /// The task did not run: it already passed in exactly this state (`RunOptions::cache`).
    pub cached: bool,
    /// Spawn or panic error message if a command failed to start.
    pub spawn_error: Option<String>,
    /// Captured outputs from each executed command chunk or callback step.
    pub outputs: Vec<CommandOutput>,
    /// Elapsed wall-clock duration of the task.
    pub duration: Duration,
}

/// How to run the tasks of one run.
pub(crate) struct Schedule<'a> {
    pub relative_paths: bool,
    pub continue_on_error: bool,
    pub concurrency: usize,
    /// Which tasks wait for each other; see [`plan_order`].
    pub order: &'a [DagNode],
    /// Per task: it already passed in this state. A task that declares its inputs is looked at
    /// again at the end, see [`SchedulerState::late`]. Any other is reported without running it.
    pub cached: &'a [bool],
    /// Decides about the tasks that declare their inputs.
    pub inputs: Option<&'a InputsCache<'a>>,
}

/// Result of a task that is reported as passed without running.
pub(crate) fn cached_result(task_index: usize, task: &ResolvedTask) -> TaskResult {
    TaskResult {
        task_index,
        label: task.label.clone(),
        access: task.access,
        files: task.files.clone(),
        success: true,
        cancelled: false,
        cached: true,
        spawn_error: None,
        outputs: Vec::new(),
        duration: Duration::ZERO,
    }
}

#[derive(Debug)]
pub(crate) struct ScheduleOutcome {
    pub results: Vec<TaskResult>,
    pub any_failed: bool,
    pub cancelled: bool,
}

/// How many tasks one task waits for, and which tasks wait for it.
#[derive(Debug, Default, Clone)]
pub(crate) struct DagNode {
    pub in_degree: usize,
    pub dependents: Vec<usize>,
}

struct SchedulerState {
    /// Tasks that can start. The first one in declaration order goes next, so that with one worker
    /// the rules of a lint-staged config run in that order.
    ready: BTreeSet<usize>,
    /// Checks that passed before with the same inputs, mapped to the `exec_epoch` when they
    /// started checking. A task that still runs can change those inputs without saying so, for
    /// example generate code. Once everything else finishes, if `exec_epoch` has not advanced
    /// since every deferred check started (zero tasks executed and zero event-sink callbacks ran
    /// in between), all deferred checks can be finalized as cached together; otherwise the shared
    /// snapshot is invalidated and they re-verify. Nothing waits for a check.
    late: BTreeMap<usize, u64>,
    /// Monotonic counter incremented whenever any task finishes executing or panics. Pre-hide
    /// `late` entries from `CachePlan` start at epoch 0 while `exec_epoch` starts at 1, so they
    /// always re-verify after hiding.
    exec_epoch: u64,
    in_degree: Vec<usize>,
    started: Vec<bool>,
    in_flight: usize,
    completed: usize,
    failed: bool,
    results: Vec<Option<TaskResult>>,
}

/// Decide which tasks wait for each other. Tasks that write the same file take turns in
/// declaration order. A task that only reads waits for every task that writes one of its files,
/// wherever it is declared. Writers never wait for readers, so there is no cycle.
pub(crate) fn plan_order(tasks: &[ResolvedTask]) -> Vec<DagNode> {
    // Waiting for the last writer of a file is enough: it waits for the one before it.
    let mut last_writer: HashMap<&str, usize> = HashMap::new();
    let mut waits_for: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); tasks.len()];
    for (index, task) in tasks.iter().enumerate() {
        if task.access == Access::Writes {
            for file in &task.files {
                if let Some(previous) = last_writer.insert(file, index)
                    && previous != index
                {
                    waits_for[index].insert(previous);
                }
            }
        }
    }
    for (index, task) in tasks.iter().enumerate() {
        if task.access == Access::Reads {
            waits_for[index].extend(
                task.files
                    .iter()
                    .filter_map(|f| last_writer.get(f.as_str())),
            );
            if let Some(inputs) = &task.inputs {
                let read = last_writer.iter().filter(|(file, _)| inputs.covers(file));
                waits_for[index].extend(read.map(|(_, writer)| *writer));
            }
        }
    }

    let mut nodes = vec![DagNode::default(); tasks.len()];
    for (index, writers) in waits_for.into_iter().enumerate() {
        nodes[index].in_degree = writers.len();
        for writer in writers {
            nodes[writer].dependents.push(index);
        }
    }
    nodes
}

struct InFlightGuard<'a> {
    state: &'a Mutex<SchedulerState>,
    cv: &'a Condvar,
    abort: &'a CancelInner,
    inputs: Option<&'a InputsCache<'a>>,
    is_writer: bool,
    armed: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Avoid resuming a listener panic while already unwinding, which would abort the host.
            self.abort.trigger_catching_panics();
            if let Some(cache) = self.inputs {
                if self.is_writer {
                    cache.end_writer();
                } else {
                    cache.invalidate();
                }
            }
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_flight = guard.in_flight.saturating_sub(1);
            guard.exec_epoch = guard.exec_epoch.wrapping_add(1);
            guard.failed = true;
            self.cv.notify_all();
        }
    }
}

/// Map each task's repo-relative file paths into command arguments and run the tasks, in
/// parallel except where `order` makes one wait.
pub(crate) fn run_tasks(
    tasks: &[ResolvedTask],
    repo_to_file: &HashMap<&str, &StagedFile>,
    schedule: &Schedule<'_>,
    exec: &ExecContext<'_>,
) -> ScheduleOutcome {
    let Schedule {
        relative_paths,
        continue_on_error,
        concurrency,
        order: dag,
        cached,
        inputs,
    } = *schedule;
    let ExecContext { cancel, sink, .. } = *exec;
    if tasks.is_empty() {
        return ScheduleOutcome {
            results: Vec::new(),
            any_failed: false,
            cancelled: false,
        };
    }

    let has_passed = |idx: usize| cached.get(idx).copied().unwrap_or(false);
    let is_late = |idx: usize| has_passed(idx) && tasks[idx].skippable_by().is_some();
    let is_cached = |idx: usize| has_passed(idx) && !is_late(idx);
    for (idx, task) in tasks.iter().enumerate() {
        sink.on_event(if is_cached(idx) {
            Event::TaskCached {
                task_index: idx,
                label: &task.label,
                file_count: task.files.len(),
            }
        } else {
            Event::TaskQueued {
                task_index: idx,
                label: &task.label,
                file_count: task.files.len(),
            }
        });
    }

    let mut ready = BTreeSet::new();
    let mut in_degree: Vec<usize> = dag.iter().map(|node| node.in_degree).collect();
    // Cached tasks count as completed, which also releases the tasks that wait for them.
    for (_, node) in dag.iter().enumerate().filter(|(idx, _)| is_cached(*idx)) {
        for &dependent in &node.dependents {
            in_degree[dependent] -= 1;
        }
    }
    for (idx, &degree) in in_degree.iter().enumerate() {
        if degree == 0 && !has_passed(idx) {
            ready.insert(idx);
        }
    }

    let total = tasks.len();
    let workers = concurrency.max(1).min(total);
    // The caller's abort flag stops every action once one fails; see `run_action`.
    let internal_abort = exec.abort;
    // Token passed into host callbacks: observes fail-fast aborts (unless `continue_on_error`)
    // while forwarding `cancel()` directly to the shared caller `CancelToken`.
    let callback_cancel = if continue_on_error {
        cancel.clone()
    } else {
        cancel.with_abort(Arc::clone(exec.abort))
    };
    let state = Mutex::new(SchedulerState {
        ready,
        // Pre-hide `late` tasks from `CachePlan` start at epoch 0 (< `exec_epoch = 1`) so they
        // always re-verify after hiding once other tasks finish.
        late: (0..total)
            .filter(|&idx| is_late(idx))
            .map(|idx| (idx, 0))
            .collect(),
        exec_epoch: 1,
        in_degree,
        started: (0..total).map(is_cached).collect(),
        in_flight: 0,
        completed: (0..total).filter(|&idx| is_cached(idx)).count(),
        failed: false,
        results: tasks
            .iter()
            .enumerate()
            .map(|(idx, task)| is_cached(idx).then(|| cached_result(idx, task)))
            .collect(),
    });
    let cv = Condvar::new();

    thread::scope(|scope| {
        for _ in 0..workers {
            let state_ref = &state;
            let cv_ref = &cv;
            let abort_ref = internal_abort;
            let callback_cancel_ref = &callback_cancel;

            scope.spawn(move || {
                loop {
                    let (task_index, decides_now, is_writer, start_epoch) = {
                        let mut guard = state_ref
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        loop {
                            if cancel.is_cancelled()
                                || (!continue_on_error
                                    && (guard.failed || abort_ref.is_triggered()))
                            {
                                return;
                            }
                            if let Some(idx) = guard.ready.pop_first() {
                                guard.started[idx] = true;
                                guard.in_flight += 1;
                                let is_writer = tasks[idx].access != Access::Reads;
                                if is_writer && let Some(cache) = inputs {
                                    cache.begin_writer();
                                }
                                // Only skip directly when this is the sole remaining task (so no
                                // peer task or `EventSink` callback can run before another check).
                                let is_sole_remaining = guard.completed + 1 == total;
                                break (idx, is_sole_remaining, is_writer, guard.exec_epoch);
                            }
                            if guard.in_flight == 0 && !guard.late.is_empty() {
                                let all_current = guard
                                    .late
                                    .values()
                                    .all(|&checked_at| checked_at == guard.exec_epoch);
                                if !all_current {
                                    if let Some(cache) = inputs {
                                        cache.invalidate();
                                    }
                                    guard.ready =
                                        std::mem::take(&mut guard.late).into_keys().collect();
                                    cv_ref.notify_all();
                                    continue;
                                }
                                // Converged: every remaining task hit the quiescent snapshot with
                                // zero executed tasks and zero event-sink callbacks since any of
                                // them started checking. Finalize and report all of them together.
                                let converged: Vec<usize> =
                                    std::mem::take(&mut guard.late).into_keys().collect();
                                for &idx in &converged {
                                    guard.started[idx] = true;
                                    guard.completed += 1;
                                    guard.results[idx] = Some(cached_result(idx, &tasks[idx]));
                                }
                                cv_ref.notify_all();
                                drop(guard);
                                for idx in converged {
                                    let task = &tasks[idx];
                                    sink.on_event(Event::TaskCached {
                                        task_index: idx,
                                        label: &task.label,
                                        file_count: task.files.len(),
                                    });
                                }
                                return;
                            }
                            if guard.completed == total || guard.in_flight == 0 {
                                return;
                            }
                            guard = cv_ref
                                .wait(guard)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                    };

                    let mut in_flight_guard = InFlightGuard {
                        state: state_ref,
                        cv: cv_ref,
                        abort: abort_ref.as_ref(),
                        inputs,
                        is_writer,
                        armed: true,
                    };

                    let task = &tasks[task_index];
                    let run = TaskRun {
                        task,
                        task_index,
                        repo_to_file,
                        relative_paths,
                        continue_on_error,
                        exec,
                        callback_cancel: callback_cancel_ref,
                    };
                    let result = run.run_unless_passed(inputs, decides_now);

                    in_flight_guard.armed = false;
                    if is_writer && let Some(cache) = inputs {
                        cache.end_writer();
                    }
                    let mut guard = state_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.in_flight -= 1;
                    let Some(result) = result else {
                        guard.started[task_index] = false;
                        guard.late.insert(task_index, start_epoch);
                        cv_ref.notify_all();
                        continue;
                    };
                    let success = result.success;
                    guard.exec_epoch = guard.exec_epoch.wrapping_add(1);
                    guard.completed += 1;
                    guard.results[task_index] = Some(result);
                    if !success {
                        guard.failed = true;
                        if !continue_on_error {
                            cv_ref.notify_all();
                            return;
                        }
                    }

                    for &dep in &dag[task_index].dependents {
                        guard.in_degree[dep] -= 1;
                        if guard.in_degree[dep] == 0 && !guard.late.contains_key(&dep) {
                            guard.ready.insert(dep);
                        }
                    }
                    cv_ref.notify_all();
                }
            });
        }
    });

    let guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (task_index, task) in tasks.iter().enumerate() {
        if !guard.started[task_index] {
            for step in &task.steps {
                for action in step {
                    sink.on_event(Event::CommandSkipped {
                        task_index,
                        command: action.title(),
                        chunk_index: 0,
                        chunk_total: 1,
                    });
                }
            }
        }
    }
    let results: Vec<TaskResult> = guard.results.iter().flatten().cloned().collect();
    let cancelled = cancel.is_cancelled();
    let any_failed = !cancelled && (guard.failed || results.iter().any(|r| !r.success));

    ScheduleOutcome {
        results,
        any_failed,
        cancelled,
    }
}

/// One task that has to run.
struct TaskRun<'a> {
    task: &'a ResolvedTask,
    task_index: usize,
    repo_to_file: &'a HashMap<&'a str, &'a StagedFile>,
    relative_paths: bool,
    continue_on_error: bool,
    exec: &'a ExecContext<'a>,
    callback_cancel: &'a CancelToken,
}

impl TaskRun<'_> {
    /// Skip the task when it passed before with the same inputs, and remember it when it passes.
    /// `None` when it could be skipped, but `decides_now` is not set.
    fn run_unless_passed(
        &self,
        inputs: Option<&InputsCache<'_>>,
        decides_now: bool,
    ) -> Option<TaskResult> {
        let Self {
            task, task_index, ..
        } = *self;
        let Some(cache) = inputs else {
            return Some(self.run());
        };
        let key = cache.key_shared(task, &HashSet::new());
        Some(match key {
            Ok(key) if cache.passed_before(&key) => {
                if !decides_now {
                    return None;
                }
                self.exec.sink.on_event(Event::TaskCached {
                    task_index,
                    label: &task.label,
                    file_count: task.files.len(),
                });
                cached_result(task_index, task)
            }
            Ok(key) => {
                let result = self.run();
                if result.cancelled {
                    cache.invalidate();
                } else {
                    cache.finished(task, key, result.success);
                }
                result
            }
            Err(reason) => {
                if let NoDigest::Because(reason) = reason {
                    self.exec.sink.on_event(Event::InputsUnusable {
                        task_index,
                        label: &task.label,
                        reason: &reason,
                    });
                }
                let result = self.run();
                // Any executed task takes time during which files can change (or the task itself
                // may have written files despite `Access::Reads`), so discard any snapshot
                // published before or during this check's failed key lookup.
                cache.invalidate();
                result
            }
        })
    }

    /// Run the steps one after another, until one fails.
    fn run(&self) -> TaskResult {
        let Self {
            task,
            task_index,
            repo_to_file,
            relative_paths,
            continue_on_error,
            exec,
            callback_cancel,
        } = *self;
        let ExecContext { cancel, sink, .. } = *exec;
        let mut seen_files = BTreeSet::new();
        let dedup_repo_paths: Vec<&str> = task
            .files
            .iter()
            .map(String::as_str)
            .filter(|p| seen_files.insert(*p))
            .collect();

        sink.on_event(Event::TaskStarted {
            task_index,
            label: &task.label,
            file_count: dedup_repo_paths.len(),
        });

        let started = Instant::now();
        let mut all_outputs = Vec::new();
        let mut success = true;
        let mut was_cancelled = false;
        let mut spawn_error = None;

        let step_ctx = StepContext {
            task_index,
            repo_paths: &dedup_repo_paths,
            repo_to_file,
            relative_paths,
            continue_on_error,
            exec,
            callback_cancel,
        };
        for (step_idx, step) in task.steps.iter().enumerate() {
            let outcomes: Vec<ExecOutcome> = if let [action] = step.as_slice() {
                vec![run_action(action, &step_ctx)]
            } else {
                thread::scope(|step_scope| {
                    let handles: Vec<_> = step
                        .iter()
                        .map(|action| {
                            let step_ctx = &step_ctx;
                            step_scope.spawn(move || run_action(action, step_ctx))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| {
                            handle.join().unwrap_or_else(|_| ExecOutcome::SpawnError {
                                command: String::from("task step"),
                                error: std::io::Error::other("task step panicked"),
                                outputs: Vec::new(),
                            })
                        })
                        .collect()
                })
            };

            let mut step_failed = false;
            // An action killed because a sibling in this step failed is part of that
            // failure. One killed because the run was cancelled, or because another
            // task failed, was cancelled.
            let sibling_failed = outcomes.iter().any(|outcome| {
                matches!(
                    outcome,
                    ExecOutcome::Failed(_) | ExecOutcome::SpawnError { .. }
                )
            });
            for outcome in outcomes {
                match outcome {
                    ExecOutcome::Success(outs) => all_outputs.extend(outs),
                    ExecOutcome::Failed(outs) => {
                        all_outputs.extend(outs);
                        step_failed = true;
                    }
                    ExecOutcome::Cancelled(outs) => {
                        all_outputs.extend(outs);
                        step_failed = true;
                        was_cancelled |= !sibling_failed || cancel.is_cancelled();
                    }
                    ExecOutcome::SpawnError {
                        command,
                        error,
                        outputs,
                    } => {
                        all_outputs.extend(outputs);
                        step_failed = true;
                        spawn_error.get_or_insert(format!("failed to spawn `{command}`: {error}"));
                    }
                }
            }
            if step_failed {
                success = false;
                if was_cancelled || cancel.is_cancelled() || !continue_on_error {
                    for skipped_step in &task.steps[step_idx + 1..] {
                        for action in skipped_step {
                            sink.on_event(Event::CommandSkipped {
                                task_index,
                                command: action.title(),
                                chunk_index: 0,
                                chunk_total: 1,
                            });
                        }
                    }
                    break;
                }
            }
        }

        let duration = started.elapsed();
        sink.on_event(Event::TaskFinished {
            task_index,
            label: &task.label,
            success,
            cancelled: was_cancelled,
            duration,
        });

        if !success && !was_cancelled && !continue_on_error {
            exec.abort.trigger_catching_panics();
        }

        TaskResult {
            task_index,
            label: task.label.clone(),
            access: task.access,
            files: dedup_repo_paths.into_iter().map(str::to_owned).collect(),
            success,
            cancelled: was_cancelled,
            cached: false,
            spawn_error,
            outputs: all_outputs,
            duration,
        }
    }
}

struct StepContext<'a> {
    task_index: usize,
    repo_paths: &'a [&'a str],
    repo_to_file: &'a HashMap<&'a str, &'a StagedFile>,
    relative_paths: bool,
    continue_on_error: bool,
    exec: &'a ExecContext<'a>,
    callback_cancel: &'a CancelToken,
}

/// Run one action of a step. A failure stops the rest of the run (unless `continue_on_error`)
/// by raising the shared abort flag at once, which both kills sibling commands and is observed by
/// active callbacks via `callback_cancel`.
fn run_action(action: &TaskAction, ctx: &StepContext<'_>) -> ExecOutcome {
    // A panic (in a host callback or event sink) fails this action like an error would, so it
    // also stops its parallel siblings instead of leaving them to run to completion.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_action_inner(action, ctx)
    }))
    .unwrap_or_else(|_| ExecOutcome::SpawnError {
        command: action.title().to_owned(),
        error: std::io::Error::other("the action panicked"),
        outputs: Vec::new(),
    });
    if !ctx.continue_on_error
        && matches!(
            outcome,
            ExecOutcome::Failed(_) | ExecOutcome::SpawnError { .. }
        )
    {
        ctx.exec.abort.trigger_catching_panics();
    }
    outcome
}

fn run_action_inner(action: &TaskAction, ctx: &StepContext<'_>) -> ExecOutcome {
    let exec = ctx.exec;
    match action {
        TaskAction::Command(spec) => {
            let cwd = command_cwd(spec, exec.repo_root, exec.default_cwd);
            let files = format_command_files(
                ctx.repo_paths,
                ctx.repo_to_file,
                exec.repo_root,
                exec.canonical_root,
                cwd,
                exec.default_cwd,
                ctx.relative_paths,
            );
            execute_command_spec(spec, &files, ctx.task_index, exec)
        }
        TaskAction::Callback {
            title,
            callback,
            cwd,
        } => {
            if ctx.callback_cancel.is_cancelled() {
                exec.sink.on_event(Event::CommandSkipped {
                    task_index: ctx.task_index,
                    command: title,
                    chunk_index: 0,
                    chunk_total: 1,
                });
                return ExecOutcome::Cancelled(Vec::new());
            }
            let callback_cwd = cwd.as_deref().unwrap_or(exec.default_cwd);
            let files = format_command_files(
                ctx.repo_paths,
                ctx.repo_to_file,
                exec.repo_root,
                exec.canonical_root,
                callback_cwd,
                exec.default_cwd,
                ctx.relative_paths,
            );
            exec.sink.on_event(Event::CommandStarted {
                task_index: ctx.task_index,
                command: title,
                chunk_index: 0,
                chunk_total: 1,
            });
            let started = Instant::now();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                callback.run(&files, ctx.callback_cancel)
            }))
            .unwrap_or_else(|_| CallbackResult {
                success: false,
                output: format!("task `{title}` panicked"),
            });
            let duration = started.elapsed();
            let caller_cancelled = exec.cancel.is_cancelled();
            let aborted = !ctx.continue_on_error && exec.abort.is_triggered();
            let cancelled = caller_cancelled || (!result.success && aborted);
            let exit_code = if cancelled {
                None
            } else {
                Some(i32::from(!result.success))
            };
            let (stdout, truncated) = crate::exec::truncate_output(result.output.into_bytes());
            exec.sink.on_event(Event::CommandFinished {
                task_index: ctx.task_index,
                command: title,
                chunk_index: 0,
                chunk_total: 1,
                exit_code,
                cancelled,
                stdout: &stdout,
                stderr: &[],
                truncated,
                duration,
            });
            let output = CommandOutput {
                command: title.clone(),
                exit_code,
                cancelled,
                stdout,
                stderr: Vec::new(),
                truncated,
                duration,
            };
            if caller_cancelled {
                ExecOutcome::Cancelled(vec![output])
            } else if result.success {
                ExecOutcome::Success(vec![output])
            } else if aborted {
                ExecOutcome::Cancelled(vec![output])
            } else {
                ExecOutcome::Failed(vec![output])
            }
        }
    }
}

fn format_command_files(
    repo_paths: &[&str],
    repo_to_file: &HashMap<&str, &StagedFile>,
    repo_root: &Path,
    canonical_root: &Path,
    cmd_cwd: &Path,
    default_cwd: &Path,
    relative_paths: bool,
) -> Vec<String> {
    let canonical_cmd_cwd = if relative_paths && cmd_cwd != default_cwd {
        Some(std::fs::canonicalize(cmd_cwd).unwrap_or_else(|_| cmd_cwd.to_path_buf()))
    } else {
        None
    };

    repo_paths
        .iter()
        .map(|repo_path| {
            if let Some(staged) = repo_to_file.get(repo_path) {
                if !relative_paths {
                    staged.abs_path.to_string_lossy().into_owned()
                } else if let Some(ccwd) = &canonical_cmd_cwd {
                    relative_slash_path(&canonical_root.join(repo_path), ccwd)
                } else {
                    staged.cwd_rel_path.clone()
                }
            } else if relative_paths {
                (*repo_path).to_owned()
            } else {
                repo_root.join(repo_path).to_string_lossy().into_owned()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::CommandSpec;

    fn task(access: Access, files: &[&str]) -> ResolvedTask {
        let steps = vec![vec![CommandSpec::new("true", vec![]).into()]];
        let files = files.iter().map(|file| (*file).to_owned()).collect();
        ResolvedTask {
            access,
            ..ResolvedTask::new("task", steps, files)
        }
    }

    /// For each task, the tasks it waits for.
    fn waits(tasks: &[ResolvedTask]) -> Vec<Vec<usize>> {
        let order = plan_order(tasks);
        let waits: Vec<Vec<usize>> = (0..tasks.len())
            .map(|index| {
                (0..tasks.len())
                    .filter(|&other| order[other].dependents.contains(&index))
                    .collect()
            })
            .collect();
        for (node, waits) in order.iter().zip(&waits) {
            assert_eq!(node.in_degree, waits.len());
        }
        waits
    }

    #[test]
    fn writers_of_one_file_take_turns_in_declaration_order() {
        let tasks = [
            task(Access::Writes, &["a.ts", "b.css"]),
            task(Access::Writes, &["a.ts"]),
            task(Access::Writes, &["lib.rs"]),
            task(Access::Writes, &["b.css", "a.ts"]),
        ];
        assert_eq!(waits(&tasks), [vec![], vec![0], vec![], vec![0, 1]]);
    }

    #[test]
    fn readers_wait_for_the_writers_of_their_files_wherever_they_are_declared() {
        let tasks = [
            task(Access::Reads, &["a.ts", "b.css"]),
            task(Access::Writes, &["a.ts"]),
            task(Access::Writes, &["a.ts"]),
            task(Access::Writes, &["b.css"]),
            task(Access::Reads, &["lib.rs"]),
            task(Access::Reads, &["a.ts"]),
        ];
        assert_eq!(
            waits(&tasks),
            [vec![2, 3], vec![], vec![1], vec![], vec![], vec![2]]
        );
    }

    #[test]
    fn a_reader_waits_for_the_writers_of_its_inputs() {
        let mut types = task(Access::Reads, &["web/a.ts"]);
        let inputs = vec!["src/**/*.json".into(), "!src/skip.json".into()];
        types.inputs = Some(
            crate::inputs::Inputs::new(Path::new("/repo"), Path::new("/repo/web"), inputs).unwrap(),
        );
        let tasks = [
            types,
            task(Access::Writes, &["web/src/deep/messages.json"]),
            task(Access::Writes, &["web/src/skip.json"]),
            task(Access::Writes, &["src/other.json"]),
        ];
        assert_eq!(waits(&tasks), [vec![1], vec![], vec![], vec![]]);
    }

    /// lint-staged runs every rule in parallel, and people split checks into rules for that.
    #[test]
    fn a_rule_that_does_not_say_what_it_does_waits_for_nothing() {
        let tasks = [
            task(Access::Unknown, &["a.ts"]),
            task(Access::Writes, &["a.ts"]),
            task(Access::Unknown, &["a.ts"]),
        ];
        assert_eq!(waits(&tasks), [vec![], vec![], vec![]] as [Vec<usize>; 3]);
    }

    #[test]
    fn a_file_listed_twice_does_not_make_a_task_wait_for_itself() {
        assert_eq!(
            waits(&[task(Access::Writes, &["a.ts", "a.ts"])]),
            [vec![]] as [Vec<usize>; 1]
        );
    }
}
