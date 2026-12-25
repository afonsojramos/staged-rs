//! What one run knows about the repository, from the backup to the end.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::thread;
#[cfg(windows)]
use std::time::{Duration, Instant};

use super::backup::BackupState;
use super::changes::{Fingerprint, ResolverWatch};
use super::inspect::{RepoLock, RepoSnapshot, Status};
use super::vault::VaultedFile;
use super::{Git, GitError};

/// Manages the lifecycle of a single staged-file run.
/// Dropping before `apply_and_merge()` or `rollback()` triggers a best-effort rollback automatically.
pub struct GitSession {
    pub(super) git: Git,
    pub(super) snapshot: RepoSnapshot,
    /// Whether `--all` or `--diff` chose the files, so that tasks also change files that are not
    /// staged.
    pub(super) chooses_files: bool,
    pub(super) lock: RepoLock,
    pub(super) stash_enabled: bool,
    /// Whether an error undoes what the tasks changed. Hidden edits always come back.
    reverts: bool,
    pub(super) include_untracked: bool,
    pub(super) backup: Option<BackupState>,
    /// Pre-task disk fingerprints used in `--no-stash` mode so pre-existing unstaged edits on
    /// partially-staged files are not mistaken for task mutations.
    pub(super) pre_task_fingerprints: Option<HashMap<String, Option<Fingerprint>>>,
    /// `None` when no code of a resolver ran.
    pub(super) resolver: Option<ResolverWatch>,
    /// Tree of the index right before the tasks. `None` when nothing needs the comparison.
    pub(super) pre_task_index_tree: Option<String>,
    /// Checksum of the index file at the same moment, which usually shows that no comparison is
    /// needed.
    pub(super) pre_task_index_checksum: Option<Vec<u8>>,
    /// Whether the tasks left every tracked file and the index as they were, once known.
    pub(super) tasks_changed_nothing: Option<bool>,
    /// Exact tracked repo-relative paths hidden during `hide_unstaged()`, which restoring follows.
    pub(super) hidden_paths: Vec<String>,
    /// Untracked files actually moved into `<run_dir>/untracked-vault/` during `--hide-all`.
    pub(super) hidden_untracked: Vec<VaultedFile>,
    /// True once this session has mutated the working tree or entered task execution; prevents
    /// `Drop` from running a destructive rollback when `hide_unstaged` refused before touching
    /// disk.
    pub(super) worktree_touched: bool,
    pub(super) hidden: bool,
    pub(super) finalized: bool,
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
    pub(crate) fn with_chosen_files(mut self, chooses_files: bool) -> Self {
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

    pub fn snapshot(&self) -> &RepoSnapshot {
        &self.snapshot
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

    /// Whether Git made the index only for this commit.
    pub(super) fn has_temporary_index(&self) -> bool {
        let index = self.snapshot.explicit_index_env.as_deref();
        index.is_some_and(|index| index.extension().is_some_and(|ext| ext == "lock"))
    }

    /// Files with a staged change, except deletions.
    pub(super) fn staged_on_disk(&self) -> impl Iterator<Item = &String> {
        let Status {
            staged, gone, kept, ..
        } = &self.snapshot.status;
        staged
            .iter()
            .filter(|path| !gone.contains(path) && !kept.contains(path))
    }

    pub(crate) fn has_hidden_untracked(&self) -> bool {
        !self.hidden_untracked.is_empty()
    }

    pub(crate) fn git(&self) -> &Git {
        &self.git
    }

    /// The index Git installs after a `git commit <paths>` (`--only`) commit.
    ///
    /// For `--only`, Git runs the hook against a temporary index (`next-index-<pid>.lock`) that
    /// becomes the commit, while it holds `.git/index.lock` with the paths added for the real
    /// index it writes afterwards. Fixes staged only into the temporary index would leave the
    /// real index with the unfixed content, a diff that reverts them right after the commit.
    /// lint-staged stages them into both for the same reason.
    pub(super) fn pending_default_index(&self) -> Option<PathBuf> {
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
