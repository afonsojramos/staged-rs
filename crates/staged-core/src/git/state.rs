use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::inspect::{RepoLock, RepoSnapshot};
use super::merge::{MergeFileResult, PartialMergeBatch, merge_partial_files, write_conflict_patch};
use super::{Git, GitError, encode_nul_paths};

/// Well-known SHA-1 OID of Git's empty tree object (`git hash-object -t tree /dev/null`).
const EMPTY_TREE_OID_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// Well-known SHA-256 OID of Git's empty tree object.
const EMPTY_TREE_OID_SHA256: &str =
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

struct BackupState {
    run_dir: PathBuf,
    backup_index: PathBuf,
    /// Pinned under `refs/staged-backup/<id>` when backup stashing is enabled; `None` when
    /// `--no-stash` only created a scratch snapshot to hide and restore unstaged edits.
    backup_ref: Option<String>,
    /// Commit `backup_ref` was created at; cleanup deletes the ref only while it still points here.
    backup_commit: Option<String>,
    /// Exact pre-run staged index tree (Base O).
    orig_index_tree: String,
    /// Exact pre-run tracked working tree (Theirs B).
    orig_worktree_tree: String,
    stash_compatible: bool,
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
    pre_task_fingerprints: Option<HashMap<String, Option<Fingerprint>>>,
    /// Exact repo-relative paths hidden during `hide_unstaged()`, which restoring follows.
    hidden_paths: Vec<String>,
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
            hidden_paths: Vec::new(),
            hidden: false,
            finalized: false,
        }
    }

    /// Record which tracked files differ from the index right before the tasks run, and their
    /// content. Comparing the same `git diff` after the tasks then shows exactly what the tasks
    /// changed, like lint-staged's before and after diffs, whatever the mode: hidden or visible
    /// unstaged edits, `--diff`, intent-to-add files, or submodules.
    pub fn snapshot_pre_task_worktree(&mut self) -> Result<(), GitError> {
        let before = self.worktree_changes()?;
        let mut map = HashMap::with_capacity(before.len());
        for path in before {
            let fingerprint = file_fingerprint(&self.snapshot.repo_root.join(&path));
            map.insert(path, fingerprint);
        }
        self.pre_task_fingerprints = Some(map);
        Ok(())
    }

    /// Tracked files that differ from the index. Submodules are left out, as in inspection, and
    /// renames are not paired, so a deleted file is reported under its own name.
    fn worktree_changes(&self) -> Result<Vec<String>, GitError> {
        let raw = self.git.run(&[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
        ])?;
        Ok(raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .filter_map(|s| String::from_utf8(s.to_vec()).ok())
            .collect())
    }

    /// Tracked files whose content or executable bit the tasks changed, anywhere in the
    /// repository. Empty when no tasks ran.
    fn task_changes(&self) -> Result<Vec<String>, GitError> {
        let Some(before) = self.pre_task_fingerprints.as_ref() else {
            return Ok(Vec::new());
        };
        Ok(self
            .worktree_changes()?
            .into_iter()
            .filter(|path| match before.get(path) {
                None => true,
                Some(fingerprint) => {
                    *fingerprint != file_fingerprint(&self.snapshot.repo_root.join(path))
                }
            })
            .collect())
    }

    pub fn snapshot(&self) -> &RepoSnapshot {
        &self.snapshot
    }

    pub fn backup_ref(&self) -> Option<&str> {
        self.backup.as_ref().and_then(|b| b.backup_ref.as_deref())
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    /// The index file Git passed as `GIT_INDEX_FILE`, if Git has since deleted it.
    ///
    /// Under `git commit -a`, `-i`, or `--only`, that file is Git's own lock file (for example
    /// `.git/index.lock`). Git deletes it when its commit dies, for example on a signal or an
    /// IDE's cancel. Writing to the path afterwards re-creates the lock file and blocks every
    /// later `git add`.
    pub fn discarded_index(&self) -> Option<&Path> {
        self.snapshot
            .explicit_index_env
            .as_deref()
            .filter(|index| !index.exists())
    }

    pub fn mark_finalized(&mut self) {
        self.finalized = true;
    }

    /// Phase 2: Snapshot Base (O) and Theirs (B) into the Git object DB without touching
    /// `refs/stash`, which every worktree of the repository shares.
    pub fn create_backup(&mut self) -> Result<Option<String>, GitError> {
        if !self.stash_enabled {
            return Ok(None);
        }
        if let Some(ref b) = self.backup {
            return Ok(b.backup_ref.clone());
        }

        let (run_id, run_dir) = create_run_dir(&self.snapshot.git_dir)?;
        match self.write_backup(&run_id, &run_dir, true) {
            Ok(backup) => {
                let backup_ref = backup.backup_ref.clone();
                self.backup = Some(backup);
                Ok(backup_ref)
            }
            Err(err) => {
                // Nothing is hidden yet, so the scratch directory holds no user data.
                let _ = fs::remove_dir_all(&run_dir);
                Err(err)
            }
        }
    }

    /// Create an unpinned scratch snapshot (`backup.index`, Base O, Theirs B) without writing any
    /// Git ref. Used under `--no-stash` so partially-staged unstaged edits can still be hidden
    /// before tasks run and 3-way merged back afterward, matching `lint-staged` 17.
    fn create_unpinned_backup(&mut self) -> Result<(), GitError> {
        if self.backup.is_some() {
            return Ok(());
        }
        let (run_id, run_dir) = create_run_dir(&self.snapshot.git_dir)?;
        match self.write_backup(&run_id, &run_dir, false) {
            Ok(backup) => {
                self.backup = Some(backup);
                Ok(())
            }
            Err(err) => {
                let _ = fs::remove_dir_all(&run_dir);
                Err(err)
            }
        }
    }

    fn write_backup(
        &self,
        run_id: &str,
        run_dir: &Path,
        pin_ref: bool,
    ) -> Result<BackupState, GitError> {
        // Base O: exact pre-run staged index (operates on GIT_INDEX_FILE when set).
        let orig_index_tree = self.git.run_string(&["write-tree"])?;

        // Copy the real index into an isolated index file. When there are no unstaged edits to
        // tracked files, the copy already equals the tracked working tree (B == O), which saves
        // `add -u` and a second `write-tree`.
        let backup_index = run_dir.join("backup.index");
        fs::copy(&self.snapshot.index_file, &backup_index)?;

        let orig_worktree_tree = if self.snapshot.unstaged_tracked.is_empty() {
            orig_index_tree.clone()
        } else {
            let backup_git = self.git.with_index(&backup_index);
            backup_git.run(&["add", "-u"])?;
            backup_git.run_string(&["write-tree"])?
        };

        let (backup_ref, backup_commit, stash_compatible) = if pin_ref {
            // Shape the backup like `git stash create` output so a user can restore it from any
            // worktree with `git stash apply --index <ref>` after an interrupted run: the worktree
            // commit (tree B) has parents [HEAD, I], and the index commit I (tree O) has parent HEAD.
            // Without HEAD (initial commit) there is nothing for `git stash` to apply onto, so the
            // commits are parentless and only pin the trees against `git gc`.
            let message = format!("staged automatic backup ({run_id})");
            let index_message = format!("index on {message}");
            let head = self.snapshot.head_oid.as_deref();
            let backup_commit = if let Some(head) = head {
                let index_commit = self.commit_tree(&orig_index_tree, &[head], &index_message)?;
                self.commit_tree(&orig_worktree_tree, &[head, &index_commit], &message)?
            } else if orig_worktree_tree == orig_index_tree {
                self.commit_tree(&orig_index_tree, &[], &message)?
            } else {
                let index_commit = self.commit_tree(&orig_index_tree, &[], &index_message)?;
                self.commit_tree(&orig_worktree_tree, &[&index_commit], &message)?
            };

            // The empty <old-oid> makes `update-ref` refuse to overwrite an existing ref, so an ID
            // collision with a run in any worktree fails safely before anything is hidden.
            let backup_ref = format!("{BACKUP_REF_PREFIX}{run_id}");
            self.git
                .run(&["update-ref", "--no-deref", &backup_ref, &backup_commit, ""])?;
            (Some(backup_ref), Some(backup_commit), head.is_some())
        } else {
            (None, None, false)
        };

        Ok(BackupState {
            run_dir: run_dir.to_path_buf(),
            backup_index,
            backup_ref,
            backup_commit,
            orig_index_tree,
            orig_worktree_tree,
            stash_compatible,
        })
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

    /// Phase 3: Check out exact staged snapshots for tracked files that have unstaged changes.
    /// When `hide_all_unstaged` is `true`, hides all `unstaged_tracked` files; when `false` and
    /// `hide_partially_staged` is `true`, hides only partially-staged files.
    /// Works even when `stash_enabled` is `false` (`--no-stash`), using an unpinned scratch
    /// snapshot so tasks still see only the staged hunks of partially-staged files.
    pub fn hide_unstaged(
        &mut self,
        hide_partially_staged: bool,
        hide_all_unstaged: bool,
    ) -> Result<usize, GitError> {
        if self.hidden || (!hide_partially_staged && !hide_all_unstaged) {
            return Ok(0);
        }

        let paths_to_hide: Vec<String> = if hide_all_unstaged {
            self.snapshot.unstaged_tracked.clone()
        } else {
            self.snapshot.partially_staged.clone()
        };

        let count = paths_to_hide.len();
        if count == 0 {
            return Ok(0);
        }

        if self.backup.is_none() {
            if self.stash_enabled {
                self.create_backup()?;
            } else {
                self.create_unpinned_backup()?;
            }
        }

        self.hidden_paths.clone_from(&paths_to_hide);
        // Mark hidden BEFORE mutating the working tree so a midway checkout-index error still
        // triggers atomic rollback in Drop instead of deleting the backup.
        self.hidden = true;
        let stdin = encode_nul_paths(paths_to_hide.iter().map(String::as_str));
        self.git
            .run_with_stdin(&["checkout-index", "-f", "-z", "--stdin"], Some(&stdin))?;
        Ok(count)
    }

    /// Phase 5: Stage the tasks' changes, 3-way merge the hidden files they changed, and restore
    /// untouched hidden edits. When `opts.stage_changes` is `false` (e.g. `--diff` mode), checks
    /// `--fail-on-changes` without mutating the Git index.
    pub fn apply_and_merge(
        &mut self,
        targeted_files: &BTreeSet<String>,
        opts: ApplyOptions,
    ) -> Result<ApplyOutcome, GitError> {
        let ApplyOptions {
            fail_on_changes,
            allow_empty,
            revert_on_error,
            stage_changes,
        } = opts;
        // lint-staged stages every tracked file a task changes, not only the matched ones, so
        // generated files and lockfiles join the commit. For `git commit <paths>` it stages
        // only matched files, because the other paths are not part of that commit.
        let changed = self.task_changes()?;
        let modified: Vec<String> = if self.pending_default_index().is_some() {
            changed
                .iter()
                .filter(|path| targeted_files.contains(*path))
                .cloned()
                .collect()
        } else {
            changed.clone()
        };

        if fail_on_changes && !modified.is_empty() {
            let recovery = if revert_on_error && self.stash_enabled {
                self.rollback(false)?;
                None
            } else {
                self.keep_changes(&changed)?
            };
            return Ok(ApplyOutcome::FailedOnChanges {
                modified_files: modified,
                recovery,
            });
        }

        // `--diff` mode: never mutate the index or stash.
        if !stage_changes {
            self.cleanup_artifacts(false);
            return Ok(ApplyOutcome::Clean {
                modified_files: modified,
            });
        }

        // No hidden files to merge: stage the changed files directly.
        if !self.hidden {
            self.stage_paths(&modified)?;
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

        let (merged_outputs, conflicted_files) = self.merge_hidden_changes(&modified)?;
        let backup = self
            .backup
            .as_ref()
            .expect("backup must exist when hidden is true");
        let hidden_set: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        let deleted_set: HashSet<&str> = self
            .snapshot
            .worktree_deleted
            .iter()
            .map(String::as_str)
            .collect();

        if !conflicted_files.is_empty() {
            let can_rollback = revert_on_error && self.stash_enabled;
            let backup_ref = backup.backup_ref.clone();
            let backup_commit = backup.backup_commit.clone();
            let backup_dir = backup.run_dir.clone();
            let stash_compatible = backup.stash_compatible;
            if can_rollback {
                // The patch must still exist when the caller reports it (vite-plus#3356). After a
                // full rollback it is the only artifact left, so it goes to one fixed path per
                // worktree that the next conflict overwrites; the run lock serializes writers.
                let patch_destination = self.snapshot.git_dir.join(CONFLICT_PATCH_FILE_NAME);
                let patch_path = write_conflict_patch(
                    &self.git,
                    &patch_destination,
                    &backup.orig_index_tree,
                    &backup.orig_worktree_tree,
                    &conflicted_files,
                )?;
                let backup_kept = self.rollback(false)?;
                return Ok(ApplyOutcome::Conflict(RecoveryInfo {
                    patch_path: Some(patch_path),
                    backup_ref: backup_kept.then_some(backup_ref).flatten(),
                    backup_commit: backup_kept.then_some(backup_commit).flatten(),
                    stash_compatible,
                    restored: true,
                    backup_dir: backup_kept.then_some(backup_dir),
                    conflicted_files,
                }));
            }

            // Write the conflict patch BEFORE mutating the index/worktree or clearing
            // `self.hidden`: if writing the patch fails, `Drop` still sees `self.hidden == true`
            // and restores the hidden unstaged edits instead of deleting `run_dir`.
            let has_pinned_backup = backup.backup_ref.is_some();
            let patch_destination = if has_pinned_backup {
                backup.run_dir.join(RUN_PATCH_FILE_NAME)
            } else {
                self.snapshot.git_dir.join(CONFLICT_PATCH_FILE_NAME)
            };
            let patch_path = write_conflict_patch(
                &self.git,
                &patch_destination,
                &backup.orig_index_tree,
                &backup.orig_worktree_tree,
                &conflicted_files,
            )?;

            // Cannot/will not roll back (`--no-revert` or `--no-stash`): stage the task changes,
            // merge back every unstaged edit that applies cleanly, and return the saved patch.
            self.stage_paths(&modified)?;
            self.write_merged(merged_outputs)?;
            let skip: HashSet<&str> = modified.iter().map(String::as_str).collect();
            self.restore_untouched_unstaged(&skip)?;
            self.hidden = false;

            let recovery = RecoveryInfo {
                patch_path: Some(patch_path),
                backup_ref,
                backup_commit,
                stash_compatible,
                restored: false,
                backup_dir: has_pinned_backup.then_some(backup_dir),
                conflicted_files,
            };
            self.cleanup_artifacts(has_pinned_backup);
            return Ok(ApplyOutcome::Conflict(recovery));
        }

        // 1. Stage `ours` (staged content + task changes) for every changed file.
        self.stage_paths(&modified)?;

        // 2. Write 3-way merged bytes back to working tree so unstaged edits return cleanly,
        // preserving any unstaged executable-bit change from Theirs (B).
        self.write_merged(merged_outputs)?;

        // 3. Restore all hidden unstaged tracked files NOT modified by tasks from backup.index (B).
        let modified_set: HashSet<&str> = modified.iter().map(String::as_str).collect();
        let untouched_restore: Vec<&str> = self
            .hidden_paths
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
            if hidden_set.contains(del.as_str()) && !modified_set.contains(del.as_str()) {
                let _ = fs::remove_file(self.snapshot.repo_root.join(del));
            }
        }
        self.hidden = false;

        // 4. Reject empty commits unless `allow_empty` is enabled. Like lint-staged, do not roll
        // back: the staged diff is already empty and unstaged edits are back in the working tree.
        if !allow_empty && self.is_staged_diff_empty()? {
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
        let changed = self.task_changes()?;
        let modified: Vec<String> = if self.pending_default_index().is_some() {
            changed
                .iter()
                .filter(|path| targeted_files.contains(*path))
                .cloned()
                .collect()
        } else {
            changed.clone()
        };
        self.stage_paths(&modified)?;
        let recovery = self.keep_changes(&changed)?;
        Ok((modified, recovery))
    }

    /// End a run without reverting (`--no-revert`, or `--fail-on-changes` without `--revert`):
    /// leave the task changes in the working tree, unstaged, and give back the hidden unstaged
    /// edits, merged into the files that tasks changed. Where an edit overlaps a task change,
    /// the task's version stays and the returned recovery info names the kept backup.
    pub fn keep_task_changes(&mut self) -> Result<Option<RecoveryInfo>, GitError> {
        let changed = if self.hidden {
            self.task_changes()?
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
        let (merged, conflicted) = self.merge_hidden_changes(changed)?;

        // Write the conflict patch BEFORE writing merged files or clearing `self.hidden`: if
        // writing the patch fails, `Drop` still sees `self.hidden == true` and recovers.
        let recovery = if conflicted.is_empty() {
            None
        } else {
            let backup = self.backup.as_ref().expect("checked above");
            let has_pinned_backup = backup.backup_ref.is_some();
            let patch_destination = if has_pinned_backup {
                backup.run_dir.join(RUN_PATCH_FILE_NAME)
            } else {
                self.snapshot.git_dir.join(CONFLICT_PATCH_FILE_NAME)
            };
            let patch_path = write_conflict_patch(
                &self.git,
                &patch_destination,
                &backup.orig_index_tree,
                &backup.orig_worktree_tree,
                &conflicted,
            )?;
            Some((
                has_pinned_backup,
                RecoveryInfo {
                    patch_path: Some(patch_path),
                    backup_ref: backup.backup_ref.clone(),
                    backup_commit: backup.backup_commit.clone(),
                    stash_compatible: backup.stash_compatible,
                    restored: false,
                    backup_dir: has_pinned_backup.then(|| backup.run_dir.clone()),
                    conflicted_files: conflicted,
                },
            ))
        };

        self.write_merged(merged)?;
        let skip: HashSet<&str> = changed.iter().map(String::as_str).collect();
        self.restore_untouched_unstaged(&skip)?;
        self.hidden = false;

        match recovery {
            None => {
                self.cleanup_artifacts(false);
                Ok(None)
            }
            Some((has_pinned_backup, info)) => {
                self.cleanup_artifacts(has_pinned_backup);
                Ok(Some(info))
            }
        }
    }

    /// 3-way merge the hidden unstaged edits of the `changed` files that were hidden into the
    /// tasks' versions. Returns the merged contents and the files whose edits overlap.
    fn merge_hidden_changes(
        &self,
        changed: &[String],
    ) -> Result<(Vec<MergedFile>, Vec<String>), GitError> {
        let Some(backup) = self.backup.as_ref() else {
            return Ok((Vec::new(), Vec::new()));
        };
        let hidden: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        let deleted: HashSet<&str> = self
            .snapshot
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
            return Ok((Vec::new(), Vec::new()));
        }

        let merge_dir = backup.run_dir.join("merge");
        fs::create_dir_all(&merge_dir)?;

        let merge_results = merge_partial_files(&PartialMergeBatch {
            git: &self.git,
            repo_root: &self.snapshot.repo_root,
            merge_dir: &merge_dir,
            backup_index: &backup.backup_index,
            orig_index_tree: &backup.orig_index_tree,
            orig_worktree_tree: &backup.orig_worktree_tree,
            paths: &merge_paths,
            worktree_deleted: &deleted,
        })?;

        let mut merged = Vec::new();
        let mut conflicted = Vec::new();
        for (path, outcome) in merge_paths.into_iter().zip(merge_results) {
            match outcome {
                MergeFileResult::Clean { bytes, executable } => {
                    merged.push((path.to_owned(), bytes, executable));
                }
                MergeFileResult::Conflict => conflicted.push(path.to_owned()),
            }
        }
        Ok((merged, conflicted))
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
            backup_git.run_with_stdin(&["checkout-index", "-f", "-z", "--stdin"], Some(&stdin))?;
        }

        let hidden_set: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        for del in &self.snapshot.worktree_deleted {
            if hidden_set.contains(del.as_str()) && !skip.contains(del.as_str()) {
                let _ = fs::remove_file(self.snapshot.repo_root.join(del));
            }
        }
        Ok(())
    }

    /// Stage `paths` from the working tree into the index Git gave this run.
    fn stage_paths(&self, paths: &[String]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        let stdin = encode_nul_paths(paths.iter().map(String::as_str));
        let add = ["add", "--pathspec-from-file=-", "--pathspec-file-nul"];
        self.git.run_with_stdin(&add, Some(&stdin))?;
        if let Some(default_index) = self.pending_default_index() {
            self.git
                .with_index(default_index)
                .run_with_stdin(&add, Some(&stdin))?;
        }
        Ok(())
    }

    /// The index Git installs after a `git commit <paths>` (`--only`) commit.
    ///
    /// For `--only`, Git runs the hook against a temporary index (`next-index-<pid>.lock`) that
    /// becomes the commit, while it holds `.git/index.lock` with the paths added for the real
    /// index it writes afterwards. Fixes staged only into the temporary index would leave the
    /// real index with the unfixed content, a diff that reverts them right after the commit.
    /// lint-staged stages them into both for the same reason.
    fn pending_default_index(&self) -> Option<PathBuf> {
        let active = self.snapshot.explicit_index_env.as_deref()?;
        let default_lock = self.snapshot.git_dir.join("index.lock");
        let is_lock = active.extension().is_some_and(|ext| ext == "lock");
        let same = |a: &Path, b: &Path| {
            a == b
                || fs::canonicalize(a)
                    .ok()
                    .zip(fs::canonicalize(b).ok())
                    .is_some_and(|(a, b)| a == b)
        };
        (is_lock && default_lock.exists() && !same(active, &default_lock)).then_some(default_lock)
    }

    fn is_staged_diff_empty(&self) -> Result<bool, GitError> {
        // A merge commit records a second parent even when its tree matches HEAD.
        if self.snapshot.git_dir.join("MERGE_HEAD").is_file() {
            return Ok(false);
        }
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
    /// Only checks out tracked paths that were hidden or actually differ from `B`, leaving
    /// unrelated mtimes and `--assume-unchanged` files untouched.
    ///
    /// Returns whether the backup ref and run directory were kept: always when
    /// `preserve_recovery` is set, and also when the restore set could not be computed, because
    /// then edits outside the hidden paths may not have been restored.
    pub fn rollback(&mut self, preserve_recovery: bool) -> Result<bool, GitError> {
        let mut restore_set_complete = true;
        if let Some(ref backup) = self.backup {
            // Compute the exact set of tracked paths currently diverging from Theirs (B)
            // before resetting the index.
            let deleted_set: HashSet<&str> = self
                .snapshot
                .worktree_deleted
                .iter()
                .map(String::as_str)
                .collect();
            let intent_set: HashSet<&str> = self
                .snapshot
                .intent_to_add
                .iter()
                .map(String::as_str)
                .collect();

            let mut to_restore: BTreeSet<String> = self
                .hidden_paths
                .iter()
                .filter(|p| !deleted_set.contains(p.as_str()) && !intent_set.contains(p.as_str()))
                .cloned()
                .collect();

            // The backup index holds B, so diffing the working tree against it finds every path
            // that diverges from B without reading the real index, which may be gone (below).
            let backup_git = self.git.with_index(&backup.backup_index);
            let diff = backup_git.run(&["diff", "--name-only", "-z"]);
            restore_set_complete = diff.is_ok();
            if let Ok(raw_diff) = diff {
                for path in raw_diff
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| String::from_utf8(s.to_vec()).ok())
                {
                    if !deleted_set.contains(path.as_str()) && !intent_set.contains(path.as_str()) {
                        to_restore.insert(path);
                    }
                }
            }

            // Under `git commit -a`, `-i`, or `--only`, Git passes its own lock file (for example
            // `.git/index.lock`) as `GIT_INDEX_FILE`. When a signal hits the whole process group,
            // Git deletes that file and exits before this rollback runs. Writing the index then
            // would re-create the lock file and block every later `git add`, and there is no
            // commit left for it to serve, so restore only the working tree.
            let index_discarded = self.discarded_index().is_some();

            if !index_discarded {
                self.git
                    .run(&["read-tree", "--reset", &backup.orig_index_tree])?;
            }

            if !index_discarded && !self.snapshot.intent_to_add.is_empty() {
                let stdin =
                    encode_nul_paths(self.snapshot.intent_to_add.iter().map(String::as_str));
                let _ = self.git.run_with_stdin(
                    &["add", "-N", "--pathspec-from-file=-", "--pathspec-file-nul"],
                    Some(&stdin),
                );
            }

            if !to_restore.is_empty() {
                let stdin = encode_nul_paths(to_restore.iter().map(String::as_str));
                backup_git
                    .run_with_stdin(&["checkout-index", "-f", "-z", "--stdin"], Some(&stdin))?;
            }

            for del in &self.snapshot.worktree_deleted {
                let _ = fs::remove_file(self.snapshot.repo_root.join(del));
            }
        }

        self.hidden = false;
        self.hidden_paths.clear();
        let keep = preserve_recovery || !restore_set_complete;
        self.cleanup_artifacts(keep);
        Ok(keep)
    }

    pub fn cleanup_artifacts(&mut self, preserve_recovery: bool) {
        if let Some(backup) = self.backup.take()
            && !preserve_recovery
        {
            // Compare-and-delete: once something else repoints the ref, it no longer holds this
            // run's backup, so leave it to whoever owns it now.
            if let (Some(backup_ref), Some(backup_commit)) =
                (&backup.backup_ref, &backup.backup_commit)
            {
                let _ = self.git.raw(
                    &["update-ref", "--no-deref", "-d", backup_ref, backup_commit],
                    None,
                );
            }
            let _ = fs::remove_dir_all(&backup.run_dir);
        }
        self.finalized = true;
    }
}

/// Namespace for backup refs. `refs/` is shared by every worktree of a repository, so each run
/// writes its own ref instead of pushing onto a shared list such as `refs/stash`, whose
/// positional indexes shift under concurrent writers (lint-staged#1877).
pub const BACKUP_REF_PREFIX: &str = "refs/staged-backup/";

/// Patch of the conflicting unstaged changes after a rollback, in the worktree's `git_dir`.
pub const CONFLICT_PATCH_FILE_NAME: &str = "staged-unstaged.patch";
/// Patch of conflicting unstaged changes kept inside a preserved run directory.
const RUN_PATCH_FILE_NAME: &str = "unstaged-conflict.patch";

/// Create this run's scratch directory inside the per-worktree `git_dir`.
///
/// `create_dir` (unlike `create_dir_all`) fails when the directory exists, so two runs never
/// share scratch space even if their IDs collide; a collision just draws a new ID.
fn create_run_dir(git_dir: &Path) -> Result<(String, PathBuf), GitError> {
    let mut collision = None;
    for _ in 0..8 {
        let run_id = new_run_id();
        let run_dir = git_dir.join(format!("staged-run-{run_id}"));
        match fs::create_dir(&run_dir) {
            Ok(()) => return Ok((run_id, run_dir)),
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

impl Drop for GitSession {
    fn drop(&mut self) {
        if !self.finalized && (self.hidden || (self.stash_enabled && self.backup.is_some())) {
            let _ = self.rollback(false);
        } else if !self.finalized {
            self.cleanup_artifacts(false);
        }
    }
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

/// `(length, FNV-1a hash, executable)` of a file's content.
type Fingerprint = (u64, u64, bool);

/// A 3-way merge result to write back: path, merged content, and executable bit.
type MergedFile = (String, Vec<u8>, bool);

/// Lightweight deterministic fingerprint (`(len, fnv1a_64, executable)`) of a file or symlink
/// on disk. Returns `None` if the path does not exist.
fn file_fingerprint(path: &std::path::Path) -> Option<Fingerprint> {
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
    Some((bytes.len() as u64, hash, is_executable(&meta)))
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.file_type().is_file() && meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}
