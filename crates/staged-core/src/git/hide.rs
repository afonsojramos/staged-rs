//! Hides unstaged changes, so that tasks see only what is staged.

use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use super::inspect::RepoSnapshot;
use super::session::GitSession;
use super::vault::{
    RawEntryFingerprint, UNTRACKED_VAULT_DIR_NAME, VaultedFile, move_entry_to_vault,
    prune_empty_parents, raw_entry_fingerprint,
};
use super::{CHECK_OUT, GitError, encode_nul_paths};
use crate::HideMode;

impl GitSession {
    /// Phase 3: Check out exact staged snapshots for tracked files that have unstaged changes.
    /// When `hide_all_unstaged` is `true`, hides all `unstaged_tracked` files; when `false` and
    /// `hide_partially_staged` is `true`, hides only partially-staged files.
    /// Works even when `stash_enabled` is `false` (`--no-stash`), using an unpinned scratch
    /// snapshot so tasks still see only the staged hunks of partially-staged files.
    pub(crate) fn hide_unstaged(
        &mut self,
        hide_partially_staged: bool,
        hide_all_unstaged: bool,
    ) -> Result<usize, GitError> {
        let hide_tracked =
            hide_partially_staged || hide_all_unstaged || self.policy.include_untracked;
        if self.hidden.active || !hide_tracked {
            return Ok(0);
        }

        let paths_to_hide = self.tracked_paths_to_hide(hide_partially_staged, hide_all_unstaged);
        let untracked_to_hide: Vec<String> = if self.policy.include_untracked {
            self.snapshot.status.untracked_files.clone()
        } else {
            Vec::new()
        };

        let count = paths_to_hide.len() + untracked_to_hide.len();
        if count == 0 {
            return Ok(0);
        }

        // Check every tracked path for directory or ancestor obstructions BEFORE mutating anything,
        // so `checkout-index -f` can never delete a directory containing ignored files.
        for rel in &paths_to_hide {
            check_tracked_hide_safe(&self.snapshot.repo_root, rel)?;
        }

        self.create_backup()?;

        // Verify every untracked file still matches its backup fingerprint BEFORE mutating any
        // tracked or untracked file, so a save made between `create_backup` and `hide_unstaged`
        // (e.g. during `Event::BackupCreated`) is never silently discarded.
        let planned_untracked: Vec<(String, RawEntryFingerprint)> = if untracked_to_hide.is_empty()
        {
            Vec::new()
        } else {
            let backup = self
                .backup
                .as_ref()
                .expect("backup must exist before hiding");
            let mut planned = Vec::with_capacity(untracked_to_hide.len());
            for rel in &untracked_to_hide {
                let Some(expected) = backup.untracked_fingerprints.get(rel) else {
                    // File was already absent when backup ran; nothing to hide.
                    continue;
                };
                let abs = self.snapshot.repo_root.join(rel);
                if raw_entry_fingerprint(&abs)?.as_ref() != Some(expected) {
                    return Err(GitError::ConcurrentModification { path: rel.clone() });
                }
                planned.push((rel.clone(), expected.clone()));
            }
            planned
        };

        if !paths_to_hide.is_empty() || !planned_untracked.is_empty() {
            let untracked = planned_untracked
                .iter()
                .map(|(rel, _)| rel.clone())
                .collect();
            self.record_edits_at_risk(paths_to_hide.clone(), untracked)?;
        }

        if !paths_to_hide.is_empty() {
            self.hidden.paths.clone_from(&paths_to_hide);
            // Mark hidden BEFORE mutating tracked files so a midway checkout-index error still
            // triggers atomic rollback in Drop instead of deleting the backup.
            self.worktree_touched = true;
            self.hidden.active = true;
            let stdin = encode_nul_paths(paths_to_hide.iter().map(String::as_str));
            self.git.run_locked(CHECK_OUT, &stdin, &self.lock)?;
        }

        if !planned_untracked.is_empty() {
            let backup = self
                .backup
                .as_ref()
                .expect("backup must exist before vaulting");
            let vault_dir = backup.run_dir.join(UNTRACKED_VAULT_DIR_NAME);
            fs::create_dir_all(&vault_dir)?;
            // For people who look into the vault of an interrupted run.
            let copies: Vec<String> = backup
                .kept_copies
                .iter()
                .map(|copy| copy.repo_path.clone())
                .collect();
            let moved = planned_untracked.iter().map(|(rel, _)| rel);
            let mut manifest = String::new();
            for (idx, rel) in copies.iter().chain(moved).enumerate() {
                let _ = writeln!(manifest, "{idx}\t{rel}");
            }
            let _ = fs::write(vault_dir.join("manifest.txt"), manifest);
            for (idx, (rel, expected)) in (copies.len()..).zip(planned_untracked) {
                let abs = self.snapshot.repo_root.join(&rel);
                let meta = fs::symlink_metadata(&abs)?;
                let is_symlink = meta.file_type().is_symlink();
                #[cfg(windows)]
                let is_symlink_dir = {
                    use std::os::windows::fs::FileTypeExt;
                    meta.file_type().is_symlink_dir()
                };
                let vault_path = vault_dir.join(idx.to_string());
                move_entry_to_vault(&abs, &vault_path)?;
                if raw_entry_fingerprint(&vault_path)?.as_ref() != Some(&expected) {
                    // File changed in the microsecond before rename: put the newer version back
                    // immediately and abort rather than discarding it.
                    if move_entry_to_vault(&vault_path, &abs).is_err() {
                        self.worktree_touched = true;
                        self.hidden.active = true;
                        self.hidden.untracked.push(VaultedFile {
                            repo_path: rel.clone(),
                            vault_path,
                            is_symlink,
                            #[cfg(windows)]
                            is_symlink_dir,
                        });
                    }
                    return Err(GitError::ConcurrentModification { path: rel });
                }
                self.worktree_touched = true;
                self.hidden.active = true;
                self.hidden.untracked.push(VaultedFile {
                    repo_path: rel.clone(),
                    vault_path,
                    is_symlink,
                    #[cfg(windows)]
                    is_symlink_dir,
                });
                prune_empty_parents(abs.parent(), &self.snapshot.repo_root);
            }
        }

        Ok(self.hidden.paths.len() + self.hidden.untracked.len())
    }

    /// Tracked files whose unstaged edits [`Self::hide_unstaged`] hides for the same arguments.
    pub(crate) fn tracked_paths_to_hide(
        &self,
        hide_partially_staged: bool,
        hide_all_unstaged: bool,
    ) -> Vec<String> {
        let hide = if hide_all_unstaged || self.policy.include_untracked {
            HideMode::Unstaged
        } else if hide_partially_staged {
            HideMode::PartiallyStaged
        } else {
            HideMode::None
        };
        tracked_paths_to_hide(&self.snapshot, hide)
    }
}

/// Tracked paths whose unstaged edits a run with `hide` hides from tasks.
pub(crate) fn tracked_paths_to_hide(snapshot: &RepoSnapshot, hide: HideMode) -> Vec<String> {
    if hide.hides_all_unstaged() {
        snapshot.status.unstaged_tracked.clone()
    } else if hide.hides_partially_staged() {
        snapshot.status.partially_staged.clone()
    } else {
        Vec::new()
    }
}

/// Refuse hiding a tracked path if it is occupied on disk by a directory (which could hold ignored
/// files) or if any ancestor inside `repo_root` is a non-directory, symlink, or inaccessible.
pub(crate) fn check_tracked_hide_safe(repo_root: &Path, rel: &str) -> Result<(), GitError> {
    let rel_path = Path::new(rel);
    let mut cur = repo_root.to_path_buf();
    let mut cur_rel = PathBuf::new();
    let comps: Vec<Component<'_>> = rel_path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp);
        cur_rel.push(comp);
        let is_leaf = idx + 1 == comps.len();
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_leaf {
                    if meta.file_type().is_dir() {
                        return Err(GitError::UnsafeHideObstruction {
                            path: rel.to_owned(),
                            obstruction: cur_rel.to_string_lossy().into_owned(),
                        });
                    }
                } else if !meta.file_type().is_dir() {
                    return Err(GitError::UnsafeHideObstruction {
                        path: rel.to_owned(),
                        obstruction: cur_rel.to_string_lossy().into_owned(),
                    });
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            Err(_) => {
                return Err(GitError::UnsafeHideObstruction {
                    path: rel.to_owned(),
                    obstruction: cur_rel.to_string_lossy().into_owned(),
                });
            }
        }
    }
    Ok(())
}
