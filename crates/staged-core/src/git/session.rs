//! What one run knows about the repository, from the backup to the end.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
#[cfg(windows)]
use std::thread;
#[cfg(windows)]
use std::time::{Duration, Instant};

use super::backup::BackupState;
use super::changes::{
    Fingerprint, IndexEntries, RawFileState, ResolverWatch, capture_non_utf8_states,
};
use super::inspect::{RepoLock, RepoSnapshot, Status};
use super::vault::VaultedFile;
use super::{Git, GitError};
use crate::{BackupMode, CancelToken, RunOptions};

/// Immutable run policy derived from [`RunOptions`] for the lifetime of a [`GitSession`].
pub(super) struct SessionPolicy {
    /// Whether `--all` or `--diff` chose the files, so tasks may also touch files that are not
    /// staged.
    pub(super) chooses_files: bool,
    pub(super) backup: BackupMode,
    pub(super) include_untracked: bool,
}

/// Temporary index files created by Git for `git commit -a`, `-i`, or `<paths>`.
pub(super) struct CommitIndexes {
    /// The second index of `git commit <paths>`; see [`find_default_index`]. Known from the start,
    /// because Git can delete it at any moment, and the commit is then still one for these paths.
    pub(super) default_index: Option<PathBuf>,
    /// The indexes of the commit, once no task can replace them any more.
    #[cfg(unix)]
    open_indexes: Vec<(PathBuf, fs::File)>,
    /// Set for good once an index of the commit is gone.
    lost_index: OnceLock<PathBuf>,
}

/// State of unstaged tracked and untracked files hidden during task execution.
#[derive(Default)]
pub(super) struct HiddenState {
    /// Exact tracked repo-relative paths hidden during `hide_unstaged()`, which restoring follows.
    pub(super) paths: Vec<String>,
    /// Untracked files actually moved into `<run_dir>/untracked-vault/` during `--hide-all`.
    pub(super) untracked: Vec<VaultedFile>,
}

/// How far a backed-up session has mutated the working tree.
///
/// Distinguishes hiding from task execution so rollback during `hide_unstaged` restores vaulted
/// untracked files without overwriting a newer file that appeared at the original path, while
/// post-task rollback force-restores to clear task-created files or obstructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorktreeTouch {
    /// Backup exists, but neither hiding nor tasks have modified the working tree.
    Untouched,
    /// `hide_unstaged` moved or checked out files; no task has started yet.
    Hiding,
    /// Task execution has started.
    Tasks,
}

/// Lifecycle phase of a [`GitSession`].
///
/// Encoding the phase as an enum ensures hidden edits cannot exist without a backup and lets
/// settle, rollback, and abandon finalize the session in a single state transition.
pub(super) enum SessionPhase {
    /// No backup or hidden edits exist yet.
    Clean,
    /// A backup exists (either pinned or an unpinned scratch snapshot for hiding).
    BackedUp {
        backup: Box<BackupState>,
        /// Present while unstaged edits are hidden on disk and await merge or rollback.
        hidden: Option<HiddenState>,
        /// How far hiding or task execution has touched the working tree; prevents `Drop` from
        /// running a destructive rollback when `hide_unstaged` refused before touching disk, and
        /// keeps mid-hiding rollbacks non-overwriting for untracked vault restores.
        worktree_touch: WorktreeTouch,
    },
    /// Settled, rolled back, or abandoned; `Drop` is a no-op.
    Finalized,
}

/// Pre-task working-tree and index snapshots used to classify task mutations afterward.
#[derive(Default)]
pub(super) struct PreTaskBaseline {
    /// Pre-task disk fingerprints so pre-existing unstaged edits on partially-staged files are not
    /// mistaken for task mutations.
    pub(super) fingerprints: Option<HashMap<String, Option<Fingerprint>>>,
    /// Pre-run disk state for unrelated non-UTF-8 unstaged tracked files captured before any
    /// resolver or task runs, so untouched pre-existing edits do not fail `task_changes()`, while
    /// resolver or task mutations (including overwriting back to index content) fail cleanly.
    pub(super) non_utf8_fingerprints: HashMap<Vec<u8>, RawFileState>,
    /// `None` when no code of a resolver ran.
    pub(super) resolver: Option<ResolverWatch>,
    /// Tree of the index right before the tasks. `None` when nothing needs the comparison or when
    /// the index contains unmerged entries that cannot form a tree.
    pub(super) index_tree: Option<String>,
    /// Stage entries from `git ls-files --stage -z` used as fallback when an unmerged index
    /// cannot produce `index_tree`.
    pub(super) index_entries: Option<IndexEntries>,
    /// Checksum of the index file at the same moment, which usually shows that no comparison is
    /// needed.
    pub(super) index_checksum: Option<Vec<u8>>,
    /// Whether the tasks left every tracked file and the index as they were, once known.
    pub(super) tasks_changed_nothing: Option<bool>,
}

/// What one run does to the repository.
///
/// It ends with [`Self::settle`], which keeps what the tasks changed, or with [`Self::undo`]. The
/// caller decides which one, see `run.rs`. After an error or a panic, [`Self::abandon`] restores what
/// is not restored yet.
pub(crate) struct GitSession {
    pub(super) git: Git,
    cancel: CancelToken,
    pub(super) snapshot: RepoSnapshot,
    pub(super) lock: RepoLock,
    pub(super) policy: SessionPolicy,
    pub(super) commit_indexes: CommitIndexes,
    pub(super) phase: SessionPhase,
    pub(super) baseline: PreTaskBaseline,
    /// Backup ref actually deleted by [`Self::discard_backup`], awaiting [`crate::Event::BackupDiscarded`].
    pub(super) discarded_backup_ref: Option<String>,
}

impl GitSession {
    pub(crate) fn begin(
        snapshot: RepoSnapshot,
        lock: RepoLock,
        options: &RunOptions,
        cancel: &CancelToken,
    ) -> Self {
        let mut git = Git::for_repo(&snapshot.repo_root, &snapshot.git_dir);
        if let Some(ref idx) = snapshot.explicit_index_env {
            git = git.with_index(idx);
        }
        let commit_indexes = CommitIndexes {
            default_index: find_default_index(&git, &snapshot.git_dir),
            #[cfg(unix)]
            open_indexes: Vec::new(),
            lost_index: OnceLock::new(),
        };
        let policy = SessionPolicy {
            chooses_files: options.selection.chooses_files(),
            backup: options.backup,
            include_untracked: options.hide.hides_untracked(),
        };
        let non_utf8_fingerprints = capture_non_utf8_states(
            &snapshot.repo_root,
            &snapshot.status.ignored_non_utf8_unstaged,
        );
        Self {
            git,
            cancel: cancel.clone(),
            snapshot,
            lock,
            policy,
            commit_indexes,
            phase: SessionPhase::Clean,
            baseline: PreTaskBaseline {
                non_utf8_fingerprints,
                ..PreTaskBaseline::default()
            },
            discarded_backup_ref: None,
        }
    }

    /// Take the pinned backup ref deleted by [`Self::discard_backup`], if any.
    pub(crate) fn take_discarded_backup_ref(&mut self) -> Option<String> {
        self.discarded_backup_ref.take()
    }

    /// Whether this session created a backup that requires cleanup or rollback.
    pub(crate) fn needs_cleanup(&self) -> bool {
        matches!(self.phase, SessionPhase::BackedUp { .. })
    }

    pub(crate) fn snapshot(&self) -> &RepoSnapshot {
        &self.snapshot
    }

    pub(crate) fn is_hidden(&self) -> bool {
        self.hidden().is_some()
    }

    pub(super) fn backup(&self) -> Option<&BackupState> {
        match &self.phase {
            SessionPhase::BackedUp { backup, .. } => Some(backup),
            SessionPhase::Clean | SessionPhase::Finalized => None,
        }
    }

    pub(super) fn hidden(&self) -> Option<&HiddenState> {
        match &self.phase {
            SessionPhase::BackedUp { hidden, .. } => hidden.as_ref(),
            SessionPhase::Clean | SessionPhase::Finalized => None,
        }
    }

    pub(super) fn hidden_mut(&mut self) -> Option<&mut HiddenState> {
        match &mut self.phase {
            SessionPhase::BackedUp { hidden, .. } => hidden.as_mut(),
            SessionPhase::Clean | SessionPhase::Finalized => None,
        }
    }

    pub(super) fn hidden_paths(&self) -> &[String] {
        self.hidden().map_or(&[], |hidden| hidden.paths.as_slice())
    }

    pub(crate) fn mark_tasks_started(&mut self) {
        if let SessionPhase::BackedUp { worktree_touch, .. } = &mut self.phase {
            *worktree_touch = WorktreeTouch::Tasks;
        }
    }

    pub(super) fn tasks_started(&self) -> bool {
        matches!(
            self.phase,
            SessionPhase::BackedUp {
                worktree_touch: WorktreeTouch::Tasks,
                ..
            }
        )
    }

    pub(crate) fn has_pre_task_baseline(&self) -> bool {
        self.baseline.fingerprints.is_some()
    }

    pub(super) fn clear_hidden(&mut self) {
        if let SessionPhase::BackedUp { hidden, .. } = &mut self.phase {
            *hidden = None;
        }
    }

    pub(super) fn set_hidden_tracked(&mut self, paths: Vec<String>) {
        if let SessionPhase::BackedUp {
            hidden,
            worktree_touch,
            ..
        } = &mut self.phase
        {
            if *worktree_touch == WorktreeTouch::Untouched {
                *worktree_touch = WorktreeTouch::Hiding;
            }
            hidden.get_or_insert_with(HiddenState::default).paths = paths;
        }
    }

    pub(super) fn push_hidden_untracked(&mut self, file: VaultedFile) {
        if let SessionPhase::BackedUp {
            hidden,
            worktree_touch,
            ..
        } = &mut self.phase
        {
            if *worktree_touch == WorktreeTouch::Untouched {
                *worktree_touch = WorktreeTouch::Hiding;
            }
            hidden
                .get_or_insert_with(HiddenState::default)
                .untracked
                .push(file);
        }
    }

    /// Undo the most recent [`Self::push_hidden_untracked`] after a moved file was successfully
    /// restored to its original path. If no other files remain hidden, also clears the hidden
    /// phase and resets `worktree_touch` so an untouched backup can be discarded cleanly.
    pub(super) fn pop_last_hidden_untracked(&mut self) {
        if let SessionPhase::BackedUp {
            hidden,
            worktree_touch,
            ..
        } = &mut self.phase
            && let Some(state) = hidden.as_mut()
        {
            state.untracked.pop();
            if state.paths.is_empty() && state.untracked.is_empty() {
                *hidden = None;
                if *worktree_touch == WorktreeTouch::Hiding {
                    *worktree_touch = WorktreeTouch::Untouched;
                }
            }
        }
    }

    pub(super) fn take_backup_and_finalize(&mut self) -> Option<Box<BackupState>> {
        match std::mem::replace(&mut self.phase, SessionPhase::Finalized) {
            SessionPhase::BackedUp { backup, .. } => Some(backup),
            SessionPhase::Clean | SessionPhase::Finalized => None,
        }
    }

    /// An index file that Git made for its commit, usually the one in `GIT_INDEX_FILE`, if Git has
    /// since deleted it.
    ///
    /// Under `git commit -a`, `-i`, or `--only`, that file is Git's own lock file (for example
    /// `.git/index.lock`). Git deletes it when its commit dies, for example on a signal or an
    /// IDE's cancel. Writing to the path afterwards re-creates the lock file and blocks every
    /// later `git add`.
    pub(crate) fn discarded_index(&self) -> Option<&Path> {
        if self.commit_indexes.lost_index.get().is_none()
            && let Some(lost) = self.commit_indexes().find(|index| !self.is_there(index))
        {
            self.lose_index(lost);
        }
        self.commit_indexes.lost_index.get().map(PathBuf::as_path)
    }

    /// The files that Git made for its commit.
    fn commit_indexes(&self) -> impl Iterator<Item = &Path> {
        let active = self.snapshot.explicit_index_env.as_ref();
        let both = active.into_iter().chain(&self.commit_indexes.default_index);
        both.map(PathBuf::as_path)
    }

    /// Whether Git still has this index. After it has deleted the file, another Git process can create
    /// one with the same name.
    #[cfg_attr(not(unix), allow(clippy::unused_self))]
    fn is_there(&self, index: &Path) -> bool {
        #[cfg(unix)]
        if let Some((path, file)) = self
            .commit_indexes
            .open_indexes
            .iter()
            .find(|(path, _)| path == index)
        {
            return is_at(file, path);
        }
        index.exists()
    }

    /// Remember that Git dropped this index of its commit.
    pub(super) fn lose_index(&self, index: &Path) -> GitError {
        let lost = self
            .commit_indexes
            .lost_index
            .get_or_init(|| index.to_path_buf());
        GitError::IndexDiscarded(lost.clone())
    }

    /// Fails when Git dropped an index of its commit. Then nothing that this run stages counts.
    pub(super) fn check_index(&self) -> Result<(), GitError> {
        match self.discarded_index() {
            None => Ok(()),
            Some(index) => Err(self.lose_index(index)),
        }
    }

    /// Call this when no task runs any more. From here on, Ctrl+C does not keep Git from putting the
    /// files in order, and nobody but Git replaces the index of its commit.
    pub(crate) fn start_to_end(&mut self) {
        self.git.finish_despite_signals(&self.cancel);
        #[cfg(unix)]
        if self.commit_indexes.open_indexes.is_empty() && self.git.temporary_index().is_some() {
            let mut open_indexes = Vec::new();
            for path in self.commit_indexes() {
                match fs::File::open(path) {
                    Ok(file) => open_indexes.push((path.to_path_buf(), file)),
                    Err(_) => drop(self.lose_index(path)),
                }
            }
            self.commit_indexes.open_indexes = open_indexes;
        }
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
        self.hidden()
            .is_some_and(|hidden| !hidden.untracked.is_empty())
    }

    pub(crate) fn git(&self) -> &Git {
        &self.git
    }

    pub(crate) fn cancel(&self) -> &CancelToken {
        &self.cancel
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
        let needs_restore = match &self.phase {
            SessionPhase::Finalized => return Ok(()),
            SessionPhase::Clean => {
                self.phase = SessionPhase::Finalized;
                return Ok(());
            }
            SessionPhase::BackedUp {
                hidden,
                worktree_touch,
                ..
            } => {
                hidden.is_some()
                    || (*worktree_touch != WorktreeTouch::Untouched
                        && self.policy.backup.creates_backup())
            }
        };
        self.start_to_end();
        if needs_restore {
            let undo_tasks = self.policy.backup.reverts()
                && (self.tasks_started() || self.baseline.resolver.is_some());
            return self.restore_backup(undo_tasks).map(|_| ());
        }
        self.discard_backup();
        Ok(())
    }
}

/// The index Git installs after a `git commit <paths>` (`--only`) commit.
///
/// For `--only`, Git runs the hook against a temporary index (`next-index-<pid>.lock`) that
/// becomes the commit, while it holds `.git/index.lock` with the paths added for the real
/// index it writes afterwards. Fixes staged only into the temporary index would leave the
/// real index with the unfixed content, a diff that reverts them right after the commit.
/// lint-staged stages them into both for the same reason.
fn find_default_index(git: &Git, git_dir: &Path) -> Option<PathBuf> {
    let active = git.temporary_index()?;
    let default_lock = git_dir.join("index.lock");
    let same = |a: &Path, b: &Path| {
        a == b
            || fs::canonicalize(a)
                .ok()
                .zip(fs::canonicalize(b).ok())
                .is_some_and(|(a, b)| a == b)
    };
    (default_lock.exists() && !same(active, &default_lock)).then_some(default_lock)
}

impl Drop for GitSession {
    fn drop(&mut self) {
        let _ = self.abandon();
    }
}

/// Whether `path` still leads to this open file. Another process can have a file there by now.
#[cfg(unix)]
pub(super) fn is_at(file: &fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = |meta: io::Result<fs::Metadata>| meta.ok().map(|it| (it.dev(), it.ino()));
    let there = id(fs::metadata(path));
    there.is_some() && there == id(file.metadata())
}

#[cfg(not(unix))]
pub(super) fn is_at(_file: &fs::File, path: &Path) -> bool {
    path.exists()
}
