//! Tests for tiered FTS5 health probes and additive `generation_analysis_meta`.
//!
//! Verifies:
//! 1. `MIN_READER_SCHEMA_VERSION == 30` and `CURRENT_SCHEMA_VERSION == 45`.
//! 2. Hot paths (`search_index_unreadable`, `search_index_damage`, `status`,
//!    `status_without_freshness_walk`) use the O(1) readability probe and skip
//!    the 15-table `PRAGMA integrity_check` and 3-index `fts5vocab` scans,
//!    while `search_index_damage_deep` and `status_deep` run all deep passes.
//! 3. `Store::latest_analysis_status` reads from `generation_analysis_meta`
//!    without scanning `generations.analysis_json` and falls back cleanly when
//!    the row or table is absent (older v30..v45 stores).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_store::{Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use rusqlite::Connection;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-tiered-fts5-meta-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_multi_segment_store(tag: &str) -> (PathBuf, PathBuf) {
    let dir = tmp_dir(tag);
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    // First generation establishes an early symbol (`aaa_probe_anchor`) in one
    // FTS5 segment.
    let src_a = "def aaa_probe_anchor():\n    return 1\n";
    let ext_a = vec![devmap_extract::extract_file("src/a_first.py", src_a)];
    let mut resolver_a = devmap_resolve::Resolver::new();
    resolver_a.index_extractions(&ext_a);
    let res_a = resolver_a.resolve_all(&ext_a).unwrap();
    let ana_a = devmap_analyze::analyze(&ext_a, &res_a);
    store.save_generation(&ext_a, &res_a, &ana_a).unwrap();

    // Second generation adds a large second file whose symbols land in a later
    // leaf block of `nodes_fts` once optimized, distinct from `aaa_probe_anchor`.
    let src_z: String = (0..1500)
        .map(|n| format!("def zzz_tail_segment_symbol_{n:04}():\n    return {n}\n\n"))
        .collect();
    let ext_b = vec![
        devmap_extract::extract_file("src/a_first.py", src_a),
        devmap_extract::extract_file("src/z_tail.py", &src_z),
    ];
    let mut resolver_b = devmap_resolve::Resolver::new();
    resolver_b.index_extractions(&ext_b);
    let res_b = resolver_b.resolve_all(&ext_b).unwrap();
    let ana_b = devmap_analyze::analyze(&ext_b, &res_b);
    store.save_generation(&ext_b, &res_b, &ana_b).unwrap();
    store.checkpoint_wal().unwrap();
    drop(store);
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("INSERT INTO nodes_fts(nodes_fts) VALUES('optimize')", [])
            .unwrap();
    }
    (dir, db)
}

#[test]
fn min_reader_schema_version_remains_30() {
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    assert_eq!(CURRENT_SCHEMA_VERSION, 45);
}

#[test]
fn hot_paths_skip_deep_segment_scan_while_deep_paths_detect_subtle_corruption() {
    let (dir, db) = build_multi_segment_store("tiered-probe");

    // Healthy store: both default and deep checks pass.
    {
        let reader = Store::open_read_only(&db).unwrap();
        assert!(reader.search_index_unreadable().unwrap().is_none());
        assert!(reader.search_index_damage().unwrap().is_none());
        assert!(reader.search_index_damage_deep().unwrap().is_none());
        let st = reader
            .status_without_freshness_walk(&db.display().to_string())
            .unwrap();
        assert!(!st.search_index_damaged);
        let st_deep = reader
            .status_without_freshness_walk_deep(&db.display().to_string())
            .unwrap();
        assert!(!st_deep.search_index_damaged);
    }

    // Corrupt only the highest non-structure leaf block in `nodes_fts_data`
    // (leaving `aaa_probe_anchor`'s segment intact).
    {
        let conn = Connection::open(&db).unwrap();
        let block_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes_fts_data WHERE id > 10",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            block_count >= 2,
            "fixture must produce at least two non-structure FTS5 segment blocks, got {block_count}"
        );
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

    let reader = Store::open_read_only(&db).unwrap();
    // Default hot paths do NOT run 15-table PRAGMA integrity_check or fts5vocab
    // segment scans, so the O(1) probe on `aaa_probe_anchor` succeeds.
    assert!(
        reader.search_index_unreadable().unwrap().is_none(),
        "hot-path search_index_unreadable must not scan all fts5vocab segments"
    );
    assert!(
        reader.search_index_damage().unwrap().is_none(),
        "default search_index_damage must not scan all fts5vocab segments"
    );
    let default_status = reader
        .status_without_freshness_walk(&db.display().to_string())
        .unwrap();
    assert!(!default_status.search_index_damaged);

    // Deep diagnostic paths MUST detect the subtle segment block corruption.
    let deep_damage = reader
        .search_index_damage_deep()
        .unwrap()
        .expect("search_index_damage_deep must detect non-structure segment corruption");
    assert!(
        deep_damage.contains("nodes_fts"),
        "expected nodes_fts in deep damage reason: {deep_damage}"
    );
    let deep_status = reader
        .status_without_freshness_walk_deep(&db.display().to_string())
        .unwrap();
    assert!(
        deep_status.search_index_damaged,
        "status_without_freshness_walk_deep must set search_index_damaged=true"
    );
    assert!(
        deep_status
            .degraded_reason
            .as_deref()
            .is_some_and(|r| r.contains("nodes_fts")),
        "status_deep degraded_reason must name nodes_fts: {:?}",
        deep_status.degraded_reason
    );

    // Querying a term in the corrupted segment still triggers `fts_verdict` -> typed FtsDamage.
    let err = reader
        .search_page("zzz_tail_segment_symbol", 100)
        .expect_err("query over corrupted segment must fail");
    assert!(
        Store::sqlite_error_is_full_text_damage(&err),
        "fts_verdict must classify segment corruption as FtsDamage, got: {err}"
    );
    drop(reader);

    // Repair recovers the store cleanly.
    Store::open(&db).unwrap().repair_fts().unwrap();
    let repaired = Store::open_read_only(&db).unwrap();
    assert!(repaired.search_index_damage_deep().unwrap().is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn latest_analysis_status_reads_additive_meta_and_falls_back_cleanly() {
    let (dir, db) = build_multi_segment_store("analysis-meta");

    // 1. Verify additive `generation_analysis_meta` row was written on commit.
    let expected_status = {
        let reader = Store::open_read_only(&db).unwrap();
        reader
            .latest_analysis_status()
            .unwrap()
            .expect("status present")
    };
    let original_analysis_json: String = {
        let conn = Connection::open(&db).unwrap();
        let meta_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM generation_analysis_meta", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(meta_count >= 1, "generation_analysis_meta row must exist");
        conn.query_row(
            "SELECT analysis_json FROM generations ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };

    // 2. Corrupt `generations.analysis_json` while leaving `generation_analysis_meta`
    //    intact. A fresh cold Store::open_read_only must recover the exact
    //    `AnalysisStatus` from `generation_analysis_meta` without parsing `analysis_json`.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE generations SET analysis_json = '{not-valid-json'
              WHERE id = (SELECT MAX(id) FROM generations)",
            [],
        )
        .unwrap();
    }
    {
        let cold = Store::open_read_only(&db).unwrap();
        let fast_status = cold
            .latest_analysis_status()
            .unwrap()
            .expect("must read AnalysisStatus from generation_analysis_meta");
        assert_eq!(
            serde_json::to_value(&fast_status).unwrap(),
            serde_json::to_value(&expected_status).unwrap()
        );
    }

    // 3. Restore `analysis_json` and delete rows from `generation_analysis_meta`:
    //    must fall back cleanly to `analysis_json -> '$.status'`.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE generations SET analysis_json = ?1
              WHERE id = (SELECT MAX(id) FROM generations)",
            [&original_analysis_json],
        )
        .unwrap();
        conn.execute("DELETE FROM generation_analysis_meta", [])
            .unwrap();
    }
    {
        let cold = Store::open_read_only(&db).unwrap();
        let fallback_status = cold
            .latest_analysis_status()
            .unwrap()
            .expect("must fall back to analysis_json when meta row is absent");
        assert_eq!(
            serde_json::to_value(&fallback_status).unwrap(),
            serde_json::to_value(&expected_status).unwrap()
        );
    }

    // 4. Drop `generation_analysis_meta` entirely (simulating a pre-meta v30..v45
    //    store): read-only open, `latest_analysis_status`, and `status` all work.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DROP TABLE generation_analysis_meta")
            .unwrap();
    }
    {
        let cold = Store::open_read_only(&db).unwrap();
        let legacy_status = cold
            .latest_analysis_status()
            .unwrap()
            .expect("must fall back when generation_analysis_meta table is absent");
        assert_eq!(
            serde_json::to_value(&legacy_status).unwrap(),
            serde_json::to_value(&expected_status).unwrap()
        );
        let st = cold
            .status_without_freshness_walk(&db.display().to_string())
            .unwrap();
        assert!(!st.search_index_damaged);
    }

    let _ = fs::remove_dir_all(&dir);
}
