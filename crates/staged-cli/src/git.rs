//! The Git commands that find configs. `staged-core` runs all others.

use std::collections::HashSet;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use staged_core::{CancelToken, ProcessTree};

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
    let mut tree =
        ProcessTree::spawn(&mut cmd).map_err(|error| format!("cannot start Git: {error}"))?;
    let stdin = tree.take_stdin();
    let stdout = tree.take_stdout();
    let stderr = tree.take_stderr();

    thread::scope(|scope| {
        if let (Some(mut pipe), Some(bytes)) = (stdin, stdin_bytes) {
            scope.spawn(move || {
                let _ = pipe.write_all(bytes);
            });
        }
        let out_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stdout {
                let _ = reader.read_to_end(&mut buf);
            }
            buf
        });
        let err_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stderr {
                let _ = reader.read_to_end(&mut buf);
            }
            buf
        });

        let started = Instant::now();
        let status = loop {
            match tree.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(error) => {
                    let _ = tree.kill();
                    break Err(format!("cannot start Git: {error}"));
                }
            }
            if stop.load(Ordering::Acquire) || cancel.is_cancelled() {
                let _ = tree.kill();
                break Err("cancelled".to_owned());
            }
            thread::sleep(
                (started.elapsed() / 10)
                    .clamp(Duration::from_micros(200), Duration::from_millis(10)),
            );
        };
        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();
        status.map(|status| Output {
            status,
            stdout,
            stderr,
        })
    })
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(args);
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
}
