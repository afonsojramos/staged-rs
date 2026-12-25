//! Undoes everything that a run did.

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use super::backup::BackupState;
use super::restore::{Left, Restore, is_version_of, with_options};
use super::session::GitSession;
use super::vault::{UNTRACKED_VAULT_DIR_NAME, remove_worktree_deleted_safe, restore_vaulted_force};
use super::{GitError, encode_nul_paths};

impl GitSession {
    /// Whether a file on disk is what Git would check out from `tree`.
    pub(super) fn is_version_of(&self, tree: &str, path: &str) -> bool {
        is_version_of(&self.git, &self.snapshot.repo_root, tree, path)
    }

    /// Force-restore all vaulted untracked files during rollback, clearing any task-created files
    /// or obstructing non-directory ancestors along the way.
    fn restore_hidden_untracked_force(&mut self, keep_vault_copy: bool) -> std::io::Result<()> {
        let mut result = Ok(());
        for entry in std::mem::take(&mut self.hidden_untracked) {
            let restored = restore_vaulted_force(&self.snapshot.repo_root, &entry, keep_vault_copy);
            if restored.is_err() {
                self.hidden_untracked.push(entry);
            }
            result = result.and(restored);
        }
        result
    }

    /// Phase 6: Atomically restore exact pre-run index (O) and tracked worktree (B).
    /// Never calls `git reset --hard`, preserving `MERGE_HEAD`, `REBASE_HEAD`, and untracked files.
    /// Only checks out tracked paths that were hidden or actually differ from `B`, leaving
    /// unrelated mtimes and `--assume-unchanged` files untouched.
    ///
    /// Returns whether the backup ref and run directory were kept, which is `preserve_recovery`.
    ///
    /// Restores as much as it can. An error says what is not back. Then the backup stays, unless only
    /// the index is not back.
    pub fn rollback(&mut self, preserve_recovery: bool) -> Result<bool, GitError> {
        self.restore_backup(true, preserve_recovery)?;
        Ok(preserve_recovery)
    }

    /// Without `undo_tasks`, only the hidden files and the index come back.
    pub(super) fn restore_backup(
        &mut self,
        undo_tasks: bool,
        preserve_recovery: bool,
    ) -> Result<(), GitError> {
        let mut errors = Vec::new();
        let mut index_error = None;
        let mut left = Left::default();
        if let Some(ref backup) = self.backup {
            // Compute the exact set of tracked paths currently diverging from Theirs (B)
            // before resetting the index. The backup index holds B, so this needs no real index,
            // which may be gone (below).
            let restore = self.restore(backup);
            let mut to_restore: BTreeSet<String> = self.hidden_paths.iter().cloned().collect();
            let mut unsure = Vec::new();
            if undo_tasks {
                match restore.changed() {
                    Ok((changed, unknown)) => {
                        to_restore.extend(changed);
                        unsure = unknown;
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
            }
            let deleted: HashSet<&String> = self.snapshot.status.worktree_deleted.iter().collect();
            to_restore.retain(|path| !deleted.contains(path));
            unsure.retain(|path| !deleted.contains(path));

            // Under `git commit -a`, `-i`, or `--only`, Git passes its own lock file (for example
            // `.git/index.lock`) as `GIT_INDEX_FILE`. When a signal hits the whole process group,
            // Git deletes that file and exits before this rollback runs. Writing the index then
            // would re-create the lock file and block every later `git add`, and there is no
            // commit left for it to serve, so restore only the working tree.
            if self.discarded_index().is_none() {
                index_error = self.restore_index(&backup.orig_index_tree).err();
            }

            left = restore.first_try(to_restore, unsure);

            for del in &self.snapshot.status.worktree_deleted {
                remove_worktree_deleted_safe(&self.snapshot.repo_root, del);
            }
            // A task brought these back, which no index shows now. Something else than the version
            // in `HEAD` exists nowhere else, so leave it.
            if let Some(head) = self.snapshot.head_oid.as_ref().filter(|_| undo_tasks) {
                for path in &self.snapshot.status.gone {
                    if self.is_version_of(head, path) {
                        remove_worktree_deleted_safe(&self.snapshot.repo_root, path);
                    }
                }
            }
        }

        // Until all files are back, keep the vault complete.
        let keep_vault_copy = preserve_recovery || !errors.is_empty() || !left.is_empty();
        if let Err(source) = self
            .restore_vault(undo_tasks, keep_vault_copy)
            .or_else(|_| self.restore_vault(undo_tasks, true))
        {
            errors.push(self.untracked_not_restored(source));
        }

        if let Some(ref backup) = self.backup {
            errors.extend(self.restore(backup).second_try(left));

            // After the checkout, because Git refuses all of them when one is not on disk.
            if self.discarded_index().is_none()
                && index_error.is_none()
                && !self.snapshot.status.intent_to_add.is_empty()
            {
                let stdin = encode_nul_paths(
                    self.snapshot
                        .status
                        .intent_to_add
                        .iter()
                        .map(String::as_str),
                );
                let _ = self.git.run_locked(
                    &["add", "-N", "--pathspec-from-file=-", "--pathspec-file-nul"],
                    &stdin,
                    &self.lock,
                );
            }
        }

        self.hidden = false;
        self.hidden_paths.clear();
        if errors.is_empty() {
            self.cleanup_artifacts(preserve_recovery);
        } else {
            // Leave the record as it is. The next run compares the backup with the files, and then
            // restores, deletes, or reports it.
            self.backup = None;
            self.finalized = true;
        }
        errors.extend(index_error);
        match errors.pop() {
            None => Ok(()),
            Some(error) if errors.is_empty() => Err(error),
            Some(last) => {
                errors.push(last);
                Err(GitError::Several(errors))
            }
        }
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
        let hidden = self.restore_hidden_untracked_force(keep_vault_copy);
        let copies = self.backup.iter().flat_map(|backup| &backup.kept_copies);
        let changed = copies
            .filter(|copy| undo_tasks && !copy.is_in_place(&self.snapshot.repo_root))
            .map(|copy| restore_vaulted_force(&self.snapshot.repo_root, copy, true));
        // Try all of them before the first error counts.
        let copies = changed.fold(Ok(()), Result::and);
        hidden.and(copies)
    }

    fn untracked_not_restored(&self, source: std::io::Error) -> GitError {
        let hidden = self.hidden_untracked.iter();
        let copies = self.backup.iter().flat_map(|backup| &backup.kept_copies);
        let copies = copies.filter(|copy| !copy.is_in_place(&self.snapshot.repo_root));
        let run_dir = self.backup.as_ref().map(|backup| &backup.run_dir);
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
            let Err(error) = self.git.run_locked(&args, &[], &self.lock) else {
                return Ok(());
            };
            // Under `git commit -a`, `-i`, or `<paths>`, Git throws its index away after the failure.
            if self.has_temporary_index() {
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
