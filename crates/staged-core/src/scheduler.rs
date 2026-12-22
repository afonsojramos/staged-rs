use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::events::Event;
use crate::exec::{CommandOutput, ExecContext, ExecOutcome, command_cwd, execute_command_spec};
use crate::git::inspect::{StagedFile, relative_slash_path};
use crate::resolver::{CallbackResult, ResolvedTask, TaskAction};

#[derive(Debug, Clone)]
pub struct TaskResult {
    pub task_index: usize,
    pub label: String,
    pub success: bool,
    pub cancelled: bool,
    /// The task did not run: it already passed in exactly this state (`RunOptions::cache`).
    pub cached: bool,
    pub spawn_error: Option<String>,
    pub outputs: Vec<CommandOutput>,
    pub duration: Duration,
}

/// How to run the tasks of one run.
pub(crate) struct Schedule<'a> {
    pub relative_paths: bool,
    pub continue_on_error: bool,
    pub concurrency: usize,
    pub serialize_overlapping: bool,
    /// Per task: it already passed in this state, so report it without running it.
    pub cached: &'a [bool],
}

/// Result of a task that is reported as passed without running.
pub(crate) fn cached_result(task_index: usize, task: &ResolvedTask) -> TaskResult {
    TaskResult {
        task_index,
        label: task.label.clone(),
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

struct DagNode {
    in_degree: usize,
    dependents: Vec<usize>,
}

struct SchedulerState {
    ready: VecDeque<usize>,
    in_degree: Vec<usize>,
    started: Vec<bool>,
    in_flight: usize,
    completed: usize,
    failed: bool,
    results: Vec<Option<TaskResult>>,
}

/// Nodes without dependencies: every task may start as soon as a worker is free.
fn independent_nodes(count: usize) -> Vec<DagNode> {
    (0..count)
        .map(|_| DagNode {
            in_degree: 0,
            dependents: Vec::new(),
        })
        .collect()
}

/// Build the overlap dependency DAG: task `j` depends on the latest earlier task `i < j`
/// for each file in `task[j].files` that also belonged to an earlier task.
fn build_overlap_dag(tasks: &[ResolvedTask]) -> Vec<DagNode> {
    let mut nodes = independent_nodes(tasks.len());

    let mut last_owner: HashMap<&str, usize> = HashMap::new();

    for (j, task) in tasks.iter().enumerate() {
        let mut deps_for_j = BTreeSet::new();
        for file in &task.files {
            if let Some(&prev) = last_owner.get(file.as_str())
                && prev != j
            {
                deps_for_j.insert(prev);
            }
            last_owner.insert(file.as_str(), j);
        }
        nodes[j].in_degree = deps_for_j.len();
        for prev in deps_for_j {
            nodes[prev].dependents.push(j);
        }
    }

    nodes
}

struct InFlightGuard<'a> {
    state: &'a Mutex<SchedulerState>,
    cv: &'a Condvar,
    abort: &'a AtomicBool,
    armed: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.abort.store(true, Ordering::Release);
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_flight = guard.in_flight.saturating_sub(1);
            guard.failed = true;
            self.cv.notify_all();
        }
    }
}

/// Map each task's repo-relative file paths into command arguments and run the tasks, in
/// parallel unless `serialize_overlapping` orders the ones that share files.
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
        serialize_overlapping,
        cached,
    } = *schedule;
    let ExecContext { cancel, sink, .. } = *exec;
    if tasks.is_empty() {
        return ScheduleOutcome {
            results: Vec::new(),
            any_failed: false,
            cancelled: false,
        };
    }

    let is_cached = |idx: usize| cached.get(idx).copied().unwrap_or(false);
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

    let dag = if serialize_overlapping {
        build_overlap_dag(tasks)
    } else {
        independent_nodes(tasks.len())
    };
    let mut ready = VecDeque::new();
    let mut in_degree: Vec<usize> = dag.iter().map(|node| node.in_degree).collect();
    // Cached tasks count as completed, which also releases the tasks that wait for them.
    for (_, node) in dag.iter().enumerate().filter(|(idx, _)| is_cached(*idx)) {
        for &dependent in &node.dependents {
            in_degree[dependent] -= 1;
        }
    }
    for (idx, &degree) in in_degree.iter().enumerate() {
        if degree == 0 && !is_cached(idx) {
            ready.push_back(idx);
        }
    }

    let total = tasks.len();
    let workers = concurrency.max(1).min(total);
    // The caller's abort flag stops every action once one fails; see `run_action`.
    let internal_abort = exec.abort;
    let state = Mutex::new(SchedulerState {
        ready,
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
            let dag_ref = &dag;
            let abort_ref = internal_abort;

            scope.spawn(move || {
                loop {
                    let task_index = {
                        let mut guard = state_ref
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        loop {
                            if cancel.is_cancelled()
                                || (!continue_on_error
                                    && (guard.failed || abort_ref.load(Ordering::Acquire)))
                            {
                                return;
                            }
                            if let Some(idx) = guard.ready.pop_front() {
                                guard.started[idx] = true;
                                guard.in_flight += 1;
                                break idx;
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
                        abort: abort_ref,
                        armed: true,
                    };

                    let task = &tasks[task_index];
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
                                    spawn_error.get_or_insert(format!(
                                        "failed to spawn `{command}`: {error}"
                                    ));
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
                        duration,
                    });

                    if !success && !was_cancelled && !continue_on_error {
                        abort_ref.store(true, Ordering::Release);
                    }

                    let result = TaskResult {
                        task_index,
                        label: task.label.clone(),
                        success,
                        cancelled: was_cancelled,
                        cached: false,
                        spawn_error,
                        outputs: all_outputs,
                        duration,
                    };

                    in_flight_guard.armed = false;
                    let mut guard = state_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.in_flight -= 1;
                    guard.completed += 1;
                    guard.results[task_index] = Some(result);
                    if !success {
                        guard.failed = true;
                        if !continue_on_error {
                            cv_ref.notify_all();
                            return;
                        }
                    }

                    for &dep in &dag_ref[task_index].dependents {
                        guard.in_degree[dep] -= 1;
                        if guard.in_degree[dep] == 0 {
                            guard.ready.push_back(dep);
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

struct StepContext<'a> {
    task_index: usize,
    repo_paths: &'a [&'a str],
    repo_to_file: &'a HashMap<&'a str, &'a StagedFile>,
    relative_paths: bool,
    continue_on_error: bool,
    exec: &'a ExecContext<'a>,
}

/// Run one action of a step. A failure stops the rest of the run (unless `continue_on_error`)
/// by raising the shared abort flag at once, so parallel siblings are killed like lint-staged's
/// `SIGKILL` on abort.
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
        ctx.exec.abort.store(true, Ordering::Release);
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
            if exec.cancel.is_cancelled() || exec.abort.load(Ordering::Acquire) {
                exec.sink.on_event(Event::CommandSkipped {
                    task_index: ctx.task_index,
                    command: title,
                });
                return ExecOutcome::Cancelled(Vec::new());
            }
            let callback_cwd = cwd.as_deref().unwrap_or(exec.default_cwd);
            let files = format_command_files(
                ctx.repo_paths,
                ctx.repo_to_file,
                exec.repo_root,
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
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback.run(&files)))
                    .unwrap_or_else(|_| CallbackResult {
                        success: false,
                        output: format!("task `{title}` panicked"),
                    });
            let duration = started.elapsed();
            let exit_code = Some(i32::from(!result.success));
            let stdout = result.output.into_bytes();
            exec.sink.on_event(Event::CommandFinished {
                task_index: ctx.task_index,
                command: title,
                exit_code,
                stdout: &stdout,
                stderr: &[],
                duration,
            });
            let output = CommandOutput {
                command: title.clone(),
                exit_code,
                stdout,
                stderr: Vec::new(),
                duration,
            };
            if result.success {
                ExecOutcome::Success(vec![output])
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
    cmd_cwd: &Path,
    default_cwd: &Path,
    relative_paths: bool,
) -> Vec<String> {
    let canonical_cmd_cwd = if relative_paths && cmd_cwd != default_cwd {
        Some(std::fs::canonicalize(cmd_cwd).unwrap_or_else(|_| cmd_cwd.to_path_buf()))
    } else {
        None
    };
    let canonical_root = if canonical_cmd_cwd.is_some() {
        Some(std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf()))
    } else {
        None
    };

    repo_paths
        .iter()
        .map(|repo_path| {
            if let Some(staged) = repo_to_file.get(repo_path) {
                if !relative_paths {
                    staged.abs_path.to_string_lossy().into_owned()
                } else if let (Some(ccwd), Some(croot)) = (&canonical_cmd_cwd, &canonical_root) {
                    relative_slash_path(&croot.join(repo_path), ccwd)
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

    #[test]
    fn overlap_dag_serializes_overlapping_and_parallelizes_disjoint() {
        let tasks = vec![
            ResolvedTask {
                label: "*".into(),
                steps: vec![vec![CommandSpec::new("true", vec![]).into()]],
                files: vec!["a.ts".into(), "b.css".into()],
            },
            ResolvedTask {
                label: "*.ts".into(),
                steps: vec![vec![CommandSpec::new("true", vec![]).into()]],
                files: vec!["a.ts".into()],
            },
            ResolvedTask {
                label: "*.rs".into(),
                steps: vec![vec![CommandSpec::new("true", vec![]).into()]],
                files: vec!["lib.rs".into()],
            },
            ResolvedTask {
                label: "*.css".into(),
                steps: vec![vec![CommandSpec::new("true", vec![]).into()]],
                files: vec!["b.css".into()],
            },
        ];

        let dag = build_overlap_dag(&tasks);
        assert_eq!(dag[0].in_degree, 0);
        assert_eq!(dag[1].in_degree, 1); // depends on task 0 (a.ts)
        assert_eq!(dag[2].in_degree, 0); // disjoint (lib.rs)
        assert_eq!(dag[3].in_degree, 1); // depends on task 0 (b.css)
        assert_eq!(dag[0].dependents, vec![1, 3]);
    }

    #[test]
    fn duplicate_files_in_single_task_do_not_create_self_cycle() {
        let tasks = vec![ResolvedTask {
            label: "dup".into(),
            steps: vec![vec![CommandSpec::new("true", vec![]).into()]],
            files: vec!["a.ts".into(), "a.ts".into()],
        }];
        let dag = build_overlap_dag(&tasks);
        assert_eq!(dag[0].in_degree, 0);
        assert_eq!(dag[0].dependents, Vec::<usize>::new());
    }
}
