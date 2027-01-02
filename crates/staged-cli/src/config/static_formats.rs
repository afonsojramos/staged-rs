use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::io::{self, BufReader, ErrorKind, Read};
use std::path::Path;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Unexpected, Visitor};
use staged_core::{CommandSpec, FilePatterns, StaticRule, StaticRules};

use super::{
    ConfigError, GIT_ADD_WARNING, LoadOptions, MigrationRule, MigrationSource, RULE_WITHOUT_NAME,
    SCHEMA_KEY, StaticConfig, fix_braces, is_manifest, read, reserved_top_level_key_error,
    select_named_rule,
};

#[derive(Clone, Deserialize)]
#[serde(untagged, expecting = "expected a command, or a list of commands")]
enum CommandList {
    Single(String),
    Multiple(Vec<CommandEntry>),
}

/// One entry of a command array. A nested array runs its commands in parallel, as in
/// lint-staged 17: `["a", ["b", "c"], "d"]`.
#[derive(Clone, Deserialize)]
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

#[derive(Clone, Deserialize)]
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
#[derive(Clone)]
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
        Ok(StaticRule::named(
            name,
            FilePatterns::list(selected.files),
            chosen,
            selected.access,
            selected.inputs,
        ))
    }
}

/// The value of one entry in a config.
#[derive(Clone)]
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
#[derive(Clone)]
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
                    if let Some(message) = reserved_top_level_key_error(&key) {
                        return Err(serde::de::Error::custom(message));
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

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Streaming reader that strips an optional leading UTF-8 BOM across arbitrarily split short
/// reads without ever waiting past the first non-BOM byte (so open pipes never block).
struct BomStrippingReader<R> {
    inner: R,
    prefix: [u8; 3],
    pos: usize,
    len: usize,
    checked: bool,
}

impl<R> BomStrippingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            prefix: [0; 3],
            pos: 0,
            len: 0,
            checked: false,
        }
    }
}

impl<R: Read> Read for BomStrippingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.checked {
            while self.len < UTF8_BOM.len() {
                match self.inner.read(&mut self.prefix[self.len..=self.len]) {
                    Ok(0) => break,
                    Ok(_) => {
                        let idx = self.len;
                        self.len += 1;
                        if self.prefix[idx] != UTF8_BOM[idx] {
                            break;
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
            }
            if self.len == UTF8_BOM.len() && self.prefix == UTF8_BOM {
                self.pos = 0;
                self.len = 0;
            }
            self.checked = true;
        }
        if self.pos < self.len {
            let n = (self.len - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

/// Read one JSON object, up to the end of the line that closes it. As with lint-staged, whoever
/// writes the line can keep the pipe open.
pub(super) fn parse_stdin(
    stdin: impl Read,
    options: &LoadOptions,
) -> Result<StaticConfig, ConfigError> {
    let mut stdin = BufReader::new(BomStrippingReader::new(stdin));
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
pub(super) fn parse_file(path: &Path, options: &LoadOptions) -> Result<StaticConfig, ConfigError> {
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

    let ordered = parse_ordered_file(path)?;

    finalize_loaded_config(path, ordered, options)
}

fn parse_ordered_file(path: &Path) -> Result<OrderedRules, ConfigError> {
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
    parsed.map_err(|mistake| mistake.into_error(path))
}

fn ordered_into_migration_rules(
    path: &Path,
    ordered: OrderedRules,
    options: &LoadOptions,
) -> Result<Vec<MigrationRule>, ConfigError> {
    // Validate with the exact runtime loader before converting so every invalid config produces
    // the same error.
    let _ = finalize_loaded_config(path, ordered.clone(), options)?;
    let mut warnings = Vec::new();
    let mut rules = Vec::with_capacity(ordered.0.len());
    for (key, body) in ordered.0 {
        match body {
            RuleBody::LintStaged(commands) => {
                let glob = fix_braces(&key, &mut warnings);
                rules.push(MigrationRule::LintStaged {
                    glob,
                    steps: commands.into_steps(),
                });
            }
            RuleBody::Named(named) => {
                let files = named
                    .files
                    .into_vec()
                    .into_iter()
                    .map(|p| fix_braces(&p, &mut warnings))
                    .collect();
                let inputs = named
                    .inputs
                    .map(OneOrMany::into_vec)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| fix_braces(&p, &mut warnings))
                    .collect();
                let with_pass_files = |commands: Option<CommandList>| {
                    commands
                        .map(|list| {
                            let mut steps = list.into_steps();
                            for cmd in steps.iter_mut().flatten() {
                                cmd.append_files &= named.pass_files;
                            }
                            steps
                        })
                        .filter(|steps| !steps.is_empty())
                };
                let fix = with_pass_files(named.fix);
                let check = with_pass_files(named.check);
                rules.push(MigrationRule::Named {
                    name: key,
                    files,
                    fix,
                    check,
                    pass_files: named.pass_files,
                    inputs,
                });
            }
        }
    }
    Ok(rules)
}

pub(super) fn parse_file_for_migration(
    path: &Path,
    options: &LoadOptions,
) -> Result<Vec<MigrationRule>, ConfigError> {
    let ordered = parse_ordered_file(path)?;
    ordered_into_migration_rules(path, ordered, options)
}

pub(super) fn parse_manifest_for_migration(
    path: &Path,
    options: &LoadOptions,
) -> Result<MigrationSource, ConfigError> {
    let contents = read(path)?;
    if !contents.contains("staged") && !contents.contains('\\') {
        return Ok(MigrationSource::Nothing);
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
        Err(mistake) if mistake.found == Found::Other => return Ok(MigrationSource::Nothing),
        Err(mistake) => return Err(mistake.into_error(path)),
    };

    if manifest.staged.is_some() {
        let lint_staged = manifest
            .lint_staged
            .map(|ordered| ordered_into_migration_rules(path, ordered, options));
        return Ok(MigrationSource::HasStagedKey { lint_staged });
    }
    if let Some(ordered) = manifest.lint_staged {
        return Ok(MigrationSource::LintStaged(ordered_into_migration_rules(
            path, ordered, options,
        )?));
    }
    Ok(MigrationSource::Nothing)
}

/// Inspect a manifest (`package.json`, `package.yaml`, `package.yml`) strictly for a non-empty
/// `staged` key, ignoring any invalid sibling `lint-staged` key so the existing-config guard
/// cannot be bypassed.
pub(super) fn manifest_has_staged_key(path: &Path) -> bool {
    #[derive(Default)]
    struct StagedOnlyManifest {
        staged: Option<OrderedRules>,
    }

    impl<'de> Deserialize<'de> for StagedOnlyManifest {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = StagedOnlyManifest;
                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("a manifest")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut out = StagedOnlyManifest::default();
                    while let Some(field) = map.next_key::<String>()? {
                        if field == STAGED_KEY {
                            out.staged = map.next_value::<Field>()?.0;
                        } else {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(out)
                }
            }
            deserializer.deserialize_map(V)
        }
    }

    let Ok(contents) = read(path) else {
        return false;
    };
    if !contents.contains("staged") && !contents.contains('\\') {
        return false;
    }
    let is_yaml = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"));
    let parsed: Result<StagedOnlyManifest, _> = if is_yaml {
        from_yaml(&contents)
    } else {
        from_json(&contents)
    };
    parsed.is_ok_and(|manifest| manifest.staged.is_some())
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
pub(super) const LINT_STAGED_KEY: &str = "lint-staged";

/// The config in a manifest, and the key that it has there.
pub(super) fn parse_package_manifest(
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
