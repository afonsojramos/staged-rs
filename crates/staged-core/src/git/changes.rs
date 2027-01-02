//! Finds out what the tasks changed.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use super::inspect::Status;
use super::session::GitSession;
use super::settle::apply_executable_bit;
use super::vault::{create_symlink_exact, remove_worktree_deleted_safe_path};
use super::{Git, GitError, join_scoped};
use crate::hash::{Sha256, hash_bytes, hash_reader};

/// What the tasks of a run changed.
#[derive(Debug, Default)]
pub(crate) struct TaskChanges {
    /// Tracked files whose content or executable bit changed on disk, and that are not staged.
    pub unstaged: Vec<String>,
    /// Files that a task changed and staged completely, so they equal the index.
    pub(super) self_staged: Vec<String>,
    /// Paths whose index entry changed. A task can also stage a deletion, or a part of a file.
    pub(super) index: Vec<String>,
}

impl TaskChanges {
    pub(super) fn is_empty(&self) -> bool {
        self.unstaged.is_empty() && self.index.is_empty()
    }

    /// Combine a filtered `unstaged` list with any index changes, without duplicates.
    pub(crate) fn paths_with_unstaged(&self, unstaged: &[String]) -> Vec<String> {
        let unstaged_set: HashSet<&String> = unstaged.iter().collect();
        let staged = self
            .index
            .iter()
            .filter(|path| !unstaged_set.contains(path));
        unstaged.iter().chain(staged).cloned().collect()
    }

    /// Every tracked file that is not as it was.
    pub(crate) fn files(&self) -> Vec<String> {
        [self.unstaged.as_slice(), &self.self_staged].concat()
    }
}

struct IndexChange {
    path: String,
    deleted: bool,
}

/// `(length, SHA-256, executable)` of a file's content.
pub(super) type Fingerprint = (u64, [u8; 32], bool);

/// On-disk state of a watched non-UTF-8 path, distinguishing regular files, symlinks, missing
/// entries, and unreadable paths so type swaps or read errors never pass as "unchanged".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RawFileState {
    File(Fingerprint),
    Symlink(Fingerprint),
    Missing,
    Unreadable,
}

/// Index stage entries parsed from `git ls-files --stage -z`, keyed by repo-relative path.
/// Used as a fallback baseline when an unmerged index cannot form a tree with `git write-tree`.
pub(super) type IndexEntries = HashMap<String, Vec<(String, String, u8)>>;

/// Pre-resolve file saves up to 256 KiB stay inline in memory; larger files stream to a private
/// temporary copy on disk so saving a large binary never buffers unbounded bytes in RAM.
const INLINE_SAVE_LIMIT: u64 = 256 * 1024;

static SPILL_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(super) struct SpilledFile {
    path: PathBuf,
}

impl Drop for SpilledFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Recoverable on-disk state of a tracked path captured right before an impure resolver runs.
#[derive(Debug, Clone)]
pub(super) enum SavedEntry {
    InlineFile {
        bytes: Vec<u8>,
        executable: bool,
    },
    SpilledFile {
        copy: Arc<SpilledFile>,
        executable: bool,
    },
    Symlink {
        target: PathBuf,
        #[cfg(windows)]
        is_symlink_dir: bool,
    },
    Deleted,
}

impl SavedEntry {
    /// Capture both the recoverable entry and its deterministic fingerprint in a single pass.
    pub(super) fn capture(path: &Path, spill_dir: &Path) -> Option<(Self, Option<Fingerprint>)> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Some((Self::Deleted, None)),
            Err(_) => return None,
        };
        if meta.file_type().is_symlink() {
            let target = fs::read_link(path).ok()?;
            let raw = target.as_os_str().as_encoded_bytes();
            let fp = Some((raw.len() as u64, hash_bytes(raw), false));
            Some((
                Self::Symlink {
                    target,
                    #[cfg(windows)]
                    is_symlink_dir: {
                        use std::os::windows::fs::FileTypeExt;
                        meta.file_type().is_symlink_dir()
                    },
                },
                fp,
            ))
        } else if meta.file_type().is_file() {
            let executable = is_executable(&meta);
            if meta.len() <= INLINE_SAVE_LIMIT {
                let bytes = fs::read(path).ok()?;
                let fp = Some((bytes.len() as u64, hash_bytes(&bytes), executable));
                Some((Self::InlineFile { bytes, executable }, fp))
            } else {
                Self::capture_spilled(path, spill_dir, executable)
            }
        } else {
            None
        }
    }

    fn capture_spilled(
        path: &Path,
        spill_dir: &Path,
        executable: bool,
    ) -> Option<(Self, Option<Fingerprint>)> {
        let mut src = fs::File::open(path).ok()?;
        let pid = std::process::id();
        let (tmp_path, mut dst) = loop {
            let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = spill_dir.join(format!(".staged-save-{pid}-{seq}.tmp"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            match opts.open(&candidate) {
                Ok(file) => break (candidate, file),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
        };
        // Guard immediately so a mid-copy I/O error removes the partial temp file on drop.
        let copy = Arc::new(SpilledFile { path: tmp_path });
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 16 * 1024];
        let mut total = 0u64;
        loop {
            match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    hasher.update(&buf[..n]);
                    dst.write_all(&buf[..n]).ok()?;
                    total += n as u64;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        drop(dst);
        let fp = Some((total, hasher.finalize(), executable));
        Some((Self::SpilledFile { copy, executable }, fp))
    }

    pub(super) fn restore_to(&self, repo_root: &Path, rel: &str) -> std::io::Result<()> {
        self.restore_to_path(repo_root, Path::new(rel))
    }

    pub(super) fn restore_to_path(&self, repo_root: &Path, rel_path: &Path) -> std::io::Result<()> {
        let abs = repo_root.join(rel_path);
        match self {
            Self::Deleted => {
                remove_worktree_deleted_safe_path(repo_root, rel_path);
                Ok(())
            }
            Self::InlineFile { bytes, executable } => {
                prepare_regular_restore(&abs)?;
                fs::write(&abs, bytes)?;
                apply_executable_bit(&abs, *executable);
                Ok(())
            }
            Self::SpilledFile { copy, executable } => {
                prepare_regular_restore(&abs)?;
                fs::copy(&copy.path, &abs)?;
                apply_executable_bit(&abs, *executable);
                Ok(())
            }
            Self::Symlink {
                target,
                #[cfg(windows)]
                is_symlink_dir,
            } => {
                if let Some(parent) = abs.parent() {
                    fs::create_dir_all(parent)?;
                }
                if let Ok(meta) = fs::symlink_metadata(&abs)
                    && !meta.file_type().is_dir()
                {
                    fs::remove_file(&abs)?;
                }
                create_symlink_exact(
                    target,
                    &abs,
                    #[cfg(windows)]
                    *is_symlink_dir,
                )
            }
        }
    }
}

fn prepare_regular_restore(abs: &Path) -> std::io::Result<()> {
    if let Some(parent) = abs.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(abs).is_ok_and(|meta| meta.file_type().is_symlink()) {
        fs::remove_file(abs)?;
    }
    Ok(())
}

/// Concurrent save to a tracked path observed after backup/hiding and right before an impure
/// resolver runs, together with recoverable content so rollback never loses it.
#[derive(Debug, Clone)]
pub(super) struct PreResolveSave {
    pub(super) fingerprint: Option<Fingerprint>,
    pub(super) content: SavedEntry,
    pub(super) is_hidden: bool,
}

#[derive(Debug, Clone)]
enum WatchedKind {
    /// Unhidden file that already had unstaged edits before the run started.
    ExistingEdit,
    /// Other pre-existing dirty entry (for example `worktree_deleted`, `intent_to_add`, or a
    /// filter-reported path) recorded so `snapshot_pre_task_worktree` distinguishes it from
    /// resolver mutations under `changes_count`.
    ExistingDirty,
    /// Concurrent save observed between backup/hiding and `resolve()`, with recoverable content so
    /// neither resolver mutations nor rollback can lose it.
    ResolveSave {
        content: SavedEntry,
        is_hidden: bool,
    },
}

#[derive(Debug, Clone)]
struct WatchedPath {
    fingerprint: Option<Fingerprint>,
    kind: WatchedKind,
}

/// Concurrent save to a watched non-UTF-8 tracked path observed after backup and before an
/// impure resolver runs, together with recoverable content so rollback preserves it.
#[derive(Debug, Clone)]
pub(super) struct PreResolveRawSave {
    pub(super) state: RawFileState,
    pub(super) content: SavedEntry,
}

/// What to compare with after code of a resolver ran.
#[derive(Debug)]
pub(super) struct ResolverWatch {
    /// Single unified map of every tracked path watched across `resolve()`: pre-resolve saves,
    /// pre-existing unhidden unstaged edits, and (when `changes_count` is true) any other
    /// pre-existing dirty paths. Each watched path is fingerprinted at most once.
    watched: HashMap<String, WatchedPath>,
    /// Pre-resolve on-disk state of every watched dirty non-UTF-8 path captured right before
    /// `resolve()` runs, so concurrent saves before `resolve()` are neither blamed on the
    /// resolver nor reverted during rollback.
    raw_baseline: HashMap<Vec<u8>, RawFileState>,
    /// Concurrent pre-resolve saves observed on watched dirty non-UTF-8 paths between backup and
    /// `watch_resolver()`, with recoverable content for rollback.
    raw_saves: HashMap<Vec<u8>, PreResolveRawSave>,
    /// Whether `worktree_changes_utf8_only()` succeeded when capturing `watched`.
    dirty_snapshot_available: bool,
    /// Pre-resolve index baseline captured when staged changes count or when hidden files need
    /// merge detection for resolver self-staging (`git add`).
    pre_resolve_index_tree: Option<String>,
    pre_resolve_index_entries: Option<IndexEntries>,
    pre_resolve_index_checksum: Option<Vec<u8>>,
    changes_count: bool,
}

impl GitSession {
    /// Record which tracked files differ from the index right before the tasks run, and their
    /// content. Comparing the same `git diff` after the tasks then shows exactly what the tasks
    /// changed, like lint-staged's before and after diffs, whatever the mode: hidden or visible
    /// unstaged edits, `--diff`, intent-to-add files, or submodules.
    ///
    /// `git diff` does not show what a task stages itself. The backup has the index to compare
    /// with. Without a backup, `record_index` stores it. `git commit <paths>` always needs it.
    pub(crate) fn snapshot_pre_task_worktree(
        &mut self,
        record_index: bool,
    ) -> Result<(), GitError> {
        let track_index = record_index
            || self.is_hidden()
            || self.commit_indexes.default_index.is_some()
            || !self.drafts().is_empty();
        let pre_resolve_tree = track_index
            .then(|| {
                self.baseline
                    .resolver
                    .as_ref()
                    .and_then(|watch| watch.pre_resolve_index_tree.clone())
            })
            .flatten();
        let pre_resolve_entries = track_index
            .then(|| {
                self.baseline
                    .resolver
                    .as_ref()
                    .and_then(|watch| watch.pre_resolve_index_entries.clone())
            })
            .flatten();
        let has_pre_resolve_index = pre_resolve_tree.is_some() || pre_resolve_entries.is_some();
        self.baseline.index_tree = pre_resolve_tree.or_else(|| match self.backup() {
            Some(backup) => Some(backup.orig_index_tree.clone()),
            // Fails for an index with conflicts, which only `--diff` accepts.
            None if track_index => self.write_tree().ok(),
            None => None,
        });
        self.baseline.index_entries = if self.baseline.index_tree.is_some() {
            None
        } else {
            pre_resolve_entries.or_else(|| {
                track_index
                    .then(|| self.read_index_entries().ok())
                    .flatten()
            })
        };
        // Adopt the pre-resolve raw baseline captured right before `resolve()` (after
        // `edits_changed_by_resolver()` verified the resolver did not modify watched raw paths)
        // so concurrent saves before `resolve()` stay preserved while post-task checks still catch
        // any task mutation.
        if let Some(watch) = self.baseline.resolver.as_ref() {
            self.baseline
                .non_utf8_fingerprints
                .clone_from(&watch.raw_baseline);
        }
        let before = self.worktree_changes()?;
        let mut map = HashMap::with_capacity(before.len());
        let hidden: HashSet<&str> = self.hidden_paths().iter().map(String::as_str).collect();
        for path in before {
            // A hidden file normally equals the index now. When the user saved it since, leave it
            // out: then it counts as changed by the tasks, and is merged with the hidden edits
            // instead of being overwritten by them.
            if hidden.contains(path.as_str()) && !self.is_checked_out(&path) {
                continue;
            }
            let fingerprint = file_fingerprint(&self.snapshot.repo_root.join(&path));
            if let Some(watch) = self
                .baseline
                .resolver
                .as_ref()
                .filter(|it| it.changes_count)
            {
                if watch.dirty_snapshot_available {
                    if watch.watched.get(&path).map(|entry| &entry.fingerprint)
                        != Some(&fingerprint)
                    {
                        continue;
                    }
                } else if !self.had_edits(&path) {
                    continue;
                }
            }
            map.insert(path, fingerprint);
        }
        self.baseline.fingerprints = Some(map);
        // When `watch_resolver` captured the index before an impure resolver ran, keep the
        // pre-resolve checksum so resolver `git add` changes never get masked by the checksum
        // shortcut in `index_changes()`. Otherwise take it last because `git diff` can refresh
        // the index stat cache.
        self.baseline.index_checksum = if has_pre_resolve_index {
            self.baseline
                .resolver
                .as_ref()
                .and_then(|watch| watch.pre_resolve_index_checksum.clone())
        } else {
            index_checksum(&self.snapshot.index_file)
        };
        Ok(())
    }

    /// Whether a tracked file was different from the index when the run started.
    fn had_edits(&self, path: &str) -> bool {
        let Status {
            unstaged_tracked,
            worktree_deleted,
            intent_to_add,
            ..
        } = &self.snapshot.status;
        [unstaged_tracked, worktree_deleted, intent_to_add]
            .iter()
            .any(|paths| paths.iter().any(|edited| edited == path))
    }

    /// Remember the unstaged edits that are not hidden, before code of a resolver runs. With
    /// `changes_count`, the files that it changes count as changed by the tasks; with
    /// `record_index` (or whenever hidden files exist), index mutations such as `git add` made by
    /// resolver code are tracked too.
    pub(crate) fn watch_resolver(&mut self, changes_count: bool, record_index: bool) {
        let hidden: HashSet<&str> = self.hidden_paths().iter().map(String::as_str).collect();
        let spill_dir = self
            .backup()
            .map_or(&self.snapshot.git_dir, |backup| &backup.run_dir);
        // Collect UTF-8 worktree changes without failing on concurrent saves to non-UTF-8 paths
        // so sibling UTF-8 saves (for example saved during `BackupCreated`) are never lost.
        let dirty_now = self.worktree_changes_utf8_only().ok();
        let dirty_snapshot_available = dirty_now.is_some();
        let mut watched: HashMap<String, WatchedPath> = HashMap::new();

        let mut record_save = |path: &str, is_hidden: bool| {
            if watched.contains_key(path) {
                return;
            }
            let abs = self.snapshot.repo_root.join(path);
            if let Some((content, fingerprint)) = SavedEntry::capture(&abs, spill_dir) {
                watched.insert(
                    path.to_owned(),
                    WatchedPath {
                        fingerprint,
                        kind: WatchedKind::ResolveSave { content, is_hidden },
                    },
                );
            }
        };

        if let Some(paths) = &dirty_now {
            for path in paths {
                if hidden.contains(path.as_str()) {
                    if !self.is_checked_out(path) {
                        record_save(path, true);
                    }
                } else if !self.had_edits(path) {
                    record_save(path, false);
                }
            }
        }
        // Catch further saves to unhidden files that already had unstaged edits at backup time.
        let has_unhidden_edits = self
            .snapshot
            .status
            .unstaged_tracked
            .iter()
            .any(|path| !hidden.contains(path.as_str()));
        if has_unhidden_edits
            && let Some(backup) = self.backup()
            && let Ok(changed_since_backup) = list_changed_utf8_paths(
                &self.git.with_index(&backup.backup_index),
                &["-c", "core.hooksPath=/dev/null"],
            )
        {
            for path in changed_since_backup {
                if !hidden.contains(path.as_str()) {
                    record_save(&path, false);
                }
            }
        }
        // Capture concurrent pre-resolve saves on watched dirty non-UTF-8 paths (including
        // recreated pre-run deletions) so they are neither falsely blamed on the resolver nor
        // overwritten during rollback.
        let mut raw_baseline = HashMap::with_capacity(self.baseline.non_utf8_fingerprints.len());
        let mut raw_saves = HashMap::new();
        for (raw_path, initial_state) in &self.baseline.non_utf8_fingerprints {
            let current_state = raw_file_state(&self.snapshot.repo_root, raw_path);
            if !matches_raw_state(initial_state, &current_state)
                && let Some(abs) = raw_repo_path(&self.snapshot.repo_root, raw_path)
                && let Some((content, _)) = SavedEntry::capture(&abs, spill_dir)
            {
                raw_saves.insert(
                    raw_path.clone(),
                    PreResolveRawSave {
                        state: current_state.clone(),
                        content,
                    },
                );
            }
            raw_baseline.insert(raw_path.clone(), current_state);
        }
        // Catch tracked files that were deleted on disk before the run and recreated prior to
        // `resolve()` (even when recreated with content identical to the index).
        for del in &self.snapshot.status.worktree_deleted {
            if !hidden.contains(del.as_str())
                && self.snapshot.repo_root.join(del).symlink_metadata().is_ok()
            {
                record_save(del, false);
            }
        }

        // Record remaining pre-existing unhidden unstaged edits without re-hashing paths already
        // captured above.
        for path in &self.snapshot.status.unstaged_tracked {
            if !hidden.contains(path.as_str())
                && let Entry::Vacant(slot) = watched.entry(path.clone())
            {
                let fingerprint = file_fingerprint(&self.snapshot.repo_root.join(path));
                slot.insert(WatchedPath {
                    fingerprint,
                    kind: WatchedKind::ExistingEdit,
                });
            }
        }
        // Under `changes_count`, also record any remaining pre-existing dirty entries (for example
        // `worktree_deleted` or `intent_to_add`) so `snapshot_pre_task_worktree` distinguishes
        // them from resolver mutations.
        if changes_count && let Some(paths) = dirty_now {
            for path in paths {
                if let Entry::Vacant(slot) = watched.entry(path) {
                    let fingerprint = file_fingerprint(&self.snapshot.repo_root.join(slot.key()));
                    slot.insert(WatchedPath {
                        fingerprint,
                        kind: WatchedKind::ExistingDirty,
                    });
                }
            }
        }

        let track_index = self.is_hidden()
            || (changes_count && record_index)
            || self.commit_indexes.default_index.is_some()
            || !self.drafts().is_empty();
        let (pre_resolve_index_tree, pre_resolve_index_entries, pre_resolve_index_checksum) =
            if track_index {
                let tree = self
                    .backup()
                    .map(|backup| backup.orig_index_tree.clone())
                    .or_else(|| self.write_tree().ok());
                let entries = if tree.is_none() {
                    self.read_index_entries().ok()
                } else {
                    None
                };
                // Capture the checksum AFTER `worktree_changes()` above so any stat refresh during
                // `watch_resolver` is already reflected in the baseline checksum.
                let checksum = index_checksum(&self.snapshot.index_file);
                (tree, entries, checksum)
            } else {
                (None, None, None)
            };
        self.baseline.resolver = Some(ResolverWatch {
            watched,
            raw_baseline,
            raw_saves,
            dirty_snapshot_available,
            pre_resolve_index_tree,
            pre_resolve_index_entries,
            pre_resolve_index_checksum,
            changes_count,
        });
    }

    /// Whether an impure resolver ran under a policy where resolver mutations fail the run.
    pub(crate) fn resolver_watched_changes(&self) -> bool {
        self.baseline
            .resolver
            .as_ref()
            .is_some_and(|watch| watch.changes_count)
    }

    /// Whether `path` was saved concurrently before an impure resolver ran (for example during
    /// `BackupCreated` or `UnstagedHidden`) and still has its exact pre-resolve on-disk content.
    pub(crate) fn is_unchanged_pre_resolve_save(&self, path: &str) -> bool {
        let Some(entry) = self
            .baseline
            .resolver
            .as_ref()
            .and_then(|watch| watch.watched.get(path))
        else {
            return false;
        };
        matches!(entry.kind, WatchedKind::ResolveSave { .. })
            && entry.fingerprint == file_fingerprint(&self.snapshot.repo_root.join(path))
    }

    /// Clone all concurrent pre-resolve saves captured before an impure resolver ran.
    pub(super) fn pre_resolve_saves(&self) -> HashMap<String, PreResolveSave> {
        let Some(watch) = self.baseline.resolver.as_ref() else {
            return HashMap::new();
        };
        watch
            .watched
            .iter()
            .filter_map(|(path, entry)| match &entry.kind {
                WatchedKind::ResolveSave { content, is_hidden } => Some((
                    path.clone(),
                    PreResolveSave {
                        fingerprint: entry.fingerprint,
                        content: content.clone(),
                        is_hidden: *is_hidden,
                    },
                )),
                WatchedKind::ExistingEdit | WatchedKind::ExistingDirty => None,
            })
            .collect()
    }

    /// Hidden paths that received a concurrent save before an impure resolver ran.
    pub(crate) fn hidden_pre_resolve_save_paths(&self) -> Vec<String> {
        let Some(watch) = self.baseline.resolver.as_ref() else {
            return Vec::new();
        };
        watch
            .watched
            .iter()
            .filter(|(_, entry)| {
                matches!(
                    entry.kind,
                    WatchedKind::ResolveSave {
                        is_hidden: true,
                        ..
                    }
                )
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Clone all concurrent pre-resolve saves captured on watched non-UTF-8 paths before an impure
    /// resolver ran.
    pub(super) fn pre_resolve_raw_saves(&self) -> HashMap<Vec<u8>, PreResolveRawSave> {
        let Some(watch) = self.baseline.resolver.as_ref() else {
            return HashMap::new();
        };
        watch.raw_saves.clone()
    }

    /// Restore any pre-resolve saves whose on-disk content was modified or deleted before tasks
    /// started (for example by an impure resolver under `--no-stash`).
    pub(crate) fn restore_clobbered_pre_resolve_saves(&self) -> Result<(), GitError> {
        let Some(watch) = self.baseline.resolver.as_ref() else {
            return Ok(());
        };
        for (path, entry) in &watch.watched {
            if let WatchedKind::ResolveSave { content, .. } = &entry.kind
                && file_fingerprint(&self.snapshot.repo_root.join(path)) != entry.fingerprint
            {
                content.restore_to(&self.snapshot.repo_root, path)?;
            }
        }
        for (raw_path, save) in &watch.raw_saves {
            if !matches_raw_state(
                &save.state,
                &raw_file_state(&self.snapshot.repo_root, raw_path),
            ) && let Some(rel) = raw_rel_path(raw_path)
            {
                save.content
                    .restore_to_path(&self.snapshot.repo_root, rel)?;
            }
        }
        Ok(())
    }

    /// Files with unstaged edits or pre-resolve saves that changed since [`Self::watch_resolver`].
    pub(crate) fn edits_changed_by_resolver(&self) -> Vec<String> {
        let Some(watch) = self.baseline.resolver.as_ref() else {
            return Vec::new();
        };
        let mut changed: Vec<String> = watch
            .watched
            .iter()
            .filter(|(_, entry)| {
                matches!(
                    entry.kind,
                    WatchedKind::ExistingEdit | WatchedKind::ResolveSave { .. }
                )
            })
            .filter(|(path, entry)| {
                entry.fingerprint != file_fingerprint(&self.snapshot.repo_root.join(path))
            })
            .map(|(path, _)| path.clone())
            .collect();
        for (raw_path, expected) in &watch.raw_baseline {
            let actual = raw_file_state(&self.snapshot.repo_root, raw_path);
            if !matches_raw_state(expected, &actual) {
                changed.push(String::from_utf8_lossy(raw_path).into_owned());
            }
        }
        changed.sort();
        changed
    }

    /// Like [`Self::worktree_changes`], but skips non-UTF-8 paths instead of erroring so
    /// [`Self::watch_resolver`] captures concurrent UTF-8 saves even if a non-UTF-8 path also
    /// changed after backup.
    fn worktree_changes_utf8_only(&self) -> Result<Vec<String>, GitError> {
        let mut changes = Vec::new();
        let compared = self.edit_index(&self.git, |git| {
            changes = list_changed_utf8_paths(git, &[])?;
            Ok(())
        });
        if self.discarded_index().is_none() {
            return compared.map(|()| changes);
        }
        match self.backup() {
            Some(backup) if backup.base_index.exists() => {
                let no_hooks = ["-c", "core.hooksPath=/dev/null"];
                list_changed_utf8_paths(&self.git.with_index(&backup.base_index), &no_hooks)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Tracked files that differ from the index. Submodules are left out, as in inspection, and
    /// renames are not paired, so a deleted file is reported under its own name.
    ///
    /// Git also remembers in the index which files it found unchanged. Without that, tasks that run
    /// `git diff-files` would see the hidden files as changed.
    fn worktree_changes(&self) -> Result<Vec<String>, GitError> {
        let mut changes = Vec::new();
        let compared = self.edit_index(&self.git, |git| {
            changes = changed_files_filtered(
                git,
                &[],
                &self.snapshot.repo_root,
                &self.baseline.non_utf8_fingerprints,
            )?;
            Ok(())
        });
        if self.discarded_index().is_none() {
            return compared.map(|()| changes);
        }
        // Git deletes its index when its commit dies, at any moment. The backup has a copy from before
        // the tasks when tracked files are hidden, and only those matter then.
        match self.backup() {
            Some(backup) if backup.base_index.exists() => {
                // No hook of the user has to know about this copy.
                let no_hooks = ["-c", "core.hooksPath=/dev/null"];
                changed_files_filtered(
                    &self.git.with_index(&backup.base_index),
                    &no_hooks,
                    &self.snapshot.repo_root,
                    &self.baseline.non_utf8_fingerprints,
                )
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Whether a hidden file has the content that hiding gave it. Git can report such a file as
    /// modified, because a filter does not have to turn it back into what is in the index.
    fn is_checked_out(&self, path: &str) -> bool {
        self.backup()
            .is_none_or(|backup| self.is_version_of(&backup.orig_index_tree, path))
    }

    /// What the tasks changed, anywhere in the repository. Empty when no tasks ran.
    pub(crate) fn task_changes(&mut self) -> Result<TaskChanges, GitError> {
        let changes = self.compare()?;
        self.baseline.tasks_changed_nothing = Some(changes.is_empty());
        Ok(changes)
    }

    /// Verify every watched pre-existing dirty non-UTF-8 file independently of whether it still
    /// appears in `git diff` (for example, a task that wrote index content back over a dirty
    /// non-UTF-8 file disappears from `git diff` yet still erased the user's edit).
    fn verify_watched_non_utf8(&self) -> Result<(), GitError> {
        for (raw_path, expected) in &self.baseline.non_utf8_fingerprints {
            let actual = raw_file_state(&self.snapshot.repo_root, raw_path);
            if !matches_raw_state(expected, &actual) {
                let err = String::from_utf8(raw_path.clone())
                    .expect_err("watched non-UTF-8 path must contain invalid UTF-8");
                return Err(err.into());
            }
        }
        Ok(())
    }

    fn compare(&self) -> Result<TaskChanges, GitError> {
        let Some(before) = self.baseline.fingerprints.as_ref() else {
            return Ok(TaskChanges::default());
        };
        self.verify_watched_non_utf8()?;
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
        let mut unstaged: Vec<String> = differ_from_index
            .into_iter()
            .filter(|path| match before.get(path) {
                None => true,
                Some(fingerprint) => {
                    *fingerprint != file_fingerprint(&self.snapshot.repo_root.join(path))
                }
            })
            .collect();
        // A pre-resolve save that a resolver or task reverted back to the index content disappears
        // from `git diff`; include it whenever its on-disk fingerprint changed since
        // `watch_resolver`.
        if let Some(watch) = self.baseline.resolver.as_ref() {
            let mut seen: HashSet<String> = unstaged.iter().chain(&self_staged).cloned().collect();
            for (path, entry) in &watch.watched {
                if matches!(entry.kind, WatchedKind::ResolveSave { .. })
                    && !seen.contains(path)
                    && entry.fingerprint != file_fingerprint(&self.snapshot.repo_root.join(path))
                {
                    seen.insert(path.clone());
                    unstaged.push(path.clone());
                }
            }
        }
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
        if self.baseline.index_tree.is_none() && self.baseline.index_entries.is_none() {
            return Ok(Vec::new());
        }
        // When Git dropped the file with its commit, nothing counts.
        let checksum = index_checksum(&self.snapshot.index_file);
        let is_unchanged = checksum.is_some() && checksum == self.baseline.index_checksum;
        if is_unchanged || self.discarded_index().is_some() {
            return Ok(Vec::new());
        }
        if let Some(tree) = &self.baseline.index_tree {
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
                let path = String::from_utf8(path.to_vec())?;
                changes.push(IndexChange {
                    path,
                    deleted: status == b"D",
                });
            }
            return Ok(changes);
        }
        let Some(before) = &self.baseline.index_entries else {
            return Ok(Vec::new());
        };
        let after = self.read_index_entries()?;
        let mut changes = Vec::new();
        for (path, after_entries) in &after {
            if before.get(path) != Some(after_entries) {
                changes.push(IndexChange {
                    path: path.clone(),
                    deleted: false,
                });
            }
        }
        for path in before.keys() {
            if !after.contains_key(path) {
                changes.push(IndexChange {
                    path: path.clone(),
                    deleted: true,
                });
            }
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(changes)
    }

    /// Snapshot index entries via `git ls-files --stage -z` (skipping submodules so behavior
    /// matches `git diff --cached --ignore-submodules=all`). Works even when the index holds
    /// unmerged conflict stages where `git write-tree` fails.
    fn read_index_entries(&self) -> Result<IndexEntries, GitError> {
        let raw = self.git.run(&["ls-files", "--stage", "-z"])?;
        let mut entries: IndexEntries = HashMap::new();
        for record in raw.split(|&b| b == 0).filter(|rec| !rec.is_empty()) {
            let Some(tab) = record.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let header = std::str::from_utf8(&record[..tab]).map_err(|_| {
                GitError::from(String::from_utf8(record[..tab].to_vec()).unwrap_err())
            })?;
            let mut parts = header.split(' ');
            let (Some(mode), Some(oid), Some(stage_str)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if mode == "160000" {
                continue;
            }
            let Ok(stage) = stage_str.parse::<u8>() else {
                continue;
            };
            let path = String::from_utf8(record[tab + 1..].to_vec())?;
            entries
                .entry(path)
                .or_default()
                .push((mode.to_owned(), oid.to_owned(), stage));
        }
        Ok(entries)
    }

    /// Whether the tasks left every tracked file and the index as they were. After staging, only
    /// [`Self::task_changes`] from before knows that.
    pub(crate) fn tasks_changed_nothing(&self) -> bool {
        self.baseline
            .tasks_changed_nothing
            .unwrap_or_else(|| self.compare().is_ok_and(|changes| changes.is_empty()))
    }
}

/// Tracked files on disk that differ from the index of `git`, ignoring pre-existing untouched
/// unrelated non-UTF-8 unstaged paths while still returning [`GitError::InvalidUtf8`] if a task
/// created or mutated any non-UTF-8 path.
fn changed_files_filtered(
    git: &Git,
    options: &[&str],
    repo_root: &Path,
    ignored_non_utf8: &HashMap<Vec<u8>, RawFileState>,
) -> Result<Vec<String>, GitError> {
    let diff = [
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--ignore-submodules=all",
    ];
    let raw = git.run(&[options, &diff].concat())?;
    let mut out = Vec::new();
    for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        match String::from_utf8(entry.to_vec()) {
            Ok(path) => out.push(path),
            Err(err) => {
                if let Some(expected_state) = ignored_non_utf8.get(entry) {
                    let actual_state = raw_file_state(repo_root, entry);
                    if matches_raw_state(expected_state, &actual_state) {
                        continue;
                    }
                }
                return Err(err.into());
            }
        }
    }
    Ok(out)
}

/// Like [`changed_files_filtered`], returning only valid UTF-8 tracked paths that differ from
/// the index without failing on modified non-UTF-8 paths.
fn list_changed_utf8_paths(git: &Git, options: &[&str]) -> Result<Vec<String>, GitError> {
    let diff = [
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--ignore-submodules=all",
    ];
    let raw = git.run(&[options, &diff].concat())?;
    let mut out = Vec::new();
    for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        if let Ok(path) = String::from_utf8(entry.to_vec()) {
            out.push(path);
        }
    }
    Ok(out)
}

pub(super) fn capture_non_utf8_states(
    repo_root: &Path,
    paths: &[Vec<u8>],
) -> HashMap<Vec<u8>, RawFileState> {
    let mut map = HashMap::with_capacity(paths.len());
    for raw_path in paths {
        map.insert(raw_path.clone(), raw_file_state(repo_root, raw_path));
    }
    map
}

pub(super) fn matches_raw_state(expected: &RawFileState, actual: &RawFileState) -> bool {
    match (expected, actual) {
        (RawFileState::File(a), RawFileState::File(b))
        | (RawFileState::Symlink(a), RawFileState::Symlink(b)) => a == b,
        (RawFileState::Missing, RawFileState::Missing) => true,
        // Never treat a type swap or unreadable path as unchanged.
        _ => false,
    }
}

pub(super) fn raw_file_state(repo_root: &Path, raw_rel: &[u8]) -> RawFileState {
    let Some(abs) = raw_repo_path(repo_root, raw_rel) else {
        return RawFileState::Unreadable;
    };
    let meta = match fs::symlink_metadata(&abs) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return RawFileState::Missing,
        Err(_) => return RawFileState::Unreadable,
    };
    if meta.file_type().is_symlink() {
        match fs::read_link(&abs) {
            Ok(target) => {
                let bytes = target.as_os_str().as_encoded_bytes();
                RawFileState::Symlink((bytes.len() as u64, hash_bytes(bytes), false))
            }
            Err(_) => RawFileState::Unreadable,
        }
    } else if meta.file_type().is_file() {
        match fs::File::open(&abs).and_then(hash_reader) {
            Ok((len, sha256)) => RawFileState::File((len, sha256, is_executable(&meta))),
            Err(_) => RawFileState::Unreadable,
        }
    } else {
        RawFileState::Unreadable
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
pub(super) fn raw_rel_path(raw_rel: &[u8]) -> Option<&Path> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    Some(Path::new(OsStr::from_bytes(raw_rel)))
}

#[cfg(not(unix))]
pub(super) fn raw_rel_path(_raw_rel: &[u8]) -> Option<&Path> {
    None
}

pub(super) fn raw_repo_path(repo_root: &Path, raw_rel: &[u8]) -> Option<PathBuf> {
    raw_rel_path(raw_rel).map(|rel| repo_root.join(rel))
}

/// Deterministic streaming fingerprint (`(len, sha256, executable)`) of a file or symlink
/// on disk. Returns `None` if the path does not exist.
pub(super) fn file_fingerprint(path: &std::path::Path) -> Option<Fingerprint> {
    let meta = fs::symlink_metadata(path).ok()?;
    let (len, sha256) = if meta.file_type().is_symlink() {
        let target = fs::read_link(path).ok()?;
        let bytes = target.as_os_str().as_encoded_bytes();
        (bytes.len() as u64, hash_bytes(bytes))
    } else if meta.file_type().is_file() {
        hash_reader(fs::File::open(path).ok()?).ok()?
    } else {
        return None;
    };
    Some((len, sha256, is_executable(&meta)))
}

/// The checksum at the end of an index file, with SHA-1 or SHA-256. File times are not enough: on
/// Windows, two versions of the same size can have the same ones. `None` when Git left the checksum
/// out (`index.skipHash`), or there is no file.
pub(super) fn index_checksum(path: &Path) -> Option<Vec<u8>> {
    let mut file = fs::File::open(path).ok()?;
    file.seek(SeekFrom::End(-32)).ok()?;
    let mut end = vec![0; 32];
    file.read_exact(&mut end).ok()?;
    end[12..].iter().any(|&byte| byte != 0).then_some(end)
}

#[cfg(unix)]
pub(super) fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.file_type().is_file() && meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
pub(super) fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}
