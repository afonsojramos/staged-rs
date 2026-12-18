use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::CancelToken;
use crate::events::{Event, EventSink};
use crate::exec::{CommandOutput, ExecOutcome, execute_command_spec};
use crate::git::inspect::{StagedFile, relative_slash_path};
use crate::resolver::ResolvedTask;

#[derive(Debug, Clone)]
pub struct TaskResult {
    pub task_index: usize,
    pub label: String,
    pub success: bool,
    pub cancelled: bool,
    pub spawn_error: Option<String>,
    pub outputs: Vec<CommandOutput>,
    pub duration: Duration,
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
    in_flight: usize,
    completed: usize,
    failed: bool,
    results: Vec<Option<TaskResult>>,
}

/// Build the overlap dependency DAG: task `j` depends on the latest earlier task `i < j`
/// for each file in `task[j].files` that also belonged to an earlier task.
fn build_overlap_dag(tasks: &[ResolvedTask]) -> Vec<DagNode> {
    let mut nodes: Vec<DagNode> = (0..tasks.len())
        .map(|_| DagNode {
            in_degree: 0,
            dependents: Vec::new(),
        })
        .collect();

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

/// Map each task's repo-relative file paths into command arguments and run the overlap DAG.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_tasks(
    tasks: &[ResolvedTask],
    repo_to_file: &HashMap<&str, &StagedFile>,
    repo_root: &Path,
    default_cwd: &Path,
    relative_paths: bool,
    continue_on_error: bool,
    concurrency: usize,
    max_arg_length: usize,
    cancel: &CancelToken,
    sink: &dyn EventSink,
) -> ScheduleOutcome {
    if tasks.is_empty() {
        return ScheduleOutcome {
            results: Vec::new(),
            any_failed: false,
            cancelled: false,
        };
    }

    for (idx, task) in tasks.iter().enumerate() {
        sink.on_event(Event::TaskQueued {
            task_index: idx,
            label: &task.label,
            file_count: task.files.len(),
        });
    }

    let dag = build_overlap_dag(tasks);
    let mut ready = VecDeque::new();
    let mut in_degree = Vec::with_capacity(dag.len());
    for (idx, node) in dag.iter().enumerate() {
        in_degree.push(node.in_degree);
        if node.in_degree == 0 {
            ready.push_back(idx);
        }
    }

    let total = tasks.len();
    let workers = concurrency.max(1).min(total);
    let internal_abort = AtomicBool::new(false);
    let state = Mutex::new(SchedulerState {
        ready,
        in_degree,
        in_flight: 0,
        completed: 0,
        failed: false,
        results: (0..total).map(|_| None).collect(),
    });
    let cv = Condvar::new();

    thread::scope(|scope| {
        for _ in 0..workers {
            let state_ref = &state;
            let cv_ref = &cv;
            let dag_ref = &dag;
            let abort_ref = &internal_abort;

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

                    for cmd in &task.commands {
                        let cmd_cwd = cmd.cwd.as_deref().unwrap_or(default_cwd);
                        let cmd_files = format_command_files(
                            &dedup_repo_paths,
                            repo_to_file,
                            repo_root,
                            cmd_cwd,
                            default_cwd,
                            relative_paths,
                        );
                        match execute_command_spec(
                            cmd,
                            &cmd_files,
                            repo_root,
                            default_cwd,
                            max_arg_length,
                            cancel,
                            abort_ref,
                            task_index,
                            sink,
                        ) {
                            ExecOutcome::Success(outs) => all_outputs.extend(outs),
                            ExecOutcome::Failed(outs) => {
                                all_outputs.extend(outs);
                                success = false;
                                if !continue_on_error {
                                    break;
                                }
                            }
                            ExecOutcome::Cancelled(outs) => {
                                all_outputs.extend(outs);
                                success = false;
                                was_cancelled = true;
                                break;
                            }
                            ExecOutcome::SpawnError { command, error } => {
                                success = false;
                                spawn_error = Some(format!("failed to spawn `{command}`: {error}"));
                                if !continue_on_error {
                                    break;
                                }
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
    let results: Vec<TaskResult> = guard.results.iter().flatten().cloned().collect();
    let cancelled = cancel.is_cancelled();
    let any_failed = !cancelled && (guard.failed || results.iter().any(|r| !r.success));

    ScheduleOutcome {
        results,
        any_failed,
        cancelled,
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
                commands: vec![CommandSpec::new("true", vec![])],
                files: vec!["a.ts".into(), "b.css".into()],
            },
            ResolvedTask {
                label: "*.ts".into(),
                commands: vec![CommandSpec::new("true", vec![])],
                files: vec!["a.ts".into()],
            },
            ResolvedTask {
                label: "*.rs".into(),
                commands: vec![CommandSpec::new("true", vec![])],
                files: vec!["lib.rs".into()],
            },
            ResolvedTask {
                label: "*.css".into(),
                commands: vec![CommandSpec::new("true", vec![])],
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
            commands: vec![CommandSpec::new("true", vec![])],
            files: vec!["a.ts".into(), "a.ts".into()],
        }];
        let dag = build_overlap_dag(&tasks);
        assert_eq!(dag[0].in_degree, 0);
        assert_eq!(dag[0].dependents, Vec::<usize>::new());
    }
}
