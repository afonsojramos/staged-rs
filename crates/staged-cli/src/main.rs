mod config;
mod reporter;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use staged_core::{CancelToken, RunOptions, RunStatus};

use crate::config::load_config;
use crate::reporter::TerminalReporter;

#[derive(Debug, Parser)]
#[command(
    name = "staged",
    version,
    about = "Fast native runner for tasks on Git staged files"
)]
struct Cli {
    /// Path to a JSON or TOML staged config file.
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,

    /// Working directory where glob patterns and relative paths are anchored.
    #[arg(long = "cwd")]
    cwd: Option<PathBuf>,

    /// Optional explicit Git repository root.
    #[arg(long = "repo-root")]
    repo_root: Option<PathBuf>,

    /// Show full command output even when tasks succeed.
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,

    /// Fail if any task modifies a targeted staged file.
    #[arg(long = "fail-on-changes")]
    fail_on_changes: bool,

    /// Disable backup, unstaged-hunk hiding, and 3-way merge restore.
    #[arg(long = "no-stash")]
    no_stash: bool,

    /// Do not roll back to the pre-run snapshot on failure or conflict.
    #[arg(long = "no-revert")]
    no_revert: bool,

    /// Allow tasks to leave an empty staged diff without failing.
    #[arg(long = "allow-empty")]
    allow_empty: bool,

    /// Maximum number of disjoint tasks to execute in parallel.
    #[arg(short = 'p', long = "concurrent", alias = "concurrency")]
    concurrency: Option<usize>,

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
                eprintln!("staged: failed to determine current directory: {err}");
                return ExitCode::from(1);
            }
        },
    };

    let loaded = match load_config(cli.config.as_deref(), &cwd) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("staged: {err}");
            return ExitCode::from(1);
        }
    };

    // Anchor relative paths to the config directory when config was discovered automatically
    // in an ancestor (such as workspace-root config from a monorepo sub-package).
    let effective_cwd = if cli.config.is_some() {
        cwd
    } else {
        loaded.path.parent().map_or(cwd, PathBuf::from)
    };

    let mut options = RunOptions {
        cwd: effective_cwd,
        repo_root: cli.repo_root,
        stash: !cli.no_stash,
        revert: !cli.no_revert,
        fail_on_changes: cli.fail_on_changes,
        allow_empty: cli.allow_empty,
        max_arg_length: cli.max_arg_length,
        verbose: cli.verbose,
        ..RunOptions::default()
    };
    if let Some(concurrency) = cli.concurrency {
        options.concurrency = concurrency.max(1);
    }

    let cancel = CancelToken::new();
    let cancel_for_signal = cancel.clone();
    let _ = ctrlc::set_handler(move || {
        cancel_for_signal.cancel();
    });

    let reporter = TerminalReporter::new(options.verbose);

    match staged_core::run(&options, &loaded.rules, &reporter, &cancel) {
        Ok(outcome) => match outcome.status {
            RunStatus::Success | RunStatus::NoStagedFiles | RunStatus::NoMatchingTasks => {
                ExitCode::SUCCESS
            }
            RunStatus::FailedOnChanges => {
                eprintln!(
                    "staged: tasks modified files with --fail-on-changes enabled: {}",
                    outcome.modified_files.join(", ")
                );
                ExitCode::from(1)
            }
            RunStatus::EmptyCommit => {
                eprintln!("staged: prevented an empty git commit (pass --allow-empty to permit).");
                ExitCode::from(1)
            }
            RunStatus::TaskFailed | RunStatus::MergeConflict => ExitCode::from(1),
            RunStatus::Cancelled => ExitCode::from(130),
        },
        Err(err) => {
            eprintln!("staged: {err}");
            ExitCode::from(1)
        }
    }
}
