use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Args;
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use staged_core::{CancelToken, CommandSpec};

use crate::config::{
    LoadOptions, MigrationRule, MigrationSource, has_staged_key_in_manifest, load_for_migration,
};
use crate::js_text::PackageTypeCache;
use crate::reporter::{self, OutputFormat, WarningSink};

pub const SCHEMA_URL: &str = concat!(
    "https://raw.githubusercontent.com/afonsojramos/staged-rs/staged-cli-v",
    env!("CARGO_PKG_VERSION"),
    "/schema.json"
);

const STAGED_CONFIG_FILES: &[&str] = &[
    ".stagedrc.json",
    "staged.json",
    ".stagedrc.toml",
    "staged.toml",
    ".stagedrc.yaml",
    ".stagedrc.yml",
    "staged.yaml",
    "staged.yml",
    ".stagedrc",
    ".stagedrc.mjs",
    ".stagedrc.mts",
    ".stagedrc.js",
    ".stagedrc.ts",
    ".stagedrc.cjs",
    ".stagedrc.cts",
    "staged.config.mjs",
    "staged.config.mts",
    "staged.config.js",
    "staged.config.ts",
    "staged.config.cjs",
    "staged.config.cts",
];

const MANIFEST_FILES: &[&str] = &["package.json", "package.yaml", "package.yml"];

const LINT_STAGED_CONFIG_FILES: &[&str] = &[
    ".lintstagedrc",
    ".lintstagedrc.cjs",
    ".lintstagedrc.cts",
    ".lintstagedrc.js",
    ".lintstagedrc.json",
    ".lintstagedrc.mjs",
    ".lintstagedrc.mts",
    ".lintstagedrc.ts",
    ".lintstagedrc.yaml",
    ".lintstagedrc.yml",
    "lint-staged.config.cjs",
    "lint-staged.config.cts",
    "lint-staged.config.js",
    "lint-staged.config.mjs",
    "lint-staged.config.mts",
    "lint-staged.config.ts",
    "package.json",
    "package.yaml",
    "package.yml",
];

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Args)]
pub struct InitArgs {
    /// Directory to inspect and write `staged.json` into (defaults to current directory).
    #[arg(long = "dir")]
    pub dir: Option<PathBuf>,

    /// Print the generated `staged.json` to stdout without writing a file.
    #[arg(long = "dry-run", alias = "explain", overrides_with = "no_dry_run")]
    pub dry_run: bool,

    #[arg(long = "no-dry-run", hide = true, overrides_with = "dry_run")]
    pub no_dry_run: bool,

    /// Suppress console output.
    #[arg(short = 'q', long = "quiet", overrides_with = "no_quiet")]
    pub quiet: bool,

    #[arg(long = "no-quiet", hide = true, overrides_with = "quiet")]
    pub no_quiet: bool,

    /// Overwrite an existing `staged.json` or proceed when another `staged` config exists.
    #[arg(long = "force")]
    pub force: bool,

    /// Ignore any existing `lint-staged` config and detect installed tools instead.
    #[arg(long = "from-tools")]
    pub from_tools: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitPlan {
    pub source: String,
    pub rules: Vec<(String, GeneratedRule)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedRule {
    pub files: FilesValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<CommandValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<CommandValue>,
    #[serde(skip_serializing_if = "is_true")]
    pub pass_files: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inputs: Option<FilesValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum FilesValue {
    Single(String),
    Multiple(Vec<String>),
}

impl FilesValue {
    fn from_vec(mut items: Vec<String>) -> Option<Self> {
        match items.len() {
            0 => None,
            1 => Some(Self::Single(items.remove(0))),
            _ => Some(Self::Multiple(items)),
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_true(v: &bool) -> bool {
    *v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum CommandValue {
    Single(String),
    Steps(Vec<StepValue>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum StepValue {
    Command(String),
    Parallel(Vec<String>),
}

impl CommandValue {
    fn from_steps(mut steps: Vec<Vec<String>>) -> Option<Self> {
        steps.retain(|step| !step.is_empty());
        if steps.is_empty() {
            return None;
        }
        if steps.len() == 1 && steps[0].len() == 1 {
            return Some(Self::Single(steps.remove(0).remove(0)));
        }
        let converted = steps
            .into_iter()
            .map(|mut step| {
                if step.len() == 1 {
                    StepValue::Command(step.remove(0))
                } else {
                    StepValue::Parallel(step)
                }
            })
            .collect();
        Some(Self::Steps(converted))
    }

    fn from_specs(steps: &[Vec<CommandSpec>]) -> Option<Self> {
        let strings: Vec<Vec<String>> = steps
            .iter()
            .map(|step| step.iter().map(|c| c.title.trim().to_owned()).collect())
            .collect();
        Self::from_steps(strings)
    }
}

fn emit_init_error(format: OutputFormat, message: &str, warnings: &WarningSink) {
    match format {
        OutputFormat::Text => say!("staged init: {message}"),
        OutputFormat::Github => reporter::github::emit_error("staged init", message),
        OutputFormat::Json => reporter::json::print_error("init", message, &warnings.snapshot()),
    }
}

pub fn run(
    args: &InitArgs,
    fallback_cwd: Option<&Path>,
    dry_run: bool,
    quiet: bool,
    format: OutputFormat,
    warnings: &WarningSink,
) -> ExitCode {
    let dir = match args.dir.as_deref().or(fallback_cwd) {
        Some(path) => path.to_path_buf(),
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(err) => {
                emit_init_error(
                    format,
                    &format!("failed to determine current directory: {err}"),
                    warnings,
                );
                return ExitCode::from(1);
            }
        },
    };
    if !dir.is_dir() {
        emit_init_error(
            format,
            &format!("`{}` is not a directory", dir.display()),
            warnings,
        );
        return ExitCode::from(1);
    }

    if !args.force
        && !dry_run
        && let Some(existing) = find_existing_staged_config(&dir)
    {
        emit_init_error(
            format,
            &format!(
                "`{existing}` already exists (pass `--force` to overwrite or `--dry-run` to preview)."
            ),
            warnings,
        );
        return ExitCode::from(1);
    }

    let plan = match generate_plan(&dir, args.from_tools) {
        Ok(plan) => plan,
        Err(err) => {
            emit_init_error(format, &err, warnings);
            return ExitCode::from(1);
        }
    };
    let rendered = render_staged_json(&plan);
    let dest = dir.join("staged.json");

    if !dry_run && let Err(err) = fs::write(&dest, format!("{rendered}\n")) {
        emit_init_error(
            format,
            &format!("failed to write `{}`: {err}", dest.display()),
            warnings,
        );
        return ExitCode::from(1);
    }

    // `.stagedrc.json` has higher discovery precedence than `staged.json` in `CANDIDATE_FILES`.
    // Warn when `--force` writes `staged.json` beside it so the user knows why `staged.json`
    // would be shadowed until `.stagedrc.json` is removed.
    if !dry_run && args.force && dir.join(".stagedrc.json").is_file() {
        warnings.emit(
            "⚠ `.stagedrc.json` takes precedence over `staged.json` in this directory; remove `.stagedrc.json` so `staged` loads the newly generated `staged.json`.",
        );
    }

    match format {
        OutputFormat::Json => {
            // Serialize ordered rule pairs directly so declaration order is never sorted away by
            // `serde_json::Value`'s `BTreeMap`.
            reporter::json::print_init(
                dry_run,
                &dest.display().to_string(),
                &plan.source,
                &OrderedInitConfig(&plan),
                &warnings.snapshot(),
            );
        }
        OutputFormat::Github => {
            let clean_source = reporter::github::sanitize_single_line(&plan.source);
            let clean_names: Vec<String> = plan
                .rules
                .iter()
                .map(|(name, _)| reporter::github::sanitize_single_line(name))
                .collect();
            if dry_run {
                say_out!(
                    "::group::staged init: preview ({clean_source}, {} rule(s): {})",
                    plan.rules.len(),
                    clean_names.join(", ")
                );
                reporter::github::emit_quoted_block(&rendered);
                say_out!("::endgroup::");
            } else if !quiet {
                let clean_dest =
                    reporter::github::sanitize_single_line(&dest.display().to_string());
                say_out!(
                    "staged init: wrote {clean_dest} ({clean_source}, {} rule(s): {})",
                    plan.rules.len(),
                    clean_names.join(", ")
                );
            }
        }
        OutputFormat::Text => {
            let names: Vec<&str> = plan.rules.iter().map(|(name, _)| name.as_str()).collect();
            if dry_run {
                say_out!("{rendered}");
                if !quiet {
                    say!(
                        "staged init: preview ({}, {} rule(s): {})",
                        plan.source,
                        plan.rules.len(),
                        names.join(", ")
                    );
                }
            } else if !quiet {
                say!(
                    "staged init: wrote {} ({}, {} rule(s): {})",
                    dest.display(),
                    plan.source,
                    plan.rules.len(),
                    names.join(", ")
                );
                say!("Next steps:");
                say!("  staged --dry-run            # preview matched rules");
                say!("  staged                      # run on staged files");
                say!("  staged --check --diff-base  # verify PR changes in CI");
            }
        }
    }
    ExitCode::SUCCESS
}

pub fn generate_plan(dir: &Path, from_tools: bool) -> Result<InitPlan, String> {
    if !from_tools && let Some(plan) = try_migrate_lint_staged(dir)? {
        return Ok(plan);
    }
    detect_tools(dir)
}

fn migration_load_options() -> LoadOptions {
    LoadOptions {
        cancel: CancelToken::new(),
        quiet: true,
        check: false,
        package_types: PackageTypeCache::default(),
        warnings: Arc::new(WarningSink::default()),
    }
}

fn find_existing_staged_config(dir: &Path) -> Option<String> {
    for name in STAGED_CONFIG_FILES {
        if dir.join(name).is_file() {
            return Some((*name).to_owned());
        }
    }
    for name in MANIFEST_FILES {
        let path = dir.join(name);
        if path.is_file() && has_staged_key_in_manifest(&path) {
            return Some(format!("{name} (`staged` key)"));
        }
    }
    None
}

fn try_migrate_lint_staged(dir: &Path) -> Result<Option<InitPlan>, String> {
    let options = migration_load_options();

    for name in LINT_STAGED_CONFIG_FILES {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        match load_for_migration(&path, &options) {
            Ok(MigrationSource::Nothing | MigrationSource::HasStagedKey { lint_staged: None }) => {}
            Ok(
                MigrationSource::HasStagedKey {
                    lint_staged: Some(Ok(rules)),
                }
                | MigrationSource::LintStaged(rules),
            ) => {
                let converted = convert_migration_rules(name, &rules)?;
                if converted.is_empty() {
                    return Err(format!("config `{name}` has no runnable commands"));
                }
                return Ok(Some(InitPlan {
                    source: format!("migrated from {name}"),
                    rules: converted,
                }));
            }
            Ok(MigrationSource::DynamicProgram) => {
                return Err(format!(
                    "found dynamic JS/TS config `{name}`. `staged` runs it directly with no migration needed, or pass `--from-tools` to generate a fresh `staged.json` from installed tools."
                ));
            }
            Ok(MigrationSource::HasStagedKey {
                lint_staged: Some(Err(err)),
            })
            | Err(err) => {
                return Err(format!(
                    "could not migrate `{name}`: {err}. Fix it first or pass `--from-tools`."
                ));
            }
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommandPair {
    FixAndCheck { fix: String, check: String },
    CheckOnly(String),
    FixOnly(String),
}

fn convert_migration_rules(
    source_name: &str,
    migration_rules: &[MigrationRule],
) -> Result<Vec<(String, GeneratedRule)>, String> {
    let mut out = Vec::new();
    let mut used_names = HashSet::new();
    used_names.insert("$schema".to_owned());

    // Reserve all existing named-rule keys first so synthesized glob-rule names never collide.
    for rule in migration_rules {
        if let MigrationRule::Named { name, .. } = rule {
            used_names.insert(name.clone());
        }
    }

    for rule in migration_rules {
        match rule {
            MigrationRule::Named {
                name,
                files,
                fix,
                check,
                pass_files,
                inputs,
            } => {
                let Some(files_val) = FilesValue::from_vec(files.clone()) else {
                    continue;
                };
                // Compute effective `passFiles` across all commands on both `fix` and `check`
                // sides so constant-function JS rules like `check: () => "cmd"` preserve
                // `passFiles: false`, and reject mixed values that one JSON rule cannot express.
                let all_cmds: Vec<&CommandSpec> = fix
                    .iter()
                    .chain(check.iter())
                    .flat_map(|steps| steps.iter().flatten())
                    .collect();
                let effective_pass_files = if all_cmds.is_empty() {
                    *pass_files
                } else {
                    let all_append = all_cmds.iter().all(|c| c.append_files);
                    let all_no_append = all_cmds.iter().all(|c| !c.append_files);
                    if !all_append && !all_no_append {
                        return Err(format!(
                            "rule `{name}` in `{source_name}` mixes file-appending commands with zero-arg function commands, which cannot be represented in a single `staged.json` rule. Keep `{source_name}` as-is (`staged` runs it directly), split it manually, or pass `--from-tools`."
                        ));
                    }
                    all_append
                };
                out.push((
                    name.clone(),
                    GeneratedRule {
                        files: files_val,
                        fix: fix.as_deref().and_then(CommandValue::from_specs),
                        check: check.as_deref().and_then(CommandValue::from_specs),
                        pass_files: effective_pass_files,
                        inputs: FilesValue::from_vec(inputs.clone()),
                    },
                ));
            }
            MigrationRule::LintStaged { glob, steps } => {
                let non_empty: Vec<&[CommandSpec]> = steps
                    .iter()
                    .filter(|step| !step.is_empty())
                    .map(Vec::as_slice)
                    .collect();
                if non_empty.is_empty() {
                    continue;
                }
                let all_append = non_empty
                    .iter()
                    .flat_map(|s| s.iter())
                    .all(|c| c.append_files);
                let all_no_append = non_empty
                    .iter()
                    .flat_map(|s| s.iter())
                    .all(|c| !c.append_files);
                if !all_append && !all_no_append {
                    return Err(format!(
                        "rule `{glob}` in `{source_name}` mixes file-appending commands with zero-arg function commands in one sequence, which cannot preserve step order in `staged.json`. Keep `{source_name}` as-is (`staged` runs it directly), split it manually, or pass `--from-tools`."
                    ));
                }
                let pass_files = all_append;
                let paired_steps: Vec<Vec<CommandPair>> = non_empty
                    .iter()
                    .map(|step| step.iter().map(infer_command_pair).collect())
                    .collect();

                let all_check_only = paired_steps
                    .iter()
                    .flatten()
                    .all(|pair| matches!(pair, CommandPair::CheckOnly(_)));
                let any_fix_only = paired_steps
                    .iter()
                    .flatten()
                    .any(|pair| matches!(pair, CommandPair::FixOnly(_)));

                let (fix, check) = if all_check_only {
                    let check_steps = paired_steps
                        .into_iter()
                        .map(|step| {
                            step.into_iter()
                                .map(|p| match p {
                                    CommandPair::CheckOnly(c) => c,
                                    _ => unreachable!(),
                                })
                                .collect()
                        })
                        .collect();
                    (None, CommandValue::from_steps(check_steps))
                } else if any_fix_only {
                    let fix_steps = paired_steps
                        .into_iter()
                        .map(|step| {
                            step.into_iter()
                                .map(|p| match p {
                                    CommandPair::FixAndCheck { fix, .. }
                                    | CommandPair::CheckOnly(fix)
                                    | CommandPair::FixOnly(fix) => fix,
                                })
                                .collect()
                        })
                        .collect();
                    (CommandValue::from_steps(fix_steps), None)
                } else {
                    let mut fix_steps = Vec::with_capacity(paired_steps.len());
                    let mut check_steps = Vec::with_capacity(paired_steps.len());
                    for step in paired_steps {
                        let mut fs = Vec::with_capacity(step.len());
                        let mut cs = Vec::with_capacity(step.len());
                        for pair in step {
                            match pair {
                                CommandPair::FixAndCheck { fix, check } => {
                                    fs.push(fix);
                                    cs.push(check);
                                }
                                CommandPair::CheckOnly(cmd) => {
                                    fs.push(cmd.clone());
                                    cs.push(cmd);
                                }
                                CommandPair::FixOnly(_) => unreachable!(),
                            }
                        }
                        fix_steps.push(fs);
                        check_steps.push(cs);
                    }
                    (
                        CommandValue::from_steps(fix_steps),
                        CommandValue::from_steps(check_steps),
                    )
                };

                let base_name = derive_rule_name(glob, &non_empty);
                let name = unique_name(&base_name, &mut used_names);
                out.push((
                    name,
                    GeneratedRule {
                        files: FilesValue::Single(glob.clone()),
                        fix,
                        check,
                        pass_files,
                        inputs: None,
                    },
                ));
            }
        }
    }

    Ok(out)
}

fn split_options_and_rest(args: &[String]) -> (&[String], &[String]) {
    if let Some(pos) = args.iter().position(|a| a == "--") {
        (&args[..pos], &args[pos..])
    } else {
        (args, &[])
    }
}

/// Format parsed `(program, args)` back into a command string that round-trips cleanly through
/// `CommandSpec::parse_command_string`. Returns `None` if any token cannot be safely quoted.
fn format_argv_roundtrip(program: &str, args: &[String]) -> Option<String> {
    let mut tokens = Vec::with_capacity(args.len() + 1);
    tokens.push(quote_token(program)?);
    for arg in args {
        tokens.push(quote_token(arg)?);
    }
    let rendered = tokens.join(" ");
    let reparsed = CommandSpec::parse_command_string(&rendered)?;
    if reparsed.program == program && reparsed.args == args {
        Some(rendered)
    } else {
        None
    }
}

fn quote_token(token: &str) -> Option<String> {
    let needs_quotes = token.is_empty()
        || token
            .chars()
            .any(|c| c.is_whitespace() || c == '\'' || c == '"' || c == '\u{feff}');
    if !needs_quotes {
        return Some(token.to_owned());
    }
    if !token.contains('\'') {
        return Some(format!("'{token}'"));
    }
    if !token.contains('"') {
        return Some(format!("\"{token}\""));
    }
    None
}

fn build_check_with_inserted_flag(cmd: &CommandSpec, flag: &str) -> Option<String> {
    let (opts, rest) = split_options_and_rest(&cmd.args);
    let mut new_args = Vec::with_capacity(cmd.args.len() + 1);
    new_args.extend_from_slice(opts);
    new_args.push(flag.to_owned());
    new_args.extend_from_slice(rest);
    format_argv_roundtrip(&cmd.program, &new_args)
}

fn build_check_without_flags(cmd: &CommandSpec, removable: &[&str]) -> Option<String> {
    let (opts, rest) = split_options_and_rest(&cmd.args);
    let mut new_args = Vec::with_capacity(cmd.args.len());
    for arg in opts {
        if !removable.contains(&arg.as_str()) {
            new_args.push(arg.clone());
        }
    }
    new_args.extend_from_slice(rest);
    format_argv_roundtrip(&cmd.program, &new_args)
}

fn build_check_replacing_flags(
    cmd: &CommandSpec,
    targets: &[&str],
    replacement: Option<&str>,
) -> Option<String> {
    let (opts, rest) = split_options_and_rest(&cmd.args);
    let mut new_args = Vec::with_capacity(cmd.args.len());
    let mut replaced = false;
    for arg in opts {
        if targets.contains(&arg.as_str()) {
            if !replaced && let Some(rep) = replacement {
                new_args.push(rep.to_owned());
                replaced = true;
            }
        } else {
            new_args.push(arg.clone());
        }
    }
    new_args.extend_from_slice(rest);
    format_argv_roundtrip(&cmd.program, &new_args)
}

fn infer_command_pair(cmd: &CommandSpec) -> CommandPair {
    let title = cmd.title.trim().to_owned();
    let bin = program_basename(&cmd.program);
    let (opts, rest) = split_options_and_rest(&cmd.args);

    match bin.as_str() {
        "oxfmt" => {
            if opts
                .iter()
                .any(|a| a == "--check" || a == "--list-different")
            {
                CommandPair::CheckOnly(title)
            } else if opts
                .iter()
                .any(|a| a.starts_with("--check=") || a.starts_with("--write"))
            {
                CommandPair::FixOnly(title)
            } else if let Some(check) = build_check_with_inserted_flag(cmd, "--check") {
                CommandPair::FixAndCheck { fix: title, check }
            } else {
                CommandPair::FixOnly(title)
            }
        }
        "rustfmt" => {
            if opts
                .iter()
                .any(|a| a == "--emit" || a.starts_with("--emit="))
            {
                CommandPair::FixOnly(title)
            } else if opts.iter().any(|a| a == "--check") {
                CommandPair::CheckOnly(title)
            } else if let Some(check) = build_check_with_inserted_flag(cmd, "--check") {
                CommandPair::FixAndCheck { fix: title, check }
            } else {
                CommandPair::FixOnly(title)
            }
        }
        "prettier" => {
            let write_flags = ["--write", "-w", "--write=true"];
            let has_unknown_write = opts
                .iter()
                .any(|a| a.starts_with("--write=") && !write_flags.contains(&a.as_str()));
            if has_unknown_write {
                return CommandPair::FixOnly(title);
            }
            let has_write = opts.iter().any(|a| write_flags.contains(&a.as_str()));
            let has_check = opts
                .iter()
                .any(|a| a == "--check" || a == "-c" || a == "--list-different" || a == "-l");
            if has_write {
                let rep = (!has_check).then_some("--check");
                if let Some(check) = build_check_replacing_flags(cmd, &write_flags, rep) {
                    CommandPair::FixAndCheck { fix: title, check }
                } else {
                    CommandPair::FixOnly(title)
                }
            } else if has_check {
                CommandPair::CheckOnly(title)
            } else {
                CommandPair::FixOnly(title)
            }
        }
        "biome" => {
            let sub = opts.first().map(String::as_str);
            if !matches!(sub, Some("check" | "format" | "lint")) {
                return CommandPair::FixOnly(title);
            }
            let sub_opts = &opts[1..];
            let write_flags = [
                "--write",
                "--write=true",
                "--fix",
                "--fix=true",
                "--apply",
                "--apply-unsafe",
                "--unsafe",
                "--unsafe=true",
            ];
            let has_unknown_mutator = sub_opts.iter().any(|a| {
                (a.starts_with("--write")
                    || a.starts_with("--fix")
                    || a.starts_with("--apply")
                    || a.starts_with("--unsafe"))
                    && !write_flags.contains(&a.as_str())
            });
            if has_unknown_mutator {
                return CommandPair::FixOnly(title);
            }
            if sub_opts.iter().any(|a| write_flags.contains(&a.as_str())) {
                if let Some(check) = build_check_without_flags(cmd, &write_flags) {
                    CommandPair::FixAndCheck { fix: title, check }
                } else {
                    CommandPair::FixOnly(title)
                }
            } else {
                CommandPair::CheckOnly(title)
            }
        }
        "oxlint" | "eslint" | "stylelint" => {
            let fix_flags = [
                "--fix",
                "--fix=true",
                "--fix-suggestions",
                "--fix-dangerously",
            ];
            let has_fix_dry_run = bin == "eslint" && opts.iter().any(|a| a == "--fix-dry-run");
            let has_unknown_fix = opts.iter().any(|a| {
                a.starts_with("--fix")
                    && !fix_flags.contains(&a.as_str())
                    && !(bin == "eslint" && a == "--fix-dry-run")
            });
            if has_unknown_fix {
                return CommandPair::FixOnly(title);
            }
            let has_mutating_fix = opts.iter().any(|a| fix_flags.contains(&a.as_str()));
            if has_mutating_fix && has_fix_dry_run {
                CommandPair::FixOnly(title)
            } else if has_mutating_fix {
                if let Some(check) = build_check_without_flags(cmd, &fix_flags) {
                    CommandPair::FixAndCheck { fix: title, check }
                } else {
                    CommandPair::FixOnly(title)
                }
            } else {
                CommandPair::CheckOnly(title)
            }
        }
        "ruff" => match opts.first().map(String::as_str) {
            Some("format") => {
                let sub_opts = &opts[1..];
                if sub_opts.iter().any(|a| a == "--check" || a == "--diff") {
                    CommandPair::CheckOnly(title)
                } else if let Some(check) = build_check_with_inserted_flag(cmd, "--check") {
                    CommandPair::FixAndCheck { fix: title, check }
                } else {
                    CommandPair::FixOnly(title)
                }
            }
            Some("check") => infer_ruff_check(cmd, &opts[1..], title),
            _ => CommandPair::FixOnly(title),
        },
        "tsc" => {
            if tsc_has_effective_no_emit(opts) {
                CommandPair::CheckOnly(title)
            } else {
                CommandPair::FixOnly(title)
            }
        }
        "vitest" | "jest" | "pytest" => {
            if opts
                .iter()
                .any(|a| a == "-u" || a == "--updateSnapshot" || a == "--update")
            {
                CommandPair::FixOnly(title)
            } else {
                CommandPair::CheckOnly(title)
            }
        }
        "shfmt" => infer_shfmt(cmd, opts, title),
        "taplo" => match opts.first().map(String::as_str) {
            Some("fmt" | "format") => {
                let sub_opts = &opts[1..];
                if sub_opts.iter().any(|a| a.starts_with("--check=")) {
                    CommandPair::FixOnly(title)
                } else if sub_opts.iter().any(|a| a == "--check") {
                    CommandPair::CheckOnly(title)
                } else if sub_opts.iter().any(|a| a == "--diff") {
                    // `taplo fmt --diff` prints a diff without guaranteeing a non-zero exit code.
                    CommandPair::FixOnly(title)
                } else if let Some(check) = build_check_with_inserted_flag(cmd, "--check") {
                    CommandPair::FixAndCheck { fix: title, check }
                } else {
                    CommandPair::FixOnly(title)
                }
            }
            Some("check" | "lint") => CommandPair::CheckOnly(title),
            _ => CommandPair::FixOnly(title),
        },
        "dprint" => match opts.first().map(String::as_str) {
            Some("fmt") => {
                let sub_opts = &opts[1..];
                let has_fmt_only = sub_opts.iter().any(|a| {
                    matches!(
                        a.as_str(),
                        "--diff"
                            | "--stdin"
                            | "--skip-stable-format"
                            | "--fail-on-change"
                            | "--lines"
                            | "--help"
                            | "-h"
                            | "--version"
                            | "-V"
                    ) || a.starts_with("--stdin=")
                        || a.starts_with("--lines=")
                });
                if has_fmt_only {
                    // `dprint fmt --diff` exits 0 on unformatted files; the other flags are
                    // rejected by `dprint check` or return without checking.
                    CommandPair::FixOnly(title)
                } else {
                    let mut new_args = cmd.args.clone();
                    "check".clone_into(&mut new_args[0]);
                    if let Some(check) = format_argv_roundtrip(&cmd.program, &new_args) {
                        CommandPair::FixAndCheck { fix: title, check }
                    } else {
                        CommandPair::FixOnly(title)
                    }
                }
            }
            Some("check") => CommandPair::CheckOnly(title),
            _ => CommandPair::FixOnly(title),
        },
        "black" => {
            if opts
                .iter()
                .any(|a| matches!(a.as_str(), "--version" | "-h" | "--help"))
            {
                CommandPair::FixOnly(title)
            } else if opts.iter().any(|a| a == "--check") {
                CommandPair::CheckOnly(title)
            } else if opts.iter().any(|a| a == "--diff") {
                // `black --diff` without `--check` exits 0 even when formatting differs.
                CommandPair::FixOnly(title)
            } else if let Some(check) = build_check_with_inserted_flag(cmd, "--check") {
                CommandPair::FixAndCheck { fix: title, check }
            } else {
                CommandPair::FixOnly(title)
            }
        }
        "isort" => {
            if opts.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--show-files" | "--show-config" | "--version" | "-V" | "-h" | "--help"
                )
            }) {
                CommandPair::FixOnly(title)
            } else if opts
                .iter()
                .any(|a| a == "--check" || a == "--check-only" || a == "-c")
            {
                CommandPair::CheckOnly(title)
            } else if opts.iter().any(|a| a == "--diff") {
                // `isort --diff` without `--check-only` exits 0 even when imports are unsorted.
                CommandPair::FixOnly(title)
            } else if let Some(check) = build_check_with_inserted_flag(cmd, "--check-only") {
                CommandPair::FixAndCheck { fix: title, check }
            } else {
                CommandPair::FixOnly(title)
            }
        }
        "golangci-lint" => match opts.first().map(String::as_str) {
            Some("run") => infer_golangci_lint_run(cmd, &opts[1..], title),
            _ => CommandPair::FixOnly(title),
        },
        "go" => match opts.first().map(String::as_str) {
            Some("vet") => infer_go_vet(cmd, &opts[1..], title),
            Some("test") => infer_go_test(&opts[1..], title),
            _ => CommandPair::FixOnly(title),
        },
        "cargo" => match opts.first().map(String::as_str) {
            Some("clippy" | "check" | "test") => {
                if opts.iter().any(|a| a.starts_with("--fix")) {
                    CommandPair::FixOnly(title)
                } else {
                    CommandPair::CheckOnly(title)
                }
            }
            Some("fmt") => {
                let has_check =
                    opts.iter().any(|a| a == "--check") || rest.iter().any(|a| a == "--check");
                if has_check {
                    CommandPair::CheckOnly(title)
                } else {
                    let mut new_args = cmd.args.clone();
                    if rest.is_empty() {
                        new_args.push("--".to_owned());
                    }
                    new_args.push("--check".to_owned());
                    if let Some(check) = format_argv_roundtrip(&cmd.program, &new_args) {
                        CommandPair::FixAndCheck { fix: title, check }
                    } else {
                        CommandPair::FixOnly(title)
                    }
                }
            }
            _ => CommandPair::FixOnly(title),
        },
        _ => CommandPair::FixOnly(title),
    }
}

fn program_basename(program: &str) -> String {
    let name = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    let lower = name.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat"] {
        if let Some(stripped) = lower.strip_suffix(ext) {
            return stripped.to_owned();
        }
    }
    lower
}

fn derive_rule_name(glob: &str, steps: &[&[CommandSpec]]) -> String {
    let flat: Vec<&CommandSpec> = steps.iter().flat_map(|s| s.iter()).collect();
    if let [only] = flat.as_slice() {
        let bin = program_basename(&only.program);
        let mapped = match bin.as_str() {
            "oxfmt" | "prettier" | "rustfmt" | "gofmt" | "black" | "isort" | "shfmt" | "dprint" => {
                "format"
            }
            "oxlint" | "eslint" | "stylelint" | "golangci-lint" => "lint",
            "biome" => "biome",
            "tsc" => "types",
            "ruff" => match only.args.first().map(String::as_str) {
                Some("format") => "format",
                Some("check") => "lint",
                _ => "ruff",
            },
            "taplo" => match only.args.first().map(String::as_str) {
                Some("fmt" | "format") => "format",
                Some("check" | "lint") => "lint",
                _ => "taplo",
            },
            "go" => match only.args.first().map(String::as_str) {
                Some("vet") => "vet",
                Some("test") => "test",
                Some("fmt") => "format",
                _ => "go",
            },
            "cargo" => match only.args.first().map(String::as_str) {
                Some("clippy") => "clippy",
                Some("fmt") => "format",
                Some("test") => "test",
                _ => "cargo",
            },
            other => other,
        };
        let clean = sanitize_identifier(mapped);
        if !clean.is_empty() {
            return clean;
        }
    }

    let from_glob = sanitize_identifier(glob);
    if !from_glob.is_empty() {
        return from_glob;
    }
    if let Some(first) = flat.first() {
        let clean = sanitize_identifier(&program_basename(&first.program));
        if !clean.is_empty() {
            return clean;
        }
    }
    "task".to_owned()
}

fn sanitize_identifier(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn unique_name(base: &str, used: &mut HashSet<String>) -> String {
    let base = if base.is_empty() { "task" } else { base };
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut idx = 2usize;
    loop {
        let candidate = format!("{base}-{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}

fn cargo_is_workspace(dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(dir.join("Cargo.toml")) else {
        return false;
    };
    text.parse::<toml::Table>()
        .is_ok_and(|table| table.contains_key("workspace"))
}

fn pyproject_has_ruff(dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(dir.join("pyproject.toml")) else {
        return false;
    };
    text.parse::<toml::Table>().is_ok_and(|table| {
        table
            .get("tool")
            .and_then(toml::Value::as_table)
            .is_some_and(|tool| tool.contains_key("ruff"))
    })
}

fn has_any_file(dir: &Path, names: &[&str]) -> bool {
    names.iter().any(|name| dir.join(name).is_file())
}

fn detect_tools(dir: &Path) -> Result<InitPlan, String> {
    let pkg_deps = read_package_json_deps(dir);
    let has_tool = |pkg: &str, bin: &str| -> bool {
        pkg_deps.contains(pkg)
            || dir.join("node_modules/.bin").join(bin).exists()
            || dir
                .join("node_modules/.bin")
                .join(format!("{bin}.cmd"))
                .exists()
    };

    let has_biome = has_tool("@biomejs/biome", "biome");
    let has_oxfmt = has_tool("oxfmt", "oxfmt");
    let has_prettier = has_tool("prettier", "prettier");
    let has_oxlint = has_tool("oxlint", "oxlint");
    let has_eslint = has_tool("eslint", "eslint");
    let has_ts = has_tool("typescript", "tsc") && dir.join("tsconfig.json").is_file();
    let has_cargo = dir.join("Cargo.toml").is_file();
    let has_ruff = has_any_file(dir, &["ruff.toml", ".ruff.toml"]) || pyproject_has_ruff(dir);
    let has_go = dir.join("go.mod").is_file();
    let has_golangci_lint = has_go
        && has_any_file(
            dir,
            &[
                ".golangci.yml",
                ".golangci.yaml",
                ".golangci.toml",
                ".golangci.json",
            ],
        );
    let has_taplo = has_any_file(dir, &["taplo.toml", ".taplo.toml"]);
    let has_dprint = has_any_file(
        dir,
        &[
            "dprint.json",
            "dprint.jsonc",
            ".dprint.json",
            ".dprint.jsonc",
        ],
    );

    let mut rules: Vec<(String, GeneratedRule)> = Vec::new();
    let mut used = HashSet::new();
    used.insert("$schema".to_owned());
    let mut detected = Vec::new();

    if has_biome {
        detected.push("biome");
        rules.push((
            unique_name("biome", &mut used),
            GeneratedRule {
                files: FilesValue::Single(
                    "*.{js,jsx,ts,tsx,mjs,cjs,mts,cts,json,jsonc,css}".to_owned(),
                ),
                fix: Some(CommandValue::Single("biome check --write".to_owned())),
                check: Some(CommandValue::Single("biome check".to_owned())),
                pass_files: true,
                inputs: None,
            },
        ));
    }

    // Emit JS/TS linters before formatters so lint autofixes are formatted cleanly in the same
    // pre-commit run rather than failing a subsequent `--check` format pass.
    if has_oxlint {
        detected.push("oxlint");
        rules.push((
            unique_name("lint", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.{js,jsx,ts,tsx,mjs,cjs,mts,cts}".to_owned()),
                fix: Some(CommandValue::Single("oxlint --fix".to_owned())),
                check: Some(CommandValue::Single("oxlint".to_owned())),
                pass_files: true,
                inputs: None,
            },
        ));
    }

    if has_eslint {
        detected.push("eslint");
        let name = if has_oxlint || has_biome {
            "eslint"
        } else {
            "lint"
        };
        rules.push((
            unique_name(name, &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.{js,jsx,ts,tsx,mjs,cjs,mts,cts}".to_owned()),
                fix: Some(CommandValue::Single("eslint --fix".to_owned())),
                check: Some(CommandValue::Single("eslint".to_owned())),
                pass_files: true,
                inputs: None,
            },
        ));
    }

    if has_oxfmt {
        detected.push("oxfmt");
        rules.push((
            unique_name("format", &mut used),
            GeneratedRule {
                files: FilesValue::Single(
                    "*.{js,jsx,ts,tsx,mjs,cjs,mts,cts,json,md,yaml,yml,css,html}".to_owned(),
                ),
                fix: Some(CommandValue::Single("oxfmt".to_owned())),
                check: Some(CommandValue::Single("oxfmt --check".to_owned())),
                pass_files: true,
                inputs: None,
            },
        ));
    } else if has_prettier && !has_biome {
        detected.push("prettier");
        rules.push((
            unique_name("format", &mut used),
            GeneratedRule {
                files: FilesValue::Single(
                    "*.{js,jsx,ts,tsx,mjs,cjs,mts,cts,json,md,yaml,yml,css,html}".to_owned(),
                ),
                fix: Some(CommandValue::Single("prettier --write".to_owned())),
                check: Some(CommandValue::Single("prettier --check".to_owned())),
                pass_files: true,
                inputs: None,
            },
        ));
    }

    if has_ts {
        detected.push("typescript");
        rules.push((
            unique_name("types", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.{ts,tsx,mts,cts}".to_owned()),
                fix: None,
                check: Some(CommandValue::Single("tsc --noEmit".to_owned())),
                pass_files: false,
                inputs: None,
            },
        ));
    }

    if has_cargo {
        detected.push("cargo");
        let is_workspace = cargo_is_workspace(dir);
        // Generate check-only Cargo rules: `cargo fmt` without file scoping rewrites every
        // unformatted Rust file in the crate/workspace, which would stage unrelated unstaged
        // drafts during a pre-commit hook.
        let (fmt_check, clippy_check) = if is_workspace {
            (
                "cargo fmt --all -- --check",
                "cargo clippy --workspace --all-targets -- -D warnings",
            )
        } else {
            (
                "cargo fmt -- --check",
                "cargo clippy --all-targets -- -D warnings",
            )
        };
        rules.push((
            unique_name("rustfmt", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.rs".to_owned()),
                fix: None,
                check: Some(CommandValue::Single(fmt_check.to_owned())),
                pass_files: false,
                inputs: None,
            },
        ));
        rules.push((
            unique_name("clippy", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.rs".to_owned()),
                fix: None,
                check: Some(CommandValue::Single(clippy_check.to_owned())),
                pass_files: false,
                inputs: None,
            },
        ));
    }

    if has_ruff {
        detected.push("ruff");
        // Emit lint fixes before formatting so removing imports or rewriting statements does not
        // leave unformatted blank lines that fail `ruff format --check`.
        rules.push((
            unique_name("ruff", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.{py,pyi}".to_owned()),
                fix: Some(CommandValue::Single("ruff check --fix".to_owned())),
                check: Some(CommandValue::Single(
                    "ruff check --no-fix --no-fix-only".to_owned(),
                )),
                pass_files: true,
                inputs: None,
            },
        ));
        rules.push((
            unique_name("ruff-format", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.{py,pyi}".to_owned()),
                fix: Some(CommandValue::Single("ruff format".to_owned())),
                check: Some(CommandValue::Single("ruff format --check".to_owned())),
                pass_files: true,
                inputs: None,
            },
        ));
    }

    if has_go {
        detected.push("go");
        rules.push((
            unique_name("go-vet", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.go".to_owned()),
                fix: None,
                check: Some(CommandValue::Single("go vet ./...".to_owned())),
                pass_files: false,
                inputs: None,
            },
        ));
    }

    if has_golangci_lint {
        detected.push("golangci-lint");
        rules.push((
            unique_name("golangci-lint", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.go".to_owned()),
                fix: None,
                check: Some(CommandValue::Single(
                    "golangci-lint run --fix=false --issues-exit-code=1".to_owned(),
                )),
                pass_files: false,
                inputs: None,
            },
        ));
    }

    if has_taplo {
        detected.push("taplo");
        // Check-only without file args: `taplo fmt` interprets file arguments as globs (so a
        // staged path containing `[` or `*` can match unrelated unstaged files), and unscoped
        // `taplo fmt` would rewrite unrelated unstaged TOML files.
        rules.push((
            unique_name("taplo", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.toml".to_owned()),
                fix: None,
                check: Some(CommandValue::Single("taplo fmt --check".to_owned())),
                pass_files: false,
                inputs: None,
            },
        ));
    }

    if has_dprint {
        detected.push("dprint");
        // Check-only without file args: dprint errors on files outside its configured plugins,
        // and unscoped `dprint fmt` would rewrite unrelated unstaged files.
        rules.push((
            unique_name("dprint", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*".to_owned()),
                fix: None,
                check: Some(CommandValue::Single("dprint check".to_owned())),
                pass_files: false,
                inputs: None,
            },
        ));
    }

    if rules.is_empty() {
        return Err(format!(
            "could not detect a lint-staged config or supported tools (oxfmt, oxlint, biome, prettier, eslint, typescript, Cargo.toml, ruff, go.mod, golangci-lint, taplo, dprint) in `{}`. Create `staged.json` manually.",
            dir.display()
        ));
    }

    Ok(InitPlan {
        source: format!("detected {}", detected.join(", ")),
        rules,
    })
}

fn read_package_json_deps(dir: &Path) -> HashSet<String> {
    let mut deps = HashSet::new();
    let Ok(text) = fs::read_to_string(dir.join("package.json")) else {
        return deps;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return deps;
    };
    for section in ["dependencies", "devDependencies", "peerDependencies"] {
        if let Some(map) = json.get(section).and_then(serde_json::Value::as_object) {
            deps.extend(map.keys().cloned());
        }
    }
    deps
}

/// Serializer that writes `$schema` first followed by rules in exact declaration order.
struct OrderedInitConfig<'a>(&'a InitPlan);

impl Serialize for OrderedInitConfig<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.rules.len() + 1))?;
        map.serialize_entry("$schema", SCHEMA_URL)?;
        for (name, rule) in &self.0.rules {
            map.serialize_entry(name, rule)?;
        }
        map.end()
    }
}

/// Emit 2-space pretty JSON with `$schema` first and exact rule insertion order preserved.
pub fn render_staged_json(plan: &InitPlan) -> String {
    let mut out = String::from("{\n");
    let schema_val = serde_json::to_string(SCHEMA_URL).expect("serialize schema url");
    let _ = write!(out, "  \"$schema\": {schema_val}");
    for (name, rule) in &plan.rules {
        let key = serde_json::to_string(name).expect("serialize rule key");
        let val = serde_json::to_string_pretty(rule).expect("serialize rule body");
        let indented = val.replace('\n', "\n  ");
        let _ = write!(out, ",\n  {key}: {indented}");
    }
    out.push_str("\n}");
    out
}

/// TypeScript accepts `--noEmit false` / `--noEmit=false` (which still emit files) and `-b` /
/// `--build` (which write `.tsbuildinfo` / outputs). Only treat `tsc` as read-only when
/// `--noEmit` is effectively enabled and build mode is absent.
fn tsc_has_effective_no_emit(opts: &[String]) -> bool {
    let mut no_emit = false;
    let mut i = 0usize;
    while i < opts.len() {
        let arg = opts[i].as_str();
        if arg == "-b" || arg == "--build" {
            return false;
        }
        if arg.eq_ignore_ascii_case("--noEmit") {
            if let Some(next) = opts.get(i + 1)
                && !next.starts_with('-')
            {
                if next.eq_ignore_ascii_case("true") {
                    no_emit = true;
                    i += 2;
                    continue;
                }
                if next.eq_ignore_ascii_case("false") {
                    no_emit = false;
                    i += 2;
                    continue;
                }
                return false;
            }
            no_emit = true;
        } else if let Some((flag, val)) = arg.split_once('=')
            && flag.eq_ignore_ascii_case("--noEmit")
        {
            if val.eq_ignore_ascii_case("true") {
                no_emit = true;
            } else if val.eq_ignore_ascii_case("false") {
                no_emit = false;
            } else {
                return false;
            }
        }
        i += 1;
    }
    no_emit
}

fn parse_go_bool_value(val: &str) -> Option<bool> {
    match val {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

enum GoBoolFlag {
    NotMatched,
    Valid(bool),
    Invalid,
}

/// Match a Go `flag` boolean option (accepting single or double dash and optional `=value`).
fn parse_go_bool_flag(arg: &str, short: Option<&str>, long: &str) -> GoBoolFlag {
    let Some(stripped) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
        return GoBoolFlag::NotMatched;
    };
    let (name, val) = match stripped.split_once('=') {
        Some((name, val)) => (name, Some(val)),
        None => (stripped, None),
    };
    if name != long && short != Some(name) {
        return GoBoolFlag::NotMatched;
    }
    match val {
        None => GoBoolFlag::Valid(true),
        Some(v) => parse_go_bool_value(v).map_or(GoBoolFlag::Invalid, GoBoolFlag::Valid),
    }
}

/// `ruff check` can mutate files when `fix = true` or `fix-only = true` is set in `ruff.toml` or
/// `pyproject.toml`. A read-only check must disable both `--fix` and `--fix-only`.
fn infer_ruff_check(cmd: &CommandSpec, sub_opts: &[String], title: String) -> CommandPair {
    let mut effective_fix: Option<bool> = None;
    let mut effective_fix_only: Option<bool> = None;
    let mut effective_unsafe = false;
    let mut strip_indices = HashSet::new();
    let mut first_fix_pos: Option<usize> = None;

    for (idx, arg) in sub_opts.iter().enumerate() {
        let lower = arg.to_ascii_lowercase();
        let recognized = match lower.as_str() {
            "--fix" | "--fix=true" => {
                effective_fix = Some(true);
                true
            }
            "--no-fix" | "--fix=false" => {
                effective_fix = Some(false);
                true
            }
            "--fix-only" | "--fix-only=true" => {
                effective_fix_only = Some(true);
                true
            }
            "--no-fix-only" | "--fix-only=false" => {
                effective_fix_only = Some(false);
                true
            }
            "--unsafe-fixes" | "--unsafe-fixes=true" => {
                effective_unsafe = true;
                true
            }
            "--no-unsafe-fixes" | "--unsafe-fixes=false" => {
                effective_unsafe = false;
                true
            }
            _ => {
                if lower.starts_with("--fix")
                    || lower.starts_with("--no-fix")
                    || lower.starts_with("--unsafe-fixes")
                    || lower.starts_with("--no-unsafe-fixes")
                {
                    return CommandPair::FixOnly(title);
                }
                false
            }
        };
        if recognized {
            strip_indices.insert(idx);
            if first_fix_pos.is_none() {
                first_fix_pos = Some(idx);
            }
        }
    }

    if effective_fix == Some(false) && effective_fix_only == Some(false) && !effective_unsafe {
        return CommandPair::CheckOnly(title);
    }
    if effective_fix == Some(true) || effective_fix_only == Some(true) || effective_unsafe {
        let (opts, rest) = split_options_and_rest(&cmd.args);
        let mut new_args = Vec::with_capacity(cmd.args.len() + 2);
        new_args.push(opts[0].clone());
        let mut inserted = false;
        for (idx, arg) in opts[1..].iter().enumerate() {
            if strip_indices.contains(&idx) {
                if !inserted && first_fix_pos == Some(idx) {
                    new_args.push("--no-fix".to_owned());
                    new_args.push("--no-fix-only".to_owned());
                    inserted = true;
                }
            } else {
                new_args.push(arg.clone());
            }
        }
        if !inserted {
            new_args.push("--no-fix".to_owned());
            new_args.push("--no-fix-only".to_owned());
        }
        new_args.extend_from_slice(rest);
        if let Some(check) = format_argv_roundtrip(&cmd.program, &new_args) {
            return CommandPair::FixAndCheck { fix: title, check };
        }
    }
    CommandPair::FixOnly(title)
}

/// `shfmt` uses Go's `flag` package: single or double dashes work for `-w`/`--write` and
/// `-d`/`--diff`, explicit `=false` overrides earlier flags, and `-w` writes even when `-d` is
/// also set.
fn infer_shfmt(cmd: &CommandSpec, opts: &[String], title: String) -> CommandPair {
    let mut effective_write = false;
    let mut effective_diff = false;
    let mut strip_indices = HashSet::new();
    let mut first_write_pos: Option<usize> = None;

    let mut i = 0usize;
    while i < opts.len() {
        let arg = opts[i].as_str();
        // Informational modes exit 0 without checking files.
        if matches!(
            arg,
            "-version" | "--version" | "-h" | "--h" | "-help" | "--help"
        ) {
            return CommandPair::FixOnly(title);
        }
        // Skip option values for shfmt flags that take a separate argument.
        if matches!(
            arg,
            "-i" | "--i"
                | "-indent"
                | "--indent"
                | "-ln"
                | "--ln"
                | "-language-dialect"
                | "--language-dialect"
                | "-filename"
                | "--filename"
        ) {
            i += 2;
            continue;
        }
        match parse_go_bool_flag(arg, Some("w"), "write") {
            GoBoolFlag::Valid(val) => {
                effective_write = val;
                strip_indices.insert(i);
                if val && first_write_pos.is_none() {
                    first_write_pos = Some(i);
                }
                i += 1;
                continue;
            }
            GoBoolFlag::Invalid => return CommandPair::FixOnly(title),
            GoBoolFlag::NotMatched => {}
        }
        match parse_go_bool_flag(arg, Some("d"), "diff") {
            GoBoolFlag::Valid(val) => {
                effective_diff = val;
                strip_indices.insert(i);
                i += 1;
                continue;
            }
            GoBoolFlag::Invalid => return CommandPair::FixOnly(title),
            GoBoolFlag::NotMatched => {}
        }
        // Reject unknown bundled short flags containing `w` or `d` (for example `-sw`).
        if arg.starts_with('-')
            && !arg.starts_with("--")
            && arg.len() > 2
            && !matches!(
                arg.split_once('=').map_or(arg, |(name, _)| name),
                "-find"
                    | "-indent"
                    | "-language-dialect"
                    | "-filename"
                    | "-bn"
                    | "-ci"
                    | "-sr"
                    | "-kp"
                    | "-fn"
                    | "-ln"
                    | "-mn"
                    | "-tojson"
                    | "-apply-ignore"
            )
            && (arg.contains('w') || arg.contains('d'))
        {
            return CommandPair::FixOnly(title);
        }
        i += 1;
    }

    if effective_write {
        let (all_opts, rest) = split_options_and_rest(&cmd.args);
        let mut new_args = Vec::with_capacity(cmd.args.len() + 1);
        let mut inserted = false;
        for (idx, arg) in all_opts.iter().enumerate() {
            if strip_indices.contains(&idx) {
                if !inserted && first_write_pos == Some(idx) {
                    new_args.push("-d".to_owned());
                    inserted = true;
                }
            } else {
                new_args.push(arg.clone());
            }
        }
        if !inserted {
            new_args.push("-d".to_owned());
        }
        new_args.extend_from_slice(rest);
        if let Some(check) = format_argv_roundtrip(&cmd.program, &new_args) {
            return CommandPair::FixAndCheck { fix: title, check };
        }
        return CommandPair::FixOnly(title);
    }

    if effective_diff {
        CommandPair::CheckOnly(title)
    } else {
        CommandPair::FixOnly(title)
    }
}

/// `golangci-lint run` binds `--fix` and `--issues-exit-code` through pflag (later occurrences
/// override earlier ones), can inherit `issues.fix: true` or `run.issues-exit-code: 0` from
/// `.golangci.yml`, and can write report or profile files via output flags.
fn infer_golangci_lint_run(cmd: &CommandSpec, sub_opts: &[String], title: String) -> CommandPair {
    let mut effective_fix: Option<bool> = None;
    let mut issues_exit_code: Option<i32> = None;
    let mut fix_indices = HashSet::new();
    let mut exit_code_indices = HashSet::new();
    let mut first_fix_pos: Option<usize> = None;
    let mut prev_could_consume_next = false;

    let mut i = 0usize;
    while i < sub_opts.len() {
        let arg = sub_opts[i].as_str();
        if matches!(arg, "-h" | "--help" | "--version") {
            return CommandPair::FixOnly(title);
        }
        if let Some(rest) = arg.strip_prefix("--fix") {
            if prev_could_consume_next {
                return CommandPair::FixOnly(title);
            }
            let val = match rest {
                "" => Some(true),
                s if s.starts_with('=') => parse_go_bool_value(&s[1..]),
                _ => return CommandPair::FixOnly(title),
            };
            let Some(val) = val else {
                return CommandPair::FixOnly(title);
            };
            effective_fix = Some(val);
            fix_indices.insert(i);
            if first_fix_pos.is_none() {
                first_fix_pos = Some(i);
            }
            i += 1;
            continue;
        }
        if arg == "--issues-exit-code" {
            if prev_could_consume_next {
                return CommandPair::FixOnly(title);
            }
            let Some(next) = sub_opts.get(i + 1) else {
                return CommandPair::FixOnly(title);
            };
            let Ok(code) = next.parse::<i32>() else {
                return CommandPair::FixOnly(title);
            };
            issues_exit_code = Some(code);
            exit_code_indices.insert(i);
            exit_code_indices.insert(i + 1);
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--issues-exit-code=") {
            if prev_could_consume_next {
                return CommandPair::FixOnly(title);
            }
            let Ok(code) = val.parse::<i32>() else {
                return CommandPair::FixOnly(title);
            };
            issues_exit_code = Some(code);
            exit_code_indices.insert(i);
            i += 1;
            continue;
        }
        if arg.starts_with("--issues-exit-code") {
            return CommandPair::FixOnly(title);
        }
        // Reject flags that write reports or profiles to disk during `--check`.
        if arg.starts_with("--cpu-profile-path")
            || arg.starts_with("--mem-profile-path")
            || arg.starts_with("--trace-path")
        {
            return CommandPair::FixOnly(title);
        }
        if arg.starts_with("--output.") {
            let (flag_name, eq_val) = match arg.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (arg, None),
            };
            if flag_name.rsplit('.').next() == Some("path") {
                let dest = if let Some(v) = eq_val {
                    v
                } else if let Some(next) = sub_opts.get(i + 1) {
                    next.as_str()
                } else {
                    return CommandPair::FixOnly(title);
                };
                if !matches!(dest, "stdout" | "stderr") {
                    return CommandPair::FixOnly(title);
                }
                prev_could_consume_next = false;
                i += if eq_val.is_some() { 1 } else { 2 };
                continue;
            }
        }
        if arg == "--out-format" || arg.starts_with("--out-format=") {
            let (val, step) = if let Some(v) = arg.strip_prefix("--out-format=") {
                (v, 1)
            } else if let Some(next) = sub_opts.get(i + 1) {
                (next.as_str(), 2)
            } else {
                return CommandPair::FixOnly(title);
            };
            let writes_file = val.split(',').any(|spec| {
                spec.split_once(':')
                    .is_some_and(|(_, dest)| !matches!(dest, "stdout" | "stderr"))
            });
            if writes_file {
                return CommandPair::FixOnly(title);
            }
            prev_could_consume_next = false;
            i += step;
            continue;
        }
        // Track whether an arbitrary bare flag could consume the next token as its string value
        // (for example `--path-prefix --fix --fix`), so we never misparse its argument as `--fix`.
        if arg.starts_with('-') && !arg.contains('=') {
            let is_known_bool = matches!(
                arg,
                "-v" | "--verbose"
                    | "--new"
                    | "--whole-files"
                    | "--fast-only"
                    | "--fast"
                    | "--no-config"
                    | "--allow-parallel-runners"
                    | "--allow-serial-runners"
                    | "--show-stats"
                    | "--tests"
                    | "--issues-exit-code"
            );
            prev_could_consume_next = !is_known_bool;
        } else {
            prev_could_consume_next = false;
        }
        i += 1;
    }

    let build_normalized_check =
        |strip_exit_code: bool, append_exit_code: bool| -> Option<String> {
            let (opts, rest) = split_options_and_rest(&cmd.args);
            let mut new_args = Vec::with_capacity(cmd.args.len() + 2);
            new_args.push(opts[0].clone());
            let mut inserted_fix = false;
            for (idx, arg) in opts[1..].iter().enumerate() {
                if fix_indices.contains(&idx) {
                    if !inserted_fix && first_fix_pos == Some(idx) {
                        new_args.push("--fix=false".to_owned());
                        inserted_fix = true;
                    }
                } else if !(strip_exit_code && exit_code_indices.contains(&idx)) {
                    new_args.push(arg.clone());
                }
            }
            if !inserted_fix {
                new_args.push("--fix=false".to_owned());
            }
            if append_exit_code {
                new_args.push("--issues-exit-code=1".to_owned());
            }
            new_args.extend_from_slice(rest);
            format_argv_roundtrip(&cmd.program, &new_args)
        };

    match effective_fix {
        Some(true) => {
            let keep_explicit_nonzero = issues_exit_code.is_some_and(|c| c != 0);
            if let Some(check) =
                build_normalized_check(!keep_explicit_nonzero, !keep_explicit_nonzero)
            {
                CommandPair::FixAndCheck { fix: title, check }
            } else {
                CommandPair::FixOnly(title)
            }
        }
        Some(false) => match issues_exit_code {
            Some(0) => CommandPair::FixOnly(title),
            Some(_) => {
                // If an earlier `--fix=true` was overridden by `--fix=false`, still emit a clean
                // read-only check command.
                if fix_indices.len() > 1 {
                    build_normalized_check(false, false)
                        .map_or(CommandPair::FixOnly(title), CommandPair::CheckOnly)
                } else {
                    CommandPair::CheckOnly(title)
                }
            }
            None => build_normalized_check(false, true)
                .map_or(CommandPair::FixOnly(title), CommandPair::CheckOnly),
        },
        None => CommandPair::FixOnly(title),
    }
}

/// `go vet` supports `-fix` (which rewrites Go sources), `-fix -diff` (which checks diffs without
/// writing and exits non-zero when changes are needed; `-diff` alone is rejected by `go vet`), and
/// `-mod=mod` (which updates `go.mod`/`go.sum`).
fn infer_go_vet(cmd: &CommandSpec, sub_opts: &[String], title: String) -> CommandPair {
    let mut effective_fix = false;
    let mut effective_diff = false;
    let mut strip_indices = HashSet::new();

    let mut i = 0usize;
    while i < sub_opts.len() {
        let arg = sub_opts[i].as_str();
        match parse_go_bool_flag(arg, None, "fix") {
            GoBoolFlag::Valid(val) => {
                effective_fix = val;
                strip_indices.insert(i);
                i += 1;
                continue;
            }
            GoBoolFlag::Invalid => return CommandPair::FixOnly(title),
            GoBoolFlag::NotMatched => {}
        }
        match parse_go_bool_flag(arg, None, "diff") {
            GoBoolFlag::Valid(val) => {
                effective_diff = val;
                strip_indices.insert(i);
                i += 1;
                continue;
            }
            GoBoolFlag::Invalid => return CommandPair::FixOnly(title),
            GoBoolFlag::NotMatched => {}
        }
        if let Some(stripped) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) {
            let (name, eq_val) = match stripped.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (stripped, None),
            };
            if name == "mod" {
                let val = if let Some(v) = eq_val {
                    v
                } else if let Some(next) = sub_opts.get(i + 1) {
                    next.as_str()
                } else {
                    return CommandPair::FixOnly(title);
                };
                if !matches!(val, "readonly" | "vendor") {
                    return CommandPair::FixOnly(title);
                }
                i += if eq_val.is_some() { 1 } else { 2 };
                continue;
            }
            if matches!(
                name,
                "tags"
                    | "vettool"
                    | "c"
                    | "modfile"
                    | "overlay"
                    | "pkgdir"
                    | "asmflags"
                    | "gcflags"
                    | "ldflags"
            ) {
                if eq_val.is_none() && i + 1 >= sub_opts.len() {
                    return CommandPair::FixOnly(title);
                }
                i += if eq_val.is_some() { 1 } else { 2 };
                continue;
            }
            // Reject custom analyzer flags containing `fix` (for example `-foo.fix`) or unknown `-fix*`.
            let is_fix_segment = name
                .rsplit('.')
                .next()
                .is_some_and(|seg| seg.eq_ignore_ascii_case("fix"));
            if is_fix_segment || name.starts_with("fix") {
                return CommandPair::FixOnly(title);
            }
        }
        i += 1;
    }

    if effective_fix && effective_diff {
        // `go vet -fix -diff` is already a read-only diff check that fails on needed fixes.
        return CommandPair::CheckOnly(title);
    }
    if !effective_fix && effective_diff {
        // `go vet -diff` without `-fix` is rejected by Go itself.
        return CommandPair::FixOnly(title);
    }
    if effective_fix {
        let (opts, rest) = split_options_and_rest(&cmd.args);
        let mut new_args = Vec::with_capacity(cmd.args.len());
        new_args.push(opts[0].clone());
        for (idx, arg) in opts[1..].iter().enumerate() {
            if !strip_indices.contains(&idx) {
                new_args.push(arg.clone());
            }
        }
        new_args.extend_from_slice(rest);
        if let Some(check) = format_argv_roundtrip(&cmd.program, &new_args) {
            return CommandPair::FixAndCheck { fix: title, check };
        }
        return CommandPair::FixOnly(title);
    }

    CommandPair::CheckOnly(title)
}

/// `go test` forwards unknown flags (such as `-update`) and everything after `-args` to test
/// binaries, `-mod=mod` updates `go.mod`/`go.sum`, and flags like `-coverprofile` or `-o` write
/// files. Only treat `go test` as read-only when every flag belongs to a conservative allowlist.
fn infer_go_test(sub_opts: &[String], title: String) -> CommandPair {
    let mut i = 0usize;
    while i < sub_opts.len() {
        let arg = sub_opts[i].as_str();
        let Some(stripped) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            i += 1;
            continue;
        };
        let (name, eq_val) = match stripped.split_once('=') {
            Some((name, val)) => (name, Some(val)),
            None => (stripped, None),
        };
        if name == "mod" {
            let val = if let Some(v) = eq_val {
                v
            } else if let Some(next) = sub_opts.get(i + 1) {
                next.as_str()
            } else {
                return CommandPair::FixOnly(title);
            };
            if !matches!(val, "readonly" | "vendor") {
                return CommandPair::FixOnly(title);
            }
            i += if eq_val.is_some() { 1 } else { 2 };
            continue;
        }
        let is_bool_flag = matches!(
            name,
            "v" | "race"
                | "short"
                | "failfast"
                | "json"
                | "fullpath"
                | "a"
                | "x"
                | "trimpath"
                | "msan"
                | "asan"
                | "cover"
                | "buildvcs"
        );
        let is_value_flag = matches!(
            name,
            "count"
                | "run"
                | "skip"
                | "timeout"
                | "tags"
                | "p"
                | "parallel"
                | "shuffle"
                | "benchtime"
                | "vet"
                | "covermode"
                | "coverpkg"
                | "gcflags"
                | "ldflags"
                | "asmflags"
        );
        if is_bool_flag {
            i += 1;
        } else if is_value_flag {
            if eq_val.is_none() && i + 1 >= sub_opts.len() {
                return CommandPair::FixOnly(title);
            }
            i += if eq_val.is_some() { 1 } else { 2 };
        } else {
            return CommandPair::FixOnly(title);
        }
    }
    CommandPair::CheckOnly(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_command_pair_recognizes_common_formatters_and_preserves_quotes() {
        let check =
            |raw: &str| infer_command_pair(&CommandSpec::parse_command_string(raw).unwrap());

        assert_eq!(
            check("oxfmt"),
            CommandPair::FixAndCheck {
                fix: "oxfmt".into(),
                check: "oxfmt --check".into()
            }
        );
        assert_eq!(
            check("prettier '--write'"),
            CommandPair::FixAndCheck {
                fix: "prettier '--write'".into(),
                check: "prettier --check".into()
            }
        );
        assert_eq!(
            check("biome check --write"),
            CommandPair::FixAndCheck {
                fix: "biome check --write".into(),
                check: "biome check".into()
            }
        );
        assert_eq!(
            check("biome check --fix"),
            CommandPair::FixAndCheck {
                fix: "biome check --fix".into(),
                check: "biome check".into()
            }
        );
        assert_eq!(
            check(r#"eslint "--fix" --config "a  b""#),
            CommandPair::FixAndCheck {
                fix: r#"eslint "--fix" --config "a  b""#.into(),
                check: "eslint --config 'a  b'".into()
            }
        );
        assert_eq!(
            check("eslint --fix=true"),
            CommandPair::FixAndCheck {
                fix: "eslint --fix=true".into(),
                check: "eslint".into()
            }
        );
        // Uncertain `--fix-type` / `--fix=false` must stay conservative FixOnly, never CheckOnly.
        assert_eq!(
            check("eslint --fix-type problem"),
            CommandPair::FixOnly("eslint --fix-type problem".into())
        );
        assert_eq!(
            check("eslint --fix=false"),
            CommandPair::FixOnly("eslint --fix=false".into())
        );
        assert_eq!(
            check("eslint --fix-dry-run"),
            CommandPair::CheckOnly("eslint --fix-dry-run".into())
        );
        assert_eq!(
            check("eslint --fix --fix-dry-run"),
            CommandPair::FixOnly("eslint --fix --fix-dry-run".into())
        );
        // End-of-options `--` protects positional arguments from flag rewriting.
        assert_eq!(
            check("eslint -- --fix"),
            CommandPair::CheckOnly("eslint -- --fix".into())
        );
        assert_eq!(
            check("tsc --noEmit"),
            CommandPair::CheckOnly("tsc --noEmit".into())
        );
        assert_eq!(
            check("tsc --noEmit false"),
            CommandPair::FixOnly("tsc --noEmit false".into())
        );
        assert_eq!(
            check("tsc --noEmit=false"),
            CommandPair::FixOnly("tsc --noEmit=false".into())
        );
        assert_eq!(
            check("tsc --build --noEmit"),
            CommandPair::FixOnly("tsc --build --noEmit".into())
        );
        assert_eq!(check("tsc"), CommandPair::FixOnly("tsc".into()));
        assert_eq!(
            check("ruff check --fix"),
            CommandPair::FixAndCheck {
                fix: "ruff check --fix".into(),
                check: "ruff check --no-fix --no-fix-only".into()
            }
        );
        assert_eq!(
            check("ruff check --fix-only"),
            CommandPair::FixAndCheck {
                fix: "ruff check --fix-only".into(),
                check: "ruff check --no-fix --no-fix-only".into()
            }
        );
        assert_eq!(
            check("ruff check"),
            CommandPair::FixOnly("ruff check".into())
        );
        assert_eq!(
            check("ruff check --no-fix"),
            CommandPair::FixOnly("ruff check --no-fix".into())
        );
        assert_eq!(
            check("ruff check --no-fix --no-fix-only"),
            CommandPair::CheckOnly("ruff check --no-fix --no-fix-only".into())
        );
        assert_eq!(
            check("cargo clippy --fix --allow-dirty"),
            CommandPair::FixOnly("cargo clippy --fix --allow-dirty".into())
        );
        assert_eq!(
            check("shfmt -i 2 -w"),
            CommandPair::FixAndCheck {
                fix: "shfmt -i 2 -w".into(),
                check: "shfmt -i 2 -d".into()
            }
        );
        assert_eq!(
            check("shfmt -w --diff=false"),
            CommandPair::FixAndCheck {
                fix: "shfmt -w --diff=false".into(),
                check: "shfmt -d".into()
            }
        );
        assert_eq!(
            check("shfmt --w -d"),
            CommandPair::FixAndCheck {
                fix: "shfmt --w -d".into(),
                check: "shfmt -d".into()
            }
        );
        assert_eq!(
            check("shfmt -d -w"),
            CommandPair::FixAndCheck {
                fix: "shfmt -d -w".into(),
                check: "shfmt -d".into()
            }
        );
        assert_eq!(
            check("shfmt -w -l"),
            CommandPair::FixAndCheck {
                fix: "shfmt -w -l".into(),
                check: "shfmt -d -l".into()
            }
        );
        assert_eq!(check("shfmt -d"), CommandPair::CheckOnly("shfmt -d".into()));
        assert_eq!(
            check("shfmt -d --diff=false"),
            CommandPair::FixOnly("shfmt -d --diff=false".into())
        );
        assert_eq!(check("shfmt -sw"), CommandPair::FixOnly("shfmt -sw".into()));
        assert_eq!(
            check("taplo fmt"),
            CommandPair::FixAndCheck {
                fix: "taplo fmt".into(),
                check: "taplo fmt --check".into()
            }
        );
        assert_eq!(
            check("taplo fmt --check"),
            CommandPair::CheckOnly("taplo fmt --check".into())
        );
        assert_eq!(
            check("dprint fmt --config dprint.json"),
            CommandPair::FixAndCheck {
                fix: "dprint fmt --config dprint.json".into(),
                check: "dprint check --config dprint.json".into()
            }
        );
        assert_eq!(
            check("dprint check"),
            CommandPair::CheckOnly("dprint check".into())
        );
        assert_eq!(
            check("dprint fmt --diff"),
            CommandPair::FixOnly("dprint fmt --diff".into())
        );
        assert_eq!(
            check("dprint fmt --stdin a.ts"),
            CommandPair::FixOnly("dprint fmt --stdin a.ts".into())
        );
        assert_eq!(
            check("dprint fmt --skip-stable-format"),
            CommandPair::FixOnly("dprint fmt --skip-stable-format".into())
        );
        assert_eq!(
            check("dprint fmt --fail-on-change"),
            CommandPair::FixOnly("dprint fmt --fail-on-change".into())
        );
        assert_eq!(
            check("dprint fmt --lines 1-5"),
            CommandPair::FixOnly("dprint fmt --lines 1-5".into())
        );
        assert_eq!(
            check("dprint fmt --lines=1-5"),
            CommandPair::FixOnly("dprint fmt --lines=1-5".into())
        );
        assert_eq!(
            check("black --line-length 100"),
            CommandPair::FixAndCheck {
                fix: "black --line-length 100".into(),
                check: "black --line-length 100 --check".into()
            }
        );
        assert_eq!(
            check("black --diff"),
            CommandPair::FixOnly("black --diff".into())
        );
        assert_eq!(
            check("black --check --diff"),
            CommandPair::CheckOnly("black --check --diff".into())
        );
        assert_eq!(
            check("isort --profile black"),
            CommandPair::FixAndCheck {
                fix: "isort --profile black".into(),
                check: "isort --profile black --check-only".into()
            }
        );
        assert_eq!(
            check("isort --diff"),
            CommandPair::FixOnly("isort --diff".into())
        );
        assert_eq!(
            check("isort --show-files"),
            CommandPair::FixOnly("isort --show-files".into())
        );
        assert_eq!(
            check("isort --show-config"),
            CommandPair::FixOnly("isort --show-config".into())
        );
        assert_eq!(
            check("isort --check-only --diff"),
            CommandPair::CheckOnly("isort --check-only --diff".into())
        );
        assert_eq!(
            check("taplo fmt --diff"),
            CommandPair::FixOnly("taplo fmt --diff".into())
        );
        assert_eq!(
            check("golangci-lint run --fix"),
            CommandPair::FixAndCheck {
                fix: "golangci-lint run --fix".into(),
                check: "golangci-lint run --fix=false --issues-exit-code=1".into()
            }
        );
        assert_eq!(
            check("golangci-lint run --fix=false --fix"),
            CommandPair::FixAndCheck {
                fix: "golangci-lint run --fix=false --fix".into(),
                check: "golangci-lint run --fix=false --issues-exit-code=1".into()
            }
        );
        assert_eq!(
            check("golangci-lint run --fix --issues-exit-code=0"),
            CommandPair::FixAndCheck {
                fix: "golangci-lint run --fix --issues-exit-code=0".into(),
                check: "golangci-lint run --fix=false --issues-exit-code=1".into()
            }
        );
        assert_eq!(
            check("golangci-lint run --fix --issues-exit-code 0"),
            CommandPair::FixAndCheck {
                fix: "golangci-lint run --fix --issues-exit-code 0".into(),
                check: "golangci-lint run --fix=false --issues-exit-code=1".into()
            }
        );
        assert_eq!(
            check("golangci-lint run --fix --issues-exit-code=2"),
            CommandPair::FixAndCheck {
                fix: "golangci-lint run --fix --issues-exit-code=2".into(),
                check: "golangci-lint run --fix=false --issues-exit-code=2".into()
            }
        );
        assert_eq!(
            check("golangci-lint run"),
            CommandPair::FixOnly("golangci-lint run".into())
        );
        assert_eq!(
            check("golangci-lint run --fix=false"),
            CommandPair::CheckOnly("golangci-lint run --fix=false --issues-exit-code=1".into())
        );
        assert_eq!(
            check("shfmt -w --version"),
            CommandPair::FixOnly("shfmt -w --version".into())
        );
        assert_eq!(
            check("shfmt -w --help"),
            CommandPair::FixOnly("shfmt -w --help".into())
        );
        assert_eq!(
            check("golangci-lint run --fix=false --issues-exit-code=0"),
            CommandPair::FixOnly("golangci-lint run --fix=false --issues-exit-code=0".into())
        );
        assert_eq!(
            check("golangci-lint run --path-prefix --fix --fix"),
            CommandPair::FixOnly("golangci-lint run --path-prefix --fix --fix".into())
        );
        assert_eq!(
            check("golangci-lint run --path-prefix src --fix"),
            CommandPair::FixAndCheck {
                fix: "golangci-lint run --path-prefix src --fix".into(),
                check: "golangci-lint run --path-prefix src --fix=false --issues-exit-code=1"
                    .into()
            }
        );
        assert_eq!(
            check("golangci-lint run --fix --output.json.path=report.json"),
            CommandPair::FixOnly("golangci-lint run --fix --output.json.path=report.json".into())
        );
        assert_eq!(
            check("golangci-lint run --fix --output.json.path=stdout"),
            CommandPair::FixAndCheck {
                fix: "golangci-lint run --fix --output.json.path=stdout".into(),
                check:
                    "golangci-lint run --fix=false --output.json.path=stdout --issues-exit-code=1"
                        .into()
            }
        );
        assert_eq!(
            check("golangci-lint run --fix --out-format=json:report.json"),
            CommandPair::FixOnly("golangci-lint run --fix --out-format=json:report.json".into())
        );
        assert_eq!(
            check("go vet ./..."),
            CommandPair::CheckOnly("go vet ./...".into())
        );
        assert_eq!(
            check("go vet -fix ./..."),
            CommandPair::FixAndCheck {
                fix: "go vet -fix ./...".into(),
                check: "go vet ./...".into()
            }
        );
        assert_eq!(
            check("go vet -fix=true ./..."),
            CommandPair::FixAndCheck {
                fix: "go vet -fix=true ./...".into(),
                check: "go vet ./...".into()
            }
        );
        assert_eq!(
            check("go vet -fix -diff ./..."),
            CommandPair::CheckOnly("go vet -fix -diff ./...".into())
        );
        assert_eq!(
            check("go vet -fix=true -diff=true ./..."),
            CommandPair::CheckOnly("go vet -fix=true -diff=true ./...".into())
        );
        assert_eq!(
            check("go vet -fix -diff=false ./..."),
            CommandPair::FixAndCheck {
                fix: "go vet -fix -diff=false ./...".into(),
                check: "go vet ./...".into()
            }
        );
        assert_eq!(
            check("go vet -mod=mod ./..."),
            CommandPair::FixOnly("go vet -mod=mod ./...".into())
        );
        assert_eq!(
            check("go vet -fix -mod mod ./..."),
            CommandPair::FixOnly("go vet -fix -mod mod ./...".into())
        );
        assert_eq!(
            check("go vet -mod=readonly ./..."),
            CommandPair::CheckOnly("go vet -mod=readonly ./...".into())
        );
        assert_eq!(
            check("go test -race -count=1 ./..."),
            CommandPair::CheckOnly("go test -race -count=1 ./...".into())
        );
        assert_eq!(
            check("go test -mod=readonly -buildvcs ./..."),
            CommandPair::CheckOnly("go test -mod=readonly -buildvcs ./...".into())
        );
        assert_eq!(
            check("go test -mod=mod ./..."),
            CommandPair::FixOnly("go test -mod=mod ./...".into())
        );
        assert_eq!(
            check("go test -mod mod ./..."),
            CommandPair::FixOnly("go test -mod mod ./...".into())
        );
        assert_eq!(
            check("go test -buildvcs -coverprofile=coverage.out ./..."),
            CommandPair::FixOnly("go test -buildvcs -coverprofile=coverage.out ./...".into())
        );
        assert_eq!(
            check("go test ./... -buildvcs -update"),
            CommandPair::FixOnly("go test ./... -buildvcs -update".into())
        );
        assert_eq!(
            check("go test -list . ./..."),
            CommandPair::FixOnly("go test -list . ./...".into())
        );
        assert_eq!(
            check("go test -n ./..."),
            CommandPair::FixOnly("go test -n ./...".into())
        );
        assert_eq!(
            check("go test ./... -args -update"),
            CommandPair::FixOnly("go test ./... -args -update".into())
        );
        assert_eq!(
            check("go test ./... -update"),
            CommandPair::FixOnly("go test ./... -update".into())
        );
        assert_eq!(
            check("go test -coverprofile=cov.out ./..."),
            CommandPair::FixOnly("go test -coverprofile=cov.out ./...".into())
        );
        assert_eq!(check("gofmt -w"), CommandPair::FixOnly("gofmt -w".into()));
        assert_eq!(
            check("custom-tool --magic"),
            CommandPair::FixOnly("custom-tool --magic".into())
        );
    }
}
