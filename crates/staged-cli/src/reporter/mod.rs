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

/// Format-aware sink for non-fatal CLI and config warnings, plus JS worker diagnostics.
pub struct WarningSink {
    format: OutputFormat,
    quiet: bool,
    collected: Mutex<Vec<String>>,
    progress: Mutex<Option<Arc<LiveProgress>>>,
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
            progress: Mutex::new(None),
        }
    }

    fn attach_progress(&self, progress: Option<Arc<LiveProgress>>) {
        *self
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = progress;
    }

    fn with_cleared_progress(&self, f: impl FnOnce()) {
        let progress = self
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(progress) = progress {
            progress.with_cleared_line(f);
        } else {
            f();
        }
    }

    pub fn emit(&self, message: impl fmt::Display) {
        match self.format {
            OutputFormat::Text => {
                if !self.quiet {
                    self.with_cleared_progress(|| say!("{message}"));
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

    /// Forward raw diagnostic bytes from the Node.js config worker safely for the active format.
    pub fn emit_raw_node_stderr(&self, bytes: &[u8]) {
        if bytes.is_empty() || self.quiet {
            return;
        }
        match self.format {
            OutputFormat::Text => {
                self.with_cleared_progress(|| {
                    let mut err = std::io::stderr().lock();
                    let _ = err.write_all(bytes);
                    let _ = err.flush();
                });
            }
            OutputFormat::Github => {
                let text = String::from_utf8_lossy(bytes);
                github::emit_quoted_block(&text);
            }
            OutputFormat::Json => {}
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
    pub cancelled: bool,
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
    pub selection: SelectionKind,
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
            OutputFormat::Text => {
                let reporter = TerminalReporter::new(options);
                warnings.attach_progress(reporter.progress.clone());
                Self::Text(reporter)
            }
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

    pub fn emit_error(&self, mode: &str, message: &str) {
        match self {
            Self::Text(_) => say!("staged: {message}"),
            Self::Github(_) => github::emit_error("staged", message),
            Self::Json(reporter) => reporter.print_error(mode, message),
        }
    }

    pub fn emit_cancelled(&self, mode: &str, selection: SelectionKind, diff_base: Option<&str>) {
        if let Self::Json(reporter) = self {
            reporter.print_cancelled(mode, selection, diff_base);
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

pub fn emit_cancelled(
    format: OutputFormat,
    mode: &str,
    selection: SelectionKind,
    diff_base: Option<&str>,
    warnings: &WarningSink,
) {
    if format == OutputFormat::Json {
        json::print_cancelled(mode, selection, diff_base, &warnings.snapshot());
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
                let line = format_spinner_line_with_width(
                    state.frame,
                    &state.active,
                    state.done,
                    elapsed,
                    self.color,
                    terminal_width(),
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

#[cfg(test)]
fn format_spinner_line(
    frame: usize,
    active: &[(usize, String)],
    done: usize,
    elapsed: Duration,
    color: bool,
) -> String {
    format_spinner_line_with_width(frame, active, done, elapsed, color, SPINNER_MAX_COLS)
}

fn format_spinner_line_with_width(
    frame: usize,
    active: &[(usize, String)],
    done: usize,
    elapsed: Duration,
    color: bool,
    max_cols: usize,
) -> String {
    let glyph = SPINNER_FRAMES[frame % SPINNER_FRAMES.len()];
    let suffix = if done > 0 {
        format!(" ({done} done, {:.1}s)", elapsed.as_secs_f64())
    } else {
        format!(" ({:.1}s)", elapsed.as_secs_f64())
    };
    let clean_labels: Vec<String> = active
        .iter()
        .map(|(_, label)| sanitize_spinner_label(label))
        .collect();
    let names = match clean_labels.as_slice() {
        [] => "tasks".to_owned(),
        [a] => a.clone(),
        [a, b] => format!("{a}, {b}"),
        [a, b, rest @ ..] => format!("{a}, {b} +{} more", rest.len()),
    };
    let prefix = "Running ";
    let prefix_width = display_width(prefix);
    let suffix_width = display_width(&suffix);
    let glyph_width = display_width(glyph) + 1;
    let fixed_width = glyph_width + prefix_width + suffix_width;

    // On very narrow terminals, clamp the whole plain status line so it never wraps.
    if max_cols <= fixed_width + 2 {
        return clamp_display_width(&format!("{glyph} {prefix}{names}{suffix}"), max_cols);
    }

    let max_names = max_cols - fixed_width;
    let clamped_names = clamp_display_width(&names, max_names);

    let glyph = style(glyph, "36", color);
    let suffix = style(&suffix, "2", color);
    format!("{glyph} {prefix}{clamped_names}{suffix}")
}

fn sanitize_spinner_label(raw: &str) -> String {
    let stripped = github::strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for ch in stripped.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        "task".to_owned()
    } else {
        out
    }
}

fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if ch.is_control()
        || matches!(
            cp,
            0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F | 0xFEFF
        )
    {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23F3
            | 0x23F8..=0x23FA
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

fn display_width(text: &str) -> usize {
    text.chars().map(char_display_width).sum()
}

fn clamp_display_width(text: &str, max_cols: usize) -> String {
    if display_width(text) <= max_cols {
        return text.to_owned();
    }
    if max_cols == 0 {
        return String::new();
    }
    let target = max_cols.saturating_sub(1);
    let mut width = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let w = char_display_width(ch);
        if width + w > target {
            break;
        }
        out.push(ch);
        width += w;
    }
    out.push('…');
    out
}

fn terminal_width() -> usize {
    #[cfg(unix)]
    {
        // SAFETY: `TIOCGWINSZ` writes a `libc::winsize` struct for `STDERR_FILENO`.
        unsafe {
            let mut ws: libc::winsize = std::mem::zeroed();
            if libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &raw mut ws) == 0 && ws.ws_col > 1
            {
                return (ws.ws_col as usize).saturating_sub(1).min(SPINNER_MAX_COLS);
            }
        }
    }
    SPINNER_MAX_COLS
}

fn live_progress_enabled(
    options: ReporterOptions,
    stderr_is_tty: bool,
    ci_set: bool,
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
    let dumb_term = term_env.is_some_and(|t| t == "dumb");
    !ci_set && !dumb_term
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
        let ci_set = std::env::var_os("CI").is_some();
        let term_env = std::env::var("TERM").ok();
        let progress = live_progress_enabled(
            options,
            std::io::stderr().is_terminal(),
            ci_set,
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
                ..
            } => {
                if show_info && (verbose || debug) {
                    let kind = self.options.selection.adjective();
                    self.with_output(|| {
                        say!(
                            "{pfx}staged: found {staged_count} {kind} file(s) ({partial_count} partially staged)"
                        );
                    });
                }
            }
            Event::NoStagedFiles => {
                if show_info {
                    let kind = self.options.selection.adjective();
                    self.with_output(|| say!("{pfx}staged: no {kind} files found."));
                }
            }
            Event::NoMatchingTasks => {
                if show_info {
                    let kind = self.options.selection.adjective();
                    self.with_output(|| {
                        say!("{pfx}staged: no {kind} files match any configured task.");
                    });
                }
            }
            Event::InterruptedRunRestored { files, .. } => {
                let mark = style("↩", "33", c);
                self.with_output(|| {
                    say!(
                        "{pfx}{mark} An earlier run did not finish. Restored the unstaged changes it had hidden: {}",
                        shorten(files)
                    );
                });
            }
            Event::InterruptedRunFound { backup, .. } => {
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
            Event::CacheUnavailable { reason, .. } => {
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
            Event::BackupCreated { backup_ref, .. } => {
                if show_info && (verbose || debug) {
                    self.with_output(|| say!("{pfx}staged: backup pinned at {backup_ref}"));
                }
            }
            Event::UnstagedHidden { file_count, .. } => {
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
                ..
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
                ..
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
                cancelled,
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
                                cancelled,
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
                cancelled,
                duration,
                ..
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
                        } else if cancelled {
                            let mark = style("✖", "33", c);
                            let time = style(&format!("({ms}ms)"), "2", c);
                            say!("{pfx}{mark} {label} cancelled {time}");
                        } else {
                            let mark = style("✖", "31", c);
                            let time = style(&format!("({ms}ms)"), "2", c);
                            say!("{pfx}{mark} {label} failed {time}");
                        }
                    });
                }
            }
            Event::ResolverFailed { error, .. } => {
                let mark = style("✖", "31", c);
                self.with_output(|| match error {
                    ResolveError::Custom(message) => say!("{pfx}{mark} {message}"),
                    error => say!("{pfx}{mark} {error}"),
                });
            }
            Event::ApplyingChanges { targeted_count, .. } => {
                if show_info && (verbose || debug) {
                    self.with_output(|| {
                        say!("{pfx}staged: applying modifications across {targeted_count} file(s)");
                    });
                }
            }
            Event::MergeConflict { recovery, .. } => {
                let mark = style("✖", "31", c);
                self.with_output(|| {
                    say!(
                        "{pfx}{mark} Merge conflict restoring unstaged changes for: {}",
                        recovery.conflicted_files.join(", ")
                    );
                    print_recovery(recovery);
                });
            }
            Event::RollbackStarted { reason, .. } => {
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
            Event::RollbackFinished {
                preserved_recovery, ..
            } => {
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
            Event::Completed {
                status, duration, ..
            } => {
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
            selection: SelectionKind::Staged,
            verbose: false,
            quiet: false,
            debug: false,
            color: ColorMode::Ansi,
        };
        assert!(live_progress_enabled(
            base,
            true,
            false,
            Some("xterm-256color")
        ));
        // Any set `CI` env variable disables live progress.
        assert!(!live_progress_enabled(base, true, true, Some("xterm")));
        assert!(!live_progress_enabled(base, false, false, Some("xterm")));
        assert!(!live_progress_enabled(base, true, false, Some("dumb")));
        assert!(!live_progress_enabled(
            ReporterOptions {
                quiet: true,
                ..base
            },
            true,
            false,
            None
        ));
        assert!(!live_progress_enabled(
            ReporterOptions {
                verbose: true,
                ..base
            },
            true,
            false,
            None
        ));
        assert!(!live_progress_enabled(
            ReporterOptions {
                debug: true,
                ..base
            },
            true,
            false,
            None
        ));
        assert!(!live_progress_enabled(
            ReporterOptions {
                format: OutputFormat::Json,
                ..base
            },
            true,
            false,
            None
        ));
        assert!(!live_progress_enabled(
            ReporterOptions {
                format: OutputFormat::Github,
                ..base
            },
            true,
            false,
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
        assert!(display_width(&huge) <= SPINNER_MAX_COLS, "{huge}");
        assert!(huge.contains('…'), "{huge}");

        // Wide CJK characters and multiline/ANSI labels must clamp by display columns and stay single-line.
        let wide = format_spinner_line_with_width(
            0,
            &[(0, "字".repeat(45))],
            0,
            Duration::from_secs(2),
            false,
            78,
        );
        assert!(
            display_width(&wide) <= 78,
            "wide spinner line exceeded 78 columns ({}): {wide}",
            display_width(&wide)
        );
        assert!(wide.contains('…'), "{wide}");

        // Wide BMP emoji (e.g. U+2705 `✅`) must also clamp within 78 columns.
        let wide_emoji = format_spinner_line_with_width(
            0,
            &[(0, "✅".repeat(45))],
            0,
            Duration::from_secs(2),
            false,
            78,
        );
        assert!(
            display_width(&wide_emoji) <= 78,
            "emoji spinner line exceeded 78 columns ({}): {wide_emoji}",
            display_width(&wide_emoji)
        );
        assert!(wide_emoji.contains('…'), "{wide_emoji}");

        let multiline = format_spinner_line_with_width(
            0,
            &[(0, "\x1b[31mline1\nline2\r\tline3\x1b[0m".to_owned())],
            0,
            Duration::from_secs(1),
            false,
            40,
        );
        assert!(!multiline.contains('\n'), "{multiline}");
        assert!(!multiline.contains('\r'), "{multiline}");
        assert!(!multiline.contains('\x1b'), "{multiline}");
        assert!(display_width(&multiline) <= 40, "{multiline}");

        let narrow = format_spinner_line_with_width(
            0,
            &[(0, "lint".to_owned())],
            0,
            Duration::from_secs(1),
            false,
            16,
        );
        assert!(display_width(&narrow) <= 16, "{narrow}");
    }
}
