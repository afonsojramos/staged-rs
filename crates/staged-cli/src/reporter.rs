use std::sync::Mutex;
use std::time::Instant;

use staged_core::{Event, EventSink, RollbackReason};

/// Like `eprintln!`, but ignores write errors. After a terminal hangup every write to stderr fails
/// with `EIO`, and `eprintln!` would panic in the middle of a rollback.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

pub struct TerminalReporter {
    verbose: bool,
    quiet: bool,
    debug: bool,
    started_at: Instant,
    lock: Mutex<()>,
}

impl TerminalReporter {
    pub fn new(verbose: bool, quiet: bool, debug: bool) -> Self {
        Self {
            verbose,
            quiet,
            debug,
            started_at: Instant::now(),
            lock: Mutex::new(()),
        }
    }

    fn debug_prefix(&self) -> String {
        if self.debug {
            format!(
                "[+{:.1}ms] ",
                self.started_at.elapsed().as_secs_f64() * 1000.0
            )
        } else {
            String::new()
        }
    }
}

impl EventSink for TerminalReporter {
    fn on_event(&self, event: Event<'_>) {
        if self.quiet && !self.debug {
            return;
        }

        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pfx = self.debug_prefix();

        match event {
            Event::RepoInspected {
                staged_count,
                partial_count,
            } => {
                if self.verbose || self.debug {
                    say!(
                        "{pfx}staged: found {staged_count} staged file(s) ({partial_count} partially staged)"
                    );
                }
            }
            Event::NoStagedFiles => {
                say!("{pfx}staged: no staged files found.");
            }
            Event::NoMatchingTasks => {
                say!("{pfx}staged: no staged files match any configured task.");
            }
            Event::BackupCreated { backup_ref } => {
                if self.verbose || self.debug {
                    say!("{pfx}staged: backup pinned at {backup_ref}");
                }
            }
            Event::UnstagedHidden { file_count } => {
                if self.debug || (self.verbose && file_count > 0) {
                    say!("{pfx}staged: hid unstaged changes for {file_count} file(s)");
                }
            }
            Event::TaskQueued {
                task_index,
                label,
                file_count,
            } => {
                if self.debug {
                    say!("{pfx}staged: queued task #{task_index} `{label}` ({file_count} file(s))");
                }
            }
            Event::TaskStarted {
                label, file_count, ..
            } => {
                say!("{pfx}▶ {label} ({file_count} file(s))");
            }
            Event::CommandStarted {
                command,
                chunk_index,
                chunk_total,
                ..
            } => {
                if self.verbose || self.debug {
                    if chunk_total > 1 {
                        say!(
                            "{pfx}  $ {command} [chunk {}/{chunk_total}]",
                            chunk_index + 1
                        );
                    } else {
                        say!("{pfx}  $ {command}");
                    }
                }
            }
            Event::CommandFinished {
                command,
                exit_code,
                stdout,
                stderr,
                duration,
                ..
            } => {
                let failed = exit_code != Some(0);
                if failed || self.verbose || self.debug {
                    let ms = duration.as_millis();
                    if failed {
                        say!("{pfx}  ✖ `{command}` failed (exit {exit_code:?}, {ms}ms)");
                    } else {
                        say!("{pfx}  ✓ `{command}` ({ms}ms)");
                    }
                    if !stdout.is_empty() {
                        say!("{}", String::from_utf8_lossy(stdout).trim_end());
                    }
                    if !stderr.is_empty() {
                        say!("{}", String::from_utf8_lossy(stderr).trim_end());
                    }
                }
            }
            Event::TaskFinished {
                label,
                success,
                duration,
                ..
            } => {
                let ms = duration.as_millis();
                if success {
                    say!("{pfx}✓ {label} ({ms}ms)");
                } else {
                    say!("{pfx}✖ {label} failed ({ms}ms)");
                }
            }
            Event::ApplyingChanges { targeted_count } => {
                if self.verbose || self.debug {
                    say!("{pfx}staged: applying modifications across {targeted_count} file(s)");
                }
            }
            Event::MergeConflict { recovery } => {
                say!(
                    "{pfx}✖ Merge conflict restoring unstaged changes for: {}",
                    recovery.conflicted_files.join(", ")
                );
                if let Some(ref patch) = recovery.patch_path {
                    say!("  Saved unstaged recovery patch at: {}", patch.display());
                }
                if let (Some(backup_ref), Some(commit)) =
                    (&recovery.backup_ref, &recovery.backup_commit)
                {
                    let run_dir = recovery
                        .patch_path
                        .as_deref()
                        .and_then(std::path::Path::parent);
                    if recovery.restored {
                        say!(
                            "  Your changes are restored. A copy stays in {backup_ref} ({commit})."
                        );
                    } else if recovery.stash_compatible {
                        say!(
                            "  Unstaged changes to those files were not restored. To recover them,"
                        );
                        say!(
                            "  create a worktree at HEAD and run there: git stash apply --index {commit}"
                        );
                    } else {
                        say!(
                            "  Unstaged changes to those files were not restored. Recover them from the patch."
                        );
                    }
                    if let Some(dir) = run_dir {
                        say!(
                            "  To delete the copy: git update-ref -d {backup_ref} && rm -r {}",
                            dir.display()
                        );
                    } else {
                        say!("  To delete the copy: git update-ref -d {backup_ref}");
                    }
                }
            }
            Event::RollbackStarted { reason } => {
                let why = match reason {
                    RollbackReason::TaskFailed => "task failure",
                    RollbackReason::FailedOnChanges => "--fail-on-changes",
                    RollbackReason::EmptyCommit => "empty staged diff",
                    RollbackReason::MergeConflict => "merge conflict",
                    RollbackReason::Cancelled => "interrupted",
                    RollbackReason::ResolveFailed => "resolver failure",
                };
                say!("{pfx}↩ Rolling back working tree and index ({why})...");
            }
            Event::RollbackFinished { preserved_recovery } => {
                if preserved_recovery {
                    say!("{pfx}↩ Restored original repository state (recovery patch preserved).");
                } else {
                    say!("{pfx}↩ Restored original repository state.");
                }
            }
            Event::Completed { status, duration } => {
                if self.verbose || self.debug {
                    say!(
                        "{pfx}staged: completed with {status:?} in {}ms",
                        duration.as_millis()
                    );
                }
            }
        }
    }
}
