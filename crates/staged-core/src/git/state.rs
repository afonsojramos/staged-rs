use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::inspect::{Details, RepoLock, RepoSnapshot};
use super::interrupted::{AtRisk, Progress, Vaulted, delete_run_dir, now_nanos};
use super::merge::{MergeFileResult, PartialMergeBatch, merge_partial_files, write_conflict_patch};
use super::restore::{Left, Restore, is_version_of, with_options};
use super::{Git, GitError, encode_nul_paths, join_scoped};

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

/// What the tasks of a run changed.
#[derive(Debug, Default)]
struct TaskChanges {
    /// Tracked files whose content or executable bit changed on disk, and that are not staged.
    unstaged: Vec<String>,
    /// Files that a task changed and staged completely, so they equal the index.
    self_staged: Vec<String>,
    /// Paths whose index entry changed. A task can also stage a deletion, or a part of a file.
    index: Vec<String>,
}

impl TaskChanges {
    fn is_empty(&self) -> bool {
        self.unstaged.is_empty() && self.index.is_empty()
    }

    /// Every tracked file that is not as it was.
    fn files(&self) -> Vec<String> {
        [self.unstaged.as_slice(), &self.self_staged].concat()
    }
}

/// How the hidden edits of the files that tasks changed come back.
struct HiddenMerge<'a> {
    files: Vec<MergedFile>,
    conflicted: Vec<String>,
    /// The changed files, except those whose hidden version is restored as it was.
    settled: HashSet<&'a str>,
}

struct IndexChange {
    path: String,
    deleted: bool,
}

struct BackupState {
    run_id: String,
    run_dir: PathBuf,
    /// Copy of the original index (Base O). Only exists when tracked files have unstaged edits.
    base_index: PathBuf,
    /// Index of the tracked working tree (Theirs B).
    backup_index: PathBuf,
    /// Isolated index containing hidden untracked files when `--hide-all` is enabled.
    untracked_index: Option<PathBuf>,
    /// Tree OID of hidden untracked files (`U`), pinned as the 3rd parent of the stash-compatible
    /// backup commit when `HEAD` exists.
    orig_untracked_tree: Option<String>,
    /// Exact raw filesystem fingerprints captured for each untracked file at backup time so
    /// `hide_unstaged` detects concurrent saves between `create_backup` and hiding.
    untracked_fingerprints: HashMap<String, RawEntryFingerprint>,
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
    /// Copies of the files that the user took out of Git and kept on disk ([`Details::kept`]).
    /// They come first in the vault, before the files that `--hide-all` moves there.
    kept_copies: Vec<VaultedFile>,
}

/// An untracked filesystem entry moved into `<run_dir>/untracked-vault/` while hidden.
/// Keeping the real entry in private storage preserves raw bytes (no clean/smudge filters),
/// exact Unix permissions (e.g. `0600` or `core.filemode=false`), and symlinks
/// (`core.symlinks=false`), while `untracked.index` + the 3rd parent commit preserve
/// `git stash apply --index` compatibility.
#[derive(Debug, Clone)]
pub(crate) struct VaultedFile {
    repo_path: String,
    vault_path: PathBuf,
    is_symlink: bool,
    #[cfg(windows)]
    is_symlink_dir: bool,
}

impl VaultedFile {
    /// The entry with this index in the vault of `run_dir`, or `None` when it is not there.
    pub(crate) fn in_vault(
        run_dir: &Path,
        index: usize,
        repo_path: &str,
    ) -> std::io::Result<Option<Self>> {
        let vault_path = run_dir
            .join(UNTRACKED_VAULT_DIR_NAME)
            .join(index.to_string());
        let meta = match fs::symlink_metadata(&vault_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(Some(Self {
            repo_path: repo_path.to_owned(),
            vault_path,
            is_symlink: meta.file_type().is_symlink(),
            #[cfg(windows)]
            is_symlink_dir: {
                use std::os::windows::fs::FileTypeExt;
                meta.file_type().is_symlink_dir()
            },
        }))
    }

    /// Whether the working tree has exactly this file.
    pub(crate) fn is_in_place(&self, repo_root: &Path) -> bool {
        let read = |path: &Path| raw_entry_fingerprint(path).ok().flatten();
        let vaulted = read(&self.vault_path);
        vaulted.is_some() && vaulted == read(&repo_root.join(&self.repo_path))
    }

    /// Put a copy into the working tree unless something else is in its place, and keep the entry
    /// in the vault. Returns whether the file is back.
    pub(crate) fn restore_copy(
        &self,
        repo_root: &Path,
        scratch_dir: &Path,
    ) -> std::io::Result<bool> {
        fs::create_dir_all(scratch_dir)?;
        // The copy is complete before it gets its name.
        let copy = Self {
            vault_path: scratch_dir.join("untracked"),
            ..self.clone()
        };
        remove_path_if_exists(&copy.vault_path)?;
        copy_entry_exact(
            &self.vault_path,
            &copy.vault_path,
            true,
            #[cfg(windows)]
            self.is_symlink_dir,
        )?;
        let status = restore_vaulted_no_overwrite(repo_root, &copy)?;
        Ok(matches!(status, RestoreStatus::Restored))
    }
}

/// Manages the lifecycle of a single staged-file run.
/// Dropping before `apply_and_merge()` or `rollback()` triggers a best-effort rollback automatically.
pub struct GitSession {
    git: Git,
    snapshot: RepoSnapshot,
    details: Details,
    /// Whether `--all` or `--diff` chose the files, so that tasks also change files that are not
    /// staged.
    chooses_files: bool,
    lock: RepoLock,
    stash_enabled: bool,
    /// Whether an error undoes what the tasks changed. Hidden edits always come back.
    reverts: bool,
    include_untracked: bool,
    backup: Option<BackupState>,
    /// Pre-task disk fingerprints used in `--no-stash` mode so pre-existing unstaged edits on
    /// partially-staged files are not mistaken for task mutations.
    pre_task_fingerprints: Option<HashMap<String, Option<Fingerprint>>>,
    /// `None` when no code of a resolver ran.
    resolver: Option<ResolverWatch>,
    /// Tree of the index right before the tasks. `None` when nothing needs the comparison.
    pre_task_index_tree: Option<String>,
    /// Checksum of the index file at the same moment, which usually shows that no comparison is
    /// needed.
    pre_task_index_checksum: Option<Vec<u8>>,
    /// Whether the tasks left every tracked file and the index as they were, once known.
    tasks_changed_nothing: Option<bool>,
    /// Exact tracked repo-relative paths hidden during `hide_unstaged()`, which restoring follows.
    hidden_paths: Vec<String>,
    /// Untracked files actually moved into `<run_dir>/untracked-vault/` during `--hide-all`.
    hidden_untracked: Vec<VaultedFile>,
    /// True once this session has mutated the working tree or entered task execution; prevents
    /// `Drop` from running a destructive rollback when `hide_unstaged` refused before touching
    /// disk.
    worktree_touched: bool,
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
            details: Details::default(),
            chooses_files: false,
            lock,
            stash_enabled,
            reverts: stash_enabled,
            include_untracked: false,
            backup: None,
            pre_task_fingerprints: None,
            resolver: None,
            pre_task_index_tree: None,
            pre_task_index_checksum: None,
            tasks_changed_nothing: None,
            hidden_paths: Vec::new(),
            hidden_untracked: Vec::new(),
            worktree_touched: false,
            hidden: false,
            finalized: false,
        }
    }

    #[must_use]
    pub(crate) fn with_details(mut self, details: Details, chooses_files: bool) -> Self {
        self.details = details;
        self.chooses_files = chooses_files;
        self
    }

    #[must_use]
    pub(crate) fn with_revert(mut self, reverts: bool) -> Self {
        self.reverts = reverts;
        self
    }

    /// Enable backing up, hiding, and restoring untracked non-ignored files (`--hide-all`).
    #[must_use]
    pub fn with_hide_untracked(mut self, include_untracked: bool) -> Self {
        self.include_untracked = include_untracked;
        self
    }

    /// Record which tracked files differ from the index right before the tasks run, and their
    /// content. Comparing the same `git diff` after the tasks then shows exactly what the tasks
    /// changed, like lint-staged's before and after diffs, whatever the mode: hidden or visible
    /// unstaged edits, `--diff`, intent-to-add files, or submodules.
    ///
    /// `git diff` does not show what a task stages itself. The backup has the index to compare
    /// with. Without a backup, `record_index` stores it. `git commit <paths>` always needs it.
    pub fn snapshot_pre_task_worktree(&mut self, record_index: bool) -> Result<(), GitError> {
        self.pre_task_index_tree = match &self.backup {
            Some(backup) => Some(backup.orig_index_tree.clone()),
            // Fails for an index with conflicts, which only `--diff` accepts.
            None if record_index
                || self.pending_default_index().is_some()
                || !self.drafts().is_empty() =>
            {
                self.git.run_string(&["write-tree"]).ok()
            }
            None => None,
        };
        let before = self.worktree_changes()?;
        let mut map = HashMap::with_capacity(before.len());
        let hidden: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        for path in before {
            // A hidden file normally equals the index now. When the user saved it since, leave it
            // out: then it counts as changed by the tasks, and is merged with the hidden edits
            // instead of being overwritten by them.
            if hidden.contains(path.as_str()) && !self.is_checked_out(&path) {
                continue;
            }
            let is_watched = self.resolver.as_ref().is_some_and(|it| it.changes_count);
            if is_watched && !self.had_edits(&path) {
                continue;
            }
            let fingerprint = file_fingerprint(&self.snapshot.repo_root.join(&path));
            map.insert(path, fingerprint);
        }
        self.pre_task_fingerprints = Some(map);
        // Last, because `git diff` can write the index to remember what it found on disk.
        self.pre_task_index_checksum = index_checksum(&self.snapshot.index_file);
        self.worktree_touched = true;
        Ok(())
    }

    /// Whether a tracked file was different from the index when the run started.
    fn had_edits(&self, path: &str) -> bool {
        let RepoSnapshot {
            unstaged_tracked,
            worktree_deleted,
            intent_to_add,
            ..
        } = &self.snapshot;
        [unstaged_tracked, worktree_deleted, intent_to_add]
            .iter()
            .any(|paths| paths.iter().any(|edited| edited == path))
    }

    /// Remember the unstaged edits that are not hidden, before code of a resolver runs. With
    /// `changes_count`, the files that it changes count as changed by the tasks.
    pub(crate) fn watch_resolver(&mut self, changes_count: bool) {
        let hidden: HashSet<&str> = self.hidden_paths.iter().map(String::as_str).collect();
        let edits = self.snapshot.unstaged_tracked.iter();
        let edits = edits.filter(|path| !hidden.contains(path.as_str()));
        let edits = edits.map(|path| {
            let fingerprint = file_fingerprint(&self.snapshot.repo_root.join(path));
            (path.clone(), fingerprint)
        });
        self.resolver = Some(ResolverWatch {
            edits: edits.collect(),
            changes_count,
        });
    }

    /// Files with unstaged edits that changed since [`Self::watch_resolver`].
    pub(crate) fn edits_changed_by_resolver(&self) -> Vec<String> {
        let edits = self.resolver.iter().flat_map(|it| &it.edits);
        edits
            .filter(|(path, before)| {
                *before != file_fingerprint(&self.snapshot.repo_root.join(path))
            })
            .map(|(path, _)| path.clone())
            .collect()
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

    /// Whether a hidden file has the content that hiding gave it. Git can report such a file as
    /// modified, because a filter does not have to turn it back into what is in the index.
    fn is_checked_out(&self, path: &str) -> bool {
        self.backup
            .as_ref()
            .is_none_or(|backup| self.is_version_of(&backup.orig_index_tree, path))
    }

    /// Whether a file on disk is what Git would check out from `tree`.
    fn is_version_of(&self, tree: &str, path: &str) -> bool {
        is_version_of(&self.git, &self.snapshot.repo_root, tree, path)
    }

    /// What the tasks changed, anywhere in the repository. Empty when no tasks ran.
    fn task_changes(&self) -> Result<TaskChanges, GitError> {
        let Some(before) = self.pre_task_fingerprints.as_ref() else {
            return Ok(TaskChanges::default());
        };
        let (differ_from_index, index_changes) = thread::scope(|scope| {
            let index_changes = scope.spawn(|| self.index_changes());
            (self.worktree_changes(), join_scoped(index_changes))
        });
        let (differ_from_index, index_changes) = (differ_from_index?, index_changes?);

        let self_staged: Vec<String> = {
            let differ: HashSet<&String> = differ_from_index.iter().collect();
            index_changes
                .iter()
                .filter(|change| !change.deleted && !differ.contains(&change.path))
                .map(|change| change.path.clone())
                .collect()
        };
        let unstaged = differ_from_index
            .into_iter()
            .filter(|path| match before.get(path) {
                None => true,
                Some(fingerprint) => {
                    *fingerprint != file_fingerprint(&self.snapshot.repo_root.join(path))
                }
            })
            .collect();
        Ok(TaskChanges {
            unstaged,
            self_staged,
            index: index_changes
                .into_iter()
                .map(|change| change.path)
                .collect(),
        })
    }

    /// Entries of the index that changed since [`Self::snapshot_pre_task_worktree`].
    fn index_changes(&self) -> Result<Vec<IndexChange>, GitError> {
        let Some(tree) = &self.pre_task_index_tree else {
            return Ok(Vec::new());
        };
        // When Git dropped the file with its commit, nothing counts.
        let checksum = index_checksum(&self.snapshot.index_file);
        let is_unchanged = checksum.is_some() && checksum == self.pre_task_index_checksum;
        if is_unchanged || self.discarded_index().is_some() {
            return Ok(Vec::new());
        }
        let raw = self.git.run(&[
            "diff",
            "--cached",
            "--name-status",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
            tree,
            "--",
        ])?;
        let mut fields = raw.split(|&b| b == 0).filter(|field| !field.is_empty());
        let mut changes = Vec::new();
        while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
            if let Ok(path) = String::from_utf8(path.to_vec()) {
                changes.push(IndexChange {
                    path,
                    deleted: status == b"D",
                });
            }
        }
        Ok(changes)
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
                self.record_edits_at_risk(Vec::new(), Vec::new())?;
                Ok(backup_ref)
            }
            Err(err) => {
                // Nothing is hidden yet, so the scratch directory holds no user data.
                delete_run_dir(&run_dir);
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
                delete_run_dir(&run_dir);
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
        // Copy the real index into an isolated index file first: `write-tree` below may replace
        // the real one to store its cache.
        let backup_index = run_dir.join("backup.index");
        fs::copy(&self.snapshot.index_file, &backup_index)?;
        let base_index = run_dir.join("base.index");
        if !self.snapshot.unstaged_tracked.is_empty() {
            fs::copy(&backup_index, &base_index)?;
        }
        // The content of a file after `git add -N` is only on disk.
        let has_unstaged_edits =
            !self.snapshot.unstaged_tracked.is_empty() || !self.snapshot.intent_to_add.is_empty();
        let backup_git = self.git.with_index(&backup_index);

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
            let index_tree = self.git.run_string(&["write-tree"]).and_then(|tree| {
                let commit = match self.snapshot.head_oid.as_deref() {
                    Some(head) if pin_ref => {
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
            index_path: untracked_index,
            tree_oid: orig_untracked_tree,
            fingerprints: untracked_fingerprints,
        } = if self.include_untracked && !self.snapshot.untracked_files.is_empty() {
            self.snapshot_untracked_backup(run_dir)?
        } else {
            UntrackedBackupSnapshot::default()
        };
        let kept_copies = self.copy_kept(run_dir)?;

        let (backup_ref, backup_commit, stash_compatible) = if pin_ref {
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
            run_id: run_id.to_owned(),
            run_dir: run_dir.to_path_buf(),
            backup_index,
            base_index,
            untracked_index,
            orig_untracked_tree,
            untracked_fingerprints,
            backup_ref,
            backup_commit,
            orig_index_tree,
            orig_worktree_tree,
            stash_compatible,
            kept_copies,
        };
        Ok(backup)
    }

    /// Copy the files that the user took out of Git and kept on disk. Tasks can change them, and
    /// Git has their content nowhere. It is not stored in Git here either: a filter could change
    /// it, or fail, and the reason to take a file out is often that Git should not have it.
    fn copy_kept(&self, run_dir: &Path) -> Result<Vec<VaultedFile>, GitError> {
        // `--hide-all` moves them into the vault itself.
        let moved: HashSet<&String> = if self.include_untracked {
            self.snapshot.untracked_files.iter().collect()
        } else {
            HashSet::new()
        };
        let mut copies = Vec::new();
        let mut manifest = String::new();
        let vault_dir = run_dir.join(UNTRACKED_VAULT_DIR_NAME);
        for path in self
            .details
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
        let mut fingerprints = HashMap::with_capacity(self.snapshot.untracked_files.len());
        let mut present = Vec::with_capacity(self.snapshot.untracked_files.len());
        for rel in &self.snapshot.untracked_files {
            if let Some(fp) = raw_entry_fingerprint(&self.snapshot.repo_root.join(rel))? {
                fingerprints.insert(rel.clone(), fp);
                present.push(rel.as_str());
            }
        }
        if present.is_empty() {
            return Ok(UntrackedBackupSnapshot {
                index_path: None,
                tree_oid: None,
                fingerprints,
            });
        }
        let idx = run_dir.join("untracked.index");
        let untracked_git = self.git.with_index(&idx);
        let stdin = encode_nul_paths(present);
        untracked_git.run_with_stdin(
            &["add", "-f", "--pathspec-from-file=-", "--pathspec-file-nul"],
            Some(&stdin),
        )?;
        let tree = untracked_git.run_string(&["write-tree"])?;
        Ok(UntrackedBackupSnapshot {
            index_path: Some(idx),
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

    /// Populate `untracked.index` and (if pinned) upgrade `backup_ref` to include the 3rd parent
    /// commit when a caller enabled `with_hide_untracked(true)` after `create_backup()`.
    fn ensure_untracked_backup(&mut self) -> Result<(), GitError> {
        let needs_untracked = self
            .backup
            .as_ref()
            .is_some_and(|b| b.untracked_index.is_none());
        if !needs_untracked || self.snapshot.untracked_files.is_empty() {
            return Ok(());
        }
        let (run_id, run_dir, orig_index_tree, orig_worktree_tree, backup_ref, old_commit) = {
            let b = self.backup.as_ref().expect("checked above");
            (
                b.run_id.clone(),
                b.run_dir.clone(),
                b.orig_index_tree.clone(),
                b.orig_worktree_tree.clone(),
                b.backup_ref.clone(),
                b.backup_commit.clone(),
            )
        };
        let UntrackedBackupSnapshot {
            index_path: untracked_index,
            tree_oid: orig_untracked_tree,
            fingerprints: untracked_fingerprints,
        } = self.snapshot_untracked_backup(&run_dir)?;
        let mut new_commit = old_commit.clone();
        if let (Some(utree), Some(ref_name), Some(prev_oid)) = (
            orig_untracked_tree.as_deref(),
            backup_ref.as_deref(),
            old_commit.as_deref(),
        ) {
            let upgraded = self.create_backup_commit(
                &run_id,
                &orig_index_tree,
                None,
                &orig_worktree_tree,
                Some(utree),
            )?;
            self.git
                .run(&["update-ref", "--no-deref", ref_name, &upgraded, prev_oid])?;
            new_commit = Some(upgraded);
        }
        let b = self.backup.as_mut().expect("checked above");
        b.untracked_index = untracked_index;
        b.orig_untracked_tree = orig_untracked_tree;
        b.untracked_fingerprints = untracked_fingerprints;
        b.backup_commit = new_commit;
        Ok(())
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
        let hide_tracked = hide_partially_staged || hide_all_unstaged || self.include_untracked;
        if self.hidden || !hide_tracked {
            return Ok(0);
        }

        let paths_to_hide = self.tracked_paths_to_hide(hide_partially_staged, hide_all_unstaged);
        let untracked_to_hide: Vec<String> = if self.include_untracked {
            self.snapshot.untracked_files.clone()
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

        if self.backup.is_none() {
            if self.stash_enabled {
                self.create_backup()?;
            } else {
                self.create_unpinned_backup()?;
            }
        }
        if self.include_untracked && !untracked_to_hide.is_empty() {
            self.ensure_untracked_backup()?;
        }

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
            self.hidden_paths.clone_from(&paths_to_hide);
            // Mark hidden BEFORE mutating tracked files so a midway checkout-index error still
            // triggers atomic rollback in Drop instead of deleting the backup.
            self.worktree_touched = true;
            self.hidden = true;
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
                        self.hidden = true;
                        self.hidden_untracked.push(VaultedFile {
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
                self.hidden = true;
                self.hidden_untracked.push(VaultedFile {
                    repo_path: rel.clone(),
                    vault_path,
                    is_symlink,
                    #[cfg(windows)]
                    is_symlink_dir,
                });
                prune_empty_parents(abs.parent(), &self.snapshot.repo_root);
            }
        }

        Ok(self.hidden_paths.len() + self.hidden_untracked.len())
    }

    /// Record which edits exist only in the backup if this run is killed from here on, or if its
    /// rollback fails. There may be no space for that later.
    fn record_edits_at_risk(
        &self,
        hidden: Vec<String>,
        untracked: Vec<String>,
    ) -> Result<(), GitError> {
        let Some(backup) = &self.backup else {
            return Ok(());
        };
        // Git throws the index of `git commit -a` or `git commit <paths>` away when the run fails.
        // Then what is staged in it is not staged anywhere.
        let staged = self.has_temporary_index().then(|| self.staged_on_disk());
        let visible: BTreeSet<String> = self
            .snapshot
            .unstaged_tracked
            .iter()
            .chain(&self.snapshot.intent_to_add)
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
        if hidden.is_empty() && visible.is_empty() && untracked.is_empty() {
            return Ok(());
        }
        Progress::Running(AtRisk {
            since: now_nanos(),
            backup_ref: backup.backup_ref.clone(),
            index_tree: backup.orig_index_tree.clone(),
            hidden,
            visible,
            untracked,
            seen: false,
            reported: false,
        })
        .write(&backup.run_dir)?;
        Ok(())
    }

    /// Whether Git made the index only for this commit.
    fn has_temporary_index(&self) -> bool {
        let index = self.snapshot.explicit_index_env.as_deref();
        index.is_some_and(|index| index.extension().is_some_and(|ext| ext == "lock"))
    }

    /// Files with a staged change, except deletions.
    fn staged_on_disk(&self) -> impl Iterator<Item = &String> {
        let Details {
            staged, gone, kept, ..
        } = &self.details;
        staged
            .iter()
            .filter(|path| !gone.contains(path) && !kept.contains(path))
    }

    /// Tracked files whose unstaged edits [`Self::hide_unstaged`] hides for the same arguments.
    pub(crate) fn tracked_paths_to_hide(
        &self,
        hide_partially_staged: bool,
        hide_all_unstaged: bool,
    ) -> Vec<String> {
        if hide_all_unstaged || self.include_untracked {
            self.snapshot.unstaged_tracked.clone()
        } else if hide_partially_staged {
            self.snapshot.partially_staged.clone()
        } else {
            Vec::new()
        }
    }

    pub(crate) fn has_hidden_untracked(&self) -> bool {
        !self.hidden_untracked.is_empty()
    }

    pub(crate) fn git(&self) -> &Git {
        &self.git
    }

    /// Whether the tasks left every tracked file and the index as they were. Compares now unless
    /// [`Self::apply_and_merge`] already did.
    pub(crate) fn tasks_changed_nothing(&self) -> bool {
        self.tasks_changed_nothing
            .unwrap_or_else(|| self.task_changes().is_ok_and(|changes| changes.is_empty()))
    }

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

        for del in &self.snapshot.worktree_deleted {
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

    /// The changed files that count. `git commit <paths>` only takes the files that rules matched.
    fn part_of_commit(&self, changed: &[String], targeted_files: &BTreeSet<String>) -> Vec<String> {
        let all = self.pending_default_index().is_none();
        changed
            .iter()
            .filter(|path| all || targeted_files.contains(*path))
            .cloned()
            .collect()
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
        for del in &self.snapshot.worktree_deleted {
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

    /// Stage what the tasks changed into the index Git gave this run, and into the one that Git
    /// installs after `git commit <paths>`.
    fn stage(
        &self,
        by_tasks: &TaskChanges,
        targeted_files: &BTreeSet<String>,
    ) -> Result<(), GitError> {
        let default_index = self.pending_default_index();
        let drafts = self.drafts();
        self.unstage(
            by_tasks
                .index
                .iter()
                .map(String::as_str)
                .filter(|path| drafts.contains(path)),
        )?;
        let to_stage = |changed: &[String]| -> Vec<String> {
            let mut paths = self.part_of_commit(changed, targeted_files);
            paths.retain(|path| {
                // With `--all` or `--diff`, rules also match files outside a `git commit <paths>`,
                // which can have something else staged for a later commit.
                let is_outside = self.chooses_files
                    && default_index.is_some()
                    && !self.details.staged.contains(path);
                !is_outside && !drafts.contains(path.as_str())
            });
            paths
        };
        let unstaged = to_stage(&by_tasks.unstaged);
        self.stage_paths(&self.git, &unstaged)?;
        if let Some(default_index) = &default_index {
            let git = self.git.with_index(default_index);
            self.stage_paths(&git, &unstaged)?;
            // Tasks staged these only in the other index. Git refuses some of them, such as files
            // outside a sparse checkout, and the commit is right without it.
            let self_staged = to_stage(&by_tasks.self_staged);
            let _ = self.stage_paths(&git, &self_staged);
        }
        Ok(())
    }

    /// Give these files the index entries that they had before the tasks, because a task ran
    /// `git add` on a draft.
    fn unstage<'a>(&self, paths: impl Iterator<Item = &'a str>) -> Result<(), GitError> {
        let paths: Vec<&str> = paths.collect();
        let Some(tree) = self
            .pre_task_index_tree
            .as_deref()
            .filter(|_| !paths.is_empty())
        else {
            return Ok(());
        };
        let from_stdin = ["--pathspec-from-file=-", "--pathspec-file-nul"];
        let source = format!("--source={tree}");
        self.git.run_locked(
            &[&["restore", "--staged", &source], &from_stdin[..]].concat(),
            &encode_nul_paths(paths.iter().copied()),
            &self.lock,
        )?;
        // A tree cannot have these entries.
        let intended: Vec<&str> = self
            .snapshot
            .intent_to_add
            .iter()
            .map(String::as_str)
            .filter(|path| paths.contains(path))
            .collect();
        if !intended.is_empty() {
            self.git.run_locked(
                &[&["add", "-N"], &from_stdin[..]].concat(),
                &encode_nul_paths(intended),
                &self.lock,
            )?;
        }
        Ok(())
    }

    /// Files that only have unstaged changes, which the tasks saw. Staging what a task changed
    /// there would stage the changes of the user too, and the file is not part of the commit.
    fn drafts(&self) -> HashSet<&str> {
        if !self.chooses_files {
            return HashSet::new();
        }
        let hidden: HashSet<&String> = self.hidden_paths.iter().collect();
        self.snapshot
            .unstaged_tracked
            .iter()
            .chain(&self.snapshot.intent_to_add)
            .filter(|path| !hidden.contains(path) && !self.details.staged.contains(*path))
            .map(String::as_str)
            .collect()
    }

    /// Stage `paths` from the working tree into the index of `git`.
    fn stage_paths(&self, git: &Git, paths: &[String]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        // `git add` compares every pathspec with every index entry, so staging 5,000 changed files
        // in a 50,000-file repository takes most of a second. `update-index` looks each path up
        // directly. Use it only where that matters and it behaves the same: it would also stage
        // files outside a sparse checkout, which `git add` refuses, and for a file that a task
        // replaced with a directory it stages the deletion but not the directory's files.
        let by_lookup = paths.len() > PATHSPEC_ADD_LIMIT
            && self
                .git
                .run_string(&["config", "--type=bool", "--get", "core.sparseCheckout"])
                .map_or(true, |sparse| sparse != "true");
        let (added, looked_up): (Vec<&str>, Vec<&str>) =
            paths.iter().map(String::as_str).partition(|path| {
                !by_lookup
                    || fs::symlink_metadata(self.snapshot.repo_root.join(path))
                        .is_ok_and(|meta| meta.is_dir())
            });
        if !looked_up.is_empty() {
            git.run_locked(
                &["update-index", "-z", "--add", "--remove", "--stdin"],
                &encode_nul_paths(looked_up),
                &self.lock,
            )?;
        }
        if !added.is_empty() {
            git.run_locked(
                &["add", "--pathspec-from-file=-", "--pathspec-file-nul"],
                &encode_nul_paths(added),
                &self.lock,
            )?;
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
    /// Returns whether the backup ref and run directory were kept, which is `preserve_recovery`.
    ///
    /// Restores as much as it can. An error says what is not back. Then the backup stays, unless only
    /// the index is not back.
    pub fn rollback(&mut self, preserve_recovery: bool) -> Result<bool, GitError> {
        self.restore_backup(true, preserve_recovery)?;
        Ok(preserve_recovery)
    }

    /// Without `undo_tasks`, only the hidden files and the index come back.
    fn restore_backup(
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
                        let edited = self.staged_on_disk().chain(&self.snapshot.unstaged_tracked);
                        unsure.extend(edited.cloned());
                        errors.push(GitError::ChangesUnknown {
                            tree: backup.orig_worktree_tree.clone(),
                            paths: Vec::new(),
                            source: Box::new(source),
                        });
                    }
                }
            }
            let deleted: HashSet<&String> = self.snapshot.worktree_deleted.iter().collect();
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

            for del in &self.snapshot.worktree_deleted {
                remove_worktree_deleted_safe(&self.snapshot.repo_root, del);
            }
            // A task brought these back, which no index shows now. Something else than the version
            // in `HEAD` exists nowhere else, so leave it.
            if let Some(head) = self.snapshot.head_oid.as_ref().filter(|_| undo_tasks) {
                for path in &self.details.gone {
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
                && !self.snapshot.intent_to_add.is_empty()
            {
                let stdin =
                    encode_nul_paths(self.snapshot.intent_to_add.iter().map(String::as_str));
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

    fn restore<'a>(&'a self, backup: &'a BackupState) -> Restore<'a> {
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

    /// The file that exists while a Git command writes the index of this run.
    pub(crate) fn index_lock(&self) -> PathBuf {
        let index = &self.snapshot.index_file;
        // Git locks the file that a link leads to.
        let mut lock = if index.is_symlink() {
            fs::canonicalize(index).unwrap_or_else(|_| index.clone())
        } else {
            index.clone()
        }
        .into_os_string();
        lock.push(".lock");
        lock.into()
    }

    /// Delete the lock of a `git add` that was killed with its task right after it started to write
    /// the index. Windows gives a process no chance to clean up, and the lock would block every
    /// later command that writes the index.
    ///
    /// Git for Windows keeps the lock open until it has written the index to it, and Windows does
    /// not delete a file that is open that way. So an empty lock that can be deleted belongs to a
    /// process that is gone. The wait is for other programs, which can leave the lock empty for a
    /// moment. Other systems delete open files, so there is no safe way to tell. There, a `git add`
    /// that is asked to stop deletes its own lock.
    #[cfg(windows)]
    pub(crate) fn remove_lock_of_killed_task(&self) {
        let lock = self.index_lock();
        let is_empty = || fs::metadata(&lock).is_ok_and(|meta| meta.len() == 0);
        let deadline = Instant::now() + Duration::from_secs(1);
        while is_empty() {
            if Instant::now() >= deadline {
                let _ = fs::remove_file(&lock);
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn cleanup_artifacts(&mut self, preserve_recovery: bool) {
        if let Some(backup) = self.backup.take() {
            let progress = if preserve_recovery {
                Progress::Reported {
                    backup_ref: backup.backup_ref.clone(),
                }
            } else {
                Progress::NothingAtRisk
            };
            let _ = progress.write(&backup.run_dir);
            if preserve_recovery {
                self.finalized = true;
                return;
            }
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
            delete_run_dir(&backup.run_dir);
        }
        self.finalized = true;
    }
}

/// Overwrite the listed files with their content in the index.
pub(super) const CHECK_OUT: &[&str] = &["checkout-index", "-f", "-z", "--stdin"];

/// Most changed files that are staged with `git add`; see `GitSession::stage_paths`.
const PATHSPEC_ADD_LIMIT: usize = 100;

/// Namespace for backup refs. `refs/` is shared by every worktree of a repository, so each run
/// writes its own ref instead of pushing onto a shared list such as `refs/stash`, whose
/// positional indexes shift under concurrent writers (lint-staged#1877).
pub const BACKUP_REF_PREFIX: &str = "refs/staged-backup/";
/// Name prefix of the per-run scratch directories in `git_dir`; the backup ref has the same ID.
pub(crate) const RUN_DIR_PREFIX: &str = "staged-run-";

fn backup_message(run_id: &str) -> String {
    format!("staged automatic backup ({run_id})")
}

fn index_commit_message(run_id: &str) -> String {
    format!("index on {}", backup_message(run_id))
}

fn empty_tree_for(oid: &str) -> &'static str {
    if oid.len() == 64 {
        EMPTY_TREE_OID_SHA256
    } else {
        EMPTY_TREE_OID_SHA1
    }
}

fn prune_empty_parents(mut dir: Option<&Path>, stop_at: &Path) {
    while let Some(d) = dir {
        if d == stop_at {
            break;
        }
        if fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Patch of the conflicting unstaged changes after a rollback, in the worktree's `git_dir`.
pub const CONFLICT_PATCH_FILE_NAME: &str = "staged-unstaged.patch";
/// Patch of conflicting unstaged changes kept inside a preserved run directory.
const RUN_PATCH_FILE_NAME: &str = "unstaged-conflict.patch";
/// Private vault directory inside `run_dir` storing exact hidden untracked entries.
const UNTRACKED_VAULT_DIR_NAME: &str = "untracked-vault";

fn merge_unique_paths(first: &[String], second: &[String]) -> Vec<String> {
    let mut out = first.to_vec();
    for path in second {
        if !out.contains(path) {
            out.push(path.clone());
        }
    }
    out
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

/// Remove a tracked file that was deleted in the pre-run working tree ONLY when every ancestor
/// inside `repo_root` is a real directory (never following a symlink outside the repository) and
/// the leaf itself is not a directory.
pub(crate) fn remove_worktree_deleted_safe(repo_root: &Path, rel: &str) {
    let rel_path = Path::new(rel);
    let mut cur = repo_root.to_path_buf();
    let comps: Vec<Component<'_>> = rel_path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp);
        let is_leaf = idx + 1 == comps.len();
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_leaf {
                    if !meta.file_type().is_dir() {
                        let _ = fs::remove_file(&cur);
                    }
                } else if !meta.file_type().is_dir() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

/// Check whether restoring an untracked file at `rel` is blocked by an existing entry, an
/// obstructing non-directory/symlink ancestor, or an inaccessible parent directory.
fn is_untracked_path_obstructed(repo_root: &Path, rel: &str) -> bool {
    let rel_path = Path::new(rel);
    let mut cur = repo_root.to_path_buf();
    let comps: Vec<Component<'_>> = rel_path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp);
        let is_leaf = idx + 1 == comps.len();
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_leaf || !meta.file_type().is_dir() {
                    return true;
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    false
}

enum RestoreStatus {
    Restored,
    Collided,
}

pub(crate) fn is_cross_device_or_unsupported(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        ErrorKind::CrossesDevices | ErrorKind::Unsupported
    ) {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(18) {
        // EXDEV
        return true;
    }
    #[cfg(windows)]
    if err.raw_os_error() == Some(17) {
        // ERROR_NOT_SAME_DEVICE
        return true;
    }
    false
}

fn is_obstruction_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        ErrorKind::AlreadyExists
            | ErrorKind::PermissionDenied
            | ErrorKind::IsADirectory
            | ErrorKind::NotADirectory
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(17 | 20 | 21 | 13)) {
        // EEXIST, ENOTDIR, EISDIR, EACCES
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(5 | 80 | 183 | 267)) {
        // ERROR_ACCESS_DENIED, ERROR_FILE_EXISTS, ERROR_ALREADY_EXISTS, ERROR_DIRECTORY
        return true;
    }
    false
}

fn create_symlink_exact(
    target: &Path,
    dst: &Path,
    #[cfg(windows)] is_symlink_dir: bool,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dst)
    }
    #[cfg(windows)]
    {
        if is_symlink_dir {
            std::os::windows::fs::symlink_dir(target, dst)
        } else {
            std::os::windows::fs::symlink_file(target, dst)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, dst);
        Err(std::io::Error::new(
            ErrorKind::Unsupported,
            "symlinks unsupported on this platform",
        ))
    }
}

fn copy_entry_exact(
    src: &Path,
    dst: &Path,
    create_new: bool,
    #[cfg(windows)] is_symlink_dir: bool,
) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        if !create_new {
            let _ = remove_path_if_exists(dst);
        }
        return create_symlink_exact(
            &target,
            dst,
            #[cfg(windows)]
            is_symlink_dir,
        );
    }
    let bytes = fs::read(src)?;
    let mut opts = OpenOptions::new();
    opts.write(true);
    // Until it has the permissions of the original, which can have secrets.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    if create_new {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(true);
    }
    let mut file = opts.open(dst)?;
    std::io::Write::write_all(&mut file, &bytes)?;
    drop(file);
    fs::set_permissions(dst, meta.permissions())?;
    Ok(())
}

fn remove_entry_checked(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            #[cfg(windows)]
            if let Ok(meta) = fs::symlink_metadata(path) {
                let mut perms = meta.permissions();
                if perms.readonly() && !meta.file_type().is_symlink() {
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(path, perms);
                    return fs::remove_file(path);
                }
            }
            Err(err)
        }
    }
}

fn remove_vault_file(path: &Path) {
    let _ = remove_entry_checked(path);
}

fn remove_path_if_exists(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(path)
            } else {
                #[cfg(windows)]
                if meta.permissions().readonly() && !meta.file_type().is_symlink() {
                    let mut perms = meta.permissions();
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(path, perms);
                }
                fs::remove_file(path)
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Move a file or symlink between the working tree and `<run_dir>/untracked-vault/`, falling back
/// to an exact copy + remove across mount boundaries. Propagates source removal errors and rolls
/// back the destination copy so a file that could not be removed from the worktree is never left
/// half-hidden.
fn move_entry_to_vault(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_cross_device_or_unsupported(&err) => {
            #[cfg(windows)]
            let is_symlink_dir = {
                use std::os::windows::fs::FileTypeExt;
                fs::symlink_metadata(src)?.file_type().is_symlink_dir()
            };
            copy_entry_exact(
                src,
                dst,
                true,
                #[cfg(windows)]
                is_symlink_dir,
            )?;
            if let Err(rm_err) = remove_entry_checked(src) {
                let _ = remove_path_if_exists(dst);
                return Err(rm_err);
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Restore a vaulted entry without overwriting any existing entry or obstructing ancestor.
fn restore_vaulted_no_overwrite(
    repo_root: &Path,
    entry: &VaultedFile,
) -> std::io::Result<RestoreStatus> {
    if is_untracked_path_obstructed(repo_root, &entry.repo_path) {
        return Ok(RestoreStatus::Collided);
    }
    let abs = repo_root.join(&entry.repo_path);
    if let Some(parent) = abs.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        return if is_obstruction_error(&err) {
            Ok(RestoreStatus::Collided)
        } else {
            Err(err)
        };
    }

    if entry.is_symlink {
        let target = fs::read_link(&entry.vault_path)?;
        match create_symlink_exact(
            &target,
            &abs,
            #[cfg(windows)]
            entry.is_symlink_dir,
        ) {
            Ok(()) => {
                remove_vault_file(&entry.vault_path);
                return Ok(RestoreStatus::Restored);
            }
            Err(err) if is_obstruction_error(&err) => {
                prune_empty_parents(abs.parent(), repo_root);
                return Ok(RestoreStatus::Collided);
            }
            Err(err) => return Err(err),
        }
    }

    // On Windows, unlinking a hard-linked read-only vault file fails unless readonly is cleared,
    // which would clear readonly on the restored link too. Use atomic `create_new` copy for
    // read-only regular files on Windows; use atomic `hard_link` everywhere else.
    #[cfg(windows)]
    let prefer_copy =
        fs::symlink_metadata(&entry.vault_path).is_ok_and(|m| m.permissions().readonly());
    #[cfg(not(windows))]
    let prefer_copy = false;

    if !prefer_copy {
        match fs::hard_link(&entry.vault_path, &abs) {
            Ok(()) => {
                remove_vault_file(&entry.vault_path);
                return Ok(RestoreStatus::Restored);
            }
            Err(err) if is_obstruction_error(&err) => {
                prune_empty_parents(abs.parent(), repo_root);
                return Ok(RestoreStatus::Collided);
            }
            Err(err) if is_cross_device_or_unsupported(&err) => {}
            Err(err) => return Err(err),
        }
    }

    match copy_entry_exact(
        &entry.vault_path,
        &abs,
        true,
        #[cfg(windows)]
        entry.is_symlink_dir,
    ) {
        Ok(()) => {
            remove_vault_file(&entry.vault_path);
            Ok(RestoreStatus::Restored)
        }
        Err(err) if is_obstruction_error(&err) => {
            prune_empty_parents(abs.parent(), repo_root);
            Ok(RestoreStatus::Collided)
        }
        Err(err) => Err(err),
    }
}

/// Force-restore a vaulted entry during rollback, clearing any task-created obstructions.
fn restore_vaulted_force(
    repo_root: &Path,
    entry: &VaultedFile,
    keep_vault_copy: bool,
) -> std::io::Result<()> {
    let rel_path = Path::new(&entry.repo_path);
    let mut cur = repo_root.to_path_buf();
    let comps: Vec<Component<'_>> = rel_path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp);
        if idx + 1 < comps.len() {
            match fs::symlink_metadata(&cur) {
                Ok(meta) if meta.file_type().is_dir() => {}
                Ok(_) => {
                    remove_path_if_exists(&cur)?;
                    fs::create_dir(&cur)?;
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    fs::create_dir(&cur)?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    let abs = repo_root.join(&entry.repo_path);
    remove_path_if_exists(&abs)?;
    if keep_vault_copy {
        copy_entry_exact(
            &entry.vault_path,
            &abs,
            false,
            #[cfg(windows)]
            entry.is_symlink_dir,
        )
    } else {
        move_entry_to_vault(&entry.vault_path, &abs)
    }
}

/// Create this run's scratch directory inside the per-worktree `git_dir`.
///
/// `create_dir` (unlike `create_dir_all`) fails when the directory exists, so two runs never
/// share scratch space even if their IDs collide; a collision just draws a new ID.
fn create_run_dir(git_dir: &Path) -> Result<(String, PathBuf), GitError> {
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

impl GitSession {
    /// Restore what is not restored yet, after an error or a panic.
    pub(crate) fn abandon(&mut self) -> Result<(), GitError> {
        if self.finalized {
            return Ok(());
        }
        if self.hidden || (self.worktree_touched && self.stash_enabled && self.backup.is_some()) {
            return self.restore_backup(self.reverts, false);
        }
        self.cleanup_artifacts(false);
        Ok(())
    }
}

impl Drop for GitSession {
    fn drop(&mut self) {
        let _ = self.abandon();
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

/// Snapshot of untracked files captured for `--hide-all`.
#[derive(Default)]
struct UntrackedBackupSnapshot {
    index_path: Option<PathBuf>,
    tree_oid: Option<String>,
    fingerprints: HashMap<String, RawEntryFingerprint>,
}

/// Raw filesystem fingerprint (type, full mode, length, 128-bit dual hash) for detecting
/// concurrent saves or chmods on untracked files between `create_backup` and `hide_unstaged`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawEntryFingerprint {
    is_symlink: bool,
    mode: u32,
    len: u64,
    hash_fwd: u64,
    hash_rev: u64,
}

fn raw_entry_fingerprint(path: &Path) -> Result<Option<RawEntryFingerprint>, GitError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let is_symlink = meta.file_type().is_symlink();
    let bytes = if is_symlink {
        let target = fs::read_link(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            target.as_os_str().as_bytes().to_vec()
        }
        #[cfg(not(unix))]
        {
            target.to_string_lossy().into_owned().into_bytes()
        }
    } else if meta.file_type().is_file() {
        fs::read(path)?
    } else {
        return Ok(None);
    };

    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    };
    #[cfg(not(unix))]
    let mode = u32::from(meta.permissions().readonly());

    let mut hash_fwd: u64 = 0xcbf2_9ce4_8422_2325;
    for b in &bytes {
        hash_fwd ^= u64::from(*b);
        hash_fwd = hash_fwd.wrapping_mul(0x0100_0000_01b3);
    }
    let mut hash_rev: u64 = 0x8422_2325_cbf2_9ce4;
    for b in bytes.iter().rev() {
        hash_rev ^= u64::from(*b);
        hash_rev = hash_rev.wrapping_mul(0x0100_0000_01b3);
    }

    Ok(Some(RawEntryFingerprint {
        is_symlink,
        mode,
        len: bytes.len() as u64,
        hash_fwd,
        hash_rev,
    }))
}

/// What to compare with after code of a resolver ran.
#[derive(Debug)]
struct ResolverWatch {
    /// Files with unstaged edits that are not hidden, with their content.
    edits: Vec<(String, Option<Fingerprint>)>,
    changes_count: bool,
}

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

/// The checksum at the end of an index file, with SHA-1 or SHA-256. File times are not enough: on
/// Windows, two versions of the same size can have the same ones. `None` when Git left the checksum
/// out (`index.skipHash`), or there is no file.
fn index_checksum(path: &Path) -> Option<Vec<u8>> {
    let mut file = fs::File::open(path).ok()?;
    file.seek(SeekFrom::End(-32)).ok()?;
    let mut end = vec![0; 32];
    file.read_exact(&mut end).ok()?;
    end[12..].iter().any(|&byte| byte != 0).then_some(end)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::inspect::{RepoLock, inspect_repo};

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

        let snap = inspect_repo(&dir, &dir).unwrap();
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
