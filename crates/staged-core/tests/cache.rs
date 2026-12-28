//! `RunOptions::cache`: a task may be skipped only when running it could not have failed or
//! changed anything.
//!
//! The tools are shell scripts. On Windows, `sh` and the commands in them come with Git.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use staged_core::{
    Access, BackupMode, CacheMode, CallbackResult, CancelToken, ChangePolicy, CommandResolver,
    CommandSpec, Event, EventSink, FilePatterns, HideMode, NoopEventSink, ResolveContext,
    ResolveError, ResolvedTask, RunOptions, RunOutcome, RunStatus, StaticRule, StaticRules,
    TaskAction, TaskCallback,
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
        // `canonicalize` adds `\\?\` on Windows, which Git and `sh` do not accept.
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let temp = temp.to_string_lossy().replace(r"\\?\", "");
        let base =
            PathBuf::from(temp).join(format!("staged-cache-{label}-{}-{id}", std::process::id()));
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
        fixture.git(&["config", "core.autocrlf", "false"]);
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

    /// The command for a tool outside the repository that counts its runs and then runs `body`.
    fn tool(&self, name: &str, body: &str) -> String {
        let path = self.outside.join(name);
        let runs = shell_path(&self.outside.join(format!("{name}.runs")));
        fs::write(&path, format!("#!/bin/sh\necho run >> '{runs}'\n{body}\n")).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        // Windows cannot start a script. The program is `sh` then, so a change to the script goes
        // unnoticed there.
        let start = if cfg!(windows) { "sh " } else { "" };
        format!("{start}{}", shell_path(&path))
    }

    /// Stage the files as they are, and commit nothing else.
    fn commit(&self, paths: &[&str]) {
        self.git(&[&["add", "-f", "--"][..], paths].concat());
        self.git(&[&["commit", "-q", "-m", "files", "--"][..], paths].concat());
    }

    #[cfg(unix)]
    fn link(&self, target: impl AsRef<Path>, rel: &str) {
        let link = self.root.join(rel);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    fn runs(&self, name: &str) -> usize {
        fs::read_to_string(self.outside.join(format!("{name}.runs")))
            .map_or(0, |text| text.lines().count())
    }

    fn options(&self) -> RunOptions {
        RunOptions::new(&self.root).with_cache(CacheMode::All)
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

/// A path that `sh` accepts on every system.
fn shell_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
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

fn lint_staged_rule(pattern: &str, command: &str) -> StaticRule {
    StaticRule::new(
        pattern,
        vec![CommandSpec::parse_command_string(command).unwrap()],
    )
}

fn rules(rules: &[(&str, &str)]) -> StaticRules {
    StaticRules::new(
        rules
            .iter()
            .map(|(pattern, command)| lint_staged_rule(pattern, command))
            .collect(),
    )
}

fn run_with(options: &RunOptions, list: &[(&str, &str)]) -> RunOutcome {
    run_rules(options, rules(list).rules)
}

fn run_rules(options: &RunOptions, rules: Vec<StaticRule>) -> RunOutcome {
    let rules = StaticRules::new(rules);
    staged_core::run(options, &rules, &NoopEventSink, &CancelToken::new()).unwrap()
}

/// A named rule with only `check`.
fn check_rule(pattern: &str, command: &str, inputs: &[&str]) -> StaticRule {
    StaticRule {
        access: Some(Access::Reads),
        inputs: inputs.iter().map(|input| (*input).to_owned()).collect(),
        ..lint_staged_rule(pattern, command)
    }
}

/// A named rule with only `fix`.
fn fix_rule(pattern: &str, command: &str) -> StaticRule {
    StaticRule {
        access: Some(Access::Writes),
        ..lint_staged_rule(pattern, command)
    }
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

    // By default, only rules with inputs are skipped.
    let options = fx.options().with_cache(CacheMode::default());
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
        #[cfg(unix)]
        ("staged mode", |fx| {
            fx.git(&["update-index", "--chmod=+x", "a.txt"]);
        }),
        ("visible unstaged edit", |fx| fx.write("other.md", "wip\n")),
        ("visible unstaged deletion", |fx| {
            fs::remove_file(fx.root.join("other.md")).unwrap();
        }),
        #[cfg(unix)]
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
        #[cfg(unix)]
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
        #[cfg(unix)]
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
        #[cfg(unix)]
        (
            "target of a symlink",
            |fx| {
                let target = fx.outside.join("shared.json");
                fs::write(&target, "1\n").unwrap();
                fx.link(&target, "shared.json");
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
    let chunks = fx.options().with_max_arg_length(1);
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
        let options = fx.options().with_hide(if hide_all {
            HideMode::All
        } else {
            HideMode::PartiallyStaged
        });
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
    let options = fx.options().with_hide(HideMode::All);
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
    let flaky = fx.tool(
        "flaky",
        &format!("sleep 0.2; test -e '{}'", shell_path(&flag)),
    );
    let options = fx.options().with_hide(HideMode::All);
    let next_to_flaky = |command: &str| {
        let list = vec![
            lint_staged_rule("*.txt", command),
            check_rule("a.*", &flaky, &[]),
        ];
        run_rules(&options, list).status
    };
    for _ in 0..2 {
        assert_eq!(next_to_flaky(&check), RunStatus::TaskFailed);
    }
    assert_eq!(fx.runs("check"), 1, "a pass next to a failure counts");

    for _ in 0..2 {
        assert_eq!(next_to_flaky(&generate), RunStatus::TaskFailed);
    }
    assert_eq!(fx.runs("generate"), 2);
    fs::remove_file(fx.root.join("generated.ts")).unwrap();
    fs::write(&flag, "").unwrap();
    next_to_flaky(&generate);
    assert!(fx.root.join("generated.ts").exists());
}

/// Two rules can run the same command on the same files, and only one of them can fail.
#[test]
fn a_failure_counts_for_every_rule_with_the_same_command() {
    let fx = Fixture::new("twins");
    let seen = fx.outside.join("seen");
    let once = fx.tool(
        "once",
        &format!("test ! -e '{0}' && touch '{0}'", shell_path(&seen)),
    );
    let list = [("*.txt", once.as_str()), ("a.*", once.as_str())];
    let options = fx.options().with_concurrency(1);
    assert_eq!(run_with(&options, &list).status, RunStatus::TaskFailed);
    assert_eq!(run_with(&options, &list).status, RunStatus::TaskFailed);
}

/// A failure means that something the digest does not cover changed, so an earlier pass in the
/// same state no longer counts.
#[test]
fn a_failure_removes_an_earlier_pass() {
    for cache in [CacheMode::All, CacheMode::Inputs, CacheMode::Off] {
        let fx = Fixture::new("forget");
        let first = fx.tool("first", "");
        let broken = fx.outside.join("broken");
        let second = fx.tool("second", &format!("! test -e '{}'", shell_path(&broken)));
        // The second rule waits for the first, so it runs again when the first has to.
        let list = |first: &str| {
            let writer = |pattern, command: &str| StaticRule {
                access: Some(Access::Writes),
                ..lint_staged_rule(pattern, command)
            };
            StaticRules::new(vec![writer("*.txt", first), writer("a.*", &second)])
        };
        let run = |cache, list: &StaticRules| {
            let options = fx.options().with_cache(cache);
            staged_core::run(&options, list, &NoopEventSink, &CancelToken::new()).unwrap()
        };
        let rules = list(&first);
        assert_eq!(cached(&run(CacheMode::All, &rules)), [false, false]);
        assert_eq!(cached(&run(CacheMode::All, &rules)), [true, true]);

        fs::write(&broken, "").unwrap();
        let forced = run(cache, &list(&format!("{first} --flag")));
        assert_eq!(forced.status, RunStatus::TaskFailed);
        let retry = run(CacheMode::All, &rules);
        assert_eq!(retry.status, RunStatus::TaskFailed, "{cache:?}");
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
    // Windows keeps no time of the last change that a program cannot set.
    if cfg!(unix) {
        fs::File::options()
            .write(true)
            .open(fx.root.join("notes"))
            .unwrap()
            .set_modified(modified.unwrap())
            .unwrap();
    }
    fx.run(&[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 2, "untracked rewrite");

    // A second edit to a file that already had visible unstaged edits.
    fx.write("other.md", "wip 1\n");
    fx.run(&[("*.txt", &check)]);
    fx.write("other.md", "wip 2\n");
    fx.run(&[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 4, "second visible edit");

    // The same edit is not visible once it is hidden, so it cannot matter there.
    let hidden = fx.options().with_hide(HideMode::All);
    run_with(&hidden, &[("*.txt", &check)]);
    fx.write("other.md", "wip 3\n");
    fx.write("notes", "three\n");
    run_with(&hidden, &[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 5, "hidden edits");

    // Different arguments, path style, or environment.
    fx.run(&[("*.txt", &format!("{check} --strict"))]);
    let relative = fx.options().with_relative(true);
    run_with(&relative, &[("*.txt", &check)]);
    let environment = fx.options().with_env("LINT_MODE", "strict");
    run_with(&environment, &[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), 8);

    // Color settings differ between a terminal and an IDE, and change nothing else.
    let colors = fx.options().with_env("FORCE_COLOR", "true");
    fx.run(&[("*.txt", &check)]);
    let before = fx.runs("check");
    run_with(&colors, &[("*.txt", &check)]);
    assert_eq!(fx.runs("check"), before);
}

/// Changing a binary resolved from a `task_env` `PATH` override outside the repository
/// invalidates an `inputs` cache key (exercising `program_file` directly, not whole-repo scans).
#[cfg(unix)]
#[test]
fn cache_tracks_binary_resolved_from_task_env_path() {
    let fx = Fixture::new("task-env-path-cache");
    let custom_bin = fx.outside.join("custom-bin");
    fs::create_dir_all(&custom_bin).unwrap();
    let count_file = fx.outside.join("custom-runs");
    let script = custom_bin.join("my-checker");
    let write_script = |body: &str| {
        fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    };

    write_script(&format!("echo x >> '{}'\nexit 0", shell_path(&count_file)));

    let base_path = std::env::var_os("PATH").unwrap_or_default();
    let mut entries = vec![custom_bin];
    entries.extend(std::env::split_paths(&base_path));
    let combined_path = std::env::join_paths(entries).unwrap();

    let options = RunOptions::new(&fx.root)
        .with_cache(CacheMode::Inputs)
        .with_env("PATH", combined_path);
    let make_rules = || vec![check_rule("*.txt", "my-checker", &["*.txt"])];
    assert_eq!(run_rules(&options, make_rules()).status, RunStatus::Success);
    assert_eq!(run_rules(&options, make_rules()).status, RunStatus::Success);
    assert_eq!(
        fs::read_to_string(&count_file).unwrap().lines().count(),
        1,
        "second run should hit the inputs cache"
    );

    // Replace the binary on the overridden PATH outside the worktree with a failing version;
    // the cache must miss because `program_file` tracks the overridden PATH binary's metadata.
    write_script(&format!("echo x >> '{}'\nexit 1", shell_path(&count_file)));
    assert_eq!(
        run_rules(&options, make_rules()).status,
        RunStatus::TaskFailed,
        "modified binary on task_env PATH must invalidate the cache"
    );
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);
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
    let flaky = fx.tool(
        "flaky",
        &format!("sleep 0.2; test -e '{}'", shell_path(&flag)),
    );
    let run = || {
        let list = vec![
            lint_staged_rule("*.txt", &slow),
            check_rule("*.md", &flaky, &[]),
        ];
        run_rules(&fx.options(), list)
    };

    assert_eq!(run().status, RunStatus::TaskFailed);
    fs::write(&flag, "").unwrap();
    let retry = run();
    assert_eq!(retry.status, RunStatus::Success);
    assert_eq!(cached(&retry), [true, false]);
    assert_eq!((fx.runs("slow"), fx.runs("flaky")), (1, 2));

    assert_eq!(cached(&run()), [true, true]);
}

/// A rule without inputs can depend on everything, so it runs with every rule that may write.
#[test]
fn a_rule_without_inputs_is_only_skipped_when_nothing_that_runs_can_write() {
    let fx = Fixture::new("may-write");
    let (first, second) = (fx.tool("first", ""), fx.tool("second", ""));
    let second_is_skipped = |first: StaticRule| {
        let list = vec![first, lint_staged_rule("*.txt", &second)];
        cached(&run_rules(&fx.options(), list))[1]
    };
    assert!(!second_is_skipped(lint_staged_rule("*.txt", &first)));
    assert!(second_is_skipped(lint_staged_rule("*.txt", &first)));
    let other = |flag: &str| format!("{first} --{flag}");
    assert!(!second_is_skipped(lint_staged_rule("*.txt", &other("a"))));
    assert!(!second_is_skipped(fix_rule("*.txt", &other("b"))));
    assert!(second_is_skipped(check_rule("*.txt", &other("c"), &[])));
}

#[test]
fn host_callbacks_always_run() {
    struct Count(Arc<Mutex<usize>>);
    impl TaskCallback for Count {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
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
            let steps = vec![vec![TaskAction::Callback {
                title: "count".into(),
                cwd: None,
                callback: Arc::new(Count(self.0.clone())),
            }]];
            let files = ctx.staged_files.iter().map(|f| f.repo_path.clone());
            Ok(vec![ResolvedTask::new("callback", steps, files.collect())])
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
            let options = fx.options().with_hide(if hide_all {
                HideMode::All
            } else {
                HideMode::PartiallyStaged
            });
            let list = rules(&[("*.txt", &check)]);
            staged_core::run(&options, &list, &sink, &CancelToken::new()).unwrap();
        }
        assert_eq!(fx.runs("check"), 2, "submodule: {submodule}, {hide_all}");
        assert_eq!(sink.0.lock().unwrap().len(), 2);
    }
}

/// Run one rule that declares `inputs`, with the default options.
fn run_with_inputs(fx: &Fixture, command: &str, inputs: &[&str], pass_files: bool) -> RunOutcome {
    let mut rule = StaticRule {
        access: Some(Access::Reads),
        inputs: inputs.iter().map(|input| (*input).to_owned()).collect(),
        ..lint_staged_rule("*.txt", command)
    };
    rule.steps[0][0].append_files = pass_files;
    let options = fx.options().with_cache(CacheMode::default());
    let rules = StaticRules::new(vec![rule]);
    staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap()
}

/// A rule that says what it reads is skipped until that changes, whatever else happens.
#[test]
fn a_rule_with_inputs_runs_again_only_when_they_change() {
    type Change = fn(&Fixture);
    let inputs = [
        "src/**/*.ts",
        "!src/**/*.test.ts",
        "tsconfig.json",
        "dist/**/*.d.ts",
        "local.json",
    ];
    let unrelated: &[(&str, Change)] = &[
        ("nothing", |_| {}),
        ("another staged file", |fx| {
            fx.write("other.md", "changed\n");
            fx.git(&["add", "other.md"]);
        }),
        ("a new commit", |fx| {
            fx.git(&["commit", "-q", "--allow-empty", "--only", "-m", "empty"]);
        }),
        ("another branch", |fx| {
            fx.git(&["switch", "-q", "-c", "other"]);
        }),
        ("an exception", |fx| fx.write("src/a.test.ts", "changed\n")),
        ("a rewrite with the same content", |fx| {
            fx.write("src/a.ts", "a\n");
        }),
    ];
    let related: &[(&str, Change)] = &[
        ("an input", |fx| fx.write("src/a.ts", "b\n")),
        ("a new input", |fx| fx.write("src/deep/new.ts", "b\n")),
        ("a deleted input", |fx| {
            fs::remove_file(fx.root.join("src/a.ts")).unwrap();
        }),
        ("a named input", |fx| fx.write("tsconfig.json", "[]\n")),
        ("an input in an ignored directory", |fx| {
            fx.write("dist/types/a.d.ts", "b\n");
        }),
        ("an ignored input", |fx| fx.write("local.json", "[]\n")),
        ("an input that is gone", |fx| {
            fs::remove_file(fx.root.join("local.json")).unwrap();
        }),
        ("a matched file that is no input", |fx| {
            fx.write("a.txt", "staged again\n");
            fx.git(&["add", "a.txt"]);
        }),
        #[cfg(unix)]
        ("the tool", |fx| {
            fx.tool("check", "# a new version");
        }),
        ("an installation", |fx| {
            fx.write("node_modules/.package-lock.json", "{}\n");
        }),
    ];
    let runs = |changes: &[(&'static str, Change)], expected: usize| {
        for (what, change) in changes {
            let fx = Fixture::new("inputs");
            fx.write(".gitignore", "node_modules\ndist\nlocal.json\n");
            fx.write("src/a.ts", "a\n");
            fx.write("src/a.test.ts", "a\n");
            fx.write("tsconfig.json", "{}\n");
            fx.write("dist/types/a.d.ts", "a\n");
            fx.write("local.json", "{}\n");
            fx.git(&["add", ".gitignore", "src", "tsconfig.json"]);
            // An unstaged edit to a staged file would be hidden from the rule.
            let paths = [".gitignore", "src", "tsconfig.json"];
            fx.git(&[&["commit", "-q", "-m", "inputs", "--"][..], &paths].concat());
            let check = fx.tool("check", "");
            run_with_inputs(&fx, &check, &inputs, false);
            run_with_inputs(&fx, &check, &inputs, false);
            assert_eq!(fx.runs("check"), 1, "{what}: precondition");
            change(&fx);
            let outcome = run_with_inputs(&fx, &check, &inputs, false);
            assert_eq!(outcome.status, RunStatus::Success, "{what}");
            assert_eq!(fx.runs("check"), expected, "{what}");
        }
    };
    runs(unrelated, 1);
    runs(related, 2);
}

/// Every file that a pattern selects counts, wherever it is and whatever other patterns select.
#[test]
fn every_file_that_a_pattern_selects_is_an_input() {
    type Prepare = fn(&Fixture);
    let nothing: Prepare = |_| {};
    let cases: &[(&str, &[&str], &str, Prepare)] = &[
        (
            "",
            &["packages/*/dist"],
            "packages/ui/dist/deep/x.js",
            nothing,
        ),
        ("", &["packages"], "packages/ui/dist/deep/x.js", nothing),
        ("", &["**/*.js"], "packages/ui/dist/deep/x.js", nothing),
        // With a tracked file in `dist`, Git lists its directories one by one.
        ("", &["dist/**/*.d.ts"], "dist/types/a.d.ts", |fx| {
            fx.git(&["add", "-f", "dist/index.d.ts"]);
            fx.git(&["commit", "-q", "-m", "keep", "--", "dist/index.d.ts"]);
        }),
        ("", &["dist"], "dist/types/a.d.ts", |fx| {
            fx.write(".gitignore", "dist/*\n!dist/index.d.ts\nlocal.json\n");
            fx.git(&["add", ".gitignore", "dist/index.d.ts"]);
            fx.git(&[
                "commit",
                "-q",
                "-m",
                "keep",
                "--",
                ".gitignore",
                "dist/index.d.ts",
            ]);
        }),
        (
            "",
            &["node_modules/@acme/**/*.d.ts", "dist"],
            "node_modules/@acme/ui/a.d.ts",
            nothing,
        ),
        // A name without a slash, in every directory.
        ("", &["x.json"], "packages/app/src/x.json", nothing),
        // Git ignores `dist` and does not look into it.
        (
            "",
            &["dist/types/**/*.d.ts", "dist/*.json"],
            "dist/meta.json",
            nothing,
        ),
        (
            "",
            &["dist/index.d.ts", "dist/**/*.d.ts"],
            "dist/b.d.ts",
            nothing,
        ),
        ("", &["dist/**/*.d.ts"], "dist/b.d.ts", |fx| {
            fx.git(&["add", "-f", "dist/index.d.ts"]);
            fx.git(&["commit", "-q", "-m", "keep", "--", "dist/index.d.ts"]);
        }),
        (
            "",
            &["packages/*/dist"],
            "packages/ui/dist/deep/x.js",
            nothing,
        ),
        // Ignored by name, next to files that are not.
        (
            "",
            &["packages/**/*.json"],
            "packages/ui/local.json",
            nothing,
        ),
        // From a config in `packages/app`, through `..`.
        (
            "packages/app",
            &["../../packages/**/*.json"],
            "packages/app/src/x.json",
            nothing,
        ),
        (
            "packages/app",
            &["../../packages"],
            "packages/app/src/x.json",
            nothing,
        ),
        (
            "packages/app",
            &["../*/src/**/*.json"],
            "packages/app/src/x.json",
            nothing,
        ),
        ("packages/app", &[".."], "packages/app/src/x.json", nothing),
        (
            "packages/app",
            &["../../../outside/shared.json"],
            "../outside/shared.json",
            nothing,
        ),
        // Names that look like globs.
        ("", &["app/[slug]"], "app/[slug]/page.json", nothing),
        (
            "",
            &["app/[slug]/page.json", "other.md"],
            "app/[slug]/page.json",
            nothing,
        ),
        // A directory that a glob matches.
        (
            "",
            &["packages/*/src", "other.md"],
            "packages/app/src/x.json",
            nothing,
        ),
        // An ignored directory that braces name.
        ("", &["{dist,app}"], "dist/types/a.d.ts", nothing),
        // Deep in an ignored directory.
        (
            "",
            &["node_modules/@acme/ui/a.d.ts"],
            "node_modules/@acme/ui/a.d.ts",
            nothing,
        ),
        ("", &["dist/types/a.d.ts"], "dist/types/a.d.ts", nothing),
        // A directory by its name, wherever it is.
        ("", &["src"], "packages/ui/src/y.json", nothing),
        // Exceptions do not take away more than they say.
        ("", &["**/*.ts", "!dist/*/*"], "dist/b.d.ts", nothing),
        ("", &["**/*.ts", "!dist/*/**"], "dist/b.d.ts", nothing),
        (
            "",
            &["packages", "!packages/ui"],
            "packages/app/src/x.json",
            nothing,
        ),
    ];
    for (dir, inputs, changed, prepare) in cases {
        let fx = Fixture::new("selects");
        fx.write(".gitignore", "dist\nlocal.json\nnode_modules\n");
        fx.git(&["add", ".gitignore"]);
        for file in [
            "dist/index.d.ts",
            "dist/b.d.ts",
            "dist/meta.json",
            "dist/types/a.d.ts",
            "packages/app/src/x.json",
            "packages/ui/src/y.json",
            "packages/ui/dist/deep/x.js",
            "packages/ui/local.json",
            "app/[slug]/page.json",
            "../outside/shared.json",
            "node_modules/@acme/ui/a.d.ts",
        ] {
            fx.write(file, "1\n");
        }
        fx.git(&["add", "packages", "app"]);
        fx.git(&[
            "commit",
            "-q",
            "-m",
            "files",
            "--",
            ".gitignore",
            "packages",
            "app",
        ]);
        prepare(&fx);
        let check = fx.tool("check", "");
        let run = || {
            let mut rule = StaticRule {
                access: Some(Access::Reads),
                files: FilePatterns::list(["**", "../**", "../../**"]),
                inputs: inputs.iter().map(|input| (*input).to_owned()).collect(),
                ..lint_staged_rule("*", &check)
            };
            rule.steps[0][0].append_files = false;
            let options = RunOptions::new(fx.root.join(dir)).with_cache(CacheMode::default());
            let rules = StaticRules::new(vec![rule]);
            staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap()
        };
        run();
        assert_eq!(
            cached(&run()),
            [true],
            "{inputs:?} in `{dir}`: precondition"
        );
        fx.write(changed, "2\n");
        assert_eq!(
            cached(&run()),
            [false],
            "{inputs:?} in `{dir}` missed {changed}"
        );
    }
}

/// The user expects a rule with inputs to be skipped, so a rule that never is says why.
#[cfg(unix)]
#[test]
fn a_rule_that_is_never_skipped_says_why() {
    #[derive(Default)]
    struct Reasons(Mutex<Vec<String>>);
    impl EventSink for Reasons {
        fn on_event(&self, event: Event<'_>) {
            if let Event::InputsUnusable { reason, .. } = event {
                self.0.lock().unwrap().push(reason.to_owned());
            }
        }
    }
    for (inputs, expected) in [
        (["scr/**/*.ts", "other.md"], "`scr/**/*.ts` matches no file"),
        (
            ["missing.json", "other.md"],
            "`missing.json` matches no file",
        ),
        (
            ["../missing.json", "other.md"],
            "`../missing.json` matches no file",
        ),
        (
            ["../outside", "other.md"],
            "`../outside` is a directory outside the repository",
        ),
        (["vendor", "other.md"], "`vendor` is another Git repository"),
        (
            ["packages/**/*.json", "other.md"],
            "`packages/linked` is a symbolic link to a directory",
        ),
        (
            ["packages/linked/*.json", "other.md"],
            "`packages/linked/*.json` goes through a symbolic link",
        ),
    ] {
        let fx = Fixture::new("reasons");
        fx.write("vendor/file", "x\n");
        git(&fx.root.join("vendor"), &["init", "-q"]);
        fx.write("shared/a.json", "x\n");
        fx.write("packages/b.json", "x\n");
        fx.link("../shared", "packages/linked");
        let check = fx.tool("check", "");
        let rule = StaticRule {
            access: Some(Access::Reads),
            inputs: inputs.iter().map(|input| (*input).to_owned()).collect(),
            ..lint_staged_rule("*.txt", &check)
        };
        let options = fx.options().with_cache(CacheMode::default());
        let sink = Reasons::default();
        let rules = StaticRules::new(vec![rule]);
        for _ in 0..2 {
            staged_core::run(&options, &rules, &sink, &CancelToken::new()).unwrap();
        }
        assert_eq!(fx.runs("check"), 2, "{inputs:?}");
        assert_eq!(*sink.0.lock().unwrap(), [expected, expected]);
    }
}

/// An exception for a directory also covers what Git cannot look into.
#[cfg(unix)]
#[test]
fn a_directory_behind_an_exception_does_not_stop_the_skip() {
    for exceptions in [
        ["!src/vendor", "!src/linked"],
        ["!src/vendor/**", "!src/linked/**"],
        ["!vendor", "!linked"],
    ] {
        let fx = Fixture::new("excluded-dirs");
        fx.write("src/a.ts", "a\n");
        fx.write("src/vendor/file", "x\n");
        git(&fx.root.join("src/vendor"), &["init", "-q"]);
        fx.link(&fx.outside, "src/linked");
        let check = fx.tool("check", "");
        let inputs = ["src", exceptions[0], exceptions[1]];
        run_with_inputs(&fx, &check, &inputs, false);
        assert_eq!(
            cached(&run_with_inputs(&fx, &check, &inputs, false)),
            [true],
            "{exceptions:?}"
        );
        fx.write("src/a.ts", "b\n");
        run_with_inputs(&fx, &check, &inputs, false);
        assert_eq!(fx.runs("check"), 2, "{exceptions:?}");
    }
}

/// An entry that an exception takes away completely is as useless as one with a typo.
#[test]
fn an_exception_for_a_whole_entry_runs_the_rule_every_time() {
    let fx = Fixture::new("excluded-entry");
    fx.write("src/gen/keep.ts", "good\n");
    fx.write("src/a.ts", "a\n");
    let check = fx.tool("check", "! grep -q BAD src/gen/keep.ts");
    let inputs = ["src", "!src/gen", "src/gen/keep.ts"];
    let run = || run_with_inputs(&fx, &check, &inputs, false).status;
    assert_eq!(run(), RunStatus::Success);
    fx.write("src/gen/keep.ts", "BAD\n");
    assert_eq!(run(), RunStatus::TaskFailed);
}

/// A fixer can write files that nobody declared, such as generated code, and a skip would leave
/// them out. So only checks are skipped, whatever a host declares.
#[test]
fn a_rule_that_writes_always_runs() {
    let fx = Fixture::new("writer-inputs");
    let generate = fx.tool("generate", "cat a.txt > other.md");
    let rules = StaticRules::new(vec![StaticRule {
        access: Some(Access::Writes),
        inputs: vec!["a.txt".into()],
        ..lint_staged_rule("*.txt", &generate)
    }]);
    let options = fx.options().with_cache(CacheMode::default());
    for _ in 0..3 {
        staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    }
    assert_eq!(fx.runs("generate"), 3);
}

/// An input can be a link to a file whose unstaged edits are hidden from the rule.
#[cfg(unix)]
#[test]
fn an_input_behind_a_link_is_compared_as_the_rule_sees_it() {
    let fx = Fixture::new("inputs-link");
    fx.write("shared/x.json", "good\n");
    fx.link("../shared/x.json", "app/x.json");
    fx.git(&["add", "shared", "app"]);
    fx.git(&["commit", "-q", "-m", "link", "--", "shared", "app"]);
    let check = fx.tool("check", "! grep -q BAD app/x.json");
    let run = || run_with_inputs(&fx, &check, &["app/*.json"], false);
    run();
    assert_eq!(cached(&run()), [true], "precondition");
    fx.write("shared/x.json", "BAD\n");
    fx.git(&["add", "shared/x.json"]);
    fx.write("shared/x.json", "good\n");
    assert_eq!(run().status, RunStatus::TaskFailed);
}

/// The target of the link is staged and deleted on disk, so the link looks as broken as before.
#[cfg(unix)]
#[test]
fn a_broken_link_can_lead_to_a_hidden_file() {
    let fx = Fixture::new("inputs-broken-link");
    fx.link("target.ts", "link.ts");
    fx.commit(&["link.ts"]);
    let check = fx.tool("check", "! grep -q BAD link.ts 2> /dev/null");
    let run = || run_with_inputs(&fx, &check, &["link.ts"], false);
    run();
    assert_eq!(cached(&run()), [true], "precondition");
    fx.write("target.ts", "BAD\n");
    fx.git(&["add", "target.ts"]);
    fs::remove_file(fx.root.join("target.ts")).unwrap();
    assert_eq!(run().status, RunStatus::TaskFailed);
}

/// Git lists nothing behind a link to a directory, but a tool follows it.
#[cfg(unix)]
#[test]
fn files_behind_a_link_to_a_directory_run_the_rule_again() {
    let shared = |fx: &Fixture, text: &str| {
        fs::create_dir_all(fx.outside.join("ext")).unwrap();
        fs::write(fx.outside.join("ext/shared.ts"), text).unwrap();
    };
    for (inputs, replaces_a_file) in [
        ("*.ts", false),
        ("src/**/*.ts", false),
        ("src/**/*.ts", true),
    ] {
        let fx = Fixture::new("linked-dir");
        shared(&fx, "good\n");
        fx.write("src/a.ts", "a\n");
        if replaces_a_file {
            // The index still says that it is a file.
            fx.write("src/ext", "file\n");
            fx.commit(&["src"]);
            fs::remove_file(fx.root.join("src/ext")).unwrap();
        }
        fx.link(fx.outside.join("ext"), "src/ext");
        let check = fx.tool("check", "! grep -q BAD src/ext/shared.ts");
        let run = || run_with_inputs(&fx, &check, &[inputs], false).status;
        assert_eq!(run(), RunStatus::Success);
        shared(&fx, "BAD\n");
        assert_eq!(run(), RunStatus::TaskFailed, "{inputs}, {replaces_a_file}");
    }

    // Behind this link are files that Git lists under their own names.
    let fx = Fixture::new("linked-inside");
    fx.write("lib/b.ts", "b\n");
    fx.link("../lib", "src/lib");
    let check = fx.tool("check", "");
    run_with_inputs(&fx, &check, &["*.ts"], false);
    run_with_inputs(&fx, &check, &["*.ts"], false);
    assert_eq!(fx.runs("check"), 1);
    fx.write("lib/b.ts", "c\n");
    run_with_inputs(&fx, &check, &["*.ts"], false);
    assert_eq!(fx.runs("check"), 2);
}

/// An entry without a slash does not look behind a link, so the files there have to count under their
/// own names.
#[cfg(unix)]
#[test]
fn a_link_to_files_that_do_not_count_themselves_runs_the_rule_again() {
    for (target, inputs) in [
        ("ignored", &["*.ts"][..]),
        ("nested", &["*.ts"]),
        ("lib", &["*.ts", "!lib"]),
        ("lib", &["*.ts", "!lib/**/*.ts"]),
    ] {
        let fx = Fixture::new("linked-uncounted");
        let file = format!("{target}/shared.ts");
        fx.write(&file, "good\n");
        fx.write("a.ts", "a\n");
        if target == "nested" {
            git(&fx.root.join(target), &["init", "-q"]);
        }
        fx.link(format!("../{target}"), "src/ext");
        let check = fx.tool("check", "! grep -q BAD src/ext/shared.ts");
        let run = || run_with_inputs(&fx, &check, inputs, false).status;
        assert_eq!(run(), RunStatus::Success);
        fx.write(&file, "BAD\n");
        assert_eq!(run(), RunStatus::TaskFailed, "{inputs:?}, {target}");
    }
}

/// Neither Git nor the index says that these files are links now.
#[cfg(unix)]
#[test]
fn a_file_that_becomes_a_link_during_the_run_or_unnoticed_counts() {
    let new = |label: &str| {
        let fx = Fixture::new(label);
        fx.write("src/a.ts", "a\n");
        fx.write("src/ext", "file\n");
        fx.commit(&["src"]);
        fs::write(fx.outside.join("x.ts"), "BAD\n").unwrap();
        fx
    };
    let check = "! grep -q BAD src/ext/x.ts 2> /dev/null";

    let fx = new("link-by-fixer");
    let check_command = fx.tool("check", check);
    let link = fx.tool("link", "rm src/ext && ln -s ../../outside src/ext");
    let options = fx.options().with_cache(CacheMode::default());
    let checks = || check_rule("*.txt", &check_command, &["src/**/*.ts"]);
    assert_eq!(
        run_rules(&options, vec![checks()]).status,
        RunStatus::Success
    );
    fx.write("x.log", "x\n");
    fx.git(&["add", "x.log"]);
    let outcome = run_rules(&options, vec![fix_rule("*.log", &link), checks()]);
    assert_eq!(outcome.status, RunStatus::TaskFailed);

    let fx = new("link-unnoticed");
    let check = fx.tool("check", check);
    let run = || run_with_inputs(&fx, &check, &["src/**/*.ts"], false).status;
    fx.git(&["update-index", "--assume-unchanged", "src/ext"]);
    assert_eq!(run(), RunStatus::Success);
    fs::remove_file(fx.root.join("src/ext")).unwrap();
    fx.link(&fx.outside, "src/ext");
    assert_eq!(run(), RunStatus::TaskFailed);
}

/// A path outside the repository can lead back to a file whose unstaged edits are hidden.
#[cfg(unix)]
#[test]
fn an_input_outside_can_lead_back_to_a_hidden_file() {
    let fx = Fixture::new("inputs-way-back");
    fx.write("src/target.ts", "good\n");
    fx.commit(&["src"]);
    std::os::unix::fs::symlink(fx.root.join("src"), fx.outside.join("back")).unwrap();
    let check = fx.tool("check", "! grep -q BAD src/target.ts");
    let run = || run_with_inputs(&fx, &check, &["../outside/back/target.ts"], false).status;
    assert_eq!(run(), RunStatus::Success);
    fx.write("src/target.ts", "BAD\n");
    fx.git(&["add", "src/target.ts"]);
    fx.write("src/target.ts", "good\n");
    assert_eq!(run(), RunStatus::TaskFailed);
}

/// `[slug]` can be a name or a set of letters. Which one it is must not depend on what is on disk,
/// because a staged file can be deleted there.
#[test]
fn a_name_with_brackets_counts_while_it_is_missing_on_disk() {
    let fx = Fixture::new("brackets");
    let page = "app/[slug]/page.ts";
    fx.write("app/s/page.ts", "x\n");
    fx.write(page, "x\n");
    fx.commit(&["app"]);
    let check = fx.tool("check", "! grep -q BAD 'app/[slug]/page.ts'");
    let run = |text: &str| {
        fx.write(page, text);
        fx.git(&["add", "app"]);
        fs::remove_file(fx.root.join(page)).unwrap();
        run_with_inputs(&fx, &check, &[page], false).status
    };
    assert_eq!(run("good\n"), RunStatus::Success);
    assert_eq!(run("BAD\n"), RunStatus::TaskFailed);
}

/// With `--check`, the run fails because of the change, and nothing tells which rule made it.
#[test]
fn a_check_that_changes_a_file_is_not_remembered() {
    let fx = Fixture::new("impure-check");
    // Every run writes something else.
    let check = fx.tool(
        "check",
        "cat ../outside/check.runs > other.md; git add other.md",
    );
    let fails = fx.tool("fails", "sleep 0.2; exit 1");
    let options = fx
        .options()
        .with_cache(CacheMode::default())
        .with_change_policy(ChangePolicy::FailOnAny);
    let rule = || check_rule("*.txt", &check, &["a.txt"]);
    // Without `fail_on_changes`, it passes, and also with it alone, because it stages the change.
    for (change_policy, backup) in [
        (ChangePolicy::Stage, BackupMode::StashAndRevert),
        (ChangePolicy::FailOnUnstaged, BackupMode::StashAndRevert),
        (ChangePolicy::FailOnUnstaged, BackupMode::None),
    ] {
        let lenient = options
            .clone()
            .with_change_policy(change_policy)
            .with_backup(backup);
        let outcome = run_rules(&lenient, vec![rule()]);
        assert_eq!(outcome.status, RunStatus::Success);
    }
    // This run fails because of another rule, which is gone in the next one.
    let first = run_rules(&options, vec![rule(), lint_staged_rule("*.txt", &fails)]);
    assert_eq!(first.status, RunStatus::TaskFailed);
    for _ in 0..2 {
        let outcome = run_rules(&options, vec![rule()]);
        assert_eq!(outcome.status, RunStatus::FailedOnChanges);
    }
}

/// A rule can write to a file whose unstaged edits are hidden, and the next rule reads it.
#[test]
fn a_change_to_a_hidden_file_reaches_the_rules_without_inputs() {
    let fx = Fixture::new("hidden-change");
    let bad = fx.outside.join("bad");
    fx.write("a.txt", "good\n2\n3\n4\n");
    fx.git(&["add", "a.txt"]);
    fx.write("a.txt", "good\n2\n3\n4\nunstaged\n");
    // Fails at first, so it is not remembered.
    let generate = fx.tool(
        "generate",
        &format!(
            "test -e '{}' || exit 1; sed s/good/BAD/ a.txt > ../outside/t && cat ../outside/t > a.txt",
            shell_path(&bad)
        ),
    );
    let check = fx.tool("check", "! grep -q BAD a.txt");
    let list = [("a.*", generate.as_str()), ("*.txt", check.as_str())];
    let options = fx
        .options()
        .with_concurrency(1)
        .with_continue_on_error(true);
    assert_eq!(run_with(&options, &list).status, RunStatus::TaskFailed);
    fs::write(&bad, "").unwrap();
    assert_eq!(run_with(&options, &list).status, RunStatus::TaskFailed);
    assert_eq!(fx.runs("check"), 2);
}

/// Nothing says that the generator writes an input of the check, so the check is decided last.
#[test]
fn a_skipped_check_runs_after_all_when_a_generator_changes_its_inputs() {
    let fx = Fixture::new("generator-check");
    // A check is not remembered when its input changes meanwhile, so this only writes when it has to.
    let generate = fx.tool(
        "generate",
        "sleep 0.1; cmp -s a.txt other.md || cat a.txt > other.md",
    );
    let check = fx.tool("check", "! grep -q BAD other.md");
    let rules = StaticRules::new(vec![
        StaticRule {
            access: Some(Access::Reads),
            inputs: vec!["other.md".into()],
            ..lint_staged_rule("*.log", &check)
        },
        StaticRule {
            access: Some(Access::Writes),
            ..lint_staged_rule("*.txt", &generate)
        },
    ]);
    let options = fx.options().with_cache(CacheMode::default());
    let run = || staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    fx.write("x.log", "x\n");
    fx.git(&["add", "x.log"]);
    run();
    run();
    assert_eq!(cached(&run()), [true, false]);
    let before = fx.runs("generate");
    fx.write("a.txt", "BAD\n");
    fx.git(&["add", "a.txt"]);
    assert_eq!(run().status, RunStatus::TaskFailed);
    assert_eq!(fx.git(&["show", ":other.md"]), "staged\n", "rolled back");
    // A generator that appends would do so twice.
    assert_eq!(fx.runs("generate"), before + 1);
}

#[test]
fn inputs_that_cannot_be_trusted_run_the_rule_every_time() {
    let twice = |fx: &Fixture, inputs: &[&str]| {
        let check = fx.tool("check", "");
        for _ in 0..2 {
            run_with_inputs(fx, &check, inputs, false);
        }
        fx.runs("check")
    };
    let fx = Fixture::new("typo");
    assert_eq!(twice(&fx, &["scr/**/*.ts"]), 2, "a pattern with a typo");

    for (inputs, expected) in [(["vendor/**/*.ts"], 2), (["*.md"], 1), (["src/**"], 1)] {
        let fx = Fixture::new("nested");
        fx.write("src/a.ts", "a\n");
        let vendor = fx.root.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        git(&vendor, &["init", "-q"]);
        fx.write("vendor/file.ts", "x\n");
        assert_eq!(twice(&fx, &inputs), expected, "{inputs:?}");
    }

    // A failure is never remembered, and removes an earlier pass.
    let fx = Fixture::new("inputs-failure");
    let broken = fx.outside.join("broken");
    let check = fx.tool("check", &format!("! test -e '{}'", shell_path(&broken)));
    let run = |options: RunOptions| {
        let rule = StaticRule {
            access: Some(Access::Reads),
            inputs: vec!["other.md".into()],
            ..lint_staged_rule("*.txt", &check)
        };
        let rules = StaticRules::new(vec![rule]);
        staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status
    };
    let with = |cache| fx.options().with_cache(cache);
    assert_eq!(run(with(CacheMode::Inputs)), RunStatus::Success);
    fs::write(&broken, "").unwrap();
    assert_eq!(run(with(CacheMode::Inputs)), RunStatus::Success);
    assert_eq!(run(with(CacheMode::Off)), RunStatus::TaskFailed);
    assert_eq!(run(with(CacheMode::Inputs)), RunStatus::TaskFailed);
}

/// The digest is about what the rule sees: the staged content, not the unstaged edits.
#[test]
fn inputs_with_hidden_edits_are_compared_as_the_rule_sees_them() {
    let fx = Fixture::new("inputs-hidden");
    fx.write("a.txt", "good\n");
    fx.git(&["add", "a.txt"]);
    let check = fx.tool("check", "! grep -q BAD a.txt");
    let run = || run_with_inputs(&fx, &check, &["*.txt"], false).status;
    assert_eq!(run(), RunStatus::Success);
    // Staged BAD, and an unstaged edit that takes it out again: the disk looks like before.
    fx.write("a.txt", "BAD\n");
    fx.git(&["add", "a.txt"]);
    fx.write("a.txt", "good\n");
    assert_eq!(run(), RunStatus::TaskFailed);

    fx.git(&["add", "a.txt"]);
    fx.write("a.txt", "good\nBAD\n");
    assert_eq!(run(), RunStatus::Success);
    assert_eq!(fx.runs("check"), 2, "the staged content passed before");
}

/// The fixer runs first, so the check is decided by what the fixer leaves.
#[test]
fn a_check_with_inputs_is_decided_after_its_fixers() {
    let fx = Fixture::new("inputs-after-fix");
    let fix = fx.tool(
        "fix",
        r#"for f in "$@"; do sed 's/raw/fixed/' "$f" > "$f.new" && mv "$f.new" "$f"; done"#,
    );
    let check = fx.tool("check", "grep -q fixed a.txt");
    let rules = StaticRules::new(vec![
        StaticRule {
            access: Some(Access::Reads),
            inputs: vec!["*.txt".into()],
            ..lint_staged_rule("*.txt", &check)
        },
        StaticRule {
            access: Some(Access::Writes),
            ..lint_staged_rule("*.txt", &fix)
        },
    ]);
    let options = fx.options().with_cache(CacheMode::default());
    let run = || {
        fx.write("a.txt", "raw\n");
        fx.git(&["add", "a.txt"]);
        staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap()
    };
    assert_eq!(cached(&run()), [false, false]);
    let second = run();
    assert_eq!(second.status, RunStatus::Success);
    assert_eq!(
        cached(&second),
        [true, false],
        "the fixer leaves the content that passed"
    );
    assert_eq!(fx.git(&["show", ":a.txt"]), "fixed\n");
}

/// The rule sees the staged version of an input that it does not match itself. What is on disk before
/// the run can look like the last time.
#[test]
fn an_input_with_another_staged_version_counts() {
    type Unstage = fn(&Fixture);
    let cases: [(&str, Unstage); 2] = [
        ("src/keep.ts", |fx| fx.write("src/keep.ts", "good\n")),
        ("src/new.ts", |fx| {
            fs::remove_file(fx.root.join("src/new.ts")).unwrap();
        }),
    ];
    for (file, unstage) in cases {
        let fx = Fixture::new("inputs-staged");
        fx.write("src/keep.ts", "good\n");
        fx.commit(&["src"]);
        let check = fx.tool("check", "! grep -rq BAD src");
        let run = || run_with_inputs(&fx, &check, &["src"], false).status;
        assert_eq!(run(), RunStatus::Success);
        fx.write(file, "BAD\n");
        fx.git(&["add", file]);
        unstage(&fx);
        assert_eq!(run(), RunStatus::TaskFailed, "{file}");
    }
}

/// The check passed before with what is on disk when its turn comes, and then its input changes.
#[test]
fn a_check_whose_turn_comes_early_is_decided_last_too() {
    let fx = Fixture::new("early-turn");
    fx.write("other.md", "good\n");
    let generate = fx.tool("generate", "sleep 0.2; echo BAD > other.md");
    let check = fx.tool("check", "! grep -q BAD other.md");
    let options = fx.options().with_cache(CacheMode::default());
    let checks = || check_rule("*.txt", &check, &["other.md"]);
    assert_eq!(
        run_rules(&options, vec![checks()]).status,
        RunStatus::Success
    );
    // Hidden edits keep the check from being decided before the run.
    fx.git(&["add", "other.md"]);
    fx.write("other.md", "good\nunstaged\n");
    // The generator matches another file, so the check does not wait for it.
    fx.write("x.log", "x\n");
    fx.git(&["add", "x.log"]);
    let outcome = run_rules(&options, vec![checks(), fix_rule("*.log", &generate)]);
    assert_eq!(outcome.status, RunStatus::TaskFailed);
}

/// With the names of the files, the same content is not enough.
#[test]
fn a_rule_that_gets_file_names_depends_on_them() {
    let fx = Fixture::new("inputs-names");
    fx.write("b.txt", "base\n");
    fx.git(&["add", "b.txt"]);
    for (pass_files, expected) in [(false, 1), (true, 2)] {
        let check = fx.tool(&format!("check-{pass_files}"), "");
        fx.git(&["add", "a.txt", "b.txt"]);
        run_with_inputs(&fx, &check, &["*.txt"], pass_files);
        fx.git(&["rm", "-q", "--cached", "b.txt"]);
        run_with_inputs(&fx, &check, &["*.txt"], pass_files);
        assert_eq!(fx.runs(&format!("check-{pass_files}")), expected);
    }
}

/// Multiple rules declaring overlapping `inputs` share one listing/hash snapshot in quiescent
/// phases, yet still invalidate cleanly when a writer mutates a shared input.
#[test]
fn multiple_inputs_rules_share_snapshot_and_invalidate_after_writer() {
    let fx = Fixture::new("multi-inputs");
    fx.write("shared.json", "good\n");
    fx.write("b.txt", "ok\n");
    fx.commit(&["shared.json", "b.txt"]);
    fx.write("a.txt", "staged\n");
    fx.git(&["add", "a.txt"]);

    let check1 = fx.tool("check1", "! grep -q BAD shared.json");
    let check2 = fx.tool("check2", "! grep -q BAD shared.json");
    let check3 = fx.tool("check3", "! grep -q BAD shared.json");
    let options = fx.options().with_cache(CacheMode::default());
    let make_checks = || {
        vec![
            check_rule("*.txt", &check1, &["shared.json", "*.txt"]),
            check_rule("*.txt", &check2, &["shared.json", "*.txt"]),
            check_rule("*.txt", &check3, &["shared.json", "*.txt"]),
        ]
    };

    // First run executes all 3 checks and remembers them.
    assert_eq!(
        run_rules(&options, make_checks()).status,
        RunStatus::Success
    );
    assert_eq!(
        (fx.runs("check1"), fx.runs("check2"), fx.runs("check3")),
        (1, 1, 1)
    );

    // Second run skips all 3 checks via the shared inputs snapshot.
    assert_eq!(
        run_rules(&options, make_checks()).status,
        RunStatus::Success
    );
    assert_eq!(
        (fx.runs("check1"), fx.runs("check2"), fx.runs("check3")),
        (1, 1, 1)
    );

    // A writer modifying the shared input invalidates the shared snapshot so the late checks run
    // against the updated file and catch the regression.
    let writer = fx.tool("writer", "echo BAD > shared.json");
    fx.write("trigger.log", "go\n");
    fx.git(&["add", "trigger.log"]);
    let mut rules_with_writer = make_checks();
    rules_with_writer.push(fix_rule("*.log", &writer));
    assert_eq!(
        run_rules(&options, rules_with_writer).status,
        RunStatus::TaskFailed
    );
    assert!(fx.runs("check1") >= 2 || fx.runs("check2") >= 2 || fx.runs("check3") >= 2);
}

#[test]
fn check_without_digest_invalidates_shared_snapshot_for_following_check() {
    let fx = Fixture::new("no-digest-invalidation");
    fx.write("src/ok.ts", "export const ok = 1;\n");
    fx.commit(&["src/ok.ts"]);
    // Partially staged file keeps `check2` from being pre-cached in the plan before hiding.
    fx.write("src/ok.ts", "export const ok = 2;\n");
    fx.git(&["add", "src/ok.ts"]);
    fx.write("src/ok.ts", "export const ok = 3;\n");

    let check2 = fx.tool("check2", "! test -f src/bad.ts");
    let options = fx
        .options()
        .with_cache(CacheMode::default())
        .with_concurrency(1);

    // Warm `check2` on the staged state (without `src/bad.ts`).
    assert_eq!(
        run_rules(
            &options,
            vec![check_rule("src/*.ts", &check2, &["src/**/*.ts"])]
        )
        .status,
        RunStatus::Success
    );
    assert_eq!(fx.runs("check2"), 1);

    // Now run a first check whose `inputs` matches nothing (triggers `NoDigest::Because` after
    // capturing the shared `RepoListing`) and creates a new untracked `src/bad.ts` while running.
    // The second check must NOT reuse the stale pre-task listing and skip.
    let mutator_check = fx.tool("mutator-check", "echo bad > src/bad.ts");
    let rules = vec![
        check_rule("src/*.ts", &mutator_check, &["does-not-exist/**/*.none"]),
        check_rule("src/*.ts", &check2, &["src/**/*.ts"]),
    ];
    assert_eq!(run_rules(&options, rules).status, RunStatus::TaskFailed);
    assert_eq!(fx.runs("mutator-check"), 1);
    assert_eq!(
        fx.runs("check2"),
        2,
        "second check must re-list after first check without digest ran"
    );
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
                #[cfg(unix)]
                let mode = fs::metadata(&path).unwrap().permissions().mode();
                #[cfg(not(unix))]
                let mode = 0;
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
        // Starting a process takes much longer on Windows.
        .unwrap_or(if cfg!(windows) { 20 } else { 60 });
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
                shell_path(&scratch)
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
                0 => options.hide = HideMode::Unstaged,
                1 => options.hide = HideMode::All,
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
            let mut without_opts = options.with_cache(CacheMode::default());
            without_opts.cwd = copy.clone();
            let without = run_with(&without_opts, &list);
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
    let enough = if cfg!(windows) { 5 } else { 15 };
    assert!(skipped >= enough, "only {skipped} skips");
    assert!(failed >= enough, "only {failed} failures");
}

/// Concurrent multi-rule DAG + `inputs` stress test: mixes overlapping fixers (which must serialize
/// in declaration order), dependent `Reads` checks, independent `Reads` checks, undeclared side
/// effects, and failing tasks under `concurrency = 4` + `CacheMode::Inputs`, comparing every step
/// against a serial `CacheMode::Off` reference copy.
#[test]
fn concurrent_dag_and_inputs_stress_matches_serial_no_cache() {
    let fx = Fixture::new("dag-inputs-stress");
    fx.write("a.ts", "clean\n");
    fx.write("b.ts", "clean\n");
    fx.write("shared.cfg", "ok\n");
    fx.write("trigger.log", "idle\n");
    fx.commit(&["a.ts", "b.ts", "shared.cfg", "trigger.log"]);

    let scratch1 = shell_path(&fx.outside.join("s1"));
    let scratch2 = shell_path(&fx.outside.join("s2"));
    let fix1 = fx.tool(
        "fix1",
        &format!(
            r#"for f in "$@"; do sed 's/STAGE1/STAGE2/g' "$f" > '{scratch1}' && cat '{scratch1}' > "$f"; done"#
        ),
    );
    let fix2 = fx.tool(
        "fix2",
        &format!(
            r#"for f in "$@"; do sed 's/STAGE2/DONE/g' "$f" > '{scratch2}' && cat '{scratch2}' > "$f"; done"#
        ),
    );
    let check_ts = fx.tool(
        "check_ts",
        r"if grep -qE 'BAD|STAGE1|STAGE2' a.ts b.ts || grep -q BROKEN shared.cfg; then exit 1; fi",
    );
    let check_cfg = fx.tool(
        "check_cfg",
        r"if grep -q BROKEN shared.cfg; then exit 1; fi",
    );
    let side_effect = fx.tool("side_effect", r"echo BROKEN > shared.cfg");

    let make_rules = |with_side_effect: bool| {
        let mut rules = Vec::new();
        if with_side_effect {
            // Declared first with no declared file overlap with `check_ts` / `check_cfg`: serial
            // runs execute it before the checks, while cached concurrent runs rely on
            // `is_last_round` deferral to re-verify `shared.cfg` after it finishes.
            rules.push(fix_rule("*.log", &side_effect));
        }
        rules.extend([
            fix_rule("*.ts", &fix1),
            fix_rule("*.ts", &fix2),
            check_rule("*.ts", &check_ts, &["*.ts", "shared.cfg"]),
            check_rule("*.cfg", &check_cfg, &["shared.cfg"]),
        ]);
        rules
    };

    let run_and_compare = |step_name: &str, with_side_effect: bool, hide: HideMode| {
        let copy = fx.root.with_file_name("dag-copy");
        let _ = fs::remove_dir_all(&copy);
        let status = Command::new("cp")
            .arg("-Rp")
            .args([&fx.root, &copy])
            .status()
            .unwrap();
        assert!(status.success(), "{step_name}: cp failed");

        let cached_opts = RunOptions::new(&fx.root)
            .with_cache(CacheMode::Inputs)
            .with_concurrency(4)
            .with_hide(hide);
        let serial_opts = RunOptions::new(&copy)
            .with_cache(CacheMode::Off)
            .with_concurrency(1)
            .with_hide(hide);

        let with_cache = run_rules(&cached_opts, make_rules(with_side_effect));
        let without_cache = run_rules(&serial_opts, make_rules(with_side_effect));
        assert_eq!(with_cache.status, without_cache.status, "{step_name}");
        assert_eq!(
            fx.git(&["ls-files", "-s"]),
            git(&copy, &["ls-files", "-s"]),
            "{step_name}: index mismatch"
        );
        assert_eq!(
            worktree(&fx.root),
            worktree(&copy),
            "{step_name}: worktree mismatch"
        );
        with_cache
    };

    // 1. Cold run: two chained fixers transform STAGE1 -> STAGE2 -> DONE before `check_ts` runs,
    //    while `check_cfg` checks the staged `shared.cfg` concurrently.
    fx.write("a.ts", "STAGE1\n");
    fx.write("b.ts", "STAGE1\n");
    fx.write("shared.cfg", "ok-v1\n");
    fx.git(&["add", "a.ts", "b.ts", "shared.cfg"]);
    let out = run_and_compare("cold-chain", false, HideMode::PartiallyStaged);
    assert_eq!(out.status, RunStatus::Success);
    assert_eq!(fx.git(&["show", ":a.ts"]), "DONE\n");
    assert_eq!(fx.git(&["show", ":b.ts"]), "DONE\n");
    assert_eq!(cached(&out), [false, false, false, false]);

    // 2. Warm retry with no edits: both `Reads` checks skip via the shared inputs snapshot
    //    (`fix1` and `fix2` still run because fixers are never skipped under `CacheMode::Inputs`).
    let out = run_and_compare("warm-retry", false, HideMode::PartiallyStaged);
    assert_eq!(out.status, RunStatus::Success);
    assert_eq!(
        cached(&out),
        [false, false, true, true],
        "warm retry should skip both checks while running fixers"
    );

    // 3. Partially staged edit on `a.ts` plus unstaged edit: fixers & checks see staged only.
    fx.write("a.ts", "STAGE1\nline2\nline3\nline4\n");
    fx.git(&["add", "a.ts"]);
    fx.write("a.ts", "STAGE1\nline2\nline3\nline4\nunstaged\n");
    let out = run_and_compare("partial-hide", false, HideMode::PartiallyStaged);
    assert_eq!(out.status, RunStatus::Success);
    assert_eq!(
        fs::read_to_string(fx.root.join("a.ts")).unwrap(),
        "DONE\nline2\nline3\nline4\nunstaged\n"
    );

    // 4. Re-warm clean state, then trigger an undeclared side effect writing `BROKEN` to
    //    `shared.cfg`: deferred `is_last_round` recheck must NOT skip `check_cfg` or `check_ts`.
    fx.write("a.ts", "DONE\n");
    fx.write("shared.cfg", "ok-v2\n");
    fx.write("trigger.log", "go\n");
    fx.git(&["add", "a.ts", "shared.cfg", "trigger.log"]);
    let out = run_and_compare("pre-side-effect-warm", false, HideMode::PartiallyStaged);
    assert_eq!(out.status, RunStatus::Success);

    let out = run_and_compare("undeclared-side-effect", true, HideMode::PartiallyStaged);
    assert_eq!(
        out.status,
        RunStatus::TaskFailed,
        "deferred recheck must detect undeclared mutation to shared.cfg"
    );
    // Rollback restored `shared.cfg`.
    assert_eq!(
        fs::read_to_string(fx.root.join("shared.cfg")).unwrap(),
        "ok-v2\n"
    );

    // 5. Failing check on `BAD` content rolls back and does not poison subsequent clean pass.
    fx.write("b.ts", "BAD\n");
    fx.git(&["add", "b.ts"]);
    let out = run_and_compare("bad-content-fail", false, HideMode::All);
    assert_eq!(out.status, RunStatus::TaskFailed);

    fx.write("b.ts", "STAGE1\n");
    fx.git(&["add", "b.ts"]);
    let out = run_and_compare("recover-clean", false, HideMode::All);
    assert_eq!(out.status, RunStatus::Success);
    assert_eq!(fx.git(&["show", ":b.ts"]), "DONE\n");
}

/// Regression test: an impure resolver whose resolved tasks all hit the cache must preserve
/// concurrent saves to unrelated tracked files AND merge concurrent saves to hidden files without
/// staging edits no task made (for both disjoint and full-buffer saves).
#[test]
fn impure_cache_hit_preserves_concurrent_save_and_merges_hidden_edit() {
    struct ImpureCheckResolver {
        cmd: String,
    }

    impl CommandResolver for ImpureCheckResolver {
        fn is_pure(&self) -> bool {
            false
        }

        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let mut task = ResolvedTask::new(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
            );
            task.access = Access::Reads;
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }

    struct ConcurrentSaveSink {
        root: PathBuf,
        partial_save: &'static str,
    }

    impl EventSink for ConcurrentSaveSink {
        fn on_event(&self, event: Event<'_>) {
            match event {
                Event::BackupCreated { .. } => {
                    fs::write(self.root.join("notes.md"), "fresh unsaved note\n").unwrap();
                }
                Event::UnstagedHidden { .. } => {
                    fs::write(self.root.join("partial.ts"), self.partial_save).unwrap();
                }
                _ => {}
            }
        }
    }

    for (label, partial_save) in [
        ("disjoint-edit", "concurrent-l1\nl2\nl3\nl4\nl5\n"),
        (
            "full-buffer-with-unstaged-l5",
            "concurrent-l1\nl2\nl3\nl4\nunstaged-l5\n",
        ),
    ] {
        let fx = Fixture::new(&format!("impure-all-cached-save-{label}"));
        fx.write("a.ts", "v1\n");
        fx.write("notes.md", "original note\n");
        fx.write("partial.ts", "l1\nl2\nl3\nl4\nl5\n");
        fx.commit(&["a.ts", "notes.md", "partial.ts"]);

        fx.write("a.ts", "v2\n");
        fx.write("partial.ts", "staged-l1\nl2\nl3\nl4\nl5\n");
        fx.git(&["add", "a.ts", "partial.ts"]);
        fx.write("partial.ts", "staged-l1\nl2\nl3\nl4\nunstaged-l5\n");

        let check = fx.tool("impure_chk", "true");
        let resolver = ImpureCheckResolver { cmd: check };
        let options = RunOptions::new(&fx.root).with_cache(CacheMode::Inputs);

        // Run 1 warms the `inputs` cache.
        let first =
            staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(first.status, RunStatus::Success, "{label}");
        assert_eq!(fx.runs("impure_chk"), 1, "{label}");

        // Run 2 hits the cache while an unrelated clean file (`notes.md`) and a hidden file
        // (`partial.ts`) are edited concurrently during pre-task callbacks.
        let sink = ConcurrentSaveSink {
            root: fx.root.clone(),
            partial_save,
        };
        let second = staged_core::run(&options, &resolver, &sink, &CancelToken::new()).unwrap();
        assert_eq!(second.status, RunStatus::Success, "{label}");
        assert!(
            second.modified_files.is_empty(),
            "{label}: no task ran so modified_files must be empty"
        );
        assert_eq!(cached(&second), [true], "{label}: check should stay cached");
        assert_eq!(fx.runs("impure_chk"), 1, "{label}: check must not re-run");

        // Concurrent save to `notes.md` MUST survive unstaged and NOT be wiped or staged.
        assert_eq!(
            fs::read_to_string(fx.root.join("notes.md")).unwrap(),
            "fresh unsaved note\n",
            "{label}"
        );
        assert_eq!(fx.git(&["show", ":notes.md"]), "original note\n", "{label}");

        // Concurrent edit to `partial.ts` MUST merge cleanly on disk WITHOUT staging anything
        // into `:partial.ts`.
        assert_eq!(
            fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
            "concurrent-l1\nl2\nl3\nl4\nunstaged-l5\n",
            "{label}"
        );
        assert_eq!(
            fx.git(&["show", ":partial.ts"]),
            "staged-l1\nl2\nl3\nl4\nl5\n",
            "{label}: all-cached run must never stage concurrent or hidden edits"
        );
    }
}

/// Regression test: a conflicting concurrent save on an impure all-cached hit must keep both the
/// newer worktree saves AND recovery info (patch + backup ref) for the hidden edit instead of
/// rolling back and wiping the newer saves.
#[test]
fn impure_cache_hit_conflict_preserves_newer_saves_and_reports_recovery() {
    struct ImpureCheckResolver {
        cmd: String,
    }

    impl CommandResolver for ImpureCheckResolver {
        fn is_pure(&self) -> bool {
            false
        }

        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let mut task = ResolvedTask::new(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
            );
            task.access = Access::Reads;
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }

    struct ConflictingSaveSink {
        root: PathBuf,
    }

    impl EventSink for ConflictingSaveSink {
        fn on_event(&self, event: Event<'_>) {
            match event {
                Event::BackupCreated { .. } => {
                    fs::write(self.root.join("notes.md"), "fresh unsaved note\n").unwrap();
                }
                Event::UnstagedHidden { .. } => {
                    // Overlaps line 5 where the hidden edit wrote `unstaged-l5`.
                    fs::write(
                        self.root.join("partial.ts"),
                        "staged-l1\nl2\nl3\nl4\nconcurrent-l5\n",
                    )
                    .unwrap();
                }
                _ => {}
            }
        }
    }

    let fx = Fixture::new("impure-all-cached-conflict");
    fx.write("a.ts", "v1\n");
    fx.write("notes.md", "original note\n");
    fx.write("partial.ts", "l1\nl2\nl3\nl4\nl5\n");
    fx.commit(&["a.ts", "notes.md", "partial.ts"]);

    fx.write("a.ts", "v2\n");
    fx.write("partial.ts", "staged-l1\nl2\nl3\nl4\nl5\n");
    fx.git(&["add", "a.ts", "partial.ts"]);
    fx.write("partial.ts", "staged-l1\nl2\nl3\nl4\nunstaged-l5\n");

    let check = fx.tool("impure_chk", "true");
    let resolver = ImpureCheckResolver { cmd: check };
    // Default rollback policy (`BackupMode::StashAndRevert`).
    let options = RunOptions::new(&fx.root).with_cache(CacheMode::Inputs);

    let first = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(first.status, RunStatus::Success);
    assert_eq!(fx.runs("impure_chk"), 1);

    let second = staged_core::run(
        &options,
        &resolver,
        &ConflictingSaveSink {
            root: fx.root.clone(),
        },
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(second.status, RunStatus::MergeConflict);
    assert_eq!(fx.runs("impure_chk"), 1, "check must not re-run");

    // Both concurrent saves stay intact on disk, and nothing was staged.
    assert_eq!(
        fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
        "staged-l1\nl2\nl3\nl4\nconcurrent-l5\n"
    );
    assert_eq!(
        fx.git(&["show", ":partial.ts"]),
        "staged-l1\nl2\nl3\nl4\nl5\n"
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("notes.md")).unwrap(),
        "fresh unsaved note\n"
    );
    assert_eq!(fx.git(&["show", ":notes.md"]), "original note\n");

    // Hidden edit (`unstaged-l5`) is preserved in the conflict patch AND backup ref.
    let recovery = second.recovery.expect("conflict must report recovery");
    assert!(!recovery.restored, "newer saves must not be rolled back");
    assert_eq!(recovery.conflicted_files, ["partial.ts"]);
    let patch_path = recovery.patch_path.expect("patch path");
    let patch = fs::read_to_string(&patch_path).unwrap();
    assert!(
        patch.contains("unstaged-l5"),
        "conflict patch must preserve hidden unstaged edit: {patch}"
    );
    let backup = recovery.backup.expect("preserved backup");
    assert!(backup.dir.is_dir());
    let backup_ref = backup.backup_ref.expect("pinned backup ref");
    assert_eq!(
        fx.git(&["for-each-ref", "--format=%(refname)", "refs/staged-backup/"])
            .trim(),
        backup_ref.name
    );
}

/// Regression test: if `CommandResolver::finished(true)` cancels the token and returns `Ok(())` on
/// an impure all-cached run, cancellation is NOT swallowed and restores the backup even under
/// `BackupMode::StashOnly`.
#[test]
fn impure_cache_hit_cancellation_during_finished_respects_pre_task_rollback() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CancelInFinishedImpure {
        cmd: String,
        cancel: CancelToken,
        arm_cancel: AtomicBool,
    }

    impl CommandResolver for CancelInFinishedImpure {
        fn is_pure(&self) -> bool {
            false
        }

        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let mut task = ResolvedTask::new(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
            );
            task.access = Access::Reads;
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }

        fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
            if self.arm_cancel.load(Ordering::Acquire) {
                assert!(succeeded);
                self.cancel.cancel();
            }
            Ok(())
        }
    }

    for backup_mode in [BackupMode::StashAndRevert, BackupMode::StashOnly] {
        let fx = Fixture::new(&format!("impure-cached-cancel-finished-{backup_mode:?}"));
        fx.write("a.ts", "v1\n");
        fx.write("partial.ts", "base\n");
        fx.commit(&["a.ts", "partial.ts"]);

        fx.write("a.ts", "v2\n");
        fx.write("partial.ts", "staged\n");
        fx.git(&["add", "a.ts", "partial.ts"]);
        fx.write("partial.ts", "staged\nunstaged\n");

        let check = fx.tool("impure_fin_chk", "true");
        let cancel = CancelToken::new();
        let resolver = CancelInFinishedImpure {
            cmd: check,
            cancel: cancel.clone(),
            arm_cancel: AtomicBool::new(false),
        };
        let options = RunOptions::new(&fx.root)
            .with_cache(CacheMode::Inputs)
            .with_backup(backup_mode);

        let first = staged_core::run(&options, &resolver, &NoopEventSink, &cancel).unwrap();
        assert_eq!(first.status, RunStatus::Success, "{backup_mode:?}");
        assert_eq!(fx.runs("impure_fin_chk"), 1);

        resolver.arm_cancel.store(true, Ordering::Release);
        let second = staged_core::run(&options, &resolver, &NoopEventSink, &cancel).unwrap();
        assert_eq!(
            second.status,
            RunStatus::Cancelled,
            "{backup_mode:?}: cancel during finished(true) must not be swallowed"
        );
        assert_eq!(fx.runs("impure_fin_chk"), 1);
        assert_eq!(
            fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
            "staged\nunstaged\n",
            "{backup_mode:?}: pre-task cancellation must restore hidden edits"
        );
        assert_eq!(
            fx.git(&["for-each-ref", "refs/staged-backup/"]).trim(),
            "",
            "{backup_mode:?}: backup ref must be cleaned up"
        );
    }
}

/// Regression test: edits made during `BackupCreated` and reverted during `CommandFinished` must
/// not allow a stale planning-phase snapshot hash to remember a pass for invalid content.
#[test]
fn backup_created_and_command_finished_edits_cannot_poison_inputs_cache() {
    struct FlipSink {
        root: PathBuf,
    }

    impl EventSink for FlipSink {
        fn on_event(&self, event: Event<'_>) {
            match event {
                Event::BackupCreated { .. } => {
                    fs::write(self.root.join("a.txt"), "GOOD\n").unwrap();
                }
                Event::CommandFinished { .. } => {
                    fs::write(self.root.join("a.txt"), "BAD\n").unwrap();
                }
                _ => {}
            }
        }
    }

    let fx = Fixture::new("no-stale-plan-hash");
    fx.write("a.txt", "BAD\n");
    fx.git(&["add", "a.txt"]);
    let check = fx.tool("validate", "grep -q GOOD a.txt");
    let rules = StaticRules::new(vec![check_rule("*.txt", &check, &["a.txt"])]);
    let options = RunOptions::new(&fx.root).with_cache(CacheMode::Inputs);

    // Run 1: planning sees BAD, BackupCreated flips to GOOD (so check passes), CommandFinished
    // flips back to BAD. Because execution captures a fresh pre-task digest (GOOD) != post-task
    // digest (BAD), the pass for BAD must NOT be cached.
    let first = staged_core::run(
        &options,
        &rules,
        &FlipSink {
            root: fx.root.clone(),
        },
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(first.status, RunStatus::Success);
    assert_eq!(fx.runs("validate"), 1);

    // Run 2: a.txt is still BAD; it must NOT skip and MUST fail.
    let second = staged_core::run(&options, &rules, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(
        second.status,
        RunStatus::TaskFailed,
        "stale planning hash must not cache a pass for BAD content"
    );
    assert_eq!(fx.runs("validate"), 2);
}

#[test]
fn parent_dir_config_inputs_resolve_inside_and_outside_repo_soundly() {
    struct ParentResolver {
        config_dir: PathBuf,
        inputs: Vec<String>,
    }
    impl CommandResolver for ParentResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let mut task = ResolvedTask::with_access(
                "chk",
                vec![vec![TaskAction::Command(CommandSpec::new("true", vec![]))]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                &self.config_dir,
                self.inputs.clone(),
            )?);
            Ok(vec![task])
        }
    }

    let parent = std::env::temp_dir().join(format!("staged-parent-inputs-{}", std::process::id()));
    let _ = fs::remove_dir_all(&parent);
    let sub = parent.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&sub)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["config", "user.email", "t@e.com"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    run_git(&["config", "core.autocrlf", "false"]);
    fs::write(parent.join("shared.json"), "{\"v\":1}\n").unwrap();
    fs::write(sub.join("a.ts"), "v1\n").unwrap();
    run_git(&["add", "a.ts"]);
    run_git(&["commit", "-m", "init"]);
    fs::write(sub.join("a.ts"), "v2\n").unwrap();
    run_git(&["add", "a.ts"]);

    let options = RunOptions::new(&sub).with_cache(CacheMode::Inputs);
    let resolver = ParentResolver {
        config_dir: parent.clone(),
        inputs: vec!["sub/a.ts".into(), "shared.json".into()],
    };

    // Run 1 misses and caches; Run 2 hits cache.
    let r1 = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(r1.status, RunStatus::Success);
    assert_eq!(cached(&r1), [false]);
    let r2 = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(r2.status, RunStatus::Success);
    assert_eq!(cached(&r2), [true]);

    // Modifying `shared.json` outside `sub` invalidates the cache.
    fs::write(parent.join("shared.json"), "{\"v\":2}\n").unwrap();
    let r3 = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(r3.status, RunStatus::Success);
    assert_eq!(cached(&r3), [false]);

    // `../a.ts` from `parent` refers to `<parent>/../a.ts` (missing), NOT `sub/a.ts`.
    let bad_resolver = ParentResolver {
        config_dir: parent.clone(),
        inputs: vec!["../a.ts".into()],
    };
    let plan = staged_core::plan(&options, &bad_resolver, &CancelToken::new()).unwrap();
    assert!(
        matches!(
            &plan.tasks[0].cache_status,
            staged_core::CacheStatus::Unusable(reason) if reason.contains("matches no file")
        ),
        "unexpected cache_status: {:?}",
        plan.tasks[0].cache_status
    );

    let _ = fs::remove_dir_all(&parent);
}

#[test]
fn impure_cache_hit_enforces_change_policy_on_resolver_mutations_but_allows_pre_resolve_saves() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MutatingImpureResolver {
        cmd: String,
        mutate_other: AtomicBool,
    }
    impl CommandResolver for MutatingImpureResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if self.mutate_other.load(Ordering::Acquire) {
                fs::write(ctx.repo_root.join("other.ts"), "MUTATED_BY_RESOLVER\n").unwrap();
            }
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }
    struct PreResolveSave(PathBuf);
    impl EventSink for PreResolveSave {
        fn on_event(&self, event: Event<'_>) {
            if matches!(event, Event::BackupCreated { .. }) {
                fs::write(self.0.join("notes.md"), "saved-before-resolve\n").unwrap();
            }
        }
    }

    let fx = Fixture::new("impure-cached-check-policy");
    fx.write("a.ts", "v1\n");
    fx.write("other.ts", "clean\n");
    fx.write("notes.md", "original\n");
    fx.commit(&["a.ts", "other.ts", "notes.md"]);
    fx.write("a.ts", "v2\n");
    fx.git(&["add", "a.ts"]);

    let check = fx.tool("impure_policy_chk", "true");
    let resolver = MutatingImpureResolver {
        cmd: check,
        mutate_other: AtomicBool::new(false),
    };
    let options = RunOptions::new(&fx.root)
        .with_cache(CacheMode::Inputs)
        .with_change_policy(ChangePolicy::FailOnAny);

    // Run 1 warms the cache under --check.
    let first = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(first.status, RunStatus::Success);
    assert_eq!(fx.runs("impure_policy_chk"), 1);

    // Run 2 hits cache while the resolver mutates `other.ts`: must fail and roll back `other.ts`.
    resolver.mutate_other.store(true, Ordering::Release);
    let second =
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(second.status, RunStatus::FailedOnChanges);
    assert_eq!(second.modified_files, ["other.ts"]);
    assert_eq!(fx.runs("impure_policy_chk"), 1);
    assert_eq!(
        fs::read_to_string(fx.root.join("other.ts")).unwrap(),
        "clean\n"
    );

    // Run 3: a concurrent save to `notes.md` during `BackupCreated` (before resolve) with a
    // clean resolver must still pass and keep `notes.md` intact.
    resolver.mutate_other.store(false, Ordering::Release);
    let third = staged_core::run(
        &options,
        &resolver,
        &PreResolveSave(fx.root.clone()),
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(third.status, RunStatus::Success);
    assert_eq!(
        fs::read_to_string(fx.root.join("notes.md")).unwrap(),
        "saved-before-resolve\n"
    );
}

#[test]
fn callback_with_inputs_reports_unusable_in_run_and_plan() {
    struct OkCallback;
    impl TaskCallback for OkCallback {
        fn run(&self, _files: &[String], _cancel: &CancelToken) -> CallbackResult {
            CallbackResult {
                success: true,
                output: String::new(),
            }
        }
    }
    struct CallbackWithInputs;
    impl CommandResolver for CallbackWithInputs {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let steps = vec![vec![TaskAction::Callback {
                title: "js-check".into(),
                cwd: None,
                callback: Arc::new(OkCallback),
            }]];
            let mut task =
                ResolvedTask::with_access("cb", steps, vec!["a.txt".to_owned()], Access::Reads);
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.txt".to_owned()],
            )?);
            Ok(vec![task])
        }
    }
    #[derive(Default)]
    struct UnusableSink(Mutex<Vec<String>>);
    impl EventSink for UnusableSink {
        fn on_event(&self, event: Event<'_>) {
            if let Event::InputsUnusable { reason, .. } = event {
                self.0.lock().unwrap().push(reason.to_owned());
            }
        }
    }

    let fx = Fixture::new("callback-inputs-unusable");
    let options = RunOptions::new(&fx.root).with_cache(CacheMode::Inputs);
    let plan = staged_core::plan(&options, &CallbackWithInputs, &CancelToken::new()).unwrap();
    assert!(
        matches!(
            &plan.tasks[0].cache_status,
            staged_core::CacheStatus::Unusable(reason) if reason.contains("callback")
        ),
        "expected Unusable, got {:?}",
        plan.tasks[0].cache_status
    );

    let sink = UnusableSink::default();
    let outcome =
        staged_core::run(&options, &CallbackWithInputs, &sink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(cached(&outcome), [false]);
    assert!(
        sink.0
            .lock()
            .unwrap()
            .iter()
            .any(|reason| reason.contains("callback")),
        "expected Event::InputsUnusable, got {:?}",
        sink.0.lock().unwrap()
    );
}

#[test]
fn impure_cache_hit_fail_on_any_preserves_pre_resolve_saves_on_settle_and_rollback() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ImpureResolver {
        cmd: String,
        mutate_other: AtomicBool,
    }
    impl CommandResolver for ImpureResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if self.mutate_other.load(Ordering::Acquire) {
                fs::write(ctx.repo_root.join("other.ts"), "MUTATED_BY_RESOLVER\n").unwrap();
            }
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }
    struct ConcurrentSaveSink {
        root: PathBuf,
        save_partial: bool,
    }
    impl EventSink for ConcurrentSaveSink {
        fn on_event(&self, event: Event<'_>) {
            match event {
                Event::BackupCreated { .. } => {
                    fs::write(self.root.join("notes.md"), "saved-at-backup\n").unwrap();
                }
                Event::UnstagedHidden { .. } if self.save_partial => {
                    fs::write(
                        self.root.join("partial.ts"),
                        "line1-saved\nline2-staged\nline3\nline4\nline5\n",
                    )
                    .unwrap();
                }
                _ => {}
            }
        }
    }

    let fx = Fixture::new("impure-cached-pre-resolve-saves");
    fx.write("a.ts", "v1\n");
    fx.write("other.ts", "clean\n");
    fx.write("notes.md", "original\n");
    fx.write("partial.ts", "line1\nline2\nline3\nline4\nline5\n");
    fx.commit(&["a.ts", "other.ts", "notes.md", "partial.ts"]);

    fx.write("a.ts", "v2\n");
    fx.write("partial.ts", "line1\nline2-staged\nline3\nline4\nline5\n");
    fx.git(&["add", "a.ts", "partial.ts"]);

    let check = fx.tool("impure_save_chk", "true");
    let resolver = ImpureResolver {
        cmd: check,
        mutate_other: AtomicBool::new(false),
    };
    let options = RunOptions::new(&fx.root)
        .with_cache(CacheMode::Inputs)
        .with_change_policy(ChangePolicy::FailOnAny);

    // Warm the cache under FailOnAny.
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    assert_eq!(fx.runs("impure_save_chk"), 1);

    // Case 1: Save `notes.md` at BackupCreated AND `partial.ts` at UnstagedHidden with a clean
    // impure resolver. Must NOT fail `FailOnAny`, must preserve `notes.md`, and must 3-way merge
    // `partial.ts` with its hidden unstaged edit.
    fx.write(
        "partial.ts",
        "line1\nline2-staged\nline3\nline4\nline5-unstaged\n",
    );
    let sink = ConcurrentSaveSink {
        root: fx.root.clone(),
        save_partial: true,
    };
    let merged = staged_core::run(&options, &resolver, &sink, &CancelToken::new()).unwrap();
    assert_eq!(merged.status, RunStatus::Success);
    assert_eq!(fx.runs("impure_save_chk"), 1);
    assert_eq!(
        fs::read_to_string(fx.root.join("notes.md")).unwrap(),
        "saved-at-backup\n"
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
        "line1-saved\nline2-staged\nline3\nline4\nline5-unstaged\n"
    );
    assert_eq!(
        fx.git(&["diff", "--cached", "--name-only"]).trim(),
        "a.ts\na.txt\npartial.ts"
    );

    // Case 2: Reset `notes.md` and `partial.ts`, then save `notes.md` at BackupCreated while the
    // resolver mutates `other.ts`. Must refuse ONLY `other.ts`, roll back `other.ts` and the
    // index, AND preserve `notes.md`'s pre-resolve save across rollback.
    fx.write("notes.md", "original\n");
    fx.write("partial.ts", "line1\nline2-staged\nline3\nline4\nline5\n");
    resolver.mutate_other.store(true, Ordering::Release);
    let sink_rollback = ConcurrentSaveSink {
        root: fx.root.clone(),
        save_partial: false,
    };
    let failed =
        staged_core::run(&options, &resolver, &sink_rollback, &CancelToken::new()).unwrap();
    assert_eq!(failed.status, RunStatus::FailedOnChanges);
    assert_eq!(failed.modified_files, ["other.ts"]);
    assert_eq!(
        fs::read_to_string(fx.root.join("other.ts")).unwrap(),
        "clean\n",
        "resolver mutation must be rolled back"
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("notes.md")).unwrap(),
        "saved-at-backup\n",
        "pre-resolve save to notes.md must survive rollback"
    );
    assert_eq!(
        fx.git(&["diff", "--cached", "--name-only"]).trim(),
        "a.ts\na.txt\npartial.ts"
    );
}

#[test]
fn impure_cache_hit_catches_resolver_self_staged_edit_under_fail_on_any() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SelfStagingResolver {
        cmd: String,
        stage_other: AtomicBool,
    }
    impl CommandResolver for SelfStagingResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if self.stage_other.load(Ordering::Acquire) {
                fs::write(ctx.repo_root.join("other.ts"), "STAGED_BY_RESOLVER\n").unwrap();
                git(ctx.repo_root, &["add", "other.ts"]);
            }
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }

    for backup_mode in [BackupMode::StashAndRevert, BackupMode::None] {
        let fx = Fixture::new(&format!("impure-self-stage-{backup_mode:?}"));
        fx.write("a.ts", "v1\n");
        fx.write("other.ts", "clean\n");
        fx.commit(&["a.ts", "other.ts"]);
        fx.write("a.ts", "v2\n");
        fx.git(&["add", "a.ts"]);

        let check = fx.tool("self_stage_chk", "true");
        let resolver = SelfStagingResolver {
            cmd: check,
            stage_other: AtomicBool::new(false),
        };
        let options = RunOptions::new(&fx.root)
            .with_cache(CacheMode::Inputs)
            .with_backup(backup_mode)
            .with_change_policy(ChangePolicy::FailOnAny);

        // Warm the cache.
        assert_eq!(
            staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
                .unwrap()
                .status,
            RunStatus::Success
        );
        assert_eq!(fx.runs("self_stage_chk"), 1);

        // Next run hits cache while resolver writes AND stages `other.ts`: FailOnAny must refuse.
        resolver.stage_other.store(true, Ordering::Release);
        let refused =
            staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(
            refused.status,
            RunStatus::FailedOnChanges,
            "{backup_mode:?}: resolver self-staging must fail FailOnAny"
        );
        assert_eq!(refused.modified_files, ["other.ts"]);
        assert_eq!(fx.runs("self_stage_chk"), 1);
        if backup_mode == BackupMode::StashAndRevert {
            assert_eq!(
                fs::read_to_string(fx.root.join("other.ts")).unwrap(),
                "clean\n"
            );
            assert_eq!(
                fx.git(&["diff", "--cached", "--name-only"]).trim(),
                "a.ts\na.txt"
            );
        }
    }

    // FailOnUnstaged still permits self-staged edits.
    let fx = Fixture::new("impure-self-stage-unstaged-policy");
    fx.write("a.ts", "v1\n");
    fx.write("other.ts", "clean\n");
    fx.commit(&["a.ts", "other.ts"]);
    fx.write("a.ts", "v2\n");
    fx.git(&["add", "a.ts"]);
    let check = fx.tool("self_stage_unstaged_chk", "true");
    let resolver = SelfStagingResolver {
        cmd: check,
        stage_other: AtomicBool::new(false),
    };
    let options = RunOptions::new(&fx.root)
        .with_cache(CacheMode::Inputs)
        .with_change_policy(ChangePolicy::FailOnUnstaged);
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    resolver.stage_other.store(true, Ordering::Release);
    let allowed =
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(allowed.status, RunStatus::Success);
}

#[test]
fn late_round_converges_before_task_cached_and_invalidates_after_peer_sink_mutation() {
    struct MutateOnFinished {
        cfg: PathBuf,
        events: Mutex<Vec<String>>,
    }
    impl EventSink for MutateOnFinished {
        fn on_event(&self, event: Event<'_>) {
            match event {
                Event::TaskCached { label, .. } => {
                    self.events.lock().unwrap().push(format!("cached:{label}"));
                    // Mutate `cfg.json` when the first converged `TaskCached` arrives.
                    fs::write(&self.cfg, "BAD\n").unwrap();
                }
                Event::TaskFinished { label, .. } => {
                    self.events
                        .lock()
                        .unwrap()
                        .push(format!("finished:{label}"));
                    if label == "peer" {
                        fs::write(&self.cfg, "BAD\n").unwrap();
                    }
                }
                _ => {}
            }
        }
    }

    let fx = Fixture::new("late-round-sink-mutation");
    fx.write("cfg.json", "good\n");
    fx.commit(&["cfg.json"]);
    let check_a = fx.tool("chk_a", "! grep -q BAD cfg.json");
    let check_b = fx.tool("chk_b", "true");
    let options = RunOptions::new(&fx.root)
        .with_cache(CacheMode::Inputs)
        .with_concurrency(1);

    let rule_a = || {
        let mut r = check_rule("*.txt", &check_a, &["cfg.json"]);
        r.label = "check_a".into();
        r
    };
    let rule_b = || {
        let mut r = check_rule("*.txt", &check_b, &["*.txt"]);
        r.label = "check_b".into();
        r
    };

    // Warm both checks on clean `a.txt` + `cfg.json`.
    assert_eq!(
        run_rules(&options, vec![rule_a(), rule_b()]).status,
        RunStatus::Success
    );
    assert_eq!((fx.runs("chk_a"), fx.runs("chk_b")), (1, 1));

    // Part 1: Partially stage `a.txt` so pre-hide cache check is deferred. With 1 worker, both
    // warm checks defer to `late` and converge BEFORE any `TaskCached` event fires, so `check_a`
    // and `check_b` are reported in declaration order after both decisions are already final.
    fx.write("a.txt", "staged\nunstaged\n");
    let sink_both_warm = MutateOnFinished {
        cfg: fx.root.join("cfg.json"),
        events: Mutex::new(Vec::new()),
    };
    let out1 = staged_core::run(
        &options,
        &StaticRules::new(vec![rule_a(), rule_b()]),
        &sink_both_warm,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(out1.status, RunStatus::Success);
    assert_eq!(
        *sink_both_warm.events.lock().unwrap(),
        vec!["cached:check_a", "cached:check_b"]
    );

    // Part 2: Restore `cfg.json` and pair warm `check_a` with a cold `peer` check whose
    // `TaskFinished` event sink writes `BAD` into `cfg.json`. `check_a` MUST invalidate and
    // re-verify against the updated `cfg.json`, catching `BAD` and failing.
    fx.write("cfg.json", "good\n");
    let peer_cmd = fx.tool("peer_cmd", "true");
    let mut peer_rule = check_rule("*.txt", &peer_cmd, &[]);
    peer_rule.label = "peer".into();
    let sink_peer_mutates = MutateOnFinished {
        cfg: fx.root.join("cfg.json"),
        events: Mutex::new(Vec::new()),
    };
    let out2 = staged_core::run(
        &options,
        &StaticRules::new(vec![rule_a(), peer_rule]),
        &sink_peer_mutates,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(
        out2.status,
        RunStatus::TaskFailed,
        "late check_a must re-read cfg.json after peer's TaskFinished sink mutated it"
    );
    assert_eq!(fx.runs("chk_a"), 2);
}

#[test]
fn missing_intermediate_dir_config_hashes_sibling_outside_repo_not_repo_file() {
    struct MissingIntermediateResolver {
        dir: PathBuf,
        cmd: String,
    }
    impl CommandResolver for MissingIntermediateResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.txt".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                &self.dir,
                vec!["./shared.json".to_owned()],
            )?);
            Ok(vec![task])
        }
    }

    let fx = Fixture::new("missing-intermediate-dir");
    let base = fx.root.parent().unwrap();
    let outside_shared = base.join("shared.json");
    let repo_shared = fx.root.join("shared.json");
    fs::write(&outside_shared, "outside-v1\n").unwrap();
    fs::write(&repo_shared, "repo-v1\n").unwrap();
    fx.commit(&["shared.json"]);

    let check = fx.tool("missing_dir_chk", "true");
    let resolver = MissingIntermediateResolver {
        dir: base.join("missing").join(".."),
        cmd: check,
    };
    let options = RunOptions::new(&fx.root).with_cache(CacheMode::Inputs);

    // Run 1 populates cache against `base/shared.json`.
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    assert_eq!(fx.runs("missing_dir_chk"), 1);

    // Editing the same-named file INSIDE the repository (`repo/shared.json`) must NOT invalidate.
    fs::write(&repo_shared, "repo-v2\n").unwrap();
    fx.commit(&["shared.json"]);
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    assert_eq!(
        fx.runs("missing_dir_chk"),
        1,
        "editing repo/shared.json must not affect outside ./shared.json digest"
    );

    // Editing the actual sibling outside the repository (`base/shared.json`) MUST invalidate.
    fs::write(&outside_shared, "outside-v2\n").unwrap();
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    assert_eq!(
        fx.runs("missing_dir_chk"),
        2,
        "editing sibling base/shared.json must invalidate the cache"
    );
}

#[test]
fn impure_hidden_pre_resolve_save_survives_rollback_conflict_and_cold_check() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ImpureResolver {
        cmd: String,
        mutate_other: AtomicBool,
    }
    impl CommandResolver for ImpureResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if self.mutate_other.load(Ordering::Acquire) {
                fs::write(ctx.repo_root.join("other.ts"), "MUTATED_BY_RESOLVER\n").unwrap();
            }
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }
    struct PartialSaveSink {
        root: PathBuf,
        partial_content: String,
        merge_conflicts: Mutex<Vec<Vec<String>>>,
        rollback_preserved: Mutex<Vec<bool>>,
    }
    impl EventSink for PartialSaveSink {
        fn on_event(&self, event: Event<'_>) {
            match event {
                Event::UnstagedHidden { .. } => {
                    fs::write(self.root.join("partial.ts"), &self.partial_content).unwrap();
                }
                Event::MergeConflict { recovery } => {
                    self.merge_conflicts
                        .lock()
                        .unwrap()
                        .push(recovery.conflicted_files.clone());
                }
                Event::RollbackFinished { preserved_recovery } => {
                    self.rollback_preserved
                        .lock()
                        .unwrap()
                        .push(preserved_recovery);
                }
                _ => {}
            }
        }
    }

    let fx = Fixture::new("impure-hidden-pre-resolve-rollback");
    fx.write("a.ts", "v1\n");
    fx.write("other.ts", "clean\n");
    fx.write("partial.ts", "line1\nline2\nline3\nline4\nline5\n");
    fx.commit(&["a.ts", "other.ts", "partial.ts"]);

    fx.write("a.ts", "v2\n");
    fx.write("partial.ts", "line1\nline2-staged\nline3\nline4\nline5\n");
    fx.git(&["add", "a.ts", "partial.ts"]);
    let orig_index_tree = fx.git(&["write-tree"]).trim().to_owned();

    let check = fx.tool("hidden_save_chk", "true");
    let resolver = ImpureResolver {
        cmd: check,
        mutate_other: AtomicBool::new(false),
    };
    let options = RunOptions::new(&fx.root)
        .with_cache(CacheMode::Inputs)
        .with_change_policy(ChangePolicy::FailOnAny);

    // Case A (Cold check): leave line 5 edit hidden, save line 1 at UnstagedHidden, and run a
    // cold check that leaves `partial.ts` alone. Must NOT refuse `partial.ts`, must NOT stage
    // line 1, and must merge both edits on disk.
    fx.write(
        "partial.ts",
        "line1\nline2-staged\nline3\nline4\nline5-unstaged\n",
    );
    let cold_sink = PartialSaveSink {
        root: fx.root.clone(),
        partial_content: "line1-saved\nline2-staged\nline3\nline4\nline5\n".to_owned(),
        merge_conflicts: Mutex::new(Vec::new()),
        rollback_preserved: Mutex::new(Vec::new()),
    };
    let cold = staged_core::run(&options, &resolver, &cold_sink, &CancelToken::new()).unwrap();
    assert_eq!(cold.status, RunStatus::Success);
    assert!(cold.modified_files.is_empty(), "{:?}", cold.modified_files);
    assert_eq!(fx.runs("hidden_save_chk"), 1);
    assert_eq!(fx.git(&["write-tree"]).trim(), orig_index_tree);
    assert_eq!(
        fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
        "line1-saved\nline2-staged\nline3\nline4\nline5-unstaged\n"
    );

    // Warm the cache cleanly (without concurrent saves) so Cases B and C exercise the warm
    // `AllCached` path where no task runs before rollback.
    fx.write("partial.ts", "line1\nline2-staged\nline3\nline4\nline5\n");
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    let warm_runs = fx.runs("hidden_save_chk");

    // Case B (Warm check + rollback with clean hidden merge): line 5 edit is hidden, line 1 is
    // saved at UnstagedHidden, and resolver mutates ONLY `other.ts`. Rollback must undo `other.ts`
    // and restore the index while merging line 1 + line 5 on `partial.ts`.
    fx.write(
        "partial.ts",
        "line1\nline2-staged\nline3\nline4\nline5-unstaged\n",
    );
    resolver.mutate_other.store(true, Ordering::Release);
    let merge_rollback_sink = PartialSaveSink {
        root: fx.root.clone(),
        partial_content: "line1-saved\nline2-staged\nline3\nline4\nline5\n".to_owned(),
        merge_conflicts: Mutex::new(Vec::new()),
        rollback_preserved: Mutex::new(Vec::new()),
    };
    let rb_clean = staged_core::run(
        &options,
        &resolver,
        &merge_rollback_sink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(rb_clean.status, RunStatus::FailedOnChanges);
    assert_eq!(rb_clean.modified_files, ["other.ts"]);
    assert!(rb_clean.recovery.is_none());
    assert_eq!(fx.runs("hidden_save_chk"), warm_runs);
    assert_eq!(fx.git(&["write-tree"]).trim(), orig_index_tree);
    assert_eq!(
        fs::read_to_string(fx.root.join("other.ts")).unwrap(),
        "clean\n"
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
        "line1-saved\nline2-staged\nline3\nline4\nline5-unstaged\n"
    );

    // Case C (Warm check + rollback with conflicting hidden save): save conflicts with hidden
    // line 5 edit while resolver mutates `other.ts`. Rollback must keep the newer user save on
    // disk, preserve the backup + conflict patch, and report `RecoveryInfo`.
    fx.write(
        "partial.ts",
        "line1\nline2-staged\nline3\nline4\nline5-unstaged\n",
    );
    let conflict_rollback_sink = PartialSaveSink {
        root: fx.root.clone(),
        partial_content: "line1\nline2-staged\nline3\nline4\nline5-newer-save\n".to_owned(),
        merge_conflicts: Mutex::new(Vec::new()),
        rollback_preserved: Mutex::new(Vec::new()),
    };
    let rb_conflict = staged_core::run(
        &options,
        &resolver,
        &conflict_rollback_sink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(rb_conflict.status, RunStatus::FailedOnChanges);
    assert_eq!(rb_conflict.modified_files, ["other.ts"]);
    assert_eq!(fx.runs("hidden_save_chk"), warm_runs);
    assert_eq!(fx.git(&["write-tree"]).trim(), orig_index_tree);
    assert_eq!(
        fs::read_to_string(fx.root.join("other.ts")).unwrap(),
        "clean\n"
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
        "line1\nline2-staged\nline3\nline4\nline5-newer-save\n"
    );
    let recovery = rb_conflict
        .recovery
        .expect("conflicting hidden pre-resolve save must produce RecoveryInfo");
    assert!(!recovery.restored);
    assert_eq!(recovery.conflicted_files, ["partial.ts"]);
    assert!(
        recovery
            .patch_path
            .as_ref()
            .is_some_and(|path| path.is_file()),
        "conflict patch must remain on disk: {recovery:?}"
    );
    assert!(
        recovery.backup.is_some(),
        "backup must be preserved on rollback merge conflict"
    );
    assert_eq!(
        *conflict_rollback_sink.merge_conflicts.lock().unwrap(),
        vec![vec!["partial.ts".to_owned()]]
    );
    assert_eq!(
        *conflict_rollback_sink.rollback_preserved.lock().unwrap(),
        vec![true]
    );
}

#[test]
fn impure_resolver_clobbering_pre_resolve_save_fails_and_restores_saved_bytes() {
    #[derive(Clone, Copy)]
    enum Mutation {
        Overwrite,
        Delete,
        RevertToIndex,
    }
    struct ClobberResolver {
        cmd: String,
        mutation: Mutation,
    }
    impl CommandResolver for ClobberResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let notes = ctx.repo_root.join("notes.md");
            match self.mutation {
                Mutation::Overwrite => fs::write(&notes, "resolver-clobber\n").unwrap(),
                Mutation::Delete => fs::remove_file(&notes).unwrap(),
                Mutation::RevertToIndex => fs::write(&notes, "original\n").unwrap(),
            }
            Ok(vec![ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            )])
        }
    }
    struct SaveNotesSink {
        root: PathBuf,
        on_hidden: bool,
    }
    impl EventSink for SaveNotesSink {
        fn on_event(&self, event: Event<'_>) {
            let should_write = if self.on_hidden {
                matches!(event, Event::UnstagedHidden { .. })
            } else {
                matches!(event, Event::BackupCreated { .. })
            };
            if should_write {
                fs::write(self.root.join("notes.md"), "precious-user-save\n").unwrap();
            }
        }
    }

    for (label, backup, on_hidden, mutation) in [
        (
            "stash-overwrite",
            BackupMode::StashAndRevert,
            false,
            Mutation::Overwrite,
        ),
        (
            "stash-delete",
            BackupMode::StashAndRevert,
            false,
            Mutation::Delete,
        ),
        (
            "stash-revert",
            BackupMode::StashAndRevert,
            false,
            Mutation::RevertToIndex,
        ),
        (
            "no-stash-hidden-revert",
            BackupMode::None,
            true,
            Mutation::RevertToIndex,
        ),
    ] {
        let fx = Fixture::new(&format!("clobber-pre-resolve-{label}"));
        fx.write("a.ts", "v1\n");
        fx.write("notes.md", "original\n");
        fx.write("partial.ts", "p1\np2\n");
        fx.commit(&["a.ts", "notes.md", "partial.ts"]);

        fx.write("a.ts", "v2\n");
        fx.write("partial.ts", "p1-staged\np2\n");
        fx.git(&["add", "a.ts", "partial.ts"]);
        if on_hidden {
            // Leave an unstaged edit on a different file (`partial.ts`) so `UnstagedHidden` fires
            // under `--no-stash`.
            fx.write("partial.ts", "p1-staged\np2-unstaged\n");
        }

        let check = fx.tool(&format!("clobber_{label}"), "true");
        let resolver = ClobberResolver {
            cmd: check,
            mutation,
        };
        let sink = SaveNotesSink {
            root: fx.root.clone(),
            on_hidden,
        };
        let options = RunOptions::new(&fx.root)
            .with_backup(backup)
            .with_change_policy(ChangePolicy::FailOnAny);
        let err = staged_core::run(&options, &resolver, &sink, &CancelToken::new()).expect_err(
            &format!("{label}: resolver clobbering pre-resolve save must fail"),
        );
        assert!(
            matches!(
                err,
                staged_core::EngineError::Resolve(ResolveError::ChangedEdits(ref paths))
                    if paths.contains("notes.md")
            ),
            "{label}: expected ChangedEdits(notes.md), got {err:?}"
        );
        assert_eq!(
            fs::read_to_string(fx.root.join("notes.md")).unwrap(),
            "precious-user-save\n",
            "{label}: user's pre-resolve saved bytes must be restored"
        );
        if on_hidden {
            assert_eq!(
                fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
                "p1-staged\np2-unstaged\n",
                "{label}: hidden partial edit on unrelated file must also be restored"
            );
        }
    }

    // Large (>256 KiB) pre-resolve save spills to a private temp file on disk rather than
    // buffering in RAM, restores byte-for-byte after resolver clobber, and leaves no temp leak.
    {
        struct SaveLargeSink {
            root: PathBuf,
            payload: Vec<u8>,
        }
        impl EventSink for SaveLargeSink {
            fn on_event(&self, event: Event<'_>) {
                if matches!(event, Event::BackupCreated { .. }) {
                    fs::write(self.root.join("notes.md"), &self.payload).unwrap();
                }
            }
        }

        let fx = Fixture::new("clobber-pre-resolve-spilled-large");
        fx.write("a.ts", "v1\n");
        fx.write("notes.md", "small-base\n");
        fx.commit(&["a.ts", "notes.md"]);
        fx.write("a.ts", "v2\n");
        fx.git(&["add", "a.ts"]);

        let large_payload: Vec<u8> = (0usize..(300 * 1024))
            .map(|i| b'A' + u8::try_from(i % 26).unwrap())
            .collect();
        let check = fx.tool("clobber_large", "true");
        let resolver = ClobberResolver {
            cmd: check,
            mutation: Mutation::Overwrite,
        };
        let sink = SaveLargeSink {
            root: fx.root.clone(),
            payload: large_payload.clone(),
        };
        let options = RunOptions::new(&fx.root).with_change_policy(ChangePolicy::FailOnAny);
        let err = staged_core::run(&options, &resolver, &sink, &CancelToken::new())
            .expect_err("resolver clobbering large spilled save must fail");
        assert!(
            matches!(
                err,
                staged_core::EngineError::Resolve(ResolveError::ChangedEdits(ref paths))
                    if paths.contains("notes.md")
            ),
            "{err:?}"
        );
        assert_eq!(
            fs::read(fx.root.join("notes.md")).unwrap(),
            large_payload,
            "spilled large save must be restored byte-for-byte"
        );
        let leftover_spills: Vec<_> = fs::read_dir(fx.root.join(".git"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".staged-save-"))
            .collect();
        assert!(
            leftover_spills.is_empty(),
            "spilled temp files must be cleaned up: {leftover_spills:?}"
        );
    }
}

#[test]
fn rollback_preserves_pre_resolve_gitattributes_and_recreated_deleted_file() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MutateOtherResolver {
        cmd: String,
        mutate_other: AtomicBool,
    }
    impl CommandResolver for MutateOtherResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if self.mutate_other.load(Ordering::Acquire) {
                fs::write(ctx.repo_root.join("other.ts"), "MUTATED\n").unwrap();
            }
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }
    struct SaveAttrsAndDeletedSink {
        root: PathBuf,
        recreated_text: String,
    }
    impl EventSink for SaveAttrsAndDeletedSink {
        fn on_event(&self, event: Event<'_>) {
            if matches!(event, Event::BackupCreated { .. }) {
                fs::write(
                    self.root.join(".gitattributes"),
                    "*.bin binary\n# saved-at-backup\n",
                )
                .unwrap();
                fs::write(self.root.join("removed.txt"), &self.recreated_text).unwrap();
            }
        }
    }

    for (label, recreated_text) in [
        ("new-content", "recreated-new-content\n"),
        ("same-as-index", "original-removed\n"),
    ] {
        let fx = Fixture::new(&format!("rollback-attrs-deleted-{label}"));
        fx.write("a.ts", "v1\n");
        fx.write("other.ts", "clean\n");
        fx.write(".gitattributes", "*.bin binary\n");
        fx.write("removed.txt", "original-removed\n");
        fx.commit(&["a.ts", "other.ts", ".gitattributes", "removed.txt"]);

        fx.write("a.ts", "v2\n");
        fx.git(&["add", "a.ts"]);

        let check = fx.tool(&format!("attrs_del_{label}"), "true");
        let resolver = MutateOtherResolver {
            cmd: check,
            mutate_other: AtomicBool::new(false),
        };
        let options = RunOptions::new(&fx.root)
            .with_cache(CacheMode::Inputs)
            .with_change_policy(ChangePolicy::FailOnAny);

        // Warm cache before deleting `removed.txt` on disk.
        assert_eq!(
            staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
                .unwrap()
                .status,
            RunStatus::Success
        );

        // Delete `removed.txt` only on disk (`worktree_deleted`, not hidden in partial mode).
        fs::remove_file(fx.root.join("removed.txt")).unwrap();
        resolver.mutate_other.store(true, Ordering::Release);
        let sink = SaveAttrsAndDeletedSink {
            root: fx.root.clone(),
            recreated_text: recreated_text.to_owned(),
        };
        let outcome = staged_core::run(&options, &resolver, &sink, &CancelToken::new()).unwrap();
        assert_eq!(outcome.status, RunStatus::FailedOnChanges, "{label}");
        assert_eq!(outcome.modified_files, ["other.ts"], "{label}");
        assert_eq!(
            fs::read_to_string(fx.root.join("other.ts")).unwrap(),
            "clean\n",
            "{label}"
        );
        assert_eq!(
            fs::read_to_string(fx.root.join(".gitattributes")).unwrap(),
            "*.bin binary\n# saved-at-backup\n",
            "{label}: .gitattributes pre-resolve save must not be overwritten early"
        );
        assert_eq!(
            fs::read_to_string(fx.root.join("removed.txt")).unwrap(),
            recreated_text,
            "{label}: recreated worktree_deleted file must not be deleted by rollback"
        );
    }
}

#[test]
fn fail_on_unstaged_impure_resolver_self_staging_hidden_file_merges_both_edits() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StagePartialResolver {
        cmd: String,
        stage_partial: AtomicBool,
    }
    impl CommandResolver for StagePartialResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if self.stage_partial.load(Ordering::Acquire) {
                fs::write(
                    ctx.repo_root.join("partial.ts"),
                    "line1-resolver\nline2-staged\nline3\nline4\nline5\n",
                )
                .unwrap();
                git(ctx.repo_root, &["add", "partial.ts"]);
            }
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }

    let fx = Fixture::new("fail-on-unstaged-self-stage-hidden");
    fx.write("a.ts", "v1\n");
    fx.write("partial.ts", "line1\nline2\nline3\nline4\nline5\n");
    fx.commit(&["a.ts", "partial.ts"]);

    fx.write("a.ts", "v2\n");
    fx.write("partial.ts", "line1\nline2-staged\nline3\nline4\nline5\n");
    fx.git(&["add", "a.ts", "partial.ts"]);

    let check = fx.tool("self_stage_hidden_chk", "true");
    let resolver = StagePartialResolver {
        cmd: check,
        stage_partial: AtomicBool::new(false),
    };
    let options = RunOptions::new(&fx.root)
        .with_cache(CacheMode::Inputs)
        .with_change_policy(ChangePolicy::FailOnUnstaged);

    // Warm the cache on `a.ts`.
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    assert_eq!(fx.runs("self_stage_hidden_chk"), 1);

    // Hide line 5 edit in `partial.ts` and let resolver edit + stage line 1.
    fx.write(
        "partial.ts",
        "line1\nline2-staged\nline3\nline4\nline5-unstaged\n",
    );
    resolver.stage_partial.store(true, Ordering::Release);
    let outcome =
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(outcome.status, RunStatus::Success);
    assert_eq!(fx.runs("self_stage_hidden_chk"), 1);
    assert_eq!(
        fx.git(&["show", ":partial.ts"]),
        "line1-resolver\nline2-staged\nline3\nline4\nline5\n",
        "index must keep the resolver's self-staged line 1 edit"
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("partial.ts")).unwrap(),
        "line1-resolver\nline2-staged\nline3\nline4\nline5-unstaged\n",
        "worktree must merge both resolver's line 1 edit and hidden line 5 edit"
    );
}

#[test]
fn diff_check_with_unrelated_unmerged_conflict_catches_resolver_self_staging() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StageOtherResolver {
        cmd: String,
        stage_other: AtomicBool,
    }
    impl CommandResolver for StageOtherResolver {
        fn is_pure(&self) -> bool {
            false
        }
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            if self.stage_other.load(Ordering::Acquire) {
                fs::write(ctx.repo_root.join("other.ts"), "STAGED_UNDER_CONFLICT\n").unwrap();
                git(ctx.repo_root, &["add", "other.ts"]);
            }
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.ts".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                ctx.cwd,
                vec!["a.ts".to_owned()],
            )?);
            Ok(vec![task])
        }
    }

    let fx = Fixture::new("diff-check-unmerged-self-stage");
    fx.write("a.ts", "v1\n");
    fx.write("other.ts", "clean\n");
    fx.write("conflict.ts", "base\n");
    // Commit `a.txt` (pre-staged by `Fixture::new`) too so `git checkout` and `git merge` run
    // cleanly without complaining about local staged changes.
    fx.commit(&["a.txt", "a.ts", "other.ts", "conflict.ts"]);

    let default_branch = fx.git(&["branch", "--show-current"]).trim().to_owned();
    fx.git(&["checkout", "-b", "side"]);
    fx.write("conflict.ts", "side-version\n");
    fx.commit(&["conflict.ts"]);

    fx.git(&["checkout", &default_branch]);
    fx.write("a.ts", "v2\n");
    fx.write("conflict.ts", "main-version\n");
    fx.commit(&["a.ts", "conflict.ts"]);

    // Produce an unresolved merge conflict on `conflict.ts` while `a.ts` and `other.ts` stay clean.
    let merge = std::process::Command::new("git")
        .current_dir(&fx.root)
        .args(["merge", "side"])
        .output()
        .unwrap();
    assert!(!merge.status.success(), "expected merge conflict");
    assert!(
        !fx.git(&["diff", "--name-only", "--diff-filter=U"])
            .trim()
            .is_empty(),
        "expected unmerged conflict.ts"
    );

    let check = fx.tool("unmerged_diff_chk", "true");
    let resolver = StageOtherResolver {
        cmd: check,
        stage_other: AtomicBool::new(false),
    };
    let options = RunOptions::new(&fx.root)
        .with_selection(staged_core::FileSelection::diff("HEAD~1..HEAD"))
        .with_backup(BackupMode::None)
        .with_hide(HideMode::None)
        .with_cache(CacheMode::Inputs)
        .with_change_policy(ChangePolicy::FailOnAny);

    // Warm run passes despite the unrelated unmerged conflict.
    let warm = staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(warm.status, RunStatus::Success);
    assert_eq!(fx.runs("unmerged_diff_chk"), 1);

    // Impure resolver edits and stages `other.ts`: FailOnAny MUST refuse it even though
    // `git write-tree` fails on the unmerged index.
    resolver.stage_other.store(true, Ordering::Release);
    let refused =
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new()).unwrap();
    assert_eq!(refused.status, RunStatus::FailedOnChanges);
    assert_eq!(refused.modified_files, ["other.ts"]);
    assert_eq!(fx.runs("unmerged_diff_chk"), 1);
}

#[cfg(unix)]
#[test]
fn symlink_prefix_missing_dir_config_hashes_symlink_target_parent_not_lexical_parent() {
    struct DirInputsResolver {
        dir: PathBuf,
        cmd: String,
    }
    impl CommandResolver for DirInputsResolver {
        fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
            let mut task = ResolvedTask::with_access(
                "check",
                vec![vec![TaskAction::Command(
                    CommandSpec::parse_command_string(&self.cmd).unwrap(),
                )]],
                vec!["a.txt".to_owned()],
                Access::Reads,
            );
            task.inputs = Some(staged_core::Inputs::new(
                ctx.repo_root,
                &self.dir,
                vec!["./shared.json".to_owned()],
            )?);
            Ok(vec![task])
        }
    }

    let fx = Fixture::new("symlink-prefix-missing-dir");
    let base = fx.root.parent().unwrap();
    let work = base.join("work");
    let external = base.join("external");
    let external_pkg = external.join("pkg");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&external_pkg).unwrap();
    let wrong_shared = work.join("shared.json");
    let right_shared = external.join("shared.json");
    fs::write(&wrong_shared, "wrong-v1\n").unwrap();
    fs::write(&right_shared, "right-v1\n").unwrap();

    let link = work.join("link");
    std::os::unix::fs::symlink(&external_pkg, &link).unwrap();

    let check = fx.tool("symlink_dir_chk", "true");
    let resolver = DirInputsResolver {
        dir: link.join("..").join("missing").join(".."),
        cmd: check,
    };
    let options = RunOptions::new(&fx.root).with_cache(CacheMode::Inputs);

    // Warm run hashes `/external/shared.json`.
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    assert_eq!(fx.runs("symlink_dir_chk"), 1);

    // Editing `/work/shared.json` (the wrong lexical parent) must NOT invalidate cache.
    fs::write(&wrong_shared, "wrong-v2\n").unwrap();
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    assert_eq!(fx.runs("symlink_dir_chk"), 1);

    // Editing `/external/shared.json` (the real symlink target parent) MUST invalidate cache.
    fs::write(&right_shared, "right-v2\n").unwrap();
    assert_eq!(
        staged_core::run(&options, &resolver, &NoopEventSink, &CancelToken::new())
            .unwrap()
            .status,
        RunStatus::Success
    );
    assert_eq!(fx.runs("symlink_dir_chk"), 2);

    // A broken symlink before `..` declines caching cleanly instead of hashing an arbitrary path.
    let broken_link = work.join("broken");
    std::os::unix::fs::symlink(base.join("nonexistent/pkg"), &broken_link).unwrap();
    let broken_resolver = DirInputsResolver {
        dir: broken_link.join("..").join("missing").join(".."),
        cmd: fx.tool("broken_symlink_chk", "true"),
    };
    for expected_runs in 1..=2 {
        assert_eq!(
            staged_core::run(
                &options,
                &broken_resolver,
                &NoopEventSink,
                &CancelToken::new()
            )
            .unwrap()
            .status,
            RunStatus::Success
        );
        assert_eq!(
            fx.runs("broken_symlink_chk"),
            expected_runs,
            "broken symlink config dir must decline caching"
        );
    }
}
