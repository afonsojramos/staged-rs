mod js_validation;
mod static_formats;

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use staged_core::{Access, CancelToken, StaticRules};

use crate::js_config::{LoadedJsConfig, is_js_config_path};
use crate::reporter::WarningSink;
use crate::{braces, js_text};

pub(crate) use self::js_validation::{
    RawJsConfig, ValidatedJsAction, ValidatedJsRule, validate_raw_js_config,
};
use self::js_validation::{parse_javascript, parse_javascript_for_migration};
use self::static_formats::{
    LINT_STAGED_KEY, manifest_has_staged_key, parse_file, parse_file_for_migration,
    parse_manifest_for_migration, parse_package_manifest, parse_stdin,
};

#[derive(Debug, Default)]
struct RuleFilterState {
    evaluated: AtomicBool,
    matched_only: Mutex<HashSet<usize>>,
    matched_skip: Mutex<HashSet<usize>>,
}

/// Rule filter parsed from `--only` and `--skip`, supporting brace-aware comma lists and
/// scope-qualified selectors (`<dir>: <rule>`).
#[derive(Debug, Clone, Default)]
pub struct RuleFilter {
    only: Vec<String>,
    skip: Vec<String>,
    state: Arc<RuleFilterState>,
}

impl RuleFilter {
    pub fn new(only: Vec<String>, skip: Vec<String>) -> Self {
        Self {
            only,
            skip,
            state: Arc::new(RuleFilterState::default()),
        }
    }

    /// Parse repeatable CLI filter arguments into rule selectors, splitting on commas only
    /// outside `{...}`, `(...)`, and `[...]` so glob keys such as `*.{rs,md}` stay intact.
    pub fn parse_list(raw_values: &[String]) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for raw in raw_values {
            for part in split_filter_commas(raw) {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    return Err("rule filter name cannot be empty".to_owned());
                }
                out.push(trimmed.to_owned());
            }
        }
        Ok(out)
    }

    /// Whether a rule `rule_name` belonging to optional repo-relative `scope_dir` (e.g.
    /// `Some("packages/web")` or `None` for the root/explicit config) should run.
    pub fn matches(&self, scope_dir: Option<&str>, rule_name: &str) -> bool {
        self.state.evaluated.store(true, Ordering::Release);
        let mut only_hit = self.only.is_empty();
        if !self.only.is_empty() {
            let mut matched = self
                .state
                .matched_only
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (idx, selector) in self.only.iter().enumerate() {
                if selector_matches(scope_dir, rule_name, selector) {
                    matched.insert(idx);
                    only_hit = true;
                }
            }
        }
        let mut skip_hit = false;
        if !self.skip.is_empty() {
            let mut matched = self
                .state
                .matched_skip
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (idx, selector) in self.skip.iter().enumerate() {
                if selector_matches(scope_dir, rule_name, selector) {
                    matched.insert(idx);
                    skip_hit = true;
                }
            }
        }
        only_hit && !skip_hit
    }

    /// Emit warnings for any `--only` or `--skip` selectors that did not match any configured rule
    /// once rules have been inspected.
    pub fn warn_unmatched(&self, warnings: &WarningSink) {
        if !self.state.evaluated.load(Ordering::Acquire) {
            return;
        }
        if !self.only.is_empty() {
            let matched = self
                .state
                .matched_only
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (idx, selector) in self.only.iter().enumerate() {
                if !matched.contains(&idx) {
                    warnings.emit(format_args!(
                        "⚠ `--only` selector `{selector}` did not match any configured rule."
                    ));
                }
            }
        }
        if !self.skip.is_empty() {
            let matched = self
                .state
                .matched_skip
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (idx, selector) in self.skip.iter().enumerate() {
                if !matched.contains(&idx) {
                    warnings.emit(format_args!(
                        "⚠ `--skip` selector `{selector}` did not match any configured rule."
                    ));
                }
            }
        }
    }
}

fn selector_matches(scope_dir: Option<&str>, rule_name: &str, selector: &str) -> bool {
    if rule_name == selector {
        return true;
    }
    scope_dir.is_some_and(|dir| {
        selector
            .strip_prefix(dir)
            .and_then(|rest| rest.strip_prefix(": "))
            .is_some_and(|name| name == rule_name)
    })
}

fn split_filter_commas(raw: &str) -> Vec<&str> {
    let bytes: Vec<(usize, char)> = raw.char_indices().collect();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket = false;
    let mut bracket_first = false;
    let mut escaped = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let (byte_idx, ch) = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if bracket {
            if let Some(next_i) = skip_posix_bracket_atom(&bytes, i) {
                bracket_first = false;
                i = next_i;
                continue;
            }
            if ch == ']' && !bracket_first {
                bracket = false;
            } else {
                bracket_first = false;
            }
            i += 1;
            continue;
        }
        match ch {
            '[' => {
                bracket = true;
                bracket_first = true;
                if i + 1 < bytes.len() && (bytes[i + 1].1 == '!' || bytes[i + 1].1 == '^') {
                    i += 1;
                }
            }
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            ',' if brace_depth == 0 && paren_depth == 0 => {
                parts.push(&raw[start..byte_idx]);
                start = byte_idx + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&raw[start..]);
    parts
}

/// Skip POSIX bracket atoms (`[:alpha:]`, `[=a=]`, `[.ch.]`) inside `[...]` so their inner `]`
/// does not prematurely end bracket mode.
fn skip_posix_bracket_atom(bytes: &[(usize, char)], i: usize) -> Option<usize> {
    if i + 4 >= bytes.len() || bytes[i].1 != '[' {
        return None;
    }
    let delim = bytes[i + 1].1;
    if !matches!(delim, ':' | '=' | '.') {
        return None;
    }
    let rel_end = bytes[i + 2..]
        .windows(2)
        .position(|w| w[0].1 == delim && w[1].1 == ']')?;
    if rel_end == 0 {
        return None;
    }
    Some(i + 2 + rel_end + 2)
}

/// A rule extracted verbatim for `staged init` migration before `--check` selection discards the
/// sibling command.
#[derive(Debug, Clone)]
pub enum MigrationRule {
    LintStaged {
        glob: String,
        steps: Vec<Vec<staged_core::CommandSpec>>,
    },
    Named {
        name: String,
        files: Vec<String>,
        fix: Option<Vec<Vec<staged_core::CommandSpec>>>,
        check: Option<Vec<Vec<staged_core::CommandSpec>>>,
        pass_files: bool,
        inputs: Vec<String>,
    },
}

/// Outcome of inspecting a candidate config file for `staged init`.
pub enum MigrationSource {
    /// Manifest contains a `staged` key (and optional `lint-staged` migration result).
    HasStagedKey {
        lint_staged: Option<Result<Vec<MigrationRule>, ConfigError>>,
    },
    /// Static `lint-staged` config or `package.*` `lint-staged` key ready to migrate.
    LintStaged(Vec<MigrationRule>),
    /// Dynamic JS/TS config containing code/functions that cannot be migrated statically.
    DynamicProgram,
    /// Manifest without `staged` or `lint-staged` rules.
    Nothing,
}

/// Whether `path` (`package.json`, `package.yaml`, or `package.yml`) declares a `staged` key,
/// checked independently of whether any sibling `lint-staged` key is valid.
pub fn has_staged_key_in_manifest(path: &Path) -> bool {
    manifest_has_staged_key(path)
}

/// Inspect `path` for `staged init` using the same parsers and validation rules as runtime
/// discovery, preserving both `fix` and `check` sides of any named rules.
pub fn load_for_migration(
    path: &Path,
    options: &LoadOptions,
) -> Result<MigrationSource, ConfigError> {
    if is_js_config_path(path) {
        let text = read(path)?;
        return match parse_javascript_for_migration(path, &text, options) {
            Some(Ok(rules)) => Ok(MigrationSource::LintStaged(rules)),
            Some(Err(err)) => Err(err),
            None => Ok(MigrationSource::DynamicProgram),
        };
    }
    if path.file_name().is_some_and(is_manifest) {
        return parse_manifest_for_migration(path, options);
    }
    parse_file_for_migration(path, options).map(MigrationSource::LintStaged)
}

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
    /// Format-aware sink for config/loader warnings.
    pub warnings: Arc<WarningSink>,
}

/// Names the JSON schema for editors.
pub(super) const SCHEMA_KEY: &str = "$schema";

/// Top-level keys starting with `$` (other than `$schema`) are reserved for future staged options.
pub(super) fn reserved_top_level_key_error(key: &str) -> Option<String> {
    if key.starts_with('$') && key != SCHEMA_KEY {
        Some(format!(
            "unknown top-level option `{key}`: top-level keys starting with `$` are reserved for \
             staged options (only `{SCHEMA_KEY}` is currently supported; use `./{key}` or `[$]...` \
             for a literal glob)"
        ))
    } else {
        None
    }
}

/// What `finalize_loaded_config` and the JavaScript bridge warn about.
pub const GIT_ADD_WARNING: &str = "⚠ Some of your tasks use `git add` command. Please remove it from the config since all modifications made by tasks will be automatically added to the git commit index.";

/// The JavaScript bridge says the same.
fn inputs_without_check(name: &str) -> String {
    format!("rule `{name}` has `inputs`, but no `check` command to skip. A fixer always runs")
}

/// The JavaScript bridge says the same.
pub(super) const RULE_WITHOUT_NAME: &str =
    "a rule with `files` needs a name, for example `lint: { files, fix }`";

/// The JavaScript bridge says the same.
fn no_check_warning(name: &str) -> String {
    format!("⚠ Rule `{name}` has no `check` command, so `--check` runs its `fix` command.")
}

/// Repair globs such as `*.{ts}`, like lint-staged, and say so.
pub(super) fn fix_braces(pattern: &str, warnings: &mut Vec<String>) -> String {
    let fixed = braces::fix(pattern);
    if fixed != pattern {
        warnings.push(format!(
            "⚠ Detected incorrect braces with only single value: `{pattern}`. Reformatted as: `{fixed}`"
        ));
    }
    fixed
}

pub(super) struct SelectedNamedRule<T> {
    pub files: Vec<String>,
    pub inputs: Vec<String>,
    pub access: Access,
    pub chosen: T,
}

/// Shared named-rule semantic validation across JSON/YAML/TOML/manifests and static/dynamic JS:
/// selects `fix` vs `check`, validates `inputs` requires a usable `check`, normalizes single-value
/// braces, and emits `--check` fallback warnings.
pub(super) fn select_named_rule<T>(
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
        parse_explicit_stdin(options).map(Some)
    } else if is_js_config_path(path) {
        let text = read(path).unwrap_or_default();
        parse_javascript(path, &text, options).transpose()
    } else {
        parse_file(path, options).map(Some)
    }
}

#[cfg(not(unix))]
fn parse_explicit_stdin(options: &LoadOptions) -> Result<StaticConfig, ConfigError> {
    parse_stdin(std::io::stdin().lock(), options)
}

#[cfg(unix)]
fn parse_explicit_stdin(options: &LoadOptions) -> Result<StaticConfig, ConfigError> {
    use std::os::fd::AsRawFd as _;

    let stdin = std::io::stdin().lock();
    parse_cancellable_fd(stdin.as_raw_fd(), options)
}

/// Read JSON config from a raw Unix file descriptor using `poll(2)` + a self-pipe wired to
/// `options.cancel.on_cancel`, so cancellation wakes a blocked `-c -` reader immediately even
/// while the producer keeps the pipe open.
#[cfg(unix)]
fn parse_cancellable_fd(
    fd: std::os::fd::RawFd,
    options: &LoadOptions,
) -> Result<StaticConfig, ConfigError> {
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    struct CancellableFd<'a> {
        fd: std::os::fd::RawFd,
        wake_read: OwnedFd,
        // Drop `_guard` BEFORE `_wake_write` so the cancel callback is revoked before closing
        // the write end of the wake pipe.
        _guard: staged_core::CancelGuard,
        _wake_write: Arc<Mutex<Option<OwnedFd>>>,
        cancel: &'a CancelToken,
    }

    impl Read for CancellableFd<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            loop {
                if self.cancel.is_cancelled() {
                    return Err(io::Error::other(
                        "cancelled while reading config from stdin",
                    ));
                }
                let mut fds = [
                    libc::pollfd {
                        fd: self.fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: self.wake_read.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: `fds` points to 2 valid `pollfd` structs for the duration of `poll`.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if self.cancel.is_cancelled()
                    || (fds[1].revents & (libc::POLLIN | libc::POLLHUP)) != 0
                {
                    return Err(io::Error::other(
                        "cancelled while reading config from stdin",
                    ));
                }
                if fds[0].revents != 0 {
                    // SAFETY: `buf` is a valid writable byte slice of length `buf.len()`.
                    let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                    return usize::try_from(n).map_err(|_| io::Error::other("negative read count"));
                }
            }
        }
    }

    let mut pipe_fds = [0 as libc::c_int; 2];
    // SAFETY: `pipe_fds` is a valid 2-element array for `libc::pipe`.
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        return Err(ConfigError::Stdin(io::Error::last_os_error().to_string()));
    }
    // SAFETY: `pipe(2)` succeeded and returned two newly owned file descriptors.
    let (wake_read, wake_write_fd) = unsafe {
        (
            OwnedFd::from_raw_fd(pipe_fds[0]),
            OwnedFd::from_raw_fd(pipe_fds[1]),
        )
    };
    for owned in [&wake_read, &wake_write_fd] {
        // SAFETY: Setting FD_CLOEXEC on a valid owned fd is always safe.
        unsafe {
            let flags = libc::fcntl(owned.as_raw_fd(), libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
    // SAFETY: Setting O_NONBLOCK on the wake write fd guarantees `on_cancel` never blocks.
    unsafe {
        let flags = libc::fcntl(wake_write_fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(
                wake_write_fd.as_raw_fd(),
                libc::F_SETFL,
                flags | libc::O_NONBLOCK,
            );
        }
    }

    let wake_write = Arc::new(Mutex::new(Some(wake_write_fd)));
    let wake_for_cb = Arc::clone(&wake_write);
    let guard = options.cancel.on_cancel(move || {
        if let Some(fd) = wake_for_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            let byte = 1u8;
            // SAFETY: writing one byte to a valid non-blocking owned pipe fd.
            unsafe {
                let _ = libc::write(fd.as_raw_fd(), (&raw const byte).cast(), 1);
            }
        }
    });

    let reader = CancellableFd {
        fd,
        wake_read,
        _guard: guard,
        _wake_write: wake_write,
        cancel: &options.cancel,
    };
    parse_stdin(reader, options)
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

/// Like Node.js, this replaces invalid UTF-8 sequences and strips a leading UTF-8 BOM so
/// Windows-authored JSON, YAML, and TOML config files parse cleanly.
pub(super) fn read(path: &Path) -> Result<String, ConfigError> {
    let bytes = fs::read(path).map_err(|error| ConfigError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

pub fn is_manifest(name: impl AsRef<OsStr>) -> bool {
    let name = name.as_ref();
    name == "package.json" || name == "package.yaml" || name == "package.yml"
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn options(check: bool) -> LoadOptions {
        LoadOptions {
            cancel: CancelToken::new(),
            quiet: true,
            check,
            package_types: js_text::PackageTypeCache::default(),
            warnings: Arc::new(WarningSink::default()),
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
        /// An open pipe that delivers one byte per read to test split UTF-8 BOM stripping.
        struct OneByteOpen<'a>(&'a [u8]);
        impl Read for OneByteOpen<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.0.is_empty(), "would wait forever");
                if buffer.is_empty() {
                    return Ok(0);
                }
                buffer[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }

        let json = b"{\n  \"*.ts\": [\"a\", \"b\"],\n  \"*.md\": \"c {}\"\n}\n";
        let config = parse_stdin(Open(json), &options(false)).ok().unwrap();
        assert_eq!(describe(&config).len(), 2);

        // A UTF-8 BOM split across 1-byte reads on an open pipe must strip cleanly without
        // blocking past the closing newline.
        let bom_json = b"\xEF\xBB\xBF{\"*.ts\": \"a\"}\n";
        let config = parse_stdin(OneByteOpen(bom_json), &options(false))
            .ok()
            .unwrap();
        assert_eq!(describe(&config).len(), 1);
        let non_bom_one_byte = b"{\"*.ts\": \"a\"}\n";
        let config = parse_stdin(OneByteOpen(non_bom_one_byte), &options(false))
            .ok()
            .unwrap();
        assert_eq!(describe(&config).len(), 1);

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

    #[cfg(unix)]
    #[test]
    fn cancellable_stdin_wakes_immediately_while_pipe_stays_open() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        use std::time::{Duration, Instant};

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

        let opts = options(false);
        let cancel = opts.cancel.clone();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel.cancel();
        });

        let started = Instant::now();
        let result = parse_cancellable_fd(read_fd.as_raw_fd(), &opts);
        let elapsed = started.elapsed();
        trigger.join().unwrap();
        // Keep `write_fd` open until after `parse_cancellable_fd` returns so EOF never raced.
        drop(write_fd);
        assert!(result.is_err(), "cancelled stdin read must return Err");
        assert!(opts.cancel.is_cancelled());
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellable stdin took {elapsed:?} to wake on cancel"
        );
    }
}
