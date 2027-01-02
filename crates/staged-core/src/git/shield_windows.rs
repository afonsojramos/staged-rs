//! Lets Git put the files in order at the end of a run on Windows despite Ctrl+C.
//!
//! Spawns post-task Git commands in a new console process group (`CREATE_NEW_PROCESS_GROUP`)
//! attached to a Job Object (`ProcessTree::spawn_shielded`). Console Ctrl+C does not reach the
//! child, while a hang after cancellation is terminated by closing the Job Object after `PATIENCE`
//! and surfaced as an explicit `TimedOut` error so an interrupted command is never mistaken for
//! success.

use std::io;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::CancelToken;
use crate::exec::{ProcessOutput, ProcessTree};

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
    pub(crate) fn raise(cancel: &CancelToken) -> Arc<Self> {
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

    pub(crate) fn output(&self, mut command: Command, stdin: Option<&[u8]>) -> io::Result<Output> {
        let tree = ProcessTree::spawn_shielded(&mut command)?;
        let started = Instant::now();
        match tree.collect_output(stdin, None, |_| {
            if self.timed_out(started) {
                self.gave_up.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        })? {
            ProcessOutput::Exited(output) => Ok(output),
            ProcessOutput::Stopped { .. } => {
                // Closing a Windows Job Object does not guarantee a non-zero exit code across all
                // runtimes. Always return an explicit error so callers never treat a killed Git
                // command as successful.
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "git command timed out after cancellation",
                ))
            }
        }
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

#[cfg(test)]
mod tests {
    use std::process::Stdio;
    use std::thread;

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
