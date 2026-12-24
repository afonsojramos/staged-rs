use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::Instant;

use staged_core::{Event, EventSink, RecoveryInfo, ResolveError, RollbackReason};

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
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pfx = self.debug_prefix();
        let show_info = !self.quiet || self.debug;

        match event {
            Event::RepoInspected {
                staged_count,
                partial_count,
            } => {
                if show_info && (self.verbose || self.debug) {
                    say!(
                        "{pfx}staged: found {staged_count} staged file(s) ({partial_count} partially staged)"
                    );
                }
            }
            Event::NoStagedFiles => {
                if show_info {
                    say!("{pfx}staged: no staged files found.");
                }
            }
            Event::NoMatchingTasks => {
                if show_info {
                    say!("{pfx}staged: no staged files match any configured task.");
                }
            }
            Event::InterruptedRunRestored { files } => {
                say!(
                    "{pfx}↩ An earlier run was killed. Restored the unstaged changes it had hidden: {}",
                    shorten(files)
                );
            }
            Event::InterruptedRunFound {
                run_dir,
                backup_ref,
                index_tree,
                files,
                untracked_files,
            } => {
                if files.is_empty() && untracked_files.is_empty() {
                    say!(
                        "{pfx}⚠ An earlier run was killed. Its backup may have unstaged changes that your files lack."
                    );
                } else {
                    say!(
                        "{pfx}⚠ An earlier run was killed. Its backup has unstaged changes that differ from your files."
                    );
                }
                if !files.is_empty() {
                    say!("  Changed files:     {}", shorten(files));
                }
                if let (Some(backup_ref), Some(index_tree)) = (backup_ref, index_tree)
                    && (!files.is_empty() || untracked_files.is_empty())
                {
                    say!("  See the changes:   git diff {index_tree} {backup_ref}");
                }
                if !untracked_files.is_empty() {
                    say!(
                        "  Untracked files:   {}\n  Their content:     {} (names in manifest.txt)",
                        shorten(untracked_files),
                        run_dir.join("untracked-vault").display()
                    );
                }
                if let Some(backup_ref) = backup_ref {
                    say!("  Delete the backup: git update-ref -d {backup_ref}");
                } else {
                    say!(
                        "  To delete the backup, delete this directory: {}",
                        run_dir.display()
                    );
                }
            }
            Event::CacheUnavailable { reason } => {
                if show_info {
                    say!("{pfx}⚠ `--cache` is off for this run because {reason}.");
                }
            }
            Event::InputsUnusable { label, reason, .. } => {
                if show_info {
                    say!("{pfx}⚠ {label} is never skipped: in `inputs`, {reason}.");
                }
            }
            Event::TaskCached {
                label, file_count, ..
            } => {
                if show_info {
                    say!("{pfx}✓ {label} ({file_count} file(s), already passed)");
                }
            }
            Event::BackupCreated { backup_ref } => {
                if show_info && (self.verbose || self.debug) {
                    say!("{pfx}staged: backup pinned at {backup_ref}");
                }
            }
            Event::UnstagedHidden { file_count } => {
                if show_info && (self.debug || (self.verbose && file_count > 0)) {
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
                if show_info {
                    say!("{pfx}▶ {label} ({file_count} file(s))");
                }
            }
            Event::CommandStarted {
                command,
                chunk_index,
                chunk_total,
                ..
            } => {
                if show_info && (self.verbose || self.debug) {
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
                // Like lint-staged, `--quiet` suppresses runner chrome, never task failure output
                // or explicit `--verbose` task output.
                if failed || self.verbose || self.debug {
                    let ms = duration.as_millis();
                    if failed {
                        if show_info {
                            // Without a code, a signal ended it, for example because another task
                            // failed.
                            if let Some(code) = exit_code {
                                say!("{pfx}  ✖ `{command}` failed (exit code {code}, {ms}ms)");
                            } else {
                                say!("{pfx}  ✖ `{command}` was killed ({ms}ms)");
                            }
                        }
                    } else if show_info {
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
            Event::CommandSpawnFailed { command, error, .. } => {
                say!("{pfx}  ✖ `{command}` failed to start: {error}");
            }
            Event::CommandSkipped { command, .. } => {
                if show_info {
                    say!("{pfx}  ↓ {command}");
                }
            }
            Event::TaskFinished {
                label,
                success,
                duration,
                ..
            } => {
                if show_info {
                    let ms = duration.as_millis();
                    if success {
                        say!("{pfx}✓ {label} ({ms}ms)");
                    } else {
                        say!("{pfx}✖ {label} failed ({ms}ms)");
                    }
                }
            }
            Event::ResolverFailed { error } => match error {
                ResolveError::Custom(message) => say!("{pfx}✖ {message}"),
                error => say!("{pfx}✖ {error}"),
            },
            Event::ApplyingChanges { targeted_count } => {
                if show_info && (self.verbose || self.debug) {
                    say!("{pfx}staged: applying modifications across {targeted_count} file(s)");
                }
            }
            Event::MergeConflict { recovery } => {
                say!(
                    "{pfx}✖ Merge conflict restoring unstaged changes for: {}",
                    recovery.conflicted_files.join(", ")
                );
                print_recovery(recovery);
            }
            Event::RollbackStarted { reason } => {
                if show_info {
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
            }
            Event::RollbackFinished { preserved_recovery } => {
                if show_info {
                    if preserved_recovery {
                        say!(
                            "{pfx}↩ Restored original repository state (recovery patch preserved)."
                        );
                    } else {
                        say!("{pfx}↩ Restored original repository state.");
                    }
                }
            }
            Event::Completed { status, duration } if show_info && (self.verbose || self.debug) => {
                say!(
                    "{pfx}staged: completed with {status:?} in {}ms",
                    duration.as_millis()
                );
            }
            _ => {}
        }
    }
}

/// Tell the user where unstaged edits that the run could not put back are kept.
pub fn print_recovery(recovery: &RecoveryInfo) {
    if let Some(ref patch) = recovery.patch_path {
        say!("  Saved the conflicting unstaged changes as a patch:");
        say!("    {}", patch.display());
    }
    if let (Some(backup_ref), Some(commit)) = (&recovery.backup_ref, &recovery.backup_commit) {
        if !recovery.restored {
            say!(
                "  Unstaged changes to {} were not restored.",
                recovery.conflicted_files.join(", ")
            );
        }
        say!("  The original index and working tree are backed up in {backup_ref}.");
        if recovery.stash_compatible {
            say!(
                "  To restore them, create a worktree at HEAD and run there: git stash apply --index {commit}"
            );
        }
        say!("  After recovering, delete the backup with: git update-ref -d {backup_ref}");
        if let Some(ref dir) = recovery.backup_dir {
            // Printed as data on its own line, never inside a shell command: the path may
            // contain spaces or shell metacharacters.
            say!("  and delete this directory:");
            say!("    {}", dir.display());
        }
    } else if let Some(ref dir) = recovery.backup_dir {
        if !recovery.restored {
            say!(
                "  Unstaged changes to {} were not restored.",
                recovery.conflicted_files.join(", ")
            );
        }
        say!("  After recovering, delete this directory:");
        say!("    {}", dir.display());
    }
}

/// The first names of a list that can have thousands.
fn shorten(files: &[String]) -> String {
    const SHOWN: usize = 10;
    let mut list = files[..files.len().min(SHOWN)].join(", ");
    if files.len() > SHOWN {
        let _ = write!(list, ", and {} more", files.len() - SHOWN);
    }
    list
}
