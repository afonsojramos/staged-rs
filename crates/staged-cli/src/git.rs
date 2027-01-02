//! The Git commands that find configs. `staged-core` runs all others.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use staged_core::__private::{ProcessOutput, ProcessTree};
use staged_core::CancelToken;

/// Failure resolving `--diff-base`, distinguishing CLI usage errors (exit code 2) from
/// repository or Git runtime failures (exit code 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffBaseError {
    Usage(String),
    Runtime(String),
}

impl DiffBaseError {
    pub fn is_usage(&self) -> bool {
        matches!(self, Self::Usage(_))
    }
}

impl fmt::Display for DiffBaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::Runtime(msg) => f.write_str(msg),
        }
    }
}

/// Base ref and concrete commit range resolved for `--diff-base`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDiffBase {
    /// Human-readable ref that was selected (for example `origin/main` or `main`).
    pub base_ref: String,
    /// Unambiguous `<merge-base-oid>..HEAD` range passed to `FileSelection::Diff`.
    pub range: String,
}

/// Resolve `--diff-base [REF]` into a `<merge-base>..HEAD` range.
pub fn resolve_diff_base(
    cwd: &Path,
    explicit_repo_root: Option<&Path>,
    explicit_base: Option<&str>,
    cancel: &CancelToken,
) -> Result<ResolvedDiffBase, DiffBaseError> {
    let env_vars = [
        ("GITHUB_BASE_REF", std::env::var("GITHUB_BASE_REF").ok()),
        (
            "CI_MERGE_REQUEST_TARGET_BRANCH_NAME",
            std::env::var("CI_MERGE_REQUEST_TARGET_BRANCH_NAME").ok(),
        ),
    ];
    resolve_diff_base_with_env(cwd, explicit_repo_root, explicit_base, &env_vars, cancel)
}

fn resolve_diff_base_with_env(
    cwd: &Path,
    explicit_repo_root: Option<&Path>,
    explicit_base: Option<&str>,
    ci_env: &[(&str, Option<String>)],
    cancel: &CancelToken,
) -> Result<ResolvedDiffBase, DiffBaseError> {
    let dir = explicit_repo_root.unwrap_or(cwd);
    let stop = AtomicBool::new(false);

    // Validate explicit CLI ref syntax before probing Git so bad usage returns exit code 2 even
    // outside a repository.
    let validated_explicit = match explicit_base.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_base_ref(raw, "--diff-base").map_err(DiffBaseError::Usage)?),
        None => None,
    };

    // Ensure we are inside a Git repository before probing refs.
    run_cancellable(dir, &["rev-parse", "--git-dir"], &stop, cancel).map_err(|err| {
        if cancel.is_cancelled() {
            DiffBaseError::Runtime(err)
        } else {
            DiffBaseError::Runtime(format!(
                "cannot resolve `--diff-base`: not inside a Git repository ({err})"
            ))
        }
    })?;

    if resolve_commit_ref(dir, "HEAD", &stop, cancel)
        .map_err(DiffBaseError::Runtime)?
        .is_none()
    {
        return Err(DiffBaseError::Runtime(
            "cannot resolve `--diff-base`: repository has no commits yet".to_owned(),
        ));
    }

    let (display_ref, verified_oid) = match validated_explicit {
        Some(base) => {
            let Some(oid) =
                resolve_commit_ref(dir, base, &stop, cancel).map_err(DiffBaseError::Runtime)?
            else {
                return Err(DiffBaseError::Runtime(format!(
                    "diff base `{base}` does not resolve to a commit in this repository"
                )));
            };
            (base.to_owned(), oid)
        }
        None => detect_base_ref(dir, ci_env, &stop, cancel).map_err(DiffBaseError::Runtime)?,
    };

    let merge_base_output =
        run_cancellable_output(dir, &["merge-base", &verified_oid, "HEAD"], &stop, cancel)
            .map_err(DiffBaseError::Runtime)?;
    if !merge_base_output.status.success() {
        return Err(DiffBaseError::Runtime(format!(
            "could not find a merge base between `{display_ref}` and `HEAD` (shallow clone or unrelated histories). Fetch more history (for example: `actions/checkout` with `fetch-depth: 0`) or pass `--diff` explicitly."
        )));
    }
    let merge_base = String::from_utf8_lossy(&merge_base_output.stdout)
        .trim()
        .to_owned();
    if merge_base.is_empty() || merge_base.chars().any(char::is_whitespace) {
        return Err(DiffBaseError::Runtime(format!(
            "unexpected `git merge-base` output for `{display_ref}` and `HEAD`"
        )));
    }

    Ok(ResolvedDiffBase {
        base_ref: display_ref,
        range: format!("{merge_base}..HEAD"),
    })
}

fn detect_base_ref(
    dir: &Path,
    ci_env: &[(&str, Option<String>)],
    stop: &AtomicBool,
    cancel: &CancelToken,
) -> Result<(String, String), String> {
    for (env_name, value) in ci_env {
        let Some(raw) = value.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let base = validate_base_ref(raw, env_name)?;
        // CI base variables always name a target branch; restrict lookups to branch namespaces so
        // an unfetched branch never silently resolves to an unrelated tag.
        let candidates: Vec<(String, String)> =
            if base.starts_with("refs/heads/") || base.starts_with("refs/remotes/") {
                vec![(base.to_owned(), base.to_owned())]
            } else if base.starts_with("origin/") {
                vec![(base.to_owned(), format!("refs/remotes/{base}"))]
            } else {
                vec![
                    (
                        format!("origin/{base}"),
                        format!("refs/remotes/origin/{base}"),
                    ),
                    (base.to_owned(), format!("refs/heads/{base}")),
                ]
            };
        for (display, full_ref) in candidates {
            if let Some(oid) = resolve_exact_branch_ref(dir, &full_ref, stop, cancel)? {
                return Ok((display, oid));
            }
        }
        return Err(format!(
            "could not resolve base branch `{base}` from `{env_name}` (tried `origin/{base}` and `{base}`). Fetch the base branch in CI first (for example: `git fetch origin {base}` or `actions/checkout` with `fetch-depth: 0`)."
        ));
    }

    // Fall back to `refs/remotes/origin/HEAD`, then common default branches.
    let sym = run_cancellable_output(
        dir,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
        stop,
        cancel,
    )?;
    if sym.status.success() {
        let candidate = String::from_utf8_lossy(&sym.stdout).trim().to_owned();
        if let Ok(valid) = validate_base_ref(&candidate, "refs/remotes/origin/HEAD") {
            let full = format!("refs/remotes/{valid}");
            if let Some(oid) = resolve_exact_branch_ref(dir, &full, stop, cancel)? {
                return Ok((valid.to_owned(), oid));
            }
        }
    }

    for (display, full_ref) in [
        ("origin/main", "refs/remotes/origin/main"),
        ("origin/master", "refs/remotes/origin/master"),
        ("main", "refs/heads/main"),
        ("master", "refs/heads/master"),
    ] {
        if let Some(oid) = resolve_exact_branch_ref(dir, full_ref, stop, cancel)? {
            return Ok((display.to_owned(), oid));
        }
    }

    Err(
        "could not auto-detect a diff base (checked GITHUB_BASE_REF, CI_MERGE_REQUEST_TARGET_BRANCH_NAME, origin/HEAD, origin/main, origin/master, main, master). Pass an explicit ref with `--diff-base <REF>`."
            .to_owned(),
    )
}

fn validate_base_ref<'a>(raw: &'a str, source: &str) -> Result<&'a str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid empty diff base ({source})"));
    }
    if trimmed.contains("..") {
        return Err(format!(
            "invalid diff base `{trimmed}` ({source}): pass a single ref to `--diff-base`, or pass a commit range to `--diff`"
        ));
    }
    if trimmed.starts_with('-')
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\'' || c == '"')
    {
        return Err(format!(
            "invalid diff base `{trimmed}` ({source}): ref must not start with `-` or contain whitespace, quotes, or control characters"
        ));
    }
    Ok(trimmed)
}

/// Resolve an exact branch ref (`refs/heads/...` or `refs/remotes/...`) via `show-ref --verify`
/// so Git never expands a missing branch name into a tag such as `refs/tags/refs/heads/ghost`.
fn resolve_exact_branch_ref(
    root: &Path,
    full_ref: &str,
    stop: &AtomicBool,
    cancel: &CancelToken,
) -> Result<Option<String>, String> {
    if !full_ref.starts_with("refs/heads/") && !full_ref.starts_with("refs/remotes/") {
        return Ok(None);
    }
    let output = run_cancellable_output(
        root,
        &["show-ref", "--verify", "--hash", full_ref],
        stop,
        cancel,
    )?;
    if !output.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if oid.is_empty() {
        return Ok(None);
    }
    // Peel/verify the exact object ID is a commit.
    resolve_commit_ref(root, &oid, stop, cancel)
}

fn resolve_commit_ref(
    root: &Path,
    ref_name: &str,
    stop: &AtomicBool,
    cancel: &CancelToken,
) -> Result<Option<String>, String> {
    let spec = format!("{ref_name}^{{commit}}");
    let output = run_cancellable_output(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
        stop,
        cancel,
    )?;
    if output.status.success() {
        let oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !oid.is_empty() {
            return Ok(Some(oid));
        }
    }
    Ok(None)
}

fn run_cancellable_output(
    root: &Path,
    args: &[&str],
    stop: &AtomicBool,
    cancel: &CancelToken,
) -> Result<Output, String> {
    let mut cmd = command(root, args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run_tree_cancellable(cmd, None, stop, cancel)
}

/// Runs Git in `root`. A path in `args` is never a pattern.
#[cfg_attr(not(test), allow(dead_code))]
pub fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let stop = AtomicBool::new(false);
    let cancel = CancelToken::new();
    run_cancellable(root, args, &stop, &cancel)
}

/// Runs Git in `root`, killing and reaping the process tree promptly if `stop` or `cancel` fires.
pub fn run_cancellable(
    root: &Path,
    args: &[&str],
    stop: &AtomicBool,
    cancel: &CancelToken,
) -> Result<Vec<u8>, String> {
    let mut cmd = command(root, args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_tree_cancellable(cmd, None, stop, cancel)?;
    checked(args, Ok(output))
}

/// The paths that Git ignores. This does not look at the index, so Git must not track them.
#[cfg_attr(not(test), allow(dead_code))]
pub fn ignored(root: &Path, paths: &[String]) -> Result<HashSet<String>, String> {
    let stop = AtomicBool::new(false);
    let cancel = CancelToken::new();
    ignored_cancellable(root, paths, &stop, &cancel)
}

/// Cancellable variant of [`ignored`] used by background config discovery.
pub fn ignored_cancellable(
    root: &Path,
    paths: &[String],
    stop: &AtomicBool,
    cancel: &CancelToken,
) -> Result<HashSet<String>, String> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    // With the index, Git compares each path with every tracked file.
    let args = ["check-ignore", "-z", "--stdin", "--no-index"];
    // This command fails with literal pathspecs. A path that starts with `./` is always literal.
    let input = format!("./{}", paths.join("\0./"));
    let mut cmd = command(root, &args);
    cmd.env("GIT_LITERAL_PATHSPECS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_tree_cancellable(cmd, Some(input.as_bytes()), stop, cancel)?;
    // It ignores none of them.
    if output.status.code() == Some(1) {
        return Ok(HashSet::new());
    }
    let ignored =
        String::from_utf8(checked(&args, Ok(output))?).map_err(|error| error.to_string())?;
    let ignored = ignored
        .split('\0')
        .filter_map(|path| path.strip_prefix("./"));
    Ok(ignored.map(str::to_owned).collect())
}

fn run_tree_cancellable(
    mut cmd: Command,
    stdin_bytes: Option<&[u8]>,
    stop: &AtomicBool,
    cancel: &CancelToken,
) -> Result<Output, String> {
    if stop.load(Ordering::Acquire) || cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let tree =
        ProcessTree::spawn(&mut cmd).map_err(|error| format!("cannot start Git: {error}"))?;
    match tree
        .collect_output(stdin_bytes, None, |_| {
            stop.load(Ordering::Acquire) || cancel.is_cancelled()
        })
        .map_err(|error| format!("failed to run Git: {error}"))?
    {
        ProcessOutput::Exited(output) => Ok(output),
        _ => Err("cancelled".to_owned()),
    }
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["-c", "core.quotepath=false"]);
    // Preserve relative `GIT_DIR` / `GIT_WORK_TREE` against the process directory when
    // `current_dir` changes to `root`. Leave `GIT_INDEX_FILE` untouched so Git resolves a relative
    // index from `root` (the worktree root), matching `staged-core`.
    for key in ["GIT_DIR", "GIT_WORK_TREE"] {
        if let Some(val) = std::env::var_os(key)
            && !val.is_empty()
        {
            let path = Path::new(&val);
            if path.is_relative()
                && let Ok(abs) = std::path::absolute(path)
            {
                command.env(key, abs);
            }
        }
    }
    command.args(args);
    command
}

/// What a command printed, when it succeeded.
fn checked(args: &[&str], output: std::io::Result<Output>) -> Result<Vec<u8>, String> {
    let output = output.map_err(|error| format!("cannot start Git: {error}"))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(format!(
        "`git {}` failed ({}): {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// Paths can look like options, patterns, or pathspecs.
    #[test]
    fn git_says_which_paths_it_ignores() {
        let root = std::env::temp_dir().join(format!("staged-ignored-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a/node_modules")).unwrap();
        run(&root, &["init", "-q"]).unwrap();
        fs::write(
            root.join(".gitignore"),
            "node_modules\nignored*\n!ignored-not\n[[]id]\n:odd\n",
        )
        .unwrap();
        fs::write(root.join("a/node_modules/x.js"), "").unwrap();
        let paths = [
            "a/node_modules",
            "a/node_modules/x.js",
            "a/x.js",
            "ignored file",
            "ignored-not",
            "[id]",
            "i",
            ":odd",
            ":(top)x",
            "-z",
        ];
        let ignored = |paths: &[&str]| {
            let paths: Vec<String> = paths.iter().map(|&path| path.to_owned()).collect();
            let mut ignored: Vec<String> = ignored(&root, &paths).unwrap().into_iter().collect();
            ignored.sort();
            ignored
        };
        let expected = [
            ":odd",
            "[id]",
            "a/node_modules",
            "a/node_modules/x.js",
            "ignored file",
        ];
        assert_eq!(ignored(&paths), expected);
        for none in [&["a/x.js", "-z"][..], &[]] {
            assert_eq!(ignored(none), Vec::<String>::new());
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// More than fits into the pipes, in both directions.
    #[test]
    fn git_answers_about_many_paths() {
        let root = std::env::temp_dir().join(format!("staged-many-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        run(&root, &["init", "-q"]).unwrap();
        fs::write(root.join(".gitignore"), "odd*\n").unwrap();
        let paths: Vec<String> = (0..20_000)
            .map(|at| format!("{}-{at}", if at % 2 == 1 { "odd" } else { "even" }))
            .collect();
        let ignored = ignored(&root, &paths).unwrap();
        assert_eq!(ignored.len(), 10_000);
        assert!(ignored.iter().all(|path| path.starts_with("odd-")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_error_says_what_failed() {
        let root = std::env::temp_dir();
        let error = run(&root, &["no-such-command"]).unwrap_err();
        assert!(error.starts_with("`git no-such-command` failed"), "{error}");
        // The rest is from Git, in the language of the user.
        assert_eq!(error.matches("no-such-command").count(), 2, "{error}");
    }

    #[test]
    fn resolve_diff_base_auto_detects_ci_env_origin_head_and_fallbacks() {
        let work = std::env::temp_dir().join(format!("staged-diff-base-{}", std::process::id()));
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).unwrap();

        run(&work, &["init", "-q", "-b", "trunk"]).unwrap();
        run(&work, &["config", "user.name", "Test"]).unwrap();
        run(&work, &["config", "user.email", "test@example.com"]).unwrap();
        run(&work, &["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(work.join("base.txt"), "base\n").unwrap();
        run(&work, &["add", "base.txt"]).unwrap();
        run(&work, &["commit", "-q", "-m", "init"]).unwrap();
        let base_oid = String::from_utf8_lossy(&run(&work, &["rev-parse", "HEAD"]).unwrap())
            .trim()
            .to_owned();
        run(
            &work,
            &["update-ref", "refs/remotes/origin/trunk", &base_oid],
        )
        .unwrap();
        run(
            &work,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        )
        .unwrap();

        run(&work, &["checkout", "-q", "-b", "feature"]).unwrap();
        fs::write(work.join("feat.txt"), "feat\n").unwrap();
        run(&work, &["add", "feat.txt"]).unwrap();
        run(&work, &["commit", "-q", "-m", "feat"]).unwrap();

        let cancel = CancelToken::new();

        // 1. Empty GITHUB_BASE_REF (as on GitHub Actions `push`) falls through to `origin/HEAD`.
        let detected = resolve_diff_base_with_env(
            &work,
            None,
            None,
            &[
                ("GITHUB_BASE_REF", Some(String::new())),
                ("CI_MERGE_REQUEST_TARGET_BRANCH_NAME", None),
            ],
            &cancel,
        )
        .unwrap();
        assert_eq!(detected.base_ref, "origin/trunk");
        assert_eq!(detected.range, format!("{base_oid}..HEAD"));

        // 2. Non-empty GITHUB_BASE_REF resolves `origin/<ref>`.
        let from_gh = resolve_diff_base_with_env(
            &work,
            None,
            None,
            &[
                ("GITHUB_BASE_REF", Some("trunk".to_owned())),
                ("CI_MERGE_REQUEST_TARGET_BRANCH_NAME", None),
            ],
            &cancel,
        )
        .unwrap();
        assert_eq!(from_gh.base_ref, "origin/trunk");
        assert_eq!(from_gh.range, format!("{base_oid}..HEAD"));

        // 3. Missing GITHUB_BASE_REF fails with a fetch hint rather than silently guessing.
        let missing = resolve_diff_base_with_env(
            &work,
            None,
            None,
            &[("GITHUB_BASE_REF", Some("release-99".to_owned()))],
            &cancel,
        )
        .unwrap_err();
        assert!(!missing.is_usage());
        let missing = missing.to_string();
        assert!(missing.contains("GITHUB_BASE_REF"), "{missing}");
        assert!(missing.contains("fetch"), "{missing}");

        // 4. CI env var must NOT silently resolve an unrelated tag (including a tag named
        // `refs/heads/ghost` -> `refs/tags/refs/heads/ghost`) when no matching branch exists,
        // while explicit `--diff-base <tag>` remains allowed.
        run(&work, &["update-ref", "refs/tags/v0.4.0", &base_oid]).unwrap();
        run(
            &work,
            &["update-ref", "refs/tags/refs/heads/ghost", &base_oid],
        )
        .unwrap();
        let tag_via_env = resolve_diff_base_with_env(
            &work,
            None,
            None,
            &[("GITHUB_BASE_REF", Some("v0.4.0".to_owned()))],
            &cancel,
        )
        .unwrap_err()
        .to_string();
        assert!(tag_via_env.contains("GITHUB_BASE_REF"), "{tag_via_env}");

        let ghost_tag_via_env = resolve_diff_base_with_env(
            &work,
            None,
            None,
            &[("GITHUB_BASE_REF", Some("ghost".to_owned()))],
            &cancel,
        )
        .unwrap_err()
        .to_string();
        assert!(
            ghost_tag_via_env.contains("GITHUB_BASE_REF"),
            "{ghost_tag_via_env}"
        );

        let tag_explicit =
            resolve_diff_base_with_env(&work, None, Some("v0.4.0"), &[], &cancel).unwrap();
        assert_eq!(tag_explicit.base_ref, "v0.4.0");
        assert_eq!(tag_explicit.range, format!("{base_oid}..HEAD"));

        // 5. Explicit ref works and rejects option-like or range values as Usage errors.
        let explicit =
            resolve_diff_base_with_env(&work, None, Some("trunk"), &[], &cancel).unwrap();
        assert_eq!(explicit.base_ref, "trunk");
        assert_eq!(explicit.range, format!("{base_oid}..HEAD"));

        assert!(
            resolve_diff_base_with_env(&work, None, Some("--evil"), &[], &cancel)
                .unwrap_err()
                .is_usage()
        );
        assert!(
            resolve_diff_base_with_env(&work, None, Some("trunk..HEAD"), &[], &cancel)
                .unwrap_err()
                .is_usage()
        );

        let _ = fs::remove_dir_all(&work);
    }
}
