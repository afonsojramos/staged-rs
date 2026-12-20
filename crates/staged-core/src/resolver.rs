use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    /// Command-line budget the engine chunks appended file arguments to. A host that generates
    /// commands with file names already interpolated (lint-staged function tasks) uses it to
    /// split the file list itself.
    pub max_arg_length: usize,
}

impl ResolveContext<'_> {
    /// Staged files that `pattern` matches, with lint-staged semantics: the pattern applies to
    /// paths relative to `cwd`, matches a file's basename when it has no `/`, and only reaches
    /// files outside `cwd` when it starts with `..`.
    pub fn matching_files(&self, pattern: &str) -> Result<Vec<&StagedFile>, ResolveError> {
        let compiled =
            self.matcher
                .compile(pattern)
                .map_err(|source| ResolveError::InvalidGlob {
                    pattern: pattern.to_owned(),
                    source,
                })?;
        let allow_outside_cwd = pattern.starts_with("..");
        Ok(self
            .staged_files
            .iter()
            .filter(|file| {
                (allow_outside_cwd
                    || !(file.cwd_rel_path.starts_with("../") || file.cwd_rel_path == ".."))
                    && compiled.is_match(&file.cwd_rel_path)
            })
            .collect())
    }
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
    /// Name shown in events: the command as written in the config.
    pub title: String,
}

impl CommandSpec {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        let program = program.into();
        let title = if args.is_empty() {
            program.clone()
        } else {
            format!("{program} {}", args.join(" "))
        };
        Self {
            program,
            args,
            append_files: true,
            cwd: None,
            title,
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
            title: input.trim().to_owned(),
        })
    }
}

/// Outcome of a [`TaskCallback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackResult {
    pub success: bool,
    /// Output to report for the step, like a command's captured output.
    pub output: String,
}

/// A task step that the host runs itself instead of spawning a process, such as a JavaScript
/// `{ title, task }` object in a lint-staged config.
///
/// The engine calls it on a worker thread while unstaged changes are hidden, and cannot
/// interrupt it: cancellation takes effect when it returns.
pub trait TaskCallback: Send + Sync {
    /// `files` are formatted like the arguments appended to a command.
    fn run(&self, files: &[String]) -> CallbackResult;
}

/// One action in a task step.
#[derive(Clone)]
pub enum TaskAction {
    Command(CommandSpec),
    Callback {
        title: String,
        callback: Arc<dyn TaskCallback>,
    },
}

impl TaskAction {
    pub fn title(&self) -> &str {
        match self {
            Self::Command(spec) => &spec.title,
            Self::Callback { title, .. } => title,
        }
    }
}

impl std::fmt::Debug for TaskAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command(spec) => f.debug_tuple("Command").field(spec).finish(),
            Self::Callback { title, .. } => {
                f.debug_struct("Callback").field("title", title).finish()
            }
        }
    }
}

impl From<CommandSpec> for TaskAction {
    fn from(spec: CommandSpec) -> Self {
        Self::Command(spec)
    }
}

/// One logical task in declaration order.
/// `files` drives both overlap serialization and scoped re-staging.
#[derive(Debug, Clone)]
pub struct ResolvedTask {
    pub label: String,
    /// Steps run in order. The actions inside one step run in parallel, like a nested array in a
    /// lint-staged config: `["a", ["b", "c"], "d"]` is three steps, the second with two actions.
    pub steps: Vec<Vec<TaskAction>>,
    /// Repo-relative paths (forward-slash normalized) owned by this task.
    pub files: Vec<String>,
}

impl ResolvedTask {
    /// A task that runs `commands` one after another.
    pub fn sequential(
        label: impl Into<String>,
        commands: Vec<CommandSpec>,
        files: Vec<String>,
    ) -> Self {
        Self {
            label: label.into(),
            steps: commands
                .into_iter()
                .map(|command| vec![TaskAction::Command(command)])
                .collect(),
            files,
        }
    }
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
    /// Steps run in order; the commands inside one step run in parallel.
    pub steps: Vec<Vec<CommandSpec>>,
}

impl StaticRule {
    /// A rule that runs `commands` one after another.
    pub fn new(pattern: impl Into<String>, commands: Vec<CommandSpec>) -> Self {
        Self::with_steps(pattern, commands.into_iter().map(|c| vec![c]).collect())
    }

    pub fn with_steps(pattern: impl Into<String>, steps: Vec<Vec<CommandSpec>>) -> Self {
        Self {
            pattern: pattern.into(),
            steps,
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
            let matched: Vec<String> = ctx
                .matching_files(&rule.pattern)?
                .into_iter()
                .map(|file| file.repo_path.clone())
                .collect();

            if !matched.is_empty() {
                tasks.push(ResolvedTask {
                    label: rule.pattern.clone(),
                    steps: rule
                        .steps
                        .iter()
                        .map(|step| step.iter().cloned().map(TaskAction::Command).collect())
                        .collect(),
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
