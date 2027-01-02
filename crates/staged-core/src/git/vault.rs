//! Moves and copies untracked files exactly as they are, which Git cannot do.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::GitError;
use crate::hash::{hash_bytes, hash_reader};

/// An untracked filesystem entry moved into `<run_dir>/untracked-vault/` while hidden.
/// Keeping the real entry in private storage preserves raw bytes (no clean/smudge filters),
/// exact Unix permissions (e.g. `0600` or `core.filemode=false`), and symlinks
/// (`core.symlinks=false`), while `untracked.index` + the 3rd parent commit preserve
/// `git stash apply --index` compatibility.
#[derive(Debug, Clone)]
pub(crate) struct VaultedFile {
    pub(super) repo_path: String,
    pub(super) vault_path: PathBuf,
    pub(super) is_symlink: bool,
    #[cfg(windows)]
    pub(super) is_symlink_dir: bool,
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
        let status = restore_vaulted_no_overwrite(repo_root, &copy, false)?;
        Ok(matches!(status, RestoreStatus::Restored))
    }
}

/// Private vault directory inside `run_dir` storing exact hidden untracked entries.
pub(crate) const UNTRACKED_VAULT_DIR_NAME: &str = "untracked-vault";

pub(super) enum RestoreStatus {
    Restored,
    Collided,
}

/// Raw filesystem fingerprint (type, full mode, length, SHA-256) for detecting
/// concurrent saves or chmods on untracked files between `create_backup` and `hide_unstaged`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawEntryFingerprint {
    pub(super) is_symlink: bool,
    pub(super) mode: u32,
    pub(super) len: u64,
    sha256: [u8; 32],
}

pub(super) fn prune_empty_parents(mut dir: Option<&Path>, stop_at: &Path) {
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

/// Remove a tracked file that was deleted in the pre-run working tree ONLY when every ancestor
/// inside `repo_root` is a real directory (never following a symlink outside the repository) and
/// the leaf itself is not a directory.
pub(crate) fn remove_worktree_deleted_safe(repo_root: &Path, rel: &str) {
    remove_worktree_deleted_safe_path(repo_root, Path::new(rel));
}

/// Same as [`remove_worktree_deleted_safe`], accepting any OS-encoded relative [`Path`] (including
/// non-UTF-8 Unix paths).
pub(crate) fn remove_worktree_deleted_safe_path(repo_root: &Path, rel_path: &Path) {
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
pub(super) fn is_untracked_path_obstructed(repo_root: &Path, rel: &str) -> bool {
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

pub(crate) fn is_cross_device_or_unsupported(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        ErrorKind::CrossesDevices | ErrorKind::Unsupported
    ) {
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
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(5 | 80 | 183 | 267)) {
        // ERROR_ACCESS_DENIED, ERROR_FILE_EXISTS, ERROR_ALREADY_EXISTS, ERROR_DIRECTORY
        return true;
    }
    false
}

pub(super) fn create_symlink_exact(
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

pub(super) fn copy_entry_exact(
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
    let mut src_file = File::open(src)?;
    copy_reader_exact(&mut src_file, &meta.permissions(), dst, create_new)
}

static TEMP_COPY_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempPathGuard(Option<PathBuf>);

impl TempPathGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = remove_entry_checked(&path);
        }
    }
}

/// Stream a regular file into a private temporary file in `dst`'s directory and publish it once
/// the entire source has been read. A mid-stream I/O error therefore cleans up the temporary file
/// without leaving a partial file at `dst`.
fn copy_reader_exact(
    reader: &mut dyn Read,
    perms: &fs::Permissions,
    dst: &Path,
    create_new: bool,
) -> io::Result<()> {
    if create_new && fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }

    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let (tmp_path, mut tmp_file) = loop {
        let seq = TEMP_COPY_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".staged-copy-{pid}-{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        // Keep private while writing; the original file may contain secrets.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    };
    let mut guard = TempPathGuard(Some(tmp_path.clone()));

    io::copy(reader, &mut tmp_file)?;
    drop(tmp_file);

    #[cfg(unix)]
    fs::set_permissions(&tmp_path, perms.clone())?;

    if create_new {
        publish_new_file(&tmp_path, dst, perms, true)?;
        guard.disarm();
    } else {
        fs::rename(&tmp_path, dst)?;
        guard.disarm();
        #[cfg(not(unix))]
        fs::set_permissions(dst, perms.clone())?;
    }

    Ok(())
}

/// Publish a fully-written local temp file to `dst` without ever overwriting an existing entry.
///
/// Prefers `fs::hard_link` (atomic `O_EXCL`-equivalent publication). When the destination
/// filesystem does not support hard links, falls back to `OpenOptions::create_new(true)` copying
/// from the completed local temp file so concurrent user files are never overwritten.
fn publish_new_file(
    tmp_path: &Path,
    dst: &Path,
    perms: &fs::Permissions,
    allow_hard_link: bool,
) -> io::Result<()> {
    if allow_hard_link {
        match fs::hard_link(tmp_path, dst) {
            Ok(()) => {
                let _ = remove_entry_checked(tmp_path);
                #[cfg(not(unix))]
                fs::set_permissions(dst, perms.clone())?;
                return Ok(());
            }
            Err(err) if is_cross_device_or_unsupported(&err) => {}
            Err(err) => return Err(err),
        }
    }

    let mut local_src = File::open(tmp_path)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut dst_file = opts.open(dst)?;
    // `dst` was exclusively created by us above; clean it up if copying or chmod fails.
    let mut dst_guard = TempPathGuard(Some(dst.to_path_buf()));
    io::copy(&mut local_src, &mut dst_file)?;
    drop(dst_file);
    fs::set_permissions(dst, perms.clone())?;
    dst_guard.disarm();
    let _ = remove_entry_checked(tmp_path);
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
                    #[allow(clippy::permissions_set_readonly_false)]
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

pub(super) fn remove_path_if_exists(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(path)
            } else {
                #[cfg(windows)]
                if meta.permissions().readonly() && !meta.file_type().is_symlink() {
                    let mut perms = meta.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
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
pub(super) fn move_entry_to_vault(src: &Path, dst: &Path) -> std::io::Result<()> {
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
/// When `keep_vault_copy` is `true`, copies to a fresh inode instead of hard-linking and leaves
/// `entry.vault_path` intact so an incomplete rollback preserves a complete vault.
pub(super) fn restore_vaulted_no_overwrite(
    repo_root: &Path,
    entry: &VaultedFile,
    keep_vault_copy: bool,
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
                if !keep_vault_copy {
                    remove_vault_file(&entry.vault_path);
                }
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
    // read-only regular files on Windows or whenever keeping a separate vault copy; use atomic
    // `hard_link` everywhere else.
    #[cfg(windows)]
    let prefer_copy =
        fs::symlink_metadata(&entry.vault_path).is_ok_and(|m| m.permissions().readonly());
    #[cfg(not(windows))]
    let prefer_copy = false;

    if !prefer_copy && !keep_vault_copy {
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
            if !keep_vault_copy {
                remove_vault_file(&entry.vault_path);
            }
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
pub(super) fn restore_vaulted_force(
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

pub(super) fn raw_entry_fingerprint(path: &Path) -> Result<Option<RawEntryFingerprint>, GitError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let is_symlink = meta.file_type().is_symlink();
    let (len, sha256) = if is_symlink {
        let target = fs::read_link(path)?;
        let bytes = target.as_os_str().as_encoded_bytes();
        (bytes.len() as u64, hash_bytes(bytes))
    } else if meta.file_type().is_file() {
        hash_reader(File::open(path)?)?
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

    Ok(Some(RawEntryFingerprint {
        is_symlink,
        mode,
        len,
        sha256,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingReader {
        first_chunk: Vec<u8>,
        sent_first: bool,
    }

    impl Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.sent_first {
                Err(io::Error::other("injected source read failure"))
            } else {
                self.sent_first = true;
                let n = buf.len().min(self.first_chunk.len());
                buf[..n].copy_from_slice(&self.first_chunk[..n]);
                Ok(n)
            }
        }
    }

    #[test]
    fn copy_reader_exact_leaves_no_partial_file_on_read_error_and_preserves_existing() {
        let dir = std::env::temp_dir().join(format!(
            "staged-vault-copy-test-{}-{}",
            std::process::id(),
            TEMP_COPY_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src_ref = dir.join("perms.ref");
        fs::write(&src_ref, b"ref").unwrap();
        let perms = fs::symlink_metadata(&src_ref).unwrap().permissions();
        let dst = dir.join("restored.bin");

        let mut failing = FailingReader {
            first_chunk: vec![b'a'; 64 * 1024],
            sent_first: false,
        };
        let err = copy_reader_exact(&mut failing, &perms, &dst, true).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Other);
        assert!(
            !dst.exists(),
            "partial file must not be published on source read error"
        );
        // No leftover temp files in destination directory.
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["perms.ref"]);

        // Retry with full source succeeds.
        let payload = b"complete restored payload\n";
        let mut ok_reader = io::Cursor::new(payload);
        copy_reader_exact(&mut ok_reader, &perms, &dst, true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), payload);

        // Concurrent user file at `dst` is preserved when `create_new` is true.
        fs::write(&dst, b"concurrent user edit\n").unwrap();
        let mut retry_reader = io::Cursor::new(payload);
        let err = copy_reader_exact(&mut retry_reader, &perms, &dst, true).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dst).unwrap(), b"concurrent user edit\n");

        // Force the unsupported-hard-link fallback with a competing file created immediately
        // before publication: must report `AlreadyExists` and preserve both the user file and the
        // completed temporary file.
        let staged_tmp = dir.join("staged-local.tmp");
        fs::write(&staged_tmp, b"vaulted backup content\n").unwrap();
        let competing = dir.join("competing.bin");
        fs::write(&competing, b"user arrived just before publish\n").unwrap();
        let err = publish_new_file(&staged_tmp, &competing, &perms, false).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(&competing).unwrap(),
            b"user arrived just before publish\n"
        );
        assert_eq!(fs::read(&staged_tmp).unwrap(), b"vaulted backup content\n");

        // When no competing file exists, the unsupported-hard-link fallback publishes cleanly.
        let fresh_dst = dir.join("fallback-published.bin");
        publish_new_file(&staged_tmp, &fresh_dst, &perms, false).unwrap();
        assert_eq!(fs::read(&fresh_dst).unwrap(), b"vaulted backup content\n");
        assert!(!staged_tmp.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
