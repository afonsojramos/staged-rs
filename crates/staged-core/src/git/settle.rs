//! Ends a run that keeps the changes of the tasks: stages them, and merges hidden edits back.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::PathBuf;
use std::thread;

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

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoveryInfo {
    /// Guaranteed to remain on disk when `Some` (never deleted before reporting).
    pub patch_path: Option<PathBuf>,
    pub backup_ref: Option<String>,
    /// Commit the backup ref pointed at when the run created it. Still valid for recovery if the
    /// ref is later deleted or repointed.
    pub backup_commit: Option<String>,
    /// `git stash apply --index <backup>` restores the pre-run index and working tree onto a
    /// clean checkout of the same `HEAD`. False for initial commits, which have no `HEAD`.
    pub stash_compatible: bool,
    /// The run already restored the original index and working tree; the backup is only a
    /// safety copy. False when `revert` is off and conflicted files keep the task's version.
    pub restored: bool,
    /// Run directory kept with the backup (backup index and scratch files). Delete it together
    /// with `backup_ref` after recovering.
    pub backup_dir: Option<PathBuf>,
    pub conflicted_files: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct ApplyOptions {
    pub fail_on_changes: bool,
    /// See [`RunOptions::fail_on_staged_changes`](crate::RunOptions::fail_on_staged_changes).
    pub fail_on_staged_changes: bool,
    pub allow_empty: bool,
    pub revert_on_error: bool,
    pub stage_changes: bool,
}

#[derive(Debug)]
pub enum ApplyOutcome {
    Clean {
        modified_files: Vec<String>,
    },
    FailedOnChanges {
        modified_files: Vec<String>,
        /// Set when the task changes stay in the working tree and some of them overlap hidden
        /// unstaged edits, which then live only in the kept backup.
        recovery: Option<RecoveryInfo>,
    },
    EmptyCommit {
        modified_files: Vec<String>,
    },
    Conflict(RecoveryInfo),
}

/// How the hidden edits of the files that tasks changed come back.
struct HiddenMerge<'a> {
    files: Vec<MergedFile>,
    conflicted: Vec<String>,
    /// The changed files, except those whose hidden version is restored as it was.
    settled: HashSet<&'a str>,
}

/// Patch of the conflicting unstaged changes after a rollback, in the worktree's `git_dir`.
pub const CONFLICT_PATCH_FILE_NAME: &str = "staged-unstaged.patch";

/// Patch of conflicting unstaged changes kept inside a preserved run directory.
const RUN_PATCH_FILE_NAME: &str = "unstaged-conflict.patch";

/// A 3-way merge result to write back: path, merged content, and executable bit.
type MergedFile = (String, Vec<u8>, bool);

impl GitSession {
    /// Phase 5: Stage the tasks' changes, 3-way merge the hidden files they changed, and restore
    /// untouched hidden edits. When `opts.stage_changes` is `false`, checks `--fail-on-changes`
    /// without mutating the Git index.
    pub fn apply_and_merge(
        &mut self,
        targeted_files: &BTreeSet<String>,
        opts: ApplyOptions,
    ) -> Result<ApplyOutcome, GitError> {
        let ApplyOptions {
            fail_on_changes,
            fail_on_staged_changes,
            allow_empty,
            revert_on_error,
            stage_changes,
        } = opts;
        // lint-staged stages every tracked file a task changes, not only the matched ones, so
        // generated files and lockfiles join the commit. For `git commit <paths>` it stages
        // only matched files, because the other paths are not part of that commit.
        let by_tasks = self.task_changes()?;
        self.tasks_changed_nothing = Some(by_tasks.is_empty());
        let changed = by_tasks.files();
        let modified = self.part_of_commit(&changed, targeted_files);

        if fail_on_changes {
            let failed_on = if fail_on_staged_changes {
                merge_unique_paths(&by_tasks.unstaged, &by_tasks.index)
            } else {
                self.part_of_commit(&by_tasks.unstaged, targeted_files)
            };
            if !failed_on.is_empty() {
                let recovery = if revert_on_error && self.stash_enabled {
                    self.rollback(false)?;
                    None
                } else {
                    self.keep_changes(&changed)?
                };
                return Ok(ApplyOutcome::FailedOnChanges {
                    modified_files: failed_on,
                    recovery,
                });
            }
        }

        // Never mutate the index. If a direct caller hid changes before passing
        // `stage_changes = false`, still restore hidden edits instead of discarding the vault.
        if !stage_changes {
            if self.hidden {
                if let Some(recovery) = self.keep_changes(&changed)? {
                    return Ok(ApplyOutcome::Conflict(recovery));
                }
            } else {
                self.cleanup_artifacts(false);
            }
            return Ok(ApplyOutcome::Clean {
                modified_files: modified,
            });
        }

        // No hidden files to merge: stage the changed files directly.
        if !self.hidden {
            self.stage(&by_tasks, targeted_files)?;
            if !allow_empty && self.is_staged_diff_empty()? {
                // Like lint-staged, keep the formatter's revert staged so the user is not stuck
                // re-committing the same formatting-only diff, and clean up the backup.
                self.cleanup_artifacts(false);
                return Ok(ApplyOutcome::EmptyCommit {
                    modified_files: modified,
                });
            }
            self.cleanup_artifacts(false);
            return Ok(ApplyOutcome::Clean {
                modified_files: modified,
            });
        }

        // Also the files that are not part of the commit: a task can change them too.
        let HiddenMerge {
            files: merged_outputs,
            conflicted: conflicted_tracked,
            settled,
        } = self.merge_hidden_changes(&changed)?;
        let pre_collided_untracked = self.collided_hidden_untracked();
        let can_rollback = revert_on_error && self.stash_enabled;
        let hidden_set: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        let deleted_set: HashSet<&str> = self
            .snapshot
            .status
            .worktree_deleted
            .iter()
            .map(String::as_str)
            .collect();

        if !conflicted_tracked.is_empty() || !pre_collided_untracked.is_empty() {
            let (backup_ref, backup_commit, backup_dir, stash_compatible, orig_index, orig_wt) = {
                let backup = self
                    .backup
                    .as_ref()
                    .expect("backup must exist when hidden is true");
                (
                    backup.backup_ref.clone(),
                    backup.backup_commit.clone(),
                    backup.run_dir.clone(),
                    backup.stash_compatible,
                    backup.orig_index_tree.clone(),
                    backup.orig_worktree_tree.clone(),
                )
            };
            let orig_untracked_tree = self
                .backup
                .as_ref()
                .and_then(|b| b.orig_untracked_tree.clone());

            if can_rollback {
                let mut conflicted_files = conflicted_tracked.clone();
                conflicted_files.extend(pre_collided_untracked.iter().cloned());
                // The patch must still exist when the caller reports it (vite-plus#3356). After a
                // full rollback it is the only artifact left, so it goes to one fixed path per
                // worktree that the next conflict overwrites; the run lock serializes writers.
                let patch_destination = self.snapshot.git_dir.join(CONFLICT_PATCH_FILE_NAME);
                let untracked_diff = orig_untracked_tree.as_deref().and_then(|utree| {
                    (!pre_collided_untracked.is_empty()).then_some((
                        empty_tree_for(utree),
                        utree,
                        pre_collided_untracked.as_slice(),
                    ))
                });
                let patch_path = write_conflict_patch(
                    &self.git,
                    &patch_destination,
                    &orig_index,
                    &orig_wt,
                    &conflicted_tracked,
                    untracked_diff,
                )?;
                self.rollback(false)?;
                return Ok(ApplyOutcome::Conflict(RecoveryInfo {
                    patch_path: Some(patch_path),
                    backup_ref: None,
                    backup_commit: None,
                    stash_compatible,
                    restored: true,
                    backup_dir: None,
                    conflicted_files,
                }));
            }

            // Cannot/will not roll back (`--no-revert` or `--no-stash`): always write the recovery
            // patch to a unique per-run destination inside `backup_dir` and keep `backup_dir`
            // (including `untracked-vault/`) so repeated `--no-stash` conflicts never overwrite
            // earlier recovery data. Write the initial patch BEFORE mutating disk so a patch write
            // error still triggers Drop recovery.
            let patch_destination = backup_dir.join(RUN_PATCH_FILE_NAME);
            let initial_untracked_diff = orig_untracked_tree.as_deref().and_then(|utree| {
                (!pre_collided_untracked.is_empty()).then_some((
                    empty_tree_for(utree),
                    utree,
                    pre_collided_untracked.as_slice(),
                ))
            });
            let mut patch_path = write_conflict_patch(
                &self.git,
                &patch_destination,
                &orig_index,
                &orig_wt,
                &conflicted_tracked,
                initial_untracked_diff,
            )?;

            self.stage(&by_tasks, targeted_files)?;
            self.write_merged(merged_outputs)?;
            self.restore_untouched_unstaged(&settled)?;
            let actual_collided_untracked = self.restore_hidden_untracked_no_overwrite()?;

            let all_collided_untracked =
                merge_unique_paths(&pre_collided_untracked, &actual_collided_untracked);
            if all_collided_untracked != pre_collided_untracked {
                let updated_untracked_diff = orig_untracked_tree.as_deref().and_then(|utree| {
                    (!all_collided_untracked.is_empty()).then_some((
                        empty_tree_for(utree),
                        utree,
                        all_collided_untracked.as_slice(),
                    ))
                });
                patch_path = write_conflict_patch(
                    &self.git,
                    &patch_destination,
                    &orig_index,
                    &orig_wt,
                    &conflicted_tracked,
                    updated_untracked_diff,
                )?;
            }

            let mut conflicted_files = conflicted_tracked;
            conflicted_files.extend(all_collided_untracked);
            self.hidden = false;

            let recovery = RecoveryInfo {
                patch_path: Some(patch_path),
                backup_ref,
                backup_commit,
                stash_compatible,
                restored: false,
                backup_dir: Some(backup_dir),
                conflicted_files,
            };
            self.cleanup_artifacts(true);
            return Ok(ApplyOutcome::Conflict(recovery));
        }

        // 1. Stage `ours` (staged content + task changes) for every changed file.
        self.stage(&by_tasks, targeted_files)?;

        // 2. Write 3-way merged bytes back to working tree so unstaged edits return cleanly,
        // preserving any unstaged executable-bit change from Theirs (B).
        self.write_merged(merged_outputs)?;

        // 3. Restore all hidden unstaged tracked files that needed no merge from backup.index (B).
        let untouched_restore: Vec<&str> = self
            .hidden_paths
            .iter()
            .map(String::as_str)
            .filter(|p| !settled.contains(p) && !deleted_set.contains(p))
            .collect();

        // The index is final after step 1, so check for an empty commit (step 5) while the
        // working tree is restored from the separate backup index.
        let (restored, staged_diff_empty) = thread::scope(|scope| {
            let empty = (!allow_empty).then(|| scope.spawn(|| self.is_staged_diff_empty()));
            let restored = if untouched_restore.is_empty() {
                Ok(())
            } else {
                let backup_index = &self
                    .backup
                    .as_ref()
                    .expect("backup must exist when hidden is true")
                    .backup_index;
                let backup_git = self.git.with_index(backup_index);
                let stdin = encode_nul_paths(untouched_restore);
                backup_git.run_locked(CHECK_OUT, &stdin, &self.lock)
            };
            (restored, empty.map(join_scoped))
        });
        restored?;

        for del in &self.snapshot.status.worktree_deleted {
            if hidden_set.contains(del.as_str()) && !settled.contains(del.as_str()) {
                remove_worktree_deleted_safe(&self.snapshot.repo_root, del);
            }
        }

        // 4. Restore vaulted untracked files without overwriting existing entries. A file created
        //    during `stage_paths` (e.g. via a `post-index-change` hook) surfaces here as a late
        //    collision instead of silently discarding the original.
        let late_collided = self.restore_hidden_untracked_no_overwrite()?;
        if !late_collided.is_empty() {
            let (
                backup_ref,
                backup_commit,
                backup_dir,
                stash_compatible,
                orig_index,
                orig_wt,
                orig_untracked_tree,
            ) = {
                let backup = self
                    .backup
                    .as_ref()
                    .expect("backup must exist when hidden is true");
                (
                    backup.backup_ref.clone(),
                    backup.backup_commit.clone(),
                    backup.run_dir.clone(),
                    backup.stash_compatible,
                    backup.orig_index_tree.clone(),
                    backup.orig_worktree_tree.clone(),
                    backup.orig_untracked_tree.clone(),
                )
            };
            let untracked_diff = orig_untracked_tree
                .as_deref()
                .map(|utree| (empty_tree_for(utree), utree, late_collided.as_slice()));

            if can_rollback {
                let patch_destination = self.snapshot.git_dir.join(CONFLICT_PATCH_FILE_NAME);
                let patch_path = write_conflict_patch(
                    &self.git,
                    &patch_destination,
                    &orig_index,
                    &orig_wt,
                    &[],
                    untracked_diff,
                )?;
                self.rollback(false)?;
                return Ok(ApplyOutcome::Conflict(RecoveryInfo {
                    patch_path: Some(patch_path),
                    backup_ref: None,
                    backup_commit: None,
                    stash_compatible,
                    restored: true,
                    backup_dir: None,
                    conflicted_files: late_collided,
                }));
            }

            let patch_destination = backup_dir.join(RUN_PATCH_FILE_NAME);
            let patch_path = write_conflict_patch(
                &self.git,
                &patch_destination,
                &orig_index,
                &orig_wt,
                &[],
                untracked_diff,
            )?;
            self.hidden = false;
            let recovery = RecoveryInfo {
                patch_path: Some(patch_path),
                backup_ref,
                backup_commit,
                stash_compatible,
                restored: false,
                backup_dir: Some(backup_dir),
                conflicted_files: late_collided,
            };
            self.cleanup_artifacts(true);
            return Ok(ApplyOutcome::Conflict(recovery));
        }

        self.hidden = false;

        // 5. Reject empty commits unless `allow_empty` is enabled. Like lint-staged, do not roll
        // back: the staged diff is already empty and unstaged edits are back in the working tree.
        if staged_diff_empty.transpose()?.unwrap_or(false) {
            self.cleanup_artifacts(false);
            return Ok(ApplyOutcome::EmptyCommit {
                modified_files: modified,
            });
        }

        self.cleanup_artifacts(false);
        Ok(ApplyOutcome::Clean {
            modified_files: modified,
        })
    }

    /// Stage changes made by tasks that ran before a failure when rollback is disabled
    /// (`--no-stash` or `--no-revert`), then merge back any hidden unstaged edits (matching
    /// `lint-staged`'s `updateIndex` + `restoreUnstagedChanges`).
    pub fn apply_after_task_failure(
        &mut self,
        targeted_files: &BTreeSet<String>,
    ) -> Result<(Vec<String>, Option<RecoveryInfo>), GitError> {
        let by_tasks = self.task_changes()?;
        let changed = by_tasks.files();
        let modified = self.part_of_commit(&changed, targeted_files);
        self.stage(&by_tasks, targeted_files)?;
        let recovery = self.keep_changes(&changed)?;
        Ok((modified, recovery))
    }

    /// End a run without reverting (`--no-revert`, or `--fail-on-changes` without `--revert`):
    /// leave the task changes in the working tree, unstaged, and give back the hidden unstaged
    /// edits, merged into the files that tasks changed. Where an edit overlaps a task change,
    /// the task's version stays and the returned recovery info names the kept backup.
    pub fn keep_task_changes(&mut self) -> Result<Option<RecoveryInfo>, GitError> {
        let changed = if self.hidden {
            self.task_changes()?.files()
        } else {
            Vec::new()
        };
        self.keep_changes(&changed)
    }

    fn keep_changes(&mut self, changed: &[String]) -> Result<Option<RecoveryInfo>, GitError> {
        if !self.hidden || self.backup.is_none() {
            self.hidden = false;
            self.cleanup_artifacts(false);
            return Ok(None);
        }
        let HiddenMerge {
            files: merged,
            conflicted: conflicted_tracked,
            settled,
        } = self.merge_hidden_changes(changed)?;
        let pre_collided_untracked = self.collided_hidden_untracked();

        let (
            backup_ref,
            backup_commit,
            backup_dir,
            stash_compatible,
            orig_index,
            orig_wt,
            orig_untracked_tree,
        ) = {
            let backup = self.backup.as_ref().expect("checked above");
            (
                backup.backup_ref.clone(),
                backup.backup_commit.clone(),
                backup.run_dir.clone(),
                backup.stash_compatible,
                backup.orig_index_tree.clone(),
                backup.orig_worktree_tree.clone(),
                backup.orig_untracked_tree.clone(),
            )
        };
        let patch_destination = backup_dir.join(RUN_PATCH_FILE_NAME);

        // Write the initial conflict patch BEFORE writing merged files or clearing `self.hidden`:
        // if writing the patch fails, `Drop` still sees `self.hidden == true` and recovers.
        let mut patch_path = if !conflicted_tracked.is_empty() || !pre_collided_untracked.is_empty()
        {
            let untracked_diff = orig_untracked_tree.as_deref().and_then(|utree| {
                (!pre_collided_untracked.is_empty()).then_some((
                    empty_tree_for(utree),
                    utree,
                    pre_collided_untracked.as_slice(),
                ))
            });
            Some(write_conflict_patch(
                &self.git,
                &patch_destination,
                &orig_index,
                &orig_wt,
                &conflicted_tracked,
                untracked_diff,
            )?)
        } else {
            None
        };

        self.write_merged(merged)?;
        self.restore_untouched_unstaged(&settled)?;
        let actual_collided_untracked = self.restore_hidden_untracked_no_overwrite()?;

        let all_collided_untracked =
            merge_unique_paths(&pre_collided_untracked, &actual_collided_untracked);
        if !all_collided_untracked.is_empty()
            && (patch_path.is_none() || all_collided_untracked != pre_collided_untracked)
        {
            let untracked_diff = orig_untracked_tree.as_deref().map(|utree| {
                (
                    empty_tree_for(utree),
                    utree,
                    all_collided_untracked.as_slice(),
                )
            });
            patch_path = Some(write_conflict_patch(
                &self.git,
                &patch_destination,
                &orig_index,
                &orig_wt,
                &conflicted_tracked,
                untracked_diff,
            )?);
        }

        self.hidden = false;

        let mut conflicted = conflicted_tracked;
        conflicted.extend(all_collided_untracked);
        if conflicted.is_empty() {
            self.cleanup_artifacts(false);
            Ok(None)
        } else {
            let info = RecoveryInfo {
                patch_path,
                backup_ref,
                backup_commit,
                stash_compatible,
                restored: false,
                backup_dir: Some(backup_dir),
                conflicted_files: conflicted,
            };
            self.cleanup_artifacts(true);
            Ok(Some(info))
        }
    }

    /// 3-way merge the hidden unstaged edits of the `changed` files that were hidden into the
    /// tasks' versions.
    fn merge_hidden_changes<'a>(&self, changed: &'a [String]) -> Result<HiddenMerge<'a>, GitError> {
        let mut merge = HiddenMerge {
            files: Vec::new(),
            conflicted: Vec::new(),
            settled: changed.iter().map(String::as_str).collect(),
        };
        let Some(backup) = self.backup.as_ref() else {
            return Ok(merge);
        };
        let hidden: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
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

    fn write_merged(&self, merged: Vec<MergedFile>) -> Result<(), GitError> {
        for (path, bytes, executable) in merged {
            let abs = self.snapshot.repo_root.join(&path);
            fs::write(&abs, bytes)?;
            apply_executable_bit(&abs, executable);
        }
        Ok(())
    }

    fn restore_untouched_unstaged(&self, skip: &HashSet<&str>) -> Result<(), GitError> {
        let Some(ref backup) = self.backup else {
            return Ok(());
        };
        let deleted_set: HashSet<&str> = self
            .snapshot
            .status
            .worktree_deleted
            .iter()
            .map(String::as_str)
            .collect();
        let to_restore: Vec<&str> = self
            .hidden_paths
            .iter()
            .map(String::as_str)
            .filter(|p| !skip.contains(p) && !deleted_set.contains(p))
            .collect();

        if !to_restore.is_empty() {
            let backup_git = self.git.with_index(&backup.backup_index);
            let stdin = encode_nul_paths(to_restore);
            backup_git.run_locked(CHECK_OUT, &stdin, &self.lock)?;
        }

        let hidden_set: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        for del in &self.snapshot.status.worktree_deleted {
            if hidden_set.contains(del.as_str()) && !skip.contains(del.as_str()) {
                remove_worktree_deleted_safe(&self.snapshot.repo_root, del);
            }
        }
        Ok(())
    }

    fn collided_hidden_untracked(&self) -> Vec<String> {
        self.hidden_untracked
            .iter()
            .filter(|entry| {
                is_untracked_path_obstructed(&self.snapshot.repo_root, &entry.repo_path)
            })
            .map(|entry| entry.repo_path.clone())
            .collect()
    }

    /// Restore every vaulted untracked file without overwriting any existing entry or obstructing
    /// ancestor. Entries that could not be restored remain in `self.hidden_untracked` (and in
    /// `<run_dir>/untracked-vault/`) and their repo-relative paths are returned as collisions.
    fn restore_hidden_untracked_no_overwrite(&mut self) -> Result<Vec<String>, GitError> {
        if self.hidden_untracked.is_empty() {
            return Ok(Vec::new());
        }
        let mut remaining = Vec::new();
        let mut collided = Vec::new();
        let entries = std::mem::take(&mut self.hidden_untracked);
        let mut iter = entries.into_iter();
        while let Some(entry) = iter.next() {
            match restore_vaulted_no_overwrite(&self.snapshot.repo_root, &entry) {
                Ok(RestoreStatus::Restored) => {}
                Ok(RestoreStatus::Collided) => {
                    collided.push(entry.repo_path.clone());
                    remaining.push(entry);
                }
                Err(err) => {
                    remaining.push(entry);
                    remaining.extend(iter);
                    self.hidden_untracked = remaining;
                    return Err(err.into());
                }
            }
        }
        self.hidden_untracked = remaining;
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

fn merge_unique_paths(first: &[String], second: &[String]) -> Vec<String> {
    let mut out = first.to_vec();
    for path in second {
        if !out.contains(path) {
            out.push(path.clone());
        }
    }
    out
}

#[cfg(unix)]
fn apply_executable_bit(path: &std::path::Path, executable: bool) {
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
fn apply_executable_bit(_path: &std::path::Path, _executable: bool) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Git;
    use crate::git::inspect::{RepoLock, inspect_staged, resolve_repo_paths};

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
        let snap = inspect_staged(repo_root, git_dir, &dir, None, true).unwrap();
        let lock = RepoLock::acquire(&snap.git_dir).unwrap();
        let mut session = GitSession::begin(snap, lock, true).with_hide_untracked(true);
        session.create_backup().unwrap();
        session.hide_unstaged(false, true).unwrap();
        assert_eq!(session.hidden_untracked.len(), 3);

        // Inject an unexpected I/O error on the first vaulted entry by pointing its vault path
        // to a missing file (NotFound is not an obstruction error, so restore returns Err).
        let saved_vault_path = session.hidden_untracked[0].vault_path.clone();
        session.hidden_untracked[0].vault_path = dir.join("missing-vault-entry");
        let err = session.restore_hidden_untracked_no_overwrite();
        assert!(err.is_err(), "expected unexpected I/O error to surface");

        // All 3 entries (failed entry + both subsequent unprocessed entries) MUST still be
        // preserved in `session.hidden_untracked` so rollback restores every single one.
        assert_eq!(session.hidden_untracked.len(), 3);
        session.hidden_untracked[0].vault_path = saved_vault_path;
        session.rollback(false).unwrap();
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
