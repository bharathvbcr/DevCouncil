//! End-to-end CLI tests for `devmap merge-queue-plan`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct ScratchArea(PathBuf);

impl ScratchArea {
    fn new(label: &str) -> Self {
        Self(crate::testdir::create(&format!("mq-plan-{label}")))
    }
}

fn run_git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        // Git for Windows checks files out with CRLF under its default
        // autocrlf=true, which would change the donor after it was indexed.
        .args(["-c", "core.autocrlf=false"])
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

#[test]
fn devmap_merge_queue_plan_stacked_worktree_uses_active_head_emits_envelope_and_logs_honesty() {
    let scratch = ScratchArea::new("stacked-worktree");
    let donor = scratch.0.join("donor");
    let home = scratch.0.join("home");
    fs::create_dir_all(donor.join("src")).expect("mkdir src");
    fs::create_dir_all(&home).expect("mkdir home");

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

    let build = Command::new(bin)
        .current_dir(&donor)
        .args(["--root", donor_str, "build", donor_str, "--json"])
        .env("HOME", &home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("DEVMAP_LOG_DIR", home.join("logs"))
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
        .env("HOME", &home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("DEVMAP_LOG_DIR", home.join("logs"))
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
        .env("HOME", &home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("DEVMAP_LOG_DIR", home.join("logs"))
        .env("DEVMAP_AUTOSPAWN", "0")
        .output()
        .expect("run devmap seed --sync-delta");
    assert!(
        sync.status.success(),
        "devmap seed --sync-delta failed: {}",
        String::from_utf8_lossy(&sync.stderr)
    );

    let sid = "sess-mq-stacked-01";
    let out = Command::new(bin)
        .current_dir(&lane)
        .env("HOME", &home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("DEVMAP_LOG_DIR", home.join("logs"))
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        .env(devmap_serve::session_log::HOST_SESSION_ENV, sid)
        .args([
            "--root",
            lane_str,
            "merge-queue-plan",
            "HEAD",
            "feature-b",
            "--base-ref",
            "main",
            "--json",
        ])
        .output()
        .expect("run stacked merge-queue-plan --json");
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit 1 for conflicting stacked worktree HEAD, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse stacked merge-queue-plan json");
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

    // Session log must record structured honesty fields from `remember_answer()`
    // (non-null boolean `truncated` / `empty` rather than null).
    let lane_db = devmap_extract::paths::store_path(&lane);
    let ledger = devmap_serve::session_log::read_live(&lane_db).expect("read live session log");
    assert_eq!(ledger.malformed, 0);
    let row = ledger
        .records
        .iter()
        .find(|r| r["session_id"] == sid)
        .unwrap_or_else(|| {
            panic!(
                "expected session log row for stacked merge-queue-plan in {:?}",
                ledger.records
            )
        });
    assert_eq!(row["origin"], "cli", "row={row:?}");
    assert_eq!(
        row["truncated"], false,
        "expected populated honesty: {row:?}"
    );
    assert_eq!(row["empty"], false, "expected populated honesty: {row:?}");

    // Text mode: must exit 1 and emit freshness/stacked-lane footer.
    let text_out = Command::new(bin)
        .current_dir(&lane)
        .env("HOME", &home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("DEVMAP_LOG_DIR", home.join("logs"))
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        .args([
            "--root",
            lane_str,
            "merge-queue-plan",
            "HEAD",
            "feature-b",
            "--base-ref",
            "main",
        ])
        .output()
        .expect("run stacked merge-queue-plan text");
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

#[test]
fn devmap_merge_queue_plan_cli_native_merge_tree_and_no_merge_tree_flag() {
    let scratch = ScratchArea::new("native-merge-tree");
    let repo = scratch.0.join("repo");
    fs::create_dir_all(repo.join("src")).expect("mkdir src");

    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    fs::write(repo.join("README.md"), "# Project\nstatus: initial\n").unwrap();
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

    // Two branches edit the same line in unindexed README.md.
    run_git(&repo, &["checkout", "-b", "doc-a"]);
    fs::write(repo.join("README.md"), "# Project\nstatus: branch-a\n").unwrap();
    run_git(&repo, &["commit", "-am", "doc-a"]);

    run_git(&repo, &["checkout", "main"]);
    run_git(&repo, &["checkout", "-b", "doc-b"]);
    fs::write(repo.join("README.md"), "# Project\nstatus: branch-b\n").unwrap();
    run_git(&repo, &["commit", "-am", "doc-b"]);
    run_git(&repo, &["checkout", "main"]);

    // Default: native git merge-tree detects the textual conflict -> exit 1, 2 batches.
    let with_mt = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "doc-a",
            "doc-b",
            "--base-ref",
            "main",
            "--json",
        ])
        .output()
        .expect("run merge-queue-plan with native merge-tree");
    assert_eq!(
        with_mt.status.code(),
        Some(1),
        "expected exit 1 for textual conflict, stdout={}, stderr={}",
        String::from_utf8_lossy(&with_mt.stdout),
        String::from_utf8_lossy(&with_mt.stderr)
    );
    let mt_json: serde_json::Value =
        serde_json::from_slice(&with_mt.stdout).expect("parse mt json");
    assert_eq!(mt_json["status"], "conflicts");
    assert_eq!(mt_json["verified"], true);
    assert_eq!(mt_json["compatible_batches"].as_array().unwrap().len(), 2);
    let edge = &mt_json["conflict_matrix"][0];
    assert_eq!(edge["relation"], "git_merge_tree");
    assert_eq!(edge["git_merge_tree_conflict"], true);
    assert_eq!(edge["merge_tree_paths"], serde_json::json!(["README.md"]));

    // --no-merge-tree: skips native git merge-tree -> exit 0, 1 batch, diagnostic_note set.
    let without_mt = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "doc-a",
            "doc-b",
            "--base-ref",
            "main",
            "--no-merge-tree",
            "--json",
        ])
        .output()
        .expect("run merge-queue-plan --no-merge-tree");
    assert_eq!(
        without_mt.status.code(),
        Some(0),
        "expected exit 0 with --no-merge-tree, stdout={}, stderr={}",
        String::from_utf8_lossy(&without_mt.stdout),
        String::from_utf8_lossy(&without_mt.stderr)
    );
    let no_mt_json: serde_json::Value =
        serde_json::from_slice(&without_mt.stdout).expect("parse no-mt json");
    assert_eq!(no_mt_json["status"], "clean");
    assert_eq!(no_mt_json["verified"], true);
    assert_eq!(
        no_mt_json["compatible_batches"].as_array().unwrap().len(),
        1
    );
    assert!(no_mt_json["diagnostic_note"]
        .as_str()
        .is_some_and(|n| n.contains("disabled")));
}

#[test]
fn devmap_merge_queue_plan_cli_external_conflicts_file_splits_batches_and_validates() {
    let scratch = ScratchArea::new("ext-conflicts");
    let repo = scratch.0.join("repo");
    fs::create_dir_all(repo.join("src")).expect("mkdir src");

    let base_src = "pub fn alpha() -> i32 { 1 }\npub fn beta() -> i32 { 2 }\n";
    fs::write(repo.join("src/lib.rs"), base_src).expect("write base lib.rs");
    fs::write(repo.join("NOTES.txt"), "line 1\nline 2\n").expect("write base NOTES.txt");

    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "base"]);

    // Two branches touching disjoint Rust symbols (so CSR alone reports clean),
    // while both textually edit NOTES.txt.
    run_git(&repo, &["checkout", "-b", "pr-a"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn alpha() -> i32 { 10 }\npub fn beta() -> i32 { 2 }\n",
    )
    .expect("write pr-a lib.rs");
    fs::write(repo.join("NOTES.txt"), "line 1 from A\nline 2\n").expect("write pr-a NOTES.txt");
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "pr-a"]);

    run_git(&repo, &["checkout", "main"]);
    run_git(&repo, &["checkout", "-b", "pr-b"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn alpha() -> i32 { 1 }\npub fn beta() -> i32 { 20 }\n",
    )
    .expect("write pr-b lib.rs");
    fs::write(repo.join("NOTES.txt"), "line 1 from B\nline 2\n").expect("write pr-b NOTES.txt");
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "pr-b"]);

    run_git(&repo, &["checkout", "main"]);

    let bin = env!("CARGO_BIN_EXE_devmap");
    let repo_str = repo.to_str().unwrap();
    let build = Command::new(bin)
        .current_dir(&repo)
        .args(["build", repo_str])
        .output()
        .expect("run devmap build");
    assert!(
        build.status.success(),
        "devmap build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Without --external-conflicts-file (and with --no-merge-tree to isolate external conflicts):
    // clean, single compatible batch.
    let clean_out = Command::new(bin)
        .current_dir(&repo)
        .args([
            "merge-queue-plan",
            "--no-merge-tree",
            "--json",
            "pr-a",
            "pr-b",
        ])
        .output()
        .expect("run clean merge-queue-plan");
    assert_eq!(
        clean_out.status.code(),
        Some(0),
        "expected exit 0 without external conflicts, stdout={}, stderr={}",
        String::from_utf8_lossy(&clean_out.stdout),
        String::from_utf8_lossy(&clean_out.stderr)
    );
    let clean_report: serde_json::Value =
        serde_json::from_slice(&clean_out.stdout).expect("parse clean report");
    assert_eq!(clean_report["status"], "clean");
    assert_eq!(
        clean_report["compatible_batches"].as_array().unwrap().len(),
        1
    );

    // With --external-conflicts-file (and --no-merge-tree): conflicts, git_merge_tree_conflict=true, split into 2 batches.
    let ext_file = scratch.0.join("external_conflicts.json");
    fs::write(
        &ext_file,
        serde_json::to_vec(&serde_json::json!([
            {
                "target_a": "pr-a",
                "target_b": "pr-b",
                "source": "git_merge_tree",
                "paths": ["NOTES.txt"]
            }
        ]))
        .unwrap(),
    )
    .expect("write external conflicts json");

    let conflict_out = Command::new(bin)
        .current_dir(&repo)
        .args([
            "merge-queue-plan",
            "--no-merge-tree",
            "--json",
            "--external-conflicts-file",
            ext_file.to_str().unwrap(),
            "pr-a",
            "pr-b",
        ])
        .output()
        .expect("run merge-queue-plan with external conflicts");
    assert_eq!(
        conflict_out.status.code(),
        Some(1),
        "expected exit 1 with external conflicts, stdout={}, stderr={}",
        String::from_utf8_lossy(&conflict_out.stdout),
        String::from_utf8_lossy(&conflict_out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&conflict_out.stdout).expect("parse conflict report");
    assert_eq!(report["status"], "conflicts", "report={report}");
    assert_eq!(report["verified"], true, "report={report}");
    assert_eq!(report["has_conflicts"], true, "report={report}");
    let matrix = report["conflict_matrix"]
        .as_array()
        .expect("conflict_matrix");
    assert_eq!(matrix.len(), 1, "report={report}");
    assert_eq!(
        matrix[0]["git_merge_tree_conflict"], true,
        "edge={}",
        matrix[0]
    );
    assert_eq!(
        matrix[0]["merge_tree_paths"],
        serde_json::json!(["NOTES.txt"]),
        "edge={}",
        matrix[0]
    );
    let batches = report["compatible_batches"]
        .as_array()
        .expect("compatible_batches");
    assert_eq!(
        batches.len(),
        2,
        "conflicting targets must be split into 2 batches: {report}"
    );

    // Malformed JSON fails fast with a clear error.
    let bad_json = scratch.0.join("bad.json");
    fs::write(&bad_json, b"not valid json").expect("write bad json");
    let bad_out = Command::new(bin)
        .current_dir(&repo)
        .args([
            "merge-queue-plan",
            "--json",
            "--external-conflicts-file",
            bad_json.to_str().unwrap(),
            "pr-a",
            "pr-b",
        ])
        .output()
        .expect("run merge-queue-plan with malformed json");
    assert!(
        !bad_out.status.success(),
        "expected non-zero exit for malformed JSON"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_out.stderr);
    assert!(
        bad_stderr.contains("external-conflicts-file"),
        "expected clear error mentioning --external-conflicts-file, got stderr={bad_stderr}"
    );

    // Oversized file (> 1 MiB) fails fast before parsing.
    let big_file = scratch.0.join("oversized.json");
    fs::write(&big_file, vec![b' '; 1024 * 1024 + 64]).expect("write oversized file");
    let big_out = Command::new(bin)
        .current_dir(&repo)
        .args([
            "merge-queue-plan",
            "--json",
            "--external-conflicts-file",
            big_file.to_str().unwrap(),
            "pr-a",
            "pr-b",
        ])
        .output()
        .expect("run merge-queue-plan with oversized file");
    assert!(
        !big_out.status.success(),
        "expected non-zero exit for oversized file"
    );
    let big_stderr = String::from_utf8_lossy(&big_out.stderr);
    assert!(
        big_stderr.contains("exceeds maximum size"),
        "expected clear size error, got stderr={big_stderr}"
    );
}

#[test]
fn devmap_merge_queue_plan_cli_block_on_1hop_splits_serial_batches_and_validates_budget_ms() {
    let scratch = ScratchArea::new("block-on-1hop");
    let repo = scratch.0.join("repo");
    fs::create_dir_all(repo.join("src")).expect("mkdir src");

    let callee_src = "\
pub fn callee() -> i32 {
    1
}
";
    let caller_src = "\
use crate::callee::callee;

pub fn caller() -> i32 {
    callee() + 1
}
";
    let lib_src = "\
pub mod callee;
pub mod caller;
";
    fs::write(repo.join("src/callee.rs"), callee_src).unwrap();
    fs::write(repo.join("src/caller.rs"), caller_src).unwrap();
    fs::write(repo.join("src/lib.rs"), lib_src).unwrap();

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

    // branch-caller edits caller()'s body; branch-callee edits callee()'s body
    // without changing its signature.
    run_git(&repo, &["checkout", "-b", "branch-caller"]);
    fs::write(
        repo.join("src/caller.rs"),
        caller_src.replace("callee() + 1", "callee() + 2"),
    )
    .unwrap();
    run_git(&repo, &["commit", "-am", "edit caller body"]);

    run_git(&repo, &["checkout", "main"]);
    run_git(&repo, &["checkout", "-b", "branch-callee"]);
    fs::write(
        repo.join("src/callee.rs"),
        callee_src.replace("    1\n", "    10\n"),
    )
    .unwrap();
    run_git(&repo, &["commit", "-am", "edit callee body"]);
    run_git(&repo, &["checkout", "main"]);

    // Default (block_on_1hop = false): 1-hop body edit is advisory, single compatible batch.
    let advisory = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "branch-caller",
            "branch-callee",
            "--base-ref",
            "main",
            "--json",
        ])
        .output()
        .expect("run default merge-queue-plan");
    assert_eq!(
        advisory.status.code(),
        Some(0),
        "expected exit 0 without --block-on-1hop, stdout={}, stderr={}",
        String::from_utf8_lossy(&advisory.stdout),
        String::from_utf8_lossy(&advisory.stderr)
    );
    let advisory_json: serde_json::Value =
        serde_json::from_slice(&advisory.stdout).expect("parse advisory json");
    assert_eq!(advisory_json["status"], "clean", "report={advisory_json}");
    assert_eq!(
        advisory_json["compatible_batches"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "default mode must keep 1-hop pair in one batch: {advisory_json}"
    );
    assert_eq!(
        advisory_json["advisory_links"].as_array().unwrap().len(),
        1,
        "default mode must record 1-hop advisory link: {advisory_json}"
    );

    // Strict (--block-on-1hop) with explicit --budget-ms: exits 1, promotes to
    // conflict_matrix, and splits into 2 serial batches (callee before caller).
    let strict = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "branch-caller",
            "branch-callee",
            "--base-ref",
            "main",
            "--block-on-1hop",
            "--budget-ms",
            "60000",
            "--json",
        ])
        .output()
        .expect("run strict merge-queue-plan");
    assert_eq!(
        strict.status.code(),
        Some(1),
        "expected exit 1 with --block-on-1hop, stdout={}, stderr={}",
        String::from_utf8_lossy(&strict.stdout),
        String::from_utf8_lossy(&strict.stderr)
    );
    let strict_json: serde_json::Value =
        serde_json::from_slice(&strict.stdout).expect("parse strict json");
    assert_eq!(strict_json["status"], "conflicts", "report={strict_json}");
    assert_eq!(strict_json["has_conflicts"], true, "report={strict_json}");
    assert!(
        strict_json["advisory_links"].as_array().unwrap().is_empty(),
        "strict --block-on-1hop must promote 1-hop links out of advisory_links: {strict_json}"
    );
    let matrix = strict_json["conflict_matrix"].as_array().unwrap();
    assert_eq!(matrix.len(), 1, "report={strict_json}");
    assert_eq!(matrix[0]["relation"], "caller_callee_1hop");
    let batches = strict_json["compatible_batches"].as_array().unwrap();
    assert_eq!(
        batches.len(),
        2,
        "strict --block-on-1hop must split 1-hop pair into 2 serial batches: {strict_json}"
    );
    assert_eq!(
        batches[0]["targets"],
        serde_json::json!(["branch-callee"]),
        "callee must land before caller: {strict_json}"
    );
    assert_eq!(
        batches[1]["targets"],
        serde_json::json!(["branch-caller"]),
        "caller must land after callee: {strict_json}"
    );

    // Out-of-range --budget-ms 0 fails validation cleanly before running the planner.
    let bad_budget = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "branch-caller",
            "branch-callee",
            "--budget-ms",
            "0",
            "--json",
        ])
        .output()
        .expect("run merge-queue-plan with budget-ms 0");
    assert!(
        !bad_budget.status.success(),
        "expected non-zero exit for --budget-ms 0"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_budget.stderr);
    assert!(
        bad_stderr.contains("budget_ms"),
        "expected validation error mentioning budget_ms, got stderr={bad_stderr}"
    );
}

/// A worktree git cannot stage is named with its cause, is in no batch, and the
/// branch beside it keeps its place.
#[test]
fn devmap_merge_queue_plan_cli_names_a_worktree_it_could_not_check() {
    let scratch = ScratchArea::new("unverified");
    let repo = scratch.0.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);
    let bin = env!("CARGO_BIN_EXE_devmap");
    let build = Command::new(bin)
        .args(["--root", repo.to_str().unwrap(), "build", "--json"])
        .output()
        .expect("run devmap build");
    assert!(build.status.success());
    run_git(&repo, &["checkout", "-b", "healthy"]);
    fs::write(repo.join("NOTES.md"), "notes\n").unwrap();
    run_git(&repo, &["add", "NOTES.md"]);
    run_git(&repo, &["commit", "-m", "notes"]);
    run_git(&repo, &["checkout", "main"]);
    let wt = scratch.0.join("wt");
    let wt_str = wt.to_str().unwrap();
    run_git(&repo, &["worktree", "add", "--detach", wt_str]);
    fs::create_dir_all(wt.join("nested")).unwrap();
    run_git(&wt.join("nested"), &["init"]);

    let out = Command::new(bin)
        .args([
            "--root",
            repo.to_str().unwrap(),
            "merge-queue-plan",
            wt_str,
            "healthy",
            "--base-ref",
            "main",
        ])
        .output()
        .expect("run merge-queue-plan");
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains(&format!("[UNVERIFIED] {wt_str}: ")), "{text}");
    assert!(text.contains("batch=excluded(unverified)"), "{text}");
    assert!(text.contains("[BATCH 0] healthy (max_risk="), "{text}");
}

/// The snapshot of a worktree goes through `git add`, which runs the
/// operator's own clean filters (git-lfs is one), and what a filter writes is
/// not in the quarantine. A file the worktree did not change must not go
/// through one: that is also what keeps a snapshot from hashing every file.
#[cfg(unix)]
#[test]
fn devmap_merge_queue_plan_runs_the_operators_clean_filter_on_changed_files_only() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = ScratchArea::new("filter");
    let repo = scratch.0.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    fs::write(repo.join(".gitattributes"), "*.txt filter=mark\n").unwrap();
    fs::write(repo.join("same.txt"), "same\n").unwrap();
    fs::write(repo.join("edited.txt"), "one\n").unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);
    let bin = env!("CARGO_BIN_EXE_devmap");
    let build = Command::new(bin)
        .args(["--root", repo.to_str().unwrap(), "build", "--json"])
        .output()
        .expect("run devmap build");
    assert!(build.status.success());

    let wt = scratch.0.join("wt");
    run_git(
        &repo,
        &["worktree", "add", "--detach", wt.to_str().unwrap()],
    );
    // Git compares a file as new as the index by content, through its filter, so
    // the unchanged file is made older than any index this test writes.
    fs::File::options()
        .write(true)
        .open(wt.join("same.txt"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    run_git(&wt, &["update-index", "--refresh"]);
    fs::write(wt.join("edited.txt"), "one and two\n").unwrap();

    let ran = scratch.0.join("filter-ran");
    let filter = scratch.0.join("filter.sh");
    fs::write(
        &filter,
        format!("#!/bin/sh\necho \"$1\" >> '{}'\ncat\n", ran.display()),
    )
    .unwrap();
    fs::set_permissions(&filter, fs::Permissions::from_mode(0o755)).unwrap();
    let config = scratch.0.join("operator.gitconfig");
    fs::write(
        &config,
        format!("[filter \"mark\"]\n\tclean = {} %f\n", filter.display()),
    )
    .unwrap();

    let out = Command::new(bin)
        .env("GIT_CONFIG_GLOBAL", &config)
        .args([
            "--root",
            repo.to_str().unwrap(),
            "merge-queue-plan",
            wt.to_str().unwrap(),
            "--base-ref",
            "main",
            "--json",
        ])
        .output()
        .expect("run merge-queue-plan");
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse plan");
    assert_eq!(plan["status"], "clean", "{plan}");
    let ran = fs::read_to_string(&ran).expect("the operator's filter ran");
    assert!(ran.contains("edited.txt"), "{ran}");
    assert!(!ran.contains("same.txt"), "{ran}");
}
