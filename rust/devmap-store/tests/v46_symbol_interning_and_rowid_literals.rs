//! Schema v46: shared `symbols` interning dictionary across `edge_rows_v2`,
//! `unresolved_rows_v2`, and `payload_literals_v2`, plus integer-rowid
//! `payload_literals_v2` with compatibility views preserving
//! `MIN_READER_SCHEMA_VERSION = 30`.

#[allow(dead_code)]
#[path = "support/v27_shape.rs"]
mod v27_shape;

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::schema::{
    CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION, SCHEMA_READER_FLOORS,
};
use devmap_store::Store;
use rusqlite::{params, Connection};

fn tmp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("devmap-v46-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn build_corpus(
    files: &[(&str, &str)],
) -> (
    Vec<devmap_extract::model::Extraction>,
    devmap_resolve::ResolutionResult,
    devmap_analyze::AnalysisSummary,
) {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = analyze(&extractions, &resolution);
    (extractions, resolution, analysis)
}

fn explain_plan(conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> String {
    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap_or_else(|err| panic!("explain failed for `{sql}`: {err}"));
    stmt.query_map(params, |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join(" | ")
}

fn table_columns(conn: &Connection, name: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({name})"))
        .expect("table_info");
    stmt.query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn v46_preserves_reader_floor_30_and_legacy_view_contracts() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 46);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    assert_eq!(SCHEMA_READER_FLOORS.last(), Some(&(46, 30)));

    let dir = tmp_dir("reader-contract");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).expect("open store");

    let files = [
        (
            "src/alpha/service.py",
            "def alpha_helper():\n    return 'token:alpha'\n",
        ),
        (
            "src/beta/worker.py",
            "from src.alpha.service import alpha_helper\n\n\
             def beta_worker():\n    x = 'token:alpha'\n    unknown_sink(x)\n    return alpha_helper()\n",
        ),
    ];
    let (extractions, resolution, analysis) = build_corpus(&files);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");

    let conn = Connection::open(&db).expect("raw conn");
    let uv: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let floor: i32 = conn
        .query_row(
            "SELECT min_reader_schema FROM reader_compat WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(uv, 46);
    assert_eq!(floor, 30);

    // Legacy relation names exist as views with the exact v45 column contract.
    for (view, expected_cols) in [
        (
            "edge_rows",
            vec![
                "edge_id",
                "source_file_id",
                "target_file_id",
                "source_symbol",
                "target_symbol",
                "edge_kind",
                "confidence",
                "resolution",
                "candidate_total",
                "valid_from",
                "valid_to",
            ],
        ),
        (
            "unresolved_rows",
            vec![
                "unresolved_id",
                "source_file_id",
                "source_symbol",
                "callee_name",
                "reason_id",
                "classification_id",
                "receiver",
                "valid_from",
                "valid_to",
            ],
        ),
        (
            "payload_literals",
            vec![
                "payload_id",
                "line",
                "span_start",
                "value",
                "qualified_name",
                "symbol_name",
            ],
        ),
    ] {
        let obj_type: String = conn
            .query_row(
                "SELECT type FROM sqlite_master WHERE name = ?1",
                [view],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(obj_type, "view", "{view} must be a compatibility view");
        assert_eq!(table_columns(&conn, view), expected_cols);
    }

    // Legacy views return 100% identical rows to upgraded _v2 readers.
    let view_edges: Vec<(String, String, String, String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT sp.path, tp.path, ge.source_symbol, ge.target_symbol, ge.edge_kind
                   FROM generation_edges ge
                   JOIN paths sp ON sp.id = ge.source_file_id
                   JOIN paths tp ON tp.id = ge.target_file_id
                  WHERE ge.generation_id = (SELECT MAX(id) FROM generations)
                  ORDER BY sp.path, tp.path, ge.source_symbol, ge.target_symbol, ge.edge_kind",
            )
            .unwrap();
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    };
    let mut store_edges: Vec<(String, String, String, String, String)> = store
        .latest_edges(0.0)
        .unwrap()
        .into_iter()
        .map(|e| {
            (
                e.source_file,
                e.target_file,
                e.source_symbol,
                e.target_symbol,
                e.edge_kind,
            )
        })
        .collect();
    store_edges.sort();
    assert_eq!(view_edges, store_edges);
    assert!(!view_edges.is_empty());

    let view_literals: Vec<(String, String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT value, qualified_name, symbol_name
                   FROM generation_literals
                  WHERE generation_id = (SELECT MAX(id) FROM generations)
                    AND value = 'token:alpha'
                  ORDER BY qualified_name, symbol_name",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let exact_page = store
        .search_literals("token:alpha", true, 100)
        .unwrap()
        .expect("literal page");
    let mut store_literals: Vec<(String, String, String)> = exact_page
        .rows
        .iter()
        .map(|s| {
            (
                s.value.clone(),
                s.qualified_name.clone(),
                s.symbol_name.clone(),
            )
        })
        .collect();
    store_literals.sort();
    assert_eq!(view_literals, store_literals);
    assert_eq!(exact_page.total, 2);

    let sub_page = store
        .search_literals("token:", false, 100)
        .unwrap()
        .expect("substring page");
    assert_eq!(sub_page.total, 2);

    // Read-only open works cleanly.
    let ro = Store::open_read_only(&db).expect("open_read_only");
    assert_eq!(ro.latest_edges(0.0).unwrap().len(), store_edges.len());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v46_query_plans_use_compact_v2_indexes() {
    let dir = tmp_dir("query-plans");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).expect("open store");
    let files = [
        (
            "a.py",
            "def f():\n    s = 'needle_val'\n    mystery_call(s)\n    return s\n",
        ),
        ("b.py", "from a import f\ndef g():\n    return f()\n"),
    ];
    let (extractions, resolution, analysis) = build_corpus(&files);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");

    let conn = Connection::open(&db).expect("raw conn");

    // 1. Exact literal search uses idx_payload_literals_value on payload_literals_v2.
    let literal_exact_plan = explain_plan(
        &conn,
        "SELECT l.literal_id, l.value
           FROM payload_literals_v2 l
           JOIN file_rows r ON r.payload_id = l.payload_id
          WHERE r.valid_to IS NULL AND l.value = ?1",
        &[&"needle_val"],
    );
    assert!(
        literal_exact_plan.contains("idx_payload_literals_value"),
        "expected exact literal search to use idx_payload_literals_value, got: {literal_exact_plan}"
    );

    // 2. Payload-scoped literal delete uses idx_payload_literals_payload.
    let literal_delete_plan = explain_plan(
        &conn,
        "DELETE FROM payload_literals_v2 WHERE payload_id = ?1",
        &[&1i64],
    );
    assert!(
        literal_delete_plan.contains("idx_payload_literals_payload"),
        "expected payload literal delete to use idx_payload_literals_payload, got: {literal_delete_plan}"
    );

    // 3. Keyed unresolved lookup by source_symbol_id uses idx_unresolved_rows_source_symbol.
    let unresolved_symbol_plan = explain_plan(
        &conn,
        "SELECT u.unresolved_id, u.callee_name
           FROM unresolved_rows_v2 u
          WHERE u.valid_to IS NULL
            AND u.source_symbol_id IN (SELECT id FROM symbols WHERE name IN (?1))",
        &[&"a.py::f"],
    );
    assert!(
        unresolved_symbol_plan.contains("idx_unresolved_rows_source_symbol"),
        "expected keyed unresolved lookup to use idx_unresolved_rows_source_symbol, got: {unresolved_symbol_plan}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v45_to_v46_migration_preserves_all_edges_unresolved_and_literals() {
    let dir = tmp_dir("v45-migrate");
    let db = dir.join("devmap.sqlite");
    let files = [
        ("pkg/core.py", "def core_fn():\n    return 'cfg:prod'\n"),
        (
            "pkg/app.py",
            "from pkg.core import core_fn\n\n\
             def run_app():\n    v = 'cfg:prod'\n    unres_hook(v)\n    return core_fn()\n",
        ),
    ];
    let (extractions, resolution, analysis) = build_corpus(&files);
    let (before_edges, before_unresolved, before_literals) = {
        let store = Store::open(&db).expect("open store");
        store
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save");
        let edges = store.latest_edges(0.0).unwrap();
        let unres = store.latest_unresolved(1000).unwrap();
        let lits = store
            .search_literals("cfg:prod", true, 100)
            .unwrap()
            .expect("literal page")
            .rows;
        (edges, unres, lits)
    };
    assert!(!before_edges.is_empty());
    assert!(!before_unresolved.is_empty());
    assert!(!before_literals.is_empty());

    // Reduce to v45.
    {
        let conn = Connection::open(&db).expect("raw conn");
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(v27_shape::REDUCE_V46_TO_V45).unwrap();
        conn.execute_batch("PRAGMA user_version = 45;").unwrap();
    }

    // Reopen migrates v45 -> v46.
    let migrated = Store::open(&db).expect("migrate v45 -> v46");
    assert_eq!(migrated.latest_edges(0.0).unwrap(), before_edges);
    assert_eq!(migrated.latest_unresolved(1000).unwrap(), before_unresolved);
    let after_literals = migrated
        .search_literals("cfg:prod", true, 100)
        .unwrap()
        .expect("literal page")
        .rows;
    assert_eq!(after_literals, before_literals);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pruning_retires_unreferenced_symbols_without_dangling_foreign_keys() {
    let dir = tmp_dir("symbol-prune");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).expect("open store");

    let gen1_files = [
        (
            "ephemeral.py",
            "def ephemeral_only_symbol():\n    x = 'ephemeral_lit'\n    ephemeral_callee(x)\n    return x\n",
        ),
        (
            "keeper.py",
            "def keeper_symbol():\n    return 'keeper_lit'\n",
        ),
    ];
    let (e1, r1, a1) = build_corpus(&gen1_files);
    store.save_generation(&e1, &r1, &a1).expect("save g1");

    let gen2_files = [(
        "keeper.py",
        "def keeper_symbol():\n    return 'keeper_lit'\n",
    )];
    let (e2, r2, a2) = build_corpus(&gen2_files);
    store.save_generation(&e2, &r2, &a2).expect("save g2");

    let conn = Connection::open(&db).expect("raw conn");
    let before_ephemeral: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols WHERE name LIKE '%ephemeral_only_symbol%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        before_ephemeral > 0,
        "ephemeral symbol must be interned before prune"
    );

    store.prune_generations_except_latest(1).expect("prune");

    let after_ephemeral: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols WHERE name LIKE '%ephemeral_only_symbol%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        after_ephemeral, 0,
        "unreferenced symbols must be retired on prune"
    );

    let keeper_alive: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols WHERE name LIKE '%keeper_symbol%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(keeper_alive > 0, "live symbols must survive prune");

    let fk_violations: i64 = conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |_r| Ok(1i64))
        .unwrap()
        .count() as i64;
    assert_eq!(fk_violations, 0, "no foreign key violations after prune");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v46_store_size_and_literal_index_shrink_substantially_versus_v45() {
    let dir = tmp_dir("size-regression");
    let db_v46 = dir.join("v46.sqlite");
    let db_v45 = dir.join("v45.sqlite");

    // Generate a realistic multi-file corpus with long qualified symbol names
    // repeated across edges, unresolved calls, and string literals.
    let mut owned_files: Vec<(String, String)> = Vec::new();
    owned_files.push((
        "packages/core/services/authentication/session_manager.py".to_string(),
        "def authenticate_and_issue_session_token_for_workspace():\n    return 'auth:ok'\n"
            .to_string(),
    ));
    for i in 0..40 {
        let path = format!("packages/features/billing_module_{i:02}/handlers/invoice_processor.py");
        let mut src = String::from(
            "from packages.core.services.authentication.session_manager import authenticate_and_issue_session_token_for_workspace\n\n",
        );
        src.push_str(&format!(
            "def process_customer_invoice_and_reconcile_ledger_entries_{i:02}():\n"
        ));
        for j in 0..30 {
            src.push_str(&format!(
                "    v_{j} = 'invoice_event_payload_{j:02}'\n    dispatch_external_audit_hook_{j:02}(v_{j})\n"
            ));
        }
        src.push_str("    return authenticate_and_issue_session_token_for_workspace()\n");
        owned_files.push((path, src));
    }
    let refs: Vec<(&str, &str)> = owned_files
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let (extractions, resolution, analysis) = build_corpus(&refs);

    {
        let store = Store::open(&db_v46).expect("open v46");
        store
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save v46");
        store.checkpoint_wal().expect("checkpoint");
    }

    // Copy to v45 and reduce to v45 layout so both hold identical logical data.
    fs::copy(&db_v46, &db_v45).expect("copy db");
    {
        let conn = Connection::open(&db_v45).expect("open v45");
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(v27_shape::REDUCE_V46_TO_V45).unwrap();
        conn.execute_batch("PRAGMA user_version = 45; VACUUM;")
            .unwrap();
    }
    {
        let conn = Connection::open(&db_v46).expect("open v46");
        conn.execute_batch("VACUUM;").unwrap();
    }

    let v46_bytes = fs::metadata(&db_v46).unwrap().len();
    let v45_bytes = fs::metadata(&db_v45).unwrap().len();
    assert!(
        v46_bytes < v45_bytes,
        "expected v46 ({v46_bytes} B) to be smaller than v45 ({v45_bytes} B)"
    );

    // Verify via dbstat that idx_payload_literals_value shrinks by > 40%.
    let idx_bytes = |path: &PathBuf| -> i64 {
        let conn = Connection::open(path).unwrap();
        conn.query_row(
            "SELECT COALESCE(SUM(pgsize), 0) FROM dbstat WHERE name = 'idx_payload_literals_value'",
            params![],
            |r| r.get(0),
        )
        .unwrap()
    };
    let v45_idx = idx_bytes(&db_v45);
    let v46_idx = idx_bytes(&db_v46);
    assert!(
        v46_idx * 100 < v45_idx * 60,
        "expected idx_payload_literals_value to shrink by >40%: v45={v45_idx} B, v46={v46_idx} B"
    );

    let _ = fs::remove_dir_all(&dir);
}
