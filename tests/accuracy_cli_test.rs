use std::process::Command;

#[test]
fn accuracy_cli_runs_against_a_pinned_local_repository() {
    let temp = tempfile::tempdir().unwrap();
    let bench_dir = write_local_benchmark_fixture(temp.path(), &["api.py"]);
    let cache_dir = temp.path().join("cache");

    let output = Command::new(env!("CARGO_BIN_EXE_chartcode"))
        .arg("accuracy-bench")
        .arg("--bench-dir")
        .arg(&bench_dir)
        .arg("--cache-dir")
        .arg(&cache_dir)
        .arg("--case")
        .arg("local-timeout")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stdout:\n{}\n\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("local-timeout"));
    assert!(stdout.contains("precision=1.000"));
    assert!(stdout.contains("recall=1.000"));
    assert!(stdout.contains("f1=1.000"));
}

#[test]
fn accuracy_cli_accepts_relative_cache_dir() {
    let temp = tempfile::tempdir().unwrap();
    let bench_dir = write_local_benchmark_fixture(temp.path(), &["api.py"]);

    let output = Command::new(env!("CARGO_BIN_EXE_chartcode"))
        .current_dir(temp.path())
        .arg("accuracy-bench")
        .arg("--bench-dir")
        .arg(&bench_dir)
        .arg("--cache-dir")
        .arg("relative-cache")
        .arg("--case")
        .arg("local-timeout")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stdout:\n{}\n\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("local-timeout"));
    assert!(stdout.contains("precision=1.000"));
}

#[test]
fn accuracy_cli_fails_when_a_case_scores_below_the_minimum() {
    let temp = tempfile::tempdir().unwrap();
    // client.py is not in the fixture repository, so the case finds one of
    // its two expected files: precision 1/1, recall 1/2.
    let bench_dir = write_local_benchmark_fixture(temp.path(), &["api.py", "client.py"]);
    let cache_dir = temp.path().join("cache");

    // Without minimums the benchmark only reports the scores.
    let report_only = accuracy_bench(&bench_dir, &cache_dir, &[]);
    assert!(report_only.status.success(), "{}", describe(&report_only));
    assert!(String::from_utf8_lossy(&report_only.stdout).contains("recall=0.500"));

    let gated = accuracy_bench(
        &bench_dir,
        &cache_dir,
        &["--min-precision", "1", "--min-recall", "1"],
    );
    assert_eq!(gated.status.code(), Some(1), "{}", describe(&gated));
    assert!(String::from_utf8_lossy(&gated.stdout).contains("fn_files=client.py"));
    let stderr = String::from_utf8_lossy(&gated.stderr);
    assert!(
        stderr.contains("local-timeout: recall 0.500 (1/2) is below the minimum 1"),
        "{}",
        stderr
    );
    assert!(!stderr.contains("precision"), "{}", stderr);

    let lenient = accuracy_bench(&bench_dir, &cache_dir, &["--min-recall", "0.5"]);
    assert!(lenient.status.success(), "{}", describe(&lenient));
}

#[test]
fn accuracy_cli_passes_when_every_case_meets_the_minimum() {
    let temp = tempfile::tempdir().unwrap();
    let bench_dir = write_local_benchmark_fixture(temp.path(), &["api.py"]);

    let output = accuracy_bench(
        &bench_dir,
        &temp.path().join("cache"),
        &["--min-precision", "1", "--min-recall", "1"],
    );

    assert!(output.status.success(), "{}", describe(&output));
}

#[test]
fn accuracy_cli_rejects_bad_minimums_before_running() {
    // The options are checked before the suite is loaded, so the directories
    // need not exist.
    let missing = tempfile::tempdir().unwrap().path().join("missing");
    for (args, message) in [
        (
            &["--min-recall", "2"][..],
            "--min-recall must be a number from 0 to 1, not '2'",
        ),
        (&["--min-recal", "1"][..], "Usage: chartcode accuracy-bench"),
        (&["--min-precision"][..], "Usage: chartcode accuracy-bench"),
    ] {
        let output = accuracy_bench(&missing, &missing, args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{:?}: {}",
            args,
            describe(&output)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{:?}: {}",
            args,
            describe(&output)
        );
    }
}

fn accuracy_bench(
    bench_dir: &std::path::Path,
    cache_dir: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_chartcode"))
        .arg("accuracy-bench")
        .arg("--bench-dir")
        .arg(bench_dir)
        .arg("--cache-dir")
        .arg(cache_dir)
        .args(args)
        .output()
        .unwrap()
}

fn describe(output: &std::process::Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn write_local_benchmark_fixture(
    root: &std::path::Path,
    expected_files: &[&str],
) -> std::path::PathBuf {
    let source_repo = root.join("source-repo");
    let bench_dir = root.join("benchmarks");
    let cases_dir = bench_dir.join("cases");

    std::fs::create_dir_all(&source_repo).unwrap();
    std::fs::create_dir_all(&cases_dir).unwrap();

    std::fs::write(
        source_repo.join("models.py"),
        "class TimeoutException(Exception):\n    pass\n",
    )
    .unwrap();
    std::fs::write(
        source_repo.join("api.py"),
        "from models import TimeoutException\n\n\ndef fetch():\n    raise TimeoutException()\n",
    )
    .unwrap();

    run_git(&source_repo, ["init"]);
    run_git(&source_repo, ["add", "."]);
    run_git(
        &source_repo,
        [
            "-c",
            "user.name=Chartcode Tests",
            "-c",
            "user.email=tests@example.com",
            "commit",
            "-m",
            "seed",
        ],
    );

    let commit = run_git_capture(&source_repo, ["rev-parse", "HEAD"]);

    std::fs::write(
        bench_dir.join("repos.toml"),
        format!(
            "[[repositories]]\nname = \"local\"\nurl = \"{}\"\ncommit = \"{}\"\n",
            source_repo.display(),
            commit.trim()
        ),
    )
    .unwrap();
    let expected_files: Vec<String> = expected_files
        .iter()
        .map(|file| format!("\"{}\"", file))
        .collect();
    std::fs::write(
        cases_dir.join("local-timeout.toml"),
        format!(
            "name = \"local-timeout\"\nrepo = \"local\"\nentity = \"TimeoutException\"\nexpected_files = [{}]\n",
            expected_files.join(", ")
        ),
    )
    .unwrap();

    bench_dir
}

fn run_git<const N: usize>(cwd: &std::path::Path, args: [&str; N]) {
    let status = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {:?} failed", args);
}

fn run_git_capture<const N: usize>(cwd: &std::path::Path, args: [&str; N]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
