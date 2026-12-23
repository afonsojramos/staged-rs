//! Finds the config of each staged file when the user does not name one, like `lint-staged` 17.
//!
//! Three things are different on purpose:
//!
//! - Files outside the working directory only match patterns that start with `..`. When a config is
//!   above the working directory and another one is below, `lint-staged` runs the upper one on the
//!   whole repository.
//! - A pattern that starts with `..` finds files in addition to the closest config of each file. In
//!   `lint-staged`, the config with the pattern takes the files away from all configs above it.
//! - A manifest without rules in the working directory does not hide the config of a directory
//!   above.
//!
//! A pattern that starts with `..` can go unnoticed when its config is not the closest one of any
//! staged file, and:
//!
//! - Git does not track the config yet. To find it, Git would have to read every directory in every
//!   run.
//! - A JavaScript config has the pattern from an installed package, or from an expression without
//!   `..` in quotes. See [`Candidate`].
//!
//! For the same reason, a JavaScript config counts as a second config although it may turn out to be
//! broken, which `lint-staged` only finds out because it loads all of them.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};

use staged_core::git::Git;
use staged_core::{
    CommandResolver, FilePatterns, ResolveContext, ResolveError, ResolvedTask, TaskAction,
};

use crate::config::{
    CANDIDATE_FILES, ConfigError, ConfigFile, ConfigRules, LoadOptions, LoadedConfig,
    find_config_in_dir, is_config, is_manifest, relative_slash_path,
};
use crate::js_config::{canonicalize_clean, is_js_config_path, js_path};

/// Resolver for discovered configs.
pub struct DiscoveredConfigResolver {
    relative: bool,
    load: LoadOptions,
    explicit_cwd: bool,
    tracked: Listing,
    /// Which config applies to which files. This runs no code of the user, so it happens before
    /// unstaged changes are hidden.
    located: OnceLock<Result<Vec<Located>, String>>,
    /// The same with the rules. A JavaScript config is a program, so it loads after that.
    scopes: OnceLock<Result<Vec<Scope>, String>>,
}

/// A config that was found, and may still have to load.
struct Located {
    config: Arc<ConfigFile>,
    /// Where its commands run.
    dir: PathBuf,
    /// Indexes of the staged files that it is the closest config of.
    own: HashSet<usize>,
}

/// A config, and the files it can match.
struct Scope {
    config: Arc<LoadedConfig>,
    /// Where the commands run, and what globs and `inputs` are relative to.
    dir: PathBuf,
    /// Shown before the names of the rules when there are several configs.
    label: String,
    files: Vec<ScopedFile>,
}

struct ScopedFile {
    repo_path: String,
    /// Relative to [`Scope::dir`].
    relative: String,
    absolute: PathBuf,
}

impl Scope {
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

impl DiscoveredConfigResolver {
    /// `explicit_cwd` says that the user passed `--cwd`. All commands then run there.
    pub fn new(relative: bool, load: LoadOptions, explicit_cwd: bool) -> Self {
        Self {
            relative,
            load,
            explicit_cwd,
            tracked: Listing::default(),
            located: OnceLock::new(),
            scopes: OnceLock::new(),
        }
    }

    fn located(&self, ctx: &ResolveContext<'_>) -> Result<&[Located], ResolveError> {
        self.located
            .get_or_init(|| self.locate(ctx).map_err(|error| error.to_string()))
            .as_deref()
            .map_err(|message| ResolveError::Custom(message.clone()))
    }

    fn scopes(&self, ctx: &ResolveContext<'_>) -> Result<&[Scope], ResolveError> {
        self.scopes
            .get_or_init(|| {
                let located = self.located(ctx).map_err(|error| match error {
                    ResolveError::Custom(message) => message,
                    other => other.to_string(),
                })?;
                self.load(located, ctx).map_err(|error| error.to_string())
            })
            .as_deref()
            .map_err(|message| ResolveError::Custom(message.clone()))
    }

    fn locate(&self, ctx: &ResolveContext<'_>) -> Result<Vec<Located>, ConfigError> {
        let places = Places::new(ctx);
        let mut finder = self.finder(&places);
        let files = absolute_paths(ctx, &places.root);
        let start = &places.start;
        let mut found: Vec<(Arc<ConfigFile>, HashSet<usize>)> = Vec::new();
        let mut position: HashMap<PathBuf, usize> = HashMap::new();
        let mut add = |config: Arc<ConfigFile>| {
            *position.entry(config.path.clone()).or_insert_with(|| {
                found.push((config, HashSet::new()));
                found.len() - 1
            })
        };
        let mut owners = Vec::with_capacity(files.len());
        for file in &files {
            let own = match file.parent().filter(|_| file.starts_with(start)) {
                Some(dir) => finder.closest(dir)?.map(&mut add),
                None => None,
            };
            owners.push(own);
        }
        for config in finder.may_reach_outside() {
            add(config);
        }
        for (file, own) in owners.into_iter().enumerate() {
            if let Some(own) = own {
                found[own].1.insert(file);
            }
        }

        // Like lint-staged, only fail when there is no config at all: in a monorepo, the staged
        // files can all be outside the packages that have one.
        if found.is_empty() && !finder.has_any()? {
            return Err(ConfigError::NotFound);
        }
        let is_alone = found.len() == 1;
        // The deepest config first, which is the order of lint-staged.
        found.sort_by_cached_key(|(config, _)| {
            (
                Reverse(config.dir.components().count()),
                config.path.clone(),
            )
        });
        Ok(found
            .into_iter()
            .map(|(config, own)| Located {
                dir: self.run_dir(&config, &places, || {
                    is_alone && finder.is_only(&config, &[])
                }),
                config,
                own,
            })
            .collect())
    }

    /// Where the commands of a config run.
    fn run_dir(
        &self,
        config: &ConfigFile,
        places: &Places,
        is_only: impl FnOnce() -> bool,
    ) -> PathBuf {
        if self.explicit_cwd {
            places.cwd.clone()
        } else if config.is_lint_staged && is_only() {
            // lint-staged documents the directory of the config, but does that only when it finds
            // several.
            places.start.clone()
        } else {
            config.dir.clone()
        }
    }

    fn finder<'a>(&'a self, places: &'a Places) -> Finder<'a> {
        let tracked = self.tracked.files(&places.root).iter();
        Finder {
            root: &places.root,
            start: &places.start,
            options: &self.load,
            closest: HashMap::new(),
            tracked: tracked
                .filter(|file| file.path.starts_with(&places.start))
                .collect(),
        }
    }

    fn load(
        &self,
        located: &[Located],
        ctx: &ResolveContext<'_>,
    ) -> Result<Vec<Scope>, ConfigError> {
        let places = Places::new(ctx);
        let mut broken = Vec::new();
        let mut loaded = HashMap::new();
        // No staged file needs these. They may not even have a rule for one.
        for unneeded in located.iter().filter(|found| found.own.is_empty()) {
            match unneeded.config.load(&unneeded.dir, &self.load) {
                Ok(config) => {
                    loaded.insert((&unneeded.config.path, unneeded.dir.clone()), config);
                }
                Err(error) => {
                    if !self.load.quiet {
                        say!("⚠ Ignoring a config that staged files do not need: {error}");
                    }
                    broken.push(unneeded.config.path.clone());
                }
            }
        }
        let mut usable: Vec<(&Located, PathBuf)> = located
            .iter()
            .filter(|found| !broken.contains(&found.config.path))
            .map(|found| (found, found.dir.clone()))
            .collect();
        // lint-staged does not count a broken config, so another one can be the only one now.
        if let ([(found, dir)], false) = (&mut usable[..], broken.is_empty()) {
            *dir = self.run_dir(&found.config, &places, || {
                self.finder(&places).is_only(&found.config, &broken)
            });
        }

        let files = absolute_paths(ctx, &places.root);
        let mut scopes = Vec::with_capacity(usable.len());
        for (found, dir) in usable {
            let config = match loaded.remove(&(&found.config.path, dir.clone())) {
                Some(config) => config,
                None => found.config.load(&dir, &self.load)?,
            };
            let reaches_outside = config.reaches_outside();
            let files: Vec<ScopedFile> = files
                .iter()
                .zip(ctx.staged_files)
                .enumerate()
                .map(|(index, pair)| (found.own.contains(&index), pair))
                .filter(|(is_own, _)| *is_own || reaches_outside)
                .filter_map(|(is_own, (path, file))| {
                    let relative = relative_slash_path(path, &dir);
                    (is_own || relative.starts_with("../")).then(|| ScopedFile {
                        repo_path: file.repo_path.clone(),
                        relative,
                        absolute: file.abs_path.clone(),
                    })
                })
                .collect();
            if files.is_empty() {
                continue;
            }
            let label = match relative_slash_path(&found.config.dir, &places.root).as_str() {
                "." => String::new(),
                directory => format!("{directory}: "),
            };
            scopes.push(Scope {
                config,
                dir,
                label,
                files,
            });
        }
        if let [only] = &mut scopes[..] {
            only.label.clear();
        }
        Ok(scopes)
    }
}

/// The directories of a run.
struct Places {
    root: PathBuf,
    cwd: PathBuf,
    /// The working directory in the repository. With `--repo-root`, `cwd` can be somewhere else.
    start: PathBuf,
}

impl Places {
    fn new(ctx: &ResolveContext<'_>) -> Self {
        let root = canonicalize_clean(ctx.repo_root);
        let cwd = canonicalize_clean(ctx.cwd);
        let is_inside = cwd.starts_with(&root);
        Self {
            start: if is_inside { &cwd } else { &root }.clone(),
            root,
            cwd,
        }
    }
}

/// The staged files. Not canonicalized: a task sees the path that Git knows, also when the file is
/// gone or became a link.
fn absolute_paths(ctx: &ResolveContext<'_>, root: &Path) -> Vec<PathBuf> {
    ctx.staged_files
        .iter()
        .map(|file| root.join(&file.repo_path))
        .collect()
}

impl CommandResolver for DiscoveredConfigResolver {
    fn is_pure(&self) -> bool {
        false
    }

    /// A JavaScript config is a program, also when it exports no functions.
    fn is_pure_for(&self, ctx: &ResolveContext<'_>) -> bool {
        // An error is better reported before anything is hidden.
        self.located(ctx).map_or(true, |located| {
            located
                .iter()
                .all(|found| !is_js_config_path(&found.config.path))
        })
    }

    fn started(&self, repo_root: &Path) {
        self.tracked.start(canonicalize_clean(repo_root));
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let mut tasks = Vec::new();
        for scope in self.scopes(ctx)? {
            if !self.load.quiet {
                for warning in &scope.config.warnings {
                    say!("{warning}");
                }
            }
            let mut push = |mut task: ResolvedTask| {
                task.label.insert_str(0, &scope.label);
                tasks.push(task);
            };
            match &scope.config.rules {
                ConfigRules::Static(static_rules) => {
                    for rule in &static_rules.rules {
                        let matched = scope.matching(&rule.files)?;
                        if matched.is_empty() {
                            continue;
                        }
                        let mut task =
                            rule.task(ctx.repo_root, &scope.dir, repo_paths(&matched))?;
                        for action in task.steps.iter_mut().flatten() {
                            if let TaskAction::Command(command) = action {
                                command.cwd = Some(scope.dir.clone());
                            }
                        }
                        push(task);
                    }
                }
                ConfigRules::Js(js) => {
                    for (index, rule) in js.rules.iter().enumerate() {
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
                        if let Some(task) = js.task(index, files, &arguments, ctx.repo_root, ctx)? {
                            push(task);
                        }
                    }
                }
            }
        }
        Ok(tasks)
    }
}

/// Looks for config files, and remembers what it found in each directory.
struct Finder<'a> {
    root: &'a Path,
    /// Where `staged` runs, in the repository. Configs in other directories do not count.
    start: &'a Path,
    options: &'a LoadOptions,
    /// The config that is the closest one for a directory, also when it is above the repository.
    closest: HashMap<PathBuf, Option<Arc<ConfigFile>>>,
    /// Files below `start` that Git tracks and that have the name of a config.
    tracked: Vec<&'a Candidate>,
}

impl Finder<'_> {
    /// The config in `dir`, or in the first directory above that has one.
    fn closest(&mut self, dir: &Path) -> Result<Option<Arc<ConfigFile>>, ConfigError> {
        let mut visited = Vec::new();
        let mut found = None;
        for dir in dir.ancestors() {
            if let Some(known) = self.closest.get(dir) {
                found.clone_from(known);
                break;
            }
            visited.push(dir.to_path_buf());
            found = find_config_in_dir(dir, self.options)?.map(Arc::new);
            if found.is_some() {
                break;
            }
            if dir == self.root {
                found = self.above_repo()?;
                break;
            }
        }
        for dir in visited {
            self.closest.insert(dir, found.clone());
        }
        Ok(found)
    }

    /// A submodule, or a worktree inside its repository, can use the config of that repository.
    /// Like lint-staged, only look there when no directory from `start` up to the root has a file
    /// that could be a config.
    fn above_repo(&self) -> Result<Option<Arc<ConfigFile>>, ConfigError> {
        let candidate = |dir: &Path| {
            CANDIDATE_FILES
                .iter()
                .map(|name| dir.join(name))
                .find(|file| file.is_file())
        };
        let above = self.root.components().count();
        let mut found = None;
        for dir in self.start.ancestors() {
            let Some(file) = candidate(dir) else { continue };
            if dir.components().count() < above {
                if is_trusted(&file, self.root) {
                    found = find_config_in_dir(dir, self.options)?.map(Arc::new);
                } else if !self.options.quiet {
                    say!(
                        "⚠ Ignoring {}, because it belongs to another user.",
                        file.display()
                    );
                }
            }
            break;
        }
        Ok(found)
    }

    /// Whether lint-staged would find no config but this one and the ones that are `broken`. In its
    /// own directory, the answer makes no difference.
    fn is_only(&mut self, config: &ConfigFile, broken: &[PathBuf]) -> bool {
        let counts = |path: &PathBuf| *path != config.path && !broken.contains(path);
        config.dir != self.start
            && !self.nearest().is_some_and(|nearest| counts(&nearest.path))
            && !self.any(|file| counts(&file.path))
    }

    /// The config of the working directory, unless it is broken. When staged files need it, the
    /// error comes up where they look for it.
    fn nearest(&mut self) -> Option<Arc<ConfigFile>> {
        self.closest(self.start).unwrap_or_default()
    }

    /// Whether there is any config at all.
    fn has_any(&mut self) -> Result<bool, ConfigError> {
        Ok(self.closest(self.start)?.is_some() || self.any(|_| true))
    }

    /// Whether one of these files is a config. To find the ones that are not tracked, Git has to
    /// read every directory, so they come last.
    fn any(&self, counts: impl Fn(&Candidate) -> bool) -> bool {
        let is_config = |file: &Candidate| {
            counts(file) && file.can_have_rules && is_config(&file.path, self.options)
        };
        self.tracked.iter().any(|file| is_config(file))
            || list(self.start, &["--others", "--exclude-standard"])
                .iter()
                .any(is_config)
    }

    /// Configs that may have a pattern that starts with `..`, so that they can match files that
    /// they are not the closest config of.
    fn may_reach_outside(&mut self) -> Vec<Arc<ConfigFile>> {
        // It can be untracked, or above the repository.
        let mut found: Vec<_> = self
            .nearest()
            .into_iter()
            .filter(|config| Candidate::new(config.path.clone()).may_reach_outside)
            .collect();
        let mut dirs = HashSet::new();
        for file in &self.tracked {
            let dir = file.path.parent().unwrap_or(self.root);
            if file.may_reach_outside && dirs.insert(dir) {
                // A broken one that files need is reported when it turns out to be their closest.
                let config = find_config_in_dir(dir, self.options).unwrap_or_default();
                found.extend(config.map(Arc::new));
            }
        }
        found
    }
}

/// The tracked files with the name of a config. In a repository with 50,000 files and 500 packages,
/// it takes 10 ms to find and read them, so it starts early, next to other work of the run.
#[derive(Default)]
struct Listing {
    thread: Mutex<Option<JoinHandle<Vec<Candidate>>>>,
    files: OnceLock<Vec<Candidate>>,
}

impl Listing {
    fn start(&self, root: PathBuf) {
        let thread = thread::spawn(move || list(&root, &["--cached"]));
        *self.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(thread);
    }

    fn files(&self, root: &Path) -> &[Candidate] {
        self.files.get_or_init(|| {
            let thread = self
                .thread
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            match thread.map(JoinHandle::join) {
                Some(Ok(files)) => files,
                _ => list(root, &["--cached"]),
            }
        })
    }
}

/// Files below `dir` that have the name of a config. Naming all files takes Git a fraction of the
/// time that matching pathspecs does.
fn list(dir: &Path, which: &[&str]) -> Vec<Candidate> {
    let args = [&["ls-files", "-z"], which].concat();
    Git::new(dir)
        .run(&args)
        .unwrap_or_default()
        .split(|&byte| byte == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .filter(|path| CANDIDATE_FILES.contains(&path.rsplit('/').next().unwrap_or(path)))
        .map(|path| dir.join(path))
        // The file can be missing in a sparse checkout.
        .filter(|path| path.is_file())
        .map(Candidate::new)
        .collect()
}

/// A file with the name of a config, and what its text says about it.
///
/// To read the rules of a JavaScript config takes a Node.js process, which every commit in a
/// monorepo with many of them should not cost. So its text has to tell whether it may have a
/// pattern that starts with `..`, together with the text of the files that it imports by path.
struct Candidate {
    path: PathBuf,
    /// Most packages have a manifest without rules.
    can_have_rules: bool,
    /// Whether it may have a pattern that starts with `..`.
    may_reach_outside: bool,
}

impl Candidate {
    fn new(path: PathBuf) -> Self {
        let text = fs::read_to_string(&path).unwrap_or_default();
        let can_have_rules = !path.file_name().is_some_and(is_manifest) || text.contains("staged");
        let may_reach_outside = if is_js_config_path(&path) {
            module_names_parent(&path, &text, &mut HashSet::new())
        } else {
            can_have_rules && text.contains("../")
        };
        Self {
            path,
            can_have_rules,
            may_reach_outside,
        }
    }
}

/// Whether a module, or one that it imports by path, has a string that starts with `..` and is not
/// the path of an import. Also when an import leads to something else than a file, because Node.js
/// knows more ways to find one.
fn module_names_parent(path: &Path, text: &str, seen: &mut HashSet<PathBuf>) -> bool {
    const IMPORTS: [&str; 4] = ["from", "import", "import(", "require("];
    const ENDINGS: [&str; 5] = ["", ".js", ".json", ".cjs", ".ts"];
    // Node.js imports relative to the file that a link leads to.
    let path = canonicalize_clean(path);
    let dir = path.parent().unwrap_or(&path).to_path_buf();
    if !seen.insert(path) {
        return false;
    }
    text.match_indices("./")
        .chain(text.match_indices(".."))
        .any(|(at, _)| {
            let Some(before) = text[..at].strip_suffix(['\'', '"', '`']) else {
                return false;
            };
            let quote = &text[before.len()..at];
            let mut keyword = before.trim_end();
            while let Some(comment) = keyword.strip_suffix("*/") {
                keyword = comment
                    .rsplit_once("/*")
                    .map_or("", |(code, _)| code)
                    .trim_end();
            }
            if !IMPORTS.iter().any(|import| keyword.ends_with(import)) {
                return text[at..].starts_with("..");
            }
            let Some((specifier, _)) = text[at..].split_once(quote) else {
                return false;
            };
            ENDINGS
                .iter()
                .map(|ending| dir.join(format!("{specifier}{ending}")))
                .find_map(|imported| Some((fs::read_to_string(&imported).ok()?, imported)))
                .is_none_or(|(text, imported)| module_names_parent(&imported, &text, seen))
        })
}

/// Whether a config outside the repository may run commands. In a directory that everyone can
/// write to, such as `/tmp`, it could be from anyone. Git asks the same about a repository.
#[cfg(unix)]
fn is_trusted(file: &Path, repo_root: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let user = unsafe { libc::geteuid() };
    let repo_owner = fs::metadata(repo_root).map(|meta| meta.uid()).ok();
    // Both a link and the file that it leads to.
    [fs::symlink_metadata(file), fs::metadata(file)]
        .into_iter()
        .all(|meta| {
            meta.is_ok_and(|meta| [Some(0), Some(user), repo_owner].contains(&Some(meta.uid())))
        })
}

#[cfg(not(unix))]
fn is_trusted(_file: &Path, _repo_root: &Path) -> bool {
    true
}
