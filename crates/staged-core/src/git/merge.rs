use std::fs;
use std::path::{Path, PathBuf};

use super::{Git, GitError};

pub(crate) enum MergeFileResult {
    Clean { bytes: Vec<u8>, executable: bool },
    Conflict,
}

/// Extract a blob from `tree_oid:repo_path` with `core.autocrlf` and smudge filters applied
/// so line-ending drift never causes false merge conflicts.
pub(crate) fn cat_filtered(
    git: &Git,
    tree_oid: &str,
    repo_path: &str,
) -> Result<Vec<u8>, GitError> {
    let spec = format!("{tree_oid}:{repo_path}");
    git.run(&["cat-file", "--filters", &spec])
}

/// Returns `Some(true)` for executable blobs (`100755`), `Some(false)` for regular blobs
/// (`100644`), and `None` for symlinks (`120000`), submodules (`160000`), or missing entries.
pub(crate) fn regular_blob_executable(
    git: &Git,
    tree_oid: &str,
    repo_path: &str,
) -> Result<Option<bool>, GitError> {
    let out = git.run_string(&["ls-tree", tree_oid, "--", repo_path])?;
    if out.starts_with("100755 ") {
        Ok(Some(true))
    } else if out.starts_with("100644 ") {
        Ok(Some(false))
    } else {
        Ok(None)
    }
}

/// Run a 3-way blob merge between:
/// - `ours`: post-task file on disk (`repo_root/repo_path`)
/// - `base`: pre-run staged index blob (`orig_index_tree`)
/// - `theirs`: pre-run tracked working tree blob (`orig_worktree_tree`)
pub(crate) fn merge_partial_file(
    git: &Git,
    repo_root: &Path,
    merge_dir: &Path,
    orig_index_tree: &str,
    orig_worktree_tree: &str,
    repo_path: &str,
    worktree_deleted: bool,
) -> Result<MergeFileResult, GitError> {
    let ours_abs = repo_root.join(repo_path);

    // Modify/delete conflict (AD/MD unstaged deletion or task deleted file) or non-regular file
    // (symlink/typechange, checked via symlink_metadata so post-task symlinks are never followed)
    // cannot be text-merged safely.
    let is_regular_on_disk =
        fs::symlink_metadata(&ours_abs).is_ok_and(|meta| meta.file_type().is_file());
    let base_exec = regular_blob_executable(git, orig_index_tree, repo_path)?;
    let theirs_exec = regular_blob_executable(git, orig_worktree_tree, repo_path)?;
    let (Some(_), Some(worktree_executable)) = (base_exec, theirs_exec) else {
        return Ok(MergeFileResult::Conflict);
    };
    if worktree_deleted || !is_regular_on_disk {
        return Ok(MergeFileResult::Conflict);
    }

    let base_bytes = cat_filtered(git, orig_index_tree, repo_path)?;
    let theirs_bytes = cat_filtered(git, orig_worktree_tree, repo_path)?;

    let base_tmp = merge_dir.join("base");
    let theirs_tmp = merge_dir.join("theirs");
    fs::write(&base_tmp, &base_bytes)?;
    fs::write(&theirs_tmp, &theirs_bytes)?;

    let merge_out = git.raw(
        &[
            "merge-file",
            "-p",
            &ours_abs.to_string_lossy(),
            &base_tmp.to_string_lossy(),
            &theirs_tmp.to_string_lossy(),
        ],
        None,
    )?;

    match merge_out.status.code() {
        Some(0) => Ok(MergeFileResult::Clean {
            bytes: merge_out.stdout,
            executable: worktree_executable,
        }),
        Some(1..=127) => Ok(MergeFileResult::Conflict),
        // `git merge-file` exits with -1 (255 on Unix) for unmergeable binary files.
        Some(255 | -1)
            if String::from_utf8_lossy(&merge_out.stderr)
                .to_ascii_lowercase()
                .contains("binary") =>
        {
            Ok(MergeFileResult::Conflict)
        }
        code => Err(GitError::CommandFailed {
            cmd: format!("merge-file -p {repo_path}"),
            code,
            stderr: String::from_utf8_lossy(&merge_out.stderr).trim().to_owned(),
        }),
    }
}

/// Write a unified diff of the pre-run unstaged edits (`O -> B`) for conflicted paths
/// into `<run_dir>/unstaged-conflict.patch`.
pub(crate) fn write_conflict_patch(
    git: &Git,
    run_dir: &Path,
    orig_index_tree: &str,
    orig_worktree_tree: &str,
    conflicted_files: &[String],
) -> Result<PathBuf, GitError> {
    let mut patch_bytes = Vec::new();
    // Chunk path arguments so even large conflict sets stay under Windows' 32KB command-line limit.
    // Force neutral plumbing-like diff flags so user `.gitconfig` (external diff, color, noprefix)
    // and binary files never corrupt the recovery patch.
    for chunk in conflicted_files.chunks(64) {
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--binary",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            orig_index_tree,
            orig_worktree_tree,
            "--",
        ];
        args.extend(chunk.iter().map(String::as_str));
        let bytes = git.run(&args)?;
        patch_bytes.extend_from_slice(&bytes);
    }

    let patch_path = run_dir.join("unstaged-conflict.patch");
    fs::write(&patch_path, patch_bytes)?;
    Ok(patch_path)
}
