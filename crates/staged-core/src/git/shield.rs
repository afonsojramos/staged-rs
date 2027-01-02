//! Lets Git put the files in order at the end of a run, also when the user presses Ctrl+C.
//!
//! A terminal sends the signal to all processes of its foreground group, so also to the Git commands
//! of a run. Half of their work is worse than none. Before the tasks, that only ends the run, and the
//! rollback cleans up. At the end, nothing comes after them, so they run in groups of their own.
//!
//! That takes two things away from a command, and this module gives them back:
//!
//! - Only this process can end a command that hangs, for example in a filter that waits for a server.
//!   After a signal, each command has a time limit.
//! - Only the foreground group can read from the terminal, for example in a filter that asks for a
//!   passphrase. The system stops all others that try.

use std::io::{self, Read, Write as _};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Child, Command, ExitStatus, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::CancelToken;
use crate::platform::unix::{
    SIGCONT, SIGHUP, SIGINT, SIGKILL, SIGTERM, has_stopped, own_group, signal_group,
};

/// How long a command can still take after a signal. Only a command that hangs needs that long. It
/// cannot depend on more signals: the first Ctrl+C ends `git commit`, and then the shell gets the
/// others.
const PATIENCE: Duration = Duration::from_secs(30);
/// The same after a few signals, when the user does not want to wait any more.
const LITTLE_PATIENCE: Duration = Duration::from_secs(1);
/// How many signals that takes. A tool such as npm can pass on the signal of the terminal, so one key
/// press can count twice.
const SIGNALS: u32 = 3;
/// What is left of the time for each command after the first one that had to be ended.
const LATER: u32 = 5;
/// How long a command can take to clean up.
const GRACE: Duration = Duration::from_secs(1);
/// How long the signal that ended a command can take to reach this process.
const DELAY: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(crate) struct Shield {
    cancel: CancelToken,
    /// Signals that came before, which have ended the tasks.
    earlier: u32,
    /// When this shield noticed the first signal.
    signalled: OnceLock<Instant>,
    patience: Duration,
    running: Mutex<Vec<Running>>,
    gave_up: AtomicBool,
    /// A command needed the terminal. The next ones probably do too, so they all get it, and Ctrl+C
    /// reaches them.
    shares_terminal: AtomicBool,
    /// Lazily starts the watcher thread on the first shielded command execution so fast exits and
    /// no-op cleanups never spawn an OS thread. Uses [`Once`] so concurrent first callers wait
    /// until either the watcher is running or the terminal fallback is published.
    watcher_started: Once,
    /// Signals the watcher thread to exit immediately when the last `Arc<Shield>` drops.
    shutdown: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for Shield {
    fn drop(&mut self) {
        let (stopped, wake) = &*self.shutdown;
        *stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        wake.notify_all();
    }
}

#[derive(Debug)]
struct Running {
    group: u32,
    since: Instant,
    ended: Option<(Instant, Reason)>,
}

/// Why this process ended a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Hangs,
    NeedsTerminal,
}

impl Shield {
    pub(crate) fn raise(cancel: &CancelToken) -> Arc<Self> {
        Self::with_patience(cancel, PATIENCE)
    }

    fn with_patience(cancel: &CancelToken, patience: Duration) -> Arc<Self> {
        let shutdown = Arc::new((Mutex::new(false), Condvar::new()));
        Arc::new(Self {
            cancel: cancel.clone(),
            earlier: cancel.signals(),
            signalled: OnceLock::new(),
            patience,
            running: Mutex::default(),
            gave_up: AtomicBool::new(false),
            shares_terminal: AtomicBool::new(false),
            watcher_started: Once::new(),
            shutdown,
        })
    }

    fn ensure_watcher_with(
        self: &Arc<Self>,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
    ) {
        self.watcher_started.call_once(|| {
            let weak = Arc::downgrade(self);
            let shutdown = Arc::clone(&self.shutdown);
            let watch = Box::new(move || {
                let (stopped, wake) = &*shutdown;
                let mut guard = stopped.lock().unwrap_or_else(PoisonError::into_inner);
                while !*guard {
                    let Some(shield) = weak.upgrade() else {
                        break;
                    };
                    drop(guard);
                    shield.look();
                    drop(shield);
                    guard = stopped.lock().unwrap_or_else(PoisonError::into_inner);
                    if *guard {
                        break;
                    }
                    guard = wake
                        .wait_timeout(guard, Duration::from_millis(100))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            });
            if spawn(watch).is_err() {
                // Nothing would end a command that hangs, except the terminal.
                self.shares_terminal.store(true, Ordering::Release);
            }
        });
    }

    fn ensure_watcher(self: &Arc<Self>) {
        self.ensure_watcher_with(|watch| thread::Builder::new().spawn(watch).map(|_| ()));
    }

    /// Like [`Command::output`], with something to write to stdin. The caller sets up the pipes.
    pub(crate) fn output(
        self: &Arc<Self>,
        mut command: Command,
        stdin: Option<&[u8]>,
    ) -> io::Result<Output> {
        self.ensure_watcher();
        loop {
            let is_shielded = !self.shares_terminal.load(Ordering::Acquire);
            command.process_group(if is_shielded { 0 } else { own_group() });
            let signals = self.cancel.signals();
            let (output, ended) = self.output_once(&mut command, stdin, is_shielded)?;
            let is_done = match ended {
                _ if output.status.success() || !is_shielded => true,
                Some(Reason::Hangs) => true,
                Some(Reason::NeedsTerminal) => {
                    self.shares_terminal.store(true, Ordering::Relaxed);
                    false
                }
                // A new process is in the group of this one for a moment, and then the signal of the
                // terminal ends it before it becomes Git. It has done nothing yet, so start it again.
                // A signal to Git alone can come when Git has done its work, and doing it twice could
                // stage a later version of a file.
                None => {
                    !matches!(output.status.signal(), Some(SIGHUP | SIGINT | SIGTERM))
                        || !self.got_signal_since(signals)
                }
            };
            if is_done {
                return Ok(output);
            }
        }
    }

    /// Also returns why [`Self::look`] ended the command.
    fn output_once(
        &self,
        command: &mut Command,
        stdin: Option<&[u8]>,
        is_shielded: bool,
    ) -> io::Result<(Output, Option<Reason>)> {
        self.output_once_with_limit(command, stdin, is_shielded, usize::MAX)
    }

    fn output_once_with_limit(
        &self,
        command: &mut Command,
        stdin: Option<&[u8]>,
        is_shielded: bool,
        mut spawns_left: usize,
    ) -> io::Result<(Output, Option<Reason>)> {
        use std::sync::mpsc;

        // Pre-spawn pipe workers BEFORE starting Git so a thread-spawn failure never leaves a
        // running child (or a grandchild holding stdin in terminal-fallback shared-group mode)
        // blocking `thread::scope`'s implicit join.
        let (stdout, stderr, writer_res, active) = thread::scope(|scope| -> io::Result<_> {
            let (in_tx, writer) = match stdin {
                Some(bytes) => {
                    let (tx, rx) = mpsc::sync_channel::<Option<std::process::ChildStdin>>(1);
                    let handle = spawn_limited(scope, &mut spawns_left, move || {
                        if let Ok(Some(mut pipe)) = rx.recv() {
                            let _ = pipe.write_all(bytes);
                        }
                    })?;
                    (Some(tx), Some(handle))
                }
                None => (None, None),
            };
            let (out_tx, out_rx) = mpsc::sync_channel::<Option<std::process::ChildStdout>>(1);
            let out_handle = spawn_limited(scope, &mut spawns_left, move || match out_rx.recv() {
                Ok(Some(pipe)) => read(pipe),
                Ok(None) | Err(_) => Ok(Vec::new()),
            })?;

            let child = command.spawn()?;
            // Keep `active` owned inside the scope so any panic or early return kills and reaps
            // a shielded child (and clears `self.running`) before `thread::scope` joins workers.
            let mut active = ActiveChild::new(self, child, is_shielded);
            let child = active.child.as_mut().expect("child still active");
            let child_stdin = child.stdin.take();
            let child_stdout = child.stdout.take();
            let child_stderr = child.stderr.take();

            if let Some(tx) = in_tx {
                let _ = tx.send(child_stdin);
            }
            let _ = out_tx.send(child_stdout);

            let stderr = child_stderr.map_or_else(|| Ok(Vec::new()), read);
            let stdout = out_handle
                .join()
                .map_err(|_| io::Error::other("shield stdout reader thread panicked"))?;
            let writer_res = match writer {
                Some(handle) => handle
                    .join()
                    .map_err(|_| io::Error::other("shield stdin writer thread panicked")),
                None => Ok(()),
            };
            Ok((stdout, stderr, writer_res, active))
        })?;
        let (status, ended) = active.finish()?;
        writer_res?;
        let output = Output {
            status,
            stdout: stdout?,
            stderr: stderr?,
        };
        Ok((output, ended))
    }

    fn running(&self) -> MutexGuard<'_, Vec<Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn got_signal_since(&self, signals: u32) -> bool {
        let start = Instant::now();
        while self.cancel.signals() == signals {
            if start.elapsed() > DELAY {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// End the commands that hang or that need the terminal.
    fn look(&self) {
        let signals = self.cancel.signals();
        let signalled = (signals > 0).then(|| *self.signalled.get_or_init(Instant::now));
        let mut patience = self.patience;
        if signals.saturating_sub(self.earlier) >= SIGNALS {
            patience = patience.min(LITTLE_PATIENCE);
        }
        if self.gave_up.load(Ordering::Relaxed) {
            patience /= LATER;
        }
        for running in self.running().iter_mut() {
            let Running { group, since, .. } = *running;
            if let Some((ended, _)) = running.ended {
                if ended.elapsed() > GRACE {
                    signal_group(group, SIGKILL);
                }
                continue;
            }
            let reason = if has_stopped(group) {
                Reason::NeedsTerminal
            } else if signalled.is_some_and(|at| at.max(since).elapsed() > patience) {
                self.gave_up.store(true, Ordering::Relaxed);
                Reason::Hangs
            } else {
                continue;
            };
            running.ended = Some((Instant::now(), reason));
            signal_group(group, SIGTERM);
            // A process that is stopped only gets the other signal when it continues.
            signal_group(group, SIGCONT);
        }
    }
}

struct ActiveChild<'a> {
    shield: &'a Shield,
    child: Option<Child>,
    group: u32,
    is_shielded: bool,
}

impl<'a> ActiveChild<'a> {
    fn new(shield: &'a Shield, child: Child, is_shielded: bool) -> Self {
        let group = child.id();
        if is_shielded {
            shield.running().push(Running {
                group,
                since: Instant::now(),
                ended: None,
            });
        }
        Self {
            shield,
            child: Some(child),
            group,
            is_shielded,
        }
    }

    fn take_running_reason(&self) -> Option<Reason> {
        let mut running = self.shield.running();
        let at = running
            .iter()
            .position(|running| running.group == self.group);
        at.and_then(|at| running.swap_remove(at).ended)
            .map(|(_, reason)| reason)
    }

    fn finish(mut self) -> io::Result<(ExitStatus, Option<Reason>)> {
        // Once somebody has waited for the child, another process can get its ID.
        let ended = self.take_running_reason();
        let mut child = self.child.take().expect("child still active");
        Ok((child.wait()?, ended))
    }
}

impl Drop for ActiveChild<'_> {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = self.take_running_reason();
            if self.is_shielded {
                signal_group(self.group, SIGKILL);
            } else {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

fn spawn_limited<'scope, 'env, F, T>(
    scope: &'scope thread::Scope<'scope, 'env>,
    spawns_left: &mut usize,
    f: F,
) -> io::Result<thread::ScopedJoinHandle<'scope, T>>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    if *spawns_left == 0 {
        return Err(io::Error::other("simulated thread spawn failure"));
    }
    *spawns_left -= 1;
    thread::Builder::new().spawn_scoped(scope, f)
}

fn read(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Stdio;

    use super::*;

    fn shell(script: &str, file: &Path) -> Command {
        let mut command = Command::new("sh");
        command
            .args(["-c", script])
            .arg(file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn new_file(name: &str) -> PathBuf {
        let name = format!("staged-shield-{name}-{}", std::process::id());
        let file = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&file);
        file
    }

    /// The test cannot end a command before it starts, so this one ends itself.
    #[test]
    fn a_command_that_a_signal_ends_is_started_again_when_the_signal_also_came_here() {
        let script = "test -e \"$0\" || { touch \"$0\"; kill -TERM $$; }; cat; echo err >&2";
        for came_here in [true, false] {
            let file = new_file(&format!("start-{came_here}"));
            let cancel = CancelToken::new();
            let shield = Shield::raise(&cancel);
            let output = thread::scope(|scope| {
                scope.spawn(|| {
                    while came_here && !file.exists() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    if came_here {
                        cancel.cancel();
                    }
                });
                shield.output(shell(script, &file), Some(b"in")).unwrap()
            });
            std::fs::remove_file(&file).unwrap();
            assert_eq!(output.status.success(), came_here);
            let expected = if came_here { ("in", "err\n") } else { ("", "") };
            let texts = [output.stdout, output.stderr].map(|text| String::from_utf8(text).unwrap());
            assert_eq!((texts[0].as_str(), texts[1].as_str()), expected);
            assert!(shield.running().is_empty());
        }
    }

    /// One signal is enough, because nobody can send more when `git commit` is gone. The command can
    /// clean up however long it has run.
    #[test]
    fn a_command_that_hangs_ends_some_time_after_a_signal() {
        let file = new_file("hangs");
        let script = "trap 'sleep 0.3; echo cleaned; exit 1' TERM; touch \"$0\"; sleep 60 & wait";
        let cancel = CancelToken::new();
        let shield = Shield::with_patience(&cancel, Duration::from_millis(500));
        let start = Instant::now();
        let output = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(2500));
                assert_eq!(shield.running().len(), 1, "it ended without a signal");
                cancel.cancel();
            });
            shield.output(shell(script, &file), None).unwrap()
        });
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stdout, b"cleaned\n");
        assert!(start.elapsed() < Duration::from_secs(20));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn concurrent_first_callers_wait_for_watcher_fallback_before_running() {
        use std::sync::mpsc;

        let cancel = CancelToken::new();
        let shield = Shield::raise(&cancel);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let t2_starting = Arc::new(AtomicBool::new(false));
        let t2_done = Arc::new(AtomicBool::new(false));

        let (first_shares, second_shares) = thread::scope(|scope| {
            let s1 = Arc::clone(&shield);
            let t1 = scope.spawn(move || {
                s1.ensure_watcher_with(|_| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Err(io::Error::other("simulated thread spawn failure"))
                });
                s1.shares_terminal.load(Ordering::Acquire)
            });

            // Wait until t1 is inside `Once::call_once`, before fallback is published.
            entered_rx.recv().unwrap();

            let s2 = Arc::clone(&shield);
            let t2_starting_clone = Arc::clone(&t2_starting);
            let t2_done_clone = Arc::clone(&t2_done);
            let t2 = scope.spawn(move || {
                t2_starting_clone.store(true, Ordering::Release);
                s2.ensure_watcher_with(|_| {
                    panic!("second caller must wait on Once rather than running its own spawn")
                });
                let shares = s2.shares_terminal.load(Ordering::Acquire);
                t2_done_clone.store(true, Ordering::Release);
                shares
            });

            while !t2_starting.load(Ordering::Acquire) {
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(20));
            assert!(
                !t2_done.load(Ordering::Acquire),
                "second caller must stay blocked until first caller publishes fallback"
            );

            // Release t1 so it returns Err and publishes `shares_terminal = true`.
            release_tx.send(()).unwrap();
            (t1.join().unwrap(), t2.join().unwrap())
        });

        assert!(first_shares, "first caller must observe terminal fallback");
        assert!(
            second_shares,
            "second concurrent caller must observe terminal fallback after Once completes"
        );
    }

    #[test]
    fn pipe_thread_spawn_failure_avoids_starting_child_even_in_terminal_fallback() {
        let cancel = CancelToken::new();
        let shield = Shield::raise(&cancel);
        let big_stdin = vec![b'x'; 512 * 1024];

        for is_shielded in [true, false] {
            let marker = new_file(&format!("spawn-fail-marker-{is_shielded}"));
            let _ = std::fs::remove_file(&marker);
            // If the command were spawned before the second worker failed, its background helper
            // would inherit stdin and block the writer thread in shared-group fallback mode.
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                &format!(
                    "touch '{}'; (sleep 30) <&0 & exec sleep 30",
                    marker.display()
                ),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
            if is_shielded {
                cmd.process_group(0);
            }

            let started = Instant::now();
            // Allow stdin writer (1), fail stdout reader (2).
            let err = shield
                .output_once_with_limit(&mut cmd, Some(&big_stdin), is_shielded, 1)
                .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "is_shielded={is_shielded}: pipe spawn failure hung"
            );
            assert!(
                err.to_string().contains("simulated thread spawn failure"),
                "{err}"
            );
            assert!(
                !marker.exists(),
                "is_shielded={is_shielded}: child must not be spawned when pipe worker setup fails"
            );
            assert!(
                shield.running().is_empty(),
                "is_shielded={is_shielded}: failed setup must not leak shield.running()"
            );
            let _ = std::fs::remove_file(&marker);

            // Deterministic ordering proof: a nonexistent binary would return `NotFound` if
            // `command.spawn()` ran before pipe workers were created.
            let mut missing = Command::new("/nonexistent-staged-shield-binary");
            missing
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let missing_err = shield
                .output_once_with_limit(&mut missing, Some(&big_stdin), is_shielded, 1)
                .unwrap_err();
            assert!(
                missing_err
                    .to_string()
                    .contains("simulated thread spawn failure"),
                "is_shielded={is_shielded}: expected worker spawn failure before command.spawn(), got {missing_err}"
            );
            assert!(shield.running().is_empty());
        }
    }

    #[test]
    fn active_child_drop_kills_reaps_and_unregisters_unconditionally() {
        let cancel = CancelToken::new();
        let shield = Shield::raise(&cancel);
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let active = ActiveChild::new(&shield, child, true);
        assert_eq!(shield.running().len(), 1);
        assert!(crate::platform::unix::process_exists(pid));

        drop(active);

        assert!(
            shield.running().is_empty(),
            "ActiveChild::drop must remove child from shield.running()"
        );
        assert!(
            !crate::platform::unix::process_exists(pid),
            "ActiveChild::drop must kill and reap child pid {pid}"
        );
    }
}
