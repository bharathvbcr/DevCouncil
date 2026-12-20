//! End-to-end CLI parity and regression tests for:
//! - Timed FTS5 hot-path probe (`store:fts_probe`) in `devmap build --json`
//! - Single-pass streaming hash + manifest scan on unchanged builds and lazy
//!   source reads on delta builds
//! - `devmap status --deep` vs default `devmap status` parity on healthy stores
//!   and deep corruption detection on damaged FTS5 segment blocks
//! - Refusal on unreadable FTS5 stores during `devmap build`
//! - Byte-for-byte identical status and query answers before/after unchanged
//!   and delta builds.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::Connection;
use serde_json::Value;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_repo(tag: &str) -> (PathBuf, PathBuf) {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-cli-tiered-parity-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    let db = dir.join(".devmap").join("devmap.sqlite");
    (dir, db)
}

fn devmap_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

fn run_devmap_json(repo: &Path, db: &Path, args: &[&str]) -> (bool, Value, String) {
    let mut cmd = Command::new(devmap_bin());
    cmd.current_dir(repo)
        .arg("--no-daemon")
        .arg("--db")
        .arg(db)
        .arg("--json");
    for arg in args {
        cmd.arg(arg);
    }
    let output = cmd.output().expect("spawn devmap");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let parsed: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (output.status.success(), parsed, stderr)
}

fn has_timing_stage(stages: &Value, name: &str) -> bool {
    let Some(arr) = stages.as_array() else {
        return false;
    };
    for stage in arr {
        if stage.get("stage").and_then(Value::as_str) == Some(name) {
            return true;
        }
        if let Some(sub) = stage.get("sub") {
            if has_timing_stage(sub, name) {
                return true;
            }
        }
    }
    false
}

#[test]
fn unchanged_build_times_fts_probe_and_preserves_status_and_query_parity() {
    let (repo, db) = tmp_repo("parity");
    fs::write(
        repo.join("src/a_first.py"),
        "def aaa_entry():\n    return bbb_helper()\n\ndef bbb_helper():\n    return 42\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/b_extra.py"),
        "from a_first import bbb_helper\n\ndef ccc_caller():\n    return bbb_helper()\n",
    )
    .unwrap();

    // 1. Initial cold build.
    let (ok, build1, stderr) = run_devmap_json(&repo, &db, &["build", "."]);
    assert!(ok, "initial build failed: {stderr}");
    assert!(
        has_timing_stage(&build1["timings"]["stages"], "store:fts_probe"),
        "build --json must record store:fts_probe timing: {build1}"
    );

    // Capture baseline status and query outputs.
    let (ok, status_default, stderr) = run_devmap_json(&repo, &db, &["status"]);
    assert!(ok, "status failed: {stderr}");
    let (ok, status_deep, stderr) = run_devmap_json(&repo, &db, &["status", "--deep"]);
    assert!(ok, "status --deep failed: {stderr}");
    assert_eq!(
        status_default, status_deep,
        "status --json and status --deep --json must match byte-for-byte on a healthy store"
    );
    assert_eq!(status_default["search_index_damaged"], Value::Bool(false));

    let (ok, search_before, stderr) = run_devmap_json(&repo, &db, &["search", "bbb_helper"]);
    assert!(ok, "search failed: {stderr}");
    let (ok, explore_before, stderr) = run_devmap_json(&repo, &db, &["explore", "bbb_helper"]);
    assert!(ok, "explore failed: {stderr}");

    // 2. Unchanged build uses single-pass streaming hashes and exits unchanged
    //    with `store:fts_probe` recorded in timings.
    let (ok, build2, stderr) = run_devmap_json(&repo, &db, &["build", "."]);
    assert!(ok, "unchanged build failed: {stderr}");
    assert_eq!(build2["unchanged"], Value::Bool(true));
    assert!(
        has_timing_stage(&build2["timings"]["stages"], "store:fts_probe"),
        "unchanged build --json must record store:fts_probe timing: {build2}"
    );

    // Status and query outputs after unchanged build are identical.
    let (ok, status_after_unchanged, stderr) = run_devmap_json(&repo, &db, &["status"]);
    assert!(ok, "status after unchanged build failed: {stderr}");
    assert_eq!(status_default, status_after_unchanged);

    let (ok, search_after_unchanged, stderr) =
        run_devmap_json(&repo, &db, &["search", "bbb_helper"]);
    assert!(ok, "search after unchanged build failed: {stderr}");
    assert_eq!(search_before, search_after_unchanged);

    let (ok, explore_after_unchanged, stderr) =
        run_devmap_json(&repo, &db, &["explore", "bbb_helper"]);
    assert!(ok, "explore after unchanged build failed: {stderr}");
    assert_eq!(explore_before, explore_after_unchanged);

    // 3. Single-file edit exercises lazy selective source reading on delta build.
    fs::write(
        repo.join("src/b_extra.py"),
        "from a_first import bbb_helper\n\ndef ccc_caller():\n    return bbb_helper() + 1\n",
    )
    .unwrap();
    let (ok, build3, stderr) = run_devmap_json(&repo, &db, &["build", "."]);
    assert!(ok, "delta build failed: {stderr}");
    assert_ne!(build3["unchanged"], Value::Bool(true));

    let (ok, status_after_delta, stderr) = run_devmap_json(&repo, &db, &["status"]);
    assert!(ok, "status after delta build failed: {stderr}");
    assert_eq!(status_after_delta["is_fresh"], Value::Bool(true));
    assert_eq!(
        status_after_delta["search_index_damaged"],
        Value::Bool(false)
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn status_deep_and_doctor_detect_subtle_segment_corruption_and_build_refuses_unreadable_fts() {
    let (repo, db) = tmp_repo("corrupt");
    fs::write(
        repo.join("src/a_first.py"),
        "def aaa_probe_anchor():\n    return 1\n",
    )
    .unwrap();
    let (ok, _, stderr) = run_devmap_json(&repo, &db, &["build", "."]);
    assert!(ok, "initial build failed: {stderr}");

    let tail_src: String = (0..1500)
        .map(|n| format!("def zzz_tail_segment_symbol_{n:04}():\n    return {n}\n\n"))
        .collect();
    fs::write(repo.join("src/z_tail.py"), &tail_src).unwrap();
    let (ok, _, stderr) = run_devmap_json(&repo, &db, &["build", "."]);
    assert!(ok, "second build failed: {stderr}");

    // Optimize into one multi-leaf segment, then corrupt only the tail
    // non-structure leaf block in `nodes_fts_data`.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("INSERT INTO nodes_fts(nodes_fts) VALUES('optimize')", [])
            .unwrap();
        let target_id: i64 = conn
            .query_row(
                "SELECT MAX(id) FROM nodes_fts_data WHERE id > 10",
                [],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "UPDATE nodes_fts_data SET block = X'FFFFFFFFFFFFFFFF' WHERE id = ?1",
            [target_id],
        )
        .unwrap();
    }

    // `devmap status --deep` and `devmap doctor` MUST detect it.
    let (ok, status_deep, stderr) = run_devmap_json(&repo, &db, &["status", "--deep"]);
    assert!(ok, "status --deep failed: {stderr}");
    assert_eq!(
        status_deep["search_index_damaged"],
        Value::Bool(true),
        "status --deep must detect non-structure segment block corruption: {status_deep}"
    );

    let (_ok, doctor_json, _stderr) = run_devmap_json(&repo, &db, &["doctor"]);
    assert_eq!(
        doctor_json["search_index_damaged"],
        Value::Bool(true),
        "doctor must detect non-structure segment block corruption: {doctor_json}"
    );

    // Repair restores deep health.
    let (ok, _, stderr) = run_devmap_json(&repo, &db, &["repair", "--fts"]);
    assert!(ok, "repair --fts failed: {stderr}");
    let (ok, status_repaired, stderr) = run_devmap_json(&repo, &db, &["status", "--deep"]);
    assert!(ok, "status --deep after repair failed: {stderr}");
    assert_eq!(status_repaired["search_index_damaged"], Value::Bool(false));

    // Now corrupt `nodes_fts_data` root page so the index is unreadable:
    // `devmap build` MUST refuse rather than exiting unchanged.
    {
        let conn = Connection::open(&db).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let root_page: i64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = 'nodes_fts_data'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        drop(conn);
        use std::io::{Seek, SeekFrom, Write};
        let mut file = fs::OpenOptions::new().write(true).open(&db).unwrap();
        file.seek(SeekFrom::Start(((root_page - 1) * page_size) as u64))
            .unwrap();
        file.write_all(&vec![0xA5u8; page_size as usize]).unwrap();
        file.sync_all().unwrap();
    }
    let (ok, _, stderr) = run_devmap_json(&repo, &db, &["build", "."]);
    assert!(
        !ok,
        "devmap build must refuse a store with unreadable nodes_fts_data"
    );
    assert!(
        stderr.contains("nodes_fts") || stderr.contains("repair") || stderr.contains("corrupt"),
        "expected corruption refusal message, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&repo);
}
