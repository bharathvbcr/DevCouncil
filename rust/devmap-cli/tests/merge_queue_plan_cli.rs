//! End-to-end CLI tests for `devmap merge-queue-plan`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct ScratchArea(PathBuf);

impl ScratchArea {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "devmap-mq-plan-cli-{label}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create scratch folder");
        Self(root)
    }
}

impl Drop for ScratchArea {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn devmap_merge_queue_plan_cli_ranks_and_partitions_and_handles_degraded() {
    let scratch = ScratchArea::new("e2e");
    let repo = scratch.0.join("repo");
    fs::create_dir_all(repo.join("src")).expect("mkdir src");

    let base_src = "\
pub fn alpha() -> i32 {
    1
}

pub fn beta() -> i32 {
    2
}
";
    fs::write(repo.join("src/shared.rs"), base_src).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);

    let bin = env!("CARGO_BIN_EXE_devmap");
    let root_str = repo.to_str().unwrap();

    let build = Command::new(bin)
        .args(["--root", root_str, "build", "--json"])
        .output()
        .expect("run devmap build");
    assert!(
        build.status.success(),
        "devmap build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // branch-a edits alpha(), branch-b edits beta(), branch-c also edits alpha().
    run_git(&repo, &["checkout", "-b", "branch-a"]);
    fs::write(
        repo.join("src/shared.rs"),
        base_src.replace("    1\n", "    10\n"),
    )
    .unwrap();
    run_git(&repo, &["commit", "-am", "edit alpha"]);

    run_git(&repo, &["checkout", "main"]);
    run_git(&repo, &["checkout", "-b", "branch-b"]);
    fs::write(
        repo.join("src/shared.rs"),
        base_src.replace("    2\n", "    20\n"),
    )
    .unwrap();
    run_git(&repo, &["commit", "-am", "edit beta"]);

    run_git(&repo, &["checkout", "main"]);
    run_git(&repo, &["checkout", "-b", "branch-c"]);
    fs::write(
        repo.join("src/shared.rs"),
        base_src.replace("    1\n", "    99\n"),
    )
    .unwrap();
    run_git(&repo, &["commit", "-am", "also edit alpha"]);
    run_git(&repo, &["checkout", "main"]);

    // 1. Clean pair -> exit 0, single compatible batch.
    let clean = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "branch-a",
            "branch-b",
            "--base-ref",
            "main",
            "--json",
        ])
        .output()
        .expect("run clean merge-queue-plan");
    assert_eq!(
        clean.status.code(),
        Some(0),
        "expected exit 0 for clean plan, stdout={}, stderr={}",
        String::from_utf8_lossy(&clean.stdout),
        String::from_utf8_lossy(&clean.stderr)
    );
    let clean_json: serde_json::Value =
        serde_json::from_slice(&clean.stdout).expect("parse clean json");
    assert_eq!(clean_json["status"], "clean");
    assert_eq!(clean_json["verified"], true);
    assert_eq!(
        clean_json["compatible_batches"].as_array().unwrap().len(),
        1
    );

    // 2. Three branches (branch-a conflicts with branch-c; branch-b is clean) -> exit 1, 2 batches.
    let conflict = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "branch-a",
            "branch-b",
            "branch-c",
            "--base-ref",
            "main",
            "--json",
        ])
        .output()
        .expect("run conflicting merge-queue-plan");
    assert_eq!(
        conflict.status.code(),
        Some(1),
        "expected exit 1 for conflicting plan, stdout={}, stderr={}",
        String::from_utf8_lossy(&conflict.stdout),
        String::from_utf8_lossy(&conflict.stderr)
    );
    let conflict_json: serde_json::Value =
        serde_json::from_slice(&conflict.stdout).expect("parse conflict json");
    assert_eq!(conflict_json["status"], "conflicts");
    assert_eq!(conflict_json["verified"], true);
    assert_eq!(conflict_json["has_conflicts"], true);
    assert_eq!(conflict_json["targets_analyzed"], 3);
    assert_eq!(
        conflict_json["recommended_order"].as_array().unwrap()[0],
        "branch-b"
    );
    assert_eq!(
        conflict_json["compatible_batches"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 3. Degraded (unresolved base ref) -> exit 2, and exit 0 with --allow-degraded.
    let degraded = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "branch-a",
            "branch-b",
            "--base-ref",
            "refs/heads/does-not-exist",
            "--json",
        ])
        .output()
        .expect("run degraded merge-queue-plan");
    assert_eq!(degraded.status.code(), Some(2));
    let degraded_json: serde_json::Value =
        serde_json::from_slice(&degraded.stdout).expect("parse degraded json");
    assert_eq!(degraded_json["status"], "degraded");
    assert_eq!(degraded_json["verified"], false);
    assert!(degraded_json["has_conflicts"].is_null());

    let allowed = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "branch-a",
            "branch-b",
            "--base-ref",
            "refs/heads/does-not-exist",
            "--allow-degraded",
            "--json",
        ])
        .output()
        .expect("run degraded merge-queue-plan --allow-degraded");
    assert_eq!(allowed.status.code(), Some(0));
}
