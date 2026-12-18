use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::git::inspect::StagedFile;
use crate::glob::{GlobError, GlobMatcher};

#[derive(Debug, Error)]
pub enum ResolveError {
    #[error("invalid glob pattern `{pattern}`: {source}")]
    InvalidGlob {
        pattern: String,
        #[source]
        source: GlobError,
    },
    #[error("command resolution failed: {0}")]
    Custom(String),
}

/// Input handed to a [`CommandResolver`] after staged files are discovered.
pub struct ResolveContext<'a> {
    pub repo_root: &'a Path,
    pub cwd: &'a Path,
    pub staged_files: &'a [StagedFile],
    pub matcher: &'a GlobMatcher,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Executable program name or path.
    pub program: String,
    /// Fixed arguments passed before any appended file paths.
    pub args: Vec<String>,
    /// When `true`, the task's matched file paths are appended (and chunked if needed).
    /// Set to `false` when a dynamic JS function already interpolated filenames.
    pub append_files: bool,
    /// Optional working directory override for this command (defaults to `RunOptions::cwd`).
    pub cwd: Option<PathBuf>,
}

impl CommandSpec {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            append_files: true,
            cwd: None,
        }
    }

    /// Parse a command string (such as `"vp check --fix"` or `"eslint --max-warnings=0"`)
    /// into a `CommandSpec` using POSIX shell-word splitting (quotes and backslash escapes).
    /// Returns `None` if the command string is empty or whitespace-only.
    pub fn parse_command_string(input: &str) -> Option<Self> {
        let words = split_shell_words(input);
        let mut iter = words.into_iter();
        let program = iter.next()?;
        let args = iter.collect();
        Some(Self {
            program,
            args,
            append_files: true,
            cwd: None,
        })
    }

    /// Render a human-readable display string of the base command (without appended files).
    pub fn display_base(&self) -> String {
        if self.args.is_empty() {
            self.program.clone()
        } else {
            format!("{} {}", self.program, self.args.join(" "))
        }
    }
}

/// One logical task in declaration order.
/// `files` drives both overlap serialization and scoped re-staging.
#[derive(Debug, Clone)]
pub struct ResolvedTask {
    pub label: String,
    pub commands: Vec<CommandSpec>,
    /// Repo-relative paths (forward-slash normalized) owned by this task.
    pub files: Vec<String>,
}

/// Core extension point: implemented directly by [`StaticRules`] in Rust,
/// or by a JS callback bridge in `vite-plus`'s N-API binding.
pub trait CommandResolver: Send + Sync {
    /// If `true`, resolver has no side effects and can run before hiding unstaged changes
    /// so zero-match runs exit in ~5ms without touching the working tree.
    /// Set to `false` for arbitrary JS functions that might mutate files directly.
    fn is_pure(&self) -> bool {
        true
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError>;
}

#[derive(Debug, Clone)]
pub struct StaticRule {
    pub pattern: String,
    pub commands: Vec<CommandSpec>,
}

impl StaticRule {
    pub fn new(pattern: impl Into<String>, commands: Vec<CommandSpec>) -> Self {
        Self {
            pattern: pattern.into(),
            commands,
        }
    }
}

/// Built-in zero-Node resolver for static configs (`{ "*.ts": ["vp check --fix"] }`).
#[derive(Debug, Clone, Default)]
pub struct StaticRules {
    pub rules: Vec<StaticRule>,
}

impl StaticRules {
    pub fn new(rules: Vec<StaticRule>) -> Self {
        Self { rules }
    }
}

impl CommandResolver for StaticRules {
    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let mut tasks = Vec::new();

        for rule in &self.rules {
            let compiled =
                ctx.matcher
                    .compile(&rule.pattern)
                    .map_err(|source| ResolveError::InvalidGlob {
                        pattern: rule.pattern.clone(),
                        source,
                    })?;

            let allow_outside_cwd = rule.pattern.starts_with("..");
            let matched: Vec<String> = ctx
                .staged_files
                .iter()
                .filter(|file| {
                    if !allow_outside_cwd
                        && (file.cwd_rel_path.starts_with("../") || file.cwd_rel_path == "..")
                    {
                        return false;
                    }
                    compiled.is_match(&file.cwd_rel_path)
                })
                .map(|file| file.repo_path.clone())
                .collect();

            if !matched.is_empty() {
                tasks.push(ResolvedTask {
                    label: rule.pattern.clone(),
                    commands: rule.commands.clone(),
                    files: matched,
                });
            }
        }

        Ok(tasks)
    }
}

/// Split a shell-like command line string into argv tokens (matching `string-argv` semantics).
pub(crate) fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut single_quote = false;
    let mut double_quote = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if single_quote {
            if c == '\'' {
                single_quote = false;
            } else {
                current.push(c);
            }
            continue;
        }
        if double_quote {
            if c == '"' {
                double_quote = false;
            } else if c == '\\' {
                if let Some(&next) = chars.peek()
                    && matches!(next, '"' | '\\' | '$' | '`')
                {
                    current.push(chars.next().unwrap());
                } else {
                    current.push('\\');
                }
            } else {
                current.push(c);
            }
            continue;
        }

        match c {
            '\'' => {
                single_quote = true;
                in_token = true;
            }
            '"' => {
                double_quote = true;
                in_token = true;
            }
            '\\' => {
                in_token = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                } else {
                    current.push('\\');
                }
            }
            ch if ch.is_whitespace() => {
                if in_token {
                    words.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                in_token = true;
                current.push(c);
            }
        }
    }

    if in_token {
        words.push(current);
    }

    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_word_splitting() {
        assert_eq!(
            split_shell_words("vp check --fix"),
            vec!["vp", "check", "--fix"]
        );
        assert_eq!(
            split_shell_words(r#"sh -c "echo 'hello world'""#),
            vec!["sh", "-c", "echo 'hello world'"]
        );
        assert_eq!(
            split_shell_words(r"prettier --write my\ file.ts"),
            vec!["prettier", "--write", "my file.ts"]
        );
    }
}
