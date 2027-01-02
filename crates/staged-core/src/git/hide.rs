//! Hides unstaged changes, so that tasks see only what is staged.

use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use super::inspect::RepoSnapshot;
use super::session::GitSession;
use super::vault::{
    RawEntryFingerprint, RestoreStatus, UNTRACKED_VAULT_DIR_NAME, VaultedFile, move_entry_to_vault,
    prune_empty_parents, raw_entry_fingerprint, restore_vaulted_no_overwrite,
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
        self.hide_unstaged_with_verifier(
            hide_partially_staged,
            hide_all_unstaged,
            raw_entry_fingerprint,
        )
    }

    fn hide_unstaged_with_verifier(
        &mut self,
        hide_partially_staged: bool,
        hide_all_unstaged: bool,
        mut verify_vaulted: impl FnMut(&Path) -> Result<Option<RawEntryFingerprint>, GitError>,
    ) -> Result<usize, GitError> {
        let hide_tracked =
            hide_partially_staged || hide_all_unstaged || self.policy.include_untracked;
        if self.is_hidden() || !hide_tracked {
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

        let (expected_untracked, vault_dir, kept_copy_paths) = {
            let backup = self.ensure_backup()?;
            let expected: Vec<(String, RawEntryFingerprint)> = untracked_to_hide
                .iter()
                .filter_map(|rel| {
                    backup
                        .untracked_fingerprints
                        .get(rel)
                        .map(|fp| (rel.clone(), fp.clone()))
                })
                .collect();
            let vault_dir = backup.run_dir.join(UNTRACKED_VAULT_DIR_NAME);
            let copies: Vec<String> = backup
                .kept_copies
                .iter()
                .map(|copy| copy.repo_path.clone())
                .collect();
            (expected, vault_dir, copies)
        };

        // Verify every untracked file still matches its backup fingerprint BEFORE mutating any
        // tracked or untracked file, so a save made between `create_backup` and `hide_unstaged`
        // (e.g. during `Event::BackupCreated`) is never silently discarded.
        let mut planned_untracked = Vec::with_capacity(expected_untracked.len());
        for (rel, expected) in expected_untracked {
            let abs = self.snapshot.repo_root.join(&rel);
            if raw_entry_fingerprint(&abs)?.as_ref() != Some(&expected) {
                return Err(GitError::ConcurrentModification { path: rel });
            }
            planned_untracked.push((rel, expected));
        }

        if !paths_to_hide.is_empty() || !planned_untracked.is_empty() {
            let untracked = planned_untracked
                .iter()
                .map(|(rel, _)| rel.clone())
                .collect();
            self.record_edits_at_risk(paths_to_hide.clone(), untracked)?;
        }

        if !paths_to_hide.is_empty() {
            // Mark hidden BEFORE mutating tracked files so a midway checkout-index error still
            // triggers atomic rollback in Drop instead of deleting the backup.
            self.set_hidden_tracked(paths_to_hide.clone());
            let stdin = encode_nul_paths(paths_to_hide.iter().map(String::as_str));
            self.git.run_locked(CHECK_OUT, &stdin, &self.lock)?;
        }

        if !planned_untracked.is_empty() {
            fs::create_dir_all(&vault_dir)?;
            // For people who look into the vault of an interrupted run.
            let moved = planned_untracked.iter().map(|(rel, _)| rel);
            let mut manifest = String::new();
            for (idx, rel) in kept_copy_paths.iter().chain(moved).enumerate() {
                let _ = writeln!(manifest, "{idx}\t{rel}");
            }
            let _ = fs::write(vault_dir.join("manifest.txt"), manifest);
            for (idx, (rel, expected)) in (kept_copy_paths.len()..).zip(planned_untracked) {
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
                let vaulted = VaultedFile {
                    repo_path: rel.clone(),
                    vault_path: vault_path.clone(),
                    is_symlink,
                    #[cfg(windows)]
                    is_symlink_dir,
                };
                // Register immediately after the move, before any fallible verification, so an
                // I/O error while reading the vaulted copy never lets `abandon()` delete the vault.
                self.push_hidden_untracked(vaulted.clone());
                if verify_vaulted(&vault_path)?.as_ref() != Some(&expected) {
                    // File changed in the microsecond before rename: put the vaulted copy back
                    // without overwriting any newer file created at `abs`. If a newer file already
                    // occupies `abs`, leave the vaulted copy registered so rollback keeps the
                    // vault intact and reports `UntrackedNotRestored`.
                    if matches!(
                        restore_vaulted_no_overwrite(&self.snapshot.repo_root, &vaulted, false),
                        Ok(RestoreStatus::Restored)
                    ) {
                        self.pop_last_hidden_untracked();
                    }
                    return Err(GitError::ConcurrentModification { path: rel });
                }
                prune_empty_parents(abs.parent(), &self.snapshot.repo_root);
            }
        }

        let hidden_count = self
            .hidden()
            .map_or(0, |hidden| hidden.paths.len() + hidden.untracked.len());
        Ok(hidden_count)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Git;
    use crate::git::inspect::{RepoLock, inspect_staged, resolve_repo_paths};
    use crate::{BackupMode, CancelToken, HideMode, RunOptions};

    #[test]
    fn post_rename_verification_error_preserves_and_restores_vaulted_untracked_files() {
        for backup_mode in [BackupMode::StashAndRevert, BackupMode::None] {
            for fail_on_call in [1usize, 2usize] {
                let dir = std::env::temp_dir().join(format!(
                    "staged-hide-verify-err-{backup_mode:?}-{fail_on_call}-{}",
                    std::process::id()
                ));
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir).unwrap();
                let git = Git::new(&dir);
                git.run(&["init", "-b", "main"]).unwrap();
                git.run(&["config", "user.name", "Test"]).unwrap();
                git.run(&["config", "user.email", "t@e.com"]).unwrap();
                fs::write(dir.join("a.ts"), "base\n").unwrap();
                git.run(&["add", "a.ts"]).unwrap();
                git.run(&["commit", "-m", "init"]).unwrap();

                // Only untracked files to hide (no tracked unstaged edits): before the fix, a
                // failure on call 1 left `hidden == None` and `abandon()` deleted the vault.
                fs::write(dir.join("a.ts"), "staged\n").unwrap();
                git.run(&["add", "a.ts"]).unwrap();
                fs::write(dir.join("first.txt"), "first-secret\n").unwrap();
                fs::write(dir.join("second.txt"), "second-secret\n").unwrap();

                let (repo_root, git_dir) = resolve_repo_paths(&dir).unwrap();
                let snap =
                    inspect_staged(repo_root, git_dir, &dir, None, true, true, false).unwrap();
                let lock = RepoLock::acquire(&snap.git_dir).unwrap();
                let options = RunOptions::new(&dir)
                    .with_backup(backup_mode)
                    .with_hide(HideMode::All);
                let mut session = GitSession::begin(snap, lock, &options, &CancelToken::new());
                if backup_mode.creates_backup() {
                    session.create_backup().unwrap();
                }

                let mut calls = 0usize;
                let err = session
                    .hide_unstaged_with_verifier(false, true, |vault_path| {
                        calls += 1;
                        if calls == fail_on_call {
                            Err(std::io::Error::other("injected post-rename read error").into())
                        } else {
                            raw_entry_fingerprint(vault_path)
                        }
                    })
                    .unwrap_err();
                assert!(
                    err.to_string().contains("injected post-rename read error"),
                    "{err}"
                );
                assert!(
                    session.has_hidden_untracked(),
                    "moved file must be recorded before fallible verification"
                );

                // Abandoning (as `run()` does on error or panic) restores every untracked file.
                session.abandon().unwrap();
                drop(session);

                assert_eq!(
                    fs::read_to_string(dir.join("first.txt")).unwrap(),
                    "first-secret\n",
                    "backup={backup_mode:?} fail_on={fail_on_call}"
                );
                assert_eq!(
                    fs::read_to_string(dir.join("second.txt")).unwrap(),
                    "second-secret\n",
                    "backup={backup_mode:?} fail_on={fail_on_call}"
                );
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn post_rename_verification_error_retains_vault_when_restore_also_fails() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "staged-hide-verify-restore-fail-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        let git = Git::new(&dir);
        git.run(&["init", "-b", "main"]).unwrap();
        git.run(&["config", "user.name", "Test"]).unwrap();
        git.run(&["config", "user.email", "t@e.com"]).unwrap();
        fs::write(dir.join("a.ts"), "base\n").unwrap();
        git.run(&["add", "a.ts"]).unwrap();
        git.run(&["commit", "-m", "init"]).unwrap();

        fs::write(dir.join("a.ts"), "staged\n").unwrap();
        git.run(&["add", "a.ts"]).unwrap();
        fs::write(dir.join("sub/only.txt"), "precious\n").unwrap();

        let (repo_root, git_dir) = resolve_repo_paths(&dir).unwrap();
        let snap = inspect_staged(repo_root, git_dir, &dir, None, true, true, false).unwrap();
        let lock = RepoLock::acquire(&snap.git_dir).unwrap();
        let options = RunOptions::new(&dir)
            .with_backup(BackupMode::None)
            .with_hide(HideMode::All);
        let mut session = GitSession::begin(snap, lock, &options, &CancelToken::new());

        let err = session
            .hide_unstaged_with_verifier(false, true, |_| {
                Err(std::io::Error::other("injected verify error").into())
            })
            .unwrap_err();
        assert!(err.to_string().contains("injected verify error"));

        let vault_path = session.hidden().unwrap().untracked[0].vault_path.clone();
        // Make `sub` read-only (after ensuring it exists) so restoring `sub/only.txt` fails.
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::set_permissions(dir.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();

        let abandon_err = session.abandon();
        fs::set_permissions(dir.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
        drop(session);

        // If running as non-root, restoration fails and MUST keep the vaulted copy intact.
        if let Err(GitError::UntrackedNotRestored { vault, paths, .. }) = abandon_err {
            assert_eq!(paths, vec!["sub/only.txt"]);
            assert!(vault.exists(), "vault directory must remain on disk");
            assert_eq!(fs::read_to_string(&vault_path).unwrap(), "precious\n");
        } else {
            // Root ignores 0o555, so restore succeeds and the file itself is back intact.
            assert_eq!(
                fs::read_to_string(dir.join("sub/only.txt")).unwrap(),
                "precious\n"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_rename_recreated_file_survives_verify_error_and_mismatch() {
        for backup_mode in [BackupMode::StashAndRevert, BackupMode::None] {
            for mode in ["verify-error", "fingerprint-mismatch"] {
                let dir = std::env::temp_dir().join(format!(
                    "staged-hide-collision-{backup_mode:?}-{mode}-{}",
                    std::process::id()
                ));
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
                fs::write(dir.join("first.txt"), "first-secret\n").unwrap();
                fs::write(dir.join("second.txt"), "second-secret\n").unwrap();

                let (repo_root, git_dir) = resolve_repo_paths(&dir).unwrap();
                let snap =
                    inspect_staged(repo_root, git_dir, &dir, None, true, true, false).unwrap();
                let lock = RepoLock::acquire(&snap.git_dir).unwrap();
                let options = RunOptions::new(&dir)
                    .with_backup(backup_mode)
                    .with_hide(HideMode::All);
                let mut session = GitSession::begin(snap, lock, &options, &CancelToken::new());
                if backup_mode.creates_backup() {
                    session.create_backup().unwrap();
                }

                let mut calls = 0usize;
                let expected_vault_content = if mode == "fingerprint-mismatch" {
                    "pre-rename-edit\n"
                } else {
                    "second-secret\n"
                };
                let hide_err = session
                    .hide_unstaged_with_verifier(false, true, |vault_path| {
                        calls += 1;
                        if calls == 2 {
                            // Model an editor saving a brand-new file at `second.txt` right after
                            // the original was moved into the vault.
                            fs::write(dir.join("second.txt"), "newer-editor-save\n").unwrap();
                            if mode == "verify-error" {
                                return Err(std::io::Error::other(
                                    "injected post-rename read error",
                                )
                                .into());
                            }
                            fs::write(vault_path, expected_vault_content).unwrap();
                        }
                        raw_entry_fingerprint(vault_path)
                    })
                    .unwrap_err();

                if mode == "verify-error" {
                    assert!(
                        hide_err
                            .to_string()
                            .contains("injected post-rename read error"),
                        "{backup_mode:?} {mode}: {hide_err}"
                    );
                } else {
                    assert!(
                        matches!(hide_err, GitError::ConcurrentModification { ref path } if path == "second.txt"),
                        "{backup_mode:?} {mode}: {hide_err}"
                    );
                }

                let vault_path = session
                    .hidden()
                    .unwrap()
                    .untracked
                    .iter()
                    .find(|entry| entry.repo_path == "second.txt")
                    .expect("colliding vaulted entry must remain registered")
                    .vault_path
                    .clone();

                // Rollback must restore `first.txt`, keep the newer `second.txt` intact on disk,
                // keep the vaulted `second.txt` copy in the vault, and report UntrackedNotRestored.
                let abandon_err = session
                    .abandon()
                    .expect_err("collision must report UntrackedNotRestored");
                drop(session);

                match abandon_err {
                    GitError::UntrackedNotRestored { vault, paths, .. } => {
                        assert_eq!(paths, vec!["second.txt"], "{backup_mode:?} {mode}");
                        assert!(vault.is_dir(), "{backup_mode:?} {mode}: vault must stay");
                    }
                    other => panic!("{backup_mode:?} {mode}: unexpected abandon error {other:?}"),
                }

                assert_eq!(
                    fs::read_to_string(dir.join("first.txt")).unwrap(),
                    "first-secret\n",
                    "{backup_mode:?} {mode}: earlier untracked file must be restored"
                );
                assert_eq!(
                    fs::read_to_string(dir.join("second.txt")).unwrap(),
                    "newer-editor-save\n",
                    "{backup_mode:?} {mode}: newer file at original path must NOT be overwritten"
                );
                assert_eq!(
                    fs::read_to_string(&vault_path).unwrap(),
                    expected_vault_content,
                    "{backup_mode:?} {mode}: original vaulted copy must survive in vault"
                );
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
}
