use std::sync::Mutex;
use std::time::Instant;

use staged_core::{Event, EventSink, RollbackReason};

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
                    eprintln!(
                        "{pfx}staged: found {staged_count} staged file(s) ({partial_count} partially staged)"
                    );
                }
            }
            Event::NoStagedFiles => {
                eprintln!("{pfx}staged: no staged files found.");
            }
            Event::NoMatchingTasks => {
                eprintln!("{pfx}staged: no staged files match any configured task.");
            }
            Event::BackupCreated { backup_ref } => {
                if self.verbose || self.debug {
                    eprintln!("{pfx}staged: backup pinned at {backup_ref}");
                }
            }
            Event::UnstagedHidden { file_count } => {
                if self.debug || (self.verbose && file_count > 0) {
                    eprintln!("{pfx}staged: hid unstaged changes for {file_count} file(s)");
                }
            }
            Event::TaskQueued {
                task_index,
                label,
                file_count,
            } => {
                if self.debug {
                    eprintln!(
                        "{pfx}staged: queued task #{task_index} `{label}` ({file_count} file(s))"
                    );
                }
            }
            Event::TaskStarted {
                label, file_count, ..
            } => {
                eprintln!("{pfx}▶ {label} ({file_count} file(s))");
            }
            Event::CommandStarted {
                command,
                chunk_index,
                chunk_total,
                ..
            } => {
                if self.verbose || self.debug {
                    if chunk_total > 1 {
                        eprintln!(
                            "{pfx}  $ {command} [chunk {}/{chunk_total}]",
                            chunk_index + 1
                        );
                    } else {
                        eprintln!("{pfx}  $ {command}");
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
                        eprintln!("{pfx}  ✖ `{command}` failed (exit {exit_code:?}, {ms}ms)");
                    } else {
                        eprintln!("{pfx}  ✓ `{command}` ({ms}ms)");
                    }
                    if !stdout.is_empty() {
                        eprintln!("{}", String::from_utf8_lossy(stdout).trim_end());
                    }
                    if !stderr.is_empty() {
                        eprintln!("{}", String::from_utf8_lossy(stderr).trim_end());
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
                    eprintln!("{pfx}✓ {label} ({ms}ms)");
                } else {
                    eprintln!("{pfx}✖ {label} failed ({ms}ms)");
                }
            }
            Event::ApplyingChanges { targeted_count } => {
                if self.verbose || self.debug {
                    eprintln!(
                        "{pfx}staged: applying modifications across {targeted_count} file(s)"
                    );
                }
            }
            Event::MergeConflict { recovery } => {
                eprintln!(
                    "{pfx}✖ Merge conflict restoring unstaged changes for: {}",
                    recovery.conflicted_files.join(", ")
                );
                if let Some(ref patch) = recovery.patch_path {
                    eprintln!("  Saved unstaged recovery patch at: {}", patch.display());
                }
                if let Some(ref backup_ref) = recovery.backup_ref {
                    eprintln!("  Backup ref preserved at: {backup_ref}");
                    if recovery.stash_compatible {
                        eprintln!(
                            "  To restore it on a clean checkout: git stash apply --index {backup_ref}"
                        );
                    }
                    eprintln!("  To delete it afterwards: git update-ref -d {backup_ref}");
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
                eprintln!("{pfx}↩ Rolling back working tree and index ({why})...");
            }
            Event::RollbackFinished { preserved_recovery } => {
                if preserved_recovery {
                    eprintln!(
                        "{pfx}↩ Restored original repository state (recovery patch preserved)."
                    );
                } else {
                    eprintln!("{pfx}↩ Restored original repository state.");
                }
            }
            Event::Completed { status, duration } => {
                if self.verbose || self.debug {
                    eprintln!(
                        "{pfx}staged: completed with {status:?} in {}ms",
                        duration.as_millis()
                    );
                }
            }
        }
    }
}
