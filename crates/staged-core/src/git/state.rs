use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use super::inspect::{RepoLock, RepoSnapshot, StagedState};
use super::merge::{MergeFileResult, merge_partial_file, write_conflict_patch};
use super::{Git, GitError, encode_nul_paths};

/// Well-known SHA-1 OID of Git's empty tree object (`git hash-object -t tree /dev/null`).
const EMPTY_TREE_OID_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// Well-known SHA-256 OID of Git's empty tree object.
const EMPTY_TREE_OID_SHA256: &str =
    "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryInfo {
    /// Guaranteed to remain on disk when `Some` (never deleted before reporting).
    pub patch_path: Option<PathBuf>,
    pub backup_ref: Option<String>,
    pub conflicted_files: Vec<String>,
}

#[derive(Debug)]
pub enum ApplyOutcome {
    Clean { modified_files: Vec<String> },
    FailedOnChanges { modified_files: Vec<String> },
    EmptyCommit,
    Conflict(RecoveryInfo),
}

struct BackupState {
    run_dir: PathBuf,
    backup_index: PathBuf,
    backup_ref: String,
    /// Exact pre-run staged index tree (Base O).
    orig_index_tree: String,
    /// Exact pre-run tracked working tree (Theirs B).
    orig_worktree_tree: String,
}

/// Manages the lifecycle of a single staged-file run.
/// Dropping before `apply_and_merge()` or `rollback()` triggers a best-effort rollback automatically.
pub struct GitSession {
    git: Git,
    snapshot: RepoSnapshot,
    _lock: RepoLock,
    stash_enabled: bool,
    backup: Option<BackupState>,
    /// Pre-task disk fingerprints used in `--no-stash` mode so pre-existing unstaged edits on
    /// partially-staged files are not mistaken for task mutations.
    pre_task_fingerprints: Option<HashMap<String, Option<(u64, u64)>>>,
    hidden: bool,
    finalized: bool,
}

impl GitSession {
    pub fn begin(snapshot: RepoSnapshot, lock: RepoLock, stash_enabled: bool) -> Self {
        let mut git = Git::new(&snapshot.repo_root);
        if let Some(ref idx) = snapshot.explicit_index_env {
            git = git.with_index(idx);
        }
        Self {
            git,
            snapshot,
            _lock: lock,
            stash_enabled,
            backup: None,
            pre_task_fingerprints: None,
            hidden: false,
            finalized: false,
        }
    }

    /// Snapshot current disk contents of `targeted_files` before tasks run when `--no-stash` is
    /// active, so we only treat actual post-task mutations as modified.
    pub fn snapshot_pre_task_worktree(&mut self, targeted_files: &BTreeSet<String>) {
        if self.stash_enabled {
            return;
        }
        let mut map = HashMap::with_capacity(targeted_files.len());
        for path in targeted_files {
            let abs = self.snapshot.repo_root.join(path);
            map.insert(path.clone(), file_fingerprint(&abs));
        }
        self.pre_task_fingerprints = Some(map);
    }

    pub fn snapshot(&self) -> &RepoSnapshot {
        &self.snapshot
    }

    pub fn backup_ref(&self) -> Option<&str> {
        self.backup.as_ref().map(|b| b.backup_ref.as_str())
    }

    pub fn mark_finalized(&mut self) {
        self.finalized = true;
    }

    /// Phase 2: Snapshot Base (O) and Theirs (B) into the Git object DB without touching refs/stash.
    pub fn create_backup(&mut self) -> Result<Option<String>, GitError> {
        if !self.stash_enabled {
            return Ok(None);
        }
        if let Some(ref b) = self.backup {
            return Ok(Some(b.backup_ref.clone()));
        }

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let run_id = format!("{}-{}", std::process::id(), nonce);
        let run_dir = self.snapshot.git_dir.join(format!("staged-run-{run_id}"));
        fs::create_dir_all(&run_dir)?;

        // Base O: exact pre-run staged index (operates on GIT_INDEX_FILE when set).
        let orig_index_tree = self.git.run_string(&["write-tree"])?;

        // Copy real index into an isolated index file. When there are no unstaged edits to
        // tracked files, the copied index already equals the tracked working tree (B == O),
        // saving three git subprocesses (`add -u`, second `write-tree`, second `commit-tree`).
        let backup_index = run_dir.join("backup.index");
        fs::copy(&self.snapshot.index_file, &backup_index)?;

        let (orig_worktree_tree, pin_commit) = if self.snapshot.unstaged_tracked.is_empty() {
            let c_o = self.git.run_string(&[
                "-c",
                "user.name=staged",
                "-c",
                "user.email=staged@local",
                "commit-tree",
                &orig_index_tree,
                "-m",
                "staged-core backup: index/worktree (O == B)",
            ])?;
            (orig_index_tree.clone(), c_o)
        } else {
            let backup_git = self.git.with_index(&backup_index);
            backup_git.run(&["add", "-u"])?;
            let worktree_tree = backup_git.run_string(&["write-tree"])?;

            // Pin both O and B under one ref (C_B -> parent C_O) so git gc cannot prune them.
            // Explicit author/committer identity ensures clean CI repos without git config work.
            let c_o = self.git.run_string(&[
                "-c",
                "user.name=staged",
                "-c",
                "user.email=staged@local",
                "commit-tree",
                &orig_index_tree,
                "-m",
                "staged-core backup: index (O)",
            ])?;
            let c_b = self.git.run_string(&[
                "-c",
                "user.name=staged",
                "-c",
                "user.email=staged@local",
                "commit-tree",
                &worktree_tree,
                "-p",
                &c_o,
                "-m",
                "staged-core backup: worktree (B)",
            ])?;
            (worktree_tree, c_b)
        };

        let backup_ref = format!("refs/staged-backup/{run_id}");
        self.git.run(&["update-ref", &backup_ref, &pin_commit])?;

        self.backup = Some(BackupState {
            run_dir,
            backup_index,
            backup_ref: backup_ref.clone(),
            orig_index_tree,
            orig_worktree_tree,
        });
        Ok(Some(backup_ref))
    }

    /// Phase 3: Check out exact staged snapshots for tracked files that have unstaged changes.
    pub fn hide_unstaged(&mut self) -> Result<usize, GitError> {
        if !self.stash_enabled || self.hidden {
            return Ok(0);
        }
        if self.backup.is_none() {
            self.create_backup()?;
        }

        let count = self.snapshot.unstaged_tracked.len();
        // Mark hidden BEFORE mutating the working tree so a midway checkout-index error still
        // triggers atomic rollback in Drop instead of deleting the backup.
        self.hidden = true;
        if count > 0 {
            let stdin = encode_nul_paths(self.snapshot.unstaged_tracked.iter().map(String::as_str));
            self.git
                .run_with_stdin(&["checkout-index", "-f", "-z", "--stdin"], Some(&stdin))?;
        }
        Ok(count)
    }

    /// Phase 5: Re-stage targeted edits, 3-way merge modified partially-staged files, and restore
    /// untouched unstaged edits.
    pub fn apply_and_merge(
        &mut self,
        targeted_files: &BTreeSet<String>,
        fail_on_changes: bool,
        allow_empty: bool,
        revert_on_error: bool,
    ) -> Result<ApplyOutcome, GitError> {
        // Discover targeted files mutated on disk during task execution.
        let modified_targeted: Vec<String> = if !self.stash_enabled
            && let Some(ref pre_map) = self.pre_task_fingerprints
        {
            targeted_files
                .iter()
                .filter(|path| {
                    let abs = self.snapshot.repo_root.join(path);
                    let now = file_fingerprint(&abs);
                    pre_map.get(*path) != Some(&now)
                })
                .cloned()
                .collect()
        } else {
            let raw_diff = self.git.run(&["diff", "--name-only", "-z"])?;
            raw_diff
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .filter_map(|s| String::from_utf8(s.to_vec()).ok())
                .filter(|p| targeted_files.contains(p))
                .collect()
        };

        if fail_on_changes && !modified_targeted.is_empty() {
            if revert_on_error {
                self.rollback(false)?;
            } else {
                self.restore_hidden_preserving_task_edits()?;
            }
            return Ok(ApplyOutcome::FailedOnChanges {
                modified_files: modified_targeted,
            });
        }

        // `--no-stash` mode: skip 3-way merge and only re-stage targeted modified files.
        if !self.stash_enabled {
            if !modified_targeted.is_empty() {
                let stdin = encode_nul_paths(modified_targeted.iter().map(String::as_str));
                self.git.run_with_stdin(
                    &["add", "--pathspec-from-file=-", "--pathspec-file-nul"],
                    Some(&stdin),
                )?;
            }
            if !allow_empty && self.is_staged_diff_empty()? {
                self.finalized = true;
                return Ok(ApplyOutcome::EmptyCommit);
            }
            self.finalized = true;
            return Ok(ApplyOutcome::Clean {
                modified_files: modified_targeted,
            });
        }

        let backup = self
            .backup
            .as_ref()
            .expect("backup must exist when stash_enabled is true");

        let partial_set: HashSet<&str> = self
            .snapshot
            .staged_files
            .iter()
            .filter(|f| f.state == StagedState::PartiallyStaged)
            .map(|f| f.repo_path.as_str())
            .collect();
        let deleted_set: HashSet<&str> = self
            .snapshot
            .worktree_deleted
            .iter()
            .map(String::as_str)
            .collect();

        let merge_dir = backup.run_dir.join("merge");
        fs::create_dir_all(&merge_dir)?;

        let mut merged_outputs: Vec<(String, Vec<u8>)> = Vec::new();
        let mut conflicted_files: Vec<String> = Vec::new();

        for path in &modified_targeted {
            if !partial_set.contains(path.as_str()) {
                continue;
            }
            match merge_partial_file(
                &self.git,
                &self.snapshot.repo_root,
                &merge_dir,
                &backup.orig_index_tree,
                &backup.orig_worktree_tree,
                path,
                deleted_set.contains(path.as_str()),
            )? {
                MergeFileResult::Clean(bytes) => merged_outputs.push((path.clone(), bytes)),
                MergeFileResult::Conflict => conflicted_files.push(path.clone()),
            }
        }

        if !conflicted_files.is_empty() {
            let patch_path = write_conflict_patch(
                &self.git,
                &backup.run_dir,
                &backup.orig_index_tree,
                &backup.orig_worktree_tree,
                &conflicted_files,
            )?;
            let backup_ref = Some(backup.backup_ref.clone());
            if revert_on_error {
                // Keep `run_dir` & `backup_ref` intact so `RecoveryInfo.patch_path` stays on disk.
                self.rollback(true)?;
            } else {
                // Even under `--no-revert`, restore all non-conflicted hidden unstaged files so
                // unrelated unstaged edits across the repo are never lost, and keep recovery data.
                let skip: HashSet<&str> = modified_targeted.iter().map(String::as_str).collect();
                self.restore_untouched_unstaged(&skip)?;
                self.hidden = false;
                self.cleanup_artifacts(true);
            }
            return Ok(ApplyOutcome::Conflict(RecoveryInfo {
                patch_path: Some(patch_path),
                backup_ref,
                conflicted_files,
            }));
        }

        // 1. Stage `ours` (staged + linter fixes) for every modified targeted file.
        if !modified_targeted.is_empty() {
            let stdin = encode_nul_paths(modified_targeted.iter().map(String::as_str));
            self.git.run_with_stdin(
                &["add", "--pathspec-from-file=-", "--pathspec-file-nul"],
                Some(&stdin),
            )?;
        }

        // 2. Write 3-way merged bytes back to working tree so unstaged edits return cleanly.
        for (path, bytes) in merged_outputs {
            fs::write(self.snapshot.repo_root.join(&path), bytes)?;
        }

        // 3. Restore all untouched unstaged tracked files directly from backup.index (B).
        let modified_set: HashSet<&str> = modified_targeted.iter().map(String::as_str).collect();
        let untouched_restore: Vec<&str> = self
            .snapshot
            .unstaged_tracked
            .iter()
            .map(String::as_str)
            .filter(|p| !modified_set.contains(p) && !deleted_set.contains(p))
            .collect();

        if !untouched_restore.is_empty() {
            let backup_git = self.git.with_index(&backup.backup_index);
            let stdin = encode_nul_paths(untouched_restore);
            backup_git.run_with_stdin(&["checkout-index", "-f", "-z", "--stdin"], Some(&stdin))?;
        }

        for del in &self.snapshot.worktree_deleted {
            if !modified_set.contains(del.as_str()) {
                let _ = fs::remove_file(self.snapshot.repo_root.join(del));
            }
        }

        // 4. Reject empty commits unless `allow_empty` is enabled.
        if !allow_empty && self.is_staged_diff_empty()? {
            if revert_on_error {
                self.rollback(false)?;
            } else {
                self.cleanup_artifacts(false);
            }
            return Ok(ApplyOutcome::EmptyCommit);
        }

        self.cleanup_artifacts(false);
        Ok(ApplyOutcome::Clean {
            modified_files: modified_targeted,
        })
    }

    /// Used when `stash: true, revert: false` and a run fails/cancels before staging:
    /// restores every hidden unstaged file not touched by tasks, and preserves the backup ref +
    /// patch on disk if any hidden unstaged file was overwritten by a task so zero user work is
    /// ever lost.
    pub fn restore_hidden_preserving_task_edits(&mut self) -> Result<(), GitError> {
        if !self.hidden || self.backup.is_none() {
            self.cleanup_artifacts(false);
            return Ok(());
        }

        let raw_diff = self.git.run(&["diff", "--name-only", "-z"])?;
        let task_modified: HashSet<String> = raw_diff
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .filter_map(|s| String::from_utf8(s.to_vec()).ok())
            .collect();
        let skip: HashSet<&str> = task_modified.iter().map(String::as_str).collect();

        self.restore_untouched_unstaged(&skip)?;

        let overlapping: Vec<String> = self
            .snapshot
            .unstaged_tracked
            .iter()
            .filter(|p| skip.contains(p.as_str()))
            .cloned()
            .collect();

        let preserve = if !overlapping.is_empty()
            && let Some(ref backup) = self.backup
        {
            let _ = write_conflict_patch(
                &self.git,
                &backup.run_dir,
                &backup.orig_index_tree,
                &backup.orig_worktree_tree,
                &overlapping,
            );
            true
        } else {
            false
        };

        self.hidden = false;
        self.cleanup_artifacts(preserve);
        Ok(())
    }

    fn restore_untouched_unstaged(&self, skip: &HashSet<&str>) -> Result<(), GitError> {
        let Some(ref backup) = self.backup else {
            return Ok(());
        };
        let deleted_set: HashSet<&str> = self
            .snapshot
            .worktree_deleted
            .iter()
            .map(String::as_str)
            .collect();
        let to_restore: Vec<&str> = self
            .snapshot
            .unstaged_tracked
            .iter()
            .map(String::as_str)
            .filter(|p| !skip.contains(p) && !deleted_set.contains(p))
            .collect();

        if !to_restore.is_empty() {
            let backup_git = self.git.with_index(&backup.backup_index);
            let stdin = encode_nul_paths(to_restore);
            backup_git.run_with_stdin(&["checkout-index", "-f", "-z", "--stdin"], Some(&stdin))?;
        }

        for del in &self.snapshot.worktree_deleted {
            if !skip.contains(del.as_str()) {
                let _ = fs::remove_file(self.snapshot.repo_root.join(del));
            }
        }
        Ok(())
    }

    fn is_staged_diff_empty(&self) -> Result<bool, GitError> {
        if self.snapshot.has_head {
            let diff_cached = self.git.raw(&["diff", "--cached", "--quiet"], None)?;
            Ok(diff_cached.status.success())
        } else {
            let tree = self.git.run_string(&["write-tree"])?;
            Ok(tree == EMPTY_TREE_OID_SHA1 || tree == EMPTY_TREE_OID_SHA256)
        }
    }

    /// Phase 6: Atomically restore exact pre-run index (O) and tracked worktree (B).
    /// Never calls `git reset --hard`, preserving `MERGE_HEAD`, `REBASE_HEAD`, and untracked files.
    pub fn rollback(&mut self, preserve_recovery: bool) -> Result<(), GitError> {
        if let Some(ref backup) = self.backup {
            self.git
                .run(&["read-tree", "--reset", &backup.orig_index_tree])?;

            let backup_git = self.git.with_index(&backup.backup_index);
            backup_git.run(&["checkout-index", "-f", "-a"])?;

            for del in &self.snapshot.worktree_deleted {
                let _ = fs::remove_file(self.snapshot.repo_root.join(del));
            }
        }

        self.hidden = false;
        self.cleanup_artifacts(preserve_recovery);
        Ok(())
    }

    pub fn cleanup_artifacts(&mut self, preserve_recovery: bool) {
        if let Some(backup) = self.backup.take()
            && !preserve_recovery
        {
            let _ = self
                .git
                .raw(&["update-ref", "-d", &backup.backup_ref], None);
            let _ = fs::remove_dir_all(&backup.run_dir);
        }
        self.finalized = true;
    }
}

impl Drop for GitSession {
    fn drop(&mut self) {
        if !self.finalized && self.hidden {
            let _ = self.rollback(false);
        } else if !self.finalized {
            self.cleanup_artifacts(false);
        }
    }
}

/// Lightweight deterministic fingerprint (`(len, fnv1a_64)`) of a file or symlink on disk.
/// Returns `None` if the path does not exist.
fn file_fingerprint(path: &std::path::Path) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    let bytes = if meta.file_type().is_symlink() {
        fs::read_link(path)
            .ok()?
            .to_string_lossy()
            .into_owned()
            .into_bytes()
    } else if meta.file_type().is_file() {
        fs::read(path).ok()?
    } else {
        return None;
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in &bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some((bytes.len() as u64, hash))
}
