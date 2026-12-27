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
    cmd: Command,
    stdin_bytes: Option<&[u8]>,
    stop: &AtomicBool,
    cancel: &CancelToken,
) -> Result<Output, String> {
    run_tree_cancellable_with_limit(cmd, stdin_bytes, stop, cancel, usize::MAX)
}

fn spawn_limited<'scope, 'env, F, T>(
    scope: &'scope thread::Scope<'scope, 'env>,
    spawns_left: &mut usize,
    f: F,
) -> std::io::Result<thread::ScopedJoinHandle<'scope, T>>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    if *spawns_left == 0 {
        return Err(std::io::Error::other("simulated thread spawn failure"));
    }
    *spawns_left -= 1;
    thread::Builder::new().spawn_scoped(scope, f)
}

fn collect_pipe_output(
    stream: &str,
    joined: thread::Result<std::io::Result<Vec<u8>>>,
) -> Result<Vec<u8>, String> {
    joined
        .map_err(|_| format!("Git {stream} reader thread panicked"))?
        .map_err(|error| format!("failed to read Git {stream}: {error}"))
}

fn run_tree_cancellable_with_limit(
    mut cmd: Command,
    stdin_bytes: Option<&[u8]>,
    stop: &AtomicBool,
    cancel: &CancelToken,
    mut spawns_left: usize,
) -> Result<Output, String> {
    if stop.load(Ordering::Acquire) || cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let tree =
        ProcessTree::spawn(&mut cmd).map_err(|error| format!("cannot start Git: {error}"))?;

    thread::scope(|scope| {
        // Keep `tree` owned inside the scope so any early return or panic kills and reaps Git
        // (closing all child pipe ends) BEFORE `thread::scope` joins already-spawned pipe workers.
        let mut tree = tree;
        let stdin = tree.take_stdin();
        let stdout = tree.take_stdout();
        let stderr = tree.take_stderr();

        let writer_handle = match (stdin, stdin_bytes) {
            (Some(mut pipe), Some(bytes)) => Some(
                spawn_limited(scope, &mut spawns_left, move || {
                    let _ = pipe.write_all(bytes);
                })
                .map_err(|error| format!("cannot write Git stdin: {error}"))?,
            ),
            _ => None,
        };
        let out_handle = spawn_limited(scope, &mut spawns_left, move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stdout {
                reader.read_to_end(&mut buf)?;
            }
            Ok::<Vec<u8>, std::io::Error>(buf)
        })
        .map_err(|error| format!("cannot read Git stdout: {error}"))?;
        let err_handle = spawn_limited(scope, &mut spawns_left, move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stderr {
                reader.read_to_end(&mut buf)?;
            }
            Ok::<Vec<u8>, std::io::Error>(buf)
        })
        .map_err(|error| format!("cannot read Git stderr: {error}"))?;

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
        let stdout = out_handle.join();
        let stderr = err_handle.join();
        if let Some(writer) = writer_handle {
            let _ = writer.join();
        }
        let status = status?;
        let stdout = collect_pipe_output("stdout", stdout)?;
        let stderr = collect_pipe_output("stderr", stderr)?;
        Ok(Output {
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

    #[cfg(unix)]
    #[test]
    fn pipe_thread_spawn_failure_kills_hung_child_instead_of_deadlocking() {
        let stop = AtomicBool::new(false);
        let cancel = CancelToken::new();
        let big_stdin = vec![b'x'; 512 * 1024];

        for (label, stdin_bytes, max_spawns) in [
            ("stdout_started_stderr_failed", None, 1usize),
            (
                "stdin_and_stdout_started_stderr_failed",
                Some(big_stdin.as_slice()),
                2usize,
            ),
        ] {
            let pid_file = std::env::temp_dir().join(format!(
                "staged-cli-git-spawn-fail-{label}-{}.pid",
                std::process::id()
            ));
            let _ = fs::remove_file(&pid_file);
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                &format!("echo $$ > '{}'; exec sleep 30", pid_file.display()),
            ])
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

            let started = Instant::now();
            let err = run_tree_cancellable_with_limit(cmd, stdin_bytes, &stop, &cancel, max_spawns)
                .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "{label}: spawn failure hung instead of killing child"
            );
            assert!(
                err.contains("simulated thread spawn failure"),
                "{label}: unexpected error {err}"
            );
            if let Ok(pid_text) = fs::read_to_string(&pid_file)
                && let Ok(pid) = pid_text.trim().parse::<u32>()
            {
                let alive = Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                assert!(
                    !alive,
                    "{label}: hung child {pid} must be killed and reaped"
                );
            }
            let _ = fs::remove_file(&pid_file);
        }
    }

    #[test]
    fn collect_pipe_output_propagates_read_errors_and_panics() {
        let read_err =
            collect_pipe_output("stdout", Ok(Err(std::io::Error::other("pipe read failed"))))
                .unwrap_err();
        assert!(read_err.contains("failed to read Git stdout"), "{read_err}");
        assert!(read_err.contains("pipe read failed"), "{read_err}");

        let panic_err = collect_pipe_output("stderr", Err(Box::new("boom"))).unwrap_err();
        assert!(
            panic_err.contains("Git stderr reader thread panicked"),
            "{panic_err}"
        );

        let ok = collect_pipe_output("stdout", Ok(Ok(b"hello".to_vec()))).unwrap();
        assert_eq!(ok, b"hello");
    }
}
