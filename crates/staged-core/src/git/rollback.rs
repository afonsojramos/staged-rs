//! Undoes everything that a run did.

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use super::backup::BackupState;
use super::changes::{
    PreResolveSave, SavedEntry, file_fingerprint, matches_raw_state, raw_file_state, raw_rel_path,
};
use super::restore::{Left, Restore, is_attributes, is_version_of, with_options};
use super::session::{GitSession, SessionPhase};
use super::settle::{Conflicts, OnConflict, RecoveryInfo};
use super::vault::{
    RestoreStatus, UNTRACKED_VAULT_DIR_NAME, remove_worktree_deleted_safe,
    remove_worktree_deleted_safe_path, restore_vaulted_force, restore_vaulted_no_overwrite,
};
use super::{Git, GitError, encode_nul_raw_paths};

impl GitSession {
    /// Whether a file on disk is what Git would check out from `tree`.
    pub(super) fn is_version_of(&self, tree: &str, path: &str) -> bool {
        is_version_of(&self.git, &self.snapshot.repo_root, tree, path)
    }

    /// Restore all vaulted untracked files during rollback.
    ///
    /// Before tasks have started (for example, rolling back a mid-hiding error), restores without
    /// overwriting so a newer file created at the original path is never destroyed; collisions
    /// keep the vaulted copy registered and surface `ErrorKind::AlreadyExists` so rollback keeps
    /// the vault intact and reports [`GitError::UntrackedNotRestored`]. Once tasks have started,
    /// force-restores to clear task-created files or obstructing non-directory ancestors.
    fn restore_hidden_untracked(
        &mut self,
        force: bool,
        keep_vault_copy: bool,
    ) -> std::io::Result<()> {
        let repo_root = self.snapshot.repo_root.clone();
        let Some(hidden) = self.hidden_mut() else {
            return Ok(());
        };
        let mut result = Ok(());
        for entry in std::mem::take(&mut hidden.untracked) {
            let restored = if force {
                restore_vaulted_force(&repo_root, &entry, keep_vault_copy)
            } else {
                match restore_vaulted_no_overwrite(&repo_root, &entry, keep_vault_copy) {
                    Ok(RestoreStatus::Restored) => Ok(()),
                    Ok(RestoreStatus::Collided) => Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "a newer file already exists at the original path",
                    )),
                    Err(err) => Err(err),
                }
            };
            if restored.is_err() {
                hidden.untracked.push(entry);
            }
            result = result.and(restored);
        }
        result
    }

    /// Restore the exact index (O) and working tree (B) from before the run, and end the session.
    ///
    /// This never calls `git reset --hard`, so `MERGE_HEAD`, `REBASE_HEAD`, and the untracked files of
    /// the tasks stay. It only checks out tracked files that were hidden or that differ from B, so the
    /// times of all others, and `--assume-unchanged` files, stay as they are.
    ///
    /// Concurrent pre-resolve saves (for example during `BackupCreated` or `UnstagedHidden`) are
    /// preserved across rollback; saves to hidden files are 3-way merged with their hidden edits
    /// or kept alongside preserved recovery info on conflict.
    ///
    /// Restores as much as it can. An error says what is not back. Then the backup stays, unless only
    /// the index is not back.
    pub(crate) fn undo(&mut self) -> Result<Option<RecoveryInfo>, GitError> {
        self.restore_backup(true)
    }

    /// Without `undo_tasks`, only the hidden files and the index come back.
    pub(super) fn restore_backup(
        &mut self,
        undo_tasks: bool,
    ) -> Result<Option<RecoveryInfo>, GitError> {
        let mut errors = Vec::new();
        let mut index_error = None;
        let mut left = Left::default();
        let mut rollback_recovery = None;
        let pre_resolve_saves = self.pre_resolve_saves();
        let pre_resolve_raw_saves = self.pre_resolve_raw_saves();
        let mut unhidden_saves: Vec<(String, PreResolveSave)> = Vec::new();
        let mut merged_hidden_files = Vec::new();
        if self.backup().is_some() {
            let hidden_set: HashSet<String> = self.hidden_paths().iter().cloned().collect();
            let mut hidden_saves: Vec<(String, PreResolveSave)> = Vec::new();
            for (path, save) in pre_resolve_saves {
                if save.is_hidden && hidden_set.contains(&path) {
                    hidden_saves.push((path, save));
                } else {
                    unhidden_saves.push((path, save));
                }
            }

            let mut preserved_saves: HashSet<String> = unhidden_saves
                .iter()
                .map(|(path, _)| path.clone())
                .collect();

            // Merge hidden pre-resolve saves (for example saved at `UnstagedHidden`) against their
            // hidden unstaged edits before checking out the backup. If a resolver or failed task
            // altered the file since `watch_resolver`, reinstate the pre-resolve save first so
            // `merge_hidden_changes` sees the exact user save.
            if !hidden_saves.is_empty() {
                for (path, save) in &hidden_saves {
                    if file_fingerprint(&self.snapshot.repo_root.join(path)) != save.fingerprint
                        && let Err(err) = save.content.restore_to(&self.snapshot.repo_root, path)
                    {
                        errors.push(err.into());
                    }
                }
                let hidden_save_paths: Vec<String> =
                    hidden_saves.iter().map(|(path, _)| path.clone()).collect();
                match self.merge_hidden_changes(&hidden_save_paths) {
                    Ok(merge) => {
                        preserved_saves.extend(merge.settled.into_iter().map(str::to_owned));
                        merged_hidden_files = merge.files;
                        if !merge.conflicted.is_empty() {
                            let conflicts = Conflicts {
                                tracked: merge.conflicted,
                                untracked: Vec::new(),
                            };
                            match self.write_patch(&conflicts, OnConflict::Keep) {
                                Ok(Some(patch)) => {
                                    rollback_recovery =
                                        Some(self.recovery(patch, conflicts, OnConflict::Keep));
                                }
                                Ok(None) => {}
                                Err(err) => errors.push(err),
                            }
                        }
                    }
                    Err(err) => {
                        preserved_saves.extend(hidden_save_paths);
                        errors.push(err);
                    }
                }
            }

            // If an impure resolver or task modified a pre-resolve `.gitattributes` save, restore
            // the user's pre-resolve version before `restore.changed` queries Git filters.
            for (path, save) in &unhidden_saves {
                if is_attributes(path)
                    && file_fingerprint(&self.snapshot.repo_root.join(path)) != save.fingerprint
                    && let Err(err) = save.content.restore_to(&self.snapshot.repo_root, path)
                {
                    errors.push(err.into());
                }
            }

            let backup = self.backup().expect("checked above");
            // Compute the exact set of tracked paths currently diverging from Theirs (B)
            // before resetting the index. The backup index holds B, so this needs no real index,
            // which may be gone (below).
            let restore = self.restore(backup);
            let mut to_restore: BTreeSet<String> = self.hidden_paths().iter().cloned().collect();
            let mut raw_to_restore: BTreeSet<Vec<u8>> = BTreeSet::new();
            let mut unsure = Vec::new();
            let skip_attributes: HashSet<&str> =
                preserved_saves.iter().map(String::as_str).collect();
            let ignored_raw: HashSet<&[u8]> = self
                .snapshot
                .status
                .ignored_non_utf8_unstaged
                .iter()
                .map(Vec::as_slice)
                .collect();
            let deleted_raw: HashSet<&[u8]> = self
                .snapshot
                .status
                .ignored_non_utf8_deleted
                .iter()
                .map(Vec::as_slice)
                .collect();
            if undo_tasks {
                match restore.changed(&skip_attributes) {
                    Ok(found) => {
                        to_restore.extend(found.files);
                        unsure = found.unsure;
                        let mut first_unknown_raw = None;
                        for raw_path in found.raw_files {
                            if ignored_raw.contains(raw_path.as_slice()) {
                                if deleted_raw.contains(raw_path.as_slice())
                                    || pre_resolve_raw_saves.contains_key(&raw_path)
                                {
                                    continue;
                                }
                                // Skip unchanged raw files (for example mtime-touched with a
                                // broken clean filter) so rollback never overwrites on-disk bytes
                                // with a filter-stripped blob.
                                let still_matches = self
                                    .baseline
                                    .non_utf8_fingerprints
                                    .get(&raw_path)
                                    .is_some_and(|expected| {
                                        matches_raw_state(
                                            expected,
                                            &raw_file_state(&self.snapshot.repo_root, &raw_path),
                                        )
                                    });
                                if !still_matches {
                                    raw_to_restore.insert(raw_path);
                                }
                            } else {
                                first_unknown_raw.get_or_insert(raw_path);
                            }
                        }
                        if let Some(raw_path) = first_unknown_raw {
                            let source = GitError::from(
                                String::from_utf8(raw_path)
                                    .expect_err("raw path must be invalid UTF-8"),
                            );
                            errors.push(GitError::ChangesUnknown {
                                tree: backup.orig_worktree_tree.clone(),
                                paths: Vec::new(),
                                source: Box::new(source),
                            });
                        }
                    }
                    Err(source) => {
                        // At least every file with an edit of the user.
                        let edited = self
                            .staged_on_disk()
                            .chain(&self.snapshot.status.unstaged_tracked);
                        unsure.extend(edited.cloned());
                        errors.push(GitError::ChangesUnknown {
                            tree: backup.orig_worktree_tree.clone(),
                            paths: Vec::new(),
                            source: Box::new(source),
                        });
                    }
                }
                // Also restore any watched dirty non-UTF-8 file whose on-disk state diverged
                // from its pre-run baseline even if `restore.changed` failed above.
                for (raw_path, expected) in &self.baseline.non_utf8_fingerprints {
                    if !deleted_raw.contains(raw_path.as_slice())
                        && !pre_resolve_raw_saves.contains_key(raw_path)
                    {
                        let actual = raw_file_state(&self.snapshot.repo_root, raw_path);
                        if !matches_raw_state(expected, &actual) {
                            raw_to_restore.insert(raw_path.clone());
                        }
                    }
                }
            }
            let deleted: HashSet<&String> = self.snapshot.status.worktree_deleted.iter().collect();
            to_restore.retain(|path| !deleted.contains(path) && !preserved_saves.contains(path));
            unsure.retain(|path| !deleted.contains(path) && !preserved_saves.contains(path));

            // When a signal hits the whole process group, Git deletes its temporary index before this
            // rollback runs. No commit is left that needs it, so restore only the working tree.
            if self.discarded_index().is_none() {
                index_error = self.restore_index(&backup.orig_index_tree).err();
            }

            left = restore.first_try(to_restore, unsure);

            if !raw_to_restore.is_empty() {
                let mut checkout_raw = Vec::new();
                for raw_path in raw_to_restore {
                    if let Some(copy) = backup.non_utf8_copies.get(&raw_path)
                        && let Some(rel) = raw_rel_path(&raw_path)
                    {
                        if let Err(err) = copy.restore_to_path(&self.snapshot.repo_root, rel) {
                            errors.push(GitError::FilesNotRestored {
                                tree: backup.orig_worktree_tree.clone(),
                                paths: vec![String::from_utf8_lossy(&raw_path).into_owned()],
                                source: Box::new(err.into()),
                            });
                        }
                    } else if restore.raw_has_filter(&raw_path) {
                        errors.push(GitError::FilesNotRestored {
                            tree: backup.orig_worktree_tree.clone(),
                            paths: vec![String::from_utf8_lossy(&raw_path).into_owned()],
                            source: Box::new(GitError::Spawn(std::io::Error::other(
                                "cannot safely check out filtered non-UTF-8 path without raw copy",
                            ))),
                        });
                    } else {
                        checkout_raw.push(raw_path);
                    }
                }
                if !checkout_raw.is_empty()
                    && let Err(source) = restore.restore_raw_from_backup(&checkout_raw)
                {
                    errors.push(GitError::FilesNotRestored {
                        tree: backup.orig_worktree_tree.clone(),
                        paths: checkout_raw
                            .iter()
                            .map(|raw| String::from_utf8_lossy(raw).into_owned())
                            .collect(),
                        source: Box::new(source),
                    });
                }
            }

            for del in &self.snapshot.status.worktree_deleted {
                if !preserved_saves.contains(del) {
                    remove_worktree_deleted_safe(&self.snapshot.repo_root, del);
                }
            }
            if undo_tasks {
                for raw_del in &self.snapshot.status.ignored_non_utf8_deleted {
                    if !pre_resolve_raw_saves.contains_key(raw_del)
                        && let Some(rel) = raw_rel_path(raw_del)
                    {
                        remove_worktree_deleted_safe_path(&self.snapshot.repo_root, rel);
                    }
                }
            }
            // A task brought these back, which no index shows now. Something else than the version
            // in `HEAD` exists nowhere else, so leave it.
            if let Some(head) = self.snapshot.head_oid.as_ref().filter(|_| undo_tasks) {
                for path in &self.snapshot.status.gone {
                    if !preserved_saves.contains(path) && self.is_version_of(head, path) {
                        remove_worktree_deleted_safe(&self.snapshot.repo_root, path);
                    }
                }
            }
        }

        // Until all files are back, keep the vault complete.
        let keep_vault_copy = !errors.is_empty() || !left.is_empty();
        if let Err(source) = self
            .restore_vault(undo_tasks, keep_vault_copy)
            .or_else(|_| self.restore_vault(undo_tasks, true))
        {
            errors.push(self.untracked_not_restored(source));
        }

        if let Some(backup) = self.backup() {
            errors.extend(self.restore(backup).second_try(left));
        }

        if !merged_hidden_files.is_empty()
            && let Err(err) = self.write_merged(merged_hidden_files)
        {
            errors.push(err);
        }
        for (path, save) in &unhidden_saves {
            if file_fingerprint(&self.snapshot.repo_root.join(path)) != save.fingerprint
                && let Err(err) = save.content.restore_to(&self.snapshot.repo_root, path)
            {
                errors.push(err.into());
            }
        }
        for (raw_path, save) in &pre_resolve_raw_saves {
            if !matches_raw_state(
                &save.state,
                &raw_file_state(&self.snapshot.repo_root, raw_path),
            ) && let Some(rel) = raw_rel_path(raw_path)
                && let Err(err) = save.content.restore_to_path(&self.snapshot.repo_root, rel)
            {
                errors.push(err.into());
            }
        }

        if let Some(backup) = self.backup()
            // After the checkout and save restores, because Git refuses all of them when one is
            // not on disk.
            && self.discarded_index().is_none()
            && index_error.is_none()
            && (!self.snapshot.status.intent_to_add.is_empty()
                || !self.snapshot.status.ignored_non_utf8_intent_to_add.is_empty())
        {
            let deleted_utf8_saves: HashSet<&str> = unhidden_saves
                .iter()
                .filter(|(_, save)| matches!(save.content, SavedEntry::Deleted))
                .map(|(path, _)| path.as_str())
                .collect();
            let ita_paths: Vec<Vec<u8>> = self
                .snapshot
                .status
                .intent_to_add
                .iter()
                .filter(|path| !deleted_utf8_saves.contains(path.as_str()))
                .map(|path| path.as_bytes().to_vec())
                .chain(
                    self.snapshot
                        .status
                        .ignored_non_utf8_intent_to_add
                        .iter()
                        .filter(|raw| {
                            !pre_resolve_raw_saves
                                .get(*raw)
                                .is_some_and(|save| matches!(save.content, SavedEntry::Deleted))
                        })
                        .cloned(),
                )
                .collect();
            if !ita_paths.is_empty() {
                let index_tree = backup.orig_index_tree.clone();
                if let Err(err) = self.restore_intent_to_add(&ita_paths, &index_tree) {
                    errors.push(err);
                }
            }
        }

        if errors.is_empty() {
            if rollback_recovery.is_some() {
                self.keep_backup();
            } else {
                self.discard_backup();
            }
        } else {
            // Leave the record as it is. The next run compares the backup with the files, and then
            // restores, deletes, or reports it.
            self.phase = SessionPhase::Finalized;
        }
        errors.extend(index_error);
        match errors.pop() {
            None => Ok(rollback_recovery),
            Some(error) if errors.is_empty() => Err(error),
            Some(last) => {
                errors.push(last);
                Err(GitError::Several(errors))
            }
        }
    }

    /// Restore pre-run `git add -N` entries stripped by `read-tree --reset`. Skips entries still
    /// present in the index (for example when a killed task left `.git/index.lock` without
    /// modifying the index), uses `-f` so gitignored entries originally added with `git add -f -N`
    /// come back too, falls back to per-path restoration if a batch fails (so one missing path
    /// cannot drop the rest), and propagates any unrecovered entries as
    /// [`GitError::IndexNotRestored`].
    fn restore_intent_to_add(&self, paths: &[Vec<u8>], index_tree: &str) -> Result<(), GitError> {
        let missing = self.missing_from_index(paths);
        let to_add: &[Vec<u8>] = missing.as_deref().unwrap_or(paths);
        if to_add.is_empty() {
            return Ok(());
        }
        let args = [
            "add",
            "-f",
            "-N",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ];
        let stdin = encode_nul_raw_paths(to_add.iter().map(Vec::as_slice));
        if self
            .edit_index(&self.git, |git| git.run_locked(&args, &stdin, &self.lock))
            .is_ok()
        {
            return Ok(());
        }
        let mut failed_paths = Vec::new();
        let mut first_error = None;
        for raw_path in to_add {
            let single = encode_nul_raw_paths([raw_path.as_slice()]);
            if let Err(err) =
                self.edit_index(&self.git, |git| git.run_locked(&args, &single, &self.lock))
            {
                failed_paths.push(String::from_utf8_lossy(raw_path).into_owned());
                first_error.get_or_insert(err);
            }
        }
        if let Some(source) = first_error {
            return Err(GitError::IndexNotRestored {
                lock: self.index_lock(),
                index_tree: index_tree.to_owned(),
                paths: failed_paths,
                source: Box::new(source),
            });
        }
        Ok(())
    }

    fn missing_from_index(&self, paths: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
        let raw = self.git.run(&["ls-files", "-z"]).ok()?;
        let in_index: HashSet<&[u8]> = raw
            .split(|&b| b == 0)
            .filter(|entry| !entry.is_empty())
            .collect();
        Some(
            paths
                .iter()
                .filter(|path| !in_index.contains(path.as_slice()))
                .cloned()
                .collect(),
        )
    }

    pub(super) fn restore<'a>(&'a self, backup: &'a BackupState) -> Restore<'a> {
        Restore {
            git: self.git.with_index(&backup.backup_index),
            index: &backup.backup_index,
            tree: &backup.orig_worktree_tree,
            lock: &self.lock,
            repo_root: &self.snapshot.repo_root,
            filters: OnceLock::new(),
        }
    }

    /// Bring back the untracked files that the run hid. With `undo_tasks`, also undo changes to the
    /// files that the user took out of Git.
    fn restore_vault(&mut self, undo_tasks: bool, keep_vault_copy: bool) -> std::io::Result<()> {
        let force = self.tasks_started();
        let hidden = self.restore_hidden_untracked(force, keep_vault_copy);
        let copies = self.backup().into_iter().flat_map(|b| &b.kept_copies);
        let changed = copies
            .filter(|copy| undo_tasks && !copy.is_in_place(&self.snapshot.repo_root))
            .map(|copy| restore_vaulted_force(&self.snapshot.repo_root, copy, true));
        // Try all of them before the first error counts.
        let copies = changed.fold(Ok(()), Result::and);
        hidden.and(copies)
    }

    fn untracked_not_restored(&self, source: std::io::Error) -> GitError {
        let hidden = self.hidden().into_iter().flat_map(|h| &h.untracked);
        let copies = self.backup().into_iter().flat_map(|b| &b.kept_copies);
        let copies = copies.filter(|copy| !copy.is_in_place(&self.snapshot.repo_root));
        let run_dir = self.backup().map(|backup| &backup.run_dir);
        GitError::UntrackedNotRestored {
            vault: run_dir
                .map(|dir| dir.join(UNTRACKED_VAULT_DIR_NAME))
                .unwrap_or_default(),
            paths: hidden
                .chain(copies)
                .map(|file| file.repo_path.clone())
                .collect(),
            source,
        }
    }

    /// Put `tree` back into the index. Another Git command can hold the lock of the index, so try
    /// again for a second.
    fn restore_index(&self, tree: &str) -> Result<(), GitError> {
        const PATIENCE: Duration = Duration::from_secs(1);
        let deadline = Instant::now() + PATIENCE;
        loop {
            let args = ["read-tree", "--reset", tree];
            let read_tree = |git: &Git| git.run_locked(&args, &[], &self.lock);
            let Err(error) = self.edit_index(&self.git, read_tree) else {
                return Ok(());
            };
            // Under `git commit -a`, `-i`, or `<paths>`, Git throws its index away after the failure.
            if self.git.temporary_index().is_some() {
                return Ok(());
            }
            // Git also compares files on disk here, although nothing in the index depends on them.
            let off = self.git.filters_off();
            let args = with_options(&off, &args);
            if !off.is_empty() && self.git.run_locked(&args, &[], &self.lock).is_ok() {
                return Ok(());
            }
            // Usually no task changed the index. Reading it needs no lock.
            let paths = self.staged_since(tree)?;
            if paths.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(GitError::IndexNotRestored {
                    lock: self.index_lock(),
                    index_tree: tree.to_owned(),
                    paths,
                    source: Box::new(error),
                });
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Files whose entry in the index differs from `tree`. Files after `git add -N` do not count,
    /// because the tree cannot have them.
    fn staged_since(&self, tree: &str) -> Result<Vec<String>, GitError> {
        let raw = self.git.run(&[
            "diff-index",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--ita-invisible-in-index",
            "--ignore-submodules=none",
            tree,
        ])?;
        Ok(raw
            .split(|&byte| byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::git::inspect::{RepoLock, inspect_staged, resolve_repo_paths};
    use crate::{CancelToken, RunOptions};

    #[test]
    fn restore_intent_to_add_recovers_valid_entries_when_one_is_missing_and_returns_error() {
        let dir = std::env::temp_dir().join(format!("staged-ita-partial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let git = Git::new(&dir);
        git.run(&["init", "-q", "-b", "main"]).unwrap();
        git.run(&["config", "user.name", "Test"]).unwrap();
        git.run(&["config", "user.email", "t@e.com"]).unwrap();
        fs::write(dir.join("a.ts"), "base\n").unwrap();
        git.run(&["add", "a.ts"]).unwrap();
        git.run(&["commit", "-q", "-m", "init"]).unwrap();

        fs::write(dir.join("a.ts"), "staged\n").unwrap();
        git.run(&["add", "a.ts"]).unwrap();
        fs::write(dir.join("good-ita.txt"), "draft\n").unwrap();
        git.run(&["add", "-N", "good-ita.txt"]).unwrap();

        let (repo_root, git_dir) = resolve_repo_paths(&dir).unwrap();
        let snap = inspect_staged(repo_root, git_dir, &dir, None, false, false, false).unwrap();
        let lock = RepoLock::acquire(&snap.git_dir).unwrap();
        let options = RunOptions::new(&dir);
        let session = GitSession::begin(snap, lock, &options, &CancelToken::new());
        let tree = git.run_string(&["write-tree"]).unwrap();
        git.run(&["read-tree", "--reset", &tree]).unwrap();

        let err = session
            .restore_intent_to_add(
                &[b"good-ita.txt".to_vec(), b"missing-ita.txt".to_vec()],
                &tree,
            )
            .expect_err("missing ITA path must propagate as IndexNotRestored");
        let GitError::IndexNotRestored { paths, .. } = err else {
            panic!("expected IndexNotRestored, got: {err:?}");
        };
        assert_eq!(paths, vec!["missing-ita.txt"]);

        let status = git.run_string(&["status", "--porcelain=v1"]).unwrap();
        assert!(
            status.lines().any(|line| line == " A good-ita.txt"),
            "valid ITA path must still be restored when another path is missing:\n{status}"
        );
        drop(session);
        let _ = fs::remove_dir_all(&dir);
    }
}
