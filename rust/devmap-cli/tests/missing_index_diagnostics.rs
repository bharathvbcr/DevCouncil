//! Regression tests for structured missing-index diagnostics across
//! `devmap status --json`, `devmap status --auto-rebuild --json`, and
//! `devmap doctor --json`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn fixture(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-missing-idx-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn run_json(root: &Path, args: &[&str]) -> serde_json::Value {
    let out = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "devmap {args:?} failed (stdout={stdout}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("devmap {args:?} stdout is not JSON ({error}): {stdout}"))
}

fn build_fixture_store(root: &Path) -> PathBuf {
    std::fs::write(root.join("lib.py"), "def helper():\n    return 42\n").unwrap();
    std::fs::write(
        root.join("app.py"),
        "from lib import helper\n\n\ndef main():\n    return helper()\n",
    )
    .unwrap();
    let build = Command::new(devmap())
        .args(["build", "."])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );
    devmap_extract::paths::store_path(root)
}

fn drop_index_and_checkpoint(db: &Path, index: &str) {
    {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(&format!("DROP INDEX IF EXISTS \"{index}\";"))
            .unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", db.display(), suffix));
        let _ = std::fs::remove_file(sidecar);
    }
}

fn index_exists(db: &Path, index: &str) -> bool {
    let conn = rusqlite::Connection::open(db).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
            [index],
            |row| row.get(0),
        )
        .unwrap();
    count == 1
}

#[test]
fn status_doctor_and_auto_rebuild_handle_dropped_declared_index() {
    let root = fixture("dropped-index");
    let db = build_fixture_store(&root);
    let dropped = "idx_unresolved_rows_callee";

    // Healthy doctor reports measured empty missing_indexes and no warning.
    let healthy_doctor = run_json(&root, &["--json", "doctor"]);
    assert_eq!(
        healthy_doctor["missing_indexes"],
        serde_json::json!([]),
        "healthy store has zero missing indexes: {healthy_doctor}"
    );
    assert!(
        healthy_doctor["store_index_warning"].is_null(),
        "healthy store carries no store_index_warning: {healthy_doctor}"
    );

    drop_index_and_checkpoint(&db, dropped);
    assert!(!index_exists(&db, dropped), "premise: index was dropped");
    let before_bytes = std::fs::read(&db).unwrap();

    // 1. `devmap status --json` emits structured degraded JSON without mutating the store.
    let status = run_json(&root, &["--json", "status"]);
    assert_eq!(status["reader_ready"], serde_json::json!(false), "{status}");
    assert_eq!(status["query_ready"], serde_json::json!(false), "{status}");
    assert_eq!(
        status["schema_relation"],
        serde_json::json!("current"),
        "{status}"
    );
    assert_eq!(
        status["schema_outdated"],
        serde_json::json!(false),
        "{status}"
    );
    assert_eq!(
        status["missing_indexes"],
        serde_json::json!([dropped]),
        "{status}"
    );
    assert_eq!(
        status["rebuild_required"],
        serde_json::json!(true),
        "{status}"
    );
    assert_eq!(
        status["rebuild_reason"],
        serde_json::json!("missing-indexes"),
        "{status}"
    );
    let degraded = status["degraded_reason"].as_str().unwrap_or_default();
    assert!(
        degraded.contains(dropped)
            && degraded.contains("devmap build")
            && !degraded.contains("move or delete"),
        "degraded_reason must name the index and advise `devmap build` safely: {status}"
    );
    assert_eq!(
        std::fs::read(&db).unwrap(),
        before_bytes,
        "status must not mutate the store file"
    );
    assert!(!index_exists(&db, dropped), "status must remain read-only");

    // 2. `devmap doctor --json` surfaces missing_indexes and store_index_warning directly
    // while keeping edge_confidence_mismatches: null and remaining read-only.
    let doctor = run_json(&root, &["--json", "doctor"]);
    assert_eq!(
        doctor["missing_indexes"],
        serde_json::json!([dropped]),
        "{doctor}"
    );
    let index_warning = doctor["store_index_warning"].as_str().unwrap_or_default();
    assert!(
        index_warning.contains(dropped)
            && index_warning.contains("devmap build")
            && !index_warning.contains("move or delete"),
        "store_index_warning must name the index and advise `devmap build`: {doctor}"
    );
    assert!(
        doctor["search_index_warning"].is_null(),
        "missing declared B-tree index must not populate search_index_warning: {doctor}"
    );
    assert!(
        doctor["search_index_damaged"].is_null(),
        "missing declared B-tree index must not set search_index_damaged: {doctor}"
    );
    let diagnostics = doctor["diagnostics"]
        .as_array()
        .expect("doctor must emit canonical diagnostics array");
    assert!(
        diagnostics.iter().any(|d| d["code"] == "store_index"),
        "diagnostics must include store_index entry: {doctor}"
    );
    assert!(
        !diagnostics.iter().any(|d| d["code"] == "search_index"),
        "diagnostics must not include search_index for missing declared index: {doctor}"
    );
    assert!(
        doctor["edge_confidence_mismatches"].is_null(),
        "edge_confidence_mismatches stays null when the store could not open: {doctor}"
    );
    let edge_warning = doctor["edge_confidence_warning"]
        .as_str()
        .unwrap_or_default();
    assert!(
        edge_warning.contains("unknown"),
        "edge_confidence_warning keeps the three-state unknown contract: {doctor}"
    );
    assert_eq!(
        std::fs::read(&db).unwrap(),
        before_bytes,
        "doctor must not mutate the store file"
    );
    assert!(!index_exists(&db, dropped), "doctor must remain read-only");

    // 3. `devmap status --auto-rebuild --json` runs `devmap build`, heals the index,
    // and returns a healthy ready status.
    let healed = run_json(&root, &["--json", "status", "--auto-rebuild"]);
    assert_eq!(healed["auto_rebuilt"], serde_json::json!(true), "{healed}");
    assert_eq!(healed["reader_ready"], serde_json::json!(true), "{healed}");
    assert_eq!(healed["query_ready"], serde_json::json!(true), "{healed}");
    assert_eq!(
        healed["rebuild_required"],
        serde_json::json!(false),
        "{healed}"
    );
    assert!(
        index_exists(&db, dropped),
        "auto-rebuild must heal the dropped index"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn doctor_reports_null_missing_indexes_when_store_is_absent_or_incompatible() {
    let absent_root = fixture("doctor-absent");
    let absent = run_json(&absent_root, &["--json", "doctor"]);
    assert!(
        absent["missing_indexes"].is_null(),
        "missing_indexes must be null when no store exists: {absent}"
    );
    assert!(
        absent["store_index_warning"].is_null(),
        "store_index_warning must be null when no store exists: {absent}"
    );
    assert!(absent["edge_confidence_mismatches"].is_null());
    assert!(
        absent["edge_confidence_warning"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown"),
        "{absent}"
    );

    let future_root = fixture("doctor-future-schema");
    let future_db = devmap_extract::paths::store_path(&future_root);
    std::fs::create_dir_all(future_db.parent().unwrap()).unwrap();
    {
        let conn = rusqlite::Connection::open(&future_db).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
    }
    let future = run_json(&future_root, &["--json", "doctor"]);
    assert!(
        future["missing_indexes"].is_null(),
        "missing_indexes must be null for incompatible schema: {future}"
    );
    assert!(
        future["store_index_warning"].is_null(),
        "store_index_warning must be null for incompatible schema: {future}"
    );
    assert!(future["edge_confidence_mismatches"].is_null());
    assert!(
        future["edge_confidence_warning"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown"),
        "{future}"
    );

    let _ = std::fs::remove_dir_all(&absent_root);
    let _ = std::fs::remove_dir_all(&future_root);
}
