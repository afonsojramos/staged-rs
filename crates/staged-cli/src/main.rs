/// Like `eprintln!`, but ignores write errors. After a terminal hangup every write to stderr fails
/// with `EIO`, and `eprintln!` would panic, possibly in the middle of a rollback.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

mod config;
mod js_config;
mod reporter;

/// `ctrlc` installs its handler even for signals the parent process told us to ignore. Honor
/// those dispositions, as shells do: `nohup staged` keeps running after a hangup, and a
/// background job started by a non-interactive shell ignores SIGINT. Git hooks never inherit an
/// ignored SIGHUP, because Git resets handled signals before it runs a hook.
#[cfg(unix)]
mod signals {
    const HANDLED: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

    pub fn ignored_at_startup() -> Vec<libc::c_int> {
        HANDLED
            .into_iter()
            .filter(|&signal| {
                // SAFETY: with a null `act`, `sigaction` only writes the current disposition into
                // `old`, which is a valid, zero-initialized `sigaction`.
                unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(signal, std::ptr::null(), &raw mut old) == 0
                        && old.sa_sigaction == libc::SIG_IGN
                }
            })
            .collect()
    }

    pub fn keep_ignored(signals: &[libc::c_int]) {
        for &signal in signals {
            // SAFETY: SIGINT, SIGTERM, and SIGHUP may always be set to SIG_IGN.
            unsafe {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
}

#[cfg(not(unix))]
mod signals {
    pub fn ignored_at_startup() -> Vec<i32> {
        Vec::new()
    }

    pub fn keep_ignored(_signals: &[i32]) {}
}

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use staged_core::{CacheMode, CancelToken, CommandResolver, RunOptions, RunStatus};

use crate::config::{
    ExplicitConfigResolver, LoadOptions, MultiDirConfigResolver, load_explicit_config,
};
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
    /// Path to a JSON, YAML, TOML, JS, or TS staged config file.
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,

    /// Working directory where glob patterns and relative paths are anchored.
    #[arg(long = "cwd")]
    cwd: Option<PathBuf>,

    /// Optional explicit Git repository root.
    #[arg(long = "repo-root")]
    repo_root: Option<PathBuf>,

    /// Run tasks on all files tracked in Git instead of only staged files.
    #[arg(short = 'a', long = "all", conflicts_with = "diff")]
    all: bool,

    /// Allow tasks to leave an empty staged diff without failing.
    #[arg(long = "allow-empty")]
    allow_empty: bool,

    /// Force ANSI color output in tasks (`--no-color` disables it).
    #[arg(long = "color", overrides_with = "no_color")]
    color: bool,

    /// Disable ANSI color output in tasks.
    #[arg(long = "no-color")]
    no_color: bool,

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

    /// Only verify: run the `check` command of each rule instead of `fix`, and fail if a rule
    /// changes a file. Combine it with `--all` or `--diff` in CI.
    #[arg(long = "check")]
    check: bool,

    /// Also skip rules without `inputs` that already passed, when nothing in the repository changed
    /// since, for example when you retry a commit.
    /// Changes to ignored files, to files outside the repository, to most environment variables,
    /// and on the network go unnoticed, so a pass counts for one day.
    #[arg(long = "cache", overrides_with = "no_cache")]
    cache: bool,

    /// Skip nothing, not even rules with unchanged `inputs`. A failure forgets all passes.
    #[arg(long = "no-cache")]
    no_cache: bool,

    /// Run all tasks to completion even if one fails before rolling back.
    #[arg(long = "continue-on-error")]
    continue_on_error: bool,

    /// Enable detailed debug trace with per-step timings.
    #[arg(short = 'd', long = "debug")]
    debug: bool,

    /// Override the default staged file lookup with a `git diff` range (e.g. `origin/main...HEAD`).
    #[arg(long = "diff")]
    diff: Option<String>,

    /// Override the default `--diff-filter=ACMR` for `git diff` (staged or `--diff` mode).
    #[arg(long = "diff-filter")]
    diff_filter: Option<String>,

    /// Fail with exit code 1 if any task changes a tracked file.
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

    /// Hide ALL unstaged tracked changes and untracked files before running tasks.
    #[arg(long = "hide-all")]
    hide_all: bool,

    /// Disable the backup snapshot and rollback on error (partially-staged hunks are still hidden
    /// unless `--no-hide-partially-staged` is also passed).
    #[arg(long = "no-stash")]
    no_stash: bool,

    /// Suppress console output.
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,

    /// Pass file paths relative to cwd instead of absolute paths.
    #[arg(short = 'r', long = "relative")]
    relative: bool,

    /// Revert to original state in case of errors (default: true, or false with
    /// `--fail-on-changes` but without `--check`).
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
                    say!("staged: failed to determine current directory: {err}");
                }
                return ExitCode::from(1);
            }
        },
    };

    let cancel = CancelToken::new();
    let cancel_for_signal = cancel.clone();
    let ignored = signals::ignored_at_startup();
    // On Unix the `termination` feature also covers SIGTERM and SIGHUP, so a closed terminal or a
    // hook manager's timeout restores the original state instead of leaving changes hidden.
    let _ = ctrlc::set_handler(move || {
        cancel_for_signal.cancel();
    });
    signals::keep_ignored(&ignored);

    let load = LoadOptions {
        cancel: cancel.clone(),
        quiet: cli.quiet,
        check: cli.check,
    };
    let explicit_cfg = match cli.config.as_deref() {
        Some(path) => match load_explicit_config(path, &cwd, &load) {
            Ok(cfg) => {
                if !cli.quiet {
                    for warning in &cfg.warnings {
                        say!("{warning}");
                    }
                }
                Some(cfg)
            }
            Err(err) => {
                say!("staged: {err}");
                return ExitCode::from(1);
            }
        },
        None => None,
    };

    let effective_cwd = cwd;

    let hide_partially_staged = if cli.no_hide_partially_staged || cli.hide_unstaged || cli.hide_all
    {
        false
    } else {
        // Enabled by default unless explicitly disabled or superseded by `--hide-unstaged`
        // or `--hide-all`.
        let _ = cli.hide_partially_staged;
        true
    };
    let stash = !cli.no_stash && cli.diff.is_none() && !cli.all;
    // lint-staged keeps a `--fail-on-changes` run's fixes in the working tree for review unless
    // `--revert` is passed, and disables revert whenever backup stash is disabled. `--check` never
    // leaves a change behind.
    let revert = if cli.no_revert || !stash {
        false
    } else {
        cli.revert || cli.check || !cli.fail_on_changes
    };

    let colors = if cli.no_color {
        false
    } else if cli.color {
        true
    } else {
        colors_enabled()
    };

    if !cli.quiet {
        if cli.diff.is_some() {
            say!("⚠ Skipping backup because `--diff` was used.");
        } else if cli.all {
            say!("⚠ Skipping backup because `--all` was used. This might result in data loss.");
        } else if cli.no_stash {
            say!(
                "⚠ Skipping backup because `--no-stash` was used. This might result in data loss."
            );
        }
        if cli.cache && (cli.all || cli.diff.is_some()) {
            say!(
                "⚠ With `--all` or `--diff`, only rules with `inputs` are skipped, also with `--cache`."
            );
        }
        if cli.no_hide_partially_staged
            && !cli.hide_unstaged
            && !cli.hide_all
            && cli.diff.is_none()
            && !cli.all
        {
            say!(
                "⚠ Skipping hiding unstaged changes from partially staged files because `--no-hide-partially-staged` was used."
            );
        }
    }

    let mut options = RunOptions {
        cwd: effective_cwd,
        repo_root: cli.repo_root,
        all: cli.all,
        stash,
        hide_partially_staged,
        hide_unstaged: cli.hide_unstaged && !cli.hide_all,
        hide_all: cli.hide_all,
        revert,
        fail_on_changes: cli.fail_on_changes || cli.check,
        fail_on_staged_changes: cli.check,
        allow_empty: cli.allow_empty || cli.all,
        relative: cli.relative,
        continue_on_error: cli.continue_on_error,
        cache: if cli.no_cache {
            CacheMode::Off
        } else if cli.cache {
            CacheMode::All
        } else {
            CacheMode::Inputs
        },
        diff: cli.diff,
        diff_filter: cli.diff_filter,
        max_arg_length: cli.max_arg_length,
        verbose: cli.verbose,
        // Remove the conflicting color env var so inherited `FORCE_COLOR=1` / `NO_COLOR=1` cannot
        // override the chosen setting or trigger Node's `NO_COLOR ignored` warning.
        task_env: if colors {
            vec![
                ("FORCE_COLOR".into(), "true".into()),
                ("NO_COLOR".into(), "".into()),
                ("NODE_DISABLE_COLORS".into(), "".into()),
            ]
        } else {
            vec![
                ("NO_COLOR".into(), "true".into()),
                ("FORCE_COLOR".into(), "".into()),
            ]
        },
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

    let reporter = TerminalReporter::new(options.verbose, cli.quiet, cli.debug);

    let explicit_resolver = explicit_cfg.as_ref().map(|cfg| ExplicitConfigResolver {
        config: cfg,
        relative: options.relative,
    });
    let multi_resolver = MultiDirConfigResolver {
        relative: options.relative,
        load,
    };
    let resolver: &dyn CommandResolver = match explicit_resolver.as_ref() {
        Some(res) => res,
        None => &multi_resolver,
    };

    match staged_core::run(&options, resolver, &reporter, &cancel) {
        Ok(outcome) => {
            // Merge conflicts report recovery through their event; other failures here.
            if outcome.status != RunStatus::MergeConflict
                && let Some(recovery) = &outcome.recovery
            {
                reporter::print_recovery(recovery);
            }
            match outcome.status {
                RunStatus::Success | RunStatus::NoStagedFiles | RunStatus::NoMatchingTasks => {
                    ExitCode::SUCCESS
                }
                RunStatus::FailedOnChanges => {
                    let reason = if cli.check {
                        "these files need fixing"
                    } else {
                        "tasks modified files with --fail-on-changes enabled"
                    };
                    say!("staged: {reason}: {}", outcome.modified_files.join(", "));
                    ExitCode::from(1)
                }
                RunStatus::EmptyCommit => {
                    say!("staged: prevented an empty git commit (pass --allow-empty to permit).");
                    ExitCode::from(1)
                }
                RunStatus::TaskFailed | RunStatus::MergeConflict => ExitCode::from(1),
                RunStatus::Cancelled => ExitCode::from(130),
            }
        }
        Err(err) => {
            say!("staged: {err}");
            ExitCode::from(1)
        }
    }
}

/// Node.js's color rules, which lint-staged follows: `FORCE_COLOR` decides first (empty, `1`,
/// `true`, `2`, and `3` turn colors on, any other value off), then `NO_COLOR`,
/// `NODE_DISABLE_COLORS`, and `TERM=dumb` turn them off, else colors follow whether stdout is a
/// terminal.
fn colors_enabled() -> bool {
    if let Some(force) = std::env::var_os("FORCE_COLOR") {
        return ["", "1", "true", "2", "3"]
            .iter()
            .any(|value| force == *value);
    }
    let disabled = std::env::var_os("NO_COLOR").is_some()
        || std::env::var_os("NODE_DISABLE_COLORS").is_some()
        || std::env::var_os("TERM").is_some_and(|term| term == "dumb");
    !disabled && std::io::stdout().is_terminal()
}
