//! End-to-end acceptance tests for moving the FTS5 `nodes_fts` index into the
//! sibling `devmap.fts.sqlite` sidecar database.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_extract::paths::{fts_path_for_store, store_path};
use rusqlite::Connection;
use serde_json::Value;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-fts-sidecar-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn devmap(root: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--root")
        .arg(root)
        .args(args)
        .output()
        .expect("run devmap");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn seed_repo(root: &Path) -> (PathBuf, PathBuf) {
    fs::write(
        root.join("lib.rs"),
        "pub fn alpha_sidecar_target() -> i32 { 42 }\npub fn beta_caller() -> i32 { alpha_sidecar_target() }\n",
    )
    .unwrap();
    let (ok, stdout, stderr) = devmap(root, &["build", "."]);
    assert!(ok, "devmap build failed: {stdout}\n{stderr}");
    let db = store_path(root);
    let fts = fts_path_for_store(&db);
    assert!(db.is_file(), "expected devmap.sqlite at {}", db.display());
    assert!(
        fts.is_file(),
        "expected devmap.fts.sqlite at {}",
        fts.display()
    );
    // Verify schema v31: nodes_fts is NOT in devmap.sqlite, and IS in devmap.fts.sqlite.
    {
        let conn = Connection::open(&db).unwrap();
        let in_primary: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'nodes_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(in_primary, 0, "nodes_fts must not exist in devmap.sqlite");
    }
    {
        let conn = Connection::open(&fts).unwrap();
        let in_sidecar: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'nodes_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(in_sidecar, 1, "nodes_fts must exist in devmap.fts.sqlite");
    }
    (db, fts)
}

#[test]
fn corrupt_fts_sidecar_isolates_damage_and_repair_fts_leaves_primary_untouched() {
    let root = scratch("corrupt-repair");
    let (db, fts) = seed_repo(&root);

    // Corrupt devmap.fts.sqlite with non-SQLite garbage.
    fs::write(&fts, b"corrupt-fts-sidecar-bytes").unwrap();

    // Non-search queries succeed while search returns FTS damage naming `devmap repair --fts`.
    let (impact_ok, impact_out, impact_err) =
        devmap(&root, &["--json", "impact", "alpha_sidecar_target"]);
    assert!(
        impact_ok,
        "non-search query must succeed when FTS sidecar is corrupt: {impact_out}\n{impact_err}"
    );

    let (search_ok, search_out, search_err) = devmap(&root, &["search", "alpha_sidecar_target"]);
    assert!(
        !search_ok,
        "search must fail when FTS sidecar is corrupt: {search_out}\n{search_err}"
    );
    let combined = format!("{search_out}\n{search_err}");
    assert!(
        combined.contains("devmap repair --fts"),
        "search failure must name `devmap repair --fts`: {combined}"
    );

    // `devmap doctor --json` reports FTS damage strictly read-only.
    let db_bytes_before = fs::read(&db).unwrap();
    let db_mtime_before = fs::metadata(&db).unwrap().modified().unwrap();

    let (doc_ok, doc_out, doc_err) = devmap(&root, &["--json", "doctor"]);
    assert!(doc_ok, "devmap doctor failed: {doc_out}\n{doc_err}");
    let doc: Value = serde_json::from_str(&doc_out).unwrap();
    assert_eq!(doc["search_index_damaged"], Value::Bool(true), "{doc}");
    assert!(
        doc["search_index_warning"]
            .as_str()
            .unwrap_or_default()
            .contains("devmap repair --fts"),
        "{doc}"
    );
    assert_eq!(fs::read(&db).unwrap(), db_bytes_before);

    // `devmap repair --fts` rebuilds devmap.fts.sqlite WITHOUT modifying devmap.sqlite.
    let (rep_ok, rep_out, rep_err) = devmap(&root, &["--json", "repair", "--fts"]);
    assert!(rep_ok, "devmap repair --fts failed: {rep_out}\n{rep_err}");
    assert_eq!(
        fs::read(&db).unwrap(),
        db_bytes_before,
        "devmap repair --fts must not modify devmap.sqlite bytes"
    );
    assert_eq!(
        fs::metadata(&db).unwrap().modified().unwrap(),
        db_mtime_before,
        "devmap repair --fts must not modify devmap.sqlite mtime"
    );

    // Search and doctor are healthy again.
    let (search_ok2, search_out2, search_err2) =
        devmap(&root, &["--json", "search", "alpha_sidecar_target"]);
    assert!(
        search_ok2,
        "search must succeed after repair --fts: {search_out2}\n{search_err2}"
    );
    assert!(
        search_out2.contains("alpha_sidecar_target"),
        "repaired search must find alpha_sidecar_target: {search_out2}"
    );

    let (doc_ok2, doc_out2, _) = devmap(&root, &["--json", "doctor"]);
    assert!(doc_ok2);
    let doc2: Value = serde_json::from_str(&doc_out2).unwrap();
    assert_eq!(doc2["search_index_damaged"], Value::Bool(false), "{doc2}");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn missing_wrong_epoch_and_lagging_generation_sidecar_are_detected_and_reconciled() {
    let root = scratch("meta-mismatch");
    let (_db, fts) = seed_repo(&root);

    // 1. Missing sidecar: detected by search & doctor; doctor does NOT recreate it.
    fs::remove_file(&fts).unwrap();
    let (search_ok, _, search_err) = devmap(&root, &["search", "alpha_sidecar_target"]);
    assert!(!search_ok, "missing FTS sidecar must fail search");
    assert!(search_err.contains("devmap repair --fts"), "{search_err}");
    let (doc_ok, doc_out, _) = devmap(&root, &["--json", "doctor"]);
    assert!(doc_ok);
    let doc: Value = serde_json::from_str(&doc_out).unwrap();
    assert_eq!(doc["search_index_damaged"], Value::Bool(true), "{doc}");
    assert!(
        !fts.exists(),
        "devmap doctor must remain strictly read-only and never recreate devmap.fts.sqlite"
    );
    let (rep_ok, _, rep_err) = devmap(&root, &["repair", "--fts"]);
    assert!(rep_ok, "repair --fts failed: {rep_err}");
    assert!(devmap(&root, &["search", "alpha_sidecar_target"]).0);

    // 2. Wrong store_epoch in fts_meta: detected as FtsDamage and reconciled by repair --fts.
    {
        let conn = Connection::open(&fts).unwrap();
        conn.execute(
            "UPDATE fts_meta SET store_epoch = '00000000000000000000000000000000'",
            [],
        )
        .unwrap();
    }
    let (search_ok, _, search_err) = devmap(&root, &["search", "alpha_sidecar_target"]);
    assert!(!search_ok, "wrong store_epoch must fail search");
    assert!(search_err.contains("devmap repair --fts"), "{search_err}");
    let (rep_ok, _, rep_err) = devmap(&root, &["repair", "--fts"]);
    assert!(rep_ok, "repair --fts failed: {rep_err}");
    assert!(devmap(&root, &["search", "alpha_sidecar_target"]).0);

    // 3. Lagging generation_id in fts_meta: detected as FtsDamage and reconciled by repair --fts.
    {
        let conn = Connection::open(&fts).unwrap();
        conn.execute("UPDATE fts_meta SET generation_id = 0", [])
            .unwrap();
    }
    let (search_ok, _, search_err) = devmap(&root, &["search", "alpha_sidecar_target"]);
    assert!(!search_ok, "lagging generation_id must fail search");
    assert!(search_err.contains("devmap repair --fts"), "{search_err}");
    let (rep_ok, _, rep_err) = devmap(&root, &["repair", "--fts"]);
    assert!(rep_ok, "repair --fts failed: {rep_err}");
    assert!(devmap(&root, &["search", "alpha_sidecar_target"]).0);

    let _ = fs::remove_dir_all(root);
}

#[test]
fn repair_fts_verifies_worktree_ownership_before_touching_sidecar() {
    let base = scratch("ownership");
    let owner = base.join("owner");
    let foreign = base.join("foreign");
    fs::create_dir_all(&owner).unwrap();
    fs::create_dir_all(&foreign).unwrap();

    let (owner_db, owner_fts) = seed_repo(&owner);
    fs::write(&owner_fts, b"corrupt-owned-fts").unwrap();
    let fts_before = fs::read(&owner_fts).unwrap();

    // Invoking `devmap --root <foreign> --db <owner_db> repair --fts` must refuse
    // before unlinking or modifying owner's FTS sidecar.
    let (ok, stdout, stderr) = devmap(
        &foreign,
        &["--db", &owner_db.display().to_string(), "repair", "--fts"],
    );
    assert!(
        !ok,
        "foreign worktree must be refused before repairing owner's FTS sidecar: {stdout}\n{stderr}"
    );
    assert_eq!(
        fs::read(&owner_fts).unwrap(),
        fts_before,
        "refused foreign repair --fts must not unlink or modify owner's devmap.fts.sqlite"
    );

    let _ = fs::remove_dir_all(base);
}

#[test]
fn doctor_creates_neither_store_nor_sidecar_in_unindexed_repo() {
    let root = scratch("doctor-empty");
    let (ok, stdout, stderr) = devmap(&root, &["--json", "doctor"]);
    assert!(ok, "devmap doctor failed: {stdout}\n{stderr}");
    let db = store_path(&root);
    let fts = fts_path_for_store(&db);
    assert!(!db.exists(), "doctor must not create devmap.sqlite");
    assert!(!fts.exists(), "doctor must not create devmap.fts.sqlite");
    let _ = fs::remove_dir_all(root);
}
