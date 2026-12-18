use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use staged_core::{CommandSpec, StaticRule, StaticRules};

#[derive(Debug)]
pub enum ConfigError {
    NotFound,
    Io {
        path: PathBuf,
        source: std::io::Error,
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
                "no staged configuration found (looked for .stagedrc.json, staged.json, .stagedrc.toml, staged.toml, .lintstagedrc.json, package.json)"
            ),
            Self::Io { path, source } => {
                write!(f, "failed to read config `{}`: {source}", path.display())
            }
            Self::Parse { path, message } => {
                write!(f, "failed to parse config `{}`: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigError {}

pub struct LoadedConfig {
    pub path: PathBuf,
    pub rules: StaticRules,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CommandList {
    Single(String),
    Multiple(Vec<String>),
}

impl CommandList {
    fn into_specs(self) -> Vec<CommandSpec> {
        let raw = match self {
            Self::Single(s) => vec![s],
            Self::Multiple(v) => v,
        };
        raw.into_iter()
            .filter_map(|s| CommandSpec::parse_command_string(&s))
            .collect()
    }
}

/// Custom ordered map wrapper so JSON/TOML rule declaration order is preserved without
/// needing extra crate features (declaration order controls overlap serialization).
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
                    let commands = cmds.into_specs();
                    if !commands.is_empty() {
                        rules.push(StaticRule::new(pattern, commands));
                    }
                }
                Ok(OrderedRules(rules))
            }
        }

        deserializer.deserialize_map(RulesVisitor)
    }
}

#[derive(Deserialize)]
struct PackageJsonConfig {
    staged: Option<OrderedRules>,
    #[serde(rename = "lint-staged")]
    lint_staged: Option<OrderedRules>,
}

const CANDIDATE_FILES: &[&str] = &[
    ".stagedrc.json",
    "staged.json",
    ".stagedrc.toml",
    "staged.toml",
    ".lintstagedrc.json",
    "package.json",
];

pub fn load_config(
    explicit_path: Option<&Path>,
    start_dir: &Path,
) -> Result<LoadedConfig, ConfigError> {
    if let Some(path) = explicit_path {
        return parse_file(path);
    }

    let mut dir = Some(start_dir);
    while let Some(current) = dir {
        for name in CANDIDATE_FILES {
            let candidate = current.join(name);
            if !candidate.is_file() {
                continue;
            }
            if *name == "package.json" {
                match parse_package_json(&candidate)? {
                    Some(cfg) => return Ok(cfg),
                    None => continue,
                }
            }
            return parse_file(&candidate);
        }
        // Stop searching once we reach the repository root (`.git` file or dir).
        if current.join(".git").exists() {
            break;
        }
        dir = current.parent();
    }

    Err(ConfigError::NotFound)
}

fn parse_file(path: &Path) -> Result<LoadedConfig, ConfigError> {
    let contents = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    if path
        .file_name()
        .is_some_and(|name| name.to_string_lossy() == "package.json")
    {
        return parse_package_json(path)?.ok_or_else(|| ConfigError::Parse {
            path: path.to_path_buf(),
            message: "package.json contains neither a `staged` nor a `lint-staged` field"
                .to_owned(),
        });
    }

    let is_toml = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));

    let ordered: OrderedRules = if is_toml {
        toml::from_str(&contents).map_err(|e| ConfigError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?
    } else {
        serde_json::from_str(&contents).map_err(|e| ConfigError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?
    };

    Ok(LoadedConfig {
        path: path.to_path_buf(),
        rules: StaticRules::new(ordered.0),
    })
}

fn parse_package_json(path: &Path) -> Result<Option<LoadedConfig>, ConfigError> {
    let contents = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let pkg: PackageJsonConfig =
        serde_json::from_str(&contents).map_err(|e| ConfigError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
    let Some(ordered) = pkg.staged.or(pkg.lint_staged) else {
        return Ok(None);
    };
    Ok(Some(LoadedConfig {
        path: path.to_path_buf(),
        rules: StaticRules::new(ordered.0),
    }))
}
