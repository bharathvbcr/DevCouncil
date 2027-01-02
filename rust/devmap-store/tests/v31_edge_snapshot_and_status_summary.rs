//! Integration tests for schema v33 (edge snapshot and status summary):
//! - Persisted `GenerationEdges` binary snapshot (`generation_edge_snapshots`)
//! - Persisted per-generation status summary (`generation_status_summary`)
//! - O(1) partial-index guards for out-of-band SQL mutations
//! - Safe fallback on missing or corrupt snapshot/summary rows
//! - Retention pruning of superseded snapshots and summaries
//! - v30 reader floor and v32 -> v33 migration
//! - Single-pass `analysis_json` parsing in `Store::status`

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::model::ResolutionKind;
use devmap_resolve::Resolver;
use devmap_store::{
    GenerationWriteOpts, ResolverStamp, Store, CURRENT_SCHEMA_VERSION, GENERATION_RETENTION,
    MIN_READER_SCHEMA_VERSION, SCHEMA_READER_FLOORS,
};
use rusqlite::{params, Connection};

#[allow(dead_code)]
#[path = "support/v27_shape.rs"]
mod v27_shape;
#[path = "support/v45_shape.rs"]
mod v45_shape;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v31-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_fixture(label: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = tmp_dir(label);
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("alpha.py"),
        "from beta import compute\n\ndef entry():\n    return compute(1) + helper()\n\ndef helper():\n    return 2\n",
    )
    .unwrap();
    fs::write(
        repo.join("beta.py"),
        "def compute(x):\n    return double(x)\n\ndef double(y):\n    return y * 2\n",
    )
    .unwrap();

    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).expect("open store");
    commit_repo(&store, &repo, "aaa111");
    drop(store);
    (dir, repo, db)
}

fn commit_repo(store: &Store, repo: &Path, _sha: &str) -> u32 {
    let scan = devmap_extract::scan_tree(repo).expect("scan_tree");
    let extractions: Vec<Extraction> = scan
        .sources
        .iter()
        .map(|(rel, content)| extract_file(rel, content))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve_all");
    let analysis = analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(repo.to_string_lossy().to_string()),
                ..Default::default()
            },
        )
        .expect("save_generation")
}

#[test]
fn snapshot_and_summary_rows_are_persisted_and_match_fallback_exactly() {
    let (dir, _repo, db) = build_fixture("equivalence");

    // Verify both v33 tables have rows for generation 1.
    let conn = Connection::open(&db).unwrap();
    let (fmt_ver, snap_edges, blob_len): (i64, i64, i64) = conn
        .query_row(
            "SELECT format_version, edge_count, length(snapshot_blob)
               FROM generation_edge_snapshots
              WHERE generation_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("snapshot row must exist");
    assert_eq!(fmt_ver, 1);
    assert!(snap_edges > 0);
    assert!(blob_len > 0);

    let (sum_nodes, sum_edges, sum_mismatches, sum_clean): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT node_count, edge_count, edge_confidence_mismatches, payload_encoding_clean
               FROM generation_status_summary
              WHERE generation_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("status summary row must exist");
    assert!(sum_nodes > 0);
    assert_eq!(sum_edges, snap_edges);
    assert_eq!(sum_mismatches, 0);
    assert_eq!(sum_clean, 1);
    drop(conn);

    // Cold read via snapshot path.
    let store_snap = Store::open_read_only(&db).unwrap();
    let (gen_a, edges_a) = store_snap
        .generation_edges_with_id()
        .unwrap()
        .expect("edges from snapshot");
    let status_a = store_snap.status(&db.to_string_lossy()).unwrap();
    let mismatches_a = store_snap.edge_confidence_mismatches().unwrap();
    drop(store_snap);

    // Delete snapshot and summary rows to force SQL fallback path.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM generation_edge_snapshots", [])
            .unwrap();
        conn.execute("DELETE FROM generation_status_summary", [])
            .unwrap();
    }

    let store_fallback = Store::open_read_only(&db).unwrap();
    let (gen_b, edges_b) = store_fallback
        .generation_edges_with_id()
        .unwrap()
        .expect("edges from SQL fallback");
    let status_b = store_fallback.status(&db.to_string_lossy()).unwrap();
    let mismatches_b = store_fallback.edge_confidence_mismatches().unwrap();
    drop(store_fallback);

    assert_eq!(gen_a, gen_b);
    assert_eq!(edges_a.len(), edges_b.len());
    assert_eq!(edges_a.symbol_count(), edges_b.symbol_count());
    assert_eq!(
        edges_a.confidence_mismatches(),
        edges_b.confidence_mismatches()
    );
    for i in 0..edges_a.len() as u32 {
        assert_eq!(edges_a.source_file(i), edges_b.source_file(i));
        assert_eq!(edges_a.target_file(i), edges_b.target_file(i));
        assert_eq!(edges_a.source_symbol(i), edges_b.source_symbol(i));
        assert_eq!(edges_a.target_symbol(i), edges_b.target_symbol(i));
        assert_eq!(edges_a.kind(i), edges_b.kind(i));
        assert_eq!(
            edges_a.confidence(i).to_bits(),
            edges_b.confidence(i).to_bits()
        );
        assert_eq!(edges_a.resolution(i), edges_b.resolution(i));
    }
    for rank in 0..edges_a.symbol_count() as u32 {
        let sym = edges_a.symbol_at_rank(rank).unwrap();
        assert_eq!(edges_b.symbol_at_rank(rank), Some(sym));
        assert_eq!(
            edges_a.from_source_symbol(sym),
            edges_b.from_source_symbol(sym)
        );
        assert_eq!(
            edges_a.into_target_symbol(sym),
            edges_b.into_target_symbol(sym)
        );
    }

    assert_eq!(status_a.node_count, status_b.node_count);
    assert_eq!(status_a.edge_count, status_b.edge_count);
    assert_eq!(status_a.degraded_reason, status_b.degraded_reason);
    assert_eq!(mismatches_a, mismatches_b);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_or_mismatched_snapshot_blob_falls_back_cleanly() {
    let (dir, _repo, db) = build_fixture("corrupt-fallback");
    let baseline = Store::open_read_only(&db)
        .unwrap()
        .generation_edges()
        .unwrap()
        .unwrap();

    // Case 1: garbage snapshot_blob
    Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE generation_edge_snapshots SET snapshot_blob = x'deadbeef'",
            [],
        )
        .unwrap();
    let recovered = Store::open_read_only(&db)
        .unwrap()
        .generation_edges()
        .unwrap()
        .unwrap();
    assert_eq!(recovered.len(), baseline.len());

    // Case 2: wrong format_version
    Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE generation_edge_snapshots SET format_version = 999",
            [],
        )
        .unwrap();
    let recovered = Store::open_read_only(&db)
        .unwrap()
        .generation_edges()
        .unwrap()
        .unwrap();
    assert_eq!(recovered.len(), baseline.len());

    // Case 3: wrong edge_count
    Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE generation_edge_snapshots SET format_version = 1, edge_count = 999999",
            [],
        )
        .unwrap();
    let recovered = Store::open_read_only(&db)
        .unwrap()
        .generation_edges()
        .unwrap()
        .unwrap();
    assert_eq!(recovered.len(), baseline.len());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn retention_pruning_removes_superseded_snapshots_and_summaries() {
    let (dir, repo, db) = build_fixture("prune");
    let store = Store::open(&db).unwrap();
    for i in 2..=(GENERATION_RETENTION + 3) {
        fs::write(
            repo.join("beta.py"),
            format!(
                "def compute(x):\n    return double(x) + {i}\n\ndef double(y):\n    return y * 2\n"
            ),
        )
        .unwrap();
        commit_repo(&store, &repo, &format!("sha{i:04}"));
        store
            .prune_generations_except_latest(GENERATION_RETENTION)
            .unwrap();
    }
    drop(store);

    let conn = Connection::open(&db).unwrap();
    let gen_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM generations", [], |r| r.get(0))
        .unwrap();
    let snap_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM generation_edge_snapshots", [], |r| {
            r.get(0)
        })
        .unwrap();
    let summary_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM generation_status_summary", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(gen_count, GENERATION_RETENTION as i64);
    assert_eq!(snap_count, 1);
    assert_eq!(summary_count, gen_count);

    let latest_gen: i64 = conn
        .query_row("SELECT MAX(id) FROM generations", [], |r| r.get(0))
        .unwrap();
    let snap_gen: i64 = conn
        .query_row(
            "SELECT generation_id FROM generation_edge_snapshots",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(snap_gen, latest_gen);

    let orphan_snaps: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_edge_snapshots
              WHERE generation_id NOT IN (SELECT id FROM generations)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let orphan_summaries: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_status_summary
              WHERE generation_id NOT IN (SELECT id FROM generations)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orphan_snaps, 0);
    assert_eq!(orphan_summaries, 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v32_store_migrates_cleanly_to_v33_and_preserves_v30_reader_floor() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 49);
    assert!(SCHEMA_READER_FLOORS.contains(&(33, 30)));
    assert!(Store::schema_is_migratable(30));
    assert!(Store::schema_is_migratable(32));

    let (dir, _repo, db) = build_fixture("v32-compat");
    // v33 left the floor at v30. The store this build writes records its own.
    {
        let conn = Connection::open(&db).unwrap();
        let floor: i32 = conn
            .query_row("SELECT min_reader_schema FROM reader_compat", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(floor, MIN_READER_SCHEMA_VERSION);

        conn.execute_batch(v45_shape::REDUCE_TO_V45).unwrap();
        conn.execute_batch(
            "DROP TABLE generation_scoped_attribution_buckets;
             DROP TABLE generation_summary_snapshots;",
        )
        .unwrap();
        conn.execute_batch(v27_shape::REDUCE_V40_TO_V39).unwrap();
        conn.execute_batch(v27_shape::REDUCE_V39_TO_V38).unwrap();
        conn.execute_batch(v27_shape::REDUCE_V34_TO_V33).unwrap();
        conn.execute_batch(v27_shape::REDUCE_V33_TO_V32).unwrap();
        conn.execute_batch("PRAGMA user_version = 32;").unwrap();
    }

    // Read-only open on an unmigrated v32 store reports typed UnsupportedSchema(32, CURRENT_SCHEMA_VERSION).
    let ro_err = Store::open_read_only(&db)
        .err()
        .expect("read-only open of unmigrated v32 store must report UnsupportedSchema");
    assert_eq!(
        Store::unsupported_schema_versions(&ro_err),
        Some((32, CURRENT_SCHEMA_VERSION))
    );

    // Read-write open migrates v32 -> v33 -> v34 -> v35 -> v36 -> v37 -> v38 -> v39 -> v40 -> v41 -> v42 -> v43 cleanly and preserves full queryability.
    let rw = Store::open(&db).expect("v32 migrates to v43");
    let edges = rw.generation_edges().unwrap().expect("fallback edges");
    assert!(!edges.is_empty());
    let status = rw.status(&db.to_string_lossy()).unwrap();
    assert!(status.node_count > 0);
    assert_eq!(status.edge_count, edges.len());
    assert_eq!(rw.edge_confidence_mismatches().unwrap(), Some(0));
    drop(rw);

    let conn = Connection::open(&db).unwrap();
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn partial_indexes_are_used_by_query_planner_and_match_resolution_kinds() {
    let (dir, _repo, db) = build_fixture("partial-indexes");
    let conn = Connection::open(&db).unwrap();

    // 1. Unconverted payload partial index
    let plan_payloads: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT EXISTS(
                SELECT 1 FROM file_payloads
                 WHERE typeof(extraction_json) <> 'blob' OR entry_wiring_json IS NULL
            )",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan_payloads
            .iter()
            .any(|line| line.contains("idx_file_payloads_unconverted")),
        "expected idx_file_payloads_unconverted in plan: {plan_payloads:?}"
    );

    // 2. Missing resolution partial index
    let plan_missing_res: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT EXISTS(
                SELECT 1 FROM edge_rows WHERE valid_to IS NULL AND resolution IS NULL
            )",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan_missing_res
            .iter()
            .any(|line| line.contains("idx_edge_rows_missing_resolution")),
        "expected idx_edge_rows_missing_resolution in plan: {plan_missing_res:?}"
    );

    // 3. Confidence mismatch partial index matches every ResolutionKind::ALL entry
    let ladder: String = ResolutionKind::ALL
        .iter()
        .map(|kind| {
            format!(
                " WHEN '{}' THEN {}",
                kind.label(),
                kind.confidence().to_millis()
            )
        })
        .collect();
    let mismatch_sql = format!(
        "EXPLAIN QUERY PLAN SELECT EXISTS(
            SELECT 1 FROM edge_rows
             WHERE valid_to IS NULL AND resolution IS NOT NULL
               AND CAST(ROUND(confidence * 1000) AS INTEGER) != CASE resolution{ladder} ELSE -1 END
        )"
    );
    let plan_mismatch: Vec<String> = conn
        .prepare(&mismatch_sql)
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan_mismatch
            .iter()
            .any(|line| line.contains("idx_edge_rows_confidence_mismatch")),
        "expected idx_edge_rows_confidence_mismatch in plan: {plan_mismatch:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn status_parses_analysis_json_once_and_preserves_resolver_stamp_semantics() {
    let (dir, _repo, db) = build_fixture("analysis-once");
    let store = Store::open(&db).unwrap();

    // Status populates cached latest_analysis_status and latest_resolution_rate.
    let status = store.status(&db.to_string_lossy()).unwrap();
    assert_eq!(status.resolver_stamp, Ok(ResolverStamp::Current));
    assert!(store.latest_analysis_status().unwrap().is_some());
    let _ = store.latest_resolution_rate().unwrap();

    // Malformed duplicate resolver_epoch
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE generations SET analysis_json = ?1 WHERE id = 1",
        params![r#"{"resolver_epoch":"1","resolver_epoch":"2","status":"Ok"}"#],
    )
    .unwrap();
    let status_dup = store.status(&db.to_string_lossy()).unwrap();
    assert_eq!(status_dup.resolver_stamp, Ok(ResolverStamp::Malformed));

    // Unreadable invalid JSON
    conn.execute(
        "UPDATE generations SET analysis_json = ?1 WHERE id = 1",
        params!["{not valid json"],
    )
    .unwrap();
    let status_bad = store.status(&db.to_string_lossy()).unwrap();
    assert_eq!(status_bad.resolver_stamp, Ok(ResolverStamp::Unreadable));

    // Valid non-object JSON -> Unrecorded
    conn.execute(
        "UPDATE generations SET analysis_json = ?1 WHERE id = 1",
        params!["[1, 2, 3]"],
    )
    .unwrap();
    let status_arr = store.status(&db.to_string_lossy()).unwrap();
    assert_eq!(status_arr.resolver_stamp, Ok(ResolverStamp::Unrecorded));

    let _ = fs::remove_dir_all(&dir);
}
