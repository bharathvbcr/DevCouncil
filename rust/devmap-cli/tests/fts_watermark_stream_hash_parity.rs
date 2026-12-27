//! Parity test for FTS5 integrity watermark, single-pass hash+manifest scan,
//! `store:fts_check` timing stage, and `generation_analysis_meta`.
//!
//! Fails on `DevCouncil@06a94bd2c` (before the fix) and passes after the fix
//! without moving the reader floor of v45.

use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("devmap_{prefix}_{}_{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn devmap_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

fn has_stage(stages: &[serde_json::Value], name: &str) -> bool {
    for stage in stages {
        if stage.get("stage").and_then(|v| v.as_str()) == Some(name) {
            return true;
        }
        if let Some(sub) = stage.get("sub").and_then(|v| v.as_array()) {
            if has_stage(sub, name) {
                return true;
            }
        }
    }
    false
}

#[test]
fn unchanged_build_and_status_use_fts_watermark_stream_hash_and_analysis_meta() {
    assert!(devmap_store::SCHEMA_READER_FLOORS.contains(&(45, 30)));

    let dir = TestTempDir::new("cli_fts_wm_parity");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).expect("mkdir src");
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn greet(name: &str) -> String { format!(\"hi {name}\") }\n\
         pub fn caller() -> String { greet(\"world\") }\n",
    )
    .expect("write lib.rs");

    let db = dir.path().join("index.sqlite");

    // 1. Initial cold build.
    let build1 = Command::new(devmap_bin())
        .args(["--db", db.to_str().unwrap(), "--json", "build"])
        .arg(&repo)
        .output()
        .expect("run build 1");
    assert!(
        build1.status.success(),
        "build 1 failed: {}",
        String::from_utf8_lossy(&build1.stderr)
    );
    let b1: serde_json::Value = serde_json::from_slice(&build1.stdout).expect("parse build 1 json");
    let b1_stages = b1["timings"]["stages"].as_array().expect("b1 stages");
    assert!(
        has_stage(b1_stages, "store:fts_check"),
        "build 1 timings must include store:fts_check: {b1_stages:?}"
    );

    // Verify additive tables exist and are populated after commit, and
    // `reader_compat` records this build's floor.
    {
        let conn = Connection::open(&db).expect("open db");
        let watermark_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM fts_integrity_watermark", [], |r| {
                r.get(0)
            })
            .expect("fts_integrity_watermark table must exist");
        assert_eq!(watermark_rows, 1);

        let meta_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM generation_analysis_meta", [], |r| {
                r.get(0)
            })
            .expect("generation_analysis_meta table must exist");
        assert_eq!(meta_rows, 1);

        let floor: i32 = conn
            .query_row(
                "SELECT min_reader_schema FROM reader_compat WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .expect("reader_compat");
        assert_eq!(floor, devmap_store::MIN_READER_SCHEMA_VERSION);
    }

    // 2. Unchanged build: must report unchanged=true, include store:fts_check,
    //    and skip the separate "discovering project manifests" walk stage.
    let build2 = Command::new(devmap_bin())
        .args(["--db", db.to_str().unwrap(), "--json", "build"])
        .arg(&repo)
        .output()
        .expect("run build 2");
    assert!(
        build2.status.success(),
        "build 2 failed: {}",
        String::from_utf8_lossy(&build2.stderr)
    );
    let b2: serde_json::Value = serde_json::from_slice(&build2.stdout).expect("parse build 2 json");
    assert_eq!(b2["unchanged"], serde_json::json!(true));
    let b2_stages = b2["timings"]["stages"].as_array().expect("b2 stages");
    assert!(
        has_stage(b2_stages, "store:fts_check"),
        "unchanged build timings must include store:fts_check: {b2_stages:?}"
    );
    assert!(
        !has_stage(b2_stages, "discovering project manifests"),
        "unchanged build must not perform a second manifest walk: {b2_stages:?}"
    );

    // 3. Status on untouched store: healthy and fresh.
    let status1 = Command::new(devmap_bin())
        .args(["--db", db.to_str().unwrap(), "--json", "status"])
        .output()
        .expect("run status 1");
    assert!(
        status1.status.success(),
        "status 1 failed: {}",
        String::from_utf8_lossy(&status1.stderr)
    );
    let s1: serde_json::Value =
        serde_json::from_slice(&status1.stdout).expect("parse status 1 json");
    assert_eq!(s1["search_index_damaged"], serde_json::json!(false));
    assert_eq!(s1["is_fresh"], serde_json::json!(true));

    // 4. External SQLite mutation corrupting an FTS5 segment block must
    //    invalidate the watermark and be caught by both `build` and `status`.
    {
        let conn = Connection::open(&db).expect("raw open");
        let updated = conn
            .execute(
                "UPDATE nodes_fts_data SET block = X'DEADBEEFCAFEBABE'
                  WHERE id = (SELECT id FROM nodes_fts_data WHERE id > 10 LIMIT 1)",
                [],
            )
            .expect("corrupt segment block");
        assert_eq!(updated, 1);
    }

    let build3 = Command::new(devmap_bin())
        .args(["--db", db.to_str().unwrap(), "--json", "build"])
        .arg(&repo)
        .output()
        .expect("run build 3");
    assert!(
        !build3.status.success(),
        "build must refuse a store whose FTS5 segment block was externally corrupted"
    );

    let status2 = Command::new(devmap_bin())
        .args(["--db", db.to_str().unwrap(), "--json", "status"])
        .output()
        .expect("run status 2");
    assert!(
        status2.status.success(),
        "status 2 failed: {}",
        String::from_utf8_lossy(&status2.stderr)
    );
    let s2: serde_json::Value =
        serde_json::from_slice(&status2.stdout).expect("parse status 2 json");
    assert_eq!(
        s2["search_index_damaged"],
        serde_json::json!(true),
        "status must report search_index_damaged=true after external FTS5 corruption"
    );
}
