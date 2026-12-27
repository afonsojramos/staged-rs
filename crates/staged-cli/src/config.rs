use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Unexpected, Visitor};
use staged_core::{Access, CancelToken, CommandSpec, FilePatterns, StaticRule, StaticRules};

use crate::js_config::{LoadedJsConfig, is_js_config_path};
use crate::{braces, js_text};

#[derive(Debug, Clone)]
pub enum ConfigError {
    NotFound,
    Empty {
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        message: String,
    },
    /// The file is not valid, or has no config. lint-staged goes on without it, but fails for a
    /// config with wrong values, which is [`Self::Parse`] or [`Self::Empty`].
    Unreadable {
        path: PathBuf,
        message: String,
    },
    Parse {
        path: PathBuf,
        message: String,
    },
    Stdin(String),
    /// Git cannot say which configs there are.
    Listing(String),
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
            Self::Io { path, message } => {
                write!(f, "failed to read config `{}`: {message}", path.display())
            }
            Self::Unreadable { path, message } | Self::Parse { path, message } => {
                write!(f, "failed to parse config `{}`: {message}", path.display())
            }
            Self::Stdin(message) => write!(f, "failed to read config from stdin: {message}"),
            Self::Listing(message) => write!(f, "failed to look for configs: {message}"),
            Self::Hidden(path) => write!(
                f,
                "`--hide-all` hides the config `{path}`, because Git does not track it. Run `git add` on it first",
                path = path.display()
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

impl ConfigError {
    /// Whether lint-staged goes on without the config.
    pub fn is_unreadable(&self) -> bool {
        matches!(self, Self::Unreadable { .. } | Self::Io { .. })
    }
}

pub enum ConfigRules {
    Static(StaticRules),
    Js(LoadedJsConfig),
}

pub struct LoadedConfig {
    pub rules: ConfigRules,
    pub warnings: Vec<String>,
}

impl LoadedConfig {
    /// Whether Node.js has to call a function of it.
    pub fn needs_node(&self) -> bool {
        matches!(&self.rules, ConfigRules::Js(js) if js.needs_node)
    }

    /// Whether a rule can match files outside the directory of the config.
    pub fn reaches_outside(&self) -> bool {
        match &self.rules {
            ConfigRules::Static(rules) => rules.rules.iter().any(|r| r.files.reaches_outside()),
            ConfigRules::Js(js) => js.rules.iter().any(|r| r.patterns().reaches_outside()),
        }
    }
}

/// A file with the name of a config. It belongs to the directory where somebody put it, which is not
/// where a link leads to.
pub struct ConfigFile {
    pub path: PathBuf,
    /// Whether `lint-staged` reads it too, and it should mean the same.
    pub is_lint_staged: bool,
    pub content: Content,
}

pub enum Content {
    Rules(Arc<LoadedConfig>),
    /// A JavaScript config that is more than data is a program, which has to run first. Its text
    /// can prove that no pattern starts with `../`.
    Program {
        stays_inside: bool,
    },
    /// A manifest without rules, or one that is not valid.
    Nothing,
    Broken(ConfigError),
}

impl ConfigFile {
    pub fn read(path: PathBuf, options: &LoadOptions) -> Self {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut is_lint_staged =
            name.starts_with(".lintstagedrc") || name.starts_with("lint-staged.config.");
        let content = if is_js_config_path(&path) {
            // When nobody can read it, Node.js says why.
            let text = read(&path).unwrap_or_default();
            match parse_javascript(&path, &text, options) {
                Some(Ok(config)) => Content::Rules(Arc::new(config.into())),
                Some(Err(error)) => Content::Broken(error),
                None => Content::Program {
                    stays_inside: js_text::stays_inside(&text),
                },
            }
        } else if is_manifest(&*name) {
            match parse_package_manifest(&path, options) {
                Ok(Some((config, key))) => {
                    is_lint_staged = key == LINT_STAGED_KEY;
                    Content::Rules(Arc::new(config.into()))
                }
                Ok(None) | Err(ConfigError::Unreadable { .. }) => Content::Nothing,
                Err(error) => Content::Broken(error),
            }
        } else {
            match parse_file(&path, options) {
                Ok(config) => Content::Rules(Arc::new(config.into())),
                Err(error) => Content::Broken(error),
            }
        };
        Self {
            path,
            is_lint_staged,
            content,
        }
    }

    pub fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    pub fn rules(&self) -> Option<&Arc<LoadedConfig>> {
        match &self.content {
            Content::Rules(config) => Some(config),
            _ => None,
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
    /// Per-run cache of ancestor `package.json` module types.
    pub package_types: js_text::PackageTypeCache,
}

#[derive(Deserialize)]
#[serde(untagged, expecting = "expected a command, or a list of commands")]
enum CommandList {
    Single(String),
    Multiple(Vec<CommandEntry>),
}

/// One entry of a command array. A nested array runs its commands in parallel, as in
/// lint-staged 17: `["a", ["b", "c"], "d"]`.
#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "expected a command, or a list of commands to run in parallel"
)]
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
#[serde(untagged, expecting = "expected a glob, or a list of globs")]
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
struct NamedRule {
    files: OneOrMany,
    /// May change the files.
    fix: Option<CommandList>,
    /// Only reads.
    check: Option<CommandList>,
    /// Whether the commands get the names of the matched files.
    pass_files: bool,
    /// Everything that decides the result.
    inputs: Option<OneOrMany>,
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "camelCase")]
enum RuleOption {
    Files,
    Fix,
    Check,
    PassFiles,
    Inputs,
}

impl NamedRule {
    /// The last one of several equal options counts.
    fn from_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut files = None;
        let (mut fix, mut check, mut inputs) = (None, None, None);
        let mut pass_files = true;
        while let Some(option) = map.next_key()? {
            match option {
                RuleOption::Files => files = Some(map.next_value()?),
                RuleOption::Fix => fix = map.next_value()?,
                RuleOption::Check => check = map.next_value()?,
                RuleOption::PassFiles => pass_files = map.next_value()?,
                RuleOption::Inputs => inputs = map.next_value()?,
            }
        }
        Ok(Self {
            files: files.ok_or_else(|| serde::de::Error::missing_field("files"))?,
            fix,
            check,
            pass_files,
            inputs,
        })
    }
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
                NamedRule::from_map(map).map(RuleBody::Named)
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
                let mut rules: Vec<(String, RuleBody)> = Vec::new();
                let mut places: HashMap<String, usize> = HashMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == SCHEMA_KEY {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    }
                    let body = map
                        .next_value()
                        .map_err(|error| name_rule::<A::Error>(&key, error))?;
                    // As in JavaScript, the last one of several equal keys counts, in the place of
                    // the first.
                    match places.entry(key) {
                        Entry::Occupied(place) => rules[*place.get()].1 = body,
                        Entry::Vacant(place) => {
                            rules.push((place.key().clone(), body));
                            place.insert(rules.len() - 1);
                        }
                    }
                }
                Ok(OrderedRules(rules))
            }
        }

        deserializer.deserialize_map(RulesVisitor)
    }
}

/// Says in which rule a mistake is. YAML (`staged.lint.files: …`) and TOML (``… in `lint` ``) already
/// do that.
fn name_rule<E: serde::de::Error>(rule: &str, error: E) -> E {
    let message = error.to_string();
    let (place, _) = message.split_once(": ").unwrap_or_default();
    let is_named = format!(".{place}.").contains(&format!(".{rule}."))
        || message.contains(&format!("in `{rule}"));
    if is_named {
        error
    } else {
        E::custom(format_args!("in rule `{rule}`: {message}"))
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
    let fixed = braces::fix(pattern);
    if fixed != pattern {
        warnings.push(format!(
            "⚠ Detected incorrect braces with only single value: `{pattern}`. Reformatted as: `{fixed}`"
        ));
    }
    fixed
}

struct SelectedNamedRule<T> {
    files: Vec<String>,
    inputs: Vec<String>,
    access: Access,
    chosen: T,
}

/// Shared named-rule semantic validation across JSON/YAML/TOML/manifests and static/dynamic JS:
/// selects `fix` vs `check`, validates `inputs` requires a usable `check`, normalizes single-value
/// braces, and emits `--check` fallback warnings.
fn select_named_rule<T>(
    name: &str,
    files: Vec<String>,
    inputs: Vec<String>,
    fix: Option<T>,
    check: Option<T>,
    check_mode: bool,
    warnings: &mut Vec<String>,
) -> Result<SelectedNamedRule<T>, String> {
    let has_fix = fix.is_some();
    let has_check = check.is_some();
    if !has_fix && !has_check {
        return Err(format!("rule `{name}` needs a `fix` or a `check` command"));
    }
    if !inputs.is_empty() && !has_check {
        return Err(inputs_without_check(name));
    }
    let files = files
        .into_iter()
        .map(|pattern| fix_braces(&pattern, warnings))
        .collect();
    if check_mode && !has_check && has_fix {
        warnings.push(no_check_warning(name));
    }
    let inputs = inputs
        .into_iter()
        .map(|pattern| fix_braces(&pattern, warnings))
        .collect();
    let (access, chosen) = if check_mode {
        match check {
            Some(c) => (Access::Reads, c),
            None => (Access::Writes, fix.expect("checked non-empty above")),
        }
    } else {
        match fix {
            Some(f) => (Access::Writes, f),
            None => (Access::Reads, check.expect("checked non-empty above")),
        }
    };
    Ok(SelectedNamedRule {
        files,
        inputs,
        access,
        chosen,
    })
}

impl NamedRule {
    /// `Err` says what is wrong with the rule.
    fn into_static(
        self,
        name: &str,
        check: bool,
        warnings: &mut Vec<String>,
    ) -> Result<StaticRule, String> {
        let files = self.files.into_vec();
        if files.is_empty() {
            return Err(format!("rule `{name}` has an empty `files` list"));
        }
        let steps = |commands: Option<CommandList>| {
            commands
                .map(CommandList::into_steps)
                .filter(|steps| !steps.is_empty())
        };
        let inputs = self.inputs.map(OneOrMany::into_vec).unwrap_or_default();
        let selected = select_named_rule(
            name,
            files,
            inputs,
            steps(self.fix),
            steps(self.check),
            check,
            warnings,
        )?;
        let mut chosen = selected.chosen;
        for command in chosen.iter_mut().flatten() {
            command.append_files &= self.pass_files;
        }
        Ok(StaticRule {
            label: name.to_owned(),
            files: FilePatterns::list(selected.files),
            steps: chosen,
            access: Some(selected.access),
            inputs: selected.inputs,
        })
    }
}

/// Every name of a config. The first one in a directory wins. The names of lint-staged have the
/// order of lint-staged, which is the one of the alphabet.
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

/// Load the config that the user names with `--config`. `None` when it is a program, which has to
/// run.
pub fn load_explicit_config(
    path: &Path,
    options: &LoadOptions,
) -> Result<Option<StaticConfig>, ConfigError> {
    if path == Path::new("-") {
        parse_stdin(std::io::stdin().lock(), options).map(Some)
    } else if is_js_config_path(path) {
        let text = read(path).unwrap_or_default();
        parse_javascript(path, &text, options).transpose()
    } else {
        parse_file(path, options).map(Some)
    }
}

/// A config that does not need Node.js.
pub struct StaticConfig {
    pub rules: StaticRules,
    pub warnings: Vec<String>,
}

impl From<StaticConfig> for LoadedConfig {
    fn from(config: StaticConfig) -> Self {
        Self {
            rules: ConfigRules::Static(config.rules),
            warnings: config.warnings,
        }
    }
}

impl From<LoadedJsConfig> for LoadedConfig {
    fn from(mut loaded: LoadedJsConfig) -> Self {
        Self {
            warnings: std::mem::take(&mut loaded.warnings),
            rules: ConfigRules::Js(loaded),
        }
    }
}

/// Read one JSON object, up to the end of the line that closes it. As with lint-staged, whoever
/// writes the line can keep the pipe open.
fn parse_stdin(stdin: impl Read, options: &LoadOptions) -> Result<StaticConfig, ConfigError> {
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

/// Like Node.js, this replaces what is not UTF-8.
fn read(path: &Path) -> Result<String, ConfigError> {
    let bytes = fs::read(path).map_err(|error| ConfigError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn is_manifest(name: impl AsRef<OsStr>) -> bool {
    let name = name.as_ref();
    name == "package.json" || name == "package.yaml" || name == "package.yml"
}

fn finalize_loaded_config(
    path: &Path,
    ordered: OrderedRules,
    options: &LoadOptions,
) -> Result<StaticConfig, ConfigError> {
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
    if lists_files && ["fix", "check", "task"].into_iter().any(has) {
        return Err(ConfigError::Parse {
            path: path.to_path_buf(),
            message: RULE_WITHOUT_NAME.to_owned(),
        });
    }
    let mut warnings = Vec::new();
    let mut rules = Vec::with_capacity(ordered.0.len());
    for (key, body) in ordered.0 {
        match body {
            // lint-staged accepts a rule without commands, for example to turn it off. Its pattern can
            // still start with `../`.
            RuleBody::LintStaged(commands) => {
                let pattern = fix_braces(&key, &mut warnings);
                rules.push(StaticRule::with_steps(pattern, commands.into_steps()));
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

    Ok(StaticConfig {
        rules: StaticRules::new(rules),
        warnings,
    })
}

/// Load a config that is not JavaScript.
fn parse_file(path: &Path, options: &LoadOptions) -> Result<StaticConfig, ConfigError> {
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

    let contents = read(path)?;

    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());

    let parsed = match ext.as_deref() {
        Some("toml") => from_toml(&contents),
        Some("json") => from_json(&contents),
        Some("yaml" | "yml") => from_yaml(&contents),
        _ => {
            // Extensionless files (`.stagedrc`, `.lintstagedrc`): try JSON first, then YAML, which
            // can also start with a brace. Report the error of the format that it looks like.
            let looks_like_json = contents.trim_start().starts_with('{');
            match from_json(&contents) {
                // For lint-staged, the file is YAML, also when it looks like JSON.
                Ok(rules) => equal_yaml_keys(&contents).map_or(Ok(rules), Err),
                Err(json_error) => from_yaml(&contents).map_err(|yaml_error| Mistake {
                    message: if looks_like_json {
                        json_error.message
                    } else {
                        yaml_error.message
                    },
                    ..yaml_error
                }),
            }
        }
    };
    let ordered: OrderedRules = parsed.map_err(|mistake| mistake.into_error(path))?;

    finalize_loaded_config(path, ordered, options)
}

/// Valid option keys for a named rule (`{ files, fix, check, passFiles, inputs }`).
const NAMED_RULE_OPTIONS: &[&str] = &["files", "fix", "check", "passFiles", "inputs"];

/// Deserialize static command steps emitted by the Node.js bridge (`Vec<Vec<String>>`), where
/// each string command still accepts appended file arguments unless `passFiles: false`.
fn deserialize_wire_commands<'de, D>(deserializer: D) -> Result<Vec<Vec<RawCommand>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let steps = Vec::<Vec<String>>::deserialize(deserializer)?;
    Ok(steps
        .into_iter()
        .map(|step| {
            step.into_iter()
                .map(|text| RawCommand {
                    text,
                    append_files: true,
                })
                .collect()
        })
        .collect())
}

/// A single static command from a JS config (either a string literal or a constant-function return
/// value whose file arguments are already baked in).
#[derive(Debug, Clone)]
pub(crate) struct RawCommand {
    pub text: String,
    pub append_files: bool,
}

/// A command or task value extracted from a JavaScript config (either static AST or Node.js bridge).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RawCommandValue {
    NullOrUndefined,
    Invalid,
    InvalidObject,
    Commands {
        #[serde(deserialize_with = "deserialize_wire_commands")]
        steps: Vec<Vec<RawCommand>>,
    },
    Function {
        value_id: usize,
    },
    Task {
        task_id: usize,
        title: String,
    },
}

impl RawCommandValue {
    fn is_empty_side(&self) -> bool {
        match self {
            Self::NullOrUndefined => true,
            // Match `CommandSpec::parse_command_string` (JavaScript whitespace rules, including
            // U+FEFF and excluding U+0085) so a side that parses to zero executable commands never
            // suppresses a usable sibling side.
            Self::Commands { steps } => steps
                .iter()
                .flatten()
                .all(|cmd| CommandSpec::parse_command_string(&cmd.text).is_none()),
            _ => false,
        }
    }

    fn is_invalid(&self) -> bool {
        matches!(self, Self::Invalid | Self::InvalidObject)
    }
}

/// Raw fields of a JS named-rule candidate (a plain object containing `files`).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawNamedRule {
    pub keys: Vec<String>,
    pub has_task: bool,
    pub files: Option<Vec<String>>,
    pub inputs: Option<Vec<String>>,
    pub pass_files: Option<bool>,
    pub fix: RawCommandValue,
    pub check: RawCommandValue,
}

/// One top-level entry extracted from a JavaScript config (deserialized directly from the Node.js
/// bridge or constructed from static `js_text` parsing).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RawJsEntry {
    Ignored,
    Named {
        key: String,
        #[serde(flatten)]
        rule: RawNamedRule,
    },
    Value {
        key: String,
        value: RawCommandValue,
    },
}

/// Raw, unvalidated structure of a JavaScript config (shared by static `js_text` parsing and the
/// Node.js bridge so every validation rule, brace fix, and warning lives in one place).
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct RawJsConfig {
    #[serde(default)]
    pub root_lists_files: bool,
    #[serde(default)]
    pub root_has_rule_option: bool,
    #[serde(default)]
    pub entries: Vec<RawJsEntry>,
}

/// Validated action within a JS rule step.
#[derive(Debug, Clone)]
pub(crate) enum ValidatedJsAction {
    Command { text: String, append_files: bool },
    Task { task_id: usize, title: String },
}

/// Validated rule produced by [`validate_raw_js_config`].
#[derive(Debug, Clone)]
pub(crate) struct ValidatedJsRule {
    pub label: String,
    pub files: Vec<String>,
    pub access: Option<Access>,
    pub inputs: Vec<String>,
    pub pass_files: bool,
    pub dynamic_value_id: Option<usize>,
    pub steps: Vec<Vec<ValidatedJsAction>>,
}

impl ValidatedJsRule {
    pub fn patterns(&self) -> FilePatterns {
        if self.files.is_empty() {
            FilePatterns::glob(&self.label)
        } else {
            FilePatterns::list(&self.files)
        }
    }
}

/// Result of validating a [`RawJsConfig`] in Rust.
pub(crate) struct ValidatedJsConfig {
    pub rules: Vec<ValidatedJsRule>,
    pub warnings: Vec<String>,
    pub needs_node: bool,
}

/// Validate a JS config extracted either statically by `js_text` or dynamically by the Node.js
/// bridge. Owns `$schema` filtering, unnamed-rule detection, named-rule option validation, brace
/// fixing, `--check` selection, and warnings.
pub(crate) fn validate_raw_js_config(
    path: &Path,
    raw: RawJsConfig,
    options: &LoadOptions,
) -> Result<ValidatedJsConfig, ConfigError> {
    let fail = |message: String| ConfigError::Parse {
        path: path.to_path_buf(),
        message,
    };

    if raw.entries.is_empty() {
        return Err(ConfigError::Empty {
            path: path.to_path_buf(),
        });
    }

    if raw.root_lists_files && raw.root_has_rule_option {
        return Err(fail(RULE_WITHOUT_NAME.to_owned()));
    }

    let mut rules = Vec::with_capacity(raw.entries.len());
    let mut warnings = Vec::new();
    let mut uses_git_add = false;
    let mut needs_node = false;

    for entry in raw.entries {
        let (label, files, access, inputs, pass_files, value) = match entry {
            RawJsEntry::Ignored => continue,
            RawJsEntry::Named { key, .. } | RawJsEntry::Value { key, .. } if key == SCHEMA_KEY => {
                continue;
            }
            RawJsEntry::Named { key, rule: named } => {
                if named.has_task {
                    return Err(fail(format!(
                        "rule `{key}` has `files`, so its `task` belongs in `fix` or `check`"
                    )));
                }
                if let Some(unknown) = named
                    .keys
                    .iter()
                    .find(|k| !NAMED_RULE_OPTIONS.contains(&k.as_str()))
                {
                    let expected = NAMED_RULE_OPTIONS
                        .iter()
                        .map(|opt| format!("`{opt}`"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(fail(format!(
                        "unknown option `{unknown}` in rule `{key}`, expected one of {expected}"
                    )));
                }
                let Some(files) = named.files.filter(|list| !list.is_empty()) else {
                    return Err(fail(format!(
                        "`files` in rule `{key}` must be a glob or a list of globs"
                    )));
                };
                let Some(inputs) = named.inputs else {
                    return Err(fail(format!(
                        "`inputs` in rule `{key}` must be a glob or a list of globs"
                    )));
                };
                let Some(pass_files) = named.pass_files else {
                    return Err(fail(format!(
                        "`passFiles` in rule `{key}` must be true or false"
                    )));
                };
                if named.fix.is_invalid() {
                    return Err(fail(format!(
                        "`fix` in rule `{key}` must be a command, a list of commands, a function, or {{ title, task }}"
                    )));
                }
                if named.check.is_invalid() {
                    return Err(fail(format!(
                        "`check` in rule `{key}` must be a command, a list of commands, a function, or {{ title, task }}"
                    )));
                }
                let fix = (!named.fix.is_empty_side()).then_some(named.fix);
                let check = (!named.check.is_empty_side()).then_some(named.check);
                let selected = select_named_rule(
                    &key,
                    files,
                    inputs,
                    fix,
                    check,
                    options.check,
                    &mut warnings,
                )
                .map_err(fail)?;
                (
                    key,
                    selected.files,
                    Some(selected.access),
                    selected.inputs,
                    pass_files,
                    selected.chosen,
                )
            }
            RawJsEntry::Value { key, value } => {
                match &value {
                    RawCommandValue::InvalidObject => {
                        return Err(fail(format!(
                            "the value for '{key}' must be a rule with `files`, or a function task with string 'title' and function 'task'"
                        )));
                    }
                    RawCommandValue::NullOrUndefined | RawCommandValue::Invalid => {
                        return Err(fail(format!("invalid value for pattern '{key}'")));
                    }
                    _ => {}
                }
                let label = fix_braces(&key, &mut warnings);
                (label, Vec::new(), None, Vec::new(), true, value)
            }
        };

        let (dynamic_value_id, steps) = match value {
            RawCommandValue::Function { value_id } => {
                needs_node = true;
                (Some(value_id), Vec::new())
            }
            RawCommandValue::Task { task_id, title } => {
                needs_node = true;
                (None, vec![vec![ValidatedJsAction::Task { task_id, title }]])
            }
            RawCommandValue::Commands { steps: raw_steps } => {
                let steps: Vec<Vec<ValidatedJsAction>> = raw_steps
                    .into_iter()
                    .map(|step| {
                        step.into_iter()
                            .map(|cmd| {
                                if cmd.text.contains("git add") {
                                    uses_git_add = true;
                                }
                                ValidatedJsAction::Command {
                                    text: cmd.text,
                                    append_files: cmd.append_files && pass_files,
                                }
                            })
                            .collect()
                    })
                    .collect();
                (None, steps)
            }
            RawCommandValue::NullOrUndefined
            | RawCommandValue::Invalid
            | RawCommandValue::InvalidObject => {
                return Err(fail(format!("invalid value for pattern '{label}'")));
            }
        };

        rules.push(ValidatedJsRule {
            label,
            files,
            access,
            inputs,
            pass_files,
            dynamic_value_id,
            steps,
        });
    }

    if rules.is_empty() {
        return Err(ConfigError::Empty {
            path: path.to_path_buf(),
        });
    }

    if uses_git_add {
        warnings.push(GIT_ADD_WARNING.to_owned());
    }

    Ok(ValidatedJsConfig {
        rules,
        warnings,
        needs_node,
    })
}

fn js_value_strings(value: &js_text::JsValue) -> Option<Vec<String>> {
    match value {
        js_text::JsValue::String(s) => Some(vec![s.clone()]),
        js_text::JsValue::Array(items) => items
            .iter()
            .map(|item| match item {
                js_text::JsValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn js_value_command_atom(value: &js_text::JsValue) -> Option<RawCommand> {
    match value {
        js_text::JsValue::String(text) => Some(RawCommand {
            text: text.clone(),
            append_files: true,
        }),
        js_text::JsValue::ReturnedCommand(text) => Some(RawCommand {
            text: text.clone(),
            append_files: false,
        }),
        _ => None,
    }
}

fn js_value_commands(value: &js_text::JsValue) -> RawCommandValue {
    match value {
        js_text::JsValue::Null => RawCommandValue::NullOrUndefined,
        js_text::JsValue::Object(_) => RawCommandValue::InvalidObject,
        js_text::JsValue::Bool(_) => RawCommandValue::Invalid,
        js_text::JsValue::String(_) | js_text::JsValue::ReturnedCommand(_) => {
            let cmd = js_value_command_atom(value).expect("string or returned command");
            RawCommandValue::Commands {
                steps: vec![vec![cmd]],
            }
        }
        js_text::JsValue::Array(items) => {
            let mut steps = Vec::with_capacity(items.len());
            for item in items {
                if let Some(cmd) = js_value_command_atom(item) {
                    steps.push(vec![cmd]);
                } else if let js_text::JsValue::Array(parallel) = item {
                    let mut group = Vec::with_capacity(parallel.len());
                    for entry in parallel {
                        let Some(cmd) = js_value_command_atom(entry) else {
                            return RawCommandValue::Invalid;
                        };
                        group.push(cmd);
                    }
                    steps.push(group);
                } else {
                    return RawCommandValue::Invalid;
                }
            }
            RawCommandValue::Commands { steps }
        }
    }
}

fn js_data_to_raw(entries: &[(String, js_text::JsValue)]) -> RawJsConfig {
    let root_lists_files = entries.iter().any(|(key, value)| {
        key == "files"
            && matches!(
                value,
                js_text::JsValue::String(_) | js_text::JsValue::Array(_)
            )
    });
    let root_has_rule_option = entries
        .iter()
        .any(|(key, _)| matches!(key.as_str(), "fix" | "check" | "task"));
    let converted = entries
        .iter()
        .map(|(key, value)| {
            if key == SCHEMA_KEY {
                return RawJsEntry::Ignored;
            }
            match value {
                js_text::JsValue::Object(fields) if fields.iter().any(|(k, _)| k == "files") => {
                    let keys = fields.iter().map(|(k, _)| k.clone()).collect();
                    let has_task = fields.iter().any(|(k, _)| k == "task");
                    let field = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v);
                    let files = field("files").and_then(js_value_strings);
                    let inputs = match field("inputs") {
                        None | Some(js_text::JsValue::Null) => Some(Vec::new()),
                        Some(other) => js_value_strings(other),
                    };
                    let pass_files = match field("passFiles") {
                        None => Some(true),
                        Some(js_text::JsValue::Bool(b)) => Some(*b),
                        Some(_) => None,
                    };
                    let fix =
                        field("fix").map_or(RawCommandValue::NullOrUndefined, js_value_commands);
                    let check =
                        field("check").map_or(RawCommandValue::NullOrUndefined, js_value_commands);
                    RawJsEntry::Named {
                        key: key.clone(),
                        rule: RawNamedRule {
                            keys,
                            has_task,
                            files,
                            inputs,
                            pass_files,
                            fix,
                            check,
                        },
                    }
                }
                other => RawJsEntry::Value {
                    key: key.clone(),
                    value: js_value_commands(other),
                },
            }
        })
        .collect();
    RawJsConfig {
        root_lists_files,
        root_has_rule_option,
        entries: converted,
    }
}

/// Load a JavaScript config that is only data. `None` when it is a program, or when Node.js cannot
/// load it.
fn parse_javascript(
    path: &Path,
    text: &str,
    options: &LoadOptions,
) -> Option<Result<StaticConfig, ConfigError>> {
    let data = js_text::data(text)
        .filter(|data| js_text::node_accepts(path, data, &options.package_types))?;
    let raw = js_data_to_raw(&data.entries);
    Some(validate_raw_js_config(path, raw, options).map(|validated| {
        let rules = validated
            .rules
            .into_iter()
            .map(|rule| {
                let files = if rule.files.is_empty() {
                    FilePatterns::glob(&rule.label)
                } else {
                    FilePatterns::list(rule.files)
                };
                let steps = rule
                    .steps
                    .into_iter()
                    .map(|step| {
                        step.into_iter()
                            .filter_map(|action| match action {
                                ValidatedJsAction::Command { text, append_files } => {
                                    let mut spec = CommandSpec::parse_command_string(&text)?;
                                    spec.append_files = append_files;
                                    Some(spec)
                                }
                                ValidatedJsAction::Task { .. } => None,
                            })
                            .collect::<Vec<_>>()
                    })
                    .filter(|step| !step.is_empty())
                    .collect();
                StaticRule {
                    label: rule.label,
                    files,
                    steps,
                    access: rule.access,
                    inputs: rule.inputs,
                }
            })
            .collect();
        StaticConfig {
            rules: StaticRules::new(rules),
            warnings: validated.warnings,
        }
    }))
}

/// What is wrong with the text of a config.
struct Mistake {
    message: String,
    found: Found,
}

#[derive(PartialEq)]
enum Found {
    /// Text that is not valid, or a value that lint-staged takes for a missing config.
    Nothing,
    Object,
    Other,
}

impl Mistake {
    /// `error` is about the values that a config needs, and `parsed` about the text.
    fn new<E: fmt::Display>(error: impl fmt::Display, parsed: Result<Found, E>) -> Self {
        match parsed {
            Ok(found) => Self {
                message: error.to_string(),
                found,
            },
            Err(error) => Self {
                message: error.to_string(),
                found: Found::Nothing,
            },
        }
    }

    fn into_error(self, path: &Path) -> ConfigError {
        let (path, message) = (path.to_path_buf(), self.message);
        if self.found == Found::Nothing {
            ConfigError::Unreadable { path, message }
        } else {
            ConfigError::Parse { path, message }
        }
    }
}

fn from_json<T: DeserializeOwned>(text: &str) -> Result<T, Mistake> {
    use serde_json::Value;
    serde_json::from_str(text).map_err(|error| {
        let parsed = serde_json::from_str(text).map(|value| match value {
            Value::Object(_) => Found::Object,
            Value::Null | Value::Bool(false) => Found::Nothing,
            Value::String(text) if text.is_empty() => Found::Nothing,
            Value::Number(number) if number.as_f64() == Some(0.0) => Found::Nothing,
            _ => Found::Other,
        });
        Mistake::new(error, parsed)
    })
}

/// YAML does not allow the same key twice in a mapping. This also takes `.nan` twice, two equal
/// lists, and an alias of a plain key for equal keys, which the library of lint-staged does not.
fn equal_yaml_keys(text: &str) -> Option<Mistake> {
    let error = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text).err()?;
    // `Value` also has other limits, for example for large numbers. They do not matter here.
    let message = error.to_string();
    let found = Found::Nothing;
    message
        .contains("duplicate entry")
        .then_some(Mistake { message, found })
}

fn from_yaml<T: DeserializeOwned>(text: &str) -> Result<T, Mistake> {
    use serde_yaml_ng::Value;
    if let Some(mistake) = equal_yaml_keys(text) {
        return Err(mistake);
    }
    serde_yaml_ng::from_str(text).map_err(|error| {
        let parsed = serde_yaml_ng::from_str(text).map(|value| match value {
            Value::Mapping(_) => Found::Object,
            Value::Null | Value::Bool(false) => Found::Nothing,
            Value::String(text) if text.is_empty() => Found::Nothing,
            Value::Number(number) if number.as_f64() == Some(0.0) => Found::Nothing,
            _ => Found::Other,
        });
        Mistake::new(error, parsed)
    })
}

fn from_toml<T: DeserializeOwned>(text: &str) -> Result<T, Mistake> {
    toml::from_str(text)
        .map_err(|error| Mistake::new(error, text.parse::<toml::Table>().map(|_| Found::Object)))
}

/// The rules in a manifest.
#[derive(Default)]
struct PackageManifest {
    staged: Option<OrderedRules>,
    lint_staged: Option<OrderedRules>,
}

impl<'de> Deserialize<'de> for PackageManifest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ManifestVisitor;

        impl<'de> Visitor<'de> for ManifestVisitor {
            type Value = PackageManifest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a manifest")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut manifest = PackageManifest::default();
                // The last one of several equal fields counts.
                while let Some(field) = map.next_key::<String>()? {
                    match field.as_str() {
                        STAGED_KEY => manifest.staged = map.next_value::<Field>()?.0,
                        LINT_STAGED_KEY => manifest.lint_staged = map.next_value::<Field>()?.0,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(manifest)
            }
        }

        deserializer.deserialize_map(ManifestVisitor)
    }
}

/// The value of a field with rules.
#[derive(Deserialize)]
struct Field(#[serde(deserialize_with = "rules_or_nothing")] Option<OrderedRules>);

/// For lint-staged, `null`, `false`, `0`, and an empty text mean that there is no config.
fn rules_or_nothing<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OrderedRules>, D::Error> {
    struct FieldVisitor;

    fn wrong<E: serde::de::Error>(value: Unexpected<'_>) -> Result<Option<OrderedRules>, E> {
        Err(E::invalid_type(value, &FieldVisitor))
    }

    impl<'de> Visitor<'de> for FieldVisitor {
        type Value = Option<OrderedRules>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a mapping of rules")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
            if value {
                wrong(Unexpected::Bool(value))
            } else {
                Ok(None)
            }
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
            if value == 0 {
                Ok(None)
            } else {
                wrong(Unexpected::Unsigned(value))
            }
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            if value.is_empty() {
                Ok(None)
            } else {
                wrong(Unexpected::Str(value))
            }
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            OrderedRules::deserialize(MapAccessDeserializer::new(map)).map(Some)
        }
    }

    deserializer.deserialize_any(FieldVisitor)
}

const STAGED_KEY: &str = "staged";
const LINT_STAGED_KEY: &str = "lint-staged";

/// The config in a manifest, and the key that it has there.
fn parse_package_manifest(
    path: &Path,
    options: &LoadOptions,
) -> Result<Option<(StaticConfig, &'static str)>, ConfigError> {
    let contents = read(path)?;
    // Most packages have a manifest without rules. An escape can stand for any letter.
    if !contents.contains("staged") && !contents.contains('\\') {
        return Ok(None);
    }
    let is_yaml = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"));

    let parsed = if is_yaml {
        from_yaml(&contents)
    } else {
        from_json(&contents)
    };
    let manifest: PackageManifest = match parsed {
        Ok(manifest) => manifest,
        Err(mistake) if mistake.found == Found::Other => return Ok(None),
        Err(mistake) => return Err(mistake.into_error(path)),
    };

    let (ordered, key) = match (manifest.staged, manifest.lint_staged) {
        (Some(staged), _) => (staged, STAGED_KEY),
        (None, Some(lint_staged)) => (lint_staged, LINT_STAGED_KEY),
        (None, None) => return Ok(None),
    };
    Ok(Some((finalize_loaded_config(path, ordered, options)?, key)))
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
            package_types: js_text::PackageTypeCache::default(),
        }
    }

    /// Load `text` as a config file with this name.
    fn load(name: &str, text: &str, check: bool) -> Result<StaticConfig, String> {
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

    /// One line per rule, to compare formats.
    fn describe(config: &StaticConfig) -> Vec<String> {
        let rules = &config.rules.rules;
        rules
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
        let titles: Vec<(&str, Vec<Vec<&str>>)> = config
            .rules
            .rules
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
        assert_eq!(config.rules.rules[0].steps[1][1].args, ["d e"]);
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
            let rules = config.rules.rules.iter();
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
        let patterns: Vec<&str> = cfg.rules.rules.iter().map(|r| r.label.as_str()).collect();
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
        let yaml_patterns: Vec<&str> = cfg_yaml
            .rules
            .rules
            .iter()
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(yaml_patterns, vec!["*.ts", "*"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mistake_has_the_name_of_its_rule_once() {
        for (name, text, position) in [
            (
                "staged.json",
                r#"{ "a.b": { "files": "x", "fixes": "y" } }"#,
                "column 32",
            ),
            ("staged.json", r#"{ "a.b": 3 }"#, "column 10"),
            ("staged.yaml", "a.b:\n  files: x\n  fixes: y\n", "line 3"),
            (
                "staged.yaml",
                "a.b:\n  files: x\n  passFiles: y\n",
                "line 3",
            ),
            (
                "staged.toml",
                "['a.b']\nfiles = 'x'\nfixes = 'y'\n",
                "line 3",
            ),
            (
                "staged.toml",
                "'a.b' = { files = 'x', passFiles = 'y' }\n",
                "line 1",
            ),
            (
                "package.json",
                r#"{ "staged": { "a.b": { "fix": "y" } } }"#,
                "column 35",
            ),
            (
                "package.yaml",
                "name: x\nstaged:\n  a.b:\n    files: x\n    fixes: y\n",
                "line 5",
            ),
        ] {
            let error = load(name, text, false).err().expect(text);
            // TOML shows the line itself instead.
            let is_shown = name.ends_with("toml");
            assert!(
                is_shown || error.matches("a.b").count() == 1,
                "{name}: {error}"
            );
            assert_eq!(error.matches(" line ").count(), 1, "{name}: {error}");
            assert!(error.contains(position), "{name}: {error}");
        }
    }

    #[test]
    fn a_field_that_no_rule_uses_can_have_any_value() {
        let json = [r#""\ud800""#, "1e999", "[[{}]]", "123456789012345678901"];
        for other in json {
            let text = format!(
                r#"{{ "other": {other}, "lint-staged": {{ "*": "a" }}, "lint-staged": {{ "*": "b", "*": "c" }} }}"#
            );
            let config = describe(&load("package.json", &text, false).unwrap());
            assert!(
                config.len() == 1 && config[0].contains("\"c +\""),
                "{config:?}"
            );
        }
        assert!(load("package.json", r#"{ "lint-staged": { "*": "x" }, }"#, false).is_err());

        let yaml = [
            "123456789012345678901",
            "-0x123456789012345678901",
            "!!int a",
            ".nan",
            "!a b",
        ];
        for other in yaml {
            let text = format!("other: {other}\nlint-staged:\n  '*': x\n");
            let config = load("package.yaml", &text, false);
            assert_eq!(describe(&config.expect(other)).len(), 1, "{other}");
            let config = load("staged.yaml", &format!("$schema: {other}\n'*': x\n"), false);
            assert_eq!(describe(&config.expect(other)).len(), 1, "{other}");
        }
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

    #[test]
    fn static_javascript_parser_treats_literal_bom_as_blank_command() {
        let dir = std::env::temp_dir().join(format!("staged-js-bom-static-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("staged.config.mjs");
        let text = "export default { lint: { files: '*.ts', fix: '\u{feff}', check: 'lint' } };";
        fs::write(&path, text).unwrap();

        let parsed = parse_javascript(&path, text, &options(false))
            .expect("literal U+FEFF must be parsed statically without Node.js")
            .expect("valid static config");
        assert_eq!(parsed.rules.rules.len(), 1);
        assert_eq!(parsed.rules.rules[0].access, Some(Access::Reads));
        assert_eq!(parsed.rules.rules[0].steps[0][0].title, "lint");

        let _ = fs::remove_dir_all(&dir);
    }
}
