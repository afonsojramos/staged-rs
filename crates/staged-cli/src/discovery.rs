//! Finds the config of each staged file when the user does not name one, like `lint-staged` 17.
//!
//! These things are different on purpose:
//!
//! - Files outside the working directory only match patterns that start with `../`. When a config is
//!   above the working directory and another one is below, `lint-staged` runs the upper one on the
//!   whole repository.
//! - A pattern that starts with `../` finds files in addition to the closest config of each file. In
//!   `lint-staged`, the config with the pattern takes the files away from all configs above it.
//! - A manifest without rules in the working directory does not hide the config of a directory
//!   above.
//! - In the closest directory with a config, one has to work. When `lint-staged` can read none of
//!   them, it uses the config above.
//! - A directory has one config, the first one that works. In `lint-staged`, another one there can
//!   match files with a pattern that starts with `../`.
//! - `lint-staged` loads every config of the repository in every run, and fails when one has wrong
//!   values. This only runs a program, which is a JavaScript config that is more than data, when it can
//!   make a difference: when it is the closest one of a staged file, when its text does not prove that
//!   no pattern starts with `../`, or when it decides whether another config is the only one.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use staged_core::__private::relative_slash_path;
use staged_core::{
    CancelToken, CommandResolver, FilePatterns, ResolveContext, ResolveError, ResolvedTask,
    TaskAction,
};

use crate::config::{
    CANDIDATE_FILES, ConfigError, ConfigFile, ConfigRules, Content, LoadOptions, LoadedConfig,
    RuleFilter,
};
use crate::js_config::{Programs, canonicalize_clean, js_path};
use crate::listing::Listing;
use crate::reporter::WarningSink;

/// Resolver for discovered configs.
pub struct DiscoveredConfigResolver {
    relative: bool,
    load: LoadOptions,
    cwd: PathBuf,
    explicit_cwd: bool,
    filter: RuleFilter,
    listing: Listing,
    programs: Programs,
    /// What can be known without running code of the user, before unstaged changes are hidden.
    plan: OnceLock<Result<Plan, String>>,
    /// The configs with their rules. Some JavaScript configs are programs, so they load after that.
    scopes: OnceLock<Result<Vec<Scope>, String>>,
}

struct Plan {
    /// The configs that staged files may need. The deepest come first, as in lint-staged. When there
    /// are several in a directory, only the first one that works counts there.
    found: Vec<Found>,
    /// Whether there is another config, or it makes no difference.
    has_other: bool,
    /// JavaScript files that are another config if they load. Empty with `has_other`.
    others: Vec<Arc<ConfigFile>>,
}

struct Found {
    config: Arc<ConfigFile>,
    /// Indexes of the staged files that it is the closest config of. The other files only matter
    /// for patterns that start with `../`.
    own: HashSet<usize>,
}

/// A config, and the files it can match.
struct Scope {
    config: Arc<LoadedConfig>,
    /// Where the commands run, and what globs and `inputs` are relative to.
    dir: PathBuf,
    /// Repo-relative config directory (`None` at repo root), kept intact for `--only`/`--skip`
    /// even when only one scope has staged files and display `label` is cleared.
    rel_dir: Option<String>,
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
    pub fn new(
        relative: bool,
        load: LoadOptions,
        cwd: PathBuf,
        explicit_cwd: bool,
        filter: RuleFilter,
    ) -> Self {
        Self {
            relative,
            programs: Programs::new(load.clone()),
            load,
            cwd,
            explicit_cwd,
            filter,
            listing: Listing::default(),
            plan: OnceLock::new(),
            scopes: OnceLock::new(),
        }
    }

    /// Dynamic JS/TS config files discovered during planning that prevented a pure dry-run.
    pub fn impure_config_paths(&self, repo_root: &Path) -> Vec<String> {
        let Some(Ok(plan)) = self.plan.get() else {
            return Vec::new();
        };
        let root = canonicalize_clean(repo_root);
        let mut seen = HashSet::new();
        plan.found
            .iter()
            .filter(|it| it.config.rules().is_none())
            .map(|it| &it.config.path)
            .chain(plan.others.iter().map(|cfg| &cfg.path))
            .filter_map(|path| {
                let rel = relative_slash_path(path, &root);
                seen.insert(rel.clone()).then_some(rel)
            })
            .collect()
    }

    fn plan(&self, ctx: &ResolveContext<'_>) -> Result<&Plan, String> {
        self.plan
            .get_or_init(|| self.make_plan(ctx).map_err(|error| error.to_string()))
            .as_ref()
            .map_err(Clone::clone)
    }

    fn scopes(&self, ctx: &ResolveContext<'_>) -> Result<&[Scope], String> {
        self.scopes
            .get_or_init(|| {
                let plan = self.plan(ctx)?;
                self.load(plan, ctx).map_err(|error| error.to_string())
            })
            .as_deref()
            .map_err(Clone::clone)
    }

    fn make_plan(&self, ctx: &ResolveContext<'_>) -> Result<Plan, ConfigError> {
        let places = Places::new(ctx.repo_root, &self.cwd);
        let listed = self
            .listing
            .files(&places.root, &places.start, &self.load)
            .map_err(ConfigError::Listing)?;
        let mut finder = Finder::new(&places, &self.load, listed);
        // The staged files of each directory with a config, by their index.
        let mut owners: HashMap<PathBuf, HashSet<usize>> = HashMap::new();
        for (index, file) in absolute_paths(ctx, &places.root).iter().enumerate() {
            let dir = file.parent().filter(|_| file.starts_with(&places.start));
            if let Some(dir) = dir.and_then(|dir| finder.closest_dir(dir)) {
                owners.entry(dir).or_default().insert(index);
            }
        }

        // The version of a program that will run can have other patterns than the one on disk.
        let hidden: HashSet<PathBuf> = ctx.hidden.iter().map(|it| places.root.join(it)).collect();
        let can_change = |path: &Path| {
            // What a link leads to can change as well, and so can every link on the way.
            hidden.contains(path) || !hidden.is_empty() && path.is_symlink()
        };
        let may_reach_outside = |config: &ConfigFile| match &config.content {
            Content::Rules(rules) => rules.reaches_outside(),
            Content::Program { stays_inside } => !stays_inside || can_change(&config.path),
            Content::Nothing | Content::Broken(_) => false,
        };
        let mut found: Vec<Found> = Vec::new();
        let mut others = Vec::new();
        for (dir, configs) in finder.all() {
            let own = owners.remove(&dir).unwrap_or_default();
            let mut usable: Vec<Arc<ConfigFile>> = Vec::new();
            let mut unreadable = Vec::new();
            for config in configs {
                match &config.content {
                    Content::Broken(error) if error.is_unreadable() => {
                        unreadable.push(error.clone());
                    }
                    // As in lint-staged, but one of our own configs replaces the ones of
                    // lint-staged in its directory.
                    Content::Broken(error) => {
                        if usable.iter().all(|config| config.is_lint_staged) {
                            return Err(error.clone());
                        }
                    }
                    Content::Nothing => {}
                    Content::Rules(_) | Content::Program { .. } => usable.push(config),
                }
            }
            if !own.is_empty() && usable.is_empty() {
                return Err(unreadable.swap_remove(0));
            }
            for error in &unreadable {
                warn_about_broken(&self.load.warnings, error);
            }
            // The ones that can be the first one that works, up to the last that matters.
            let certain = usable.iter().position(|config| config.rules().is_some());
            let mut choices = certain.map_or(usable.len(), |at| at + 1);
            if own.is_empty() {
                let matters = |config: &Arc<ConfigFile>| may_reach_outside(config);
                let last = usable[..choices].iter().rposition(matters);
                choices = last.map_or(0, |at| at + 1);
            }
            found.extend(usable.drain(..choices).map(|config| Found {
                config,
                own: own.clone(),
            }));
            others.extend(usable);
        }
        found.sort_by_cached_key(|found| {
            let config = &found.config;
            let depth = Reverse(config.dir().components().count());
            let dir = format!("{}/", js_path(config.dir()));
            (depth, locale_key(&dir), precedence(&config.path))
        });

        // Whether there are other configs decides where the only one runs, and whether there is any
        // at all. It makes no difference when enough of these work for sure.
        let mut is_certain = found.iter().filter(|found| found.config.rules().is_some());
        let depends = |found: &Found| self.can_run_at_start(&found.config, &places);
        let is_open = match (is_certain.next(), is_certain.next()) {
            (None, _) => {
                found.iter().all(|found| found.own.is_empty()) || found.iter().any(depends)
            }
            (Some(only), None) => depends(only),
            (Some(_), Some(_)) => false,
        };
        let has_other = !is_open || others.iter().any(|config| config.rules().is_some());
        if has_other {
            others.clear();
        }
        // lint-staged only fails when there is no config at all: in a monorepo, the staged files
        // can all be outside the packages that have one.
        if found.is_empty() && !has_other && others.is_empty() {
            return Err(ConfigError::NotFound);
        }
        Ok(Plan {
            found,
            has_other,
            others,
        })
    }

    /// Whether the commands of this config run where the run starts when it is the only one.
    /// lint-staged documents the directory of the config, but does that only with several.
    fn can_run_at_start(&self, config: &ConfigFile, places: &Places) -> bool {
        !self.explicit_cwd && config.is_lint_staged && config.dir() != places.start
    }

    fn load(&self, plan: &Plan, ctx: &ResolveContext<'_>) -> Result<Vec<Scope>, ConfigError> {
        let places = Places::new(ctx.repo_root, &self.cwd);
        // Group candidates by directory (preserving `plan.found`'s sorted directory and
        // precedence order) and evaluate dynamic configs round-by-round across unresolved
        // directories. This preserves single-batch loading across monorepo packages while ensuring
        // a shadowed lower-precedence dynamic JS/TS config in the same directory is never executed
        // once a higher-precedence config succeeds.
        let mut groups: Vec<Vec<&Found>> = Vec::new();
        for found in &plan.found {
            if let Some(last) = groups.last_mut()
                && last[0].config.dir() == found.config.dir()
            {
                last.push(found);
            } else {
                groups.push(vec![found]);
            }
        }

        let ts_hint = plan
            .found
            .iter()
            .map(|it| &it.config)
            .chain(plan.others.iter())
            .any(|config| {
                config.rules().is_none() && crate::js_config::is_ts_config_path(&config.path)
            });

        let mut resolved: Vec<Option<(&Found, Arc<LoadedConfig>)>> = vec![None; groups.len()];
        let mut next_idx = vec![0usize; groups.len()];
        let mut unreadable = Vec::new();

        loop {
            let mut batch: Vec<(usize, &Found)> = Vec::new();
            for (group_idx, candidates) in groups.iter().enumerate() {
                if resolved[group_idx].is_some() {
                    continue;
                }
                if let Some(&found) = candidates.get(next_idx[group_idx]) {
                    next_idx[group_idx] += 1;
                    if let Some(config) = found.config.rules() {
                        resolved[group_idx] = Some((found, Arc::clone(config)));
                    } else {
                        batch.push((group_idx, found));
                    }
                }
            }
            if batch.is_empty() {
                break;
            }
            let batch_paths: Vec<&Path> = batch
                .iter()
                .map(|(_, found)| found.config.path.as_path())
                .collect();
            let results = self
                .programs
                .load_with_ts_hint(&batch_paths, ts_hint, ctx)?;
            for ((group_idx, found), result) in batch.into_iter().zip(results) {
                match result {
                    Ok(config) => {
                        resolved[group_idx] = Some((found, Arc::new(config)));
                    }
                    Err(error) if error.is_unreadable() => {
                        unreadable.push((found, error));
                    }
                    Err(error) => return Err(error),
                }
            }
        }

        let mut shadowed_static = false;
        let mut shadowed_programs: Vec<Arc<ConfigFile>> = Vec::new();
        for (group_idx, candidates) in groups.iter().enumerate() {
            for found in &candidates[next_idx[group_idx]..] {
                if found.config.rules().is_some() {
                    shadowed_static = true;
                } else {
                    shadowed_programs.push(Arc::clone(&found.config));
                }
            }
        }

        let usable: Vec<(&Found, Arc<LoadedConfig>)> = resolved.into_iter().flatten().collect();
        for (found, error) in unreadable {
            let works = |(other, _): &(&Found, _)| other.config.dir() == found.config.dir();
            if !found.own.is_empty() && !usable.iter().any(works) {
                return Err(error);
            }
            warn_about_broken(&self.load.warnings, &error);
        }

        let is_open = match &usable[..] {
            [] => true,
            [(only, _)] => self.can_run_at_start(&only.config, &places),
            _ => false,
        };
        let is_alone = is_open
            && !plan.has_other
            && !shadowed_static
            && !self.any_works(&plan.others, ctx)?
            && !self.any_works(&shadowed_programs, ctx)?;
        if usable.is_empty() && is_alone {
            return Err(ConfigError::NotFound);
        }
        if !usable.iter().any(|(_, config)| config.needs_node()) {
            self.programs.end();
        }
        let first_outside = usable.iter().position(|(_, it)| it.reaches_outside());
        let closest: HashMap<usize, usize> = usable
            .iter()
            .enumerate()
            .flat_map(|(at, (found, _))| found.own.iter().map(move |&file| (file, at)))
            .collect();

        let files = absolute_paths(ctx, &places.root);
        let mut scopes = Vec::with_capacity(usable.len());
        for (at, (found, config)) in usable.into_iter().enumerate() {
            let dir = if is_alone {
                places.start.clone()
            } else if self.explicit_cwd {
                places.cwd.clone()
            } else {
                found.config.dir().to_path_buf()
            };
            let reaches_outside = config.reaches_outside();
            let files: Vec<ScopedFile> = files
                .iter()
                .zip(ctx.staged_files)
                .enumerate()
                .filter_map(|(index, (path, file))| {
                    let relative = relative_slash_path(path, &dir);
                    // In lint-staged, the first config with such a pattern gets all files that no
                    // config before it has. That shows when it does not run in its own directory.
                    let closest = closest.get(&index);
                    let is_taken =
                        first_outside == Some(at) && closest.is_none_or(|&closest| closest > at);
                    let is_outside = reaches_outside && relative.starts_with("../");
                    (closest == Some(&at) || is_taken || is_outside).then(|| ScopedFile {
                        repo_path: file.repo_path.clone(),
                        relative,
                        absolute: file.abs_path.clone(),
                    })
                })
                .collect();
            if files.is_empty() {
                continue;
            }
            let rel_dir = match relative_slash_path(found.config.dir(), &places.root).as_str() {
                "." => None,
                directory => Some(directory.to_owned()),
            };
            let label = match &rel_dir {
                None => String::new(),
                Some(directory) => format!("{directory}: "),
            };
            scopes.push(Scope {
                config,
                dir,
                rel_dir,
                label,
                files,
            });
        }
        if let [only] = &mut scopes[..] {
            only.label.clear();
        }
        Ok(scopes)
    }

    /// Whether one of these JavaScript files is a config.
    fn any_works(
        &self,
        programs: &[Arc<ConfigFile>],
        ctx: &ResolveContext<'_>,
    ) -> Result<bool, ConfigError> {
        let ts_hint = programs
            .iter()
            .any(|program| crate::js_config::is_ts_config_path(&program.path));
        for program in programs {
            match self
                .programs
                .load_with_ts_hint(&[&program.path], ts_hint, ctx)?
                .remove(0)
            {
                Ok(_) => return Ok(true),
                Err(error) if error.is_unreadable() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
}

fn warn_about_broken(warnings: &WarningSink, error: &ConfigError) {
    warnings.emit(format_args!(
        "⚠ Ignoring a config that does not work: {error}"
    ));
}

/// The directories of a run.
struct Places {
    root: PathBuf,
    cwd: PathBuf,
    /// The working directory in the repository. With `--repo-root`, `cwd` can be somewhere else.
    start: PathBuf,
}

impl Places {
    fn new(repo_root: &Path, cwd: &Path) -> Self {
        let root = canonicalize_clean(repo_root);
        let cwd = canonicalize_clean(cwd);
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

    /// A config that is a program can do anything, also when it exports no functions.
    fn is_pure_for(&self, ctx: &ResolveContext<'_>) -> bool {
        // An error is better reported before anything is hidden.
        self.plan(ctx).map_or(true, |plan| {
            plan.others.is_empty() && plan.found.iter().all(|it| it.config.rules().is_some())
        })
    }

    fn started(&self, repo_root: &Path, cancel: &CancelToken) {
        let Places { root, start, .. } = Places::new(repo_root, &self.cwd);
        let mut load = self.load.clone();
        load.cancel = cancel.clone();
        self.listing.start(root, start, load);
    }

    fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
        self.listing.stop_and_join();
        self.programs.finished(succeeded)
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let mut tasks = Vec::new();
        for scope in self.scopes(ctx).map_err(ResolveError::Custom)? {
            for warning in &scope.config.warnings {
                self.load.warnings.emit(warning);
            }
            let mut push = |mut task: ResolvedTask| {
                task.label.insert_str(0, &scope.label);
                tasks.push(task);
            };
            match &scope.config.rules {
                ConfigRules::Static(static_rules) => {
                    for rule in &static_rules.rules {
                        if !self.filter.matches(scope.rel_dir.as_deref(), &rule.label) {
                            continue;
                        }
                        let matched = scope.matching(&rule.files)?;
                        if matched.is_empty() || rule.steps.is_empty() {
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
                        if !self.filter.matches(scope.rel_dir.as_deref(), &rule.label) {
                            continue;
                        }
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
                        let dir = Some(scope.dir.as_path());
                        if let Some(task) = js.task(index, files, &arguments, dir, ctx)? {
                            push(task);
                        }
                    }
                }
            }
        }
        Ok(tasks)
    }
}

/// Sorts paths like `localeCompare` in JavaScript, which lint-staged uses: punctuation before
/// digits and letters, and the case of letters only decides between equal paths. Letters that are not
/// ASCII come last here.
fn locale_key(path: &str) -> (Vec<u32>, Vec<bool>) {
    const FIRST: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789";
    let place = |char: char| {
        let char = char.to_ascii_lowercase();
        let place = FIRST.find(char).and_then(|at| u32::try_from(at).ok());
        place.unwrap_or(0x100 + u32::from(char))
    };
    let is_upper = |char: char| char.is_ascii_uppercase();
    (
        path.chars().map(place).collect(),
        path.chars().map(is_upper).collect(),
    )
}

/// The place of a file in [`CANDIDATE_FILES`].
fn precedence(path: &Path) -> Option<usize> {
    let name = path.file_name()?;
    CANDIDATE_FILES
        .iter()
        .position(|candidate| name == *candidate)
}

/// Looks for configs, and remembers what it found.
struct Finder<'a> {
    places: &'a Places,
    options: &'a LoadOptions,
    /// The files with the name of a config in each directory, with the first name first.
    dirs: HashMap<PathBuf, Vec<Arc<ConfigFile>>>,
    /// For a directory, the closest one that has a config, also when it is above the repository.
    closest: HashMap<PathBuf, Option<PathBuf>>,
}

impl<'a> Finder<'a> {
    /// `listed` are the files in the working directory that Git does not ignore.
    fn new(places: &'a Places, options: &'a LoadOptions, listed: &[Arc<ConfigFile>]) -> Self {
        let mut dirs: HashMap<PathBuf, Vec<Arc<ConfigFile>>> = HashMap::new();
        for file in listed
            .iter()
            .filter(|it| it.path.starts_with(&places.start))
        {
            let configs = dirs.entry(file.dir().to_path_buf()).or_default();
            configs.push(Arc::clone(file));
        }
        for configs in dirs.values_mut() {
            configs.sort_by_key(|file| precedence(&file.path));
        }
        let mut finder = Self {
            places,
            options,
            dirs,
            closest: HashMap::new(),
        };
        // Like lint-staged, also use a config here that Git ignores.
        finder.read_dir(&places.start);
        finder
    }

    /// Reads the files in a directory that are not known yet.
    fn read_dir(&mut self, dir: &Path) {
        let known = self.dirs.remove(dir).unwrap_or_default();
        let files = CANDIDATE_FILES.iter().filter_map(|name| {
            let path = dir.join(name);
            if let Some(file) = known.iter().find(|file| file.path == path) {
                return Some(Arc::clone(file));
            }
            let is_allowed =
                dir.starts_with(&self.places.root) || is_trusted(&path, &self.places.root);
            (path.is_file() && is_allowed).then(|| Arc::new(ConfigFile::read(path, self.options)))
        });
        let files = files.collect();
        self.dirs.insert(dir.to_path_buf(), files);
    }

    fn has_config(&mut self, dir: &Path) -> bool {
        if !dir.starts_with(&self.places.start) && !self.dirs.contains_key(dir) {
            self.read_dir(dir);
        }
        let files = self.dirs.get(dir).into_iter().flatten();
        files
            .into_iter()
            .any(|file| !matches!(file.content, Content::Nothing))
    }

    /// `dir`, or the first directory above that has a config.
    fn closest_dir(&mut self, dir: &Path) -> Option<PathBuf> {
        let mut visited = Vec::new();
        let mut found = None;
        for dir in dir.ancestors() {
            if let Some(known) = self.closest.get(dir) {
                found.clone_from(known);
                break;
            }
            visited.push(dir.to_path_buf());
            if self.has_config(dir) {
                found = Some(dir.to_path_buf());
                break;
            }
            if dir == self.places.root {
                found = self.above_repo();
                break;
            }
        }
        for dir in visited {
            self.closest.insert(dir, found.clone());
        }
        found
    }

    /// A submodule, or a worktree inside its repository, can use the config of that repository.
    /// Like lint-staged, only look there when no directory from the working directory up to the
    /// root has a file that could be a config.
    fn above_repo(&mut self) -> Option<PathBuf> {
        let candidate = |dir: &Path| {
            CANDIDATE_FILES
                .iter()
                .map(|name| dir.join(name))
                .find(|file| file.is_file())
        };
        let Places { root, start, .. } = self.places;
        let file = start.ancestors().find_map(candidate)?;
        let dir = file.parent()?;
        if dir.starts_with(root) {
            return None;
        }
        if self.has_config(dir) {
            return Some(dir.to_path_buf());
        }
        if !is_trusted(&file, root) {
            self.options.warnings.emit(format_args!(
                "⚠ Ignoring {}, because it belongs to another user.",
                file.display()
            ));
        }
        None
    }

    /// Every config that can count: the ones in the working directory, and in the first directory
    /// from there upwards that has one.
    fn all(mut self) -> Vec<(PathBuf, Vec<Arc<ConfigFile>>)> {
        let start = &self.places.start;
        let nearest = self.closest_dir(start);
        let mut dirs: Vec<_> = self
            .dirs
            .into_iter()
            .filter(|(dir, _)| dir.starts_with(start) || Some(dir) == nearest.as_ref())
            .collect();
        dirs.sort_by(|(a, _), (b, _)| a.cmp(b));
        dirs
    }
}

/// Whether a config outside the repository may run commands. In a directory that everyone can
/// write to, such as `/tmp`, it could be from anyone. Git asks the same about a repository.
#[cfg(unix)]
fn is_trusted(file: &Path, repo_root: &Path) -> bool {
    use std::fs;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_have_the_order_of_lint_staged() {
        // `paths.sort((a, b) => a.localeCompare(b))` in Node.js.
        let sorted = [
            "a b/x",
            "a_b/x",
            "a-b/x",
            "a.b/x",
            "a(b)/x",
            "a[b]/x",
            "a@b/x",
            "a/x",
            "A/x",
            "a/Y",
            "a#b/x",
            "a+b/x",
            "a~b/x",
            "a$b/x",
            "a1/x",
            "a10/x",
            "a9/x",
            "aa/x",
            "Aa/x",
            "apps_admin/x",
            "apps/x",
            "b/x",
            "Z/x",
        ];
        let mut paths = sorted;
        paths.reverse();
        paths.sort_by_key(|path| locale_key(path));
        assert_eq!(paths, sorted);
    }
}
