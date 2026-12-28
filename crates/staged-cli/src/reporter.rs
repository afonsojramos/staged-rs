use std::fmt::{self, Write as _};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use staged_core::{
    Access, CacheStatus, Event, EventSink, RecoveryInfo, ResolveError, RollbackReason, RunPlan,
};

/// Emit a non-fatal CLI warning or notice unless `--quiet` is active.
pub fn warn(quiet: bool, message: impl fmt::Display) {
    if !quiet {
        say!("{message}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKind {
    Staged,
    All,
    Diff,
}

impl SelectionKind {
    fn adjective(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::All => "tracked",
            Self::Diff => "changed",
        }
    }
}

struct BufferedOutput {
    command: String,
    exit_code: Option<i32>,
    duration: Duration,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Default)]
struct ReporterState {
    buffered: Vec<BufferedOutput>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Plain,
    Ansi,
}

impl ColorMode {
    fn enabled(self) -> bool {
        matches!(self, Self::Ansi)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ReporterOptions {
    pub verbose: bool,
    pub quiet: bool,
    pub debug: bool,
    pub color: ColorMode,
}

pub struct TerminalReporter {
    options: ReporterOptions,
    started_at: Instant,
    state: Mutex<ReporterState>,
}

impl TerminalReporter {
    pub fn new(options: ReporterOptions) -> Self {
        Self {
            options,
            started_at: Instant::now(),
            state: Mutex::new(ReporterState::default()),
        }
    }

    fn debug_prefix(&self) -> String {
        if self.options.debug {
            let text = format!(
                "[+{:.1}ms] ",
                self.started_at.elapsed().as_secs_f64() * 1000.0
            );
            style(&text, "2", self.options.color.enabled())
        } else {
            String::new()
        }
    }

    /// Flush any buffered command stdout/stderr blocks collected while tasks ran in parallel.
    pub fn flush(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        flush_buffered(
            &mut state.buffered,
            self.options.quiet && !self.options.debug,
            self.options.color.enabled(),
        );
    }
}

fn style(text: &str, code: &str, colors: bool) -> String {
    if colors {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn flush_buffered(buffered: &mut Vec<BufferedOutput>, quiet: bool, colors: bool) {
    for entry in buffered.drain(..) {
        if !quiet {
            let failed = entry.exit_code != Some(0);
            let ms = entry.duration.as_millis();
            let header = if failed {
                let mark = style("✖", "31", colors);
                if let Some(code) = entry.exit_code {
                    format!("{mark} `{}` (exit code {code}, {ms}ms):", entry.command)
                } else {
                    format!("{mark} `{}` (killed, {ms}ms):", entry.command)
                }
            } else {
                let mark = style("✓", "32", colors);
                format!("{mark} `{}` ({ms}ms):", entry.command)
            };
            say!("");
            say!("{header}");
        }
        if !entry.stdout.is_empty() {
            say!("{}", String::from_utf8_lossy(&entry.stdout).trim_end());
        }
        if !entry.stderr.is_empty() {
            say!("{}", String::from_utf8_lossy(&entry.stderr).trim_end());
        }
    }
}

impl EventSink for TerminalReporter {
    fn on_event(&self, event: Event<'_>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pfx = self.debug_prefix();
        let show_info = !self.options.quiet || self.options.debug;
        let c = self.options.color.enabled();
        let verbose = self.options.verbose;
        let debug = self.options.debug;
        let quiet = self.options.quiet;

        match event {
            Event::RepoInspected {
                staged_count,
                partial_count,
            } => {
                if show_info && (verbose || debug) {
                    say!(
                        "{pfx}staged: found {staged_count} staged file(s) ({partial_count} partially staged)"
                    );
                }
            }
            Event::NoStagedFiles => {
                if show_info {
                    say!("{pfx}staged: no staged files found.");
                }
            }
            Event::NoMatchingTasks => {
                if show_info {
                    say!("{pfx}staged: no staged files match any configured task.");
                }
            }
            Event::InterruptedRunRestored { files } => {
                let mark = style("↩", "33", c);
                say!(
                    "{pfx}{mark} An earlier run did not finish. Restored the unstaged changes it had hidden: {}",
                    shorten(files)
                );
            }
            Event::InterruptedRunFound { backup } => {
                let mark = style("⚠", "33", c);
                if backup.files.is_empty() && backup.untracked_files.is_empty() {
                    say!(
                        "{pfx}{mark} An earlier run did not finish. Its backup may have changes that your files lack."
                    );
                } else {
                    say!(
                        "{pfx}{mark} An earlier run did not finish. Its backup has changes that differ from your files."
                    );
                }
                if !backup.files.is_empty() {
                    say!("  Changed files:     {}", shorten(&backup.files));
                }
                if let Some(diff_cmd) = backup.diff_command() {
                    say!("  See the changes:   {diff_cmd}");
                }
                if !backup.untracked_files.is_empty()
                    && let Some(vault_dir) = &backup.vault_dir
                {
                    if let Some(manifest_name) = backup
                        .vault_manifest
                        .as_deref()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                    {
                        say!(
                            "  Untracked files:   {}\n  Their content:     {} (names in {manifest_name})",
                            shorten(&backup.untracked_files),
                            vault_dir.display()
                        );
                    } else {
                        say!(
                            "  Untracked files:   {}\n  Their content:     {}",
                            shorten(&backup.untracked_files),
                            vault_dir.display()
                        );
                    }
                }
                if let Some(delete_cmd) = backup.delete_ref_command() {
                    say!("  Delete the backup: {delete_cmd}");
                } else {
                    say!(
                        "  To delete the backup, delete this directory: {}",
                        backup.run_dir.display()
                    );
                }
            }
            Event::CacheUnavailable { reason } => {
                if show_info {
                    let mark = style("⚠", "33", c);
                    say!("{pfx}{mark} `--cache` is off for this run because {reason}.");
                }
            }
            Event::InputsUnusable { label, reason, .. } => {
                if show_info {
                    let mark = style("⚠", "33", c);
                    say!("{pfx}{mark} {label} is never skipped: in `inputs`, {reason}.");
                }
            }
            Event::TaskCached {
                label, file_count, ..
            } => {
                if show_info {
                    let mark = style("✓", "32", c);
                    let note = style(&format!("({file_count} file(s), already passed)"), "2", c);
                    say!("{pfx}{mark} {label} {note}");
                }
            }
            Event::BackupCreated { backup_ref } => {
                if show_info && (verbose || debug) {
                    say!("{pfx}staged: backup pinned at {backup_ref}");
                }
            }
            Event::UnstagedHidden { file_count } => {
                if show_info && (debug || (verbose && file_count > 0)) {
                    say!("{pfx}staged: hid unstaged changes for {file_count} file(s)");
                }
            }
            Event::TaskQueued {
                task_index,
                label,
                file_count,
            } => {
                if debug {
                    say!("{pfx}staged: queued task #{task_index} `{label}` ({file_count} file(s))");
                }
            }
            Event::TaskStarted {
                label, file_count, ..
            } => {
                if show_info {
                    let mark = style("▶", "36", c);
                    let files = style(&format!("({file_count} file(s))"), "2", c);
                    say!("{pfx}{mark} {label} {files}");
                }
            }
            Event::CommandStarted {
                command,
                chunk_index,
                chunk_total,
                ..
            } => {
                if show_info && (verbose || debug) {
                    if chunk_total > 1 {
                        say!(
                            "{pfx}  $ {command} [chunk {}/{chunk_total}]",
                            chunk_index + 1
                        );
                    } else {
                        say!("{pfx}  $ {command}");
                    }
                }
            }
            Event::CommandFinished {
                command,
                exit_code,
                stdout,
                stderr,
                duration,
                ..
            } => {
                let failed = exit_code != Some(0);
                // Like lint-staged, `--quiet` suppresses runner chrome, never task failure output
                // or explicit `--verbose` task output.
                if failed || verbose || debug {
                    let ms = duration.as_millis();
                    if failed {
                        if show_info {
                            let mark = style("✖", "31", c);
                            // Without a code, a signal ended it, for example because another task
                            // failed.
                            if let Some(code) = exit_code {
                                say!("{pfx}  {mark} `{command}` failed (exit code {code}, {ms}ms)");
                            } else {
                                say!("{pfx}  {mark} `{command}` was killed ({ms}ms)");
                            }
                        }
                    } else if show_info {
                        let mark = style("✓", "32", c);
                        say!("{pfx}  {mark} `{command}` ({ms}ms)");
                    }
                    if !stdout.is_empty() || !stderr.is_empty() {
                        if debug {
                            if !stdout.is_empty() {
                                say!("{}", String::from_utf8_lossy(stdout).trim_end());
                            }
                            if !stderr.is_empty() {
                                say!("{}", String::from_utf8_lossy(stderr).trim_end());
                            }
                        } else {
                            // Buffer command bodies while parallel tasks run so output blocks do
                            // not interleave with progress lines; flushed cleanly on completion.
                            state.buffered.push(BufferedOutput {
                                command: command.to_owned(),
                                exit_code,
                                duration,
                                stdout: stdout.to_vec(),
                                stderr: stderr.to_vec(),
                            });
                        }
                    }
                }
            }
            Event::CommandSpawnFailed { command, error, .. } => {
                let mark = style("✖", "31", c);
                say!("{pfx}  {mark} `{command}` failed to start: {error}");
            }
            Event::CommandSkipped { command, .. } => {
                if show_info {
                    let line = style(&format!("  ↓ {command}"), "2", c);
                    say!("{pfx}{line}");
                }
            }
            Event::TaskFinished {
                label,
                success,
                duration,
                ..
            } => {
                if show_info {
                    let ms = duration.as_millis();
                    if success {
                        let mark = style("✓", "32", c);
                        let time = style(&format!("({ms}ms)"), "2", c);
                        say!("{pfx}{mark} {label} {time}");
                    } else {
                        let mark = style("✖", "31", c);
                        let time = style(&format!("({ms}ms)"), "2", c);
                        say!("{pfx}{mark} {label} failed {time}");
                    }
                }
            }
            Event::ResolverFailed { error } => {
                let mark = style("✖", "31", c);
                match error {
                    ResolveError::Custom(message) => say!("{pfx}{mark} {message}"),
                    error => say!("{pfx}{mark} {error}"),
                }
            }
            Event::ApplyingChanges { targeted_count } => {
                if show_info && (verbose || debug) {
                    say!("{pfx}staged: applying modifications across {targeted_count} file(s)");
                }
            }
            Event::MergeConflict { recovery } => {
                let mark = style("✖", "31", c);
                say!(
                    "{pfx}{mark} Merge conflict restoring unstaged changes for: {}",
                    recovery.conflicted_files.join(", ")
                );
                print_recovery(recovery);
            }
            Event::RollbackStarted { reason } => {
                if show_info {
                    let mark = style("↩", "33", c);
                    let why = match reason {
                        RollbackReason::TaskFailed => "task failure",
                        RollbackReason::FailedOnChanges => "--fail-on-changes",
                        RollbackReason::MergeConflict => "merge conflict",
                        RollbackReason::Cancelled => "interrupted",
                        RollbackReason::ResolveFailed => "resolver failure",
                        _ => "error",
                    };
                    say!("{pfx}{mark} Rolling back working tree and index ({why})...");
                }
            }
            Event::RollbackFinished { preserved_recovery } => {
                if show_info {
                    let mark = style("↩", "33", c);
                    if preserved_recovery {
                        say!(
                            "{pfx}{mark} Restored original repository state (recovery patch preserved)."
                        );
                    } else {
                        say!("{pfx}{mark} Restored original repository state.");
                    }
                }
            }
            Event::Completed { status, duration } => {
                flush_buffered(&mut state.buffered, quiet && !debug, c);
                if show_info && (verbose || debug) {
                    say!(
                        "{pfx}staged: completed with {status:?} in {}ms",
                        duration.as_millis()
                    );
                }
            }
            _ => {}
        }
    }
}

/// Render a non-destructive `--dry-run` / `--explain` execution plan.
pub fn print_plan(
    plan: &RunPlan,
    selection: SelectionKind,
    impure_configs: &[String],
    verbose: bool,
    colors: bool,
) {
    let kind = selection.adjective();
    if plan.staged_files.is_empty() {
        say!("staged: no {kind} files found.");
        return;
    }
    if plan.impure_config {
        let mark = style("⚠", "33", colors);
        if impure_configs.is_empty() {
            say!(
                "{mark} Dry run skipped execution of dynamic JS/TS config functions ({} {kind} file(s)).",
                plan.staged_files.len()
            );
        } else {
            say!(
                "{mark} Dry run skipped execution of dynamic JS/TS config functions ({}; {} {kind} file(s)).",
                shorten(impure_configs),
                plan.staged_files.len()
            );
        }
        return;
    }
    if plan.tasks.is_empty() {
        say!(
            "staged: no {kind} files match any configured task ({} {kind} file(s)).",
            plan.staged_files.len()
        );
        return;
    }
    if let Some(ref reason) = plan.cache_unavailable {
        let mark = style("⚠", "33", colors);
        say!("{mark} `--cache` is off for this run because {reason}.");
    }
    say!(
        "staged: dry run ({} {kind} file(s), {} task(s)):",
        plan.staged_files.len(),
        plan.tasks.len()
    );
    for task in &plan.tasks {
        let access = match task.access {
            Access::Writes => "fix",
            Access::Reads => "check",
            Access::Unknown | _ => "unknown",
        };
        let badge = match &task.cache_status {
            CacheStatus::Hit => style(" [cached]", "32", colors),
            CacheStatus::Recheck => style(" [cached unless inputs change]", "33", colors),
            CacheStatus::PendingHide => style(" [cache checked after hiding]", "2", colors),
            CacheStatus::Unusable(reason) => {
                style(&format!(" [not cached: {reason}]"), "33", colors)
            }
            CacheStatus::Miss | _ => String::new(),
        };
        let label = style(&task.label, "1", colors);
        let meta = style(
            &format!("[{access}, {} file(s)]", task.files.len()),
            "2",
            colors,
        );
        say!("  {label} {meta}{badge}");
        if !task.waits_for.is_empty() {
            let deps: Vec<&str> = task
                .waits_for
                .iter()
                .filter_map(|&idx| plan.tasks.get(idx).map(|dep| dep.label.as_str()))
                .collect();
            if !deps.is_empty() {
                say!("    waits for: {}", deps.join(", "));
            }
        }
        let files_display = if verbose {
            task.files.join(", ")
        } else {
            shorten(&task.files)
        };
        say!("    files: {files_display}");
        for step in &task.commands {
            if step.len() == 1 {
                say!("    $ {}", step[0]);
            } else {
                say!("    parallel:");
                for cmd in step {
                    say!("      $ {cmd}");
                }
            }
        }
    }
}

/// Tell the user where unstaged edits that the run could not put back are kept.
fn print_recovery(recovery: &RecoveryInfo) {
    if let Some(ref patch) = recovery.patch_path {
        say!("  Saved the conflicting unstaged changes as a patch:");
        say!("    {}", patch.display());
    }
    if let Some(ref backup) = recovery.backup {
        if !recovery.restored {
            say!(
                "  Unstaged changes to {} were not restored.",
                recovery.conflicted_files.join(", ")
            );
        }
        if let Some(ref backup_ref) = backup.backup_ref {
            say!(
                "  The original index and working tree are backed up in {}.",
                backup_ref.name
            );
            if let Some(apply_cmd) = recovery.stash_apply_command() {
                say!("  To restore them, create a worktree at HEAD and run there: {apply_cmd}");
            }
            if let Some(delete_cmd) = recovery.delete_ref_command() {
                say!("  After recovering, delete the backup with: {delete_cmd}");
            }
            // Printed as data on its own line, never inside a shell command: the path may
            // contain spaces or shell metacharacters.
            say!("  and delete this directory:");
            say!("    {}", backup.dir.display());
        } else {
            say!("  After recovering, delete this directory:");
            say!("    {}", backup.dir.display());
        }
    }
}

/// The first names of a list that can have thousands.
fn shorten(files: &[String]) -> String {
    const SHOWN: usize = 10;
    let mut list = files[..files.len().min(SHOWN)].join(", ");
    if files.len() > SHOWN {
        let _ = write!(list, ", and {} more", files.len() - SHOWN);
    }
    list
}
