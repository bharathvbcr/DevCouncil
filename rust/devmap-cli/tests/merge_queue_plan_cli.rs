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

#[test]
fn devmap_merge_queue_plan_cli_scope_lanes_batch_caps_and_affected_tests() {
    let scratch = ScratchArea::new("lanes-affected");
    let repo = scratch.0.join("repo");
    fs::create_dir_all(repo.join("api")).expect("mkdir api");
    fs::create_dir_all(repo.join("docs")).expect("mkdir docs");
    fs::create_dir_all(repo.join("web")).expect("mkdir web");

    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"multi-sub\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    // 3 api modules + 1 api test file
    fs::write(repo.join("api/auth.rs"), "pub fn api_auth() -> i32 { 1 }\n").unwrap();
    fs::write(
        repo.join("api/orders.rs"),
        "pub fn api_orders() -> i32 { 2 }\n",
    )
    .unwrap();
    fs::write(
        repo.join("api/billing.rs"),
        "pub fn api_billing() -> i32 { 3 }\n",
    )
    .unwrap();
    fs::write(
        repo.join("api/api_test.rs"),
        "\
#[test]
fn test_api_all() {
    let _ = api_auth();
    let _ = api_orders();
    let _ = api_billing();
}
",
    )
    .unwrap();

    // 2 docs modules + 1 docs test file
    fs::write(
        repo.join("docs/intro.rs"),
        "pub fn docs_intro() -> i32 { 10 }\n",
    )
    .unwrap();
    fs::write(
        repo.join("docs/guide.rs"),
        "pub fn docs_guide() -> i32 { 20 }\n",
    )
    .unwrap();
    fs::write(
        repo.join("docs/docs_test.rs"),
        "\
#[test]
fn test_docs_all() {
    let _ = docs_intro();
    let _ = docs_guide();
}
",
    )
    .unwrap();

    // 1 web module + 1 web test file
    fs::write(repo.join("web/app.rs"), "pub fn web_app() -> i32 { 100 }\n").unwrap();
    fs::write(
        repo.join("web/web_test.rs"),
        "\
#[test]
fn test_web_all() {
    let _ = web_app();
}
",
    )
    .unwrap();

    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init multi-subsystem repo"]);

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

    // 6-branch fixture: 3 api/, 2 docs/, 1 web/
    let edits = [
        ("api-1", "api/auth.rs", "pub fn api_auth() -> i32 { 11 }\n"),
        (
            "api-2",
            "api/orders.rs",
            "pub fn api_orders() -> i32 { 22 }\n",
        ),
        (
            "api-3",
            "api/billing.rs",
            "pub fn api_billing() -> i32 { 33 }\n",
        ),
        (
            "docs-1",
            "docs/intro.rs",
            "pub fn docs_intro() -> i32 { 110 }\n",
        ),
        (
            "docs-2",
            "docs/guide.rs",
            "pub fn docs_guide() -> i32 { 220 }\n",
        ),
        ("web-1", "web/app.rs", "pub fn web_app() -> i32 { 101 }\n"),
    ];
    for (branch, path, content) in edits {
        run_git(&repo, &["checkout", "main"]);
        run_git(&repo, &["checkout", "-b", branch]);
        fs::write(repo.join(path), content).unwrap();
        run_git(&repo, &["commit", "-am", branch]);
    }
    // 7th branch touching unindexed build manifest Cargo.toml for fail-closed test.
    run_git(&repo, &["checkout", "main"]);
    run_git(&repo, &["checkout", "-b", "manifest-1"]);
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"multi-sub\"\nversion = \"0.2.0\"\n",
    )
    .unwrap();
    run_git(&repo, &["commit", "-am", "manifest bump"]);
    run_git(&repo, &["checkout", "main"]);

    // 1. Subsystem lane mode + --max-batch-size 2 + --include-affected-tests --json
    let out = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "api-1",
            "api-2",
            "api-3",
            "docs-1",
            "docs-2",
            "web-1",
            "--base-ref",
            "main",
            "--max-batch-size",
            "2",
            "--lane-mode",
            "subsystem",
            "--include-affected-tests",
            "--json",
        ])
        .output()
        .expect("run merge-queue-plan with lanes and affected tests");
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0 for clean 6-branch plan, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse 6-branch plan json");
    let batches = json["compatible_batches"]
        .as_array()
        .expect("compatible_batches array");
    assert_eq!(
        batches.len(),
        4,
        "expected 4 batches (2 api + 1 docs + 1 web): {json}"
    );

    let mut lane_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let total_repo_tests = 3usize;
    for batch in batches {
        let lane = batch["lane_id"].as_str().expect("lane_id string");
        lane_ids.insert(lane.to_string());
        let targets = batch["targets"].as_array().expect("targets array");
        assert!(
            targets.len() <= 2,
            "batch exceeded --max-batch-size 2: {batch}"
        );
        let scopes = batch["scopes"].as_array().expect("scopes array");
        assert_eq!(
            scopes.len(),
            1,
            "disjoint subsystem batch must have 0 unrelated drag-ins: {batch}"
        );
        assert_eq!(
            batch["full_suite_required"], false,
            "indexed disjoint batch should not require full suite: {batch}"
        );
        let affected = batch["affected_tests"]
            .as_array()
            .expect("affected_tests array");
        assert!(
            !affected.is_empty(),
            "expected graph-reachable affected tests for lane {lane}: {batch}"
        );
        // At least 50% test reduction on disjoint subsystem batches (1 of 3 tests = 66.7% reduction).
        assert!(
            affected.len() * 2 <= total_repo_tests,
            "expected >=50% test reduction on disjoint lane {lane}, got {affected:?}"
        );
        let expected_test = format!("{lane}/{lane}_test.rs");
        assert!(
            affected
                .iter()
                .any(|t| t.as_str() == Some(expected_test.as_str())),
            "expected {expected_test} in affected_tests for lane {lane}, got {affected:?}"
        );
    }
    assert_eq!(
        lane_ids,
        std::collections::BTreeSet::from([
            "api".to_string(),
            "docs".to_string(),
            "web".to_string(),
        ])
    );

    // 2. Flat lane mode with --max-batch-size 2 -> 3 batches, all lane_id == "flat".
    let flat = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "api-1",
            "api-2",
            "api-3",
            "docs-1",
            "docs-2",
            "web-1",
            "--base-ref",
            "main",
            "--max-batch-size",
            "2",
            "--lane-mode",
            "flat",
            "--json",
        ])
        .output()
        .expect("run flat merge-queue-plan");
    assert_eq!(flat.status.code(), Some(0));
    let flat_json: serde_json::Value =
        serde_json::from_slice(&flat.stdout).expect("parse flat json");
    let flat_batches = flat_json["compatible_batches"].as_array().unwrap();
    assert_eq!(flat_batches.len(), 3);
    for b in flat_batches {
        assert_eq!(b["lane_id"], "flat");
        assert!(b["targets"].as_array().unwrap().len() <= 2);
    }

    // 3. Fail-closed on build manifest (Cargo.toml) + human output check.
    let manifest_out = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "manifest-1",
            "--base-ref",
            "main",
            "--include-affected-tests",
            "--json",
        ])
        .output()
        .expect("run manifest merge-queue-plan");
    assert_eq!(manifest_out.status.code(), Some(0));
    let manifest_json: serde_json::Value =
        serde_json::from_slice(&manifest_out.stdout).expect("parse manifest json");
    let m_batch = &manifest_json["compatible_batches"][0];
    assert_eq!(m_batch["full_suite_required"], true, "batch={m_batch}");
    assert!(
        m_batch["affected_tests_fallback_reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected non-empty fallback reason: {m_batch}"
    );

    let human = Command::new(bin)
        .args([
            "--root",
            root_str,
            "merge-queue-plan",
            "api-1",
            "manifest-1",
            "--base-ref",
            "main",
            "--include-affected-tests",
        ])
        .output()
        .expect("run human merge-queue-plan");
    assert_eq!(human.status.code(), Some(0));
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        human_stdout.contains("lane=api"),
        "expected lane=api in human output:\n{human_stdout}"
    );
    assert!(
        human_stdout.contains("affected_tests="),
        "expected affected_tests summary in human output:\n{human_stdout}"
    );
    assert!(
        human_stdout.contains("full_suite_required=true"),
        "expected full_suite_required=true in human output:\n{human_stdout}"
    );
}
