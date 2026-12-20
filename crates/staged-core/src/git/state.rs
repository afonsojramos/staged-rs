use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::inspect::{RepoLock, RepoSnapshot};
use super::merge::{MergeFileResult, merge_partial_file, write_conflict_patch};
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
    Clean { modified_files: Vec<String> },
    FailedOnChanges { modified_files: Vec<String> },
    EmptyCommit,
    Conflict(RecoveryInfo),
}

struct BackupState {
    run_dir: PathBuf,
    backup_index: PathBuf,
    backup_ref: String,
    /// Commit `backup_ref` was created at; cleanup deletes the ref only while it still points here.
    backup_commit: String,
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
    pre_task_fingerprints: Option<HashMap<String, Option<(u64, u64)>>>,
    /// Exact repo-relative paths hidden during `hide_unstaged()` (tracked for targeted restore).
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

    /// Snapshot current disk contents of `targeted_files` before tasks run whenever unstaged
    /// edits are not hidden (e.g. `--no-stash`, `--no-hide-partially-staged`, or `--diff`), so we
    /// only treat actual post-task mutations as modified.
    pub fn snapshot_pre_task_worktree(&mut self) {
        // Tracked files that differ from the index right before the tasks run: unstaged edits
        // that were not hidden, and intent-to-add files. Every other tracked file equals the
        // index, so after the tasks `git diff` alone shows what they changed.
        let hidden: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        let visible: Vec<&String> = self
            .snapshot
            .unstaged_tracked
            .iter()
            .chain(&self.snapshot.intent_to_add)
            .filter(|path| !hidden.contains(path.as_str()))
            .collect();
        let mut map = HashMap::with_capacity(visible.len());
        for path in visible {
            map.insert(
                path.clone(),
                file_fingerprint(&self.snapshot.repo_root.join(path)),
            );
        }
        self.pre_task_fingerprints = Some(map);
    }

    /// Tracked files whose content the tasks changed, in any part of the repository.
    ///
    /// lint-staged stages every tracked file a task changes, not only the matched ones, so
    /// generated files and lockfiles join the commit. For `git commit <paths>` it stages only
    /// matched files, because the other paths are not part of that commit.
    fn task_modified_paths(
        &self,
        targeted_files: &BTreeSet<String>,
    ) -> Result<Vec<String>, GitError> {
        let raw_diff = self.git.run(&["diff", "--name-only", "-z"])?;
        let before = self.pre_task_fingerprints.as_ref();
        let only_matched = self.pending_default_index().is_some();
        Ok(raw_diff
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .filter_map(|s| String::from_utf8(s.to_vec()).ok())
            .filter(|path| match before.and_then(|map| map.get(path)) {
                None => true,
                Some(fingerprint) => {
                    *fingerprint != file_fingerprint(&self.snapshot.repo_root.join(path))
                }
            })
            .filter(|path| !only_matched || targeted_files.contains(path))
            .collect())
    }

    pub fn snapshot(&self) -> &RepoSnapshot {
        &self.snapshot
    }

    pub fn backup_ref(&self) -> Option<&str> {
        self.backup.as_ref().map(|b| b.backup_ref.as_str())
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
            return Ok(Some(b.backup_ref.clone()));
        }

        let (run_id, run_dir) = create_run_dir(&self.snapshot.git_dir)?;
        match self.write_backup(&run_id, &run_dir) {
            Ok(backup) => {
                let backup_ref = backup.backup_ref.clone();
                self.backup = Some(backup);
                Ok(Some(backup_ref))
            }
            Err(err) => {
                // Nothing is hidden yet, so the scratch directory holds no user data.
                let _ = fs::remove_dir_all(&run_dir);
                Err(err)
            }
        }
    }

    fn write_backup(&self, run_id: &str, run_dir: &Path) -> Result<BackupState, GitError> {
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

        Ok(BackupState {
            run_dir: run_dir.to_path_buf(),
            backup_index,
            backup_ref,
            backup_commit,
            orig_index_tree,
            orig_worktree_tree,
            stash_compatible: head.is_some(),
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
    pub fn hide_unstaged(
        &mut self,
        hide_partially_staged: bool,
        hide_all_unstaged: bool,
    ) -> Result<usize, GitError> {
        if !self.stash_enabled || self.hidden {
            return Ok(0);
        }
        if !hide_partially_staged && !hide_all_unstaged {
            return Ok(0);
        }
        if self.backup.is_none() {
            self.create_backup()?;
        }

        let paths_to_hide: Vec<String> = if hide_all_unstaged {
            self.snapshot.unstaged_tracked.clone()
        } else {
            self.snapshot.partially_staged.clone()
        };

        let count = paths_to_hide.len();
        self.hidden_paths.clone_from(&paths_to_hide);
        // Mark hidden BEFORE mutating the working tree so a midway checkout-index error still
        // triggers atomic rollback in Drop instead of deleting the backup.
        self.hidden = true;
        if count > 0 {
            let stdin = encode_nul_paths(paths_to_hide.iter().map(String::as_str));
            self.git
                .run_with_stdin(&["checkout-index", "-f", "-z", "--stdin"], Some(&stdin))?;
        }
        Ok(count)
    }

    /// Phase 5: Re-stage targeted edits, 3-way merge modified partially-staged files, and restore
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
        let modified = self.task_modified_paths(targeted_files)?;

        if fail_on_changes && !modified.is_empty() {
            if revert_on_error && self.stash_enabled {
                self.rollback(false)?;
            } else {
                self.restore_hidden_preserving_task_edits()?;
            }
            return Ok(ApplyOutcome::FailedOnChanges {
                modified_files: modified,
            });
        }

        // `--diff` mode: never mutate the index or stash.
        if !stage_changes {
            self.cleanup_artifacts(false);
            return Ok(ApplyOutcome::Clean {
                modified_files: modified,
            });
        }

        // `--no-stash` or `--no-hide-partially-staged` (without `--hide-unstaged`): skip 3-way
        // merge and re-stage targeted modified files directly.
        if !self.stash_enabled || !self.hidden {
            self.stage_paths(&modified)?;
            if !allow_empty && self.is_staged_diff_empty()? {
                if revert_on_error && self.stash_enabled {
                    self.rollback(false)?;
                } else {
                    self.cleanup_artifacts(false);
                }
                return Ok(ApplyOutcome::EmptyCommit);
            }
            self.cleanup_artifacts(false);
            return Ok(ApplyOutcome::Clean {
                modified_files: modified,
            });
        }

        let backup = self
            .backup
            .as_ref()
            .expect("backup must exist when stash_enabled is true");

        // Hidden files that tasks changed get their unstaged edits back through a 3-way merge.
        let hidden_set: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        let deleted_set: HashSet<&str> = self
            .snapshot
            .worktree_deleted
            .iter()
            .map(String::as_str)
            .collect();

        let merge_dir = backup.run_dir.join("merge");
        fs::create_dir_all(&merge_dir)?;

        let mut merged_outputs: Vec<(String, Vec<u8>, bool)> = Vec::new();
        let mut conflicted_files: Vec<String> = Vec::new();

        for path in &modified {
            if !hidden_set.contains(path.as_str()) {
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
                MergeFileResult::Clean { bytes, executable } => {
                    merged_outputs.push((path.clone(), bytes, executable));
                }
                MergeFileResult::Conflict => conflicted_files.push(path.clone()),
            }
        }

        if !conflicted_files.is_empty() {
            let backup_ref = backup.backup_ref.clone();
            let backup_commit = backup.backup_commit.clone();
            let backup_dir = backup.run_dir.clone();
            let stash_compatible = backup.stash_compatible;
            // The patch must still exist when the caller reports it (vite-plus#3356). After a
            // full rollback it is the only artifact left, so it goes to one fixed path per
            // worktree that the next conflict overwrites; the run lock serializes writers.
            // Otherwise it stays beside the preserved backup.
            let patch_destination = if revert_on_error {
                self.snapshot.git_dir.join(CONFLICT_PATCH_FILE_NAME)
            } else {
                backup.run_dir.join(RUN_PATCH_FILE_NAME)
            };
            let patch_path = write_conflict_patch(
                &self.git,
                &patch_destination,
                &backup.orig_index_tree,
                &backup.orig_worktree_tree,
                &conflicted_files,
            )?;
            let backup_kept = if revert_on_error {
                // The original index and working tree are back, so the backup is redundant.
                self.rollback(false)?
            } else {
                // Even under `--no-revert`, restore all non-conflicted hidden unstaged files so
                // unrelated unstaged edits across the repo are never lost, and keep recovery data.
                let skip: HashSet<&str> = modified.iter().map(String::as_str).collect();
                self.restore_untouched_unstaged(&skip)?;
                self.hidden = false;
                self.cleanup_artifacts(true);
                true
            };
            return Ok(ApplyOutcome::Conflict(RecoveryInfo {
                patch_path: Some(patch_path),
                backup_ref: backup_kept.then_some(backup_ref),
                backup_commit: backup_kept.then_some(backup_commit),
                stash_compatible,
                restored: revert_on_error,
                backup_dir: backup_kept.then_some(backup_dir),
                conflicted_files,
            }));
        }

        // 1. Stage `ours` (staged + linter fixes) for every modified targeted file.
        self.stage_paths(&modified)?;

        // 2. Write 3-way merged bytes back to working tree so unstaged edits return cleanly,
        // preserving any unstaged executable-bit change from Theirs (B).
        for (path, bytes, executable) in merged_outputs {
            let abs = self.snapshot.repo_root.join(&path);
            fs::write(&abs, bytes)?;
            apply_executable_bit(&abs, executable);
        }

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
            modified_files: modified,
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
                &backup.run_dir.join(RUN_PATCH_FILE_NAME),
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
            let _ = self.git.raw(
                &[
                    "update-ref",
                    "--no-deref",
                    "-d",
                    &backup.backup_ref,
                    &backup.backup_commit,
                ],
                None,
            );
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
        if !self.finalized && self.hidden {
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
