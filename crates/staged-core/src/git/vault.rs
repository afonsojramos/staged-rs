//! Moves and copies untracked files exactly as they are, which Git cannot do.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use super::GitError;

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
        let status = restore_vaulted_no_overwrite(repo_root, &copy)?;
        Ok(matches!(status, RestoreStatus::Restored))
    }
}

/// Private vault directory inside `run_dir` storing exact hidden untracked entries.
pub(super) const UNTRACKED_VAULT_DIR_NAME: &str = "untracked-vault";

pub(super) enum RestoreStatus {
    Restored,
    Collided,
}

/// Raw filesystem fingerprint (type, full mode, length, 128-bit dual hash) for detecting
/// concurrent saves or chmods on untracked files between `create_backup` and `hide_unstaged`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawEntryFingerprint {
    pub(super) is_symlink: bool,
    pub(super) mode: u32,
    pub(super) len: u64,
    hash_fwd: u64,
    hash_rev: u64,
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

pub(super) fn remove_path_if_exists(path: &Path) -> std::io::Result<()> {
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
pub(super) fn restore_vaulted_no_overwrite(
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
