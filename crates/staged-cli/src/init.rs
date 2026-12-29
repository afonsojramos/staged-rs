use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Args;
use serde::Serialize;
use staged_core::{CancelToken, CommandSpec, StaticRule};

use crate::config::{ConfigFile, ConfigRules, Content, LoadOptions};
use crate::js_text::PackageTypeCache;
use crate::reporter::WarningSink;

pub const SCHEMA_URL: &str =
    "https://raw.githubusercontent.com/afonsojramos/staged-rs/main/schema.json";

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

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Directory to inspect and write `staged.json` into (defaults to current directory).
    #[arg(long = "dir")]
    pub dir: Option<PathBuf>,

    /// Print the generated `staged.json` to stdout without writing a file.
    #[arg(long = "dry-run")]
    pub dry_run: bool,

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum FilesValue {
    Single(String),
    Multiple(Vec<String>),
}

impl FilesValue {
    fn from_patterns(patterns: &staged_core::FilePatterns) -> Self {
        let mut all: Vec<String> = patterns.include().to_vec();
        all.extend(patterns.exclude().iter().map(|p| format!("!{p}")));
        if all.len() == 1 {
            Self::Single(all.remove(0))
        } else {
            Self::Multiple(all)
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
}

pub fn run(args: &InitArgs, fallback_cwd: Option<&Path>, quiet: bool) -> ExitCode {
    let dir = match args.dir.as_deref().or(fallback_cwd) {
        Some(path) => path.to_path_buf(),
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(err) => {
                say!("staged init: failed to determine current directory: {err}");
                return ExitCode::from(1);
            }
        },
    };
    if !dir.is_dir() {
        say!("staged init: `{}` is not a directory", dir.display());
        return ExitCode::from(1);
    }

    if !args.force
        && !args.dry_run
        && let Some(existing) = find_existing_staged_config(&dir)
    {
        say!(
            "staged init: `{existing}` already exists (pass `--force` to overwrite or `--dry-run` to preview)."
        );
        return ExitCode::from(1);
    }

    let plan = match generate_plan(&dir, args.from_tools) {
        Ok(plan) => plan,
        Err(err) => {
            say!("staged init: {err}");
            return ExitCode::from(1);
        }
    };
    let rendered = render_staged_json(&plan);

    if args.dry_run {
        say_out!("{rendered}");
        if !quiet {
            let names: Vec<&str> = plan.rules.iter().map(|(name, _)| name.as_str()).collect();
            say!(
                "staged init: preview ({}, {} rule(s): {})",
                plan.source,
                plan.rules.len(),
                names.join(", ")
            );
        }
        return ExitCode::SUCCESS;
    }

    let dest = dir.join("staged.json");
    if let Err(err) = fs::write(&dest, format!("{rendered}\n")) {
        say!("staged init: failed to write `{}`: {err}", dest.display());
        return ExitCode::from(1);
    }

    if !quiet {
        let names: Vec<&str> = plan.rules.iter().map(|(name, _)| name.as_str()).collect();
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
    ExitCode::SUCCESS
}

pub fn generate_plan(dir: &Path, from_tools: bool) -> Result<InitPlan, String> {
    if !from_tools && let Some(plan) = try_migrate_lint_staged(dir)? {
        return Ok(plan);
    }
    detect_tools(dir)
}

fn find_existing_staged_config(dir: &Path) -> Option<String> {
    for name in STAGED_CONFIG_FILES {
        if dir.join(name).is_file() {
            return Some((*name).to_owned());
        }
    }
    let pkg_path = dir.join("package.json");
    if let Ok(text) = fs::read_to_string(&pkg_path)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        && val.get("staged").is_some()
    {
        return Some("package.json (\"staged\" key)".to_owned());
    }
    None
}

fn try_migrate_lint_staged(dir: &Path) -> Result<Option<InitPlan>, String> {
    let options = LoadOptions {
        cancel: CancelToken::new(),
        quiet: true,
        check: false,
        package_types: PackageTypeCache::default(),
        warnings: Arc::new(WarningSink::default()),
    };

    for name in LINT_STAGED_CONFIG_FILES {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        let config = ConfigFile::read(path.clone(), &options);
        if !config.is_lint_staged {
            continue;
        }
        match config.content {
            Content::Nothing => {}
            Content::Program { .. } => {
                return Err(format!(
                    "found dynamic JS/TS config `{name}`. `staged` runs it directly with no migration needed, or pass `--from-tools` to generate a fresh `staged.json` from installed tools."
                ));
            }
            Content::Broken(err) => {
                return Err(format!(
                    "could not migrate `{name}`: {err}. Fix it first or pass `--from-tools`."
                ));
            }
            Content::Rules(loaded) => {
                let ConfigRules::Static(static_rules) = &loaded.rules else {
                    return Err(format!(
                        "found dynamic JS/TS config `{name}`. `staged` runs it directly with no migration needed, or pass `--from-tools`."
                    ));
                };
                let rules = convert_static_rules(&static_rules.rules);
                if rules.is_empty() {
                    return Err(format!("config `{name}` has no runnable commands"));
                }
                return Ok(Some(InitPlan {
                    source: format!("migrated from {name}"),
                    rules,
                }));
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

fn convert_static_rules(static_rules: &[StaticRule]) -> Vec<(String, GeneratedRule)> {
    let mut out = Vec::new();
    let mut used_names = HashSet::new();
    used_names.insert("$schema".to_owned());

    for rule in static_rules {
        // Split consecutive steps if `append_files` changes (for example `["oxlint --fix", () => "tsc --noEmit"]`),
        // because `passFiles` applies per named rule.
        let mut groups: Vec<(bool, Vec<Vec<&CommandSpec>>)> = Vec::new();
        for step in &rule.steps {
            if step.is_empty() {
                continue;
            }
            let all_append = step.iter().all(|c| c.append_files);
            let all_no_append = step.iter().all(|c| !c.append_files);
            if all_append || all_no_append {
                let pass_files = all_append;
                if let Some((last_pass, last_steps)) = groups.last_mut()
                    && *last_pass == pass_files
                {
                    last_steps.push(step.iter().collect());
                } else {
                    groups.push((pass_files, vec![step.iter().collect()]));
                }
            } else {
                // Rare mixed parallel step: split into individual commands preserving `append_files`.
                for cmd in step {
                    groups.push((cmd.append_files, vec![vec![cmd]]));
                }
            }
        }

        for (pass_files, group_steps) in groups {
            let paired_steps: Vec<Vec<CommandPair>> = group_steps
                .iter()
                .map(|step| step.iter().map(|cmd| infer_command_pair(cmd)).collect())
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

            let base_name = derive_rule_name(&rule.label, &group_steps);
            let name = unique_name(&base_name, &mut used_names);
            out.push((
                name,
                GeneratedRule {
                    files: FilesValue::from_patterns(&rule.files),
                    fix,
                    check,
                    pass_files,
                },
            ));
        }
    }

    out
}

fn infer_command_pair(cmd: &CommandSpec) -> CommandPair {
    let title = cmd.title.trim().to_owned();
    let bin = program_basename(&cmd.program);
    let args = &cmd.args;

    match bin.as_str() {
        "oxfmt" | "rustfmt" => {
            if args
                .iter()
                .any(|a| a == "--check" || a == "--list-different")
            {
                CommandPair::CheckOnly(title)
            } else {
                CommandPair::FixAndCheck {
                    check: format!("{title} --check"),
                    fix: title,
                }
            }
        }
        "prettier" => {
            if args.iter().any(|a| a == "--write" || a == "-w") {
                let check = replace_flag_token(&title, &["--write", "-w"], Some("--check"));
                CommandPair::FixAndCheck { fix: title, check }
            } else if args
                .iter()
                .any(|a| a == "--check" || a == "-c" || a == "--list-different" || a == "-l")
            {
                CommandPair::CheckOnly(title)
            } else {
                CommandPair::FixOnly(title)
            }
        }
        "biome" => {
            let sub = args.first().map(String::as_str);
            let is_check_sub = matches!(sub, Some("check" | "format" | "lint"));
            if is_check_sub {
                if args
                    .iter()
                    .any(|a| a == "--write" || a == "--apply" || a == "--apply-unsafe")
                {
                    let check = replace_flag_token(
                        &title,
                        &["--write", "--apply", "--apply-unsafe", "--unsafe"],
                        None,
                    );
                    CommandPair::FixAndCheck { fix: title, check }
                } else {
                    CommandPair::CheckOnly(title)
                }
            } else {
                CommandPair::FixOnly(title)
            }
        }
        "oxlint" | "eslint" | "stylelint" => {
            let fix_flags = [
                "--fix",
                "--fix-suggestions",
                "--fix-dangerously",
                "--fix-dry-run",
            ];
            if args.iter().any(|a| fix_flags.contains(&a.as_str())) {
                let check = replace_flag_token(&title, &fix_flags, None);
                CommandPair::FixAndCheck { fix: title, check }
            } else {
                CommandPair::CheckOnly(title)
            }
        }
        "ruff" => match args.first().map(String::as_str) {
            Some("format") => {
                if args.iter().any(|a| a == "--check" || a == "--diff") {
                    CommandPair::CheckOnly(title)
                } else {
                    CommandPair::FixAndCheck {
                        check: format!("{title} --check"),
                        fix: title,
                    }
                }
            }
            Some("check") => {
                if args.iter().any(|a| a == "--fix" || a == "--unsafe-fixes") {
                    let check = replace_flag_token(&title, &["--fix", "--unsafe-fixes"], None);
                    CommandPair::FixAndCheck { fix: title, check }
                } else {
                    CommandPair::CheckOnly(title)
                }
            }
            _ => CommandPair::FixOnly(title),
        },
        "tsc" | "vitest" | "jest" | "pytest" => CommandPair::CheckOnly(title),
        "cargo" => match args.first().map(String::as_str) {
            Some("clippy" | "check" | "test") => CommandPair::CheckOnly(title),
            Some("fmt") => {
                if args.iter().any(|a| a == "--check") {
                    CommandPair::CheckOnly(title)
                } else {
                    CommandPair::FixAndCheck {
                        check: format!("{title} -- --check"),
                        fix: title,
                    }
                }
            }
            _ => CommandPair::FixOnly(title),
        },
        _ => CommandPair::FixOnly(title),
    }
}

fn replace_flag_token(command: &str, targets: &[&str], replacement: Option<&str>) -> String {
    let mut parts = Vec::new();
    let mut replaced = false;
    for token in command.split_whitespace() {
        if targets.contains(&token) {
            if !replaced && let Some(rep) = replacement {
                parts.push(rep);
                replaced = true;
            }
        } else {
            parts.push(token);
        }
    }
    parts.join(" ")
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

fn derive_rule_name(glob: &str, steps: &[Vec<&CommandSpec>]) -> String {
    let flat: Vec<&CommandSpec> = steps.iter().flatten().copied().collect();
    if let [only] = flat.as_slice() {
        let bin = program_basename(&only.program);
        let mapped = match bin.as_str() {
            "oxfmt" | "prettier" | "rustfmt" | "gofmt" | "black" => "format",
            "oxlint" | "eslint" | "stylelint" => "lint",
            "biome" => "biome",
            "tsc" => "types",
            "ruff" => match only.args.first().map(String::as_str) {
                Some("format") => "format",
                Some("check") => "lint",
                _ => "ruff",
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
            },
        ));
    }

    if has_oxlint {
        detected.push("oxlint");
        rules.push((
            unique_name("lint", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.{js,jsx,ts,tsx,mjs,cjs,mts,cts}".to_owned()),
                fix: Some(CommandValue::Single("oxlint --fix".to_owned())),
                check: Some(CommandValue::Single("oxlint".to_owned())),
                pass_files: true,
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
            },
        ));
    }

    if has_cargo {
        detected.push("cargo");
        rules.push((
            unique_name("rustfmt", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.rs".to_owned()),
                fix: Some(CommandValue::Single("rustfmt".to_owned())),
                check: Some(CommandValue::Single("rustfmt --check".to_owned())),
                pass_files: true,
            },
        ));
        rules.push((
            unique_name("clippy", &mut used),
            GeneratedRule {
                files: FilesValue::Single("*.rs".to_owned()),
                fix: None,
                check: Some(CommandValue::Single(
                    "cargo clippy --all-targets -- -D warnings".to_owned(),
                )),
                pass_files: false,
            },
        ));
    }

    if rules.is_empty() {
        return Err(format!(
            "could not detect a lint-staged config or supported tools (oxfmt, oxlint, biome, prettier, eslint, typescript, Cargo.toml) in `{}`. Create `staged.json` manually.",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_command_pair_recognizes_common_formatters_and_linters() {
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
            check("prettier --write"),
            CommandPair::FixAndCheck {
                fix: "prettier --write".into(),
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
            check("oxlint --fix"),
            CommandPair::FixAndCheck {
                fix: "oxlint --fix".into(),
                check: "oxlint".into()
            }
        );
        assert_eq!(
            check("eslint --fix --max-warnings=0"),
            CommandPair::FixAndCheck {
                fix: "eslint --fix --max-warnings=0".into(),
                check: "eslint --max-warnings=0".into()
            }
        );
        assert_eq!(
            check("tsc --noEmit"),
            CommandPair::CheckOnly("tsc --noEmit".into())
        );
        assert_eq!(
            check("custom-tool --magic"),
            CommandPair::FixOnly("custom-tool --magic".into())
        );
    }
}
