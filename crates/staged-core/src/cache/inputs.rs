//! Remembers passes of checks that declare what they read (`inputs`).
//!
//! The digest covers the content of the declared files and of the files that the task matched,
//! instead of the state of the whole repository, so a change elsewhere does not run the task
//! again. It is taken right before the task starts, when the fixers that it waits for are done,
//! and once more after it. A pass is recorded only when both are equal.
//!
//! Only tasks that read are remembered. A task that writes can change files that nobody declared,
//! which a skip would leave out.
//!
//! What the user leaves out of `inputs` goes unnoticed. The parts that are easy to forget are in
//! the digest anyway: the command, the program file, the environment variables in
//! [`super::ENV_KEYS`], and the last installation in `node_modules`.
//!
//! When it is not certain which files a pattern selects, there is no digest and the task runs.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use super::{
    ContentDigest, Digest, RepoListing, Store, add_commands, in_chunks, parse_listed_file,
};
use crate::CancelToken;
use crate::git::Git;
use crate::inputs::{InputPattern, Inputs, Kind, below, repo_path};
use crate::resolver::{ResolvedTask, TaskAction};

/// Shared repository listing and per-file streaming content hashes for one quiescent phase
/// (before any task runs, or after all writers finish).
pub(crate) struct InputsSnapshot {
    listing: RepoListing,
    /// Only populate the shared content hash map when multiple `inputs` tasks can reuse it.
    cache_contents: bool,
    contents: RwLock<HashMap<PathBuf, Option<ContentDigest>>>,
}

impl InputsSnapshot {
    pub(crate) fn from_listing(listing: RepoListing, cache_contents: bool) -> Self {
        Self {
            listing,
            cache_contents,
            contents: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn listed_bytes(&self) -> &[u8] {
        &self.listing.listed
    }

    /// Hash a chunk of file paths, acquiring the shared map at most once for reads and once for
    /// writes across the entire chunk (and bypassing the map altogether when `cache_contents` is
    /// false).
    fn contents_of_chunk(
        &self,
        paths: &[PathBuf],
        cancel: Option<&CancelToken>,
    ) -> Digested<Vec<Option<ContentDigest>>> {
        if !self.cache_contents {
            let mut results = Vec::with_capacity(paths.len());
            for path in paths {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err(NoDigest::Cancelled);
                }
                results.push(ContentDigest::read(path));
            }
            return Ok(results);
        }

        let mut results: Vec<Option<Option<ContentDigest>>> = vec![None; paths.len()];
        let mut missing = Vec::new();
        {
            let map = self.contents.read().unwrap_or_else(PoisonError::into_inner);
            for (idx, path) in paths.iter().enumerate() {
                if let Some(cached) = map.get(path) {
                    results[idx] = Some(cached.clone());
                } else {
                    missing.push(idx);
                }
            }
        }
        if !missing.is_empty() {
            let mut computed = Vec::with_capacity(missing.len());
            for &idx in &missing {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err(NoDigest::Cancelled);
                }
                let digest = ContentDigest::read(&paths[idx]);
                results[idx] = Some(digest.clone());
                computed.push((idx, digest));
            }
            let mut map = self
                .contents
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            for (idx, digest) in computed {
                map.entry(paths[idx].clone()).or_insert(digest);
            }
        }
        Ok(results.into_iter().map(Option::unwrap).collect())
    }
}

struct SharedSlot {
    epoch: u64,
    active_writers: usize,
    snapshot: Option<Arc<InputsSnapshot>>,
}

pub(crate) struct InputsCache<'a> {
    pub git: &'a Git,
    pub repo_root: &'a Path,
    pub default_cwd: &'a Path,
    pub relative: bool,
    pub max_arg_length: usize,
    pub task_env: &'a [(OsString, Option<OsString>)],
    /// Whether a change to a tracked file fails the run, and whether a staged one does. A pass counts
    /// only in runs with the same settings: a less strict run accepts a check that changes files.
    pub fails_on: [bool; 2],
    pub store: &'a Store,
    pub cancel: Option<&'a CancelToken>,
    share_contents: bool,
    pub results: Mutex<Results>,
    shared: RwLock<SharedSlot>,
    /// Serializes concurrent `RepoListing::capture` calls on a cold shared slot so a parallel
    /// wave of `Reads` tasks spawns one listing instead of N. Never acquired by `invalidate()`.
    capture_lock: Mutex<()>,
}

/// Digests of the tasks that ran.
#[derive(Default)]
pub(crate) struct Results {
    pub passed: Vec<String>,
    pub failed: Vec<String>,
}

/// Why a task has no digest.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoDigest {
    /// It declares no inputs, can write, or runs host code.
    NotRemembered,
    /// At least one input or matched file is currently obscured by unstaged or untracked edits
    /// that will be hidden before tasks run, so the cache can only be checked after hiding.
    BlockedByHidden,
    /// The user expects the task to be skipped, and should know why it never is.
    Because(String),
    /// The run or dry-run plan was cancelled mid-scan.
    Cancelled,
}

type Digested<T> = Result<T, NoDigest>;

fn because<T>(reason: impl Into<String>) -> Digested<T> {
    Err(NoDigest::Because(reason.into()))
}

impl<'a> InputsCache<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        git: &'a Git,
        repo_root: &'a Path,
        default_cwd: &'a Path,
        relative: bool,
        max_arg_length: usize,
        task_env: &'a [(OsString, Option<OsString>)],
        fails_on: [bool; 2],
        store: &'a Store,
        initial: Option<Arc<InputsSnapshot>>,
        share_contents: bool,
        cancel: Option<&'a CancelToken>,
    ) -> Self {
        Self {
            git,
            repo_root,
            default_cwd,
            relative,
            max_arg_length,
            task_env,
            fails_on,
            store,
            cancel,
            share_contents,
            results: Mutex::default(),
            shared: RwLock::new(SharedSlot {
                epoch: 0,
                active_writers: 0,
                snapshot: initial,
            }),
            capture_lock: Mutex::new(()),
        }
    }

    pub(crate) fn passed_before(&self, key: &str) -> bool {
        self.store.contains(key)
    }

    /// Record that a writer task has started and discard any cached snapshot. While any writer is
    /// active, [`Self::key_shared`] falls back to an unshared fresh listing and never publishes to
    /// the shared slot.
    pub(crate) fn begin_writer(&self) {
        let mut slot = self.shared.write().unwrap_or_else(PoisonError::into_inner);
        slot.active_writers += 1;
        slot.epoch = slot.epoch.wrapping_add(1);
        slot.snapshot = None;
    }

    /// Record that a writer task has finished and discard any cached snapshot so subsequent
    /// readers observe the post-write filesystem state.
    pub(crate) fn end_writer(&self) {
        let mut slot = self.shared.write().unwrap_or_else(PoisonError::into_inner);
        slot.active_writers = slot.active_writers.saturating_sub(1);
        slot.epoch = slot.epoch.wrapping_add(1);
        slot.snapshot = None;
    }

    /// Discard the cached snapshot whenever a task starts or finishes so later checks see fresh
    /// filesystem and index state. Advancing `epoch` ensures an in-flight capture started before
    /// the invalidation cannot republish a stale snapshot.
    pub(crate) fn invalidate(&self) {
        let mut slot = self.shared.write().unwrap_or_else(PoisonError::into_inner);
        slot.epoch = slot.epoch.wrapping_add(1);
        slot.snapshot = None;
    }

    /// Note how a task ended that had this digest when it started.
    pub(crate) fn finished(&self, task: &ResolvedTask, key: String, success: bool) {
        // Always invalidate any pre-task snapshot and re-read fresh from disk so a check that
        // secretly mutated one of its own inputs (or a concurrent save) is never remembered.
        self.invalidate();
        let unchanged = success && self.key_fresh(task, &HashSet::new()).as_ref() == Ok(&key);
        let mut results = self.results.lock().unwrap_or_else(PoisonError::into_inner);
        if !success {
            results.failed.push(key);
        } else if unchanged {
            results.passed.push(key);
        }
    }

    /// Digest using a shared quiescent snapshot (`git ls-files` + per-file hash cache) when no
    /// writer is currently active; automatically falls back to an unshared fresh read while any
    /// writer is in flight.
    pub(crate) fn key_shared(
        &self,
        task: &ResolvedTask,
        hidden: &HashSet<&str>,
    ) -> Digested<String> {
        let Some(inputs) = task.skippable_by() else {
            return Err(NoDigest::NotRemembered);
        };
        if self.cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(NoDigest::Cancelled);
        }
        let snapshot = self.shared_snapshot()?;
        self.key_with_snapshot(task, inputs, hidden, snapshot.as_deref())
    }

    /// Digest reading directly from Git and disk without sharing or populating the snapshot cache.
    pub(crate) fn key_fresh(
        &self,
        task: &ResolvedTask,
        hidden: &HashSet<&str>,
    ) -> Digested<String> {
        let Some(inputs) = task.skippable_by() else {
            return Err(NoDigest::NotRemembered);
        };
        self.key_with_snapshot(task, inputs, hidden, None)
    }

    fn shared_snapshot(&self) -> Digested<Option<Arc<InputsSnapshot>>> {
        {
            let slot = self.shared.read().unwrap_or_else(PoisonError::into_inner);
            if slot.active_writers > 0 {
                return Ok(None);
            }
            if let Some(existing) = &slot.snapshot {
                return Ok(Some(Arc::clone(existing)));
            }
        }
        // Single-flight capture: one worker lists the repository while peer readers wait for the
        // populated snapshot instead of each spawning duplicate `git ls-files` processes.
        // `begin_writer()` / `end_writer()` / `invalidate()` only touch `self.shared`, so starting
        // a writer never blocks on this lock.
        let _capture = self
            .capture_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let captured_epoch = {
            let slot = self.shared.read().unwrap_or_else(PoisonError::into_inner);
            if slot.active_writers > 0 {
                return Ok(None);
            }
            if let Some(existing) = &slot.snapshot {
                return Ok(Some(Arc::clone(existing)));
            }
            slot.epoch
        };
        if self.cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(NoDigest::Cancelled);
        }
        let Some(listing) = RepoListing::capture(self.git, self.cancel) else {
            if self.cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(NoDigest::Cancelled);
            }
            return because("Git could not list the files");
        };
        let fresh = Arc::new(InputsSnapshot::from_listing(listing, self.share_contents));
        let mut slot = self.shared.write().unwrap_or_else(PoisonError::into_inner);
        if slot.active_writers == 0 && slot.epoch == captured_epoch {
            Ok(Some(Arc::clone(slot.snapshot.get_or_insert(fresh))))
        } else {
            // Invalidated or a writer started while capturing: return this listing to the caller
            // without publishing it to peer readers.
            Ok(Some(fresh))
        }
    }

    /// Digest of what decides the result of `task` now. The files in `hidden` look different on
    /// disk than the task will see them, so nothing can be said about a task that may depend on
    /// one.
    fn key_with_snapshot(
        &self,
        task: &ResolvedTask,
        inputs: &Inputs,
        hidden: &HashSet<&str>,
        snapshot: Option<&InputsSnapshot>,
    ) -> Digested<String> {
        if task
            .steps
            .iter()
            .flatten()
            .any(|action| matches!(action, TaskAction::Callback { .. }))
        {
            return because("task callbacks cannot be cached");
        }
        let mut digest = Digest::new();
        digest.field(env!("CARGO_PKG_VERSION"));
        digest.environment(self.task_env);
        digest.field(self.fails_on.map(u8::from));
        if inputs.dir.starts_with(&inputs.repo_root) {
            for dir in inputs.dir.ancestors() {
                digest.installation(dir);
                if dir == inputs.repo_root {
                    break;
                }
            }
        } else {
            digest.installation(&inputs.dir);
            digest.installation(&inputs.repo_root);
        }
        // Only a command that gets the file names can tell which files were staged.
        let gets_files = task.steps.iter().flatten().any(|action| match action {
            TaskAction::Command(command) => command.append_files,
            TaskAction::Callback { .. } => true,
        });
        let arguments: &[String] = if gets_files { &task.files } else { &[] };
        add_commands(
            &mut digest,
            &task.steps,
            arguments,
            self.repo_root,
            self.default_cwd,
            self.relative,
            self.max_arg_length,
            self.task_env,
        )
        .ok_or(NoDigest::NotRemembered)?;

        let mut files = self.input_files(inputs, hidden, snapshot)?;
        files.extend(task.files.iter().cloned());
        if !hidden.is_empty() {
            let is_hidden = |file: &String| hidden.contains(file.as_str());
            // A link can lead to a hidden file, also when its target is missing now.
            let is_link = |file: &String| self.repo_root.join(file).is_symlink();
            if task.files.iter().any(is_hidden) || files.iter().any(is_link) {
                return Err(NoDigest::BlockedByHidden);
            }
        }
        let files: Vec<String> = files.into_iter().collect();
        let parts = in_chunks(&files, 64, |chunk| {
            let mut part = Digest::new();
            let full_paths: Vec<PathBuf> =
                chunk.iter().map(|file| self.repo_root.join(file)).collect();
            let contents = if let Some(snap) = snapshot {
                snap.contents_of_chunk(&full_paths, self.cancel)?
            } else {
                let mut out = Vec::with_capacity(full_paths.len());
                for full_path in &full_paths {
                    if self.cancel.is_some_and(CancelToken::is_cancelled) {
                        return Err(NoDigest::Cancelled);
                    }
                    out.push(ContentDigest::read(full_path));
                }
                out
            };
            for (file, content) in chunk.iter().zip(contents) {
                part.field(file);
                let Some(content) = content else {
                    return because(format!("`{file}` cannot be read as a file"));
                };
                part.content_digest(&content);
            }
            Ok(part.finish())
        });
        for part in parts {
            digest.field(part?);
        }
        Ok(format!("{}{}", super::INPUTS_KEY_PREFIX, digest.finish()))
    }

    /// Files that the patterns select.
    fn input_files(
        &self,
        inputs: &Inputs,
        hidden: &HashSet<&str>,
        snapshot: Option<&InputsSnapshot>,
    ) -> Digested<BTreeSet<String>> {
        if let Some(reason) = &inputs.ambiguous_dir {
            return because(reason.clone());
        }
        let mut selection = Selection {
            repo_root: self.repo_root,
            inputs,
            hidden,
            cancel: self.cancel,
            files: BTreeSet::new(),
            matched: vec![false; inputs.include.len()],
            links: Vec::new(),
            searched: 0,
        };
        for (index, pattern) in inputs.include.iter().enumerate() {
            if selection.is_cancelled() {
                return Err(NoDigest::Cancelled);
            }
            let text = &pattern.text;
            match &pattern.kind {
                // Any directory on the way can be a link that leads back to a hidden file.
                Kind::Outside(_) if !hidden.is_empty() => return Err(NoDigest::BlockedByHidden),
                Kind::Outside(file) if !file.is_absolute() => {
                    return because(format!("`{text}` cannot be resolved to an absolute path"));
                }
                Kind::Outside(file) if file.is_dir() => {
                    return because(format!("`{text}` is a directory outside the repository"));
                }
                Kind::Outside(file) => {
                    if let (true, Some(name)) = (file.is_file(), file.to_str()) {
                        selection.files.insert(name.to_owned());
                        selection.matched[index] = true;
                    }
                }
                Kind::Inside(glob) if self.is_behind_symlink(&glob.base) => {
                    return because(format!("`{text}` goes through a symbolic link"));
                }
                Kind::Inside(_) => {}
            }
        }

        let owned_listing;
        let listing = if let Some(snap) = snapshot {
            &snap.listing
        } else {
            let Some(captured) = RepoListing::capture(self.git, self.cancel) else {
                if self.cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err(NoDigest::Cancelled);
                }
                return because("Git could not list the files");
            };
            owned_listing = captured;
            &owned_listing
        };
        let entries: Vec<&[u8]> = listing.listed.split(|&byte| byte == 0).collect();
        for part in in_chunks(&entries, 1024, |chunk| {
            let mut part = selection.empty();
            for entry in chunk {
                if part.is_cancelled() {
                    return Err(NoDigest::Cancelled);
                }
                part.add_listed(entry)?;
            }
            Ok(part)
        }) {
            selection.merge(part?);
        }
        for entry in listing.ignored.split(|&byte| byte == 0) {
            if selection.is_cancelled() {
                return Err(NoDigest::Cancelled);
            }
            selection.add_ignored(entry)?;
        }
        selection.check_links(&entries)?;
        if selection.is_cancelled() {
            return Err(NoDigest::Cancelled);
        }
        selection.finish()
    }

    fn is_behind_symlink(&self, base: &str) -> bool {
        let mut path = self.repo_root.to_path_buf();
        base.split('/').filter(|name| !name.is_empty()).any(|name| {
            path.push(name);
            path.is_symlink()
        })
    }
}

/// The files that patterns select, and which patterns selected one.
struct Selection<'a> {
    repo_root: &'a Path,
    inputs: &'a Inputs,
    hidden: &'a HashSet<&'a str>,
    cancel: Option<&'a CancelToken>,
    files: BTreeSet<String>,
    matched: Vec<bool>,
    /// Links to directories that an entry without a slash does not look into.
    links: Vec<String>,
    /// Files found in directories that Git ignores.
    searched: usize,
}

/// A pattern that reaches a large build directory would make every run slow.
const MAX_SEARCHED: usize = 20_000;

impl Selection<'_> {
    fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(CancelToken::is_cancelled)
    }

    /// The selected files. Every pattern has to select one: otherwise a typo would mean "never
    /// changes".
    fn finish(self) -> Digested<BTreeSet<String>> {
        match self.matched.iter().position(|matched| !matched) {
            Some(index) => {
                let text = &self.inputs.include[index].text;
                let or_excluded = if self.inputs.exclude.is_empty() {
                    ""
                } else {
                    " that the exceptions leave"
                };
                because(format!("`{text}` matches no file{or_excluded}"))
            }
            None => Ok(self.files),
        }
    }

    fn empty(&self) -> Self {
        Self {
            files: BTreeSet::new(),
            matched: vec![false; self.matched.len()],
            links: Vec::new(),
            ..*self
        }
    }

    fn merge(&mut self, other: Self) {
        self.files.extend(other.files);
        self.links.extend(other.links);
        for (matched, other) in self.matched.iter_mut().zip(other.matched) {
            *matched |= other;
        }
    }

    /// Add one entry of [`super::LIST_FILES`].
    fn add_listed(&mut self, entry: &[u8]) -> Digested<()> {
        let Some(file) = parse_listed_file(entry) else {
            return Ok(());
        };
        let name = self.name(file.path)?;
        let name = name.trim_end_matches('/');
        if self.hidden.contains(name) {
            // It can be missing on disk, or be a link that the task does not see.
            let matters =
                file.is_symlink
                    || self.repo_root.join(name).is_symlink()
                    || self.inputs.include.iter().any(|pattern| {
                        pattern.kind.covers(name) || pattern.kind.reaches_into(name)
                    });
            return if matters && !self.inputs.excludes(name) {
                Err(NoDigest::BlockedByHidden)
            } else {
                Ok(())
            };
        }
        if file.is_repository {
            // Git does not list the files inside.
            return if self.any_reaches_into(name) {
                because(format!("`{name}` is another Git repository"))
            } else {
                Ok(())
            };
        }
        // A file can have been replaced with a link, whatever the index says. One that counts is read
        // later, and then a directory is noticed. Check pure pattern predicates before touching the
        // filesystem so unrelated entries never pay an `lstat`.
        let covered = self.inputs.covers(name);
        if covered {
            if (!file.is_symlink && file.is_tracked) || !self.is_link_to_directory(name) {
                self.add_covered(name);
            } else if !self.inputs.excludes_directory(name) {
                if self.any_reaches_into(name) {
                    return because(format!("`{name}` is a symbolic link to a directory"));
                }
                self.add_covered(name);
                if self.is_searched_by_name(name) {
                    self.links.push(name.to_owned());
                }
            }
        } else {
            let reaches = self.any_reaches_into(name);
            let searched =
                !reaches && self.is_searched_by_name(name) && !self.inputs.excludes_directory(name);
            if (reaches || searched) && self.is_link_to_directory(name) {
                if reaches {
                    return because(format!("`{name}` is a symbolic link to a directory"));
                }
                self.links.push(name.to_owned());
            }
        }
        Ok(())
    }

    /// Add an ignored file, or the files in an ignored directory that a pattern reaches.
    fn add_ignored(&mut self, entry: &[u8]) -> Digested<()> {
        if entry.is_empty() {
            return Ok(());
        }
        let name = self.name(entry)?.into_owned();
        let Some(dir) = name.strip_suffix('/') else {
            if self.inputs.covers(&name) {
                if !self.passes_over_link(&name)? {
                    self.add_covered(&name);
                }
            } else if self.any_reaches_into(&name) {
                let _ = self.passes_over_link(&name)?;
            }
            return Ok(());
        };
        let inputs = self.inputs;
        for (index, pattern) in inputs.include.iter().enumerate() {
            if pattern.kind.searches_ignored(dir) && !inputs.excludes_directory(dir) {
                self.walk(dir, index, pattern)?;
            }
        }
        Ok(())
    }

    /// Add the files in an ignored directory that one pattern selects.
    fn walk(&mut self, dir: &str, index: usize, pattern: &InputPattern) -> Digested<()> {
        let Ok(entries) = fs::read_dir(self.repo_root.join(dir)) else {
            return because(format!("`{dir}` cannot be read"));
        };
        for entry in entries.flatten() {
            if self.is_cancelled() {
                return Err(NoDigest::Cancelled);
            }
            self.searched += 1;
            if self.searched > MAX_SEARCHED {
                let text = &pattern.text;
                return because(format!(
                    "`{text}` reaches too many ignored files, for example in `{dir}`"
                ));
            }
            let Ok(name) = entry.file_name().into_string() else {
                return because(format!("a file name in `{dir}` is not valid UTF-8"));
            };
            let path = format!("{dir}/{name}");
            let file_type = entry.file_type().ok();
            if file_type.is_some_and(|kind| kind.is_dir()) {
                if name != ".git"
                    && pattern.kind.searches_ignored(&path)
                    && !self.inputs.excludes_directory(&path)
                {
                    self.walk(&path, index, pattern)?;
                }
                continue;
            }
            let is_symlink = file_type.is_none_or(|kind| kind.is_symlink());
            if (!is_symlink || !self.passes_over_link(&path)?)
                && pattern.kind.covers(&path)
                && !self.inputs.excludes(&path)
            {
                self.files.insert(path);
                self.matched[index] = true;
            }
        }
        Ok(())
    }

    fn add_covered(&mut self, name: &str) {
        if self.matched.len() == 1 {
            self.matched[0] = true;
        } else {
            for (matched, pattern) in self.matched.iter_mut().zip(&self.inputs.include) {
                *matched |= pattern.kind.covers(name);
            }
        }
        self.files.insert(name.to_owned());
    }

    /// Git and `walk` stop at a link to a directory, but a tool may follow it. That only matters
    /// when a pattern selects something behind the link. Returns whether the exceptions leave
    /// nothing there.
    fn passes_over_link(&self, name: &str) -> Digested<bool> {
        if !self.is_link_to_directory(name) {
            return Ok(false);
        }
        if self.inputs.excludes_directory(name) {
            return Ok(true);
        }
        if self.any_reaches_into(name) {
            return because(format!("`{name}` is a symbolic link to a directory"));
        }
        Ok(false)
    }

    fn is_link_to_directory(&self, name: &str) -> bool {
        let path = self.repo_root.join(name);
        path.is_symlink() && path.is_dir()
    }

    fn is_searched_by_name(&self, name: &str) -> bool {
        let mut patterns = self.inputs.include.iter();
        patterns.any(|pattern| pattern.kind.is_name_searched_in(name))
    }

    /// An entry without a slash selects names in every directory, also behind a link. Such a file
    /// counts when the link leads to another directory below the config whose files Git lists, and
    /// no exception takes one of them away there.
    fn check_links(&self, listed: &[&[u8]]) -> Digested<()> {
        if self.links.is_empty() {
            return Ok(());
        }
        let target_of = |link: &String| -> Option<String> {
            let root = fs::canonicalize(self.repo_root).ok()?;
            let config = fs::canonicalize(&self.inputs.dir).ok()?;
            let target = fs::canonicalize(self.repo_root.join(link)).ok()?;
            target.strip_prefix(config).ok()?;
            repo_path(&target, &root)
        };
        for link in &self.links {
            if self.is_cancelled() {
                return Err(NoDigest::Cancelled);
            }
            let counts = target_of(link).is_some_and(|target| {
                let mut files = listed
                    .iter()
                    .filter_map(|entry| parse_listed_file(entry))
                    .filter(|file| !file.is_repository)
                    .map(|file| String::from_utf8_lossy(file.path))
                    .filter(|file| below(file, &target, false).is_some())
                    .peekable();
                files.peek().is_some() && files.all(|file| !self.inputs.excludes(&file))
            });
            if !counts {
                return because(format!(
                    "`{link}` is a symbolic link to a directory whose files do not count themselves"
                ));
            }
        }
        Ok(())
    }

    fn any_reaches_into(&self, dir: &str) -> bool {
        let mut patterns = self.inputs.include.iter();
        patterns.any(|pattern| pattern.kind.reaches_into(dir))
            && !self.inputs.excludes_directory(dir)
    }

    fn name<'n>(&self, raw: &'n [u8]) -> Digested<std::borrow::Cow<'n, str>> {
        let name = String::from_utf8_lossy(raw);
        if name.contains(char::REPLACEMENT_CHARACTER) && self.inputs.covers(&name) {
            return because(format!("the file name `{name}` is not valid UTF-8"));
        }
        Ok(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_snapshot_is_disabled_while_any_writer_is_active() {
        let dir =
            std::env::temp_dir().join(format!("staged-inputs-writer-slot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let git = Git::new(&dir);
        git.run(&["init", "-b", "main"]).unwrap();
        git.run(&["config", "user.name", "Test"]).unwrap();
        git.run(&["config", "user.email", "t@e.com"]).unwrap();
        fs::write(dir.join("a.ts"), "v1\n").unwrap();
        git.run(&["add", "a.ts"]).unwrap();
        let store = Store::open(&dir.join(".git"));
        let cache = InputsCache::new(
            &git,
            &dir,
            &dir,
            false,
            128 * 1024,
            &[],
            [false, false],
            &store,
            None,
            true,
            None,
        );

        // Quiescent capture populates the shared slot.
        let s1 = cache.shared_snapshot().unwrap().expect("shared snapshot");
        let s2 = cache.shared_snapshot().unwrap().expect("reused snapshot");
        assert!(Arc::ptr_eq(&s1, &s2));

        // While a writer is active, `shared_snapshot` returns `None` and leaves the slot empty.
        cache.begin_writer();
        assert!(cache.shared_snapshot().unwrap().is_none());
        assert!(
            cache
                .shared
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .snapshot
                .is_none()
        );

        // Once the writer ends, sharing resumes with a fresh snapshot.
        cache.end_writer();
        let s3 = cache.shared_snapshot().unwrap().expect("fresh snapshot");
        assert!(!Arc::ptr_eq(&s1, &s3));

        let _ = fs::remove_dir_all(&dir);
    }
}
