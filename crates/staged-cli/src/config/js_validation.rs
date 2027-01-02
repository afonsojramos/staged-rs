use std::path::Path;

use serde::Deserialize;
use staged_core::{Access, CommandSpec, FilePatterns, StaticRule, StaticRules};

use super::{
    ConfigError, GIT_ADD_WARNING, LoadOptions, MigrationRule, RULE_WITHOUT_NAME, SCHEMA_KEY,
    StaticConfig, fix_braces, reserved_top_level_key_error, select_named_rule,
};
use crate::js_text;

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
            RawJsEntry::Named { key, .. } | RawJsEntry::Value { key, .. }
                if key.starts_with('$') =>
            {
                return Err(fail(
                    reserved_top_level_key_error(&key).expect("checked leading `$`"),
                ));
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
pub(super) fn parse_javascript(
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
                let mut built = StaticRule::with_steps(rule.label, steps)
                    .with_files(files)
                    .with_inputs(rule.inputs);
                if let Some(access) = rule.access {
                    built = built.with_access(access);
                }
                built
            })
            .collect();
        StaticConfig {
            rules: StaticRules::new(rules),
            warnings: validated.warnings,
        }
    }))
}

/// Extract rules verbatim from a data-only JS/TS config for `staged init` migration, preserving
/// both `fix` and `check` sides of named rules and each constant function's `append_files` bit.
pub(super) fn parse_javascript_for_migration(
    path: &Path,
    text: &str,
    options: &LoadOptions,
) -> Option<Result<Vec<MigrationRule>, ConfigError>> {
    let data = js_text::data(text)
        .filter(|data| js_text::node_accepts(path, data, &options.package_types))?;
    let raw = js_data_to_raw(&data.entries);
    if let Err(err) = validate_raw_js_config(path, raw.clone(), options) {
        return Some(Err(err));
    }
    let to_specs =
        |value: RawCommandValue, rule_pass_files: bool| -> Option<Vec<Vec<CommandSpec>>> {
            let RawCommandValue::Commands { steps } = value else {
                return None;
            };
            let converted: Vec<Vec<CommandSpec>> = steps
                .into_iter()
                .map(|step| {
                    step.into_iter()
                        .filter_map(|cmd| {
                            let mut spec = CommandSpec::parse_command_string(&cmd.text)?;
                            spec.append_files = cmd.append_files && rule_pass_files;
                            Some(spec)
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|step| !step.is_empty())
                .collect();
            (!converted.is_empty()).then_some(converted)
        };
    let mut warnings = Vec::new();
    let mut rules = Vec::with_capacity(raw.entries.len());
    for entry in raw.entries {
        match entry {
            RawJsEntry::Ignored => {}
            RawJsEntry::Named { key, .. } | RawJsEntry::Value { key, .. } if key == SCHEMA_KEY => {}
            RawJsEntry::Named { key, rule } => {
                let files = rule
                    .files
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| fix_braces(&p, &mut warnings))
                    .collect();
                let inputs = rule
                    .inputs
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| fix_braces(&p, &mut warnings))
                    .collect();
                let pass_files = rule.pass_files.unwrap_or(true);
                rules.push(MigrationRule::Named {
                    name: key,
                    files,
                    fix: to_specs(rule.fix, pass_files),
                    check: to_specs(rule.check, pass_files),
                    pass_files,
                    inputs,
                });
            }
            RawJsEntry::Value { key, value } => {
                let glob = fix_braces(&key, &mut warnings);
                rules.push(MigrationRule::LintStaged {
                    glob,
                    steps: to_specs(value, true).unwrap_or_default(),
                });
            }
        }
    }
    Some(Ok(rules))
}
