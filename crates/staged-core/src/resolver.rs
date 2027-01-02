use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::CancelToken;
use crate::access::Access;
use crate::exec::DEFAULT_MAX_ARG_LENGTH;
use crate::git::inspect::StagedFile;
use crate::glob::{GlobError, GlobPattern};
use crate::inputs::Inputs;

/// Error returned by [`CommandResolver`] or pattern compilation.
#[derive(Debug)]
#[non_exhaustive]
pub enum ResolveError {
    /// A glob pattern failed to compile.
    #[non_exhaustive]
    InvalidGlob {
        /// The invalid pattern text.
        pattern: String,
        /// Detailed glob compilation error.
        source: GlobError,
    },
    /// An entry in [`Inputs`] was invalid or ambiguous.
    #[non_exhaustive]
    InvalidInput {
        /// The invalid input entry text.
        pattern: String,
        /// Explanation of why the entry is invalid.
        reason: String,
    },
    /// Host-defined resolution failure message.
    Custom(String),
    /// Files with unstaged changes, which nobody else has a copy of.
    ChangedEdits(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidGlob { pattern, source } => {
                write!(f, "invalid glob pattern `{pattern}`: {source}")
            }
            Self::InvalidInput { pattern, reason } => {
                write!(f, "invalid entry `{pattern}` in `inputs`: {reason}")
            }
            Self::Custom(message) => write!(f, "command resolution failed: {message}"),
            Self::ChangedEdits(paths) => write!(
                f,
                "code of the config changed files that have unstaged changes: {paths}. Stage these changes \
                 first, or let the config leave the files alone"
            ),
        }
    }
}

impl std::error::Error for ResolveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidGlob { source, .. } => Some(source),
            Self::InvalidInput { .. } | Self::Custom(_) | Self::ChangedEdits(_) => None,
        }
    }
}

/// Input handed to a [`CommandResolver`] after staged files are discovered.
#[derive(Debug)]
#[non_exhaustive]
pub struct ResolveContext<'a> {
    /// Absolute path to the Git repository root.
    pub repo_root: &'a Path,
    /// Working directory where patterns and relative paths are anchored.
    pub cwd: &'a Path,
    /// Files selected for this run (staged, `--all`, or `--diff`).
    pub staged_files: &'a [StagedFile],
    /// Command-line budget the engine chunks appended file arguments to. A host that generates
    /// commands with file names already interpolated (lint-staged function tasks) uses it to
    /// split the file list itself.
    pub max_arg_length: usize,
    /// Tracked files of which the run hides the unstaged changes, relative to `repo_root`. When
    /// [`CommandResolver::is_pure_for`] sees them, they still have these changes.
    pub hidden: &'a [String],
    /// Whether the run also hides files that Git does not track.
    pub hides_untracked: bool,
    /// Cancellation token for the active run so dynamic resolvers can stop promptly on SIGINT/SIGTERM.
    pub cancel: &'a CancelToken,
}

impl<'a> ResolveContext<'a> {
    /// The context of a run that hides nothing. A host can use it to test its [`CommandResolver`]:
    ///
    /// ```
    /// use std::path::Path;
    ///
    /// use staged_core::{
    ///     CancelToken, CommandResolver, CommandSpec, ResolveContext, StagedFile, StaticRule,
    ///     StaticRules,
    /// };
    ///
    /// let (root, package) = (Path::new("/repo"), Path::new("/repo/web"));
    /// let files = ["web/app.ts", "web/app.css", "api.ts"].map(|path| StagedFile::new(root, package, path));
    /// let rules = StaticRules::new(vec![StaticRule::new(
    ///     "*.ts",
    ///     vec![CommandSpec::parse_command_string("eslint").unwrap()],
    /// )]);
    /// let cancel = CancelToken::new();
    ///
    /// let tasks = rules.resolve(&ResolveContext::new(root, package, &files, &cancel))?;
    /// assert_eq!(tasks[0].files, ["web/app.ts"]);
    /// # Ok::<(), staged_core::ResolveError>(())
    /// ```
    pub fn new(
        repo_root: &'a Path,
        cwd: &'a Path,
        staged_files: &'a [StagedFile],
        cancel: &'a CancelToken,
    ) -> Self {
        Self {
            repo_root,
            cwd,
            staged_files,
            max_arg_length: DEFAULT_MAX_ARG_LENGTH,
            hidden: &[],
            hides_untracked: false,
            cancel,
        }
    }

    /// Set a custom command-line argument budget for testing or host interpolation.
    #[must_use]
    pub fn with_max_arg_length(mut self, max_arg_length: usize) -> Self {
        self.max_arg_length = max_arg_length;
        self
    }

    /// Staged files that `patterns` match, relative to `cwd`.
    pub fn matching_files(
        &self,
        patterns: &FilePatterns,
    ) -> Result<Vec<&'a StagedFile>, ResolveError> {
        let compiled = patterns.compile()?;
        Ok(self
            .staged_files
            .iter()
            .filter(|file| compiled.matches(&file.cwd_rel_path))
            .collect())
    }
}

/// Globs that select files relative to one directory, with lint-staged's matching: a glob without
/// a `/` matches the base name, and a glob only reaches files outside the directory when it starts
/// with `../`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilePatterns {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl FilePatterns {
    /// One lint-staged glob. A leading `!` negates it: it matches every other file.
    pub fn glob(pattern: impl Into<String>) -> Self {
        Self {
            include: vec![pattern.into()],
            exclude: Vec::new(),
        }
    }

    /// Files that match any of the globs, except those that match a glob after a leading `!`.
    /// With only such exceptions, every other file matches.
    ///
    /// ```
    /// use staged_core::FilePatterns;
    ///
    /// let compiled = FilePatterns::list(["*.ts", "!*.gen.ts"]).compile()?;
    /// assert!(compiled.matches("src/app.ts"));
    /// assert!(!compiled.matches("src/types.gen.ts"));
    /// # Ok::<(), staged_core::ResolveError>(())
    /// ```
    pub fn list<S: Into<String>>(patterns: impl IntoIterator<Item = S>) -> Self {
        let mut list = Self::default();
        for pattern in patterns {
            let pattern = pattern.into();
            match pattern.strip_prefix('!') {
                // `!(a|b)` is an extended glob.
                Some(excluded) if !excluded.starts_with('(') => {
                    list.exclude.push(excluded.to_owned());
                }
                _ => list.include.push(pattern),
            }
        }
        if list.include.is_empty() && !list.exclude.is_empty() {
            list.include.push("**".to_owned());
        }
        list
    }

    /// Whether a glob can match files outside the directory, because it starts with `../`.
    pub fn reaches_outside(&self) -> bool {
        self.include
            .iter()
            .any(|pattern| pattern.starts_with("../"))
    }

    /// Inclusion globs in declaration order.
    pub fn include(&self) -> &[String] {
        &self.include
    }

    /// Exclusion globs (without their leading `!`) in declaration order.
    pub fn exclude(&self) -> &[String] {
        &self.exclude
    }

    /// Compile all inclusion and exclusion globs into a reusable matcher.
    pub fn compile(&self) -> Result<CompiledPatterns, ResolveError> {
        let compile = |patterns: &[String], reject_leading_negation: bool| {
            patterns
                .iter()
                .map(|pattern| {
                    if reject_leading_negation
                        && pattern.starts_with('!')
                        && !pattern.starts_with("!(")
                    {
                        let raw = format!("!{pattern}");
                        return Err(ResolveError::InvalidGlob {
                            pattern: raw.clone(),
                            source: GlobError::InvalidNegation(raw),
                        });
                    }
                    let glob = GlobPattern::compile(pattern).map_err(|source| {
                        ResolveError::InvalidGlob {
                            pattern: pattern.clone(),
                            source,
                        }
                    })?;
                    Ok((glob, pattern.starts_with("../")))
                })
                .collect::<Result<Vec<_>, ResolveError>>()
        };
        Ok(CompiledPatterns {
            include: compile(&self.include, false)?,
            exclude: compile(&self.exclude, true)?,
        })
    }
}

/// [`FilePatterns`] ready to match.
#[derive(Debug, Clone)]
pub struct CompiledPatterns {
    /// Each glob, and whether it may match files outside the directory.
    include: Vec<(GlobPattern, bool)>,
    exclude: Vec<(GlobPattern, bool)>,
}

impl CompiledPatterns {
    /// `path` is relative to the directory of the patterns, with forward slashes.
    pub fn matches(&self, path: &str) -> bool {
        let outside = path.starts_with("../") || path == "..";
        let any = |globs: &[(GlobPattern, bool)]| {
            globs.iter().any(|(glob, reaches_outside)| {
                (*reaches_outside || !outside) && glob.is_match(path)
            })
        };
        any(&self.include) && !any(&self.exclude)
    }
}

/// Specification of an external command executed as part of a task step.
///
/// ```
/// use staged_core::CommandSpec;
///
/// let spec = CommandSpec::parse_command_string("oxlint --fix").unwrap();
/// assert_eq!(spec.program, "oxlint");
/// assert_eq!(spec.args, ["--fix"]);
/// assert!(spec.append_files);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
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
    /// Create a command from an explicit program name/path and fixed arguments.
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

    /// Control whether matched file paths are appended to this command.
    #[must_use]
    pub fn with_append_files(mut self, append_files: bool) -> Self {
        self.append_files = append_files;
        self
    }

    /// Run this command in `cwd` instead of `RunOptions::cwd`.
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Override the display title reported in lifecycle events.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Parse a command string (such as `"vp check --fix"` or `"eslint --max-warnings=0"`) into a
    /// `CommandSpec` matching `lint-staged` 17's word splitting: JavaScript whitespace separates
    /// tokens, matching `'` or `"` quotes group characters (including whitespace) and are stripped,
    /// and backslashes stay literal so Windows paths such as `.\scripts\check.js` keep their
    /// separators. Returns `None` if the command string is empty or whitespace-only.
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
#[non_exhaustive]
pub struct CallbackResult {
    /// `true` if the callback succeeded, `false` if it failed.
    pub success: bool,
    /// Output to report for the step, like a command's captured output.
    pub output: String,
}

impl CallbackResult {
    /// Create a callback result with explicit `success` and captured `output`.
    pub fn new(success: bool, output: impl Into<String>) -> Self {
        Self {
            success,
            output: output.into(),
        }
    }

    /// Create a successful callback result with captured `output`.
    pub fn ok(output: impl Into<String>) -> Self {
        Self::new(true, output)
    }

    /// Create a failed callback result with captured diagnostic `output`.
    pub fn failed(output: impl Into<String>) -> Self {
        Self::new(false, output)
    }
}

/// A task step that the host runs itself instead of spawning a process, such as a JavaScript
/// `{ title, task }` object in a lint-staged config.
///
/// The engine calls it on a worker thread while unstaged changes are hidden, passing the run's
/// [`CancelToken`] so long-running callbacks can stop promptly on cancellation.
pub trait TaskCallback: Send + Sync {
    /// `files` are formatted like the arguments appended to a command.
    fn run(&self, files: &[String], cancel: &CancelToken) -> CallbackResult;
}

impl<F> TaskCallback for F
where
    F: Fn(&[String], &CancelToken) -> CallbackResult + Send + Sync,
{
    fn run(&self, files: &[String], cancel: &CancelToken) -> CallbackResult {
        self(files, cancel)
    }
}

/// One action in a task step.
#[derive(Clone)]
#[non_exhaustive]
pub enum TaskAction {
    /// Spawn an external command described by [`CommandSpec`].
    Command(CommandSpec),
    /// Run an in-process host [`TaskCallback`].
    #[non_exhaustive]
    Callback {
        /// Display title reported in lifecycle events.
        title: String,
        /// Host callback invoked with formatted matched file paths and a [`CancelToken`].
        callback: Arc<dyn TaskCallback>,
        /// Optional working directory for formatting `--relative` file paths passed to the
        /// callback (defaults to `RunOptions::cwd`).
        cwd: Option<PathBuf>,
    },
}

impl TaskAction {
    /// Wrap a [`CommandSpec`] as a [`TaskAction::Command`].
    pub fn command(spec: CommandSpec) -> Self {
        Self::Command(spec)
    }

    /// Wrap an in-process [`TaskCallback`] as a [`TaskAction::Callback`].
    pub fn callback(title: impl Into<String>, callback: Arc<dyn TaskCallback>) -> Self {
        Self::Callback {
            title: title.into(),
            callback,
            cwd: None,
        }
    }

    /// Wrap an in-process [`TaskCallback`] with an explicit working directory for `--relative`
    /// file path formatting.
    pub fn callback_in(
        title: impl Into<String>,
        cwd: impl Into<PathBuf>,
        callback: Arc<dyn TaskCallback>,
    ) -> Self {
        Self::Callback {
            title: title.into(),
            callback,
            cwd: Some(cwd.into()),
        }
    }

    /// Display title of this command or callback.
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
            Self::Callback { title, cwd, .. } => f
                .debug_struct("Callback")
                .field("title", title)
                .field("cwd", cwd)
                .finish(),
        }
    }
}

impl From<CommandSpec> for TaskAction {
    fn from(spec: CommandSpec) -> Self {
        Self::Command(spec)
    }
}

/// One task, in declaration order.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolvedTask {
    /// Display name (or glob key for `lint-staged` rules) of the task.
    pub label: String,
    /// Steps run in order. The actions inside one step run in parallel, like a nested array in a
    /// lint-staged config: `["a", ["b", "c"], "d"]` is three steps, the second with two actions.
    pub steps: Vec<Vec<TaskAction>>,
    /// Repo-relative paths (with forward slashes) that the task matched.
    pub files: Vec<String>,
    /// Decides which tasks wait for each other.
    pub access: Access,
    /// What the task reads, when the user says so. See [`Inputs`].
    pub inputs: Option<Inputs>,
}

impl ResolvedTask {
    /// A task that says nothing about what it does to `files`, like a lint-staged rule.
    pub fn new(label: impl Into<String>, steps: Vec<Vec<TaskAction>>, files: Vec<String>) -> Self {
        let access = Access::guess(&steps, &files);
        Self::with_access(label, steps, files, access)
    }

    /// A task with an explicit [`Access`] declaration (avoids guessing from command strings).
    pub fn with_access(
        label: impl Into<String>,
        steps: Vec<Vec<TaskAction>>,
        files: Vec<String>,
        access: Access,
    ) -> Self {
        Self {
            label: label.into(),
            access,
            steps,
            files,
            inputs: None,
        }
    }

    /// Attach declared [`Inputs`] for cache-key hashing on read-only tasks.
    #[must_use]
    pub fn with_inputs(mut self, inputs: Inputs) -> Self {
        self.inputs = Some(inputs);
        self
    }

    /// The inputs of a task that can be skipped because of them. A task that writes can change
    /// files that nobody declared, so it always runs.
    pub(crate) fn skippable_by(&self) -> Option<&Inputs> {
        self.inputs
            .as_ref()
            .filter(|_| self.access == Access::Reads)
    }

    /// A task that runs `commands` one after another.
    pub fn sequential(
        label: impl Into<String>,
        commands: Vec<CommandSpec>,
        files: Vec<String>,
    ) -> Self {
        let steps = commands
            .into_iter()
            .map(|command| vec![TaskAction::Command(command)])
            .collect();
        Self::new(label, steps, files)
    }
}

/// Core extension point: implemented directly by [`StaticRules`] in Rust,
/// or by a host, for example with a bridge to callbacks in JavaScript.
pub trait CommandResolver: Send + Sync {
    /// If `true`, resolver has no side effects and can run before hiding unstaged changes
    /// so zero-match runs exit in ~5ms without touching the working tree.
    /// Set to `false` for arbitrary JS functions that might mutate files directly.
    fn is_pure(&self) -> bool {
        true
    }

    /// Context-aware purity check called before backing up and hiding unstaged changes.
    /// Defaults to [`Self::is_pure`]. Multi-directory resolvers can inspect the staged files'
    /// ancestor directories to stay pure for static configs while deferring JS/TS configs until
    /// after unstaged changes are hidden.
    fn is_pure_for(&self, _ctx: &ResolveContext<'_>) -> bool {
        self.is_pure()
    }

    /// Called when the run has the lock of the repository, and before it reads the status. From
    /// here on, no other run hides files, so slow work that reads them can start in a thread. It
    /// has to end before [`Self::is_pure_for`] returns, because this run hides files afterwards.
    ///
    /// Use `cancel` to stop background work promptly if the run is cancelled before
    /// [`Self::resolve`]. Whenever `started` runs, [`Self::finished`] is guaranteed to run before
    /// rollback or lock release (even on early exits, errors, panics, or [`crate::plan()`]).
    fn started(&self, _repo_root: &Path, _cancel: &CancelToken) {}

    /// Map the selected files in `ctx` into tasks to execute in declaration order.
    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError>;

    /// Called whenever [`Self::started`] ran, before the run keeps or undoes changes and before
    /// releasing the worktree lock (including on zero staged files, inspection errors, panics, and
    /// [`crate::plan()`]). `succeeded` reflects whether resolution and task execution succeeded up
    /// to resolver teardown (before post-teardown settlement checks such as `ChangePolicy`,
    /// empty-commit rejection, merge conflicts, or a discarded index). Callers that need the final
    /// run status should inspect [`crate::RunOutcome::status`]. A resolver that runs code of the
    /// user must shut it down here so nothing writes after rollback. An error fails the run.
    ///
    /// Stateful resolvers that retain per-run state (such as a child worker process) should either
    /// reset in `finished` or be constructed fresh per [`crate::run()`] / [`crate::plan()`] call.
    fn finished(&self, _succeeded: bool) -> Result<(), ResolveError> {
        Ok(())
    }
}

/// Adapter turning a closure into a [`CommandResolver`]. Pure by default; call
/// [`Self::impure`] if the closure executes user code that may inspect or mutate the worktree.
pub struct FnResolver<F> {
    resolve: F,
    pure: bool,
}

impl<F> fmt::Debug for FnResolver<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnResolver")
            .field("pure", &self.pure)
            .finish_non_exhaustive()
    }
}

impl<F> FnResolver<F> {
    /// Mark this resolver as impure so unstaged changes are backed up and hidden before it runs.
    #[must_use]
    pub fn impure(mut self) -> Self {
        self.pure = false;
        self
    }
}

impl<F> CommandResolver for FnResolver<F>
where
    F: Fn(&ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> + Send + Sync,
{
    fn is_pure(&self) -> bool {
        self.pure
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        (self.resolve)(ctx)
    }
}

/// Create a [`CommandResolver`] from a closure.
pub fn resolver_fn<F>(resolve: F) -> FnResolver<F>
where
    F: Fn(&ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> + Send + Sync,
{
    FnResolver {
        resolve,
        pure: true,
    }
}

/// A rule whose commands are known up front.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StaticRule {
    /// Display label (rule name or glob key).
    pub label: String,
    /// Glob patterns selecting files for this rule.
    pub files: FilePatterns,
    /// Steps run in order; the commands inside one step run in parallel.
    pub steps: Vec<Vec<CommandSpec>>,
    /// `None` for a lint-staged rule, which does not say.
    pub access: Option<Access>,
    /// Globs of the files that decide the result, or empty when the rule does not say.
    pub inputs: Vec<String>,
}

impl StaticRule {
    /// A lint-staged rule that runs `commands` one after another.
    pub fn new(pattern: impl Into<String>, commands: Vec<CommandSpec>) -> Self {
        Self::with_steps(pattern, commands.into_iter().map(|c| vec![c]).collect())
    }

    /// A lint-staged rule.
    pub fn with_steps(pattern: impl Into<String>, steps: Vec<Vec<CommandSpec>>) -> Self {
        let label = pattern.into();
        Self {
            files: FilePatterns::glob(label.clone()),
            label,
            steps,
            access: None,
            inputs: Vec::new(),
        }
    }

    /// Construct a named rule with explicit file patterns, steps, access mode, and inputs.
    pub fn named(
        label: impl Into<String>,
        files: FilePatterns,
        steps: Vec<Vec<CommandSpec>>,
        access: Access,
        inputs: Vec<String>,
    ) -> Self {
        Self {
            label: label.into(),
            files,
            steps,
            access: Some(access),
            inputs,
        }
    }

    /// Override the display label of this rule.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// Replace the file selection patterns of this rule.
    #[must_use]
    pub fn with_files(mut self, files: FilePatterns) -> Self {
        self.files = files;
        self
    }

    /// Declare whether this rule reads or writes its matched files.
    #[must_use]
    pub fn with_access(mut self, access: Access) -> Self {
        self.access = Some(access);
        self
    }

    /// Set the `inputs` globs used for content-addressed skipping on read-only rules.
    #[must_use]
    pub fn with_inputs(mut self, inputs: Vec<String>) -> Self {
        self.inputs = inputs;
        self
    }

    /// The task of this rule for `files`. Its inputs are relative to `dir`.
    pub fn task(
        &self,
        repo_root: &Path,
        dir: &Path,
        files: Vec<String>,
    ) -> Result<ResolvedTask, ResolveError> {
        let steps = self
            .steps
            .iter()
            .map(|step| step.iter().cloned().map(TaskAction::Command).collect())
            .collect();
        let mut task = match self.access {
            Some(access) => ResolvedTask::with_access(self.label.clone(), steps, files, access),
            None => ResolvedTask::new(self.label.clone(), steps, files),
        };
        if !self.inputs.is_empty() {
            task.inputs = Some(Inputs::new(repo_root, dir, self.inputs.clone())?);
        }
        Ok(task)
    }
}

/// Built-in resolver for rules that need no host code.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct StaticRules {
    /// Ordered list of rules evaluated against selected files.
    pub rules: Vec<StaticRule>,
}

impl StaticRules {
    /// Create a [`StaticRules`] resolver from an ordered list of [`StaticRule`] definitions.
    pub fn new(rules: Vec<StaticRule>) -> Self {
        Self { rules }
    }
}

impl CommandResolver for StaticRules {
    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let mut tasks = Vec::new();
        for rule in &self.rules {
            let matched: Vec<String> = ctx
                .matching_files(&rule.files)?
                .into_iter()
                .map(|file| file.repo_path.clone())
                .collect();
            if !matched.is_empty() {
                tasks.push(rule.task(ctx.repo_root, ctx.cwd, matched)?);
            }
        }
        Ok(tasks)
    }
}

/// Split a command string into argv tokens exactly as lint-staged 17 does
/// (`parseArgsStringToArgv`): whitespace separates tokens, a pair of `'` or `"` quotes groups
/// characters (including whitespace) and is removed, and nothing else is special. Backslashes
/// stay literal, so Windows paths such as `.\scripts\check.js` keep their separators.
pub(crate) fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;

    for c in input.chars() {
        if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                current.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
            has_token = true;
        } else if is_js_whitespace(c) {
            if has_token {
                words.push(std::mem::take(&mut current));
                has_token = false;
            }
        } else {
            current.push(c);
            has_token = true;
        }
    }

    if has_token {
        words.push(current);
    }

    words
}

/// JavaScript's `\s`, which lint-staged splits on: Unicode whitespace plus U+FEFF, but not
/// U+0085.
fn is_js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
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
        // lint-staged keeps backslashes literal and has no escapes.
        assert_eq!(
            split_shell_words(r#"node args.cjs scripts\lint.js "c\d" --x="y z" 'q\r' """#),
            vec![
                "node",
                "args.cjs",
                r"scripts\lint.js",
                r"c\d",
                "--x=y z",
                r"q\r",
                ""
            ]
        );
        assert_eq!(
            split_shell_words("  eslint\t--fix  "),
            vec!["eslint", "--fix"]
        );
    }
}
