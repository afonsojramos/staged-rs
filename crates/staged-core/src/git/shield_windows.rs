//! Lets Git put the files in order at the end of a run on Windows despite Ctrl+C.
//!
//! Spawns post-task Git commands in a new console process group (`CREATE_NEW_PROCESS_GROUP`)
//! attached to a Job Object (`ProcessTree::spawn_shielded`). Console Ctrl+C does not reach the
//! child, while a hang after cancellation is terminated by closing the Job Object after `PATIENCE`.

use std::io::{self, Read, Write as _};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use super::join_scoped;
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
        Arc::new(Self {
            cancel: cancel.clone(),
            earlier: cancel.signals(),
            signalled: OnceLock::new(),
            patience: PATIENCE,
            gave_up: AtomicBool::new(false),
        })
    }

    pub fn output(&self, mut command: Command, stdin: Option<&[u8]>) -> io::Result<Output> {
        let mut tree = ProcessTree::spawn_shielded(&mut command)?;
        let input = tree.child().stdin.take().zip(stdin);
        let stdout = tree.child().stdout.take();
        let stderr = tree.child().stderr.take();
        let started = Instant::now();

        let (status, stdout, stderr) = thread::scope(|scope| {
            if let Some((mut pipe, bytes)) = input {
                scope.spawn(move || {
                    let _ = pipe.write_all(bytes);
                });
            }
            let out_handle = stdout.map(|pipe| scope.spawn(|| read(pipe)));
            let err_handle = stderr.map(|pipe| scope.spawn(|| read(pipe)));

            let status = loop {
                if let Some(status) = tree.try_wait()? {
                    break Ok(status);
                }
                if self.timed_out(started) {
                    self.gave_up.store(true, Ordering::Relaxed);
                    break tree.kill();
                }
                let interval = (started.elapsed() / 10)
                    .clamp(Duration::from_micros(100), Duration::from_millis(10));
                thread::sleep(interval);
            };

            let stdout = out_handle.map_or_else(|| Ok(Vec::new()), join_scoped);
            let stderr = err_handle.map_or_else(|| Ok(Vec::new()), join_scoped);
            Ok::<_, io::Error>((status?, stdout?, stderr?))
        })?;

        Ok(Output {
            status,
            stdout,
            stderr,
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
