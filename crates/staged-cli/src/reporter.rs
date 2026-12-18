use std::sync::Mutex;

use staged_core::{Event, EventSink, RollbackReason};

pub struct TerminalReporter {
    verbose: bool,
    lock: Mutex<()>,
}

impl TerminalReporter {
    pub fn new(verbose: bool) -> Self {
        Self {
            verbose,
            lock: Mutex::new(()),
        }
    }
}

impl EventSink for TerminalReporter {
    fn on_event(&self, event: Event<'_>) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        match event {
            Event::RepoInspected {
                staged_count,
                partial_count,
            } => {
                if self.verbose {
                    eprintln!(
                        "staged: found {staged_count} staged file(s) ({partial_count} partially staged)"
                    );
                }
            }
            Event::NoStagedFiles => {
                eprintln!("staged: no staged files found.");
            }
            Event::NoMatchingTasks => {
                eprintln!("staged: no staged files match any configured task.");
            }
            Event::BackupCreated { backup_ref } => {
                if self.verbose {
                    eprintln!("staged: backup pinned at {backup_ref}");
                }
            }
            Event::UnstagedHidden { file_count } => {
                if self.verbose && file_count > 0 {
                    eprintln!("staged: hid unstaged changes for {file_count} file(s)");
                }
            }
            Event::TaskQueued { .. } => {}
            Event::TaskStarted {
                label, file_count, ..
            } => {
                eprintln!("▶ {label} ({file_count} file(s))");
            }
            Event::CommandStarted {
                command,
                chunk_index,
                chunk_total,
                ..
            } => {
                if self.verbose {
                    if chunk_total > 1 {
                        eprintln!("  $ {command} [chunk {}/{chunk_total}]", chunk_index + 1);
                    } else {
                        eprintln!("  $ {command}");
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
                if failed || self.verbose {
                    let ms = duration.as_millis();
                    if failed {
                        eprintln!("  ✖ `{command}` failed (exit {exit_code:?}, {ms}ms)");
                    } else {
                        eprintln!("  ✓ `{command}` ({ms}ms)");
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
                    eprintln!("✓ {label} ({ms}ms)");
                } else {
                    eprintln!("✖ {label} failed ({ms}ms)");
                }
            }
            Event::ApplyingChanges { targeted_count } => {
                if self.verbose {
                    eprintln!("staged: applying modifications across {targeted_count} file(s)");
                }
            }
            Event::MergeConflict { recovery } => {
                eprintln!(
                    "✖ Merge conflict restoring unstaged changes for: {}",
                    recovery.conflicted_files.join(", ")
                );
                if let Some(ref patch) = recovery.patch_path {
                    eprintln!("  Saved unstaged recovery patch at: {}", patch.display());
                }
                if let Some(ref backup_ref) = recovery.backup_ref {
                    eprintln!("  Backup ref preserved at: {backup_ref}");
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
                eprintln!("↩ Rolling back working tree and index ({why})...");
            }
            Event::RollbackFinished { preserved_recovery } => {
                if preserved_recovery {
                    eprintln!("↩ Restored original repository state (recovery patch preserved).");
                } else {
                    eprintln!("↩ Restored original repository state.");
                }
            }
            Event::Completed { status, duration } => {
                if self.verbose {
                    eprintln!(
                        "staged: completed with {status:?} in {}ms",
                        duration.as_millis()
                    );
                }
            }
        }
    }
}
