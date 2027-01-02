use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use staged_core::{Access, CacheStatus, Event, EventSink, ResolveError, RollbackReason, RunPlan};

use super::{BufferedOutput, ReporterOptions, SelectionKind, shorten};

static STOP_COMMAND_SEQ: AtomicU64 = AtomicU64::new(1);

/// Emit arbitrary raw text safely inside GitHub Actions `::stop-commands::<tok>` / `::<tok>::`
/// so literal `::endgroup::`, `::error::`, or other workflow commands in child output cannot
/// interfere with our groups or annotations.
pub fn emit_quoted_block(text: &str) {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return;
    }
    let token = unique_stop_token(trimmed);
    say_out!("::stop-commands::{token}");
    say_out!("{trimmed}");
    say_out!("::{token}::");
}

fn unique_stop_token(body: &str) -> String {
    let pid = std::process::id();
    loop {
        let seq = STOP_COMMAND_SEQ.fetch_add(1, Ordering::Relaxed);
        let token = format!("staged-stop-{pid}-{seq}");
        if !body.contains(&token) {
            return token;
        }
    }
}

/// Reporter that emits GitHub Actions workflow commands (`::group::`, `::endgroup::`,
/// `::error`, `::warning`) on stdout so failures render natively in PR Checks.
pub struct GithubReporter {
    pub(super) options: ReporterOptions,
    buffered: Mutex<Vec<BufferedOutput>>,
    cancelled_tasks: Mutex<HashSet<usize>>,
}

impl GithubReporter {
    pub fn new(options: ReporterOptions) -> Self {
        Self {
            options,
            buffered: Mutex::new(Vec::new()),
            cancelled_tasks: Mutex::new(HashSet::new()),
        }
    }

    pub fn flush(&self) {
        let mut buffered = self
            .buffered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cancelled = self
            .cancelled_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        flush_github_buffered(&mut buffered, &cancelled);
    }
}

pub fn emit_warning(message: &str) {
    say_out!(
        "::warning title=staged::{}",
        escape_data(&strip_ansi(message))
    );
}

pub fn emit_error(title: &str, message: &str) {
    say_out!(
        "::error title={}::{}",
        escape_property(&strip_ansi(title)),
        escape_data(&strip_ansi(message))
    );
}

pub fn emit_file_error(file: &str, title: &str, message: &str) {
    say_out!(
        "::error file={},title={}::{}",
        escape_property(file),
        escape_property(&strip_ansi(title)),
        escape_data(&strip_ansi(message))
    );
}

pub fn emit_failed_on_changes(modified_files: &[String], check_mode: bool) {
    let title = if check_mode {
        "staged (--check)"
    } else {
        "staged (--fail-on-changes)"
    };
    let prefix = if check_mode {
        "File needs fixing"
    } else {
        "Task modified file with --fail-on-changes enabled"
    };
    if modified_files.is_empty() {
        emit_error(title, prefix);
        return;
    }
    for file in modified_files {
        emit_file_error(file, title, &format!("{prefix}: {file}"));
    }
}

fn flush_github_buffered(buffered: &mut Vec<BufferedOutput>, cancelled_tasks: &HashSet<usize>) {
    for entry in buffered.drain(..) {
        let failed = entry.exit_code != Some(0);
        let cancelled_sibling =
            entry.exit_code.is_none() && cancelled_tasks.contains(&entry.task_index);
        let ms = entry.duration.as_millis();
        let group_title = if cancelled_sibling {
            format!("✖ `{}` (cancelled, {ms}ms)", entry.command)
        } else if failed {
            if let Some(code) = entry.exit_code {
                format!("✖ `{}` (exit code {code}, {ms}ms)", entry.command)
            } else {
                format!("✖ `{}` (killed, {ms}ms)", entry.command)
            }
        } else {
            format!("✓ `{}` ({ms}ms)", entry.command)
        };
        say_out!("::group::{}", sanitize_single_line(&group_title));
        let mut combined = String::new();
        if !entry.stdout.is_empty() {
            combined.push_str(String::from_utf8_lossy(&entry.stdout).trim_end());
        }
        if !entry.stderr.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(String::from_utf8_lossy(&entry.stderr).trim_end());
        }
        emit_quoted_block(&combined);
        say_out!("::endgroup::");

        if failed && !cancelled_sibling {
            let summary = summarize_failure(&entry);
            emit_error(&format!("staged: {}", entry.command), &summary);
        }
    }
}

fn summarize_failure(entry: &BufferedOutput) -> String {
    let raw = if entry.stderr.is_empty() {
        String::from_utf8_lossy(&entry.stdout)
    } else {
        String::from_utf8_lossy(&entry.stderr)
    };
    let cleaned = strip_ansi(&raw);
    let snippet: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(5)
        .collect();
    if snippet.is_empty() {
        if let Some(code) = entry.exit_code {
            format!("Command `{}` failed with exit code {code}.", entry.command)
        } else {
            format!("Command `{}` was killed.", entry.command)
        }
    } else {
        let joined = snippet.join("\n");
        truncate_chars(&joined, 500)
    }
}

impl EventSink for GithubReporter {
    fn on_event(&self, event: Event<'_>) {
        let show_info = !self.options.quiet || self.options.debug;
        let verbose = self.options.verbose;
        let debug = self.options.debug;

        match event {
            Event::NoStagedFiles => {
                if show_info {
                    let kind = self.options.selection.adjective();
                    say_out!("staged: no {kind} files found.");
                }
            }
            Event::NoMatchingTasks => {
                if show_info {
                    let kind = self.options.selection.adjective();
                    say_out!("staged: no {kind} files match any configured task.");
                }
            }
            Event::InterruptedRunRestored { files, .. } => {
                emit_warning(&format!(
                    "An earlier run did not finish. Restored the unstaged changes it had hidden: {}",
                    shorten(files)
                ));
            }
            Event::InterruptedRunFound { backup, .. } => {
                let mut msg = format!(
                    "An earlier run did not finish. Its backup is preserved in {}.",
                    backup.run_dir.display()
                );
                if !backup.files.is_empty() {
                    let _ = write!(msg, "\nChanged files: {}", shorten(&backup.files));
                }
                if let Some(diff_cmd) = backup.diff_command() {
                    let _ = write!(msg, "\nSee the changes: {diff_cmd}");
                }
                if !backup.untracked_files.is_empty()
                    && let Some(vault_dir) = &backup.vault_dir
                {
                    let _ = write!(
                        msg,
                        "\nUntracked files: {} (saved in {})",
                        shorten(&backup.untracked_files),
                        vault_dir.display()
                    );
                }
                if let Some(delete_cmd) = backup.delete_ref_command() {
                    let _ = write!(msg, "\nDelete the backup: {delete_cmd}");
                }
                emit_warning(&msg);
            }
            Event::CacheUnavailable { reason, .. } => {
                if show_info {
                    emit_warning(&format!("`--cache` is off for this run because {reason}."));
                }
            }
            Event::InputsUnusable { label, reason, .. } => {
                if show_info {
                    emit_warning(&format!("{label} is never skipped: in `inputs`, {reason}."));
                }
            }
            Event::TaskCached {
                label, file_count, ..
            } => {
                if show_info {
                    say_out!(
                        "✓ {} ({file_count} file(s), already passed)",
                        sanitize_single_line(label)
                    );
                }
            }
            Event::CommandFinished {
                task_index,
                command,
                exit_code,
                stdout,
                stderr,
                duration,
                ..
            } => {
                let failed = exit_code != Some(0);
                if failed || verbose || debug {
                    self.buffered
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(BufferedOutput {
                            task_index,
                            command: command.to_owned(),
                            exit_code,
                            duration,
                            stdout: stdout.to_vec(),
                            stderr: stderr.to_vec(),
                        });
                }
            }
            Event::CommandSpawnFailed { command, error, .. } => {
                emit_error(
                    &format!("staged: {command}"),
                    &format!("`{command}` failed to start: {error}"),
                );
            }
            Event::TaskFinished {
                task_index,
                label,
                success,
                cancelled,
                duration,
                ..
            } => {
                if cancelled {
                    self.cancelled_tasks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(task_index);
                }
                if show_info {
                    let ms = duration.as_millis();
                    let label = sanitize_single_line(label);
                    if success {
                        say_out!("✓ {label} ({ms}ms)");
                    } else if cancelled {
                        say_out!("✖ {label} cancelled ({ms}ms)");
                    } else {
                        say_out!("✖ {label} failed ({ms}ms)");
                    }
                }
            }
            Event::ResolverFailed { error, .. } => {
                let msg = match error {
                    ResolveError::Custom(message) => message.clone(),
                    other => other.to_string(),
                };
                emit_error("staged", &msg);
            }
            Event::MergeConflict { recovery, .. } => {
                let mut msg = format!(
                    "Merge conflict restoring unstaged changes for: {}",
                    recovery.conflicted_files.join(", ")
                );
                if let Some(ref patch) = recovery.patch_path {
                    let _ = write!(msg, "\nRecovery patch: {}", patch.display());
                }
                if let Some(ref backup) = recovery.backup {
                    if let Some(ref backup_ref) = backup.backup_ref {
                        let _ = write!(msg, "\nBackup ref: {}", backup_ref.name);
                    }
                    if let Some(apply_cmd) = recovery.stash_apply_command() {
                        let _ = write!(msg, "\nRestore command: {apply_cmd}");
                    }
                    if let Some(delete_cmd) = recovery.delete_ref_command() {
                        let _ = write!(msg, "\nDelete backup ref: {delete_cmd}");
                    }
                    let _ = write!(msg, "\nBackup dir: {}", backup.dir.display());
                }
                emit_error("staged", &msg);
            }
            Event::RollbackStarted { reason, .. } => {
                if show_info {
                    let why = match reason {
                        RollbackReason::TaskFailed => "task failure",
                        RollbackReason::FailedOnChanges => "--fail-on-changes",
                        RollbackReason::MergeConflict => "merge conflict",
                        RollbackReason::Cancelled => "interrupted",
                        RollbackReason::ResolveFailed => "resolver failure",
                        _ => "error",
                    };
                    say_out!("↩ Rolling back working tree and index ({why})...");
                }
            }
            Event::RollbackFinished {
                preserved_recovery, ..
            } => {
                if show_info {
                    if preserved_recovery {
                        say_out!(
                            "↩ Restored original repository state (recovery patch preserved)."
                        );
                    } else {
                        say_out!("↩ Restored original repository state.");
                    }
                }
            }
            Event::Completed { .. } => {
                self.flush();
            }
            _ => {}
        }
    }
}

pub fn print_plan(
    plan: &RunPlan,
    selection: SelectionKind,
    impure_configs: &[String],
    verbose: bool,
) {
    let kind = selection.adjective();
    if plan.staged_files.is_empty() {
        say_out!("staged: no {kind} files found.");
        return;
    }
    if plan.impure_config {
        let msg = if impure_configs.is_empty() {
            format!(
                "Dry run skipped execution of dynamic JS/TS config functions ({} {kind} file(s)).",
                plan.staged_files.len()
            )
        } else {
            format!(
                "Dry run skipped execution of dynamic JS/TS config functions ({}; {} {kind} file(s)).",
                shorten(impure_configs),
                plan.staged_files.len()
            )
        };
        emit_warning(&msg);
        return;
    }
    if plan.tasks.is_empty() {
        say_out!(
            "staged: no {kind} files match any configured task ({} {kind} file(s)).",
            plan.staged_files.len()
        );
        return;
    }
    if let Some(ref reason) = plan.cache_unavailable {
        emit_warning(&format!("`--cache` is off for this run because {reason}."));
    }
    say_out!(
        "::group::staged: dry run ({} {kind} file(s), {} task(s))",
        plan.staged_files.len(),
        plan.tasks.len()
    );
    let mut body = String::new();
    for task in &plan.tasks {
        let access = match task.access {
            Access::Writes => "fix",
            Access::Reads => "check",
            _ => "unknown",
        };
        let badge = match &task.cache_status {
            CacheStatus::Hit => " [cached]".to_owned(),
            CacheStatus::Recheck => " [cached unless inputs change]".to_owned(),
            CacheStatus::PendingHide => " [cache checked after hiding]".to_owned(),
            CacheStatus::Unusable(reason) => {
                format!(" [not cached: {}]", sanitize_single_line(reason))
            }
            _ => String::new(),
        };
        let _ = writeln!(
            body,
            "  {} [{access}, {} file(s)]{badge}",
            sanitize_single_line(&task.label),
            task.files.len()
        );
        if !task.waits_for.is_empty() {
            let deps: Vec<&str> = task
                .waits_for
                .iter()
                .filter_map(|&idx| plan.tasks.get(idx).map(|dep| dep.label.as_str()))
                .collect();
            if !deps.is_empty() {
                let _ = writeln!(
                    body,
                    "    waits for: {}",
                    sanitize_single_line(&deps.join(", "))
                );
            }
        }
        let files_display = if verbose {
            task.files.join(", ")
        } else {
            shorten(&task.files)
        };
        let _ = writeln!(body, "    files: {}", sanitize_single_line(&files_display));
        for step in &task.commands {
            if step.len() == 1 {
                let _ = writeln!(body, "    $ {}", sanitize_single_line(&step[0]));
            } else {
                body.push_str("    parallel:\n");
                for cmd in step {
                    let _ = writeln!(body, "      $ {}", sanitize_single_line(cmd));
                }
            }
        }
    }
    emit_quoted_block(&body);
    say_out!("::endgroup::");
}

/// Escape message data for GitHub Actions workflow commands (`%`, `\r`, `\n`).
pub fn escape_data(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape property values for GitHub Actions workflow commands (`%`, `\r`, `\n`, `:`, `,`).
pub fn escape_property(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            ':' => out.push_str("%3A"),
            ',' => out.push_str("%2C"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn sanitize_single_line(s: &str) -> String {
    let stripped = strip_ansi(s);
    stripped
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Strip ANSI CSI (`\x1b[...`) and OSC (`\x1b]...\x07` / `\x1b]...\x1b\\`) escape sequences so
/// command diagnostics remain clean in GitHub annotations.
pub(super) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => out.push(ch),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_escaping_and_ansi_stripping_follow_workflow_command_rules() {
        assert_eq!(escape_data("100% ok\r\nnext"), "100%25 ok%0D%0Anext");
        assert_eq!(
            escape_property("packages/a,b:c%d\n"),
            "packages/a%2Cb%3Ac%25d%0A"
        );
        assert_eq!(strip_ansi("\x1b[31merror\x1b[0m: bad"), "error: bad");
        assert_eq!(
            strip_ansi("\x1b]8;;https://example.com\x07link\x1b]8;;\x07 \x1b]0;title\x1b\\ok"),
            "link ok"
        );
    }
}
