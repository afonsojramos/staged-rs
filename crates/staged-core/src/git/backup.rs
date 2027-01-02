//! The backup that a run makes before it touches anything.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use super::changes::{SavedEntry, raw_repo_path};
use super::interrupted::{AtRisk, Progress, Vaulted, delete_run_dir, now_nanos};
use super::session::{GitSession, SessionPhase, WorktreeTouch};
use super::vault::{
    RawEntryFingerprint, UNTRACKED_VAULT_DIR_NAME, VaultedFile, copy_entry_exact,
    raw_entry_fingerprint, remove_path_if_exists,
};
use super::{Git, GitError, encode_nul_paths, join_scoped};

pub(super) struct BackupState {
    pub(super) run_dir: PathBuf,
    /// Copy of the original index (Base O). Only exists when there are unstaged edits.
    pub(super) base_index: PathBuf,
    /// Index of the tracked working tree (Theirs B).
    pub(super) backup_index: PathBuf,
    /// Tree OID of hidden untracked files (`U`), pinned as the 3rd parent of the stash-compatible
    /// backup commit when `HEAD` exists.
    pub(super) orig_untracked_tree: Option<String>,
    /// Exact raw filesystem fingerprints captured for each untracked file at backup time so
    /// `hide_unstaged` detects concurrent saves between `create_backup` and hiding.
    pub(super) untracked_fingerprints: HashMap<String, RawEntryFingerprint>,
    /// Pinned under `refs/staged-backup/<id>` when backup stashing is enabled; `None` when
    /// `--no-stash` only created a scratch snapshot to hide and restore unstaged edits.
    pub(super) backup_ref: Option<String>,
    /// Commit `backup_ref` was created at; cleanup deletes the ref only while it still points here.
    pub(super) backup_commit: Option<String>,
    /// Exact pre-run staged index tree (Base O).
    pub(super) orig_index_tree: String,
    /// Exact pre-run tracked working tree (Theirs B).
    pub(super) orig_worktree_tree: String,
    pub(super) stash_compatible: bool,
    /// Copies of the files that the user took out of Git and kept on disk ([`Status::kept`](super::inspect::Status::kept)).
    /// They come first in the vault, before the files that `--hide-all` moves there.
    pub(super) kept_copies: Vec<VaultedFile>,
    /// Raw on-disk copies of pre-existing dirty non-UTF-8 tracked files so rollback can restore
    /// their exact user bytes even if a Git clean/smudge filter is lossy or broken.
    pub(super) non_utf8_copies: HashMap<Vec<u8>, SavedEntry>,
}

/// Namespace for backup refs. `refs/` is shared by every worktree of a repository, so each run
/// writes its own ref instead of pushing onto a shared list such as `refs/stash`, whose
/// positional indexes shift under concurrent writers (lint-staged#1877).
pub(crate) const BACKUP_REF_PREFIX: &str = "refs/staged-backup/";

/// Name prefix of the per-run scratch directories in `git_dir`; the backup ref has the same ID.
pub(crate) const RUN_DIR_PREFIX: &str = "staged-run-";

/// Snapshot of untracked files captured for `--hide-all`.
#[derive(Default)]
struct UntrackedBackupSnapshot {
    tree_oid: Option<String>,
    fingerprints: HashMap<String, RawEntryFingerprint>,
}

impl GitSession {
    /// Snapshot Base (O) and Theirs (B) into the Git object DB, and return the ref that pins them.
    /// This does not touch `refs/stash`, which every worktree of the repository shares.
    ///
    /// With `--no-stash` there is no ref. Then the backup only serves to hide unstaged edits before
    /// the tasks, and to merge them back afterwards, as in `lint-staged` 17.
    pub(crate) fn create_backup(&mut self) -> Result<Option<String>, GitError> {
        Ok(self.ensure_backup()?.backup_ref.clone())
    }

    /// Ensure a [`BackupState`] exists for this session and return a reference to it.
    pub(super) fn ensure_backup(&mut self) -> Result<&BackupState, GitError> {
        if matches!(self.phase, SessionPhase::Clean) {
            let (run_id, run_dir) = create_run_dir(&self.snapshot.git_dir)?;
            match self.write_backup(&run_id, &run_dir) {
                Ok(backup) => {
                    self.phase = SessionPhase::BackedUp {
                        backup: Box::new(backup),
                        hidden: None,
                        worktree_touch: WorktreeTouch::Untouched,
                    };
                    self.record_edits_at_risk(Vec::new(), Vec::new())?;
                }
                Err(err) => {
                    // Nothing is hidden yet, so the scratch directory holds no user data.
                    delete_run_dir(&run_dir);
                    return Err(err);
                }
            }
        }
        match &self.phase {
            SessionPhase::BackedUp { backup, .. } => Ok(backup),
            SessionPhase::Clean => unreachable!("backup initialized above"),
            SessionPhase::Finalized => {
                unreachable!("cannot create a backup on a finalized GitSession")
            }
        }
    }

    fn write_backup(&self, run_id: &str, run_dir: &Path) -> Result<BackupState, GitError> {
        self.check_index()?;
        // Copy the real index into an isolated index file first: `write-tree` below may replace
        // the real one to store its cache.
        let backup_index = run_dir.join("backup.index");
        fs::copy(&self.snapshot.index_file, &backup_index)?;
        let base_index = run_dir.join("base.index");
        // The content of a file after `git add -N` is only on disk, and pre-existing unstaged
        // edits to non-UTF-8 tracked files must also be captured in `backup.index` / tree `B`.
        let has_unstaged_edits = !self.snapshot.status.unstaged_tracked.is_empty()
            || !self.snapshot.status.intent_to_add.is_empty()
            || !self.snapshot.status.ignored_non_utf8_unstaged.is_empty();
        if has_unstaged_edits {
            fs::copy(&backup_index, &base_index)?;
        }
        let backup_git = self.git.with_index(&backup_index);
        // `git write-tree` stores the tree in the index, which saves time in the commit. But it must
        // not write a temporary index; see `edit_index`.
        let index_git = match self.git.temporary_index() {
            None => self.git.clone(),
            Some(_) if has_unstaged_edits => self.git.with_index(&base_index),
            Some(_) => backup_git.clone(),
        };

        // The two trees use separate index files, so they are built at once. Nothing in the working
        // tree changes until both and the ref are done.
        let (index_tree, worktree_tree) = thread::scope(|scope| {
            // Theirs B: the tracked working tree. When there are no unstaged edits to tracked
            // files, B == O, which saves `add -u` and a second `write-tree`.
            let worktree_tree = has_unstaged_edits.then(|| {
                scope.spawn(|| {
                    self.add_unstaged_edits(&backup_git)?;
                    backup_git.run_string(&["write-tree"])
                })
            });
            // Base O: exact pre-run staged index (operates on GIT_INDEX_FILE when set). Its
            // backup commit needs nothing else, so create it here too.
            let index_tree = index_git.run_string(&["write-tree"]).and_then(|tree| {
                let commit = match self.snapshot.head_oid.as_deref() {
                    Some(head) if self.policy.backup.creates_backup() => {
                        Some(self.commit_tree(&tree, &[head], &index_commit_message(run_id))?)
                    }
                    _ => None,
                };
                Ok((tree, commit))
            });
            (index_tree, worktree_tree.map(join_scoped))
        });
        let (orig_index_tree, index_commit) = index_tree?;
        let orig_worktree_tree = match worktree_tree {
            Some(tree) => tree?,
            None => orig_index_tree.clone(),
        };

        let UntrackedBackupSnapshot {
            tree_oid: orig_untracked_tree,
            fingerprints: untracked_fingerprints,
        } = if self.policy.include_untracked && !self.snapshot.status.untracked_files.is_empty() {
            self.snapshot_untracked_backup(run_dir)?
        } else {
            UntrackedBackupSnapshot::default()
        };
        let kept_copies = self.copy_kept(run_dir)?;
        let non_utf8_copies = self.copy_dirty_non_utf8(run_dir);

        let (backup_ref, backup_commit, stash_compatible) = if self.policy.backup.creates_backup() {
            let backup_commit = self.create_backup_commit(
                run_id,
                &orig_index_tree,
                index_commit,
                &orig_worktree_tree,
                orig_untracked_tree.as_deref(),
            )?;
            // The empty <old-oid> makes `update-ref` refuse to overwrite an existing ref, so an ID
            // collision with a run in any worktree fails safely before anything is hidden.
            let backup_ref = format!("{BACKUP_REF_PREFIX}{run_id}");
            self.git
                .run(&["update-ref", "--no-deref", &backup_ref, &backup_commit, ""])?;
            (
                Some(backup_ref),
                Some(backup_commit),
                self.snapshot.head_oid.is_some(),
            )
        } else {
            (None, None, false)
        };

        let backup = BackupState {
            run_dir: run_dir.to_path_buf(),
            backup_index,
            base_index,
            orig_untracked_tree,
            untracked_fingerprints,
            backup_ref,
            backup_commit,
            orig_index_tree,
            orig_worktree_tree,
            stash_compatible,
            kept_copies,
            non_utf8_copies,
        };
        Ok(backup)
    }

    /// Capture raw on-disk copies of pre-existing dirty non-UTF-8 tracked files (excluding
    /// pre-existing worktree deletions) so rollback can restore exact bytes without invoking
    /// potentially lossy or broken Git filters.
    fn copy_dirty_non_utf8(&self, run_dir: &Path) -> HashMap<Vec<u8>, SavedEntry> {
        let deleted: HashSet<&[u8]> = self
            .snapshot
            .status
            .ignored_non_utf8_deleted
            .iter()
            .map(Vec::as_slice)
            .collect();
        let mut copies = HashMap::new();
        for raw_path in &self.snapshot.status.ignored_non_utf8_unstaged {
            if deleted.contains(raw_path.as_slice()) {
                continue;
            }
            if let Some(abs) = raw_repo_path(&self.snapshot.repo_root, raw_path)
                && let Some((entry, _)) = SavedEntry::capture(&abs, run_dir)
            {
                copies.insert(raw_path.clone(), entry);
            }
        }
        copies
    }

    /// Copy the files that the user took out of Git and kept on disk. Tasks can change them, and
    /// Git has their content nowhere. It is not stored in Git here either: a filter could change
    /// it, or fail, and the reason to take a file out is often that Git should not have it.
    fn copy_kept(&self, run_dir: &Path) -> Result<Vec<VaultedFile>, GitError> {
        // `--hide-all` moves them into the vault itself.
        let moved: HashSet<&String> = if self.policy.include_untracked {
            self.snapshot.status.untracked_files.iter().collect()
        } else {
            HashSet::new()
        };
        let mut copies = Vec::new();
        let mut manifest = String::new();
        let vault_dir = run_dir.join(UNTRACKED_VAULT_DIR_NAME);
        for path in self
            .snapshot
            .status
            .kept
            .iter()
            .filter(|path| !moved.contains(path))
        {
            fs::create_dir_all(&vault_dir)?;
            let index = copies.len();
            let copy = vault_dir.join(index.to_string());
            let source = self.snapshot.repo_root.join(path);
            let result = copy_entry_exact(
                &source,
                &copy,
                true,
                #[cfg(windows)]
                {
                    use std::os::windows::fs::FileTypeExt;
                    fs::symlink_metadata(&source)?.file_type().is_symlink_dir()
                },
            );
            if let Err(err) = result {
                remove_path_if_exists(&copy)?;
                // Nobody asked to check it, so it must not stop the commit.
                if !self
                    .snapshot
                    .status
                    .staged_files
                    .iter()
                    .any(|f| f.repo_path == *path)
                {
                    continue;
                }
                return Err(err.into());
            }
            copies.extend(VaultedFile::in_vault(run_dir, index, path)?);
            let _ = writeln!(manifest, "{index}\t{path}");
        }
        if !manifest.is_empty() {
            let _ = fs::write(vault_dir.join("manifest.txt"), manifest);
        }
        Ok(copies)
    }

    /// Bring the backup index up to date with every tracked file on disk.
    fn add_unstaged_edits(&self, backup: &Git) -> Result<(), GitError> {
        // Files outside a sparse checkout can still be on disk, and `git add -u` skips them unless
        // it is told not to. Git before 2.34 neither has the option nor skips them. The file stays
        // when the user turns sparse checkouts off, and then the option changes nothing.
        let sparse = self.snapshot.git_dir.join("info/sparse-checkout").exists();
        if sparse && backup.run(&["add", "-u", "--sparse"]).is_ok() {
            return Ok(());
        }
        backup.run(&["add", "-u"]).map(drop)
    }

    fn snapshot_untracked_backup(
        &self,
        run_dir: &Path,
    ) -> Result<UntrackedBackupSnapshot, GitError> {
        let mut fingerprints = HashMap::with_capacity(self.snapshot.status.untracked_files.len());
        let mut present = Vec::with_capacity(self.snapshot.status.untracked_files.len());
        for rel in &self.snapshot.status.untracked_files {
            if let Some(fp) = raw_entry_fingerprint(&self.snapshot.repo_root.join(rel))? {
                fingerprints.insert(rel.clone(), fp);
                present.push(rel.as_str());
            }
        }
        if present.is_empty() {
            return Ok(UntrackedBackupSnapshot {
                tree_oid: None,
                fingerprints,
            });
        }
        let idx = run_dir.join("untracked.index");
        let untracked_git = self.git.with_index(idx);
        let stdin = encode_nul_paths(present);
        untracked_git.run_with_stdin(
            &["add", "-f", "--pathspec-from-file=-", "--pathspec-file-nul"],
            Some(&stdin),
        )?;
        let tree = untracked_git.run_string(&["write-tree"])?;
        Ok(UntrackedBackupSnapshot {
            tree_oid: Some(tree),
            fingerprints,
        })
    }

    /// `index_commit` is the commit of `orig_index_tree` on `HEAD`, when already created.
    fn create_backup_commit(
        &self,
        run_id: &str,
        orig_index_tree: &str,
        index_commit: Option<String>,
        orig_worktree_tree: &str,
        orig_untracked_tree: Option<&str>,
    ) -> Result<String, GitError> {
        // Shape the backup like `git stash create` (or `git stash push --include-untracked`
        // with a 3rd parent commit for untracked files) so a user can restore it from any
        // worktree with `git stash apply --index <ref>` after an interrupted run: the worktree
        // commit (tree B) has parents [HEAD, I] (or [HEAD, I, U]), and the index commit I
        // (tree O) has parent HEAD. Without HEAD (initial commit) there is nothing for
        // `git stash` to apply onto, so the commits only pin the trees against `git gc`.
        let message = backup_message(run_id);
        let index_message = index_commit_message(run_id);
        let untracked_message = format!("untracked files on {message}");
        let head = self.snapshot.head_oid.as_deref();
        let untracked_commit = if let Some(utree) = orig_untracked_tree {
            Some(self.commit_tree(utree, &[], &untracked_message)?)
        } else {
            None
        };
        if let Some(head) = head {
            let index_commit = match index_commit {
                Some(commit) => commit,
                None => self.commit_tree(orig_index_tree, &[head], &index_message)?,
            };
            if let Some(ref ucommit) = untracked_commit {
                self.commit_tree(
                    orig_worktree_tree,
                    &[head, &index_commit, ucommit],
                    &message,
                )
            } else {
                self.commit_tree(orig_worktree_tree, &[head, &index_commit], &message)
            }
        } else if orig_worktree_tree == orig_index_tree {
            if let Some(ref ucommit) = untracked_commit {
                self.commit_tree(orig_index_tree, &[ucommit], &message)
            } else {
                self.commit_tree(orig_index_tree, &[], &message)
            }
        } else {
            let index_commit = self.commit_tree(orig_index_tree, &[], &index_message)?;
            if let Some(ref ucommit) = untracked_commit {
                self.commit_tree(orig_worktree_tree, &[&index_commit, ucommit], &message)
            } else {
                self.commit_tree(orig_worktree_tree, &[&index_commit], &message)
            }
        }
    }

    fn commit_tree(&self, tree: &str, parents: &[&str], message: &str) -> Result<String, GitError> {
        // An explicit identity lets backups succeed in CI containers and fresh repos without one.
        let mut args = vec![
            "-c",
            "user.name=staged",
            "-c",
            "user.email=staged@local",
            "commit-tree",
            tree,
        ];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", message]);
        self.git.run_string(&args)
    }

    /// Record which edits exist only in the backup if this run is killed from here on, or if its
    /// rollback fails. There may be no space for that later.
    pub(super) fn record_edits_at_risk(
        &self,
        hidden: Vec<String>,
        untracked: Vec<String>,
    ) -> Result<(), GitError> {
        let Some(backup) = self.backup() else {
            return Ok(());
        };
        // Git throws the index of `git commit -a` or `git commit <paths>` away when the run fails.
        // Then what is staged in it is not staged anywhere.
        let staged = self
            .git
            .temporary_index()
            .is_some()
            .then(|| self.staged_on_disk());
        let visible: BTreeSet<String> = self
            .snapshot
            .status
            .unstaged_tracked
            .iter()
            .chain(&self.snapshot.status.intent_to_add)
            .chain(staged.into_iter().flatten())
            .filter(|path| !hidden.contains(path))
            .cloned()
            .collect();
        let visible: Vec<String> = visible.into_iter().collect();
        let kept = backup.kept_copies.iter().map(|copy| copy.repo_path.clone());
        let untracked: Vec<(Vaulted, String)> = kept
            .map(|path| (Vaulted::Back, path))
            .chain(untracked.into_iter().map(|path| (Vaulted::Hidden, path)))
            .collect();
        let visible_raw = self.snapshot.status.ignored_non_utf8_unstaged.clone();
        if hidden.is_empty() && visible.is_empty() && visible_raw.is_empty() && untracked.is_empty()
        {
            return Ok(());
        }
        Progress::Running(AtRisk {
            since: now_nanos(),
            backup_ref: backup.backup_ref.clone(),
            index_tree: backup.orig_index_tree.clone(),
            hidden,
            visible,
            visible_raw,
            untracked,
            seen: false,
            reported: false,
        })
        .write(&backup.run_dir)?;
        Ok(())
    }

    /// End the session, and keep the backup because the user needs it.
    pub(super) fn keep_backup(&mut self) {
        if let Some(backup) = self.take_backup_and_finalize() {
            let progress = Progress::Reported {
                backup_ref: backup.backup_ref,
            };
            let _ = progress.write(&backup.run_dir);
        }
    }

    /// End the session, and delete the backup because everything is where it belongs.
    pub(super) fn discard_backup(&mut self) {
        if let Some(backup) = self.take_backup_and_finalize() {
            let _ = Progress::NothingAtRisk.write(&backup.run_dir);
            // Compare-and-delete: once something else repoints the ref, it no longer holds this
            // run's backup, so leave it to whoever owns it now.
            if let (Some(backup_ref), Some(backup_commit)) =
                (&backup.backup_ref, &backup.backup_commit)
            {
                let deleted = self
                    .git
                    .raw(
                        &["update-ref", "--no-deref", "-d", backup_ref, backup_commit],
                        None,
                    )
                    .is_ok_and(|out| out.status.success());
                if deleted {
                    self.discarded_backup_ref = Some(backup_ref.clone());
                }
            }
            delete_run_dir(&backup.run_dir);
        }
    }
}

fn backup_message(run_id: &str) -> String {
    format!("staged automatic backup ({run_id})")
}

fn index_commit_message(run_id: &str) -> String {
    format!("index on {}", backup_message(run_id))
}

/// Create this run's scratch directory inside the per-worktree `git_dir`.
///
/// `create_dir` (unlike `create_dir_all`) fails when the directory exists, so two runs never
/// share scratch space even if their IDs collide; a collision just draws a new ID.
pub(super) fn create_run_dir(git_dir: &Path) -> Result<(String, PathBuf), GitError> {
    let mut collision = None;
    for _ in 0..8 {
        let run_id = new_run_id();
        let run_dir = git_dir.join(format!("{RUN_DIR_PREFIX}{run_id}"));
        match fs::create_dir(&run_dir) {
            Ok(()) => {
                Progress::NothingAtRisk.write(&run_dir)?;
                return Ok((run_id, run_dir));
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => collision = Some(err),
            Err(err) => return Err(err.into()),
        }
    }
    Err(collision.expect("loop runs at least once").into())
}

/// A 64-bit run ID. `RandomState` keys come from OS randomness; the PID, a process-wide sequence
/// number, and the clock are mixed in so runs within one embedding process differ as well.
fn new_run_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u64(SEQUENCE.fetch_add(1, Ordering::Relaxed));
    hasher.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    format!("{:016x}", hasher.finish())
}
