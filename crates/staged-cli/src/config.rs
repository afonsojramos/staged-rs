use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use staged_core::{
    CancelToken, CommandResolver, CommandSpec, ResolveContext, ResolveError, ResolvedTask,
    StaticRule, StaticRules, TaskAction,
};

use crate::js_config::{ExplicitJsResolver, LoadedJsConfig, canonicalize_clean, is_js_config_path};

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
    pub quiet: bool,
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
                quiet: self.quiet,
            }
            .resolve(ctx),
        }
    }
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

/// Custom ordered map wrapper so JSON/YAML/TOML rule declaration order is preserved without
/// needing extra crate features (declaration order matters with `--serialize-overlapping`).
struct OrderedRules(Vec<StaticRule>);

impl<'de> Deserialize<'de> for OrderedRules {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RulesVisitor;

        impl<'de> Visitor<'de> for RulesVisitor {
            type Value = OrderedRules;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping from glob pattern to command string or array")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut rules = Vec::new();
                while let Some((pattern, cmds)) = map.next_entry::<String, CommandList>()? {
                    let steps = cmds.into_steps();
                    if !steps.is_empty() {
                        rules.push(StaticRule::with_steps(pattern, steps));
                    }
                }
                Ok(OrderedRules(rules))
            }
        }

        deserializer.deserialize_map(RulesVisitor)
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
    cancel: CancelToken,
    quiet: bool,
) -> Result<LoadedConfig, ConfigError> {
    parse_file(path, Some(cwd), cancel, quiet)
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
                if !matches!(*name, "package.json" | "package.yaml" | "package.yml") {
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
pub fn find_config_in_dir(
    dir: &Path,
    cancel: &CancelToken,
    quiet: bool,
) -> Result<Option<LoadedConfig>, ConfigError> {
    for name in CANDIDATE_FILES {
        let candidate = dir.join(name);
        if !candidate.is_file() {
            continue;
        }
        if matches!(*name, "package.json" | "package.yaml" | "package.yml") {
            match parse_package_manifest(&candidate) {
                Ok(Some(cfg)) => return Ok(Some(cfg)),
                // Skip manifests without a staged key or with invalid manifest syntax.
                Ok(None) | Err(ConfigError::InvalidManifest { .. }) => continue,
                // Propagate invalid `staged`/`lint-staged` field values inside a valid manifest.
                Err(err) => return Err(err),
            }
        }
        return parse_file(&candidate, None, cancel.clone(), quiet).map(Some);
    }
    Ok(None)
}

/// Multi-directory monorepo config resolver (matching `lint-staged` 17):
/// each staged file is matched against its closest ancestor config directory up to `repo_root`,
/// with commands executed in that config's directory.
pub struct MultiDirConfigResolver {
    pub relative: bool,
    pub quiet: bool,
    pub cancel: CancelToken,
}

/// A loaded config plus `(repo_path, path_relative_to_config_dir, abs_path)` tuples in its scope.
type ConfigScope = (Arc<LoadedConfig>, Vec<(String, String, PathBuf)>);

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

            let config = find_closest_config(
                start_dir,
                &canonical_root,
                &self.cancel,
                self.quiet,
                &mut dir_cache,
            )
            .map_err(|e| ResolveError::Custom(e.to_string()))?;

            if let Some(cfg) = config {
                let rel_to_cfg = relative_slash_path(&abs, &cfg.dir);
                grouped
                    .entry(cfg.path.clone())
                    .or_insert_with(|| (Arc::clone(&cfg), Vec::new()))
                    .1
                    .push((file.repo_path.clone(), rel_to_cfg, file.abs_path.clone()));
            }
        }

        if grouped.is_empty() {
            // If no config exists even at cwd/repo_root, surface ConfigError::NotFound cleanly
            // (matching lint-staged exiting non-zero when no config exists in the repo).
            let canonical_cwd = canonicalize_clean(ctx.cwd);
            let fallback = find_closest_config(
                &canonical_cwd,
                &canonical_root,
                &self.cancel,
                self.quiet,
                &mut dir_cache,
            )
            .map_err(|e| ResolveError::Custom(e.to_string()))?;
            if fallback.is_none() {
                return Err(ResolveError::Custom(ConfigError::NotFound.to_string()));
            }
            return Ok(Vec::new());
        }

        let mut tasks = Vec::new();
        let multiple_configs = grouped.len() > 1;

        for (_cfg_path, (cfg, files)) in grouped {
            if !self.quiet {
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

            match &cfg.rules {
                ConfigRules::Static(static_rules) => {
                    for rule in &static_rules.rules {
                        let compiled = ctx.matcher.compile(&rule.pattern).map_err(|source| {
                            ResolveError::InvalidGlob {
                                pattern: rule.pattern.clone(),
                                source,
                            }
                        })?;

                        let allow_outside = rule.pattern.starts_with("..");
                        let matched_repo_paths: Vec<String> = files
                            .iter()
                            .filter(|(_, rel, _)| {
                                if !allow_outside && (rel.starts_with("../") || rel == "..") {
                                    return false;
                                }
                                compiled.is_match(rel)
                            })
                            .map(|(repo_path, _, _)| repo_path.clone())
                            .collect();

                        if !matched_repo_paths.is_empty() {
                            let steps = rule
                                .steps
                                .iter()
                                .map(|step| {
                                    step.iter()
                                        .map(|cmd| {
                                            let mut c = cmd.clone();
                                            c.cwd = Some(cfg.dir.clone());
                                            TaskAction::Command(c)
                                        })
                                        .collect()
                                })
                                .collect();

                            tasks.push(ResolvedTask {
                                label: format!("{cfg_rel_prefix}{}", rule.pattern),
                                steps,
                                files: matched_repo_paths,
                            });
                        }
                    }
                }
                ConfigRules::Js(js_cfg) => {
                    for (index, rule) in js_cfg.rules.iter().enumerate() {
                        let compiled = ctx.matcher.compile(&rule.pattern).map_err(|source| {
                            ResolveError::InvalidGlob {
                                pattern: rule.pattern.clone(),
                                source,
                            }
                        })?;

                        let allow_outside = rule.pattern.starts_with("..");
                        let mut matched_repo_paths = Vec::new();
                        let mut fn_files = Vec::new();
                        for (repo_path, rel, abs) in &files {
                            if !allow_outside && (rel.starts_with("../") || rel == "..") {
                                continue;
                            }
                            if compiled.is_match(rel) {
                                matched_repo_paths.push(repo_path.clone());
                                if self.relative {
                                    fn_files.push(rel.clone());
                                } else {
                                    let p = abs.to_string_lossy();
                                    fn_files.push(if cfg!(windows) {
                                        p.replace('\\', "/")
                                    } else {
                                        p.into_owned()
                                    });
                                }
                            }
                        }

                        if !matched_repo_paths.is_empty() {
                            let steps = js_cfg.resolve_rule(
                                index,
                                &fn_files,
                                ctx.max_arg_length,
                                self.quiet,
                            )?;
                            if !steps.is_empty() {
                                tasks.push(ResolvedTask {
                                    label: format!("{cfg_rel_prefix}{}", rule.pattern),
                                    steps,
                                    files: matched_repo_paths,
                                });
                            }
                        }
                    }
                }
            }
        }

        Ok(tasks)
    }
}

fn find_closest_config(
    start_dir: &Path,
    repo_root: &Path,
    cancel: &CancelToken,
    quiet: bool,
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
        if let Some(cfg) = find_config_in_dir(dir, cancel, quiet)? {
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

fn finalize_loaded_config(path: &Path, ordered: OrderedRules) -> Result<LoadedConfig, ConfigError> {
    if ordered.0.is_empty() {
        return Err(ConfigError::Empty {
            path: path.to_path_buf(),
        });
    }
    let mut warnings = Vec::new();
    let mut uses_git_add = false;
    let mut rules = Vec::with_capacity(ordered.0.len());
    for mut rule in ordered.0 {
        let fixed = staged_core::glob::fix_incorrect_braces(&rule.pattern);
        if fixed != rule.pattern {
            warnings.push(format!(
                "⚠ Detected incorrect braces with only single value: `{}`. Reformatted as: `{fixed}`",
                rule.pattern
            ));
            rule.pattern = fixed;
        }
        if rule
            .steps
            .iter()
            .any(|step| step.iter().any(|cmd| cmd.title.contains("git add")))
        {
            uses_git_add = true;
        }
        rules.push(rule);
    }
    if uses_git_add {
        warnings.push(
            "⚠ Some of your tasks use `git add` command. Please remove it from the config since all modifications made by tasks will be automatically added to the git commit index."
                .to_owned(),
        );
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
    cancel: CancelToken,
    quiet: bool,
) -> Result<LoadedConfig, ConfigError> {
    if is_js_config_path(path) {
        let loaded = LoadedJsConfig::load(path, explicit_cwd, cancel, quiet)?;
        return Ok(LoadedConfig {
            path: loaded.path.clone(),
            dir: loaded.dir.clone(),
            warnings: loaded.warnings.clone(),
            rules: ConfigRules::Js(loaded),
        });
    }
    if path.file_name().is_some_and(|name| {
        matches!(
            name.to_str(),
            Some("package.json" | "package.yaml" | "package.yml")
        )
    }) {
        return parse_package_manifest(path)?.ok_or_else(|| ConfigError::Parse {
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
            // Extensionless files (`.stagedrc`, `.lintstagedrc`): try JSON first, then YAML.
            if contents.trim_start().starts_with('{') {
                serde_json::from_str(&contents).map_err(|e| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })?
            } else {
                serde_yaml_ng::from_str(&contents).map_err(|e| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })?
            }
        }
    };

    finalize_loaded_config(path, ordered)
}

#[derive(Deserialize)]
struct PackageManifest {
    #[serde(default)]
    staged: Option<OrderedRules>,
    #[serde(rename = "lint-staged", default)]
    lint_staged: Option<OrderedRules>,
}

fn parse_package_manifest(path: &Path) -> Result<Option<LoadedConfig>, ConfigError> {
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
    finalize_loaded_config(path, ordered).map(Some)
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
    use super::*;

    #[test]
    fn nested_arrays_become_parallel_steps() {
        let OrderedRules(rules) =
            serde_json::from_str(r#"{ "*.ts": ["a --x", ["b", "c 'd e'"], "f"], "*.md": "g" }"#)
                .unwrap();
        let titles: Vec<(String, Vec<Vec<String>>)> = rules
            .iter()
            .map(|rule| {
                let steps = rule
                    .steps
                    .iter()
                    .map(|step| step.iter().map(|c| c.title.clone()).collect())
                    .collect();
                (rule.pattern.clone(), steps)
            })
            .collect();
        assert_eq!(
            titles,
            [
                (
                    "*.ts".to_owned(),
                    vec![
                        vec!["a --x".to_owned()],
                        vec!["b".to_owned(), "c 'd e'".to_owned()],
                        vec!["f".to_owned()],
                    ]
                ),
                ("*.md".to_owned(), vec![vec!["g".to_owned()]]),
            ]
        );
        assert_eq!(rules[0].steps[1][1].args, ["d e"]);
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
        let cfg = parse_package_manifest(&pkg_json).unwrap().unwrap();
        let ConfigRules::Static(rules) = cfg.rules else {
            panic!("expected static rules");
        };
        let patterns: Vec<&str> = rules.rules.iter().map(|r| r.pattern.as_str()).collect();
        assert_eq!(patterns, vec!["*.ts", "*"]);

        let pkg_yaml = dir.join("package.yaml");
        fs::write(
            &pkg_yaml,
            "name: order-test\nlint-staged:\n  '*.ts': eslint --fix\n  '*': prettier --write\n",
        )
        .unwrap();
        let cfg_yaml = parse_package_manifest(&pkg_yaml).unwrap().unwrap();
        let ConfigRules::Static(yaml_rules) = cfg_yaml.rules else {
            panic!("expected static rules");
        };
        let yaml_patterns: Vec<&str> = yaml_rules
            .rules
            .iter()
            .map(|r| r.pattern.as_str())
            .collect();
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
            quiet: true,
            cancel: CancelToken::new(),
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
