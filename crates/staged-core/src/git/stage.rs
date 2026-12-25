//! Stages what the tasks changed.

use std::collections::{BTreeSet, HashSet};
use std::fs;

use super::changes::TaskChanges;
use super::session::GitSession;
use super::settle::{EMPTY_TREE_OID_SHA1, EMPTY_TREE_OID_SHA256};
use super::{Git, GitError, encode_nul_paths};

/// Most changed files that are staged with `git add`; see `GitSession::stage_paths`.
const PATHSPEC_ADD_LIMIT: usize = 100;

impl GitSession {
    /// The changed files that count. `git commit <paths>` only takes the files that rules matched.
    pub fn part_of_commit(
        &self,
        changed: &[String],
        targeted_files: &BTreeSet<String>,
    ) -> Vec<String> {
        let all = self.pending_default_index().is_none();
        changed
            .iter()
            .filter(|path| all || targeted_files.contains(*path))
            .cloned()
            .collect()
    }

    /// Stage what the tasks changed into the index Git gave this run, and into the one that Git
    /// installs after `git commit <paths>`.
    ///
    /// Fails with [`GitError::IndexDiscarded`] before it stages anything when Git dropped its index.
    pub(super) fn stage(
        &self,
        by_tasks: &TaskChanges,
        targeted_files: &BTreeSet<String>,
    ) -> Result<(), GitError> {
        // This can happen at any moment. `git add` would create Git's lock file again.
        if let Some(index) = self.discarded_index() {
            return Err(GitError::IndexDiscarded(index.to_path_buf()));
        }
        let default_index = self.pending_default_index();
        let drafts = self.drafts();
        self.unstage(
            by_tasks
                .index
                .iter()
                .map(String::as_str)
                .filter(|path| drafts.contains(path)),
        )?;
        let to_stage = |changed: &[String]| -> Vec<String> {
            let mut paths = self.part_of_commit(changed, targeted_files);
            paths.retain(|path| {
                // With `--all` or `--diff`, rules also match files outside a `git commit <paths>`,
                // which can have something else staged for a later commit.
                let is_outside = self.chooses_files
                    && default_index.is_some()
                    && !self.snapshot.status.staged.contains(path);
                !is_outside && !drafts.contains(path.as_str())
            });
            paths
        };
        let unstaged = to_stage(&by_tasks.unstaged);
        self.stage_paths(&self.git, &unstaged)?;
        if let Some(default_index) = &default_index {
            let git = self.git.with_index(default_index);
            self.stage_paths(&git, &unstaged)?;
            // Tasks staged these only in the other index. Git refuses some of them, such as files
            // outside a sparse checkout, and the commit is right without it.
            let self_staged = to_stage(&by_tasks.self_staged);
            let _ = self.stage_paths(&git, &self_staged);
        }
        Ok(())
    }

    /// Give these files the index entries that they had before the tasks, because a task ran
    /// `git add` on a draft.
    fn unstage<'a>(&self, paths: impl Iterator<Item = &'a str>) -> Result<(), GitError> {
        let paths: Vec<&str> = paths.collect();
        let Some(tree) = self
            .pre_task_index_tree
            .as_deref()
            .filter(|_| !paths.is_empty())
        else {
            return Ok(());
        };
        let from_stdin = ["--pathspec-from-file=-", "--pathspec-file-nul"];
        let source = format!("--source={tree}");
        self.git.run_locked(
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
            self.git.run_locked(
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
        if !self.chooses_files {
            return HashSet::new();
        }
        let hidden: HashSet<&String> = self.hidden_paths.iter().collect();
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
            let tree = self.git.run_string(&["write-tree"])?;
            Ok(tree == EMPTY_TREE_OID_SHA1 || tree == EMPTY_TREE_OID_SHA256)
        }
    }
}
