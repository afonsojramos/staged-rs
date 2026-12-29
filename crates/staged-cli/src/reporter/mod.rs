pub mod github;
pub mod json;

use std::fmt::{self, Write as _};
use std::io::{IsTerminal, Write as _};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use staged_core::{
    Access, CacheStatus, Event, EventSink, RecoveryInfo, ResolveError, RollbackReason, RunOutcome,
    RunPlan, RunStatus,
};

/// Output format selected by `--format`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable terminal output on stderr (default).
    #[default]
    Text,
    /// Structured JSON report on stdout.
    Json,
    /// GitHub Actions log groups and workflow annotations on stdout.
    Github,
}

/// Format-aware sink for non-fatal CLI and config warnings.
pub struct WarningSink {
    format: OutputFormat,
    quiet: bool,
    collected: Mutex<Vec<String>>,
}

impl Default for WarningSink {
    fn default() -> Self {
        Self::new(OutputFormat::Text, false)
    }
}

impl WarningSink {
    pub fn new(format: OutputFormat, quiet: bool) -> Self {
        Self {
            format,
            quiet,
            collected: Mutex::new(Vec::new()),
        }
    }

    pub fn emit(&self, message: impl fmt::Display) {
        match self.format {
            OutputFormat::Text => {
                if !self.quiet {
                    say!("{message}");
                }
            }
            OutputFormat::Github => {
                if !self.quiet {
                    github::emit_warning(&message.to_string());
                }
            }
            OutputFormat::Json => {
                self.collected
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(message.to_string());
            }
        }
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.collected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKind {
    Staged,
    All,
    Diff,
}

impl SelectionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::All => "all",
            Self::Diff => "diff",
        }
    }

    pub fn adjective(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::All => "tracked",
            Self::Diff => "changed",
        }
    }
}

pub(super) struct BufferedOutput {
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration: Duration,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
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
    pub(super) fn enabled(self) -> bool {
        matches!(self, Self::Ansi)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ReporterOptions {
    pub format: OutputFormat,
    pub verbose: bool,
    pub quiet: bool,
    pub debug: bool,
    pub color: ColorMode,
}

/// Unified reporter dispatching events and summaries to `text`, `json`, or `github`.
pub enum Reporter {
    Text(TerminalReporter),
    Json(json::JsonReporter),
    Github(github::GithubReporter),
}

impl Reporter {
    pub fn new(options: ReporterOptions, warnings: Arc<WarningSink>) -> Self {
        match options.format {
            OutputFormat::Text => Self::Text(TerminalReporter::new(options)),
            OutputFormat::Json => Self::Json(json::JsonReporter::new(warnings)),
            OutputFormat::Github => Self::Github(github::GithubReporter::new(options)),
        }
    }

    pub fn flush(&self) {
        match self {
            Self::Text(reporter) => reporter.flush(),
            Self::Json(_) => {}
            Self::Github(reporter) => reporter.flush(),
        }
    }

    pub fn finish_run(
        &self,
        outcome: &RunOutcome,
        selection: SelectionKind,
        diff_base: Option<&str>,
        check_mode: bool,
    ) {
        match self {
            Self::Text(_) => match outcome.status {
                RunStatus::FailedOnChanges => {
                    let reason = if check_mode {
                        "these files need fixing"
                    } else {
                        "tasks modified files with --fail-on-changes enabled"
                    };
                    say!("staged: {reason}: {}", outcome.modified_files.join(", "));
                }
                RunStatus::EmptyCommit => {
                    say!("staged: prevented an empty git commit (pass --allow-empty to permit).");
                }
                _ => {}
            },
            Self::Github(_) => match outcome.status {
                RunStatus::FailedOnChanges => {
                    github::emit_failed_on_changes(&outcome.modified_files, check_mode);
                }
                RunStatus::EmptyCommit => {
                    github::emit_error(
                        "staged",
                        "prevented an empty git commit (pass --allow-empty to permit).",
                    );
                }
                _ => {}
            },
            Self::Json(reporter) => {
                reporter.print_run(outcome, selection, diff_base);
            }
        }
    }

    pub fn emit_plan(
        &self,
        plan: &RunPlan,
        selection: SelectionKind,
        diff_base: Option<&str>,
        impure_configs: &[String],
    ) {
        match self {
            Self::Text(reporter) => {
                if !reporter.options.quiet {
                    print_plan(
                        plan,
                        selection,
                        impure_configs,
                        reporter.options.verbose,
                        reporter.options.color.enabled(),
                    );
                }
            }
            Self::Github(reporter) => {
                if !reporter.options.quiet {
                    github::print_plan(plan, selection, impure_configs, reporter.options.verbose);
                }
            }
            Self::Json(reporter) => {
                reporter.print_plan(plan, selection, diff_base, impure_configs);
            }
        }
    }
}

impl EventSink for Reporter {
    fn on_event(&self, event: Event<'_>) {
        match self {
            Self::Text(reporter) => reporter.on_event(event),
            Self::Json(reporter) => reporter.on_event(event),
            Self::Github(reporter) => reporter.on_event(event),
        }
    }
}

pub fn emit_error(format: OutputFormat, mode: &str, message: &str, warnings: &WarningSink) {
    match format {
        OutputFormat::Text => say!("staged: {message}"),
        OutputFormat::Github => github::emit_error("staged", message),
        OutputFormat::Json => json::print_error(mode, message, &warnings.snapshot()),
    }
}

pub fn emit_clear_cache(format: OutputFormat, cleared: bool, quiet: bool) {
    match format {
        OutputFormat::Text => {
            if !quiet {
                if cleared {
                    say!("staged: cleared worktree cache.");
                } else {
                    say!("staged: no cache file to clear.");
                }
            }
        }
        OutputFormat::Github => {
            if !quiet {
                if cleared {
                    say_out!("staged: cleared worktree cache.");
                } else {
                    say_out!("staged: no cache file to clear.");
                }
            }
        }
        OutputFormat::Json => json::print_clear_cache(cleared),
    }
}

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_INITIAL_DELAY: Duration = Duration::from_millis(150);
const SPINNER_TICK_INTERVAL: Duration = Duration::from_millis(120);
const SPINNER_MAX_COLS: usize = 78;

#[derive(Default)]
struct ProgressState {
    active: Vec<(usize, String)>,
    done: usize,
    started_at: Option<Instant>,
    line_visible: bool,
    stopped: bool,
    frame: usize,
}

/// Interactive TTY single-line spinner rendered on stderr while tasks are executing.
///
/// Lock ordering invariant: `TerminalReporter::state` is always acquired before
/// `LiveProgress::state`, which is always acquired before `std::io::stderr().lock()`.
struct LiveProgress {
    color: bool,
    state: Mutex<ProgressState>,
    wake: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl LiveProgress {
    fn new(color: bool) -> Arc<Self> {
        Arc::new(Self {
            color,
            state: Mutex::new(ProgressState::default()),
            wake: Condvar::new(),
            thread: Mutex::new(None),
        })
    }

    fn task_started(self: &Arc<Self>, task_index: usize, label: &str) {
        let should_spawn = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.stopped {
                return;
            }
            if !state.active.iter().any(|(idx, _)| *idx == task_index) {
                state.active.push((task_index, label.to_owned()));
            }
            state.started_at.get_or_insert_with(Instant::now);
            true
        };
        if should_spawn {
            let mut slot = self
                .thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_none() {
                let progress = Arc::clone(self);
                if let Ok(handle) = thread::Builder::new()
                    .name("staged-spinner".to_owned())
                    .spawn(move || progress.run_ticker())
                {
                    *slot = Some(handle);
                }
            }
        }
    }

    fn task_finished(&self, task_index: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = state.active.iter().position(|(idx, _)| *idx == task_index) {
            state.active.remove(pos);
            state.done += 1;
        }
        if state.active.is_empty() && state.line_visible {
            clear_stderr_line();
            state.line_visible = false;
        }
    }

    fn with_cleared_line<R>(&self, f: impl FnOnce() -> R) -> R {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.line_visible {
            clear_stderr_line();
            state.line_visible = false;
        }
        f()
    }

    fn stop(&self) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.stopped = true;
            if state.line_visible {
                clear_stderr_line();
                state.line_visible = false;
            }
            self.wake.notify_all();
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn run_ticker(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (guard, _) = self
            .wake
            .wait_timeout_while(state, SPINNER_INITIAL_DELAY, |s| !s.stopped)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state = guard;

        while !state.stopped {
            if !state.active.is_empty() {
                let elapsed = state
                    .started_at
                    .map_or(Duration::ZERO, |started| started.elapsed());
                let line = format_spinner_line(
                    state.frame,
                    &state.active,
                    state.done,
                    elapsed,
                    self.color,
                );
                {
                    let mut err = std::io::stderr().lock();
                    let _ = write!(err, "\r\x1b[2K{line}");
                    let _ = err.flush();
                }
                state.line_visible = true;
                state.frame = state.frame.wrapping_add(1);
            }
            let (guard, _) = self
                .wake
                .wait_timeout_while(state, SPINNER_TICK_INTERVAL, |s| !s.stopped)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = guard;
        }
        if state.line_visible {
            clear_stderr_line();
            state.line_visible = false;
        }
    }
}

fn clear_stderr_line() {
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "\r\x1b[2K");
    let _ = err.flush();
}

fn format_spinner_line(
    frame: usize,
    active: &[(usize, String)],
    done: usize,
    elapsed: Duration,
    color: bool,
) -> String {
    let glyph = SPINNER_FRAMES[frame % SPINNER_FRAMES.len()];
    let suffix = if done > 0 {
        format!(" ({done} done, {:.1}s)", elapsed.as_secs_f64())
    } else {
        format!(" ({:.1}s)", elapsed.as_secs_f64())
    };
    let names = match active {
        [] => "tasks".to_owned(),
        [(_, a)] => a.clone(),
        [(_, a), (_, b)] => format!("{a}, {b}"),
        [(_, a), (_, b), rest @ ..] => format!("{a}, {b} +{} more", rest.len()),
    };
    let prefix = "Running ";
    // Reserve 2 columns for `<glyph> ` plus prefix and suffix so the rendered line never wraps on
    // a standard 80-column terminal.
    let reserved = 2 + prefix.chars().count() + suffix.chars().count();
    let max_names = SPINNER_MAX_COLS.saturating_sub(reserved).max(8);
    let clamped_names = clamp_chars(&names, max_names);

    let glyph = style(glyph, "36", color);
    let suffix = style(&suffix, "2", color);
    format!("{glyph} {prefix}{clamped_names}{suffix}")
}

fn clamp_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn live_progress_enabled(
    options: ReporterOptions,
    stderr_is_tty: bool,
    ci_env: Option<&str>,
    term_env: Option<&str>,
) -> bool {
    if options.format != OutputFormat::Text
        || options.quiet
        || options.debug
        || options.verbose
        || !stderr_is_tty
    {
        return false;
    }
    let in_ci = ci_env.is_some_and(|v| {
        let trimmed = v.trim();
        !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
    });
    let dumb_term = term_env.is_some_and(|t| t == "dumb");
    !in_ci && !dumb_term
}

pub struct TerminalReporter {
    options: ReporterOptions,
    started_at: Instant,
    state: Mutex<ReporterState>,
    progress: Option<Arc<LiveProgress>>,
}

impl Drop for TerminalReporter {
    fn drop(&mut self) {
        if let Some(progress) = &self.progress {
            progress.stop();
        }
    }
}

impl TerminalReporter {
    pub fn new(options: ReporterOptions) -> Self {
        let ci_env = std::env::var("CI").ok();
        let term_env = std::env::var("TERM").ok();
        let progress = live_progress_enabled(
            options,
            std::io::stderr().is_terminal(),
            ci_env.as_deref(),
            term_env.as_deref(),
        )
        .then(|| LiveProgress::new(options.color.enabled()));
        Self {
            options,
            started_at: Instant::now(),
            state: Mutex::new(ReporterState::default()),
            progress,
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

    fn with_output(&self, f: impl FnOnce()) {
        if let Some(progress) = &self.progress {
            progress.with_cleared_line(f);
        } else {
            f();
        }
    }

    /// Flush any buffered command stdout/stderr blocks collected while tasks ran in parallel.
    pub fn flush(&self) {
        if let Some(progress) = &self.progress {
            progress.stop();
        }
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
                    self.with_output(|| {
                        say!(
                            "{pfx}staged: found {staged_count} staged file(s) ({partial_count} partially staged)"
                        );
                    });
                }
            }
            Event::NoStagedFiles => {
                if show_info {
                    self.with_output(|| say!("{pfx}staged: no staged files found."));
                }
            }
            Event::NoMatchingTasks => {
                if show_info {
                    self.with_output(|| {
                        say!("{pfx}staged: no staged files match any configured task.");
                    });
                }
            }
            Event::InterruptedRunRestored { files } => {
                let mark = style("↩", "33", c);
                self.with_output(|| {
                    say!(
                        "{pfx}{mark} An earlier run did not finish. Restored the unstaged changes it had hidden: {}",
                        shorten(files)
                    );
                });
            }
            Event::InterruptedRunFound { backup } => {
                let mark = style("⚠", "33", c);
                self.with_output(|| {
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
                });
            }
            Event::CacheUnavailable { reason } => {
                if show_info {
                    let mark = style("⚠", "33", c);
                    self.with_output(|| {
                        say!("{pfx}{mark} `--cache` is off for this run because {reason}.");
                    });
                }
            }
            Event::InputsUnusable { label, reason, .. } => {
                if show_info {
                    let mark = style("⚠", "33", c);
                    self.with_output(|| {
                        say!("{pfx}{mark} {label} is never skipped: in `inputs`, {reason}.");
                    });
                }
            }
            Event::TaskCached {
                label, file_count, ..
            } => {
                if show_info {
                    let mark = style("✓", "32", c);
                    let note = style(&format!("({file_count} file(s), already passed)"), "2", c);
                    self.with_output(|| say!("{pfx}{mark} {label} {note}"));
                }
            }
            Event::BackupCreated { backup_ref } => {
                if show_info && (verbose || debug) {
                    self.with_output(|| say!("{pfx}staged: backup pinned at {backup_ref}"));
                }
            }
            Event::UnstagedHidden { file_count } => {
                if show_info && (debug || (verbose && file_count > 0)) {
                    self.with_output(|| {
                        say!("{pfx}staged: hid unstaged changes for {file_count} file(s)");
                    });
                }
            }
            Event::TaskQueued {
                task_index,
                label,
                file_count,
            } => {
                if debug {
                    self.with_output(|| {
                        say!(
                            "{pfx}staged: queued task #{task_index} `{label}` ({file_count} file(s))"
                        );
                    });
                }
            }
            Event::TaskStarted {
                task_index,
                label,
                file_count,
            } => {
                if show_info {
                    let mark = style("▶", "36", c);
                    let files = style(&format!("({file_count} file(s))"), "2", c);
                    self.with_output(|| say!("{pfx}{mark} {label} {files}"));
                }
                if let Some(progress) = &self.progress {
                    progress.task_started(task_index, label);
                }
            }
            Event::CommandStarted {
                command,
                chunk_index,
                chunk_total,
                ..
            } => {
                if show_info && (verbose || debug) {
                    self.with_output(|| {
                        if chunk_total > 1 {
                            say!(
                                "{pfx}  $ {command} [chunk {}/{chunk_total}]",
                                chunk_index + 1
                            );
                        } else {
                            say!("{pfx}  $ {command}");
                        }
                    });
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
                            self.with_output(|| {
                                if let Some(code) = exit_code {
                                    say!(
                                        "{pfx}  {mark} `{command}` failed (exit code {code}, {ms}ms)"
                                    );
                                } else {
                                    say!("{pfx}  {mark} `{command}` was killed ({ms}ms)");
                                }
                            });
                        }
                    } else if show_info {
                        let mark = style("✓", "32", c);
                        self.with_output(|| say!("{pfx}  {mark} `{command}` ({ms}ms)"));
                    }
                    if !stdout.is_empty() || !stderr.is_empty() {
                        if debug {
                            self.with_output(|| {
                                if !stdout.is_empty() {
                                    say!("{}", String::from_utf8_lossy(stdout).trim_end());
                                }
                                if !stderr.is_empty() {
                                    say!("{}", String::from_utf8_lossy(stderr).trim_end());
                                }
                            });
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
                self.with_output(|| {
                    say!("{pfx}  {mark} `{command}` failed to start: {error}");
                });
            }
            Event::CommandSkipped { command, .. } => {
                if show_info {
                    let line = style(&format!("  ↓ {command}"), "2", c);
                    self.with_output(|| say!("{pfx}{line}"));
                }
            }
            Event::TaskFinished {
                task_index,
                label,
                success,
                duration,
            } => {
                if let Some(progress) = &self.progress {
                    progress.task_finished(task_index);
                }
                if show_info {
                    let ms = duration.as_millis();
                    self.with_output(|| {
                        if success {
                            let mark = style("✓", "32", c);
                            let time = style(&format!("({ms}ms)"), "2", c);
                            say!("{pfx}{mark} {label} {time}");
                        } else {
                            let mark = style("✖", "31", c);
                            let time = style(&format!("({ms}ms)"), "2", c);
                            say!("{pfx}{mark} {label} failed {time}");
                        }
                    });
                }
            }
            Event::ResolverFailed { error } => {
                let mark = style("✖", "31", c);
                self.with_output(|| match error {
                    ResolveError::Custom(message) => say!("{pfx}{mark} {message}"),
                    error => say!("{pfx}{mark} {error}"),
                });
            }
            Event::ApplyingChanges { targeted_count } => {
                if show_info && (verbose || debug) {
                    self.with_output(|| {
                        say!("{pfx}staged: applying modifications across {targeted_count} file(s)");
                    });
                }
            }
            Event::MergeConflict { recovery } => {
                let mark = style("✖", "31", c);
                self.with_output(|| {
                    say!(
                        "{pfx}{mark} Merge conflict restoring unstaged changes for: {}",
                        recovery.conflicted_files.join(", ")
                    );
                    print_recovery(recovery);
                });
            }
            Event::RollbackStarted { reason } => {
                if let Some(progress) = &self.progress {
                    progress.stop();
                }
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
                    self.with_output(|| {
                        say!("{pfx}{mark} Rolling back working tree and index ({why})...");
                    });
                }
            }
            Event::RollbackFinished { preserved_recovery } => {
                if show_info {
                    let mark = style("↩", "33", c);
                    self.with_output(|| {
                        if preserved_recovery {
                            say!(
                                "{pfx}{mark} Restored original repository state (recovery patch preserved)."
                            );
                        } else {
                            say!("{pfx}{mark} Restored original repository state.");
                        }
                    });
                }
            }
            Event::Completed { status, duration } => {
                drop(state);
                if let Some(progress) = &self.progress {
                    progress.stop();
                }
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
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
pub(super) fn shorten(files: &[String]) -> String {
    const SHOWN: usize = 10;
    let mut list = files[..files.len().min(SHOWN)].join(", ");
    if files.len() > SHOWN {
        let _ = write!(list, ", and {} more", files.len() - SHOWN);
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_progress_gating_respects_tty_ci_term_and_flags() {
        let base = ReporterOptions {
            format: OutputFormat::Text,
            verbose: false,
            quiet: false,
            debug: false,
            color: ColorMode::Ansi,
        };
        assert!(live_progress_enabled(
            base,
            true,
            None,
            Some("xterm-256color")
        ));
        assert!(live_progress_enabled(base, true, Some(""), Some("xterm")));
        assert!(live_progress_enabled(
            base,
            true,
            Some("false"),
            Some("xterm")
        ));
        assert!(!live_progress_enabled(base, false, None, Some("xterm")));
        assert!(!live_progress_enabled(
            base,
            true,
            Some("true"),
            Some("xterm")
        ));
        assert!(!live_progress_enabled(base, true, Some("1"), Some("xterm")));
        assert!(!live_progress_enabled(base, true, None, Some("dumb")));
        assert!(!live_progress_enabled(
            ReporterOptions {
                quiet: true,
                ..base
            },
            true,
            None,
            None
        ));
        assert!(!live_progress_enabled(
            ReporterOptions {
                verbose: true,
                ..base
            },
            true,
            None,
            None
        ));
        assert!(!live_progress_enabled(
            ReporterOptions {
                debug: true,
                ..base
            },
            true,
            None,
            None
        ));
        assert!(!live_progress_enabled(
            ReporterOptions {
                format: OutputFormat::Json,
                ..base
            },
            true,
            None,
            None
        ));
        assert!(!live_progress_enabled(
            ReporterOptions {
                format: OutputFormat::Github,
                ..base
            },
            true,
            None,
            None
        ));
    }

    #[test]
    fn spinner_line_formats_and_clamps_long_labels_safely() {
        let one = format_spinner_line(
            0,
            &[(0, "lint".to_owned())],
            0,
            Duration::from_millis(1250),
            false,
        );
        assert_eq!(one, "⠋ Running lint (1.2s)");

        let many = format_spinner_line(
            3,
            &[
                (0, "packages/web: lint".to_owned()),
                (1, "packages/api: typecheck".to_owned()),
                (2, "packages/shared: format".to_owned()),
            ],
            2,
            Duration::from_secs(3),
            false,
        );
        assert!(many.starts_with("⠸ Running "), "{many}");
        assert!(many.contains("+1 more"), "{many}");
        assert!(many.ends_with("(2 done, 3.0s)"), "{many}");
        assert!(many.chars().count() <= SPINNER_MAX_COLS, "{many}");

        let huge = format_spinner_line(
            1,
            &[(0, "a".repeat(200))],
            0,
            Duration::from_secs(10),
            false,
        );
        assert!(huge.chars().count() <= SPINNER_MAX_COLS, "{huge}");
        assert!(huge.contains('…'), "{huge}");
    }
}
