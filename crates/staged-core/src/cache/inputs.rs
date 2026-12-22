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

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use super::{Digest, Store, add_commands, in_chunks, parse_listed_file};
use crate::git::Git;
use crate::inputs::{InputPattern, Inputs, Kind, repo_path};
use crate::resolver::{ResolvedTask, TaskAction};

pub(crate) struct InputsCache<'a> {
    pub git: &'a Git,
    pub repo_root: &'a Path,
    pub default_cwd: &'a Path,
    pub relative: bool,
    pub max_arg_length: usize,
    pub task_env: &'a [(OsString, OsString)],
    pub store: &'a Store,
    pub results: Mutex<Results>,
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
    /// The user expects the task to be skipped, and should know why it never is.
    Because(String),
}

type Digested<T> = Result<T, NoDigest>;

fn because<T>(reason: impl Into<String>) -> Digested<T> {
    Err(NoDigest::Because(reason.into()))
}

impl InputsCache<'_> {
    pub(crate) fn passed_before(&self, key: &str) -> bool {
        self.store.contains(key)
    }

    /// Note how a task ended that had this digest when it started.
    pub(crate) fn finished(&self, task: &ResolvedTask, key: String, success: bool) {
        // Somebody can have saved a file meanwhile.
        let unchanged = success && self.key(task, &HashSet::new()).as_ref() == Ok(&key);
        let mut results = self.results.lock().unwrap_or_else(PoisonError::into_inner);
        if !success {
            results.failed.push(key);
        } else if unchanged {
            results.passed.push(key);
        }
    }

    /// Digest of what decides the result of `task` now. The files in `hidden` have other content
    /// on disk than the task will see, so nothing can be said about a task that depends on them.
    pub(crate) fn key(&self, task: &ResolvedTask, hidden: &HashSet<&str>) -> Digested<String> {
        let Some(inputs) = task.skippable_by() else {
            return Err(NoDigest::NotRemembered);
        };
        let mut digest = Digest::new();
        digest.field(env!("CARGO_PKG_VERSION"));
        digest.environment(self.task_env);
        for dir in inputs.dir.ancestors() {
            digest.installation(dir);
            if dir == self.repo_root {
                break;
            }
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
        )
        .ok_or(NoDigest::NotRemembered)?;

        let mut files = self.input_files(inputs)?;
        files.extend(task.files.iter().cloned());
        if !hidden.is_empty() && files.iter().any(|file| self.is_hidden(file, hidden)) {
            return Err(NoDigest::NotRemembered);
        }
        let files: Vec<String> = files.into_iter().collect();
        let parts = in_chunks(&files, 64, |chunk| {
            let mut part = Digest::new();
            for file in chunk {
                part.field(file);
                if part.content(&self.repo_root.join(file)).is_none() {
                    return because(format!("`{file}` cannot be read as a file"));
                }
            }
            Ok(part.finish())
        });
        for part in parts {
            digest.field(part?);
        }
        Ok(format!("{}{}", super::INPUTS_KEY_PREFIX, digest.finish()))
    }

    /// Files that the patterns select.
    fn input_files(&self, inputs: &Inputs) -> Digested<BTreeSet<String>> {
        let mut selection = Selection {
            repo_root: self.repo_root,
            inputs,
            files: BTreeSet::new(),
            matched: vec![false; inputs.include.len()],
            searched: 0,
        };
        // Directories to look for ignored files in. An empty name is the whole repository.
        let mut bases: Vec<&str> = Vec::new();
        for (index, pattern) in inputs.include.iter().enumerate() {
            match &pattern.kind {
                Kind::Outside(file) => {
                    if let (true, Some(name)) = (file.is_file(), file.to_str()) {
                        selection.files.insert(name.to_owned());
                        selection.matched[index] = true;
                    }
                }
                Kind::Inside(glob) if self.is_behind_symlink(&glob.base) => {
                    let text = &pattern.text;
                    return because(format!("`{text}` goes through a symbolic link"));
                }
                Kind::Inside(glob) => bases.push(&glob.base),
            }
        }

        let unlisted = || NoDigest::Because("Git could not list the files".to_owned());
        let listed = self.git.run(super::LIST_FILES).map_err(|_| unlisted())?;
        let entries: Vec<&[u8]> = listed.split(|&byte| byte == 0).collect();
        for part in in_chunks(&entries, 1024, |chunk| {
            let mut part = selection.empty();
            for entry in chunk {
                part.add_listed(entry)?;
            }
            Ok(part)
        }) {
            selection.merge(part?);
        }

        // Git lists an ignored directory without looking into it.
        let mut list_ignored = vec![
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--",
        ];
        if bases.is_empty() {
            return selection.finish();
        }
        if !bases.contains(&"") {
            list_ignored.extend(&bases);
        }
        let ignored = self.git.run(&list_ignored).map_err(|_| unlisted())?;
        for entry in ignored.split(|&byte| byte == 0) {
            selection.add_ignored(entry)?;
        }

        selection.finish()
    }

    /// Whether the content on disk is not what the task will see, also through a link.
    fn is_hidden(&self, file: &str, hidden: &HashSet<&str>) -> bool {
        if hidden.contains(file) {
            return true;
        }
        let path = self.repo_root.join(file);
        path.is_symlink()
            && fs::canonicalize(&path)
                .ok()
                .and_then(|target| repo_path(&target, self.repo_root))
                .is_some_and(|target| hidden.contains(target.as_str()))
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
    files: BTreeSet<String>,
    matched: Vec<bool>,
    /// Files found in directories that Git ignores.
    searched: usize,
}

/// A pattern that reaches a large build directory would make every run slow.
const MAX_SEARCHED: usize = 20_000;

impl Selection<'_> {
    /// The selected files. Every pattern has to select one: otherwise a typo would mean "never
    /// changes".
    fn finish(self) -> Digested<BTreeSet<String>> {
        match self.matched.iter().position(|matched| !matched) {
            Some(index) => {
                let text = &self.inputs.include[index].text;
                because(format!("`{text}` matches no file"))
            }
            None => Ok(self.files),
        }
    }

    fn empty(&self) -> Self {
        Self {
            files: BTreeSet::new(),
            matched: vec![false; self.matched.len()],
            ..*self
        }
    }

    fn merge(&mut self, other: Self) {
        self.files.extend(other.files);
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
        if file.is_repository {
            // Git does not list the files inside.
            return if self.any_reaches_into(name) {
                because(format!("`{name}` is another Git repository"))
            } else {
                Ok(())
            };
        }
        if file.may_be_symlink {
            self.check_symlink(name)?;
        }
        self.add(name);
        Ok(())
    }

    /// Add an ignored file, or the files in an ignored directory that a pattern reaches.
    fn add_ignored(&mut self, entry: &[u8]) -> Digested<()> {
        if entry.is_empty() {
            return Ok(());
        }
        let name = self.name(entry)?.into_owned();
        let Some(dir) = name.strip_suffix('/') else {
            self.check_symlink(&name)?;
            self.add(&name);
            return Ok(());
        };
        let inputs = self.inputs;
        for (index, pattern) in inputs.include.iter().enumerate() {
            if pattern.kind.searches_ignored(dir) && !inputs.is_exception(dir) {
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
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if name != ".git"
                    && pattern.kind.searches_ignored(&path)
                    && !self.inputs.is_exception(&path)
                {
                    self.walk(&path, index, pattern)?;
                }
                continue;
            }
            self.check_symlink(&path)?;
            if pattern.kind.covers(&path) && !self.inputs.is_exception(&path) {
                self.files.insert(path);
                self.matched[index] = true;
            }
        }
        Ok(())
    }

    fn add(&mut self, name: &str) {
        let mut selected = false;
        for (matched, pattern) in self.matched.iter_mut().zip(&self.inputs.include) {
            if pattern.kind.covers(name) {
                selected = true;
                *matched = true;
            }
        }
        if selected && !self.inputs.is_exception(name) {
            self.files.insert(name.to_owned());
        }
    }

    /// Git and `walk` stop at a link to a directory, but a tool may follow it.
    fn check_symlink(&self, name: &str) -> Digested<()> {
        let path = self.repo_root.join(name);
        if path.is_symlink() && path.is_dir() && self.any_reaches_into(name) {
            return because(format!("`{name}` is a symbolic link to a directory"));
        }
        Ok(())
    }

    fn any_reaches_into(&self, dir: &str) -> bool {
        let mut patterns = self.inputs.include.iter();
        patterns.any(|pattern| pattern.kind.reaches_into(dir)) && !self.inputs.is_exception(dir)
    }

    fn name<'n>(&self, raw: &'n [u8]) -> Digested<std::borrow::Cow<'n, str>> {
        let name = String::from_utf8_lossy(raw);
        if name.contains(char::REPLACEMENT_CHARACTER) && self.inputs.covers(&name) {
            return because(format!("the file name `{name}` is not valid UTF-8"));
        }
        Ok(name)
    }
}
