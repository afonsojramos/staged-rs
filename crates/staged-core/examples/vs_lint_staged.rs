//! Reproducible wall-clock benchmark harness for `staged-core` / `staged`
//! covering the PDF's benchmark scenarios:
//! 1. Zero-match fast exit (e.g., README.md only)
//! 2. 1 fully staged file (no-op task)
//! 3. 10 partially staged files (no-op task)
//!
//! Each runs in a 1,000-file and in a 50,000-file repository, because Git reads and writes its
//! whole index for most steps.
//!
//! Run with:
//! ```text
//! cargo run --release --example vs_lint_staged -p staged-core
//! ```

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use staged_core::{
    CancelToken, CommandSpec, NoopEventSink, RunOptions, RunStatus, StaticRule, StaticRules,
};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_repo(name: &str, file_count: usize) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("staged-bench-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["config", "user.name", "Bench"]);
    git(&dir, &["config", "user.email", "bench@local"]);
    git(&dir, &["config", "commit.gpgsign", "false"]);

    for i in 0..file_count {
        let path = dir.join(source(i));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write(
            path,
            format!(
                "export const line1 = {i};\nexport const line2 = {i};\nexport const line3 = {i};\n"
            ),
        );
    }
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "initial"]);
    dir
}

/// Write a file that looks older than the next `git add`. Git compares file times with its index in
/// whole seconds, and reads every file again that is not older. People edit seconds before they
/// stage, so without this the benchmark would measure mostly that.
fn write(path: impl AsRef<Path>, content: impl AsRef<[u8]>) {
    let mut file = fs::File::create(path).unwrap();
    file.write_all(content.as_ref()).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
}

/// Path of a source file, with 50 files in each directory.
fn source(i: usize) -> String {
    format!("src/dir_{}/file_{i}.ts", i / 50)
}

fn measure<F: FnMut()>(label: &str, iters: usize, mut f: F) {
    // Warmup
    f();
    let mut times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        times.push(t0.elapsed());
    }
    times.sort();
    let median = times[times.len() / 2];
    let min = times[0];
    let avg_nanos =
        u64::try_from(times.iter().map(Duration::as_nanos).sum::<u128>() / iters as u128)
            .unwrap_or(u64::MAX);
    let avg = Duration::from_nanos(avg_nanos);
    println!(
        "{label:<46} median={:>6.2}ms  avg={:>6.2}ms  min={:>6.2}ms  (n={iters})",
        median.as_secs_f64() * 1000.0,
        avg.as_secs_f64() * 1000.0,
        min.as_secs_f64() * 1000.0,
    );
}

fn main() {
    for file_count in [1_000, 50_000] {
        println!("{file_count} files");
        bench(file_count);
    }
}

fn bench(file_count: usize) {
    let noop_rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![CommandSpec::new("true", vec![])],
    )]);

    // Case 1: Zero-match fast exit.
    let dir_zero = setup_repo("zero-match", file_count);
    write(dir_zero.join("README.md"), "# hello\n");
    git(&dir_zero, &["add", "README.md"]);
    let opts_zero = RunOptions {
        cwd: dir_zero.clone(),
        ..RunOptions::default()
    };
    measure("0-match fast exit", 15, || {
        let out =
            staged_core::run(&opts_zero, &noop_rules, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(out.status, RunStatus::NoMatchingTasks);
    });
    let _ = fs::remove_dir_all(&dir_zero);

    // Case 2: 1 fully staged file.
    let dir_one = setup_repo("one-full", file_count);
    write(
        dir_one.join(source(0)),
        "export const line1 = 999;\nexport const line2 = 0;\nexport const line3 = 0;\n",
    );
    git(&dir_one, &["add", &source(0)]);
    let opts_one = RunOptions {
        cwd: dir_one.clone(),
        ..RunOptions::default()
    };
    measure("1 fully staged file", 15, || {
        let out =
            staged_core::run(&opts_one, &noop_rules, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(out.status, RunStatus::Success);
    });
    let _ = fs::remove_dir_all(&dir_one);

    // Case 3: 10 partially staged files.
    let dir_partial = setup_repo("ten-partial", file_count);
    for i in 0..10 {
        let path = dir_partial.join(source(i));
        write(
            &path,
            format!(
                "export const line1 = {i}00;\nexport const line2 = {i};\nexport const line3 = {i};\n"
            ),
        );
        git(&dir_partial, &["add", &source(i)]);
        write(
            &path,
            format!(
                "export const line1 = {i}00;\nexport const line2 = {i};\nexport const line3 = {i}99;\n"
            ),
        );
    }
    let opts_partial = RunOptions {
        cwd: dir_partial.clone(),
        ..RunOptions::default()
    };
    measure("10 partially staged files", 15, || {
        let out = staged_core::run(
            &opts_partial,
            &noop_rules,
            &NoopEventSink,
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(out.status, RunStatus::Success);
    });
    let _ = fs::remove_dir_all(&dir_partial);
}
