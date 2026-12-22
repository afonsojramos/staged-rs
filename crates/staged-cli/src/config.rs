use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use staged_core::git::Git;
use staged_core::{
    Access, CancelToken, CommandResolver, CommandSpec, FilePatterns, ResolveContext, ResolveError,
    ResolvedTask, StaticRule, StaticRules, TaskAction,
};

use crate::js_config::{
    ExplicitJsResolver, LoadedJsConfig, canonicalize_clean, is_js_config_path, js_path,
};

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
        }
    }
}

impl std::error::Error for ConfigError {}

pub enum ConfigRules {
    Static(StaticRules),
    Js(LoadedJsConfig),
}

pub struct LoadedConfig {
    pub path: PathBuf,
    pub dir: PathBuf,
    pub rules: ConfigRules,
    pub warnings: Vec<String>,
}

/// Resolver wrapper for an explicitly passed `--config <path>` (static or JS/TS).
pub struct ExplicitConfigResolver<'a> {
    pub config: &'a LoadedConfig,
    pub relative: bool,
}

impl CommandResolver for ExplicitConfigResolver<'_> {
    fn is_pure(&self) -> bool {
        match &self.config.rules {
            ConfigRules::Static(_) => true,
            ConfigRules::Js(js) => !js.has_dynamic_rules(),
        }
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

const CANDIDATE_FILES: &[&str] = &[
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

pub fn load_explicit_config(
    path: &Path,
    cwd: &Path,
    options: &LoadOptions,
) -> Result<LoadedConfig, ConfigError> {
    parse_file(path, Some(cwd), options)
}

/// Fast check for whether the closest config for `start_dir` (walking up to `repo_root`) could
/// be a JS/TS config file, without parsing configs or spawning Node.
///
/// Stops early at any non-manifest static config (which shadows ancestor configs). Keeps walking
/// past `package.{json,yaml,yml}` because a manifest without a `staged`/`lint-staged` key falls
/// through to ancestor configs.
fn closest_config_might_be_js(
    start_dir: &Path,
    repo_root: &Path,
    cache: &mut HashMap<PathBuf, bool>,
) -> bool {
    let mut visited = Vec::new();
    let mut cur = Some(start_dir);
    let mut found_js = false;

    while let Some(dir) = cur {
        if let Some(&cached) = cache.get(dir) {
            found_js = cached;
            break;
        }
        let mut shadowed_by_static = false;
        for name in CANDIDATE_FILES {
            let candidate = dir.join(name);
            if candidate.is_file() {
                if is_js_config_path(&candidate) {
                    found_js = true;
                    break;
                }
                if !is_manifest(name) {
                    shadowed_by_static = true;
                    break;
                }
            }
        }
        visited.push(dir.to_path_buf());
        if found_js || shadowed_by_static || dir == repo_root {
            break;
        }
        cur = dir.parent();
    }

    for dir in visited {
        cache.insert(dir, found_js);
    }
    found_js
}

/// Discover a single config in `dir` (ignoring broken `package.{json,yaml,yml}` manifest syntax
/// during auto-discovery, while still surfacing invalid `staged`/`lint-staged` values).
fn find_config_in_dir(
    dir: &Path,
    options: &LoadOptions,
) -> Result<Option<LoadedConfig>, ConfigError> {
    for name in CANDIDATE_FILES {
        let candidate = dir.join(name);
        if !candidate.is_file() {
            continue;
        }
        if is_manifest(name) {
            match parse_package_manifest(&candidate, options) {
                Ok(Some(cfg)) => return Ok(Some(cfg)),
                // Skip manifests without a staged key or with invalid manifest syntax.
                Ok(None) | Err(ConfigError::InvalidManifest { .. }) => continue,
                // Propagate invalid `staged`/`lint-staged` field values inside a valid manifest.
                Err(err) => return Err(err),
            }
        }
        return parse_file(&candidate, None, options).map(Some);
    }
    Ok(None)
}

/// Multi-directory monorepo config resolver (matching `lint-staged` 17):
/// each staged file is matched against its closest ancestor config directory up to `repo_root`,
/// with commands executed in that config's directory.
pub struct MultiDirConfigResolver {
    pub relative: bool,
    pub load: LoadOptions,
}

/// A loaded config and the staged files it applies to.
struct ConfigScope {
    config: Arc<LoadedConfig>,
    files: Vec<ScopedFile>,
}

struct ScopedFile {
    repo_path: String,
    /// Path relative to the config's directory, which its globs match.
    relative: String,
    absolute: PathBuf,
}

impl ConfigScope {
    fn matching(&self, patterns: &FilePatterns) -> Result<Vec<&ScopedFile>, ResolveError> {
        let compiled = patterns.compile()?;
        Ok(self
            .files
            .iter()
            .filter(|file| compiled.matches(&file.relative))
            .collect())
    }
}

fn repo_paths(files: &[&ScopedFile]) -> Vec<String> {
    files.iter().map(|file| file.repo_path.clone()).collect()
}

impl CommandResolver for MultiDirConfigResolver {
    fn is_pure(&self) -> bool {
        false
    }

    fn is_pure_for(&self, ctx: &ResolveContext<'_>) -> bool {
        let canonical_root = canonicalize_clean(ctx.repo_root);
        let mut dir_cache: HashMap<PathBuf, bool> = HashMap::new();
        for file in ctx.staged_files {
            let abs = canonicalize_clean(&file.abs_path);
            let start_dir = abs.parent().unwrap_or(&canonical_root);
            if closest_config_might_be_js(start_dir, &canonical_root, &mut dir_cache) {
                return false;
            }
        }
        let canonical_cwd = canonicalize_clean(ctx.cwd);
        !closest_config_might_be_js(&canonical_cwd, &canonical_root, &mut dir_cache)
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let canonical_root = canonicalize_clean(ctx.repo_root);

        // Cache per-directory lookup results so thousands of files in the same dir hit disk once.
        let mut dir_cache: HashMap<PathBuf, Option<Arc<LoadedConfig>>> = HashMap::new();
        // Map config file path -> (LoadedConfig, matched files in that config's scope).
        let mut grouped: BTreeMap<PathBuf, ConfigScope> = BTreeMap::new();

        for file in ctx.staged_files {
            let abs = canonicalize_clean(&file.abs_path);
            let start_dir = abs.parent().unwrap_or(&canonical_root);

            let config =
                find_closest_config(start_dir, &canonical_root, &self.load, &mut dir_cache)
                    .map_err(|e| ResolveError::Custom(e.to_string()))?;

            if let Some(cfg) = config {
                let rel_to_cfg = relative_slash_path(&abs, &cfg.dir);
                grouped
                    .entry(cfg.path.clone())
                    .or_insert_with(|| ConfigScope {
                        config: Arc::clone(&cfg),
                        files: Vec::new(),
                    })
                    .files
                    .push(ScopedFile {
                        repo_path: file.repo_path.clone(),
                        relative: rel_to_cfg,
                        absolute: file.abs_path.clone(),
                    });
            }
        }

        if grouped.is_empty() {
            // If no config exists even at cwd/repo_root, surface ConfigError::NotFound cleanly
            // (matching lint-staged exiting non-zero when no config exists in the repo).
            let canonical_cwd = canonicalize_clean(ctx.cwd);
            let fallback =
                find_closest_config(&canonical_cwd, &canonical_root, &self.load, &mut dir_cache)
                    .map_err(|e| ResolveError::Custom(e.to_string()))?;
            // Like lint-staged, only fail when the whole repository has no config: in a monorepo,
            // the staged files can all be outside the packages that have one.
            if fallback.is_none() && !has_config_anywhere(&canonical_root, &self.load) {
                return Err(ResolveError::Custom(ConfigError::NotFound.to_string()));
            }
            return Ok(Vec::new());
        }

        let mut tasks = Vec::new();
        let multiple_configs = grouped.len() > 1;

        for scope in grouped.into_values() {
            let cfg = &scope.config;
            if !self.load.quiet {
                for warning in &cfg.warnings {
                    say!("{warning}");
                }
            }
            let cfg_rel_prefix = if multiple_configs {
                let rel = relative_slash_path(&cfg.dir, &canonical_root);
                if rel == "." {
                    String::new()
                } else {
                    format!("{rel}: ")
                }
            } else {
                String::new()
            };
            let mut push = |mut task: ResolvedTask| {
                task.label.insert_str(0, &cfg_rel_prefix);
                tasks.push(task);
            };

            match &cfg.rules {
                ConfigRules::Static(static_rules) => {
                    for rule in &static_rules.rules {
                        let matched = scope.matching(&rule.files)?;
                        if matched.is_empty() {
                            continue;
                        }
                        let mut task =
                            rule.task(&canonical_root, &cfg.dir, repo_paths(&matched))?;
                        for action in task.steps.iter_mut().flatten() {
                            if let TaskAction::Command(command) = action {
                                command.cwd = Some(cfg.dir.clone());
                            }
                        }
                        push(task);
                    }
                }
                ConfigRules::Js(js_cfg) => {
                    for (index, rule) in js_cfg.rules.iter().enumerate() {
                        let matched = scope.matching(&rule.patterns())?;
                        if matched.is_empty() {
                            continue;
                        }
                        let arguments: Vec<String> = matched
                            .iter()
                            .map(|file| {
                                if self.relative {
                                    file.relative.clone()
                                } else {
                                    js_path(&file.absolute)
                                }
                            })
                            .collect();
                        let files = repo_paths(&matched);
                        if let Some(task) =
                            js_cfg.task(index, files, &arguments, &canonical_root, ctx)?
                        {
                            push(task);
                        }
                    }
                }
            }
        }

        Ok(tasks)
    }
}

/// Whether Git lists a config file in any directory. Files that Git ignores do not count.
fn has_config_anywhere(repo_root: &Path, options: &LoadOptions) -> bool {
    let listed = Git::new(repo_root).run(&[
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ]);
    let listed = listed.unwrap_or_default();
    listed
        .split(|&byte| byte == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .any(|path| {
            let name = path.rsplit('/').next().unwrap_or(path);
            let file = repo_root.join(path);
            CANDIDATE_FILES.contains(&name)
                && file.is_file()
                // Most packages have a manifest without rules.
                && (!is_manifest(name)
                    || matches!(parse_package_manifest(&file, options), Ok(Some(_))))
        })
}

fn is_manifest(name: &str) -> bool {
    matches!(name, "package.json" | "package.yaml" | "package.yml")
}

fn find_closest_config(
    start_dir: &Path,
    repo_root: &Path,
    options: &LoadOptions,
    cache: &mut HashMap<PathBuf, Option<Arc<LoadedConfig>>>,
) -> Result<Option<Arc<LoadedConfig>>, ConfigError> {
    let mut visited = Vec::new();
    let mut cur = Some(start_dir);
    let mut found: Option<Arc<LoadedConfig>> = None;

    while let Some(dir) = cur {
        if let Some(cached) = cache.get(dir) {
            found.clone_from(cached);
            break;
        }
        if let Some(cfg) = find_config_in_dir(dir, options)? {
            let arc = Arc::new(cfg);
            cache.insert(dir.to_path_buf(), Some(Arc::clone(&arc)));
            found = Some(arc);
            break;
        }
        visited.push(dir.to_path_buf());
        if dir == repo_root {
            break;
        }
        cur = dir.parent();
    }

    for dir in visited {
        cache.insert(dir, found.clone());
    }
    Ok(found)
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

    let canonical = canonicalize_clean(path);
    let dir = canonical
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);

    Ok(LoadedConfig {
        path: canonical,
        dir,
        rules: ConfigRules::Static(StaticRules::new(rules)),
        warnings,
    })
}

fn parse_file(
    path: &Path,
    explicit_cwd: Option<&Path>,
    options: &LoadOptions,
) -> Result<LoadedConfig, ConfigError> {
    if is_js_config_path(path) {
        let loaded = LoadedJsConfig::load(path, explicit_cwd, options)?;
        return Ok(LoadedConfig {
            path: loaded.path.clone(),
            dir: loaded.dir.clone(),
            warnings: loaded.warnings.clone(),
            rules: ConfigRules::Js(loaded),
        });
    }
    if path
        .file_name()
        .is_some_and(|name| name.to_str().is_some_and(is_manifest))
    {
        return parse_package_manifest(path, options)?.ok_or_else(|| ConfigError::Parse {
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

fn parse_package_manifest(
    path: &Path,
    options: &LoadOptions,
) -> Result<Option<LoadedConfig>, ConfigError> {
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

    let Some(ordered) = manifest.staged.or(manifest.lint_staged) else {
        return Ok(None);
    };
    finalize_loaded_config(path, ordered, options).map(Some)
}

fn relative_slash_path(target: &Path, base: &Path) -> String {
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
        let loaded = parse_file(&path, None, &options(check)).map_err(|err| err.to_string());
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
        let cfg = parse_package_manifest(&pkg_json, &options(false))
            .unwrap()
            .unwrap();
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
        let cfg_yaml = parse_package_manifest(&pkg_yaml, &options(false))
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
    fn multi_dir_purity_detects_subpackage_js_config() {
        let dir = std::env::temp_dir().join(format!(
            "staged-purity-mono-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("packages/app/src")).unwrap();
        fs::write(dir.join(".stagedrc.json"), r#"{ "*.md": "true" }"#).unwrap();
        fs::write(
            dir.join("packages/app/lint-staged.config.mjs"),
            "export default { '*.ts': () => 'true' };\n",
        )
        .unwrap();
        fs::write(dir.join("README.md"), "hi\n").unwrap();
        fs::write(dir.join("packages/app/src/a.ts"), "export {};\n").unwrap();

        let resolver = MultiDirConfigResolver {
            relative: false,
            load: options(false),
        };
        let matcher = staged_core::GlobMatcher;

        // Only a root file staged -> closest config is static `.stagedrc.json` -> pure fast path.
        let root_file = staged_core::StagedFile {
            repo_path: "README.md".into(),
            cwd_rel_path: "README.md".into(),
            abs_path: dir.join("README.md"),
            state: staged_core::StagedState::FullyStaged,
        };
        let root_ctx = ResolveContext {
            repo_root: &dir,
            cwd: &dir,
            staged_files: std::slice::from_ref(&root_file),
            matcher: &matcher,
            max_arg_length: 8192,
        };
        assert!(resolver.is_pure_for(&root_ctx));

        // Sub-package file staged -> closest config is `packages/app/lint-staged.config.mjs` -> impure!
        let sub_file = staged_core::StagedFile {
            repo_path: "packages/app/src/a.ts".into(),
            cwd_rel_path: "packages/app/src/a.ts".into(),
            abs_path: dir.join("packages/app/src/a.ts"),
            state: staged_core::StagedState::FullyStaged,
        };
        let sub_ctx = ResolveContext {
            repo_root: &dir,
            cwd: &dir,
            staged_files: std::slice::from_ref(&sub_file),
            matcher: &matcher,
            max_arg_length: 8192,
        };
        assert!(!resolver.is_pure_for(&sub_ctx));

        let _ = fs::remove_dir_all(&dir);
    }
}
