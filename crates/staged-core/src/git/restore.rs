//! Restores tracked files during a rollback, also when a task broke a Git filter.
//!
//! Git needs the clean filter of a file to see whether it changed, and the smudge filter to write
//! it. `git checkout-index -f` deletes the old version before it runs the smudge filter, so when the
//! filter fails, no version is left. Therefore:
//!
//! - Files without a filter come first. They never fail because of one, and a filter can need them.
//! - Only then does Git compare the others. A filter that a task changed can give a wrong answer.
//! - Git writes a file with a filter only after that filter has worked.
//! - A file stays as it is when Git cannot tell whether it changed. It can have content that only
//!   exists on disk, because its filter removes that on the way into Git.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::path::Path;
use std::sync::OnceLock;

use super::CHECK_OUT;
use super::inspect::RepoLock;
use super::{Git, GitError, copy_index, encode_nul_paths, encode_nul_raw_paths};
use crate::parallel;

const DIFF: &[&str] = &["diff", "--name-only", "-z"];

pub(crate) struct Restore<'a> {
    /// Targets the index that holds the working tree from before the run.
    pub git: Git,
    pub index: &'a Path,
    /// The same as a tree.
    pub tree: &'a str,
    pub lock: &'a RepoLock,
    pub repo_root: &'a Path,
    pub filters: OnceLock<Vec<String>>,
}

/// What a first try could not restore.
#[derive(Debug, Default)]
pub(crate) struct Left {
    files: Vec<String>,
    /// Files that may have changed.
    unsure: Vec<String>,
}

impl Left {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty() && self.unsure.is_empty()
    }
}

/// Result of inspecting tracked worktree differences during rollback.
pub(crate) struct ChangedFiles {
    pub files: BTreeSet<String>,
    pub unsure: Vec<String>,
    /// Non-UTF-8 tracked paths that differ from the backup working tree. Pre-existing dirty
    /// non-UTF-8 paths are restored from `backup.index` directly; unexpected non-UTF-8 mutations
    /// surface as `ChangesUnknown(InvalidUtf8)`.
    pub raw_files: Vec<Vec<u8>>,
}

impl Restore<'_> {
    /// Files that differ from before the run, and files with a filter that may differ.
    /// `.gitattributes` paths in `skip_attributes` are left untouched so pre-resolve concurrent
    /// saves survive rollback.
    pub(crate) fn changed(
        &self,
        skip_attributes: &HashSet<&str>,
    ) -> Result<ChangedFiles, GitError> {
        let (mut changed, all, raw_files) =
            if let Ok((paths, raw_paths)) = list(&self.git, &[], DIFF) {
                let changed: BTreeSet<String> = paths.into_iter().collect();
                (changed.clone(), changed, raw_paths)
            } else {
                // Without filters, the answer is right for every file that has none.
                let copy = self.with_copied_index()?;
                let off = self.filters_off();
                let (changed_paths, raw1) = list(&copy, off, DIFF)?;
                let changed: BTreeSet<String> = changed_paths.into_iter().collect();
                // Unlike `git diff`, this also lists a file that has exactly the content in Git.
                let (touched, raw2) = list(&self.git, off, &["diff-files", "--name-only", "-z"])?;
                let all = touched.into_iter().chain(changed.iter().cloned()).collect();
                let raw_set: BTreeSet<Vec<u8>> = raw1.into_iter().chain(raw2).collect();
                (changed, all, raw_set.into_iter().collect())
            };
        // They decide which files have a filter.
        let attributes: Vec<String> = changed
            .iter()
            .filter(|path| is_attributes(path) && !skip_attributes.contains(path.as_str()))
            .cloned()
            .collect();
        let _ = self.write_in_place(&attributes);
        let unsure = self.filtered(&all);
        changed.retain(|path| !unsure.contains(path));
        Ok(ChangedFiles {
            files: changed,
            unsure: unsure.into_iter().collect(),
            raw_files,
        })
    }

    /// Restore non-UTF-8 tracked paths directly from `backup.index` using NUL-delimited raw bytes.
    pub(crate) fn restore_raw_from_backup(&self, raw_paths: &[Vec<u8>]) -> Result<(), GitError> {
        if raw_paths.is_empty() {
            return Ok(());
        }
        let stdin = encode_nul_raw_paths(raw_paths.iter().map(Vec::as_slice));
        self.git
            .run_locked(CHECK_OUT, &stdin, self.lock)
            .or_else(|_| self.git.run_locked(CHECK_OUT, &stdin, self.lock))
    }

    /// Whether a raw (non-UTF-8) path has an active Git filter configured, so rollback never runs
    /// destructive `checkout-index -f` on a filtered raw path without a safe raw byte copy.
    pub(crate) fn raw_has_filter(&self, raw_path: &[u8]) -> bool {
        let names: HashSet<&str> = self
            .filters_off()
            .iter()
            .filter_map(|option| option.strip_prefix("filter."))
            .filter_map(|option| option.rsplit_once('.'))
            .map(|(name, _)| name)
            .collect();
        if names.is_empty() {
            return false;
        }
        let stdin = encode_nul_raw_paths([raw_path]);
        let args = ["check-attr", "-z", "--stdin", "filter"];
        let Ok(raw) = self.git.run_with_stdin(&args, Some(&stdin)) else {
            return true;
        };
        let fields: Vec<&[u8]> = raw.split(|&byte| byte == 0).collect();
        fields
            .as_chunks::<3>()
            .0
            .iter()
            .any(|[_, _, value]| std::str::from_utf8(value).is_ok_and(|it| names.contains(it)))
    }

    pub(crate) fn first_try(&self, files: BTreeSet<String>, mut unsure: Vec<String>) -> Left {
        unsure.retain(|path| !files.contains(path));
        let (files, _) = self.write(files);
        Left { files, unsure }
    }

    /// Something can have ended Git, such as a second Ctrl+C, or the program of a filter is back only
    /// now. Returns an error for each kind of file that is still not restored.
    pub(crate) fn second_try(&self, left: Left) -> Vec<GitError> {
        let Left {
            mut files,
            mut unsure,
        } = left;
        let mut errors = Vec::new();
        unsure.sort();
        let mut unknown = Vec::new();
        let mut first_error = None;
        let differs = |path: &str| self.differs(path).or_else(|_| self.differs(path));
        for (path, differs) in in_parallel(unsure, differs) {
            match differs {
                Ok(true) => files.push(path),
                Ok(false) => {}
                Err(error) => {
                    unknown.push(path);
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(source) = first_error {
            errors.push(GitError::ChangesUnknown {
                tree: self.tree.to_owned(),
                paths: unknown,
                source: Box::new(source),
            });
        }
        let (left, error) = self.write(files);
        let (left, error) = error.map_or((Vec::new(), None), |_| self.write(left));
        if let Some(source) = error {
            // Git can have written some of them.
            let is_restored =
                |path: &str| is_version_of(&self.git, self.repo_root, self.tree, path);
            let mut paths: Vec<String> = in_parallel(left, is_restored)
                .into_iter()
                .filter_map(|(path, is_restored)| (!is_restored).then_some(path))
                .collect();
            paths.sort();
            if !paths.is_empty() {
                errors.push(GitError::FilesNotRestored {
                    tree: self.tree.to_owned(),
                    paths,
                    source: Box::new(source),
                });
            }
        }
        errors
    }

    /// Returns the files that may not be restored, and the first error.
    fn write(&self, files: impl IntoIterator<Item = String>) -> (Vec<String>, Option<GitError>) {
        let mut left = Vec::new();
        let mut first_error = None;
        let mut write = |files: Vec<String>| {
            if let Err(error) = self.write_in_place(&files) {
                left.extend(files);
                first_error.get_or_insert(error);
            }
        };
        // Git takes the attributes of the other files from disk.
        let (attributes, files): (Vec<String>, BTreeSet<String>) = {
            let mut files: BTreeSet<String> = files.into_iter().collect();
            let attributes: Vec<String> = files
                .iter()
                .filter(|path| is_attributes(path))
                .cloned()
                .collect();
            files.retain(|path| !is_attributes(path));
            (attributes, files)
        };
        write(attributes);
        let filtered = self.filtered(&files);
        write(files.difference(&filtered).cloned().collect());

        let mut ready = Vec::new();
        let mut broken = Vec::new();
        for (path, works) in in_parallel(filtered, |path| self.try_filter(path)) {
            match works {
                Ok(()) => ready.push(path),
                Err(error) => broken.push((path, error)),
            }
        }
        write(ready);
        for (path, error) in broken {
            left.push(path);
            first_error.get_or_insert(error);
        }
        (left, first_error)
    }

    fn write_in_place(&self, files: &[String]) -> Result<(), GitError> {
        if files.is_empty() {
            return Ok(());
        }
        let stdin = encode_nul_paths(files.iter().map(String::as_str));
        self.git.run_locked(CHECK_OUT, &stdin, self.lock)
    }

    /// Those of `files` that need a filter which is configured. For others, Git uses none.
    fn filtered(&self, files: &BTreeSet<String>) -> BTreeSet<String> {
        let names: HashSet<&str> = self
            .filters_off()
            .iter()
            .filter_map(|option| option.strip_prefix("filter."))
            .filter_map(|option| option.rsplit_once('.'))
            .map(|(name, _)| name)
            .collect();
        if names.is_empty() || files.is_empty() {
            return BTreeSet::new();
        }
        let stdin = encode_nul_paths(files.iter().map(String::as_str));
        let args = ["check-attr", "-z", "--stdin", "filter"];
        let Ok(raw) = self.git.run_with_stdin(&args, Some(&stdin)) else {
            return files.clone();
        };
        // The path, the name of the attribute, and its value.
        let fields: Vec<&[u8]> = raw.split(|&byte| byte == 0).collect();
        fields
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|[_, _, value]| std::str::from_utf8(value).is_ok_and(|it| names.contains(it)))
            .filter_map(|[path, _, _]| String::from_utf8(path.to_vec()).ok())
            .collect()
    }

    /// Make the content of a file without writing it.
    fn try_filter(&self, path: &str) -> Result<(), GitError> {
        let blob = format!("{}:{path}", self.tree);
        self.git.run_unread(&["cat-file", "--filters", &blob])
    }

    fn differs(&self, path: &str) -> Result<bool, GitError> {
        let args = ["diff", "--quiet", "--", path];
        let output = self.git.raw(&args, None)?;
        match output.status.code() {
            Some(1) => Ok(true),
            _ => super::checked(&args, output).map(|_| false),
        }
    }

    /// Options that turn every filter off for one command.
    fn filters_off(&self) -> &[String] {
        self.filters.get_or_init(|| self.git.filters_off())
    }

    /// `git diff` remembers in the index which files did not change. Without filters, it can be wrong
    /// about that, so it must not write to the index of the backup.
    fn with_copied_index(&self) -> Result<Git, GitError> {
        let copy = self.index.with_extension("unfiltered");
        copy_index(&mut File::open(self.index)?, &copy)?;
        Ok(self.git.with_index(copy))
    }
}

fn list(
    git: &Git,
    options: &[String],
    args: &[&str],
) -> Result<(Vec<String>, Vec<Vec<u8>>), GitError> {
    let raw = git.run(&with_options(options, args))?;
    let mut paths = Vec::new();
    let mut raw_paths = Vec::new();
    for path in raw.split(|&byte| byte == 0).filter(|path| !path.is_empty()) {
        match String::from_utf8(path.to_vec()) {
            Ok(valid) => paths.push(valid),
            Err(_) => raw_paths.push(path.to_vec()),
        }
    }
    Ok((paths, raw_paths))
}

pub(super) fn with_options<'a>(options: &'a [String], args: &[&'a str]) -> Vec<&'a str> {
    let options = options.iter().map(String::as_str);
    options.chain(args.iter().copied()).collect()
}

/// Whether a file on disk is what Git would check out from `tree`.
pub(super) fn is_version_of(git: &Git, repo_root: &Path, tree: &str, path: &str) -> bool {
    let on_disk = repo_root.join(path);
    // Filters do not apply to symlinks, so Git reports one only when it changed.
    if !fs::symlink_metadata(&on_disk).is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let blob = format!("{tree}:{path}");
    git.run(&["cat-file", "--filters", &blob])
        .is_ok_and(|version| fs::read(&on_disk).is_ok_and(|bytes| bytes == version))
}

pub(super) fn is_attributes(path: &str) -> bool {
    path.rsplit('/').next() == Some(".gitattributes")
}

/// Run `check`, which starts a Git command, for every path using a work-stealing pool.
fn in_parallel<T: Send>(
    paths: impl IntoIterator<Item = String>,
    check: impl Fn(&str) -> T + Sync,
) -> Vec<(String, T)> {
    let paths: Vec<String> = paths.into_iter().collect();
    let results = parallel::map(&paths, parallel::DEFAULT_MAX_WORKERS, |path| check(path));
    paths.into_iter().zip(results).collect()
}
