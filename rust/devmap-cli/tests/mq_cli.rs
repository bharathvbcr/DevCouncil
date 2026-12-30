//! End-to-end CLI integration tests for `devmap mq plan`, `devmap mq run --dry-run`,
//! `devmap --json mq run`, and `devmap mq status`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static MQ_CLI_SEQ: AtomicU64 = AtomicU64::new(1);

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {:?} failed", args);
}

fn init_mq_cli_repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-mq-cli-{}-{name}-{}",
        std::process::id(),
        MQ_CLI_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["config", "user.name", "tester"]);
    git(&dir, &["config", "user.email", "tester@example.com"]);
    fs::write(dir.join("base.txt"), "base\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-m", "init"]);

    git(&dir, &["checkout", "-b", "feat-ok"]);
    fs::write(dir.join("ok.txt"), "ok\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-m", "feat ok"]);

    git(&dir, &["checkout", "main"]);
    git(&dir, &["checkout", "-b", "feat-bad"]);
    fs::write(dir.join("bad.txt"), "bad\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-m", "feat bad"]);

    git(&dir, &["checkout", "main"]);
    dir
}

#[test]
fn devmap_mq_plan_and_dry_run_emit_single_line_json_without_mutating_tree_or_leaking_secrets() {
    let repo = init_mq_cli_repo("dry-run");
    let devmap_bin = env!("CARGO_BIN_EXE_devmap");

    // Leave an untracked file to prove caller working tree is never mutated.
    fs::write(repo.join("caller-untouched.tmp"), "stay\n").unwrap();

    // 1. `devmap --json mq plan`
    let plan_out = Command::new(devmap_bin)
        .args([
            "--root",
            &repo.to_string_lossy(),
            "--json",
            "mq",
            "plan",
            "--base",
            "main",
            "feat-ok",
            "feat-bad",
        ])
        .output()
        .expect("run devmap mq plan");
    assert!(
        plan_out.status.success(),
        "devmap mq plan failed: {}",
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan_stdout = String::from_utf8_lossy(&plan_out.stdout);
    assert_eq!(
        plan_stdout.lines().count(),
        1,
        "devmap --json mq plan must emit single-line JSON: {plan_stdout}"
    );
    let plan_json: serde_json::Value =
        serde_json::from_str(plan_stdout.trim()).expect("valid JSON from mq plan");
    assert_eq!(plan_json["batches"].as_array().unwrap().len(), 1);

    // 2. `devmap --json mq run --dry-run --local` with a secret echoed by the failing test
    let fake_secret = "ghp_1234567890abcdef1234567890abcdef1234";
    let test_cmd = format!("if [ -f bad.txt ]; then echo 'secret={fake_secret}' >&2; exit 1; fi");
    let run_out = Command::new(devmap_bin)
        .args([
            "--root",
            &repo.to_string_lossy(),
            "--json",
            "mq",
            "run",
            "--base",
            "main",
            "--dry-run",
            "--local",
            "--target",
            "feat-ok",
            "--target",
            "feat-bad",
            "--test-cmd",
            &test_cmd,
        ])
        .output()
        .expect("run devmap mq run --dry-run");
    assert!(
        run_out.status.success(),
        "devmap mq run --dry-run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    let run_stderr = String::from_utf8_lossy(&run_out.stderr);
    assert_eq!(
        run_stdout.lines().count(),
        1,
        "devmap --json mq run must emit single-line JSON: {run_stdout}"
    );
    assert!(
        !run_stdout.contains(fake_secret),
        "stdout must not leak secret"
    );
    assert!(
        !run_stderr.contains(fake_secret),
        "stderr must not leak secret"
    );

    let run_json: serde_json::Value =
        serde_json::from_str(run_stdout.trim()).expect("valid JSON from mq run");
    assert_eq!(run_json["dry_run"], serde_json::Value::Bool(true));
    assert_eq!(run_json["verified_ids"], serde_json::json!(["feat-ok"]));
    assert_eq!(run_json["failed"].as_array().unwrap().len(), 1);
    assert_eq!(run_json["failed"][0]["item"]["id"], "feat-bad");
    assert!(run_json["landed"].as_array().unwrap().is_empty());
    assert!(run_json["statuses_posted"].as_object().unwrap().is_empty());

    // Working tree must remain completely untouched
    assert!(repo.join("caller-untouched.tmp").exists());
    assert!(!repo.join("ok.txt").exists());
    assert!(!repo.join("bad.txt").exists());

    // 3. `devmap --json mq status` reads persisted `.devmap/mq/state.json`
    let status_out = Command::new(devmap_bin)
        .args(["--root", &repo.to_string_lossy(), "--json", "mq", "status"])
        .output()
        .expect("run devmap mq status");
    assert!(status_out.status.success());
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert_eq!(status_stdout.lines().count(), 1);
    let status_json: serde_json::Value =
        serde_json::from_str(status_stdout.trim()).expect("valid JSON from mq status");
    assert_eq!(status_json["items"].as_array().unwrap().len(), 2);

    let _ = fs::remove_dir_all(&repo);
}
