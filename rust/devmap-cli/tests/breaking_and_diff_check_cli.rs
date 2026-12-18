//! End-to-end CLI tests for `--strict` exit gating on `devmap breaking-check`
//! and `devmap diff-check`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

struct ScratchRepo {
    root: PathBuf,
    db: PathBuf,
}

impl ScratchRepo {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock must be after epoch")
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "devmap-strict-check-{tag}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp root");
        let db = root.join(".devcouncil/index.sqlite");
        fs::create_dir_all(db.parent().unwrap()).expect("create db dir");

        git(&root, &["init"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Test User"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join(".gitignore"), ".devcouncil/\n").expect("write .gitignore");

        Self { root, db }
    }

    fn commit(&self, msg: &str) -> String {
        git(&self.root, &["add", "-A"]);
        git(&self.root, &["commit", "-m", msg]);
        git(&self.root, &["rev-parse", "HEAD"]).trim().to_string()
    }

    fn build(&self) {
        let out = self.run_devmap(&["--json", "build", self.root.to_str().unwrap()]);
        assert!(
            out.status.success(),
            "devmap build failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_devmap(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_devmap"))
            .current_dir(&self.root)
            .env("DEVMAP_AUTOSPAWN", "0")
            .args(["--progress", "never", "--db"])
            .arg(&self.db)
            .args(args)
            .output()
            .unwrap_or_else(|err| panic!("devmap {args:?} failed to launch: {err}"))
    }
}

impl Drop for ScratchRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("git {args:?} failed to launch: {err}"));
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn parse_single_json(stdout: &[u8]) -> Value {
    let text = std::str::from_utf8(stdout).expect("stdout must be valid utf-8");
    let non_empty_lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "expected exactly one JSON report on stdout, got {} line(s):\n{text}",
        non_empty_lines.len()
    );
    serde_json::from_str(non_empty_lines[0])
        .unwrap_or_else(|err| panic!("stdout is not valid JSON: {err}\nstdout={text}"))
}

#[test]
fn breaking_check_strict_gates_blocking_and_degraded_runs() {
    let repo = ScratchRepo::new("breaking-check");
    fs::create_dir_all(repo.root.join("pkg")).unwrap();

    // Commit 1 (base): lib.py defines compute(a, b) and caller.py calls it.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b):\n    return a + b\n",
    )
    .unwrap();
    fs::write(
        repo.root.join("pkg/caller.py"),
        "from pkg.lib import compute\n\ndef run():\n    return compute(1, 2)\n",
    )
    .unwrap();
    let base_sha = repo.commit("initial");
    repo.build();

    // Commit 2 (clean): body-only change does not break callers.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b):\n    # safe internal refactor\n    total = a + b\n    return total\n",
    )
    .unwrap();
    let clean_sha = repo.commit("clean body change");

    // Clean diff passes under --strict in both JSON and human modes.
    let clean_json_out = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &clean_sha,
        "--strict",
        "--no-cache",
    ]);
    assert!(
        clean_json_out.status.success(),
        "clean diff should exit 0 under --strict --json:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&clean_json_out.stdout),
        String::from_utf8_lossy(&clean_json_out.stderr)
    );
    let clean_report = parse_single_json(&clean_json_out.stdout);
    assert_eq!(clean_report["verdict"], "pass", "report: {clean_report}");
    assert_eq!(clean_report["blocking_count"], 0);
    assert!(
        clean_report["repository"].is_object(),
        "expected repository envelope on clean breaking-check --json: {clean_report}"
    );
    assert!(
        clean_report["repository"]["root"].is_string(),
        "expected repository.root on clean breaking-check --json: {clean_report}"
    );

    let clean_human_out = repo.run_devmap(&[
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &clean_sha,
        "--strict",
        "--no-cache",
    ]);
    assert!(
        clean_human_out.status.success(),
        "clean diff should exit 0 under --strict human mode:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&clean_human_out.stdout),
        String::from_utf8_lossy(&clean_human_out.stderr)
    );

    // Commit 3 (blocking): remove `compute` without updating caller.py.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute_v2(a, b, c):\n    return a + b + c\n",
    )
    .unwrap();
    let breaking_sha = repo.commit("remove compute");

    // Without --strict, blocking diff still exits 0.
    let non_strict_out = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &breaking_sha,
        "--no-cache",
    ]);
    assert!(
        non_strict_out.status.success(),
        "without --strict, breaking-check must exit 0:\nstderr={}",
        String::from_utf8_lossy(&non_strict_out.stderr)
    );
    let non_strict_report = parse_single_json(&non_strict_out.stdout);
    assert_eq!(
        non_strict_report["verdict"], "blocking",
        "expected blocking verdict: {non_strict_report}"
    );
    assert!(
        non_strict_report["blocking_count"].as_u64().unwrap_or(0) >= 1,
        "expected blocking_count >= 1: {non_strict_report}"
    );

    // With --strict --json: exits 1, exactly one valid JSON report on stdout, error on stderr.
    let strict_json_out = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &breaking_sha,
        "--strict",
        "--no-cache",
    ]);
    assert_eq!(
        strict_json_out.status.code(),
        Some(1),
        "expected exit code 1 under --strict --json:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&strict_json_out.stdout),
        String::from_utf8_lossy(&strict_json_out.stderr)
    );
    let strict_report = parse_single_json(&strict_json_out.stdout);
    assert_eq!(strict_report["verdict"], "blocking");
    assert!(
        strict_report["repository"].is_object(),
        "expected repository envelope on strict breaking-check --json: {strict_report}"
    );
    assert!(
        strict_report["repository"]["root"].is_string(),
        "expected repository.root on strict breaking-check --json: {strict_report}"
    );
    let stderr_text = String::from_utf8_lossy(&strict_json_out.stderr);
    assert!(
        stderr_text.contains("breaking-check failed") && stderr_text.contains("blocking"),
        "expected gate error on stderr, got: {stderr_text}"
    );

    // With --strict (human mode): exits 1 and prints gate error.
    let strict_human_out = repo.run_devmap(&[
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &breaking_sha,
        "--strict",
        "--no-cache",
    ]);
    assert_eq!(
        strict_human_out.status.code(),
        Some(1),
        "expected exit code 1 under --strict human mode:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&strict_human_out.stdout),
        String::from_utf8_lossy(&strict_human_out.stderr)
    );
    let human_output = format!(
        "{}\n{}",
        String::from_utf8_lossy(&strict_human_out.stdout),
        String::from_utf8_lossy(&strict_human_out.stderr),
    );
    assert!(
        human_output.contains("breaking-check failed"),
        "expected gate error in human mode output, got: {human_output}"
    );

    // Degraded run (unresolvable base rev): exits 0 without --strict, exits 1 with --strict.
    let degraded_ok = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        "nonexistent-rev-xyz",
        "--head",
        &clean_sha,
        "--no-cache",
    ]);
    assert!(
        degraded_ok.status.success(),
        "degraded run without --strict must exit 0:\nstderr={}",
        String::from_utf8_lossy(&degraded_ok.stderr)
    );
    let degraded_report = parse_single_json(&degraded_ok.stdout);
    assert_eq!(degraded_report["verdict"], "degraded");

    let degraded_strict_json = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        "nonexistent-rev-xyz",
        "--head",
        &clean_sha,
        "--strict",
        "--no-cache",
    ]);
    assert_eq!(
        degraded_strict_json.status.code(),
        Some(1),
        "degraded run with --strict --json must exit 1:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&degraded_strict_json.stdout),
        String::from_utf8_lossy(&degraded_strict_json.stderr)
    );
    let degraded_strict_report = parse_single_json(&degraded_strict_json.stdout);
    assert_eq!(degraded_strict_report["verdict"], "degraded");
    assert!(
        degraded_strict_report["repository"].is_object(),
        "expected repository envelope on degraded strict breaking-check --json: {degraded_strict_report}"
    );
    let deg_stderr = String::from_utf8_lossy(&degraded_strict_json.stderr);
    assert!(
        deg_stderr.contains("breaking-check failed") && deg_stderr.contains("degraded"),
        "expected degraded gate error on stderr, got: {deg_stderr}"
    );

    let degraded_strict_human = repo.run_devmap(&[
        "breaking-check",
        "--base",
        "nonexistent-rev-xyz",
        "--head",
        &clean_sha,
        "--strict",
        "--no-cache",
    ]);
    assert_eq!(
        degraded_strict_human.status.code(),
        Some(1),
        "degraded run with --strict human mode must exit 1:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&degraded_strict_human.stdout),
        String::from_utf8_lossy(&degraded_strict_human.stderr)
    );
}

#[test]
fn diff_check_strict_gates_findings_and_degraded_runs() {
    let repo = ScratchRepo::new("diff-check");
    fs::create_dir_all(repo.root.join("pkg")).unwrap();

    // Commit 1 (base): lib.py defines compute(a, b) and caller.py calls it.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b):\n    return a + b\n",
    )
    .unwrap();
    fs::write(
        repo.root.join("pkg/caller.py"),
        "from pkg.lib import compute\n\ndef run():\n    return compute(1, 2)\n",
    )
    .unwrap();
    let base_sha = repo.commit("initial");
    repo.build();

    // Commit 2 (clean): body-only change does not break callers.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b):\n    # safe internal refactor\n    return a + b\n",
    )
    .unwrap();
    let clean_sha = repo.commit("clean body change");

    // Clean diff passes under --strict in both JSON and human modes.
    let clean_json_out = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &clean_sha,
        "--strict",
    ]);
    assert!(
        clean_json_out.status.success(),
        "clean diff-check should exit 0 under --strict --json:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&clean_json_out.stdout),
        String::from_utf8_lossy(&clean_json_out.stderr)
    );
    let clean_report = parse_single_json(&clean_json_out.stdout);
    assert_eq!(clean_report["complete"], Value::Bool(true));
    assert_eq!(clean_report["findings"].as_array().map(Vec::len), Some(0));
    assert_eq!(clean_report["degraded"].as_array().map(Vec::len), Some(0));

    let clean_human_out = repo.run_devmap(&[
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &clean_sha,
        "--strict",
    ]);
    assert!(
        clean_human_out.status.success(),
        "clean diff-check should exit 0 under --strict human mode:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&clean_human_out.stdout),
        String::from_utf8_lossy(&clean_human_out.stderr)
    );

    // Commit 3 (blocking): remove `compute` without updating caller.py.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute_v2(a, b, c):\n    return a + b + c\n",
    )
    .unwrap();
    let breaking_sha = repo.commit("remove compute");

    // Without --strict, failing diff still exits 0.
    let non_strict_out = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &breaking_sha,
    ]);
    assert!(
        non_strict_out.status.success(),
        "without --strict, diff-check must exit 0:\nstderr={}",
        String::from_utf8_lossy(&non_strict_out.stderr)
    );
    let non_strict_report = parse_single_json(&non_strict_out.stdout);
    assert!(
        !non_strict_report["findings"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "expected breaking findings: {non_strict_report}"
    );

    // With --strict --json: exits 1, exactly one valid JSON report on stdout, error on stderr.
    let strict_json_out = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &breaking_sha,
        "--strict",
    ]);
    assert_eq!(
        strict_json_out.status.code(),
        Some(1),
        "expected exit code 1 under --strict --json:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&strict_json_out.stdout),
        String::from_utf8_lossy(&strict_json_out.stderr)
    );
    let strict_report = parse_single_json(&strict_json_out.stdout);
    assert!(!strict_report["findings"]
        .as_array()
        .unwrap_or(&Vec::new())
        .is_empty());
    let stderr_text = String::from_utf8_lossy(&strict_json_out.stderr);
    assert!(
        stderr_text.contains("diff-check failed"),
        "expected gate error on stderr, got: {stderr_text}"
    );

    // With --strict (human mode): exits 1 and prints gate error.
    let strict_human_out = repo.run_devmap(&[
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &breaking_sha,
        "--strict",
    ]);
    assert_eq!(
        strict_human_out.status.code(),
        Some(1),
        "expected exit code 1 under --strict human mode:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&strict_human_out.stdout),
        String::from_utf8_lossy(&strict_human_out.stderr)
    );
    let human_output = format!(
        "{}\n{}",
        String::from_utf8_lossy(&strict_human_out.stdout),
        String::from_utf8_lossy(&strict_human_out.stderr),
    );
    assert!(
        human_output.contains("diff-check failed"),
        "expected gate error in human mode output, got: {human_output}"
    );

    // Degraded run: modify a file that was never indexed in the store
    // (store is indexed at base_sha, neither added_sha nor modified_sha).
    fs::write(
        repo.root.join("pkg/unindexed.py"),
        "def helper():\n    return 1\n",
    )
    .unwrap();
    let added_sha = repo.commit("add unindexed file");
    fs::write(
        repo.root.join("pkg/unindexed.py"),
        "def helper():\n    return 2\n",
    )
    .unwrap();
    let modified_sha = repo.commit("modify unindexed file");

    let degraded_ok = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &added_sha,
        "--head",
        &modified_sha,
    ]);
    assert!(
        degraded_ok.status.success(),
        "degraded diff-check without --strict must exit 0:\nstderr={}",
        String::from_utf8_lossy(&degraded_ok.stderr)
    );
    let degraded_report = parse_single_json(&degraded_ok.stdout);
    assert_eq!(degraded_report["complete"], Value::Bool(false));
    assert!(
        !degraded_report["degraded"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "expected degraded reason for unindexed file: {degraded_report}"
    );

    let degraded_strict_json = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &added_sha,
        "--head",
        &modified_sha,
        "--strict",
    ]);
    assert_eq!(
        degraded_strict_json.status.code(),
        Some(1),
        "degraded diff-check with --strict --json must exit 1:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&degraded_strict_json.stdout),
        String::from_utf8_lossy(&degraded_strict_json.stderr)
    );
    let degraded_strict_report = parse_single_json(&degraded_strict_json.stdout);
    assert_eq!(degraded_strict_report["complete"], Value::Bool(false));
    let deg_stderr = String::from_utf8_lossy(&degraded_strict_json.stderr);
    assert!(
        deg_stderr.contains("diff-check failed") && deg_stderr.contains("complete=false"),
        "expected degraded gate error on stderr, got: {deg_stderr}"
    );

    let degraded_strict_human = repo.run_devmap(&[
        "diff-check",
        "--since",
        &added_sha,
        "--head",
        &modified_sha,
        "--strict",
    ]);
    assert_eq!(
        degraded_strict_human.status.code(),
        Some(1),
        "degraded diff-check with --strict human mode must exit 1:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&degraded_strict_human.stdout),
        String::from_utf8_lossy(&degraded_strict_human.stderr)
    );
}
