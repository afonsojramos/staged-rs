mod config;
mod reporter;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use staged_core::{CancelToken, CommandResolver, RunOptions, RunStatus};

use crate::config::{MultiDirConfigResolver, load_explicit_config};
use crate::reporter::TerminalReporter;

#[derive(Debug, Clone)]
enum ConcurrentArg {
    Bool(bool),
    Count(usize),
}

fn parse_concurrent(raw: &str) -> Result<ConcurrentArg, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(ConcurrentArg::Bool(true)),
        "false" => Ok(ConcurrentArg::Bool(false)),
        other => other
            .parse::<usize>()
            .ok()
            .filter(|&n| n >= 1)
            .map(ConcurrentArg::Count)
            .ok_or_else(|| format!("expected a positive integer, `true`, or `false`, got `{raw}`")),
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "staged",
    version,
    about = "Fast native runner for tasks on Git staged files"
)]
struct Cli {
    /// Path to a JSON, YAML, or TOML staged config file.
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,

    /// Working directory where glob patterns and relative paths are anchored.
    #[arg(long = "cwd")]
    cwd: Option<PathBuf>,

    /// Optional explicit Git repository root.
    #[arg(long = "repo-root")]
    repo_root: Option<PathBuf>,

    /// Allow tasks to leave an empty staged diff without failing.
    #[arg(long = "allow-empty")]
    allow_empty: bool,

    /// Run tasks concurrently (positive integer, `true`, or `false` for serial).
    #[arg(
        short = 'p',
        long = "concurrent",
        alias = "concurrency",
        value_parser = parse_concurrent,
        value_name = "NUMBER|BOOL"
    )]
    concurrent: Option<ConcurrentArg>,

    /// Run one task at a time (equivalent to `--concurrent=false`).
    #[arg(long = "no-concurrent")]
    no_concurrent: bool,

    /// Run all tasks to completion even if one fails before rolling back.
    #[arg(long = "continue-on-error")]
    continue_on_error: bool,

    /// Enable detailed debug trace with per-step timings.
    #[arg(short = 'd', long = "debug")]
    debug: bool,

    /// Override the default staged file lookup with a `git diff` range (e.g. `origin/main...HEAD`).
    #[arg(long = "diff")]
    diff: Option<String>,

    /// Override the default `--diff-filter=ACMR` used with `--diff`.
    #[arg(long = "diff-filter")]
    diff_filter: Option<String>,

    /// Fail with exit code 1 if any task modifies a targeted file.
    #[arg(long = "fail-on-changes")]
    fail_on_changes: bool,

    /// Hide unstaged changes from partially-staged files before running tasks (default: true).
    #[arg(
        long = "hide-partially-staged",
        overrides_with = "no_hide_partially_staged"
    )]
    hide_partially_staged: bool,

    /// Do not hide unstaged changes from partially-staged files before running tasks.
    #[arg(long = "no-hide-partially-staged")]
    no_hide_partially_staged: bool,

    /// Hide ALL unstaged tracked changes before running tasks.
    #[arg(long = "hide-unstaged")]
    hide_unstaged: bool,

    /// Disable backup, hiding, and 3-way merge restore.
    #[arg(long = "no-stash")]
    no_stash: bool,

    /// Suppress console output.
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,

    /// Pass file paths relative to cwd instead of absolute paths.
    #[arg(short = 'r', long = "relative")]
    relative: bool,

    /// Revert to original state in case of errors (default: true).
    #[arg(long = "revert", overrides_with = "no_revert")]
    revert: bool,

    /// Do not roll back to the pre-run snapshot on failure or conflict.
    #[arg(long = "no-revert")]
    no_revert: bool,

    /// Show full task stdout/stderr even when tasks succeed.
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,

    /// Maximum command-line length (bytes) before chunking file arguments.
    #[arg(long = "max-arg-length")]
    max_arg_length: Option<usize>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let cwd = match cli.cwd {
        Some(dir) => dir,
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(err) => {
                if !cli.quiet {
                    eprintln!("staged: failed to determine current directory: {err}");
                }
                return ExitCode::from(1);
            }
        },
    };

    let explicit_cfg = match cli.config.as_deref() {
        Some(path) => match load_explicit_config(path) {
            Ok(cfg) => Some(cfg),
            Err(err) => {
                if !cli.quiet {
                    eprintln!("staged: {err}");
                }
                return ExitCode::from(1);
            }
        },
        None => None,
    };

    let effective_cwd = cwd;

    let hide_partially_staged = if cli.no_hide_partially_staged {
        false
    } else {
        // Enabled by default unless explicitly disabled.
        let _ = cli.hide_partially_staged;
        true
    };
    let revert = if cli.no_revert {
        false
    } else {
        let _ = cli.revert;
        true
    };

    let mut options = RunOptions {
        cwd: effective_cwd,
        repo_root: cli.repo_root,
        stash: !cli.no_stash,
        hide_partially_staged,
        hide_unstaged: cli.hide_unstaged,
        revert,
        fail_on_changes: cli.fail_on_changes,
        allow_empty: cli.allow_empty,
        relative: cli.relative,
        continue_on_error: cli.continue_on_error,
        diff: cli.diff,
        diff_filter: cli.diff_filter,
        max_arg_length: cli.max_arg_length,
        verbose: cli.verbose,
        ..RunOptions::default()
    };

    if cli.no_concurrent {
        options.concurrency = 1;
    } else if let Some(conc) = cli.concurrent {
        match conc {
            ConcurrentArg::Bool(false) => options.concurrency = 1,
            ConcurrentArg::Bool(true) => {}
            ConcurrentArg::Count(n) => options.concurrency = n.max(1),
        }
    }

    let cancel = CancelToken::new();
    let cancel_for_signal = cancel.clone();
    // With the `termination` feature this also covers SIGTERM and SIGHUP, so a killed terminal or
    // a hook manager's timeout restores the original state instead of leaving changes hidden.
    let _ = ctrlc::set_handler(move || {
        cancel_for_signal.cancel();
    });

    let reporter = TerminalReporter::new(options.verbose, cli.quiet, cli.debug);

    let resolver: &dyn CommandResolver = match explicit_cfg.as_ref() {
        Some(cfg) => &cfg.rules,
        None => &MultiDirConfigResolver,
    };

    match staged_core::run(&options, resolver, &reporter, &cancel) {
        Ok(outcome) => match outcome.status {
            RunStatus::Success | RunStatus::NoStagedFiles | RunStatus::NoMatchingTasks => {
                ExitCode::SUCCESS
            }
            RunStatus::FailedOnChanges => {
                if !cli.quiet {
                    eprintln!(
                        "staged: tasks modified files with --fail-on-changes enabled: {}",
                        outcome.modified_files.join(", ")
                    );
                }
                ExitCode::from(1)
            }
            RunStatus::EmptyCommit => {
                if !cli.quiet {
                    eprintln!(
                        "staged: prevented an empty git commit (pass --allow-empty to permit)."
                    );
                }
                ExitCode::from(1)
            }
            RunStatus::TaskFailed | RunStatus::MergeConflict => ExitCode::from(1),
            RunStatus::Cancelled => ExitCode::from(130),
        },
        Err(err) => {
            if !cli.quiet {
                eprintln!("staged: {err}");
            }
            ExitCode::from(1)
        }
    }
}
