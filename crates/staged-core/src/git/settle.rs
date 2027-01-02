//! Ends a run that keeps the changes of the tasks: stages them, and merges hidden edits back.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::iter;
use std::path::PathBuf;
use std::thread;

use super::changes::TaskChanges;
use super::merge::{MergeFileResult, PartialMergeBatch, merge_partial_files, write_conflict_patch};
use super::session::GitSession;
use super::vault::{
    RestoreStatus, is_untracked_path_obstructed, remove_worktree_deleted_safe,
    restore_vaulted_no_overwrite,
};
use super::{CHECK_OUT, GitError, encode_nul_paths, join_scoped};

/// Well-known SHA-1 OID of Git's empty tree object (`git hash-object -t tree /dev/null`).
pub(super) const EMPTY_TREE_OID_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Well-known SHA-256 OID of Git's empty tree object.
pub(super) const EMPTY_TREE_OID_SHA256: &str =
    "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

/// A pinned backup ref (`refs/staged-backup/<id>`) paired with its observed commit OID so ref
/// operations stay guarded against concurrent repointing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackupRef {
    /// Ref name (`refs/staged-backup/<id>`).
    pub name: String,
    /// Commit OID the ref pointed at when created or observed.
    pub commit: String,
}

impl BackupRef {
    /// Suggested Git command to delete this backup ref, pinned to its observed commit OID so a
    /// repointed ref is never deleted.
    pub fn delete_command(&self) -> String {
        format!("git update-ref --no-deref -d {} {}", self.name, self.commit)
    }
}

/// Preserved backup directory and optional pinned ref kept when a conflict does not roll back.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PreservedBackup {
    /// Run directory kept with the backup (backup index and scratch files). Delete it together
    /// with [`Self::backup_ref`] after recovering.
    pub dir: PathBuf,
    /// Pinned backup ref and commit OID, or `None` for `--no-stash` runs.
    pub backup_ref: Option<BackupRef>,
    /// `git stash apply --index <commit>` restores the pre-run index and working tree onto a
    /// clean checkout of the same `HEAD`. False for `--no-stash` runs and initial commits (which
    /// have no `HEAD`).
    pub stash_compatible: bool,
}

/// Recovery information produced when restoring hidden unstaged edits conflicts with task
/// modifications.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoveryInfo {
    /// Guaranteed to remain on disk when `Some` (never deleted before reporting).
    pub patch_path: Option<PathBuf>,
    /// True once the run has restored the original index and working tree, so only the patch is
    /// left. During [`Event::MergeConflict`](crate::Event::MergeConflict) on a reverting run,
    /// rollback has not completed yet, so `restored` stays `false` until rollback succeeds and
    /// [`RunOutcome::recovery`](crate::RunOutcome::recovery) is returned. Also `false` when the
    /// run does not revert, and conflicted files keep the task's version alongside
    /// [`Self::backup`].
    pub restored: bool,
    /// Preserved backup directory and optional pinned ref. Always `None` when [`Self::restored`] is
    /// `true`.
    pub backup: Option<PreservedBackup>,
    /// Repo-relative paths whose hidden unstaged edits conflicted with task changes.
    pub conflicted_files: Vec<String>,
}

impl RecoveryInfo {
    /// Suggested Git command to apply the backup stash onto a clean worktree at `HEAD`, when a
    /// stash-compatible backup was preserved.
    pub fn stash_apply_command(&self) -> Option<String> {
        let backup = self.backup.as_ref()?;
        let backup_ref = backup
            .stash_compatible
            .then_some(backup.backup_ref.as_ref())?;
        backup_ref.map(|r| format!("git stash apply --index {}", r.commit))
    }

    /// Suggested Git command to remove the preserved backup ref after recovery, pinned to the
    /// original backup commit so a repointed ref is never deleted.
    pub fn delete_ref_command(&self) -> Option<String> {
        self.backup
            .as_ref()?
            .backup_ref
            .as_ref()
            .map(BackupRef::delete_command)
    }
}

/// What a run stages at its end.
pub(crate) struct Staging<'a> {
    /// The files that rules matched.
    pub targeted: &'a BTreeSet<String>,
    /// Look whether anything is still staged afterwards.
    pub refuses_empty: bool,
}

/// What to do about hidden edits that cannot come back.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnConflict {
    /// Stop as soon as the patch is written. The caller has to undo the run.
    Stop,
    /// Leave the version of the tasks on disk, and keep the backup with the edit.
    Keep,
}

pub(crate) enum Settled {
    Done,
    /// The tasks undid everything that was staged. As in lint-staged, it stays that way, so that the
    /// user is not stuck with the same formatting-only commit.
    Empty,
    /// Some hidden edits overlap what is on disk now.
    Conflict(RecoveryInfo),
}

/// Files whose hidden edits cannot come back.
pub(super) struct Conflicts {
    pub(super) tracked: Vec<String>,
    pub(super) untracked: Vec<String>,
}

/// How the hidden edits of the files that tasks changed come back.
pub(super) struct HiddenMerge<'a> {
    pub(super) files: Vec<MergedFile>,
    pub(super) conflicted: Vec<String>,
    /// The changed files, except those whose hidden version is restored as it was.
    pub(super) settled: HashSet<&'a str>,
}

/// Patch of the conflicting unstaged changes after a rollback, in the worktree's `git_dir`.
pub(crate) const CONFLICT_PATCH_FILE_NAME: &str = "staged-unstaged.patch";

/// Patch of conflicting unstaged changes kept inside a preserved run directory.
const RUN_PATCH_FILE_NAME: &str = "unstaged-conflict.patch";

/// A 3-way merge result to write back: path, merged content, and executable bit.
type MergedFile = (String, Vec<u8>, bool);

impl GitSession {
    /// Keep what the tasks changed: stage it, and merge the hidden edits back into the files.
    ///
    /// A conflict is a hidden edit that overlaps a change of a task. The edit is then in a patch.
    pub(crate) fn settle(
        &mut self,
        changes: &TaskChanges,
        staging: Option<&Staging<'_>>,
        on_conflict: OnConflict,
    ) -> Result<Settled, GitError> {
        // Also the files that are not part of the commit: a task can change them too.
        let files = changes.files();
        let merge = self.merge_hidden_changes(&files)?;
        let mut conflicts = Conflicts {
            tracked: merge.conflicted,
            untracked: self.collided_hidden_untracked(),
        };
        // An error before this point, or while writing the patch, leaves everything to the rollback.
        let mut patch = self.write_patch(&conflicts, on_conflict)?;
        if on_conflict == OnConflict::Stop
            && let Some(patch) = patch
        {
            let recovery = self.recovery(patch, conflicts, on_conflict);
            return Ok(Settled::Conflict(recovery));
        }

        if let Some(staging) = staging {
            self.stage(changes, staging.targeted)?;
        }
        self.write_merged(merge.files)?;
        // The index is final now, so look at it while the other files are restored.
        let looks = staging.is_some_and(|staging| staging.refuses_empty) && patch.is_none();
        let (restored, is_empty) = thread::scope(|scope| {
            let is_empty = looks.then(|| scope.spawn(|| self.is_staged_diff_empty()));
            let restored = self.restore_untouched_unstaged(&merge.settled);
            (restored, is_empty.map(join_scoped))
        });
        restored?;

        // Something can appear in the place of a file since the first look, for example because of a
        // `post-index-change` hook.
        let late = self.restore_hidden_untracked_no_overwrite()?;
        let is_new = |path: &String| !conflicts.untracked.contains(path);
        let late: Vec<String> = late.into_iter().filter(is_new).collect();
        if !late.is_empty() {
            conflicts.untracked.extend(late);
            patch = self.write_patch(&conflicts, on_conflict)?;
        }
        if let Some(patch) = patch {
            let recovery = self.recovery(patch, conflicts, on_conflict);
            if on_conflict == OnConflict::Keep {
                self.keep_backup();
            }
            return Ok(Settled::Conflict(recovery));
        }

        // Git would commit an empty index now.
        if staging.is_some()
            && let Err(error) = self.check_index()
        {
            if on_conflict == OnConflict::Keep {
                // All edits are back. A second merge would find them in the files, and fail.
                self.discard_backup();
            }
            return Err(error);
        }
        self.clear_hidden();
        // After an error here, the backup is still needed.
        let is_empty = is_empty.transpose()?.unwrap_or(false);
        self.discard_backup();
        Ok(if is_empty {
            Settled::Empty
        } else {
            Settled::Done
        })
    }

    /// Write the hidden edits that cannot come back to a patch. `None` without conflicts.
    pub(super) fn write_patch(
        &self,
        conflicts: &Conflicts,
        on_conflict: OnConflict,
    ) -> Result<Option<PathBuf>, GitError> {
        let Conflicts { tracked, untracked } = conflicts;
        let Some(backup) = self.backup() else {
            return Ok(None);
        };
        if tracked.is_empty() && untracked.is_empty() {
            return Ok(None);
        }
        // The patch has to exist when the caller reports it (vite-plus#3356). After a rollback, it is
        // all that is left, so it goes to one fixed path per worktree that the next conflict
        // overwrites. The run lock serializes writers. Otherwise it stays next to the backup, where
        // no later run overwrites it.
        let patch = match on_conflict {
            OnConflict::Stop => self.snapshot.git_dir.join(CONFLICT_PATCH_FILE_NAME),
            OnConflict::Keep => backup.run_dir.join(RUN_PATCH_FILE_NAME),
        };
        let edits = (
            backup.orig_index_tree.as_str(),
            backup.orig_worktree_tree.as_str(),
            tracked.as_slice(),
        );
        let hidden_files = backup
            .orig_untracked_tree
            .as_deref()
            .map(|tree| (empty_tree_for(tree), tree, untracked.as_slice()));
        let diffs: Vec<_> = iter::once(edits).chain(hidden_files).collect();
        write_conflict_patch(&self.git, &patch, &diffs)?;
        Ok(Some(patch))
    }

    /// What the user needs after a conflict. Nothing is left of the backup when the run is undone.
    pub(super) fn recovery(
        &self,
        patch: PathBuf,
        conflicts: Conflicts,
        on_conflict: OnConflict,
    ) -> RecoveryInfo {
        let kept = self.backup().filter(|_| on_conflict == OnConflict::Keep);
        let backup = kept.map(|backup| {
            let backup_ref = backup
                .backup_ref
                .as_ref()
                .zip(backup.backup_commit.as_ref())
                .map(|(name, commit)| BackupRef {
                    name: name.clone(),
                    commit: commit.clone(),
                });
            PreservedBackup {
                dir: backup.run_dir.clone(),
                stash_compatible: backup.stash_compatible && backup_ref.is_some(),
                backup_ref,
            }
        });
        RecoveryInfo {
            patch_path: Some(patch),
            // Set to `true` only after `session.undo()` succeeds so an error during rollback
            // never reports a failed restore as completed.
            restored: false,
            backup,
            conflicted_files: [conflicts.tracked, conflicts.untracked].concat(),
        }
    }

    /// 3-way merge the hidden unstaged edits of the `changed` files that were hidden into the
    /// tasks' versions.
    pub(super) fn merge_hidden_changes<'a>(
        &self,
        changed: &'a [String],
    ) -> Result<HiddenMerge<'a>, GitError> {
        let mut merge = HiddenMerge {
            files: Vec::new(),
            conflicted: Vec::new(),
            settled: changed.iter().map(String::as_str).collect(),
        };
        let Some(backup) = self.backup() else {
            return Ok(merge);
        };
        let hidden: HashSet<&str> = self.hidden_paths().iter().map(String::as_str).collect();
        let deleted: HashSet<&str> = self
            .snapshot
            .status
            .worktree_deleted
            .iter()
            .map(String::as_str)
            .collect();
        let merge_paths: Vec<&str> = changed
            .iter()
            .map(String::as_str)
            .filter(|path| hidden.contains(path))
            .collect();
        if merge_paths.is_empty() {
            return Ok(merge);
        }

        let merge_dir = backup.run_dir.join("merge");
        fs::create_dir_all(&merge_dir)?;

        let merge_results = merge_partial_files(&PartialMergeBatch {
            git: &self.git,
            repo_root: &self.snapshot.repo_root,
            merge_dir: &merge_dir,
            base_index: &backup.base_index,
            backup_index: &backup.backup_index,
            orig_index_tree: &backup.orig_index_tree,
            orig_worktree_tree: &backup.orig_worktree_tree,
            paths: &merge_paths,
            worktree_deleted: &deleted,
        })?;

        for (path, outcome) in merge_paths.into_iter().zip(merge_results) {
            match outcome {
                MergeFileResult::Clean { bytes, executable } => {
                    merge.files.push((path.to_owned(), bytes, executable));
                }
                MergeFileResult::Unchanged => {
                    merge.settled.remove(path);
                }
                MergeFileResult::Conflict => merge.conflicted.push(path.to_owned()),
            }
        }
        Ok(merge)
    }

    pub(super) fn write_merged(&self, merged: Vec<MergedFile>) -> Result<(), GitError> {
        for (path, bytes, executable) in merged {
            let abs = self.snapshot.repo_root.join(&path);
            fs::write(&abs, bytes)?;
            apply_executable_bit(&abs, executable);
        }
        Ok(())
    }

    fn restore_untouched_unstaged(&self, skip: &HashSet<&str>) -> Result<(), GitError> {
        let Some(backup) = self.backup() else {
            return Ok(());
        };
        let hidden_paths = self.hidden_paths();
        let deleted_set: HashSet<&str> = self
            .snapshot
            .status
            .worktree_deleted
            .iter()
            .map(String::as_str)
            .collect();
        let to_restore: Vec<&str> = hidden_paths
            .iter()
            .map(String::as_str)
            .filter(|p| !skip.contains(p) && !deleted_set.contains(p))
            .collect();

        if !to_restore.is_empty() {
            let backup_git = self.git.with_index(&backup.backup_index);
            let stdin = encode_nul_paths(to_restore);
            backup_git.run_locked(CHECK_OUT, &stdin, &self.lock)?;
        }

        let hidden_set: HashSet<&str> = hidden_paths.iter().map(String::as_str).collect();
        for del in &self.snapshot.status.worktree_deleted {
            if hidden_set.contains(del.as_str()) && !skip.contains(del.as_str()) {
                remove_worktree_deleted_safe(&self.snapshot.repo_root, del);
            }
        }
        Ok(())
    }

    fn collided_hidden_untracked(&self) -> Vec<String> {
        let Some(hidden) = self.hidden() else {
            return Vec::new();
        };
        hidden
            .untracked
            .iter()
            .filter(|entry| {
                is_untracked_path_obstructed(&self.snapshot.repo_root, &entry.repo_path)
            })
            .map(|entry| entry.repo_path.clone())
            .collect()
    }

    /// Restore every vaulted untracked file without overwriting any existing entry or obstructing
    /// ancestor. Entries that could not be restored remain in `hidden.untracked` (and in
    /// `<run_dir>/untracked-vault/`) and their repo-relative paths are returned as collisions.
    fn restore_hidden_untracked_no_overwrite(&mut self) -> Result<Vec<String>, GitError> {
        let repo_root = self.snapshot.repo_root.clone();
        let Some(hidden) = self.hidden_mut() else {
            return Ok(Vec::new());
        };
        if hidden.untracked.is_empty() {
            return Ok(Vec::new());
        }
        let mut remaining = Vec::new();
        let mut collided = Vec::new();
        let entries = std::mem::take(&mut hidden.untracked);
        let mut iter = entries.into_iter();
        while let Some(entry) = iter.next() {
            match restore_vaulted_no_overwrite(&repo_root, &entry, false) {
                Ok(RestoreStatus::Restored) => {}
                Ok(RestoreStatus::Collided) => {
                    collided.push(entry.repo_path.clone());
                    remaining.push(entry);
                }
                Err(err) => {
                    remaining.push(entry);
                    remaining.extend(iter);
                    hidden.untracked = remaining;
                    return Err(err.into());
                }
            }
        }
        hidden.untracked = remaining;
        Ok(collided)
    }
}

fn empty_tree_for(oid: &str) -> &'static str {
    if oid.len() == 64 {
        EMPTY_TREE_OID_SHA256
    } else {
        EMPTY_TREE_OID_SHA1
    }
}

#[cfg(unix)]
pub(super) fn apply_executable_bit(path: &std::path::Path, executable: bool) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        let mode = perms.mode();
        let new_mode = if executable {
            mode | 0o111
        } else {
            mode & !0o111
        };
        if new_mode != mode {
            perms.set_mode(new_mode);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

#[cfg(not(unix))]
pub(super) fn apply_executable_bit(_path: &std::path::Path, _executable: bool) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Git;
    use crate::git::inspect::{RepoLock, inspect_staged, resolve_repo_paths};
    use crate::{CancelToken, HideMode, RunOptions};

    #[test]
    fn no_overwrite_restore_error_preserves_all_subsequent_vaulted_entries() {
        let dir = std::env::temp_dir().join(format!("staged-vault-err-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let git = Git::new(&dir);
        git.run(&["init", "-b", "main"]).unwrap();
        git.run(&["config", "user.name", "Test"]).unwrap();
        git.run(&["config", "user.email", "t@e.com"]).unwrap();
        fs::write(dir.join("a.ts"), "base\n").unwrap();
        git.run(&["add", "a.ts"]).unwrap();
        git.run(&["commit", "-m", "init"]).unwrap();

        fs::write(dir.join("a.ts"), "staged\n").unwrap();
        git.run(&["add", "a.ts"]).unwrap();
        fs::write(dir.join("first.txt"), "first\n").unwrap();
        fs::write(dir.join("second.txt"), "second\n").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/third.txt"), "third\n").unwrap();

        let (repo_root, git_dir) = resolve_repo_paths(&dir).unwrap();
        let snap = inspect_staged(repo_root, git_dir, &dir, None, true, true, false).unwrap();
        let lock = RepoLock::acquire(&snap.git_dir).unwrap();
        let options = RunOptions::new(&dir).with_hide(HideMode::All);
        let mut session = GitSession::begin(snap, lock, &options, &CancelToken::new());
        session.create_backup().unwrap();
        session.hide_unstaged(false, true).unwrap();
        assert_eq!(session.hidden().unwrap().untracked.len(), 3);

        // Inject an unexpected I/O error on the first vaulted entry by pointing its vault path
        // to a missing file (NotFound is not an obstruction error, so restore returns Err).
        let saved_vault_path = session.hidden().unwrap().untracked[0].vault_path.clone();
        session.hidden_mut().unwrap().untracked[0].vault_path = dir.join("missing-vault-entry");
        let err = session.restore_hidden_untracked_no_overwrite();
        assert!(err.is_err(), "expected unexpected I/O error to surface");

        // All 3 entries (failed entry + both subsequent unprocessed entries) MUST still be
        // preserved in `hidden.untracked` so rollback restores every single one.
        assert_eq!(session.hidden().unwrap().untracked.len(), 3);
        session.hidden_mut().unwrap().untracked[0].vault_path = saved_vault_path;
        session.undo().unwrap();
        drop(session);

        assert_eq!(
            fs::read_to_string(dir.join("first.txt")).unwrap(),
            "first\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("second.txt")).unwrap(),
            "second\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("sub/third.txt")).unwrap(),
            "third\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
