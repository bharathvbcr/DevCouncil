//! End-to-end CLI tests for `devmap semantic-conflicts`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "devmap-sem-conflicts-cli-{label}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create scratch dir");
        Self(root)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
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
fn devmap_semantic_conflicts_cli_outputs_json_and_exits_0_1_2() {
    let scratch = ScratchDir::new("exit-codes");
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

    // Build index + CSR sidecar.
    let build = Command::new(bin)
        .args(["--root", root_str, "build", "--json"])
        .output()
        .expect("run devmap build");
    assert!(
        build.status.success(),
        "devmap build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Branch A edits alpha(); Branch B edits beta(); Branch C also edits alpha().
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

    // 1. Clean pair -> exit 0, JSON status="clean", verified=true, has_conflicts=false.
    let clean = Command::new(bin)
        .args([
            "--root",
            root_str,
            "semantic-conflicts",
            "branch-a",
            "branch-b",
            "--base-ref",
            "main",
            "--limit",
            "8",
            "--json",
        ])
        .output()
        .expect("run clean semantic-conflicts");
    assert_eq!(
        clean.status.code(),
        Some(0),
        "expected exit 0 for clean pair, stdout={}, stderr={}",
        String::from_utf8_lossy(&clean.stdout),
        String::from_utf8_lossy(&clean.stderr)
    );
    let clean_json: serde_json::Value =
        serde_json::from_slice(&clean.stdout).expect("parse clean json");
    assert_eq!(clean_json["status"], "clean");
    assert_eq!(clean_json["verified"], true);
    assert_eq!(clean_json["has_conflicts"], false);

    // 2. Conflicting pair -> exit 1, JSON status="conflicts", verified=true, has_conflicts=true.
    let conflict = Command::new(bin)
        .args([
            "--root",
            root_str,
            "semantic-conflicts",
            "branch-a",
            "branch-c",
            "--base-ref",
            "main",
            "--json",
        ])
        .output()
        .expect("run conflicting semantic-conflicts");
    assert_eq!(
        conflict.status.code(),
        Some(1),
        "expected exit 1 for conflicting pair, stdout={}, stderr={}",
        String::from_utf8_lossy(&conflict.stdout),
        String::from_utf8_lossy(&conflict.stderr)
    );
    let conflict_json: serde_json::Value =
        serde_json::from_slice(&conflict.stdout).expect("parse conflict json");
    assert_eq!(conflict_json["status"], "conflicts");
    assert_eq!(conflict_json["verified"], true);
    assert_eq!(conflict_json["has_conflicts"], true);

    // 3. Degraded (unresolved base ref) -> exit 2, status="degraded", verified=false, has_conflicts=null.
    let degraded = Command::new(bin)
        .args([
            "--root",
            root_str,
            "semantic-conflicts",
            "branch-a",
            "branch-b",
            "--base-ref",
            "refs/heads/does-not-exist",
            "--json",
        ])
        .output()
        .expect("run degraded semantic-conflicts");
    assert_eq!(
        degraded.status.code(),
        Some(2),
        "expected exit 2 for degraded run, stdout={}, stderr={}",
        String::from_utf8_lossy(&degraded.stdout),
        String::from_utf8_lossy(&degraded.stderr)
    );
    let degraded_json: serde_json::Value =
        serde_json::from_slice(&degraded.stdout).expect("parse degraded json");
    assert_eq!(degraded_json["status"], "degraded");
    assert_eq!(degraded_json["verified"], false);
    assert!(degraded_json["has_conflicts"].is_null());

    // 4. Degraded with --allow-degraded -> exit 0, still reports status="degraded" and has_conflicts=null.
    let allowed = Command::new(bin)
        .args([
            "--root",
            root_str,
            "semantic-conflicts",
            "branch-a",
            "branch-b",
            "--base-ref",
            "refs/heads/does-not-exist",
            "--allow-degraded",
            "--json",
        ])
        .output()
        .expect("run degraded semantic-conflicts --allow-degraded");
    assert_eq!(
        allowed.status.code(),
        Some(0),
        "expected exit 0 with --allow-degraded, stdout={}, stderr={}",
        String::from_utf8_lossy(&allowed.stdout),
        String::from_utf8_lossy(&allowed.stderr)
    );
    let allowed_json: serde_json::Value =
        serde_json::from_slice(&allowed.stdout).expect("parse allow-degraded json");
    assert_eq!(allowed_json["status"], "degraded");
    assert_eq!(allowed_json["verified"], false);
    assert!(allowed_json["has_conflicts"].is_null());
}

#[test]
fn devmap_semantic_conflicts_stacked_worktree_uses_active_head_and_emits_envelope_and_footer() {
    let scratch = ScratchDir::new("stacked-worktree");
    let donor = scratch.0.join("donor");
    fs::create_dir_all(donor.join("src")).expect("mkdir src");

    let base_src = "\
pub fn alpha() -> i32 {
    1
}

pub fn beta() -> i32 {
    2
}
";
    fs::write(donor.join("src/shared.rs"), base_src).unwrap();
    run_git(&donor, &["init", "-b", "main"]);
    run_git(&donor, &["add", "."]);
    run_git(&donor, &["commit", "-m", "init"]);

    let bin = env!("CARGO_BIN_EXE_devmap");
    let donor_str = donor.to_str().unwrap();

    // Build index + CSR sidecar in the donor checkout on `main`.
    let build = Command::new(bin)
        .current_dir(&donor)
        .args(["--root", donor_str, "build", donor_str, "--json"])
        .env("DEVMAP_AUTOSPAWN", "0")
        .output()
        .expect("run devmap build");
    assert!(
        build.status.success(),
        "devmap build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Sibling branch `feature-b` edits alpha(); donor stays on clean `main`.
    run_git(&donor, &["checkout", "-b", "feature-b"]);
    fs::write(
        donor.join("src/shared.rs"),
        base_src.replace("    1\n", "    99\n"),
    )
    .unwrap();
    run_git(&donor, &["commit", "-am", "feature-b edits alpha"]);
    run_git(&donor, &["checkout", "main"]);

    // Create a stacked worktree on `feature-a` and seed a stacked lane.
    run_git(
        &donor,
        &["worktree", "add", "-b", "feature-a", "../lane", "main"],
    );
    let lane = scratch.0.join("lane").canonicalize().expect("lane path");
    let lane_str = lane.to_str().unwrap();

    let seed = Command::new(bin)
        .current_dir(&lane)
        .args(["--root", lane_str, "seed", "--stacked", "--json"])
        .env("DEVMAP_AUTOSPAWN", "0")
        .output()
        .expect("run devmap seed --stacked");
    assert!(
        seed.status.success(),
        "devmap seed --stacked failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let seed_json: serde_json::Value =
        serde_json::from_slice(&seed.stdout).expect("parse seed --stacked json");
    assert_eq!(
        seed_json["mode"], "stacked",
        "expected stacked lane mode: {seed_json}"
    );
    assert!(
        !devmap_extract::paths::store_path(&lane).exists(),
        "stacked lane must not have a standalone devmap.sqlite"
    );

    // Edit alpha() in the stacked worktree and commit on `feature-a` so lane HEAD
    // conflicts with `feature-b` while donor HEAD (`main`) does not.
    fs::write(
        lane.join("src/shared.rs"),
        base_src.replace("    1\n", "    10\n"),
    )
    .unwrap();
    run_git(&lane, &["commit", "-am", "feature-a edits alpha"]);

    let sync = Command::new(bin)
        .args(["--root", lane_str, "seed", "--sync-delta", "--json"])
        .env("DEVMAP_AUTOSPAWN", "0")
        .output()
        .expect("run devmap seed --sync-delta");
    assert!(
        sync.status.success(),
        "devmap seed --sync-delta failed: {}",
        String::from_utf8_lossy(&sync.stderr)
    );

    // JSON mode: must resolve HEAD in the stacked worktree, exit 1, report conflicts,
    // and attach the standard `repository` envelope.
    let json_out = Command::new(bin)
        .current_dir(&lane)
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        .args([
            "--root",
            lane_str,
            "semantic-conflicts",
            "HEAD",
            "feature-b",
            "--base-ref",
            "main",
            "--json",
        ])
        .output()
        .expect("run stacked semantic-conflicts --json");
    assert_eq!(
        json_out.status.code(),
        Some(1),
        "expected exit 1 for conflicting stacked worktree HEAD, stdout={}, stderr={}",
        String::from_utf8_lossy(&json_out.stdout),
        String::from_utf8_lossy(&json_out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("parse stacked semantic-conflicts json");
    assert_eq!(report["status"], "conflicts", "report={report}");
    assert_eq!(report["verified"], true, "report={report}");
    assert_eq!(report["has_conflicts"], true, "report={report}");
    assert!(
        report["repository"].is_object(),
        "expected repository object in JSON envelope: {report}"
    );
    assert!(
        report["repository"]["root"].is_string(),
        "expected repository.root string in JSON envelope: {report}"
    );

    // Text mode: must exit 1, report conflicts, and emit freshness/stacked-lane footer.
    let text_out = Command::new(bin)
        .current_dir(&lane)
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        .args([
            "--root",
            lane_str,
            "semantic-conflicts",
            "HEAD",
            "feature-b",
            "--base-ref",
            "main",
        ])
        .output()
        .expect("run stacked semantic-conflicts text");
    assert_eq!(
        text_out.status.code(),
        Some(1),
        "expected exit 1 in text mode, stdout={}, stderr={}",
        String::from_utf8_lossy(&text_out.stdout),
        String::from_utf8_lossy(&text_out.stderr)
    );
    let text_stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text_stdout.contains("status=conflicts"),
        "expected conflict status in text output:\n{text_stdout}"
    );
    assert!(
        text_stdout.contains("warning:"),
        "expected emit_text_footer warning in stacked text output:\n{text_stdout}"
    );
}
