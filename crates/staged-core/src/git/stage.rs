//! Stages what the tasks changed.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Seek as _};
use std::path::Path;

use super::backup::create_run_dir;
use super::changes::{TaskChanges, index_checksum};
use super::interrupted::delete_run_dir;
use super::session::{GitSession, is_at};
use super::settle::{EMPTY_TREE_OID_SHA1, EMPTY_TREE_OID_SHA256};
use super::{Git, GitError, copy_index, encode_nul_paths};

/// Most changed files that are staged with `git add`; see `GitSession::stage_paths`.
const PATHSPEC_ADD_LIMIT: usize = 100;

impl GitSession {
    /// The changed files that count. `git commit <paths>` only takes the files that rules matched.
    pub(crate) fn part_of_commit(
        &self,
        changed: &[String],
        targeted_files: &BTreeSet<String>,
    ) -> Vec<String> {
        let all = self.commit_indexes.default_index.is_none();
        changed
            .iter()
            .filter(|path| all || targeted_files.contains(*path))
            .cloned()
            .collect()
    }

    /// Stage what the tasks changed into the index Git gave this run, and into the one that Git
    /// installs after `git commit <paths>`.
    ///
    /// Fails with [`GitError::IndexDiscarded`] when Git dropped its index. Then nothing is staged.
    pub(super) fn stage(
        &self,
        by_tasks: &TaskChanges,
        targeted_files: &BTreeSet<String>,
    ) -> Result<(), GitError> {
        self.check_index()?;
        let drafts = self.drafts();
        let to_stage = |changed: &[String]| -> Vec<String> {
            let mut paths = self.part_of_commit(changed, targeted_files);
            paths.retain(|path| {
                // With `--all` or `--diff`, rules also match files outside a `git commit <paths>`,
                // which can have something else staged for a later commit.
                let is_outside = self.policy.chooses_files
                    && self.commit_indexes.default_index.is_some()
                    && !self.snapshot.status.staged.contains(path);
                !is_outside
                    && !drafts.contains(path.as_str())
                    && !self.is_unchanged_pre_resolve_save(path)
            });
            paths
        };
        let unstaged = to_stage(&by_tasks.unstaged);
        let staged_drafts = by_tasks.index.iter().map(String::as_str);
        let staged_drafts: Vec<&str> = staged_drafts.filter(|path| drafts.contains(path)).collect();
        if !staged_drafts.is_empty() || !unstaged.is_empty() {
            self.edit_index(&self.git, |git| {
                self.unstage(git, &staged_drafts)?;
                self.stage_paths(git, &unstaged)
            })?;
        }
        let self_staged = to_stage(&by_tasks.self_staged);
        if let Some(default_index) = &self.commit_indexes.default_index
            && !(unstaged.is_empty() && self_staged.is_empty())
        {
            self.edit_index(&self.git.with_index(default_index), |git| {
                self.stage_paths(git, &unstaged)?;
                // Tasks staged these only in the other index. Git refuses some of them, such as files
                // outside a sparse checkout, and the commit is right without it.
                let _ = self.stage_paths(git, &self_staged);
                Ok(())
            })?;
        }
        // With only one of the two left, Git would commit something else.
        self.check_index()
    }

    /// Run Git commands that write the index of `git`.
    ///
    /// Git deletes a temporary index at any moment, when its commit is cancelled. A command that then
    /// writes it creates `.git/index.lock` again, which blocks every later `git add`, or replaces the
    /// lock of another Git process. So the commands get a copy, and the result goes into the file
    /// that was open all the time. When Git has deleted that file, nobody sees the result, and this
    /// fails with [`GitError::IndexDiscarded`].
    pub(super) fn edit_index(
        &self,
        git: &Git,
        edit: impl FnOnce(&Git) -> Result<(), GitError>,
    ) -> Result<(), GitError> {
        let Some(path) = git.temporary_index() else {
            return edit(git);
        };
        let failed = |source: io::Error| {
            if source.kind() == ErrorKind::NotFound {
                self.lose_index(path)
            } else {
                let path = path.to_path_buf();
                GitError::IndexNotWritten { path, source }
            }
        };
        let mut index = File::options()
            .read(true)
            .write(true)
            .open(path)
            .map_err(failed)?;
        self.check_index()?;
        // The next run deletes this directory if this one is killed.
        let (_, dir) = create_run_dir(&self.snapshot.git_dir)?;
        let copy = dir.join("commit.index");
        let edited = copy_index(&mut index, &copy)
            .map_err(failed)
            .and_then(|()| {
                let before = index_checksum(&copy);
                edit(&git.with_index(&copy))?;
                if before.is_some() && before == index_checksum(&copy) {
                    return Ok(());
                }
                replace_content(&mut index, &copy).map_err(failed)
            });
        delete_run_dir(&dir);
        if is_at(&index, path) {
            edited
        } else {
            Err(self.lose_index(path))
        }
    }

    /// The tree of what is staged. `git write-tree` also stores it in the index, which saves time in
    /// the commit.
    pub(super) fn write_tree(&self) -> Result<String, GitError> {
        let mut tree = String::new();
        self.edit_index(&self.git, |git| {
            tree = git.run_string(&["write-tree"])?;
            Ok(())
        })?;
        Ok(tree)
    }

    /// Give these files the index entries that they had before the tasks, because a task ran
    /// `git add` on a draft.
    fn unstage(&self, git: &Git, paths: &[&str]) -> Result<(), GitError> {
        let Some(tree) = self
            .baseline
            .index_tree
            .as_deref()
            .filter(|_| !paths.is_empty())
        else {
            return Ok(());
        };
        let from_stdin = ["--pathspec-from-file=-", "--pathspec-file-nul"];
        let source = format!("--source={tree}");
        git.run_locked(
            &[&["restore", "--staged", &source], &from_stdin[..]].concat(),
            &encode_nul_paths(paths.iter().copied()),
            &self.lock,
        )?;
        // A tree cannot have these entries.
        let intended: Vec<&str> = self
            .snapshot
            .status
            .intent_to_add
            .iter()
            .map(String::as_str)
            .filter(|path| paths.contains(path))
            .collect();
        if !intended.is_empty() {
            git.run_locked(
                &[&["add", "-N"], &from_stdin[..]].concat(),
                &encode_nul_paths(intended),
                &self.lock,
            )?;
        }
        Ok(())
    }

    /// Files that only have unstaged changes, which the tasks saw. Staging what a task changed
    /// there would stage the changes of the user too, and the file is not part of the commit.
    pub(super) fn drafts(&self) -> HashSet<&str> {
        if !self.policy.chooses_files {
            return HashSet::new();
        }
        let hidden: HashSet<&String> = self.hidden_paths().iter().collect();
        self.snapshot
            .status
            .unstaged_tracked
            .iter()
            .chain(&self.snapshot.status.intent_to_add)
            .filter(|path| !hidden.contains(path) && !self.snapshot.status.staged.contains(*path))
            .map(String::as_str)
            .collect()
    }

    /// Stage `paths` from the working tree into the index of `git`.
    pub(super) fn stage_paths(&self, git: &Git, paths: &[String]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        // `git add` compares every pathspec with every index entry, so staging 5,000 changed files
        // in a 50,000-file repository takes most of a second. `update-index` looks each path up
        // directly. Use it only where that matters and it behaves the same: it would also stage
        // files outside a sparse checkout, which `git add` refuses, and for a file that a task
        // replaced with a directory it stages the deletion but not the directory's files.
        let by_lookup = paths.len() > PATHSPEC_ADD_LIMIT
            && self
                .git
                .run_string(&["config", "--type=bool", "--get", "core.sparseCheckout"])
                .map_or(true, |sparse| sparse != "true");
        let (added, looked_up): (Vec<&str>, Vec<&str>) =
            paths.iter().map(String::as_str).partition(|path| {
                !by_lookup
                    || fs::symlink_metadata(self.snapshot.repo_root.join(path))
                        .is_ok_and(|meta| meta.is_dir())
            });
        if !looked_up.is_empty() {
            git.run_locked(
                &["update-index", "-z", "--add", "--remove", "--stdin"],
                &encode_nul_paths(looked_up),
                &self.lock,
            )?;
        }
        if !added.is_empty() {
            git.run_locked(
                &["add", "--pathspec-from-file=-", "--pathspec-file-nul"],
                &encode_nul_paths(added),
                &self.lock,
            )?;
        }
        Ok(())
    }

    pub(super) fn is_staged_diff_empty(&self) -> Result<bool, GitError> {
        // A merge commit records a second parent even when its tree matches HEAD.
        if self.snapshot.git_dir.join("MERGE_HEAD").is_file() {
            return Ok(false);
        }
        if self.snapshot.head_oid.is_some() {
            let diff_cached = self.git.raw(&["diff", "--cached", "--quiet"], None)?;
            Ok(diff_cached.status.success())
        } else {
            let tree = self.write_tree()?;
            Ok(tree == EMPTY_TREE_OID_SHA1 || tree == EMPTY_TREE_OID_SHA256)
        }
    }
}

/// Give `index` the content and the time of the file at `from`.
fn replace_content(index: &mut File, from: &Path) -> io::Result<()> {
    let mut from = File::open(from)?;
    index.rewind()?;
    let length = io::copy(&mut from, index)?;
    index.set_len(length)?;
    index.set_modified(from.metadata()?.modified()?)
}
