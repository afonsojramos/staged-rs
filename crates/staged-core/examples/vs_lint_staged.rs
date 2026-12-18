//! Reproducible wall-clock benchmark harness for `staged-core` / `staged`
//! covering the PDF's benchmark scenarios:
//! 1. Zero-match fast exit (e.g., README.md only)
//! 2. 1 fully staged file (no-op task)
//! 3. 10 partially staged files in a 1,000-file repository (no-op task)
//!
//! Run with:
//! ```text
//! cargo run --release --example vs_lint_staged -p staged-core
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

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
        fs::write(
            dir.join(format!("src/file_{i:04}.ts")),
            format!(
                "export const line1 = {i};\nexport const line2 = {i};\nexport const line3 = {i};\n"
            ),
        )
        .unwrap();
    }
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "initial"]);
    dir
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
    let noop_rules = StaticRules::new(vec![StaticRule::new(
        "*.ts",
        vec![CommandSpec::new("true", vec![])],
    )]);

    // Case 1: Zero-match fast exit in 1,000-file repo.
    let dir_zero = setup_repo("zero-match", 1000);
    fs::write(dir_zero.join("README.md"), "# hello\n").unwrap();
    git(&dir_zero, &["add", "README.md"]);
    let opts_zero = RunOptions {
        cwd: dir_zero.clone(),
        ..RunOptions::default()
    };
    measure("0-match fast exit (1k-file repo)", 15, || {
        let out =
            staged_core::run(&opts_zero, &noop_rules, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(out.status, RunStatus::NoMatchingTasks);
    });
    let _ = fs::remove_dir_all(&dir_zero);

    // Case 2: 1 fully staged file in 1,000-file repo.
    let dir_one = setup_repo("one-full", 1000);
    fs::write(
        dir_one.join("src/file_0000.ts"),
        "export const line1 = 999;\nexport const line2 = 0;\nexport const line3 = 0;\n",
    )
    .unwrap();
    git(&dir_one, &["add", "src/file_0000.ts"]);
    let opts_one = RunOptions {
        cwd: dir_one.clone(),
        ..RunOptions::default()
    };
    measure("1 fully staged file (1k-file repo)", 15, || {
        let out =
            staged_core::run(&opts_one, &noop_rules, &NoopEventSink, &CancelToken::new()).unwrap();
        assert_eq!(out.status, RunStatus::Success);
    });
    let _ = fs::remove_dir_all(&dir_one);

    // Case 3: 10 partially staged files in 1,000-file repo.
    let dir_partial = setup_repo("ten-partial", 1000);
    for i in 0..10 {
        let path = dir_partial.join(format!("src/file_{i:04}.ts"));
        fs::write(
            &path,
            format!("export const line1 = {i}00;\nexport const line2 = {i};\nexport const line3 = {i};\n"),
        )
        .unwrap();
        git(&dir_partial, &["add", &format!("src/file_{i:04}.ts")]);
        fs::write(
            &path,
            format!("export const line1 = {i}00;\nexport const line2 = {i};\nexport const line3 = {i}99;\n"),
        )
        .unwrap();
    }
    let opts_partial = RunOptions {
        cwd: dir_partial.clone(),
        ..RunOptions::default()
    };
    measure("10 partially staged files (1k-file repo)", 15, || {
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
