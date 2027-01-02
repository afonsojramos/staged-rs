//! Picks up after a run that was killed before it could restore the working tree.
//!
//! `SIGKILL` or a crash leaves `<git_dir>/staged-run-<id>` behind, and unstaged edits may exist only
//! in its backup: the ones the run hid, and visible ones that a task was writing to. Every run
//! records both in `<run_dir>/state` before it touches a file. The next run holds the same
//! per-worktree lock, so `staged` itself no longer runs for a leftover directory, and neither does
//! a Git command that was changing files (see `RepoLock::inheritable`). Tasks may still run.
//!
//! Two rules follow:
//!
//! - Put a hidden edit back only while its file still has exactly the staged content that hiding
//!   left there. Anything else is somebody's work.
//! - Delete a backup only when every edit in it is on disk in two runs in a row, because a task can
//!   overwrite an edit after the first look. Otherwise report it, and leave the decision to the
//!   user.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::backup::{BACKUP_REF_PREFIX, RUN_DIR_PREFIX};
use super::changes::raw_repo_path;
use super::hide::check_tracked_hide_safe;
use super::inspect::RepoLock;
use super::merge::{checkout_prefix_arg, exceeds_prefixed_path_limit};
use super::vault::{VaultedFile, is_cross_device_or_unsupported, remove_worktree_deleted_safe};
use super::{Git, GitError, encode_nul_paths};

const STATE_FILE_NAME: &str = "state";
/// A state file that is being written.
const STATE_DRAFT_NAME: &str = "state.tmp";

/// How far a run got, as recorded in its run directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Progress {
    /// Every edit is on disk: before the first task or hidden file, and at the end.
    NothingAtRisk,
    Running(AtRisk),
    /// The user knows about this backup, so it stays until they delete it.
    Reported {
        backup_ref: Option<String>,
    },
}

/// Edits that a killed run can leave damaged or missing. In `git commit -a`, that includes the
/// staged ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AtRisk {
    /// Nanoseconds since the Unix epoch.
    pub since: u128,
    /// `None` for `--no-stash` runs, whose backup is only in the run directory.
    pub backup_ref: Option<String>,
    /// Tree of the index before the run (Base O).
    pub index_tree: String,
    /// Tracked files whose edits are hidden.
    pub hidden: Vec<String>,
    /// Tracked files whose edits the tasks can see, and overwrite.
    pub visible: Vec<String>,
    /// Non-UTF-8 tracked files whose unstaged edits the tasks can see and overwrite.
    pub visible_raw: Vec<Vec<u8>>,
    /// Hidden untracked files, in vault order.
    pub untracked: Vec<(Vaulted, String)>,
    /// A later run found every edit on disk once.
    pub seen: bool,
    /// The user was told that some of these edits are only in the backup.
    pub reported: bool,
}

/// What a later run knows about an untracked file that was hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Vaulted {
    /// Not back on disk, as far as is known.
    Hidden,
    /// It was back on disk, so a difference is a later change.
    Back,
    /// It changed after it was back, and the user was told.
    Changed,
}

impl Progress {
    /// Replaces the file in one step, so a run killed here leaves the old or the new record.
    pub(crate) fn write(&self, run_dir: &Path) -> std::io::Result<()> {
        let mut text = String::new();
        let mut field = |tag: &str, value: &str| {
            text.push_str(tag);
            text.push_str(value);
            text.push('\0');
        };
        match self {
            Self::NothingAtRisk => field("nothing-at-risk", ""),
            Self::Reported { backup_ref } => {
                field("reported", "");
                field("", backup_ref.as_deref().unwrap_or(""));
            }
            Self::Running(run) => {
                field("running", "");
                field("", &run.since.to_string());
                field("", run.backup_ref.as_deref().unwrap_or(""));
                field("", &run.index_tree);
                for (name, set) in [("seen", run.seen), ("reported", run.reported)] {
                    field(name, if set { "=1" } else { "=0" });
                }
                for path in &run.hidden {
                    field("h", path);
                }
                for path in &run.visible {
                    field("v", path);
                }
                for path in &run.visible_raw {
                    field("V", &encode_hex(path));
                }
                for (vaulted, path) in &run.untracked {
                    let tag = match vaulted {
                        Vaulted::Hidden => "u",
                        Vaulted::Back => "b",
                        Vaulted::Changed => "c",
                    };
                    field(tag, path);
                }
            }
        }
        let draft = run_dir.join(STATE_DRAFT_NAME);
        fs::write(&draft, text)?;
        fs::rename(&draft, run_dir.join(STATE_FILE_NAME))
    }

    /// `None` when the file is damaged. Every field ends with NUL, so a cut file does not parse.
    fn parse(text: &str) -> Option<Self> {
        let optional = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        let mut fields = text.strip_suffix('\0')?.split('\0');
        match fields.next()? {
            "nothing-at-risk" => Some(Self::NothingAtRisk),
            "reported" => Some(Self::Reported {
                backup_ref: optional(fields.next()?),
            }),
            "running" => {
                let mut run = AtRisk {
                    since: fields.next()?.parse().ok()?,
                    backup_ref: optional(fields.next()?),
                    index_tree: fields.next()?.to_owned(),
                    seen: fields.next()? == "seen=1",
                    reported: fields.next()? == "reported=1",
                    ..AtRisk::default()
                };
                for field in fields {
                    let (tag, path) = field.split_at_checked(1)?;
                    match tag {
                        "h" => run.hidden.push(path.to_owned()),
                        "v" => run.visible.push(path.to_owned()),
                        "V" => run.visible_raw.push(decode_hex(path)?),
                        "u" => run.untracked.push((Vaulted::Hidden, path.to_owned())),
                        "b" => run.untracked.push((Vaulted::Back, path.to_owned())),
                        "c" => run.untracked.push((Vaulted::Changed, path.to_owned())),
                        _ => return None,
                    }
                }
                Some(Self::Running(run))
            }
            _ => None,
        }
    }
}

/// Delete a run directory that is recorded as [`Progress::NothingAtRisk`]. The record goes last. When
/// this is killed halfway, or Git still writes to a backup that a killed run never finished, the
/// next run sees the record and tries again. Without one, it would keep the rest forever.
pub(crate) fn delete_run_dir(run_dir: &Path) {
    let Ok(entries) = fs::read_dir(run_dir) else {
        return;
    };
    let mut is_empty = true;
    for entry in entries.flatten() {
        if entry.file_name() == STATE_FILE_NAME {
            continue;
        }
        let path = entry.path();
        let deleted = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        is_empty &= deleted.is_ok();
    }
    if is_empty {
        let _ = fs::remove_file(run_dir.join(STATE_FILE_NAME));
        if fs::remove_dir(run_dir).is_err() {
            let _ = Progress::NothingAtRisk.write(run_dir);
        }
    }
}

pub(crate) fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_nanos())
}

/// What was found for one interrupted run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Interrupted {
    /// These unstaged edits were missing and are back in the working tree.
    Restored { files: Vec<String> },
    /// The backup has edits that are not on disk, and only the user can tell which version counts.
    Kept(Kept),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Kept {
    pub run_dir: PathBuf,
    pub backup_ref: Option<String>,
    pub backup_commit: Option<String>,
    pub diff_base: Option<String>,
    /// Tracked files whose content differs from the backup. Empty when that is unknown.
    pub files: Vec<String>,
    /// Untracked files whose content differs from the vault.
    pub untracked: Vec<String>,
}

enum BackupRef {
    Missing,
    At(String),
    /// Git could not tell, for example because the ref is damaged.
    Unknown,
}

struct Recovery<'a> {
    /// Targets the index of the current run.
    git: &'a Git,
    lock: &'a RepoLock,
    repo_root: &'a Path,
    run_dir: &'a Path,
}

/// Handle every interrupted run of this worktree. `git` must target the index of the current run.
pub(crate) fn recover(
    git: &Git,
    lock: &RepoLock,
    repo_root: &Path,
    git_dir: &Path,
) -> Vec<Interrupted> {
    let Ok(entries) = fs::read_dir(git_dir) else {
        return Vec::new();
    };
    let mut runs: Vec<(PathBuf, Option<Progress>)> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(RUN_DIR_PREFIX))
        })
        .map(|entry| entry.path())
        .filter(|run_dir| {
            let _ = fs::remove_file(run_dir.join(STATE_DRAFT_NAME));
            // Only succeeds when the directory is empty: the run died right after creating it.
            fs::remove_dir(run_dir).is_err()
        })
        .filter_map(|run_dir| match fs::read(run_dir.join(STATE_FILE_NAME)) {
            // Version 0.1 wrote no state, and nothing tells whether its edits are missing.
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(_) => Some((run_dir, None)),
            Ok(bytes) => {
                let progress = String::from_utf8(bytes)
                    .ok()
                    .and_then(|text| Progress::parse(&text));
                Some((run_dir, progress))
            }
        })
        .collect();
    // Newest first: when several runs hid edits to the same file, the newest edit is the one the
    // user last had on disk.
    runs.sort_by_key(|(_, progress)| {
        std::cmp::Reverse(match progress {
            Some(Progress::Running(run)) => run.since,
            _ => 0,
        })
    });

    let mut found = Vec::new();
    for (run_dir, progress) in runs {
        let recovery = Recovery {
            git,
            lock,
            repo_root,
            run_dir: &run_dir,
        };
        recovery.recover(progress, &mut found);
    }
    found
}

impl Recovery<'_> {
    fn recover(&self, progress: Option<Progress>, found: &mut Vec<Interrupted>) {
        let (name, backup_ref) = self.backup_ref();
        let kept = |index_tree: &str, files: Vec<String>, untracked: Vec<String>| {
            let backup_commit = match &backup_ref {
                BackupRef::At(commit) => Some(commit.clone()),
                BackupRef::Missing | BackupRef::Unknown => None,
            };
            Interrupted::Kept(Kept {
                run_dir: self.run_dir.to_path_buf(),
                backup_ref: backup_commit.is_some().then(|| name.clone()),
                backup_commit,
                diff_base: self.base_of_edits(&name, index_tree),
                files,
                untracked,
            })
        };
        let mut run = match (progress, &backup_ref) {
            // Deleting the ref is how the message tells the user to dismiss a backup.
            (
                Some(
                    Progress::Running(AtRisk {
                        backup_ref: Some(_),
                        ..
                    })
                    | Progress::Reported {
                        backup_ref: Some(_),
                    },
                ),
                BackupRef::Missing,
            )
            | (Some(Progress::NothingAtRisk), _) => return self.delete(&name, &backup_ref),
            (Some(Progress::Reported { .. }), _) => return,
            (None, _) => return found.push(kept("", Vec::new(), Vec::new())),
            (Some(Progress::Running(run)), _) => run,
        };

        let Ok(mut outcome) = self.restore(&mut run) else {
            let mut files = run.hidden;
            files.extend(
                run.visible_raw
                    .into_iter()
                    .map(|raw| String::from_utf8_lossy(&raw).into_owned()),
            );
            let untracked = run.untracked.into_iter().map(|(_, path)| path).collect();
            return found.push(kept(&run.index_tree, files, untracked));
        };
        let incomplete = !outcome.missing.is_empty() || !outcome.vaulted.is_empty();
        let changed = !outcome.changed.is_empty()
            || !outcome.changed_raw.is_empty()
            || !outcome.changed_untracked.is_empty();
        let restored = !outcome.restored.is_empty();
        if restored {
            outcome.restored.sort();
            found.push(Interrupted::Restored {
                files: outcome.restored,
            });
        }
        if incomplete || changed {
            let mut changed_files = [outcome.missing.as_slice(), &outcome.changed].concat();
            changed_files.extend(
                outcome
                    .changed_raw
                    .iter()
                    .map(|raw| String::from_utf8_lossy(raw).into_owned()),
            );
            found.push(kept(
                &run.index_tree,
                changed_files,
                [outcome.vaulted.as_slice(), &outcome.changed_untracked].concat(),
            ));
        }

        // Edits that are on disk again are at risk like visible ones from now on.
        let back = std::mem::replace(&mut run.hidden, outcome.missing);
        run.visible
            .extend(back.into_iter().filter(|path| !run.hidden.contains(path)));
        if incomplete {
            // The message repeats, and stays complete.
        } else if changed {
            // Either a task damaged these edits, or the user went on editing. Mention it once.
            run.reported = true;
            run.visible.retain(|path| !outcome.changed.contains(path));
            run.visible_raw
                .retain(|path| !outcome.changed_raw.contains(path));
            for (vaulted, path) in &mut run.untracked {
                if outcome.changed_untracked.contains(path) {
                    *vaulted = Vaulted::Changed;
                }
            }
        } else if run.seen && !restored {
            if !run.reported {
                return self.delete(&name, &backup_ref);
            }
            let _ = Progress::Reported {
                backup_ref: run.backup_ref,
            }
            .write(self.run_dir);
            return;
        }
        run.seen = true;
        let _ = Progress::Running(run).write(self.run_dir);
    }

    /// What to compare the backup with to see its edits. That is the index, or in `git commit -a`,
    /// where every edit was staged, the commit before.
    fn base_of_edits(&self, backup_ref: &str, index_tree: &str) -> Option<String> {
        if index_tree.is_empty() {
            return None;
        }
        let resolve = |what: String| self.git.run_string(&["rev-parse", "-q", "--verify", &what]);
        let tree = resolve(format!("{backup_ref}^{{tree}}"));
        if tree.is_ok_and(|tree| tree == index_tree) {
            resolve(format!("{backup_ref}^1")).ok()
        } else {
            Some(index_tree.to_owned())
        }
    }

    fn backup_ref(&self) -> (String, BackupRef) {
        let id = self
            .run_dir
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(RUN_DIR_PREFIX))
            .unwrap_or_default();
        let name = format!("{BACKUP_REF_PREFIX}{id}");
        let lookup = self
            .git
            .run_string(&["for-each-ref", "--format=%(objectname)", &name]);
        let backup_ref = match lookup {
            Ok(commit) if !commit.is_empty() => BackupRef::At(commit),
            // Git also skips a damaged ref, but leaves its file.
            Ok(_)
                if self
                    .git
                    .run_string(&["rev-parse", "--git-path", &name])
                    .is_ok_and(|file| !self.repo_root.join(file).exists()) =>
            {
                BackupRef::Missing
            }
            _ => BackupRef::Unknown,
        };
        (name, backup_ref)
    }

    fn delete(&self, name: &str, backup_ref: &BackupRef) {
        // First, so that a kill in between leaves a directory that the next run deletes.
        let _ = Progress::NothingAtRisk.write(self.run_dir);
        if let BackupRef::At(commit) = backup_ref {
            let _ = self
                .git
                .raw(&["update-ref", "--no-deref", "-d", name, commit], None);
        }
        delete_run_dir(self.run_dir);
    }

    /// Put back what is safe to put back, and compare the rest with the backup.
    fn restore(&self, run: &mut AtRisk) -> Result<Outcome, GitError> {
        let mut outcome = Outcome::default();
        if !run.hidden.is_empty() || !run.visible.is_empty() || !run.visible_raw.is_empty() {
            let backup_index = self.run_dir.join("backup.index");
            // Git takes a missing index for an empty one, and every file for a deleted one.
            fs::metadata(&backup_index)?;
            let backup = self.git.with_index(backup_index);
            let in_backup = paths(&backup.run(&["ls-files", "-z"])?);
            let differs = changed_files(&backup, None)?;
            // Not in the backup means that the file was deleted, and that hiding brought it back.
            let lost = |path: &&String| {
                if in_backup.contains(path.as_bytes()) {
                    differs.contains(path.as_bytes())
                } else {
                    fs::symlink_metadata(self.repo_root.join(path)).is_ok()
                }
            };
            outcome.changed = run.visible.iter().filter(lost).cloned().collect();
            let lost_raw = |raw: &&Vec<u8>| {
                if in_backup.contains(raw.as_slice()) {
                    differs.contains(raw.as_slice())
                } else {
                    raw_repo_path(self.repo_root, raw)
                        .is_none_or(|abs| fs::symlink_metadata(abs).is_ok())
                }
            };
            outcome.changed_raw = run.visible_raw.iter().filter(lost_raw).cloned().collect();
            let missing: Vec<&String> = run.hidden.iter().filter(lost).collect();
            if !missing.is_empty() {
                let (edited, deleted): (Vec<&String>, Vec<&String>) = missing
                    .into_iter()
                    .partition(|path| in_backup.contains(path.as_bytes()));
                self.restore_tracked(&backup, &run.index_tree, &edited, &deleted, &mut outcome)?;
            }
        }
        for (index, (vaulted, path)) in run.untracked.iter_mut().enumerate() {
            // Absent when the run died before it moved this file, or after it moved the file back.
            let Some(file) = VaultedFile::in_vault(self.run_dir, index, path)? else {
                continue;
            };
            if file.is_in_place(self.repo_root) {
                if *vaulted == Vaulted::Hidden {
                    *vaulted = Vaulted::Back;
                }
                continue;
            }
            match vaulted {
                Vaulted::Changed => {}
                Vaulted::Back => outcome.changed_untracked.push(path.clone()),
                Vaulted::Hidden => {
                    let scratch = self.run_dir.join("restore-untracked");
                    let restored = file.restore_copy(self.repo_root, &scratch);
                    if restored.unwrap_or(false) {
                        *vaulted = Vaulted::Back;
                        outcome.restored.push(path.clone());
                    } else {
                        outcome.vaulted.push(path.clone());
                    }
                }
            }
        }
        Ok(outcome)
    }

    /// Restore the files that still have their content in `index_tree`. Files from `backup` are
    /// complete before they replace the ones on disk, so a failing filter or a full disk leaves the
    /// staged content, and the next run can try again.
    fn restore_tracked(
        &self,
        backup: &Git,
        index_tree: &str,
        edited: &[&String],
        deleted: &[&String],
        outcome: &mut Outcome,
    ) -> Result<(), GitError> {
        let staging = self.run_dir.join("restore");
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir_all(&staging)?;
        // Below the run directory, a long path can be too long for the system.
        let fits = |path: &str| !exceeds_prefixed_path_limit(&staging, path.len());
        let mut complete_first = edited.iter().filter(|path| fits(path)).peekable();
        if complete_first.peek().is_some() {
            let stdin = encode_nul_paths(complete_first.map(|path| path.as_str()));
            let prefix = checkout_prefix_arg(&staging);
            backup.run_with_stdin(
                &["checkout-index", &prefix, "-f", "-z", "--stdin"],
                Some(&stdin),
            )?;
        }
        // Compare after the checkout, because a filter can take long enough for the user to save a
        // file. The index may have moved on, so compare with the tree of the killed run.
        let changed_since = changed_files(self.git, Some(index_tree))?;
        let untouched = |path: &str| {
            !changed_since.contains(path.as_bytes())
                && check_tracked_hide_safe(self.repo_root, path).is_ok()
        };
        for path in deleted {
            if untouched(path) {
                remove_worktree_deleted_safe(self.repo_root, path);
                outcome.restored.push((*path).clone());
            } else {
                outcome.missing.push((*path).clone());
            }
        }
        for path in edited {
            if !untouched(path) {
                outcome.missing.push((*path).clone());
                continue;
            }
            let in_place = if fits(path) {
                match fs::rename(staging.join(path), self.repo_root.join(path)) {
                    Ok(()) => false,
                    // `git_dir` is on another file system.
                    Err(err) if is_cross_device_or_unsupported(&err) => true,
                    Err(err) => return Err(err.into()),
                }
            } else {
                true
            };
            if in_place {
                backup.run_locked(
                    &["checkout-index", "-f", "-z", "--stdin"],
                    &encode_nul_paths([path.as_str()]),
                    self.lock,
                )?;
            }
            outcome.restored.push((*path).clone());
        }
        Ok(())
    }
}

#[derive(Default)]
struct Outcome {
    /// Edits that were missing and are back.
    restored: Vec<String>,
    /// Hidden edits that are not on disk, in files that changed since.
    missing: Vec<String>,
    /// Untracked files in the vault, with something else in their place.
    vaulted: Vec<String>,
    /// Files whose edits were on disk and that differ from the backup now.
    changed: Vec<String>,
    /// Non-UTF-8 files whose edits were on disk and that differ from the backup now.
    changed_raw: Vec<Vec<u8>>,
    /// The same for untracked files.
    changed_untracked: Vec<String>,
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let (pairs, remainder) = text.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(pairs.len());
    for &[hi, lo] in pairs {
        out.push((nibble(hi)? << 4) | nibble(lo)?);
    }
    Some(out)
}

/// Tracked files on disk that differ from the index of `git`, or from `tree`.
fn changed_files(git: &Git, tree: Option<&str>) -> Result<HashSet<Vec<u8>>, GitError> {
    let mut args = vec![
        // Without it, Git lists files whose times differ and whose content does not.
        "-c",
        "diff.autoRefreshIndex=true",
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--ignore-submodules=all",
    ];
    args.extend(tree);
    args.push("--");
    Ok(paths(&git.run(&args)?))
}

fn paths(raw: &[u8]) -> HashSet<Vec<u8>> {
    raw.split(|&byte| byte == 0).map(<[u8]>::to_vec).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Something can stop the deletion at any entry: a kill, or here a directory without permission.
    #[cfg(unix)]
    #[test]
    fn a_run_directory_that_is_half_deleted_keeps_its_record() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("staged-half-deleted-{}", std::process::id()));
        let locked = dir.join("merge/b");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("file"), "x").unwrap();
        fs::write(dir.join("base.index"), "x").unwrap();
        Progress::NothingAtRisk.write(&dir).unwrap();
        let set_mode =
            |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();

        set_mode(0o500);
        delete_run_dir(&dir);
        // Permissions do not stop root.
        if dir.exists() {
            let text = fs::read_to_string(dir.join(STATE_FILE_NAME)).unwrap();
            assert_eq!(Progress::parse(&text), Some(Progress::NothingAtRisk));
            assert!(!dir.join("base.index").exists());
            set_mode(0o700);
            delete_run_dir(&dir);
        }
        assert!(!dir.exists());
    }

    #[test]
    fn progress_round_trips_and_rejects_a_cut_file() {
        let running = Progress::Running(AtRisk {
            since: 7,
            backup_ref: Some("refs/staged-backup/1".into()),
            index_tree: "abc".into(),
            hidden: vec!["h one".into(), "two\nlines".into()],
            visible: vec!["v".into()],
            visible_raw: vec![b"bad-\xff.txt".to_vec()],
            untracked: vec![
                (Vaulted::Hidden, "ü".into()),
                (Vaulted::Back, "b".into()),
                (Vaulted::Changed, "c d".into()),
            ],
            seen: true,
            reported: false,
        });
        let reported = Progress::Reported { backup_ref: None };
        let dir = std::env::temp_dir().join(format!("staged-progress-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for progress in [Progress::NothingAtRisk, reported, running] {
            progress.write(&dir).unwrap();
            let text = fs::read_to_string(dir.join(STATE_FILE_NAME)).unwrap();
            assert_eq!(Progress::parse(&text), Some(progress));
            assert_eq!(Progress::parse(&text[..text.len() - 1]), None);
        }
        assert_eq!(Progress::parse(""), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
