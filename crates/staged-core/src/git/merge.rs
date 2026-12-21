use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use super::{Git, GitError, encode_nul_paths};

pub(crate) enum MergeFileResult {
    Clean { bytes: Vec<u8>, executable: bool },
    Conflict,
}

pub(crate) struct PartialMergeBatch<'a> {
    pub git: &'a Git,
    pub repo_root: &'a Path,
    pub merge_dir: &'a Path,
    pub backup_index: &'a Path,
    pub orig_index_tree: &'a str,
    pub orig_worktree_tree: &'a str,
    pub paths: &'a [&'a str],
    pub worktree_deleted: &'a HashSet<&'a str>,
}

/// Extract a single blob from `tree_oid:repo_path` with `core.autocrlf` and smudge filters applied
/// so line-ending drift never causes false merge conflicts.
fn cat_filtered(git: &Git, tree_oid: &str, repo_path: &str) -> Result<Vec<u8>, GitError> {
    let spec = format!("{tree_oid}:{repo_path}");
    git.run(&["cat-file", "--filters", &spec])
}

/// Batch-query executable status for `paths` in `tree_oid` using `git ls-tree -z`.
/// Entries are `Some(true)` for `100755`, `Some(false)` for `100644`, and `None` for symlinks,
/// submodules, or missing paths.
fn batch_regular_blob_executables(
    git: &Git,
    tree_oid: &str,
    paths: &[&str],
) -> Result<HashMap<String, Option<bool>>, GitError> {
    let mut modes = HashMap::with_capacity(paths.len());
    for chunk in paths.chunks(64) {
        let mut args = Vec::with_capacity(chunk.len() + 4);
        args.extend(["ls-tree", "-z", tree_oid, "--"]);
        args.extend(chunk.iter().copied());
        let out = git.run(&args)?;
        for entry in out.split(|&b| b == 0).filter(|e| !e.is_empty()) {
            let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let header = &entry[..tab];
            let path = String::from_utf8(entry[tab + 1..].to_vec())?;
            let mode = if header.starts_with(b"100755 ") {
                Some(true)
            } else if header.starts_with(b"100644 ") {
                Some(false)
            } else {
                None
            };
            modes.insert(path, mode);
        }
    }
    Ok(modes)
}

fn checkout_prefix_arg(dir: &Path) -> String {
    let mut raw = dir.to_string_lossy().into_owned();
    if cfg!(windows) {
        raw = raw.replace('\\', "/");
    }
    if !raw.ends_with('/') {
        raw.push('/');
    }
    format!("--prefix={raw}")
}

fn run_merge_file(
    git: &Git,
    ours_abs: &Path,
    base_path: &Path,
    theirs_path: &Path,
    repo_path: &str,
    worktree_executable: bool,
) -> Result<MergeFileResult, GitError> {
    let merge_out = git.raw(
        &[
            "merge-file",
            "-p",
            &ours_abs.to_string_lossy(),
            &base_path.to_string_lossy(),
            &theirs_path.to_string_lossy(),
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

/// Run batched, parallel 3-way blob merges between:
/// - `ours`: post-task files on disk (`repo_root/<path>`)
/// - `base`: pre-run staged index blobs (`orig_index_tree`)
/// - `theirs`: pre-run tracked working tree blobs (`orig_worktree_tree`, checked out via `backup_index`)
///
/// Returns one [`MergeFileResult`] per entry in `batch.paths`, preserving input order.
pub(crate) fn merge_partial_files(
    batch: &PartialMergeBatch<'_>,
) -> Result<Vec<MergeFileResult>, GitError> {
    if batch.paths.is_empty() {
        return Ok(Vec::new());
    }

    // 1. Batch-check regular-blob modes in O and B in parallel (2 `git ls-tree` calls instead of 2N).
    let (base_modes, theirs_modes) = thread::scope(|scope| {
        let base_handle = scope.spawn(|| {
            batch_regular_blob_executables(batch.git, batch.orig_index_tree, batch.paths)
        });
        let theirs_res =
            batch_regular_blob_executables(batch.git, batch.orig_worktree_tree, batch.paths);
        let base_res = base_handle.join().expect("ls-tree base worker panicked");
        Ok::<_, GitError>((base_res?, theirs_res?))
    })?;

    let mut results: Vec<Option<MergeFileResult>> = (0..batch.paths.len()).map(|_| None).collect();
    let mut candidates: Vec<(usize, &str, bool)> = Vec::new();

    for (idx, &repo_path) in batch.paths.iter().enumerate() {
        let ours_abs = batch.repo_root.join(repo_path);
        // Modify/delete conflict (AD/MD unstaged deletion or task deleted file) or non-regular file
        // (symlink/typechange, checked via symlink_metadata so post-task symlinks are never followed)
        // cannot be text-merged safely.
        let is_regular_on_disk =
            fs::symlink_metadata(&ours_abs).is_ok_and(|meta| meta.file_type().is_file());
        let base_exec = base_modes.get(repo_path).copied().flatten();
        let theirs_exec = theirs_modes.get(repo_path).copied().flatten();
        match (base_exec, theirs_exec) {
            (Some(_), Some(worktree_executable))
                if !batch.worktree_deleted.contains(repo_path) && is_regular_on_disk =>
            {
                candidates.push((idx, repo_path, worktree_executable));
            }
            _ => {
                results[idx] = Some(MergeFileResult::Conflict);
            }
        }
    }

    if candidates.is_empty() {
        return Ok(results
            .into_iter()
            .map(|r| r.expect("every path resolved"))
            .collect());
    }

    // 2. Single-file fast path: avoid `read-tree` overhead by running two parallel `cat-file`s.
    if candidates.len() == 1 {
        let (idx, repo_path, worktree_executable) = candidates[0];
        let (base_bytes, theirs_bytes) = thread::scope(|scope| {
            let base_handle =
                scope.spawn(|| cat_filtered(batch.git, batch.orig_index_tree, repo_path));
            let theirs_res = cat_filtered(batch.git, batch.orig_worktree_tree, repo_path);
            let base_res = base_handle.join().expect("cat-file base worker panicked");
            Ok::<_, GitError>((base_res?, theirs_res?))
        })?;
        let base_tmp = batch.merge_dir.join("base");
        let theirs_tmp = batch.merge_dir.join("theirs");
        fs::write(&base_tmp, &base_bytes)?;
        fs::write(&theirs_tmp, &theirs_bytes)?;
        let ours_abs = batch.repo_root.join(repo_path);
        results[idx] = Some(run_merge_file(
            batch.git,
            &ours_abs,
            &base_tmp,
            &theirs_tmp,
            repo_path,
            worktree_executable,
        )?);
        return Ok(results
            .into_iter()
            .map(|r| r.expect("every path resolved"))
            .collect());
    }

    // 3. Multi-file path: materialize all filtered `base` and `theirs` blobs in 2 parallel
    //    `git checkout-index --prefix=... -f -z --stdin` calls (no 2N `cat-file` spawns).
    let base_root = batch.merge_dir.join("b");
    let theirs_root = batch.merge_dir.join("t");
    let _ = fs::remove_dir_all(&base_root);
    let _ = fs::remove_dir_all(&theirs_root);
    fs::create_dir_all(&base_root)?;
    fs::create_dir_all(&theirs_root)?;

    let base_prefix = checkout_prefix_arg(&base_root);
    let theirs_prefix = checkout_prefix_arg(&theirs_root);
    let stdin = encode_nul_paths(candidates.iter().map(|&(_, path, _)| path));

    thread::scope(|scope| {
        let base_handle = scope.spawn(|| -> Result<(), GitError> {
            let base_index = batch.merge_dir.join("base.index");
            let base_git = batch.git.with_index(&base_index);
            base_git.run(&["read-tree", batch.orig_index_tree])?;
            base_git.run_with_stdin(
                &["checkout-index", &base_prefix, "-f", "-z", "--stdin"],
                Some(&stdin),
            )?;
            Ok(())
        });
        let theirs_res: Result<(), GitError> = (|| {
            let theirs_git = batch.git.with_index(batch.backup_index);
            theirs_git.run_with_stdin(
                &["checkout-index", &theirs_prefix, "-f", "-z", "--stdin"],
                Some(&stdin),
            )?;
            Ok(())
        })();
        let base_res = base_handle
            .join()
            .expect("checkout-index base worker panicked");
        base_res?;
        theirs_res
    })?;

    // 4. Run `git merge-file -p` across candidates in parallel with a bounded worker pool.
    let worker_count = thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(8)
        .min(candidates.len());
    let next = AtomicUsize::new(0);
    let mut candidate_results: Vec<Option<Result<MergeFileResult, GitError>>> =
        (0..candidates.len()).map(|_| None).collect();
    let slots: Vec<std::sync::Mutex<Option<Result<MergeFileResult, GitError>>>> = (0..candidates
        .len())
        .map(|_| std::sync::Mutex::new(None))
        .collect();

    thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let pos = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(_, repo_path, worktree_executable)) = candidates.get(pos) else {
                        break;
                    };
                    let ours_abs = batch.repo_root.join(repo_path);
                    let base_path = base_root.join(repo_path);
                    let theirs_path = theirs_root.join(repo_path);
                    let res = run_merge_file(
                        batch.git,
                        &ours_abs,
                        &base_path,
                        &theirs_path,
                        repo_path,
                        worktree_executable,
                    );
                    *slots[pos]
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
                }
            });
        }
    });

    for (pos, slot) in slots.into_iter().enumerate() {
        candidate_results[pos] = slot
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    for (pos, res) in candidate_results.into_iter().enumerate() {
        let (idx, _, _) = candidates[pos];
        results[idx] = Some(res.expect("every candidate merged")?);
    }

    Ok(results
        .into_iter()
        .map(|r| r.expect("every path resolved"))
        .collect())
}

/// Write a unified diff of the pre-run unstaged edits (`O -> B`) for conflicted paths
/// into `<run_dir>/unstaged-conflict.patch`.
pub(crate) fn write_conflict_patch(
    git: &Git,
    patch_path: &Path,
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

    fs::write(patch_path, patch_bytes)?;
    Ok(patch_path.to_path_buf())
}
