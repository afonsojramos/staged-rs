/// Like `eprintln!`, but ignores write errors. After a terminal hangup every write to stderr fails
/// with `EIO`, and `eprintln!` would panic, possibly in the middle of a rollback.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

/// Like `println!`, but ignores write errors (for example `EPIPE` when piped to `head`).
macro_rules! say_out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout().lock(), $($arg)*);
    }};
}

mod braces;
mod config;
mod discovery;
mod git;
mod init;
mod js_config;
mod js_text;
mod listing;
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
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use staged_core::{
    BackupMode, CacheMode, CancelToken, ChangePolicy, CommandResolver, FileSelection, HideMode,
    ResolveContext, ResolveError, ResolvedTask, RunOptions, RunStatus, StaticRules,
};

use crate::config::{LoadOptions, load_explicit_config};
use crate::discovery::DiscoveredConfigResolver;
use crate::js_config::ExplicitProgramResolver;
use crate::reporter::{ColorMode, OutputFormat, Reporter, ReporterOptions, WarningSink};

enum CliResolver {
    Static(StaticRules),
    Program(ExplicitProgramResolver),
    Discovered(DiscoveredConfigResolver),
}

impl CliResolver {
    fn as_resolver(&self) -> &dyn CommandResolver {
        match self {
            Self::Static(rules) => rules,
            Self::Program(program) => program,
            Self::Discovered(discovered) => discovered,
        }
    }

    fn impure_config_paths(&self, repo_root: &Path) -> Vec<String> {
        match self {
            Self::Static(_) => Vec::new(),
            Self::Program(program) => vec![program.config_path(repo_root)],
            Self::Discovered(discovered) => discovered.impure_config_paths(repo_root),
        }
    }
}

/// Thin wrapper that applies `--only` and `--skip` rule filters uniformly across static,
/// explicit JS/TS, and discovered monorepo resolvers in both `run` and `--dry-run`.
struct FilteredResolver {
    inner: CliResolver,
    only: Vec<String>,
    skip: Vec<String>,
}

impl FilteredResolver {
    fn new(inner: CliResolver, only: Vec<String>, skip: Vec<String>) -> Self {
        Self { inner, only, skip }
    }

    fn impure_config_paths(&self, repo_root: &Path) -> Vec<String> {
        self.inner.impure_config_paths(repo_root)
    }

    fn keeps(&self, label: &str) -> bool {
        let matches_any = |filters: &[String]| {
            filters
                .iter()
                .any(|filter| label_matches_filter(label, filter))
        };
        if !self.only.is_empty() && !matches_any(&self.only) {
            return false;
        }
        if !self.skip.is_empty() && matches_any(&self.skip) {
            return false;
        }
        true
    }
}

fn label_matches_filter(label: &str, filter: &str) -> bool {
    if label == filter {
        return true;
    }
    // Discovered monorepo configs prefix task labels with `<dir>: <rule>`.
    label
        .split_once(": ")
        .is_some_and(|(_, rule_name)| rule_name == filter)
}

impl CommandResolver for FilteredResolver {
    fn is_pure(&self) -> bool {
        self.inner.as_resolver().is_pure()
    }

    fn is_pure_for(&self, ctx: &ResolveContext<'_>) -> bool {
        self.inner.as_resolver().is_pure_for(ctx)
    }

    fn started(&self, repo_root: &Path, cancel: &CancelToken) {
        self.inner.as_resolver().started(repo_root, cancel);
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let mut tasks = self.inner.as_resolver().resolve(ctx)?;
        if !self.only.is_empty() || !self.skip.is_empty() {
            tasks.retain(|task| self.keeps(&task.label));
        }
        Ok(tasks)
    }

    fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
        self.inner.as_resolver().finished(succeeded)
    }
}

fn parse_rule_filter(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Err("rule filter name cannot be empty".to_owned())
    } else {
        Ok(trimmed.to_owned())
    }
}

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

#[derive(Debug, Subcommand)]
enum SubCommand {
    /// Generate a `staged.json` by migrating an existing `lint-staged` config or detecting tools.
    Init(init::InitArgs),
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Parser)]
#[command(
    name = "staged",
    version,
    about = "Fast native runner for tasks on Git staged files",
    // A flag that a script passes twice counts once, and the last value counts.
    args_override_self = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<SubCommand>,
    /// Path to a JSON, YAML, TOML, JS, or TS staged config file, or `-` to read JSON from stdin.
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,

    /// Run in this directory: only check files in it, and run all commands there.
    #[arg(long = "cwd")]
    cwd: Option<PathBuf>,

    /// Optional explicit Git repository root.
    #[arg(long = "repo-root")]
    repo_root: Option<PathBuf>,

    /// Run tasks on all files tracked in Git instead of only staged files. Implies `--no-stash`
    /// and `--allow-empty`.
    #[arg(
        short = 'a',
        long = "all",
        conflicts_with = "diff",
        overrides_with = "no_all"
    )]
    all: bool,

    /// Allow tasks to leave an empty staged diff without failing.
    #[arg(long = "allow-empty", overrides_with = "no_allow_empty")]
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
        value_name = "NUMBER|BOOL",
        overrides_with = "no_concurrent"
    )]
    concurrent: Option<ConcurrentArg>,

    /// Run one task at a time (equivalent to `--concurrent=false`).
    #[arg(long = "no-concurrent")]
    no_concurrent: bool,

    /// Only verify: run the `check` command of each rule instead of `fix`, and fail if a rule
    /// changes a file. Combine it with `--all` or `--diff` in CI.
    #[arg(long = "check", overrides_with = "no_check")]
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

    /// Delete this worktree's cached task results and exit.
    #[arg(long = "clear-cache", conflicts_with = "dry_run")]
    clear_cache: bool,

    /// Print the matched files, task order, and cache status without running tasks or modifying Git.
    #[arg(
        long = "dry-run",
        alias = "explain",
        conflicts_with = "clear_cache",
        overrides_with = "no_dry_run"
    )]
    dry_run: bool,

    /// Run all tasks to completion even if one fails before rolling back.
    #[arg(long = "continue-on-error", overrides_with = "no_continue_on_error")]
    continue_on_error: bool,

    /// Enable detailed debug trace with per-step timings.
    #[arg(short = 'd', long = "debug", overrides_with = "no_debug")]
    debug: bool,

    /// Override the default staged file lookup with a `git diff` range (e.g. `origin/main...HEAD`).
    /// Implies `--no-stash`.
    #[arg(long = "diff", conflicts_with = "diff_base")]
    diff: Option<String>,

    /// Diff against a merge base (`<base>...HEAD`) for CI/PR checks. Auto-detects the base ref
    /// from `GITHUB_BASE_REF`, `CI_MERGE_REQUEST_TARGET_BRANCH_NAME`, `origin/HEAD`, or common
    /// default branches when no ref is given. Implies `--no-stash`.
    #[arg(
        long = "diff-base",
        value_name = "REF",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with_all = ["all", "diff"]
    )]
    diff_base: Option<String>,

    /// Override the default `--diff-filter=ACMR` for `git diff` (staged or `--diff` mode).
    #[arg(long = "diff-filter")]
    diff_filter: Option<String>,

    /// Run only rules matching these names or glob keys (repeatable or comma-separated).
    #[arg(
        long = "only",
        value_name = "RULE",
        value_delimiter = ',',
        value_parser = parse_rule_filter,
        action = clap::ArgAction::Append
    )]
    only: Vec<String>,

    /// Skip rules matching these names or glob keys (repeatable or comma-separated).
    #[arg(
        long = "skip",
        value_name = "RULE",
        value_delimiter = ',',
        value_parser = parse_rule_filter,
        action = clap::ArgAction::Append
    )]
    skip: Vec<String>,

    /// Fail with exit code 1 if any task changes a tracked file.
    #[arg(long = "fail-on-changes", overrides_with = "no_fail_on_changes")]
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
    #[arg(long = "hide-unstaged", overrides_with = "no_hide_unstaged")]
    hide_unstaged: bool,

    /// Hide ALL unstaged tracked changes and untracked files before running tasks.
    #[arg(long = "hide-all", overrides_with = "no_hide_all")]
    hide_all: bool,

    /// Back up the original state and restore it on error (default: true, or false with `--all` or
    /// `--diff`).
    #[arg(long = "stash", overrides_with = "no_stash")]
    stash: bool,

    /// Disable the backup snapshot and rollback on error (partially-staged hunks are still hidden
    /// unless `--no-hide-partially-staged` is also passed).
    #[arg(long = "no-stash")]
    no_stash: bool,

    /// Suppress console output.
    #[arg(short = 'q', long = "quiet", overrides_with = "no_quiet")]
    quiet: bool,

    /// Pass file paths relative to cwd instead of absolute paths.
    #[arg(short = 'r', long = "relative", overrides_with = "no_relative")]
    relative: bool,

    /// Revert to original state in case of errors (default: true, or false with
    /// `--fail-on-changes` but without `--check`).
    #[arg(long = "revert", overrides_with = "no_revert")]
    revert: bool,

    /// Do not roll back to the pre-run snapshot on failure or conflict.
    #[arg(long = "no-revert")]
    no_revert: bool,

    /// Show full task stdout/stderr even when tasks succeed.
    #[arg(short = 'v', long = "verbose", overrides_with = "no_verbose")]
    verbose: bool,

    /// Output format (`text`, `json`, or `github`).
    #[arg(long = "format", value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Maximum command-line length (bytes) before chunking file arguments.
    #[arg(long = "max-arg-length")]
    max_arg_length: Option<usize>,

    #[command(flatten)]
    negated: Negated,
}

/// lint-staged accepts every flag with `no-`. The last one counts, so most of these only turn off
/// what a script passes before them, and clap needs no more than to know them.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Args)]
struct Negated {
    #[arg(long, hide = true)]
    no_all: bool,
    #[arg(long, hide = true)]
    no_allow_empty: bool,
    #[arg(long, hide = true)]
    no_check: bool,
    #[arg(long, hide = true)]
    no_continue_on_error: bool,
    #[arg(long, hide = true)]
    no_debug: bool,
    #[arg(long, hide = true)]
    no_dry_run: bool,
    #[arg(long, hide = true)]
    no_fail_on_changes: bool,
    #[arg(long, hide = true)]
    no_hide_unstaged: bool,
    #[arg(long, hide = true)]
    no_hide_all: bool,
    #[arg(long, hide = true)]
    no_quiet: bool,
    #[arg(long, hide = true)]
    no_relative: bool,
    #[arg(long, hide = true)]
    no_verbose: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(SubCommand::Init(args)) = &cli.command {
        return init::run(args, cli.cwd.as_deref(), cli.quiet);
    }
    let mode = if cli.clear_cache {
        "clear-cache"
    } else if cli.dry_run {
        "dry-run"
    } else {
        "run"
    };
    let warnings = Arc::new(WarningSink::new(cli.format, cli.quiet));

    let explicit_cwd = cli.cwd.is_some();
    let cwd = match cli.cwd {
        Some(dir) => dir,
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(err) => {
                reporter::emit_error(
                    cli.format,
                    mode,
                    &format!("failed to determine current directory: {err}"),
                    &warnings,
                );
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

    let effective_cwd = cwd;

    if cli.clear_cache {
        return match staged_core::clear_cache(&effective_cwd, cli.repo_root.as_deref()) {
            Ok(cleared) => {
                reporter::emit_clear_cache(cli.format, cleared, cli.quiet);
                ExitCode::SUCCESS
            }
            Err(err) => {
                reporter::emit_error(cli.format, mode, &err.to_string(), &warnings);
                ExitCode::from(1)
            }
        };
    }

    let load = LoadOptions {
        cancel: cancel.clone(),
        quiet: cli.quiet || cli.format == OutputFormat::Json,
        check: cli.check,
        package_types: js_text::PackageTypeCache::default(),
        warnings: Arc::clone(&warnings),
    };
    let explicit = match cli.config.as_deref() {
        Some(path) => match load_explicit_config(path, &load) {
            Ok(config) => config,
            Err(err) => {
                reporter::emit_error(cli.format, mode, &err.to_string(), &warnings);
                return ExitCode::from(1);
            }
        },
        None => None,
    };
    // Any other config that the user names is a program.
    let program = cli.config.clone().filter(|_| explicit.is_none());
    let explicit_rules = explicit.map(|mut config| {
        config.rules.rules.retain(|rule| !rule.steps.is_empty());
        for warning in &config.warnings {
            warnings.emit(warning);
        }
        config.rules
    });
    if let Some(path) = program.as_deref().filter(|path| !path.is_file()) {
        reporter::emit_error(
            cli.format,
            mode,
            &format!("there is no config `{}`", path.display()),
            &warnings,
        );
        return ExitCode::from(1);
    }

    let resolved_diff_base = match cli.diff_base.as_deref() {
        Some(raw) => {
            let explicit = (!raw.trim().is_empty()).then_some(raw);
            match git::resolve_diff_base(
                &effective_cwd,
                cli.repo_root.as_deref(),
                explicit,
                &cancel,
            ) {
                Ok(resolved) => Some(resolved),
                Err(err) => {
                    if cancel.is_cancelled() {
                        return ExitCode::from(130);
                    }
                    reporter::emit_error(cli.format, mode, &err, &warnings);
                    return ExitCode::from(1);
                }
            }
        }
        None => None,
    };

    let hide_partially_staged = if cli.no_hide_partially_staged || cli.hide_unstaged || cli.hide_all
    {
        false
    } else {
        // Enabled by default unless explicitly disabled or superseded by `--hide-unstaged`
        // or `--hide-all`.
        let _ = cli.hide_partially_staged;
        true
    };
    let has_diff = cli.diff.is_some() || resolved_diff_base.is_some();
    let stash = cli.stash || !(cli.no_stash || cli.all || has_diff);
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
    } else if cli.format != OutputFormat::Text {
        false
    } else {
        colors_enabled()
    };

    if !cli.dry_run && !stash {
        let reason = if cli.diff.is_some() {
            "--diff"
        } else if resolved_diff_base.is_some() {
            "--diff-base"
        } else if cli.all {
            "--all"
        } else {
            "--no-stash"
        };
        warnings.emit(format_args!(
            "⚠ Skipping backup because `{reason}` was used. This might result in data loss."
        ));
    }
    if cli.cache && (cli.all || has_diff) {
        warnings.emit(
            "⚠ With `--all` or `--diff`, only rules with `inputs` are skipped, also with `--cache`.",
        );
    }
    if !cli.dry_run && cli.no_hide_partially_staged && !cli.hide_unstaged && !cli.hide_all {
        warnings.emit(
            "⚠ Skipping hiding unstaged changes from partially staged files because `--no-hide-partially-staged` was used.",
        );
    }

    let diff_base_ref = resolved_diff_base
        .as_ref()
        .map(|resolved| resolved.base_ref.clone());
    let selection = if cli.all {
        FileSelection::All
    } else if let Some(range) = cli.diff {
        FileSelection::Diff {
            range,
            diff_filter: cli.diff_filter,
        }
    } else if let Some(resolved) = resolved_diff_base {
        if cli.debug && !cli.quiet && cli.format == OutputFormat::Text {
            say!(
                "staged: resolved --diff-base `{}` to `{}`",
                resolved.base_ref,
                resolved.range
            );
        }
        FileSelection::Diff {
            range: resolved.range,
            diff_filter: cli.diff_filter,
        }
    } else {
        FileSelection::Staged {
            diff_filter: cli.diff_filter,
        }
    };
    let backup = if !stash {
        BackupMode::None
    } else if revert {
        BackupMode::StashAndRevert
    } else {
        BackupMode::StashOnly
    };
    let hide = if cli.hide_all {
        HideMode::All
    } else if cli.hide_unstaged {
        HideMode::Unstaged
    } else if hide_partially_staged {
        HideMode::PartiallyStaged
    } else {
        HideMode::None
    };
    let change_policy = if cli.check {
        ChangePolicy::FailOnAny
    } else if cli.fail_on_changes {
        ChangePolicy::FailOnUnstaged
    } else {
        ChangePolicy::Stage
    };

    let mut options = RunOptions::new(effective_cwd)
        .with_selection(selection)
        .with_backup(backup)
        .with_hide(hide)
        .with_change_policy(change_policy)
        .with_allow_empty(cli.allow_empty || (cli.all && !cli.negated.no_allow_empty))
        .with_relative(cli.relative)
        .with_continue_on_error(cli.continue_on_error)
        .with_cache(if cli.no_cache {
            CacheMode::Off
        } else if cli.cache {
            CacheMode::All
        } else {
            CacheMode::Inputs
        });
    // Remove the conflicting color env var so inherited `FORCE_COLOR=1` / `NO_COLOR=1` cannot
    // override the chosen setting or trigger Node's `NO_COLOR ignored` warning.
    options = if colors {
        options
            .with_env("FORCE_COLOR", "true")
            .without_env("NO_COLOR")
            .without_env("NODE_DISABLE_COLORS")
    } else {
        options
            .with_env("NO_COLOR", "true")
            .without_env("FORCE_COLOR")
    };
    if let Some(repo_root) = cli.repo_root {
        options = options.with_repo_root(repo_root);
    }
    if let Some(max_arg_length) = cli.max_arg_length {
        options = options.with_max_arg_length(max_arg_length);
    }

    if cli.no_concurrent {
        options = options.with_concurrency(1);
    } else if let Some(conc) = cli.concurrent {
        match conc {
            ConcurrentArg::Bool(false) => options = options.with_concurrency(1),
            ConcurrentArg::Bool(true) => {}
            ConcurrentArg::Count(n) => options = options.with_concurrency(n),
        }
    }

    let reporter = Reporter::new(
        ReporterOptions {
            format: cli.format,
            verbose: cli.verbose,
            quiet: cli.quiet,
            debug: cli.debug,
            color: if colors {
                ColorMode::Ansi
            } else {
                ColorMode::Plain
            },
        },
        Arc::clone(&warnings),
    );

    let inner_resolver = if let Some(rules) = explicit_rules {
        CliResolver::Static(rules)
    } else if let Some(path) = program {
        CliResolver::Program(ExplicitProgramResolver::new(path, options.relative, load))
    } else {
        CliResolver::Discovered(DiscoveredConfigResolver::new(
            options.relative,
            load,
            options.cwd.clone(),
            explicit_cwd,
        ))
    };
    let resolver = FilteredResolver::new(inner_resolver, cli.only, cli.skip);
    let selection_kind = match &options.selection {
        FileSelection::All => reporter::SelectionKind::All,
        FileSelection::Diff { .. } => reporter::SelectionKind::Diff,
        _ => reporter::SelectionKind::Staged,
    };

    if cli.dry_run {
        return match staged_core::plan(&options, &resolver, &cancel) {
            Ok(plan) => {
                if plan.cancelled {
                    if cli.format == OutputFormat::Json {
                        reporter.emit_plan(&plan, selection_kind, diff_base_ref.as_deref(), &[]);
                    }
                    return ExitCode::from(130);
                }
                let impure_configs = if plan.impure_config {
                    resolver.impure_config_paths(&plan.repo_root)
                } else {
                    Vec::new()
                };
                reporter.emit_plan(
                    &plan,
                    selection_kind,
                    diff_base_ref.as_deref(),
                    &impure_configs,
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                reporter::emit_error(cli.format, mode, &err.to_string(), &warnings);
                ExitCode::from(1)
            }
        };
    }

    let result = staged_core::run(&options, &resolver, &reporter, &cancel);
    reporter.flush();
    match result {
        Ok(outcome) => {
            reporter.finish_run(
                &outcome,
                selection_kind,
                diff_base_ref.as_deref(),
                cli.check,
            );
            match outcome.status {
                RunStatus::Success | RunStatus::NoStagedFiles | RunStatus::NoMatchingTasks => {
                    ExitCode::SUCCESS
                }
                RunStatus::Cancelled => ExitCode::from(130),
                // FailedOnChanges, EmptyCommit, TaskFailed, MergeConflict, and any future status.
                _ => ExitCode::from(1),
            }
        }
        Err(err) => {
            reporter::emit_error(cli.format, mode, &err.to_string(), &warnings);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_repeatable_only_skip_and_optional_diff_base() {
        let cli = Cli::try_parse_from([
            "staged",
            "--only",
            "lint",
            "--only",
            "format, typecheck",
            "--skip",
            "typecheck",
            "--skip",
            "docs",
            "--diff-base",
            "--check",
        ])
        .unwrap();
        assert_eq!(cli.only, vec!["lint", "format", "typecheck"]);
        assert_eq!(cli.skip, vec!["typecheck", "docs"]);
        assert_eq!(cli.diff_base.as_deref(), Some(""));
        assert!(cli.check);

        let explicit = Cli::try_parse_from(["staged", "--diff-base", "origin/main"]).unwrap();
        assert_eq!(explicit.diff_base.as_deref(), Some("origin/main"));

        let eq_form = Cli::try_parse_from(["staged", "--diff-base=main"]).unwrap();
        assert_eq!(eq_form.diff_base.as_deref(), Some("main"));

        // Conflicts with `--all` and `--diff`, and rejects empty filter names.
        assert!(Cli::try_parse_from(["staged", "--diff-base", "--all"]).is_err());
        assert!(Cli::try_parse_from(["staged", "--diff-base", "--diff", "a..b"]).is_err());
        assert!(Cli::try_parse_from(["staged", "--only", ""]).is_err());
        assert!(Cli::try_parse_from(["staged", "--skip", "   "]).is_err());

        // `init` subcommand parses cleanly alongside top-level flags.
        let init_cli =
            Cli::try_parse_from(["staged", "init", "--dry-run", "--from-tools"]).unwrap();
        assert!(!init_cli.dry_run);
        let Some(SubCommand::Init(init_args)) = init_cli.command else {
            panic!("expected Init subcommand");
        };
        assert!(init_args.dry_run);
        assert!(init_args.from_tools);
        assert!(!init_args.force);
    }

    #[test]
    fn label_filter_matches_exact_and_monorepo_rule_names() {
        assert!(label_matches_filter("lint", "lint"));
        assert!(label_matches_filter("packages/web: lint", "lint"));
        assert!(label_matches_filter(
            "packages/web: lint",
            "packages/web: lint"
        ));
        assert!(!label_matches_filter("packages/web: lint", "format"));
        assert!(!label_matches_filter(
            "packages/api: lint",
            "packages/web: lint"
        ));
    }
}
