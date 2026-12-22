//! `RunOptions::cache`: a task may be skipped only when running it could not have failed or
//! changed anything.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use staged_core::{
    CallbackResult, CancelToken, CommandResolver, CommandSpec, Event, EventSink, NoopEventSink,
    ResolveContext, ResolveError, ResolvedTask, RunOptions, RunOutcome, RunStatus, StaticRule,
    StaticRules, TaskAction, TaskCallback,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A repository, plus a directory outside it for tools and for counting how often they ran.
struct Fixture {
    root: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("staged-cache-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let fixture = Self {
            root: base.join("repo"),
            outside: base.join("outside"),
        };
        fs::create_dir_all(&fixture.root).unwrap();
        fs::create_dir_all(&fixture.outside).unwrap();
        fixture.git(&["init", "-q", "-b", "main"]);
        fixture.git(&["config", "user.name", "Test"]);
        fixture.git(&["config", "user.email", "test@example.com"]);
        fixture.git(&["config", "commit.gpgsign", "false"]);
        fixture.write("a.txt", "base\n");
        fixture.write("other.md", "other\n");
        fixture.write(".gitignore", "node_modules\nignored\n");
        fixture.git(&["add", "a.txt", "other.md", ".gitignore"]);
        fixture.git(&["commit", "-q", "-m", "init"]);
        fixture.write("a.txt", "staged\n");
        fixture.git(&["add", "a.txt"]);
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.root, args)
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// A tool outside the repository that counts its runs and then runs `body`.
    fn tool(&self, name: &str, body: &str) -> String {
        let path = self.outside.join(name);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\necho run >> '{}'\n{body}\n",
                self.outside.join(format!("{name}.runs")).display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn runs(&self, name: &str) -> usize {
        fs::read_to_string(self.outside.join(format!("{name}.runs")))
            .map_or(0, |text| text.lines().count())
    }

    fn options(&self) -> RunOptions {
        RunOptions {
            cwd: self.root.clone(),
            cache: true,
            ..RunOptions::default()
        }
    }

    fn run(&self, rules: &[(&str, &str)]) -> RunOutcome {
        run_with(&self.options(), rules)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.root.parent().unwrap());
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn rules(rules: &[(&str, &str)]) -> StaticRules {
    StaticRules::new(
        rules
            .iter()
            .map(|(pattern, command)| {
                StaticRule::new(
                    *pattern,
                    vec![CommandSpec::parse_command_string(command).unwrap()],
                )
            })
            .collect(),
    )
}

fn run_with(options: &RunOptions, list: &[(&str, &str)]) -> RunOutcome {
    staged_core::run(options, &rules(list), &NoopEventSink, &CancelToken::new()).unwrap()
}

fn cached(outcome: &RunOutcome) -> Vec<bool> {
    outcome
        .task_results
        .iter()
        .map(|result| result.cached)
        .collect()
}

#[test]
fn a_retry_of_the_same_state_skips_what_passed() {
    let fx = Fixture::new("retry");
    fx.write("a.txt", "staged\nunstaged\n");
    let check = fx.tool("check", "");

    let first = fx.run(&[("*.txt", &check)]);
    assert_eq!(first.status, RunStatus::Success);
    assert_eq!(cached(&first), [false]);

    let second = fx.run(&[("*.txt", &check)]);
    assert_eq!(second.status, RunStatus::Success);
    assert_eq!(cached(&second), [true]);
    assert_eq!(fx.runs("check"), 1);

    // The skip left everything alone, and nothing behind.
    assert_eq!(fx.git(&["show", ":a.txt"]), "staged\n");
    assert_eq!(
        fs::read_to_string(fx.root.join("a.txt")).unwrap(),
        "staged\nunstaged\n"
    );
    assert_eq!(fx.git(&["for-each-ref", "refs/staged-backup/"]), "");

    // Off by default, and `cache: false` ignores what was recorded.
    let options = RunOptions {
        cache: false,
        ..fx.options()
    };
    run_with(&options, &[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 2);
}

/// Every one of these can change what a task reports, so each must make it run again.
#[test]
fn any_observable_change_runs_the_task_again() {
    type Change = (&'static str, fn(&Fixture));
    let changes: &[Change] = &[
        ("staged content", |fx| {
            fx.write("a.txt", "staged again\n");
            fx.git(&["add", "a.txt"]);
        }),
        ("another staged file", |fx| {
            fx.write("other.md", "changed\n");
            fx.git(&["add", "other.md"]);
        }),
        ("staged deletion", |fx| {
            fx.git(&["rm", "-q", "--cached", "other.md"]);
        }),
        ("staged mode", |fx| {
            fx.git(&["update-index", "--chmod=+x", "a.txt"]);
        }),
        ("visible unstaged edit", |fx| fx.write("other.md", "wip\n")),
        ("visible unstaged deletion", |fx| {
            fs::remove_file(fx.root.join("other.md")).unwrap();
        }),
        ("visible unstaged mode", |fx| {
            fs::set_permissions(fx.root.join("other.md"), fs::Permissions::from_mode(0o755))
                .unwrap();
        }),
        ("new untracked file", |fx| fx.write("new/file.md", "x\n")),
        ("intent-to-add file", |fx| {
            fx.write("later.md", "x\n");
            fx.git(&["add", "-N", "later.md"]);
        }),
        ("new HEAD", |fx| {
            fx.git(&["commit", "-q", "--allow-empty", "--only", "-m", "empty"]);
        }),
        ("the tool itself", |fx| {
            fx.tool("check", "# a new version");
        }),
        ("installed packages", |fx| {
            fx.write("node_modules/.package-lock.json", "{}\n");
        }),
    ];
    for (what, change) in changes {
        let fx = Fixture::new("observable");
        let check = fx.tool("check", "");
        fx.run(&[("*.txt", &check)]);
        fx.run(&[("*.txt", &check)]);
        assert_eq!(fx.runs("check"), 1, "{what}: precondition");
        change(&fx);
        let outcome = fx.run(&[("*.txt", &check)]);
        assert_eq!(outcome.status, RunStatus::Success, "{what}");
        assert_eq!(fx.runs("check"), 2, "{what} did not run the task again");
    }
}

/// Git calls these files unmodified, or does not look at them, but a task sees the difference.
#[test]
fn changes_that_git_status_does_not_show_run_the_task_again() {
    type Step = fn(&Fixture);
    let nothing: Step = |_| {};
    let changes: &[(&str, Step, Step)] = &[
        (
            "edit to an assume-unchanged file",
            |fx| {
                fx.git(&["update-index", "--assume-unchanged", "other.md"]);
            },
            |fx| fx.write("other.md", "edited\n"),
        ),
        (
            "edit to a skip-worktree file",
            |fx| {
                fx.git(&["update-index", "--skip-worktree", "other.md"]);
            },
            |fx| fx.write("other.md", "edited\n"),
        ),
        (
            "line endings that Git normalizes",
            |fx| {
                fx.write(".git/info/attributes", "* text=auto\n");
            },
            |fx| {
                fx.write("other.md", "other\r\n");
                fx.git(&["add", "other.md"]);
            },
        ),
        (
            "content that a filter removes",
            |fx| {
                fx.git(&["config", "filter.strip.clean", "grep -v SECRET"]);
                fx.write(".git/info/attributes", "*.md filter=strip\n");
            },
            |fx| {
                fx.write("other.md", "other\nSECRET\n");
                fx.git(&["add", "other.md"]);
            },
        ),
        (
            "mode that Git ignores",
            |fx| {
                fx.git(&["config", "core.fileMode", "false"]);
            },
            |fx| {
                let mode = fs::Permissions::from_mode(0o755);
                fs::set_permissions(fx.root.join("other.md"), mode).unwrap();
            },
        ),
        (
            "target of a symlink",
            |fx| {
                let target = fx.outside.join("shared.json");
                fs::write(&target, "1\n").unwrap();
                std::os::unix::fs::symlink(&target, fx.root.join("shared.json")).unwrap();
            },
            |fx| fs::write(fx.outside.join("shared.json"), "2\n").unwrap(),
        ),
        ("another branch on the same commit", nothing, |fx| {
            fx.git(&["switch", "-q", "-c", "feature"]);
        }),
        ("another commit in a remote branch", nothing, |fx| {
            fx.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        }),
        ("attributes for hidden files", nothing, |fx| {
            fx.write(".git/info/attributes", "*.txt text eol=crlf\n");
        }),
        (
            "transitive dependency that bun installs",
            |fx| fx.write("node_modules/.bun/node_modules/one", ""),
            |fx| fx.write("node_modules/.bun/node_modules/two", ""),
        ),
        ("Git configuration", nothing, |fx| {
            fx.git(&["config", "user.email", "other@example.com"]);
        }),
        (
            "packages of a workspace",
            |fx| {
                fx.write("packages/x/package.json", "{}\n");
                fx.write("packages/x/node_modules/.modules.yaml", "1\n");
            },
            |fx| fx.write("packages/x/node_modules/.modules.yaml", "2\n"),
        ),
    ];
    for (what, prepare, change) in changes {
        let fx = Fixture::new("unreported");
        let check = fx.tool("check", "");
        prepare(&fx);
        fx.run(&[("*.txt", &check)]);
        fx.run(&[("*.txt", &check)]);
        assert_eq!(fx.runs("check"), 1, "{what}: precondition");
        change(&fx);
        fx.run(&[("*.txt", &check)]);
        assert_eq!(fx.runs("check"), 2, "{what} did not run the task again");
    }
}

#[test]
fn chunk_size_and_directory_run_the_task_again() {
    let fx = Fixture::new("chunks");
    fx.write("b.txt", "staged\n");
    fx.git(&["add", "b.txt"]);
    let single = fx.tool("single", r#"test "$#" -eq 1"#);
    let chunks = RunOptions {
        max_arg_length: Some(1),
        ..fx.options()
    };
    let passed = run_with(&chunks, &[("*.txt", &single)]);
    assert_eq!(passed.status, RunStatus::Success);
    let together = fx.run(&[("*.txt", &single)]);
    assert_eq!(together.status, RunStatus::TaskFailed);
}

/// What a task saw must be what the digest describes, so nothing is remembered when files appear
/// or change while the run is on, whoever changes them.
#[test]
fn a_run_with_changes_from_elsewhere_is_not_remembered() {
    for hide_all in [false, true] {
        let fx = Fixture::new("generates");
        let options = RunOptions {
            hide_all,
            ..fx.options()
        };
        let generate = fx.tool("generate", "echo x > generated.ts");
        let outcome = run_with(&options, &[("*.txt", &generate)]);
        assert_eq!(outcome.status, RunStatus::Success);
        fs::remove_file(fx.root.join("generated.ts")).unwrap();
        run_with(&options, &[("*.txt", &generate)]);
        assert_eq!(fx.runs("generate"), 2, "hide_all: {hide_all}");
        assert!(fx.root.join("generated.ts").exists());
    }
}

/// The user saves a staged file after it was inspected and before the task runs. The task sees the
/// saved content, but a retry hides it.
#[test]
fn a_file_saved_before_the_tasks_start_is_not_remembered() {
    struct SaveDuringBackup(PathBuf);
    impl EventSink for SaveDuringBackup {
        fn on_event(&self, event: Event<'_>) {
            if let Event::BackupCreated { .. } = event {
                fs::write(&self.0, "good\n").unwrap();
            }
        }
    }
    let fx = Fixture::new("saved");
    fx.write("a.txt", "BAD\n");
    fx.git(&["add", "a.txt"]);
    let check = fx.tool("check", r#"! grep -q BAD "$1""#);
    let list = rules(&[("*.txt", &check)]);
    let sink = SaveDuringBackup(fx.root.join("a.txt"));
    let first = staged_core::run(&fx.options(), &list, &sink, &CancelToken::new()).unwrap();
    assert_eq!(first.status, RunStatus::Success);
    assert_eq!(fx.run(&[("*.txt", &check)]).status, RunStatus::TaskFailed);
}

/// Runs `action` once, after files are hidden and before the tasks start.
struct AfterHiding<F: Fn()>(F);

impl<F: Fn() + Send + Sync> EventSink for AfterHiding<F> {
    fn on_event(&self, event: Event<'_>) {
        if let Event::UnstagedHidden { .. } = event {
            (self.0)();
        }
    }
}

/// The tasks see the saved content of a hidden file, but a retry hides it again.
#[test]
fn a_hidden_file_saved_before_the_tasks_start_is_not_remembered() {
    let fx = Fixture::new("hidden-save");
    fx.write("a.txt", "BAD\n1\n2\n3\n");
    fx.git(&["add", "a.txt"]);
    fx.write("a.txt", "BAD\n1\n2\n3\nunstaged\n");
    let check = fx.tool("check", r#"! grep -q BAD "$1""#);
    let list = rules(&[("*.txt", &check)]);
    let sink = AfterHiding(|| fx.write("a.txt", "good\n1\n2\n3\nunstaged\n"));
    let first = staged_core::run(&fx.options(), &list, &sink, &CancelToken::new()).unwrap();
    assert_eq!(first.status, RunStatus::Success);
    // Nothing the user typed is lost, with or without the cache.
    let after = fs::read_to_string(fx.root.join("a.txt")).unwrap();
    assert_eq!(after, "good\n1\n2\n3\nunstaged\n");

    fx.write("a.txt", "BAD\n1\n2\n3\n");
    fx.git(&["add", "a.txt"]);
    fx.write("a.txt", "BAD\n1\n2\n3\nunstaged\n");
    assert_eq!(fx.run(&[("*.txt", &check)]).status, RunStatus::TaskFailed);
}

/// `--hide-all` hides the untracked files that were there, but not one that appears later.
#[test]
fn an_untracked_file_that_appears_with_hide_all_is_not_remembered() {
    let fx = Fixture::new("hide-all-appears");
    fx.write("notes.md", "notes\n");
    let check = fx.tool("check", "test -e helper.ts");
    let list = rules(&[("*.txt", &check)]);
    let options = RunOptions {
        hide_all: true,
        ..fx.options()
    };
    let sink = AfterHiding(|| fx.write("helper.ts", "x\n"));
    let first = staged_core::run(&options, &list, &sink, &CancelToken::new()).unwrap();
    assert_eq!(first.status, RunStatus::Success);
    let retry = run_with(&options, &[("*.txt", &check)]);
    assert_eq!(retry.status, RunStatus::TaskFailed);
}

#[test]
fn hide_all_remembers_checks_but_not_generators() {
    let fx = Fixture::new("hide-all-failure");
    fx.write("notes.md", "notes\n");
    let check = fx.tool("check", "");
    let generate = fx.tool("generate", "echo x > generated.ts");
    let flag = fx.outside.join("service-is-up");
    let flaky = fx.tool("flaky", &format!("sleep 0.2; test -e '{}'", flag.display()));
    let options = RunOptions {
        hide_all: true,
        ..fx.options()
    };
    let checks = [("*.txt", check.as_str()), ("a.*", flaky.as_str())];
    for _ in 0..2 {
        assert_eq!(run_with(&options, &checks).status, RunStatus::TaskFailed);
    }
    assert_eq!(fx.runs("check"), 1, "a pass next to a failure counts");

    let generators = [("*.txt", generate.as_str()), ("a.*", flaky.as_str())];
    for _ in 0..2 {
        assert_eq!(
            run_with(&options, &generators).status,
            RunStatus::TaskFailed
        );
    }
    assert_eq!(fx.runs("generate"), 2);
    fs::remove_file(fx.root.join("generated.ts")).unwrap();
    fs::write(&flag, "").unwrap();
    run_with(&options, &generators);
    assert!(fx.root.join("generated.ts").exists());
}

/// Two rules can run the same command on the same files, and only one of them can fail.
#[test]
fn a_failure_counts_for_every_rule_with_the_same_command() {
    let fx = Fixture::new("twins");
    let seen = fx.outside.join("seen");
    let once = fx.tool(
        "once",
        &format!("test ! -e '{0}' && touch '{0}'", seen.display()),
    );
    let list = [("*.txt", once.as_str()), ("a.*", once.as_str())];
    let options = RunOptions {
        concurrency: 1,
        ..fx.options()
    };
    assert_eq!(run_with(&options, &list).status, RunStatus::TaskFailed);
    assert_eq!(run_with(&options, &list).status, RunStatus::TaskFailed);
}

/// A failure means that something the digest does not cover changed, so an earlier pass in the
/// same state no longer counts.
#[test]
fn a_failure_removes_an_earlier_pass() {
    for cache in [true, false] {
        let fx = Fixture::new("forget");
        let first = fx.tool("first", "");
        let broken = fx.outside.join("broken");
        let second = fx.tool("second", &format!("! test -e '{}'", broken.display()));
        let list = [("*.txt", first.as_str()), ("a.*", second.as_str())];
        let options = RunOptions {
            serialize_overlapping: true,
            ..fx.options()
        };
        assert_eq!(cached(&run_with(&options, &list)), [false, false]);
        assert_eq!(cached(&run_with(&options, &list)), [true, true]);

        fs::write(&broken, "").unwrap();
        let other_first = format!("{first} --flag");
        let forced = run_with(
            &RunOptions {
                cache,
                ..options.clone()
            },
            &[("*.txt", &other_first), ("a.*", &second)],
        );
        assert_eq!(forced.status, RunStatus::TaskFailed);
        let retry = run_with(&options, &list);
        assert_eq!(retry.status, RunStatus::TaskFailed, "cache: {cache}");
    }
}

#[test]
fn a_cancelled_run_does_not_report_success() {
    let fx = Fixture::new("cancelled");
    let check = fx.tool("check", "");
    fx.run(&[("*.txt", &check)]);
    let cancel = CancelToken::new();
    cancel.cancel();
    let list = rules(&[("*.txt", &check)]);
    let outcome = staged_core::run(&fx.options(), &list, &NoopEventSink, &cancel).unwrap();
    assert_eq!(outcome.status, RunStatus::Cancelled);
}

/// A file name that is not UTF-8 does not matter unless the file is staged.
#[cfg(target_os = "linux")]
#[test]
fn an_untracked_file_name_that_is_not_utf8_is_fine() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fixture::new("bytes");
    let check = fx.tool("check", "");
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.log");
    fs::write(fx.root.join(name), "x\n").unwrap();
    for _ in 0..2 {
        fx.run(&[("*.txt", &check)]);
    }
    assert_eq!(fx.runs("check"), 1);
    fs::write(fx.root.join(name), "longer\n").unwrap();
    fx.run(&[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 2);
}

#[test]
fn edits_to_visible_files_and_options_run_the_task_again() {
    let fx = Fixture::new("edits");
    let check = fx.tool("check", "");
    // An existing untracked file, rewritten with the same length and its old modification time.
    fx.write("notes", "one\n");
    let modified = fs::metadata(fx.root.join("notes")).unwrap().modified();
    fx.run(&[("*.txt", &check)]);
    fx.write("notes", "two\n");
    fs::File::options()
        .write(true)
        .open(fx.root.join("notes"))
        .unwrap()
        .set_modified(modified.unwrap())
        .unwrap();
    fx.run(&[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 2, "untracked rewrite");

    // A second edit to a file that already had visible unstaged edits.
    fx.write("other.md", "wip 1\n");
    fx.run(&[("*.txt", &check)]);
    fx.write("other.md", "wip 2\n");
    fx.run(&[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 4, "second visible edit");

    // The same edit is not visible once it is hidden, so it cannot matter there.
    let hidden = RunOptions {
        hide_all: true,
        ..fx.options()
    };
    run_with(&hidden, &[("*.txt", &check)]);
    fx.write("other.md", "wip 3\n");
    fx.write("notes", "three\n");
    run_with(&hidden, &[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 5, "hidden edits");

    // Different arguments, path style, or environment.
    fx.run(&[("*.txt", &format!("{check} --strict"))]);
    let relative = RunOptions {
        relative: true,
        ..fx.options()
    };
    run_with(&relative, &[("*.txt", &check)]);
    let environment = RunOptions {
        task_env: vec![("LINT_MODE".into(), "strict".into())],
        ..fx.options()
    };
    run_with(&environment, &[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 8);

    // Color settings differ between a terminal and an IDE, and change nothing else.
    let colors = RunOptions {
        task_env: vec![("FORCE_COLOR".into(), "true".into())],
        ..fx.options()
    };
    fx.run(&[("*.txt", &check)]);
    let before = fx.runs("check");
    run_with(&colors, &[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), before);
}

/// Each of these ends in a state the task did not check, or did not pass.
#[test]
fn failures_fixes_and_self_staged_fixes_are_never_remembered() {
    // A failure runs again.
    let fx = Fixture::new("failure");
    let fail = fx.tool("fail", "exit 1");
    for _ in 0..2 {
        assert_eq!(fx.run(&[("*.txt", &fail)]).status, RunStatus::TaskFailed);
    }
    assert_eq!(fx.runs("fail"), 2);

    for (name, body) in [
        ("fix", r#"echo fixed > "$1""#),
        // The working tree equals the index afterwards, so only the index shows the change.
        ("fix-and-stage", r#"echo fixed > "$1" && git add "$1""#),
        ("unrelated", "echo generated > other.md"),
    ] {
        let fx = Fixture::new(name);
        let fix = fx.tool(name, body);
        assert_eq!(fx.run(&[("*.txt", &fix)]).status, RunStatus::Success);
        // Stage the original content again: the task must fix it again.
        fx.write("other.md", "other\n");
        fx.write("a.txt", "staged\n");
        fx.git(&["add", "a.txt", "other.md"]);
        let outcome = fx.run(&[("*.txt", &fix)]);
        assert_eq!(cached(&outcome), [false], "{name}");
        assert_eq!(fx.runs(name), 2, "{name}");
    }
}

#[test]
fn a_failing_run_remembers_the_rules_that_passed() {
    let fx = Fixture::new("partial");
    fx.write("other.md", "changed\n");
    fx.git(&["add", "other.md"]);
    let slow = fx.tool("slow", "");
    let flag = fx.outside.join("service-is-up");
    // Fails for a reason outside the repository.
    let flaky = fx.tool("flaky", &format!("sleep 0.2; test -e '{}'", flag.display()));
    let list = [("*.txt", slow.as_str()), ("*.md", flaky.as_str())];

    assert_eq!(fx.run(&list).status, RunStatus::TaskFailed);
    fs::write(&flag, "").unwrap();
    let retry = fx.run(&list);
    assert_eq!(retry.status, RunStatus::Success);
    assert_eq!(cached(&retry), [true, false]);
    assert_eq!((fx.runs("slow"), fx.runs("flaky")), (1, 2));

    assert_eq!(cached(&fx.run(&list)), [true, true]);
}

/// With ordered rules, a rule after one that has to run may see its changes.
#[test]
fn ordered_rules_after_a_miss_run_too() {
    let fx = Fixture::new("ordered");
    let first = fx.tool("first", "");
    let second = fx.tool("second", "");
    let options = RunOptions {
        serialize_overlapping: true,
        ..fx.options()
    };
    run_with(&options, &[("*.txt", &first), ("a.*", &second)]);
    let changed_first = format!("{first} --new-flag");
    let outcome = run_with(&options, &[("*.txt", &changed_first), ("a.*", &second)]);
    assert_eq!(cached(&outcome), [false, false]);
    // In parallel, the second rule could have finished before the first changed anything.
    fx.run(&[("*.txt", &first), ("a.*", &second)]);
    let outcome = fx.run(&[("*.txt", &format!("{first} --other")), ("a.*", &second)]);
    assert_eq!(cached(&outcome), [false, true]);
}

#[test]
fn host_callbacks_always_run() {
    struct Count(Arc<Mutex<usize>>);
    impl TaskCallback for Count {
        fn run(&self, _files: &[String]) -> CallbackResult {
            *self.0.lock().unwrap() += 1;
            CallbackResult {
                success: true,
                output: String::new(),
            }
        }
    }
    struct Resolver(Arc<Mutex<usize>>);
    impl CommandResolver for Resolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            Ok(vec![ResolvedTask {
                label: "callback".into(),
                steps: vec![vec![TaskAction::Callback {
                    title: "count".into(),
                    cwd: None,
                    callback: Arc::new(Count(self.0.clone())),
                }]],
                files: ctx
                    .staged_files
                    .iter()
                    .map(|file| file.repo_path.clone())
                    .collect(),
            }])
        }
    }
    let fx = Fixture::new("callback");
    let count = Arc::new(Mutex::new(0));
    for _ in 0..2 {
        staged_core::run(
            &fx.options(),
            &Resolver(count.clone()),
            &NoopEventSink,
            &CancelToken::new(),
        )
        .unwrap();
    }
    assert_eq!(*count.lock().unwrap(), 2);
}

/// Git does not report edits inside submodules or nested repositories, so the cache stays off
/// and says why.
#[test]
fn unobservable_repositories_turn_the_cache_off() {
    #[derive(Default)]
    struct Reasons(Mutex<Vec<String>>);
    impl EventSink for Reasons {
        fn on_event(&self, event: Event<'_>) {
            if let Event::CacheUnavailable { reason } = event {
                self.0.lock().unwrap().push(reason.to_owned());
            }
        }
    }
    for (submodule, hide_all) in [(false, false), (false, true), (true, false)] {
        let fx = Fixture::new("unobservable");
        let check = fx.tool("check", "");
        let vendor = fx.root.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        git(&vendor, &["init", "-q"]);
        fx.write("vendor/file", "x\n");
        if submodule {
            // Without `.gitmodules`, as `git add` leaves it.
            let head = fx.git(&["rev-parse", "HEAD"]);
            let entry = format!("160000,{},vendor", head.trim());
            fx.git(&["update-index", "--add", "--cacheinfo", &entry]);
        }
        let sink = Reasons::default();
        for _ in 0..2 {
            let options = RunOptions {
                hide_all,
                ..fx.options()
            };
            let list = rules(&[("*.txt", &check)]);
            staged_core::run(&options, &list, &sink, &CancelToken::new()).unwrap();
        }
        assert_eq!(fx.runs("check"), 2, "submodule: {submodule}, {hide_all}");
        assert_eq!(sink.0.lock().unwrap().len(), 2);
    }
}

/// Deterministic pseudo-random numbers (xorshift64), so a failure names a seed to replay.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % bound as u64).unwrap()
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn worktree(root: &Path) -> Vec<(String, u32, Vec<u8>)> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() != ".git" {
                    dirs.push(path);
                }
            } else {
                let mode = fs::metadata(&path).unwrap().permissions().mode();
                let rel = path.strip_prefix(root).unwrap().to_string_lossy().into();
                files.push((rel, mode, fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

/// The property that matters: with the cache, a run ends exactly like a run without it.
///
/// Walk through random edits, and before each run copy the repository and run the copy without
/// the cache. The check fails when any file it can see contains BAD, so a wrong skip shows up as
/// a different status; the fixer rewrites FIXME, so a skipped fix shows up in the files.
#[test]
fn random_histories_end_like_runs_without_the_cache() {
    let steps = std::env::var("STAGED_FUZZ_STEPS")
        .ok()
        .and_then(|steps| steps.parse().ok())
        .unwrap_or(60);
    let (mut skipped, mut failed) = (0, 0);
    for seed in 1..=3_u64 {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let fx = Fixture::new("random");
        let check = fx.tool(
            "check",
            r"if grep -rq --exclude-dir=.git BAD .; then exit 1; fi",
        );
        // The temporary file lives outside the repository: this rule is killed when the check
        // fails first, and must not leave an untracked file behind in only one of the copies.
        let scratch = fx.outside.join("scratch");
        let fixer = fx.tool(
            "fixer",
            &format!(
                r#"for f in "$@"; do if grep -q FIXME "$f"; then sed 's/FIXME/fixed/' "$f" > '{0}' && cat '{0}' > "$f"; fi; done"#,
                scratch.display()
            ),
        );
        let list = [("*.txt", check.as_str()), ("*.md", fixer.as_str())];
        let files = ["a.txt", "b.txt", "other.md", "docs/c.md"];
        let texts = ["good\n", "fine\n", "BAD\n", "FIXME\n", "1\n2\n3\n4\ngood\n"];
        for step in 0..steps {
            let context = format!("seed {seed}, step {step}");
            // Often change nothing: that is a retried commit.
            for _ in 0..random.below(3) {
                let file = *random.pick(&files);
                let text = *random.pick(&texts);
                match random.below(8) {
                    0..=2 => {
                        fx.write(file, text);
                        fx.git(&["add", file]);
                    }
                    3 => fx.write(file, text),
                    4 => fx.write("untracked/u.log", text),
                    5 => {
                        let _ = fs::remove_file(fx.root.join("untracked/u.log"));
                    }
                    // Git stops reporting edits to this file, or starts again.
                    6 => {
                        let flag = *random.pick(&["--assume-unchanged", "--no-assume-unchanged"]);
                        fx.git(&["update-index", flag, "other.md"]);
                    }
                    _ => {
                        fx.git(&["add", "-u"]);
                        fx.git(&["commit", "-q", "--allow-empty", "-m", "step"]);
                    }
                }
            }
            let mut options = fx.options();
            match random.below(4) {
                0 => options.hide_unstaged = true,
                1 => options.hide_all = true,
                _ => {}
            }

            let copy = fx.root.with_file_name("copy");
            let _ = fs::remove_dir_all(&copy);
            let status = Command::new("cp")
                .arg("-Rp")
                .args([&fx.root, &copy])
                .status()
                .unwrap();
            assert!(status.success());

            let with_cache = run_with(&options, &list);
            let without = run_with(
                &RunOptions {
                    cwd: copy.clone(),
                    cache: false,
                    ..options
                },
                &list,
            );
            assert_eq!(with_cache.status, without.status, "{context}");
            assert_eq!(
                fx.git(&["ls-files", "-s"]),
                git(&copy, &["ls-files", "-s"]),
                "{context}"
            );
            assert_eq!(worktree(&fx.root), worktree(&copy), "{context}");
            skipped += cached(&with_cache).iter().filter(|hit| **hit).count();
            failed += usize::from(with_cache.status == RunStatus::TaskFailed);
        }
    }
    // Otherwise the walk proves nothing.
    assert!(skipped >= 15, "only {skipped} skips");
    assert!(failed >= 15, "only {failed} failures");
}
