use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use staged_core::{
    Access, CacheStatus, Event, EventSink, InterruptedBackup, RecoveryInfo, ResolveError,
    RunOutcome, RunPlan, RunStatus,
};

use super::{SelectionKind, WarningSink};

const SCHEMA_VERSION: u32 = 1;

#[derive(Default)]
struct JsonEvents {
    extra_warnings: Vec<String>,
    interrupted_backups: Vec<JsonInterruptedBackup>,
    recovery: Option<JsonRecovery>,
    backup_ref: Option<String>,
    rollback_finished: bool,
    resolver_error: Option<String>,
    run_duration: Option<Duration>,
}

/// Collects structured event metadata during a `--format json` run and emits a single JSON
/// payload to stdout on completion.
pub struct JsonReporter {
    warnings: Arc<WarningSink>,
    events: Mutex<JsonEvents>,
}

impl JsonReporter {
    pub fn new(warnings: Arc<WarningSink>) -> Self {
        Self {
            warnings,
            events: Mutex::new(JsonEvents::default()),
        }
    }

    pub fn print_run(
        &self,
        outcome: &RunOutcome,
        selection: SelectionKind,
        diff_base: Option<&str>,
    ) {
        let events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut warnings = self.warnings.snapshot();
        warnings.extend(events.extra_warnings.iter().cloned());

        let duration = events.run_duration.unwrap_or(outcome.duration);
        let tasks = outcome
            .task_results
            .iter()
            .map(|task| JsonTaskResult {
                task_index: task.task_index,
                label: task.label.clone(),
                access: access_str(task.access),
                files: task.files.clone(),
                success: task.success,
                cancelled: task.cancelled,
                cached: task.cached,
                duration_ms: duration_ms(task.duration),
                spawn_error: task.spawn_error.clone(),
                commands: task
                    .outputs
                    .iter()
                    .map(|cmd| JsonCommandOutput {
                        command: cmd.command.clone(),
                        exit_code: cmd.exit_code,
                        duration_ms: duration_ms(cmd.duration),
                        truncated: cmd.truncated,
                        stdout: String::from_utf8_lossy(&cmd.stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&cmd.stderr).into_owned(),
                    })
                    .collect(),
            })
            .collect();

        let payload = JsonRunReport {
            schema_version: SCHEMA_VERSION,
            mode: "run",
            status: status_str(outcome.status),
            duration_ms: duration_ms(duration),
            selection: selection.as_str(),
            diff_base: diff_base.map(str::to_owned),
            modified_files: outcome.modified_files.clone(),
            warnings,
            tasks,
            recovery: outcome
                .recovery
                .as_ref()
                .map(JsonRecovery::from)
                .or_else(|| events.recovery.clone()),
            interrupted_backups: events.interrupted_backups.clone(),
            error: events.resolver_error.clone(),
        };
        emit_json(&payload);
    }

    pub fn print_error(&self, mode: &str, error: &str) {
        let events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut warnings = self.warnings.snapshot();
        warnings.extend(events.extra_warnings.iter().cloned());
        let recovery = events.recovery.clone().map(|mut rec| {
            rec.restored = rec.restored && events.rollback_finished;
            if !events.rollback_finished && rec.backup_ref.is_none() {
                rec.backup_ref.clone_from(&events.backup_ref);
            }
            rec
        });
        let payload = JsonErrorReport {
            schema_version: SCHEMA_VERSION,
            mode,
            status: "error",
            error,
            warnings: &warnings,
            recovery: recovery.as_ref(),
            interrupted_backups: &events.interrupted_backups,
        };
        emit_json(&payload);
    }

    pub fn print_cancelled(&self, mode: &str, selection: SelectionKind, diff_base: Option<&str>) {
        let events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut warnings = self.warnings.snapshot();
        warnings.extend(events.extra_warnings.iter().cloned());
        if mode == "run" {
            let payload = JsonRunReport {
                schema_version: SCHEMA_VERSION,
                mode: "run",
                status: "cancelled",
                duration_ms: duration_ms(events.run_duration.unwrap_or(Duration::ZERO)),
                selection: selection.as_str(),
                diff_base: diff_base.map(str::to_owned),
                modified_files: Vec::new(),
                warnings,
                tasks: Vec::new(),
                recovery: events.recovery.clone(),
                interrupted_backups: events.interrupted_backups.clone(),
                error: events.resolver_error.clone(),
            };
            emit_json(&payload);
        } else {
            print_cancelled(mode, selection, diff_base, &warnings);
        }
    }

    pub fn print_plan(
        &self,
        plan: &RunPlan,
        selection: SelectionKind,
        diff_base: Option<&str>,
        impure_configs: &[String],
    ) {
        let payload = JsonPlanReport {
            schema_version: SCHEMA_VERSION,
            mode: "dry-run",
            status: "ok",
            selection: selection.as_str(),
            diff_base: diff_base.map(str::to_owned),
            repo_root: plan.repo_root.display().to_string(),
            files: plan
                .staged_files
                .iter()
                .map(|file| file.repo_path.clone())
                .collect(),
            impure_config: plan.impure_config,
            impure_configs: impure_configs.to_vec(),
            cache_unavailable: plan.cache_unavailable.clone(),
            warnings: self.warnings.snapshot(),
            tasks: plan
                .tasks
                .iter()
                .map(|task| {
                    let (cache_status, cache_unusable_reason) = match &task.cache_status {
                        CacheStatus::Miss => ("miss", None),
                        CacheStatus::Hit => ("hit", None),
                        CacheStatus::Recheck => ("recheck", None),
                        CacheStatus::PendingHide => ("pending_hide", None),
                        CacheStatus::Unusable(reason) => ("unusable", Some(reason.clone())),
                        _ => ("unknown", None),
                    };
                    JsonPlannedTask {
                        task_index: task.task_index,
                        label: task.label.clone(),
                        access: access_str(task.access),
                        files: task.files.clone(),
                        commands: task.commands.clone(),
                        waits_for: task.waits_for.clone(),
                        cache_status,
                        cache_unusable_reason,
                    }
                })
                .collect(),
        };
        emit_json(&payload);
    }
}

impl EventSink for JsonReporter {
    fn on_event(&self, event: Event<'_>) {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match event {
            Event::CacheUnavailable { reason, .. } => {
                events
                    .extra_warnings
                    .push(format!("`--cache` is off for this run because {reason}."));
            }
            Event::InputsUnusable { label, reason, .. } => {
                events
                    .extra_warnings
                    .push(format!("{label} is never skipped: in `inputs`, {reason}."));
            }
            Event::InterruptedRunRestored { files, .. } => {
                events.extra_warnings.push(format!(
                    "An earlier run did not finish. Restored the unstaged changes it had hidden: {}",
                    files.join(", ")
                ));
            }
            Event::InterruptedRunFound { backup, .. } => {
                events
                    .interrupted_backups
                    .push(JsonInterruptedBackup::from(backup));
            }
            Event::BackupCreated { backup_ref, .. } => {
                events.backup_ref = Some(backup_ref.to_owned());
            }
            Event::BackupDiscarded { .. } => {
                events.backup_ref = None;
            }
            Event::MergeConflict { recovery, .. } => {
                events.recovery = Some(JsonRecovery::from(recovery));
            }
            Event::RollbackFinished { .. } => {
                events.rollback_finished = true;
            }
            Event::ResolverFailed { error, .. } => {
                events.resolver_error = Some(match error {
                    ResolveError::Custom(message) => message.clone(),
                    other => other.to_string(),
                });
            }
            Event::Completed { duration, .. } => {
                events.run_duration = Some(duration);
            }
            _ => {}
        }
    }
}

pub fn print_error(mode: &str, error: &str, warnings: &[String]) {
    let payload = JsonErrorReport {
        schema_version: SCHEMA_VERSION,
        mode,
        status: "error",
        error,
        warnings,
        recovery: None,
        interrupted_backups: &[],
    };
    emit_json(&payload);
}

pub fn print_clear_cache(cleared: bool) {
    let payload = JsonClearCacheReport {
        schema_version: SCHEMA_VERSION,
        mode: "clear-cache",
        status: "ok",
        cleared,
    };
    emit_json(&payload);
}

pub fn print_cancelled(
    mode: &str,
    selection: SelectionKind,
    diff_base: Option<&str>,
    warnings: &[String],
) {
    if mode == "run" {
        let payload = JsonRunReport {
            schema_version: SCHEMA_VERSION,
            mode: "run",
            status: "cancelled",
            duration_ms: 0,
            selection: selection.as_str(),
            diff_base: diff_base.map(str::to_owned),
            modified_files: Vec::new(),
            warnings: warnings.to_vec(),
            tasks: Vec::new(),
            recovery: None,
            interrupted_backups: Vec::new(),
            error: None,
        };
        emit_json(&payload);
    } else {
        let payload = JsonCancelledReport {
            schema_version: SCHEMA_VERSION,
            mode,
            status: "cancelled",
            warnings,
        };
        emit_json(&payload);
    }
}

pub fn print_init<T: Serialize>(
    dry_run: bool,
    path: &str,
    source: &str,
    config: &T,
    warnings: &[String],
) {
    let payload = JsonInitReport {
        schema_version: SCHEMA_VERSION,
        mode: "init",
        status: "ok",
        dry_run,
        path,
        source,
        config,
        warnings,
    };
    emit_json(&payload);
}

fn emit_json<T: Serialize>(value: &T) {
    if let Ok(rendered) = serde_json::to_string_pretty(value) {
        say_out!("{rendered}");
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn access_str(access: Access) -> &'static str {
    match access {
        Access::Writes => "fix",
        Access::Reads => "check",
        _ => "unknown",
    }
}

fn status_str(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Success => "success",
        RunStatus::NoStagedFiles => "no_staged_files",
        RunStatus::NoMatchingTasks => "no_matching_tasks",
        RunStatus::TaskFailed => "task_failed",
        RunStatus::FailedOnChanges => "failed_on_changes",
        RunStatus::EmptyCommit => "empty_commit",
        RunStatus::MergeConflict => "merge_conflict",
        RunStatus::Cancelled => "cancelled",
        _ => "unknown",
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonRunReport {
    schema_version: u32,
    mode: &'static str,
    status: &'static str,
    duration_ms: u64,
    selection: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff_base: Option<String>,
    modified_files: Vec<String>,
    warnings: Vec<String>,
    tasks: Vec<JsonTaskResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery: Option<JsonRecovery>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    interrupted_backups: Vec<JsonInterruptedBackup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonTaskResult {
    task_index: usize,
    label: String,
    access: &'static str,
    files: Vec<String>,
    success: bool,
    cancelled: bool,
    cached: bool,
    duration_ms: u64,
    spawn_error: Option<String>,
    commands: Vec<JsonCommandOutput>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonCommandOutput {
    command: String,
    exit_code: Option<i32>,
    duration_ms: u64,
    truncated: bool,
    stdout: String,
    stderr: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonRecovery {
    conflicted_files: Vec<String>,
    patch_path: Option<String>,
    restored: bool,
    backup_ref: Option<String>,
    backup_dir: Option<String>,
}

impl From<&RecoveryInfo> for JsonRecovery {
    fn from(recovery: &RecoveryInfo) -> Self {
        Self {
            conflicted_files: recovery.conflicted_files.clone(),
            patch_path: recovery
                .patch_path
                .as_ref()
                .map(|path| path.display().to_string()),
            restored: recovery.restored,
            backup_ref: recovery
                .backup
                .as_ref()
                .and_then(|b| b.backup_ref.as_ref().map(|r| r.name.clone())),
            backup_dir: recovery
                .backup
                .as_ref()
                .map(|b| b.dir.display().to_string()),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonInterruptedBackup {
    run_dir: String,
    backup_ref: Option<String>,
    files: Vec<String>,
    untracked_files: Vec<String>,
}

impl From<&InterruptedBackup> for JsonInterruptedBackup {
    fn from(backup: &InterruptedBackup) -> Self {
        Self {
            run_dir: backup.run_dir.display().to_string(),
            backup_ref: backup.backup_ref.as_ref().map(|r| r.name.clone()),
            files: backup.files.clone(),
            untracked_files: backup.untracked_files.clone(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonPlanReport {
    schema_version: u32,
    mode: &'static str,
    status: &'static str,
    selection: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff_base: Option<String>,
    repo_root: String,
    files: Vec<String>,
    impure_config: bool,
    impure_configs: Vec<String>,
    cache_unavailable: Option<String>,
    warnings: Vec<String>,
    tasks: Vec<JsonPlannedTask>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonPlannedTask {
    task_index: usize,
    label: String,
    access: &'static str,
    files: Vec<String>,
    commands: Vec<Vec<String>>,
    waits_for: Vec<usize>,
    cache_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_unusable_reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonErrorReport<'a> {
    schema_version: u32,
    mode: &'a str,
    status: &'static str,
    error: &'a str,
    warnings: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery: Option<&'a JsonRecovery>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    interrupted_backups: &'a [JsonInterruptedBackup],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonClearCacheReport {
    schema_version: u32,
    mode: &'static str,
    status: &'static str,
    cleared: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonCancelledReport<'a> {
    schema_version: u32,
    mode: &'a str,
    status: &'static str,
    warnings: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonInitReport<'a, T: Serialize> {
    schema_version: u32,
    mode: &'static str,
    status: &'static str,
    dry_run: bool,
    path: &'a str,
    source: &'a str,
    config: &'a T,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    warnings: &'a [String],
}
