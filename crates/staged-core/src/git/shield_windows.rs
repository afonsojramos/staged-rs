//! Lets Git put the files in order at the end of a run on Windows despite Ctrl+C.
//!
//! Spawns post-task Git commands in a new console process group (`CREATE_NEW_PROCESS_GROUP`)
//! attached to a Job Object (`ProcessTree::spawn_shielded`). Console Ctrl+C does not reach the
//! child, while a hang after cancellation is terminated by closing the Job Object after `PATIENCE`
//! and surfaced as an explicit `TimedOut` error so an interrupted command is never mistaken for
//! success.

use std::io::{self, Read, Write as _};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::CancelToken;
use crate::exec::ProcessTree;

const PATIENCE: Duration = Duration::from_secs(30);
const LITTLE_PATIENCE: Duration = Duration::from_secs(1);
const SIGNALS: u32 = 3;
const LATER: u32 = 5;

#[derive(Debug)]
pub(crate) struct Shield {
    cancel: CancelToken,
    earlier: u32,
    signalled: OnceLock<Instant>,
    patience: Duration,
    gave_up: AtomicBool,
}

impl Shield {
    pub fn raise(cancel: &CancelToken) -> Arc<Self> {
        Self::with_patience(cancel, PATIENCE)
    }

    fn with_patience(cancel: &CancelToken, patience: Duration) -> Arc<Self> {
        Arc::new(Self {
            cancel: cancel.clone(),
            earlier: cancel.signals(),
            signalled: OnceLock::new(),
            patience,
            gave_up: AtomicBool::new(false),
        })
    }

    pub fn output(&self, mut command: Command, stdin: Option<&[u8]>) -> io::Result<Output> {
        let mut tree = ProcessTree::spawn_shielded(&mut command)?;
        let input = tree.take_stdin().zip(stdin);
        let stdout = tree.take_stdout();
        let stderr = tree.take_stderr();
        let started = Instant::now();

        // Keep `tree` owned inside `thread::scope` so that if spawning a reader/writer thread
        // fails or `try_wait` returns early, `tree` drops and terminates the Job Object before
        // `thread::scope` joins any pipe threads.
        let (timed_out, status, stdout, stderr, writer_res) =
            thread::scope(|scope| -> io::Result<_> {
                let mut tree = tree;
                let writer = match input {
                    Some((mut pipe, bytes)) => {
                        Some(thread::Builder::new().spawn_scoped(scope, move || {
                            let _ = pipe.write_all(bytes);
                        })?)
                    }
                    None => None,
                };
                let out_handle = match stdout {
                    Some(pipe) => {
                        Some(thread::Builder::new().spawn_scoped(scope, move || read(pipe))?)
                    }
                    None => None,
                };
                let err_handle = match stderr {
                    Some(pipe) => {
                        Some(thread::Builder::new().spawn_scoped(scope, move || read(pipe))?)
                    }
                    None => None,
                };

                let mut timed_out = false;
                let status = loop {
                    if let Some(status) = tree.try_wait()? {
                        break Ok(status);
                    }
                    if self.timed_out(started) {
                        self.gave_up.store(true, Ordering::Relaxed);
                        timed_out = true;
                        break tree.kill();
                    }
                    let interval = (started.elapsed() / 10)
                        .clamp(Duration::from_micros(100), Duration::from_millis(10));
                    thread::sleep(interval);
                };

                let stdout = match out_handle {
                    Some(handle) => handle
                        .join()
                        .map_err(|_| io::Error::other("shield stdout reader thread panicked"))?,
                    None => Ok(Vec::new()),
                };
                let stderr = match err_handle {
                    Some(handle) => handle
                        .join()
                        .map_err(|_| io::Error::other("shield stderr reader thread panicked"))?,
                    None => Ok(Vec::new()),
                };
                let writer_res = match writer {
                    Some(handle) => handle
                        .join()
                        .map_err(|_| io::Error::other("shield stdin writer thread panicked")),
                    None => Ok(()),
                };
                Ok((timed_out, status, stdout, stderr, writer_res))
            })?;

        if timed_out {
            // Closing a Windows Job Object does not guarantee a non-zero exit code across all
            // runtimes. Always return an explicit error so callers never treat a killed Git
            // command as successful.
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "git command timed out after cancellation",
            ));
        }

        writer_res?;
        Ok(Output {
            status: status?,
            stdout: stdout?,
            stderr: stderr?,
        })
    }

    fn timed_out(&self, since: Instant) -> bool {
        let signals = self.cancel.signals();
        if signals == 0 {
            return false;
        }
        let signalled = *self.signalled.get_or_init(Instant::now);
        let mut patience = self.patience;
        if signals.saturating_sub(self.earlier) >= SIGNALS {
            patience = patience.min(LITTLE_PATIENCE);
        }
        if self.gave_up.load(Ordering::Relaxed) {
            patience /= LATER;
        }
        signalled.max(since).elapsed() > patience
    }
}

fn read(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use super::*;

    #[test]
    fn hanging_command_after_cancellation_returns_timed_out() {
        let cancel = CancelToken::new();
        let shield = Shield::with_patience(&cancel, Duration::from_millis(200));
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let start = Instant::now();
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                cancel.cancel();
            });
            shield.output(cmd, None)
        });
        let err = result.expect_err("timed-out command must return an error, never success");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
