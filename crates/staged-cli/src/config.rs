use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use staged_core::{
    Access, CancelToken, CommandResolver, CommandSpec, FilePatterns, ResolveContext, ResolveError,
    ResolvedTask, StaticRule, StaticRules,
};

use crate::js_config::{ExplicitJsResolver, LoadedJsConfig, is_js_config_path};

#[derive(Debug)]
pub enum ConfigError {
    NotFound,
    Empty {
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Broken `package.{json,yaml,yml}` manifest syntax (skipped during auto-discovery, reported
    /// when passed explicitly via `--config`).
    InvalidManifest {
        path: PathBuf,
        message: String,
    },
    Parse {
        path: PathBuf,
        message: String,
    },
    Stdin(String),
    /// A JavaScript config loads after `--hide-all` hides untracked files.
    Hidden(PathBuf),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(
                f,
                "no staged configuration found (looked for .stagedrc*, staged.{{json,toml,yaml,yml}}, .lintstagedrc*, lint-staged.config.*, package.{{json,yaml,yml}})"
            ),
            Self::Empty { path } => {
                write!(f, "staged configuration in `{}` is empty", path.display())
            }
            Self::Io { path, source } => {
                write!(f, "failed to read config `{}`: {source}", path.display())
            }
            Self::InvalidManifest { path, message } | Self::Parse { path, message } => {
                write!(f, "failed to parse config `{}`: {message}", path.display())
            }
            Self::Stdin(message) => write!(f, "failed to read config from stdin: {message}"),
            Self::Hidden(path) => write!(
                f,
                "`--hide-all` hides the config `{path}`, because Git does not track it. Run `git add` on it first, or pass it with `--config`",
                path = path.display()
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

pub enum ConfigRules {
    Static(StaticRules),
    Js(LoadedJsConfig),
}

pub struct LoadedConfig {
    pub rules: ConfigRules,
    pub warnings: Vec<String>,
}

impl LoadedConfig {
    /// Whether the tasks are known without running a function.
    pub fn is_pure(&self) -> bool {
        match &self.rules {
            ConfigRules::Static(_) => true,
            ConfigRules::Js(js) => !js.has_dynamic_rules(),
        }
    }

    /// Whether a rule can match files outside the directory of the config.
    pub fn reaches_outside(&self) -> bool {
        match &self.rules {
            ConfigRules::Static(rules) => rules.rules.iter().any(|r| r.files.reaches_outside()),
            ConfigRules::Js(js) => js.rules.iter().any(|r| r.patterns().reaches_outside()),
        }
    }
}

/// A config in the directory where somebody put it, which is not where a link leads to.
pub struct ConfigFile {
    pub path: PathBuf,
    pub dir: PathBuf,
    /// Whether `lint-staged` reads it too, and it should mean the same.
    pub is_lint_staged: bool,
    /// `None` for a JavaScript config, which only loads when it is needed.
    loaded: Option<Arc<LoadedConfig>>,
}

impl ConfigFile {
    /// The rules, for commands that run in `run_in`.
    pub fn load(
        &self,
        run_in: &Path,
        options: &LoadOptions,
    ) -> Result<Arc<LoadedConfig>, ConfigError> {
        if let Some(loaded) = &self.loaded {
            return Ok(Arc::clone(loaded));
        }
        if !self.path.is_file() {
            return Err(ConfigError::Hidden(self.path.clone()));
        }
        load_js(&self.path, run_in, Some(run_in.to_path_buf()), options).map(Arc::new)
    }
}

/// Resolver wrapper for an explicitly passed `--config <path>` (static or JS/TS).
pub struct ExplicitConfigResolver<'a> {
    pub config: &'a LoadedConfig,
    pub relative: bool,
}

impl CommandResolver for ExplicitConfigResolver<'_> {
    fn is_pure(&self) -> bool {
        self.config.is_pure()
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        match &self.config.rules {
            ConfigRules::Static(rules) => rules.resolve(ctx),
            ConfigRules::Js(js) => ExplicitJsResolver {
                config: js,
                relative: self.relative,
            }
            .resolve(ctx),
        }
    }
}

/// How to load configs.
#[derive(Clone)]
pub struct LoadOptions {
    pub cancel: CancelToken,
    pub quiet: bool,
    /// `--check`: prefer the `check` command of a rule to its `fix` command.
    pub check: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CommandList {
    Single(String),
    Multiple(Vec<CommandEntry>),
}

/// One entry of a command array. A nested array runs its commands in parallel, as in
/// lint-staged 17: `["a", ["b", "c"], "d"]`.
#[derive(Deserialize)]
#[serde(untagged)]
enum CommandEntry {
    Command(String),
    Parallel(Vec<String>),
}

impl CommandList {
    fn into_steps(self) -> Vec<Vec<CommandSpec>> {
        let entries = match self {
            Self::Single(s) => vec![CommandEntry::Command(s)],
            Self::Multiple(v) => v,
        };
        entries
            .into_iter()
            .map(|entry| {
                let commands = match entry {
                    CommandEntry::Command(command) => vec![command],
                    CommandEntry::Parallel(commands) => commands,
                };
                commands
                    .iter()
                    .filter_map(|command| CommandSpec::parse_command_string(command))
                    .collect::<Vec<_>>()
            })
            .filter(|step| !step.is_empty())
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(one) => vec![one],
            Self::Many(many) => many,
        }
    }
}

/// A named rule that says what it does to its files.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedRule {
    files: OneOrMany,
    /// May change the files.
    fix: Option<CommandList>,
    /// Only reads.
    check: Option<CommandList>,
    /// Whether the commands get the names of the matched files.
    #[serde(rename = "passFiles", default = "yes")]
    pass_files: bool,
    /// Everything that decides the result.
    inputs: Option<OneOrMany>,
}

fn yes() -> bool {
    true
}

/// The value of one entry in a config.
enum RuleBody {
    /// The key is a glob: `"*.ts": "eslint --fix"`.
    LintStaged(CommandList),
    /// The key is a name: `"lint": { "files": "*.ts", "fix": "eslint --fix" }`.
    Named(NamedRule),
}

impl<'de> Deserialize<'de> for RuleBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Decides by type, so that an error names the wrong field of the format in use.
        struct BodyVisitor;

        impl<'de> Visitor<'de> for BodyVisitor {
            type Value = RuleBody;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a command, a list of commands, or a rule with `files` and `fix` or `check`",
                )
            }

            fn visit_str<E: serde::de::Error>(self, command: &str) -> Result<RuleBody, E> {
                Ok(RuleBody::LintStaged(CommandList::Single(
                    command.to_owned(),
                )))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<RuleBody, A::Error> {
                Vec::deserialize(SeqAccessDeserializer::new(seq))
                    .map(|commands| RuleBody::LintStaged(CommandList::Multiple(commands)))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<RuleBody, A::Error> {
                NamedRule::deserialize(MapAccessDeserializer::new(map)).map(RuleBody::Named)
            }
        }

        deserializer.deserialize_any(BodyVisitor)
    }
}

/// Custom ordered map wrapper so JSON/YAML/TOML rule declaration order is preserved without
/// needing extra crate features (rules that write the same files run in that order).
struct OrderedRules(Vec<(String, RuleBody)>);

impl<'de> Deserialize<'de> for OrderedRules {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RulesVisitor;

        impl<'de> Visitor<'de> for RulesVisitor {
            type Value = OrderedRules;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping of rules")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut rules = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == SCHEMA_KEY {
                        map.next_value::<IgnoredAny>()?;
                    } else {
                        rules.push((key, map.next_value()?));
                    }
                }
                Ok(OrderedRules(rules))
            }
        }

        deserializer.deserialize_map(RulesVisitor)
    }
}

/// Names the JSON schema for editors.
const SCHEMA_KEY: &str = "$schema";

/// What `finalize_loaded_config` and the JavaScript bridge warn about.
pub const GIT_ADD_WARNING: &str = "⚠ Some of your tasks use `git add` command. Please remove it from the config since all modifications made by tasks will be automatically added to the git commit index.";

/// The JavaScript bridge says the same.
fn inputs_without_check(name: &str) -> String {
    format!("rule `{name}` has `inputs`, but no `check` command to skip. A fixer always runs")
}

/// The JavaScript bridge says the same.
const RULE_WITHOUT_NAME: &str =
    "a rule with `files` needs a name, for example `lint: { files, fix }`";

/// The JavaScript bridge says the same.
fn no_check_warning(name: &str) -> String {
    format!("⚠ Rule `{name}` has no `check` command, so `--check` runs its `fix` command.")
}

/// Repair globs such as `*.{ts}`, like lint-staged, and say so.
fn fix_braces(pattern: &str, warnings: &mut Vec<String>) -> String {
    let fixed = staged_core::glob::fix_incorrect_braces(pattern);
    if fixed != pattern {
        warnings.push(format!(
            "⚠ Detected incorrect braces with only single value: `{pattern}`. Reformatted as: `{fixed}`"
        ));
    }
    fixed
}

impl NamedRule {
    /// `Err` says what is wrong with the rule.
    fn into_static(
        self,
        name: &str,
        check: bool,
        warnings: &mut Vec<String>,
    ) -> Result<StaticRule, String> {
        let files: Vec<String> = self
            .files
            .into_vec()
            .into_iter()
            .map(|pattern| fix_braces(&pattern, warnings))
            .collect();
        if files.is_empty() {
            return Err(format!("rule `{name}` has an empty `files` list"));
        }
        let steps = |commands: Option<CommandList>| {
            commands
                .map(CommandList::into_steps)
                .filter(|steps| !steps.is_empty())
        };
        let (fix, verify) = (steps(self.fix), steps(self.check));
        if check && verify.is_none() && fix.is_some() {
            warnings.push(no_check_warning(name));
        }
        let inputs = self.inputs.map(OneOrMany::into_vec).unwrap_or_default();
        if !inputs.is_empty() && verify.is_none() {
            return Err(inputs_without_check(name));
        }
        let fix = fix.map(|steps| (Access::Writes, steps));
        let verify = verify.map(|steps| (Access::Reads, steps));
        let Some((access, mut steps)) = (if check {
            verify.or(fix)
        } else {
            fix.or(verify)
        }) else {
            return Err(format!("rule `{name}` needs a `fix` or a `check` command"));
        };
        for command in steps.iter_mut().flatten() {
            command.append_files = self.pass_files;
        }
        Ok(StaticRule {
            label: name.to_owned(),
            files: FilePatterns::list(files),
            steps,
            access: Some(access),
            inputs: inputs
                .iter()
                .map(|pattern| fix_braces(pattern, warnings))
                .collect(),
        })
    }
}

pub const CANDIDATE_FILES: &[&str] = &[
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
    ".lintstagedrc.json",
    ".lintstagedrc.yaml",
    ".lintstagedrc.yml",
    ".lintstagedrc",
    ".lintstagedrc.mjs",
    ".lintstagedrc.mts",
    ".lintstagedrc.js",
    ".lintstagedrc.ts",
    ".lintstagedrc.cjs",
    ".lintstagedrc.cts",
    "lint-staged.config.mjs",
    "lint-staged.config.mts",
    "lint-staged.config.js",
    "lint-staged.config.ts",
    "lint-staged.config.cjs",
    "lint-staged.config.cts",
    "package.json",
    "package.yaml",
    "package.yml",
];

/// Load the config that the user names with `--config`. Its commands run in `cwd`.
pub fn load_explicit_config(
    path: &Path,
    cwd: &Path,
    options: &LoadOptions,
) -> Result<LoadedConfig, ConfigError> {
    if path == Path::new("-") {
        return parse_stdin(std::io::stdin().lock(), options);
    }
    if is_js_config_path(path) {
        return load_js(path, cwd, None, options);
    }
    parse_file(path, options)
}

fn load_js(
    path: &Path,
    cwd: &Path,
    command_cwd: Option<PathBuf>,
    options: &LoadOptions,
) -> Result<LoadedConfig, ConfigError> {
    let loaded = LoadedJsConfig::load(path, cwd, command_cwd, options)?;
    Ok(LoadedConfig {
        warnings: loaded.warnings.clone(),
        rules: ConfigRules::Js(loaded),
    })
}

/// Read one JSON object, up to the end of the line that closes it. As with lint-staged, whoever
/// writes the line can keep the pipe open.
fn parse_stdin(stdin: impl Read, options: &LoadOptions) -> Result<LoadedConfig, ConfigError> {
    let mut stdin = BufReader::new(stdin);
    let mut json = serde_json::Deserializer::from_reader(&mut stdin);
    let ordered =
        OrderedRules::deserialize(&mut json).map_err(|err| ConfigError::Stdin(err.to_string()))?;
    for byte in stdin.bytes() {
        match byte {
            Ok(b'\n') => break,
            Ok(byte) if byte.is_ascii_whitespace() => {}
            Ok(_) => return Err(ConfigError::Stdin("text after the config".to_owned())),
            Err(err) => return Err(ConfigError::Stdin(err.to_string())),
        }
    }
    finalize_loaded_config(Path::new("-"), ordered, options)
}

/// Whether lint-staged would count this file as a config: one that it can read, and a manifest
/// only when it has rules. A JavaScript config counts without a look at its rules.
pub fn is_config(path: &Path, options: &LoadOptions) -> bool {
    if is_js_config_path(path) {
        true
    } else if path.file_name().is_some_and(is_manifest) {
        matches!(parse_package_manifest(path, options), Ok(Some(_)))
    } else {
        parse_file(path, options).is_ok()
    }
}

/// Discover a single config in `dir` (ignoring broken `package.{json,yaml,yml}` manifest syntax
/// during auto-discovery, while still surfacing invalid `staged`/`lint-staged` values).
pub fn find_config_in_dir(
    dir: &Path,
    options: &LoadOptions,
) -> Result<Option<ConfigFile>, ConfigError> {
    for name in CANDIDATE_FILES {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        let mut is_lint_staged =
            name.starts_with(".lintstagedrc") || name.starts_with("lint-staged.config.");
        let loaded = if is_js_config_path(&path) {
            None
        } else if is_manifest(name) {
            match parse_package_manifest(&path, options) {
                Ok(Some((loaded, key))) => {
                    is_lint_staged = key == LINT_STAGED_KEY;
                    Some(loaded)
                }
                // Skip manifests without a staged key or with invalid manifest syntax.
                Ok(None) | Err(ConfigError::InvalidManifest { .. }) => continue,
                // Propagate invalid `staged`/`lint-staged` field values inside a valid manifest.
                Err(err) => return Err(err),
            }
        } else {
            Some(parse_file(&path, options)?)
        };
        return Ok(Some(ConfigFile {
            path,
            dir: dir.to_path_buf(),
            is_lint_staged,
            loaded: loaded.map(Arc::new),
        }));
    }
    Ok(None)
}

pub fn is_manifest(name: impl AsRef<OsStr>) -> bool {
    let name = name.as_ref();
    name == "package.json" || name == "package.yaml" || name == "package.yml"
}

fn finalize_loaded_config(
    path: &Path,
    ordered: OrderedRules,
    options: &LoadOptions,
) -> Result<LoadedConfig, ConfigError> {
    if ordered.0.is_empty() {
        return Err(ConfigError::Empty {
            path: path.to_path_buf(),
        });
    }
    // A rule in the place of the whole config. Its options would be globs that match nothing, and
    // the run would pass. A named rule can be called `files`.
    let has = |name: &str| ordered.0.iter().any(|(key, _)| key == name);
    let lists_files = ordered
        .0
        .iter()
        .any(|(key, body)| key == "files" && matches!(body, RuleBody::LintStaged(_)));
    if lists_files && (has("fix") || has("check")) {
        return Err(ConfigError::Parse {
            path: path.to_path_buf(),
            message: RULE_WITHOUT_NAME.to_owned(),
        });
    }
    let mut warnings = Vec::new();
    let mut rules = Vec::with_capacity(ordered.0.len());
    for (key, body) in ordered.0 {
        match body {
            // lint-staged accepts a rule without commands, for example to turn it off.
            RuleBody::LintStaged(commands) => {
                let steps = commands.into_steps();
                if !steps.is_empty() {
                    rules.push(StaticRule::with_steps(
                        fix_braces(&key, &mut warnings),
                        steps,
                    ));
                }
            }
            RuleBody::Named(rule) => {
                let rule = rule
                    .into_static(&key, options.check, &mut warnings)
                    .map_err(|message| ConfigError::Parse {
                        path: path.to_path_buf(),
                        message,
                    })?;
                rules.push(rule);
            }
        }
    }
    let mut commands = rules.iter().flat_map(|rule| rule.steps.iter().flatten());
    if commands.any(|command| command.title.contains("git add")) {
        warnings.push(GIT_ADD_WARNING.to_owned());
    }

    Ok(LoadedConfig {
        rules: ConfigRules::Static(StaticRules::new(rules)),
        warnings,
    })
}

/// Load a config that is not JavaScript.
fn parse_file(path: &Path, options: &LoadOptions) -> Result<LoadedConfig, ConfigError> {
    if path.file_name().is_some_and(is_manifest) {
        let config = parse_package_manifest(path, options)?;
        return config
            .map(|(loaded, _)| loaded)
            .ok_or_else(|| ConfigError::Parse {
                path: path.to_path_buf(),
                message: format!(
                    "{} contains neither a `staged` nor a `lint-staged` field",
                    path.file_name()
                        .map_or("package manifest".into(), |n| n.to_string_lossy())
                ),
            });
    }

    let contents = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());

    let ordered: OrderedRules = match ext.as_deref() {
        Some("toml") => toml::from_str(&contents).map_err(|e| ConfigError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?,
        Some("json") => serde_json::from_str(&contents).map_err(|e| ConfigError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?,
        Some("yaml" | "yml") => {
            serde_yaml_ng::from_str(&contents).map_err(|e| ConfigError::Parse {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?
        }
        _ => {
            // Extensionless files (`.stagedrc`, `.lintstagedrc`): try JSON first, then YAML, which
            // can also start with a brace. Report the error of the format that it looks like.
            let looks_like_json = contents.trim_start().starts_with('{');
            serde_json::from_str(&contents)
                .or_else(|json_error| {
                    serde_yaml_ng::from_str(&contents).map_err(|yaml_error| {
                        if looks_like_json {
                            json_error.to_string()
                        } else {
                            yaml_error.to_string()
                        }
                    })
                })
                .map_err(|message| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message,
                })?
        }
    };

    finalize_loaded_config(path, ordered, options)
}

#[derive(Deserialize)]
struct PackageManifest {
    #[serde(default)]
    staged: Option<OrderedRules>,
    #[serde(rename = "lint-staged", default)]
    lint_staged: Option<OrderedRules>,
}

const LINT_STAGED_KEY: &str = "lint-staged";

/// The config in a manifest, and the key that it has there.
fn parse_package_manifest(
    path: &Path,
    options: &LoadOptions,
) -> Result<Option<(LoadedConfig, &'static str)>, ConfigError> {
    let contents = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let is_yaml = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"));

    // Stream directly into `OrderedRules` so rule declaration order is preserved without
    // `serde_json::Value`'s `BTreeMap` sorting. Fall back to `Value` only on error to distinguish
    // broken manifest syntax (`InvalidManifest`, skipped on auto-discovery) from an invalid
    // `staged`/`lint-staged` value inside an otherwise valid manifest (`Parse`, surfaced).
    let manifest = if is_yaml {
        match serde_yaml_ng::from_str::<PackageManifest>(&contents) {
            Ok(manifest) => manifest,
            Err(parse_err) => {
                let root: serde_yaml_ng::Value =
                    serde_yaml_ng::from_str(&contents).map_err(|e| {
                        ConfigError::InvalidManifest {
                            path: path.to_path_buf(),
                            message: e.to_string(),
                        }
                    })?;
                if !root.is_mapping() {
                    return Ok(None);
                }
                return Err(ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: parse_err.to_string(),
                });
            }
        }
    } else {
        match serde_json::from_str::<PackageManifest>(&contents) {
            Ok(manifest) => manifest,
            Err(parse_err) => {
                let root: serde_json::Value =
                    serde_json::from_str(&contents).map_err(|e| ConfigError::InvalidManifest {
                        path: path.to_path_buf(),
                        message: e.to_string(),
                    })?;
                if !root.is_object() {
                    return Ok(None);
                }
                return Err(ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: parse_err.to_string(),
                });
            }
        }
    };

    let (ordered, key) = match (manifest.staged, manifest.lint_staged) {
        (Some(staged), _) => (staged, "staged"),
        (None, Some(lint_staged)) => (lint_staged, LINT_STAGED_KEY),
        (None, None) => return Ok(None),
    };
    Ok(Some((finalize_loaded_config(path, ordered, options)?, key)))
}

pub fn relative_slash_path(target: &Path, base: &Path) -> String {
    let target_comps: Vec<Component<'_>> = target.components().collect();
    let base_comps: Vec<Component<'_>> = base.components().collect();

    let mut common = 0;
    while common < target_comps.len()
        && common < base_comps.len()
        && target_comps[common] == base_comps[common]
    {
        common += 1;
    }

    let mut parts: Vec<String> = Vec::new();
    for comp in &base_comps[common..] {
        if matches!(comp, Component::Normal(_)) {
            parts.push("..".to_owned());
        }
    }
    for comp in &target_comps[common..] {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => parts.push("..".to_owned()),
            _ => {}
        }
    }

    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn options(check: bool) -> LoadOptions {
        LoadOptions {
            cancel: CancelToken::new(),
            quiet: true,
            check,
        }
    }

    /// Load `text` as a config file with this name.
    fn load(name: &str, text: &str, check: bool) -> Result<LoadedConfig, String> {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "staged-config-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        let loaded = parse_file(&path, &options(check)).map_err(|err| err.to_string());
        let _ = fs::remove_dir_all(&dir);
        loaded
    }

    fn rules(config: &LoadedConfig) -> &[StaticRule] {
        match &config.rules {
            ConfigRules::Static(rules) => &rules.rules,
            ConfigRules::Js(_) => panic!("expected static rules"),
        }
    }

    /// One line per rule, to compare formats.
    fn describe(config: &LoadedConfig) -> Vec<String> {
        rules(config)
            .iter()
            .map(|rule| {
                let steps: Vec<Vec<String>> = rule
                    .steps
                    .iter()
                    .map(|step| {
                        step.iter()
                            .map(|c| {
                                format!("{}{}", c.title, if c.append_files { " +" } else { "" })
                            })
                            .collect()
                    })
                    .collect();
                let access = rule.access;
                format!(
                    "{} {:?} {access:?} {steps:?} {:?}",
                    rule.label, rule.files, rule.inputs
                )
            })
            .collect()
    }

    #[test]
    fn nested_arrays_become_parallel_steps() {
        let config = load(
            "a.json",
            r#"{ "*.ts": ["a --x", ["b", "c 'd e'"], "f"], "*.md": "g" }"#,
            false,
        )
        .unwrap();
        let titles: Vec<(&str, Vec<Vec<&str>>)> = rules(&config)
            .iter()
            .map(|rule| {
                let steps = rule.steps.iter();
                let titles = steps.map(|step| step.iter().map(|c| c.title.as_str()).collect());
                (rule.label.as_str(), titles.collect())
            })
            .collect();
        assert_eq!(
            titles,
            [
                ("*.ts", vec![vec!["a --x"], vec!["b", "c 'd e'"], vec!["f"]]),
                ("*.md", vec![vec!["g"]]),
            ]
        );
        assert_eq!(rules(&config)[0].steps[1][1].args, ["d e"]);
    }

    #[test]
    fn named_rules_mean_the_same_in_every_format() {
        let json = r#"{
            "$schema": "https://example.com/schema.json",
            "format": { "files": "*.{ts,md}", "fix": "oxfmt" },
            "types": {
                "files": ["*.ts", "!*.d.ts"],
                "check": ["tsc", ["a", "b"]],
                "passFiles": false,
                "inputs": ["src/**/*.ts", "tsconfig.json"]
            },
            "*.css": "stylelint"
        }"#;
        let yaml = r#"
$schema: https://example.com/schema.json
format: { files: "*.{ts,md}", fix: oxfmt }
types:
  files: ["*.ts", "!*.d.ts"]
  check: [tsc, [a, b]]
  passFiles: false
  inputs: [src/**/*.ts, tsconfig.json]
"*.css": stylelint
"#;
        // In TOML, plain values come before tables.
        let toml = r#"
"$schema" = "https://example.com/schema.json"
"*.css" = "stylelint"

[format]
files = "*.{ts,md}"
fix = "oxfmt"

[types]
files = ["*.ts", "!*.d.ts"]
check = ["tsc", ["a", "b"]]
passFiles = false
inputs = ["src/**/*.ts", "tsconfig.json"]
"#;
        let expected = describe(&load("staged.json", json, false).unwrap());
        assert_eq!(expected.len(), 3);
        assert!(expected[0].starts_with("format "), "{expected:?}");
        assert!(
            expected[0].contains(r#"Some(Writes) [["oxfmt +"]] []"#),
            "{expected:?}"
        );
        assert!(
            expected[1]
                .contains(r#"Some(Reads) [["tsc"], ["a", "b"]] ["src/**/*.ts", "tsconfig.json"]"#),
            "{expected:?}"
        );
        assert!(
            expected[2].contains(r#"None [["stylelint +"]] []"#),
            "{expected:?}"
        );

        assert_eq!(
            describe(&load("staged.yaml", yaml, false).unwrap()),
            expected
        );
        let mut from_toml = describe(&load("staged.toml", toml, false).unwrap());
        from_toml.rotate_left(1);
        assert_eq!(from_toml, expected);
        let manifest = format!(r#"{{ "name": "x", "staged": {json} }}"#);
        assert_eq!(
            describe(&load("package.json", &manifest, false).unwrap()),
            expected
        );
    }

    #[test]
    fn check_mode_prefers_the_check_command() {
        let text = r#"{
            "both": { "files": "*", "fix": "eslint --fix", "check": "eslint" },
            "fix": { "files": "*", "fix": "oxfmt" },
            "check": { "files": "*", "check": "tsc" }
        }"#;
        let commands = |check| -> Vec<(String, Option<Access>)> {
            let config = load("staged.json", text, check).unwrap();
            let rules = rules(&config).iter();
            rules
                .map(|rule| (rule.steps[0][0].title.clone(), rule.access))
                .collect()
        };
        let (reads, writes) = (Some(Access::Reads), Some(Access::Writes));
        assert_eq!(
            commands(false),
            [
                ("eslint --fix".into(), writes),
                ("oxfmt".into(), writes),
                ("tsc".into(), reads)
            ]
        );
        assert_eq!(
            commands(true),
            [
                ("eslint".into(), reads),
                ("oxfmt".into(), writes),
                ("tsc".into(), reads)
            ]
        );
    }

    #[test]
    fn mistakes_in_a_named_rule_are_explained() {
        for (rule, message) in [
            (
                r#"{ "files": "*.ts" }"#,
                "rule `lint` needs a `fix` or a `check` command",
            ),
            (
                r#"{ "files": "*.ts", "fix": [] }"#,
                "rule `lint` needs a `fix` or a `check` command",
            ),
            (
                r#"{ "files": [], "fix": "x" }"#,
                "rule `lint` has an empty `files` list",
            ),
            (r#"{ "fix": "x" }"#, "missing field `files`"),
            (
                r#"{ "files": "*", "fix": "x", "input": "a" }"#,
                "unknown field `input`, expected one of `files`, `fix`, `check`, `passFiles`, `inputs`",
            ),
            (
                "3",
                "a command, a list of commands, or a rule with `files` and `fix` or `check`",
            ),
        ] {
            let text = format!(r#"{{ "lint": {rule} }}"#);
            let error = load("staged.json", &text, false).err().expect(rule);
            assert!(error.contains(message), "{rule}: {error}");
        }
    }

    #[test]
    fn package_manifest_preserves_rule_declaration_order() {
        let dir = std::env::temp_dir().join(format!(
            "staged-pkg-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        let pkg_json = dir.join("package.json");
        fs::write(
            &pkg_json,
            r#"{ "name": "order-test", "lint-staged": { "*.ts": "eslint --fix", "*": "prettier --write" } }"#,
        )
        .unwrap();
        let (cfg, key) = parse_package_manifest(&pkg_json, &options(false))
            .unwrap()
            .unwrap();
        assert_eq!(key, "lint-staged");
        let ConfigRules::Static(rules) = cfg.rules else {
            panic!("expected static rules");
        };
        let patterns: Vec<&str> = rules.rules.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(patterns, vec!["*.ts", "*"]);

        let pkg_yaml = dir.join("package.yaml");
        fs::write(
            &pkg_yaml,
            "name: order-test\nlint-staged:\n  '*.ts': eslint --fix\n  '*': prettier --write\n",
        )
        .unwrap();
        let (cfg_yaml, _) = parse_package_manifest(&pkg_yaml, &options(false))
            .unwrap()
            .unwrap();
        let ConfigRules::Static(yaml_rules) = cfg_yaml.rules else {
            panic!("expected static rules");
        };
        let yaml_patterns: Vec<&str> = yaml_rules.rules.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(yaml_patterns, vec!["*.ts", "*"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_config_from_stdin_ends_with_the_line_that_closes_it() {
        /// A pipe that nobody closes.
        struct Open<'a>(&'a [u8]);
        impl Read for Open<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.0.is_empty(), "would wait forever");
                self.0.read(buffer)
            }
        }

        let json = b"{\n  \"*.ts\": [\"a\", \"b\"],\n  \"*.md\": \"c {}\"\n}\n";
        let config = parse_stdin(Open(json), &options(false)).ok().unwrap();
        assert_eq!(describe(&config).len(), 2);

        for (text, message) in [
            ("{ \"*.ts\": \"a\"", "EOF while parsing an object"),
            ("", "EOF while parsing a value"),
            ("[]", "invalid type: sequence"),
            ("{ \"*.ts\": \"a\" }junk\n", "text after the config"),
            ("{ \"*.ts\": \"a\" } }", "text after the config"),
        ] {
            let error = parse_stdin(text.as_bytes(), &options(false)).err().unwrap();
            let error = error.to_string();
            assert!(
                error.starts_with("failed to read config from stdin: ") && error.contains(message),
                "{error}"
            );
        }
    }
}
