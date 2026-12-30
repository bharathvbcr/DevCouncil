//! Schema 49: `body_sketch` blobs move into deduplicated `body_sketches`,
//! `payload_nodes` text (`name`, `qualified_name`) and `clone_block_rows.block_kind`
//! are interned via `symbol_texts`, and `idx_payload_nodes_name` is replaced by
//! the integer index `idx_node_rows_name` on `node_rows(name_id)`.

#[path = "support/v45_shape.rs"]
mod v45_shape;

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::Resolver;
use devmap_store::{Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use rusqlite::Connection;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap-v49-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const RICH_BODY_A: &str = r#"
def process_orders(orders, tax_rate, discount_floor):
    total = 0.0
    flagged = []
    for order in orders:
        subtotal = order.quantity * order.unit_price
        if subtotal > discount_floor:
            discounted = subtotal * 0.90
            total += discounted * (1.0 + tax_rate)
            flagged.append((order.id, discounted, "vip"))
        elif subtotal > 0:
            total += subtotal * (1.0 + tax_rate)
            flagged.append((order.id, subtotal, "standard"))
        else:
            flagged.append((order.id, 0.0, "empty"))
    summary = {
        "count": len(orders),
        "total": round(total, 2),
        "flagged": len(flagged),
    }
    return summary, flagged

def helper_alpha(value, scale):
    result = value * scale
    if result > 100:
        return result - 10
    return result + 1
"#;

/// Structurally identical to `process_orders` in `RICH_BODY_A` so sketches
/// deduplicate across files and both symbol clones and block clones fire.
const RICH_BODY_B: &str = r#"
def process_orders(orders, tax_rate, discount_floor):
    total = 0.0
    flagged = []
    for order in orders:
        subtotal = order.quantity * order.unit_price
        if subtotal > discount_floor:
            discounted = subtotal * 0.90
            total += discounted * (1.0 + tax_rate)
            flagged.append((order.id, discounted, "vip"))
        elif subtotal > 0:
            total += subtotal * (1.0 + tax_rate)
            flagged.append((order.id, subtotal, "standard"))
        else:
            flagged.append((order.id, 0.0, "empty"))
    summary = {
        "count": len(orders),
        "total": round(total, 2),
        "flagged": len(flagged),
    }
    return summary, flagged

def unique_worker(records, threshold):
    accepted = []
    rejected = []
    for rec in records:
        score = rec.weight * 3 + rec.bonus - rec.penalty
        if score >= threshold:
            accepted.append((rec.key, score, rec.tag))
        elif score > 0:
            accepted.append((rec.key, score, "marginal"))
        else:
            rejected.append((rec.key, score, "dropped"))
    return len(accepted), len(rejected), accepted, rejected
"#;

fn fixture_extractions() -> Vec<Extraction> {
    vec![
        extract_file("billing.py", RICH_BODY_A),
        extract_file("fulfillment.py", RICH_BODY_B),
    ]
}

fn commit(store: &Store, extractions: &[Extraction]) -> u32 {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation(extractions, &resolution, &analysis)
        .unwrap()
}

fn cell(value: rusqlite::types::ValueRef<'_>) -> String {
    match value.as_str() {
        Ok(text) => format!("Text({text:?})"),
        Err(_) => format!("{value:?}"),
    }
}

fn rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let columns = stmt.column_count();
    let rows = stmt
        .query_map([], |row| {
            (0..columns)
                .map(|at| Ok(cell(row.get_ref(at)?)))
                .collect::<Result<Vec<_>, _>>()
                .map(|cells| cells.join("|"))
        })
        .unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn table_columns(conn: &Connection, table: &str) -> BTreeSet<String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<BTreeSet<_>, _>>()
        .unwrap()
}

fn object_type(conn: &Connection, name: &str) -> Option<String> {
    conn.query_row(
        "SELECT type FROM sqlite_schema WHERE name = ?1",
        [name],
        |row| row.get(0),
    )
    .ok()
}

fn view_sql(conn: &Connection, name: &str) -> String {
    conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type = 'view' AND name = ?1",
        [name],
        |row| row.get(0),
    )
    .unwrap_or_else(|e| panic!("expected view {name}: {e}"))
}

fn reduce_to_v48(db_path: &Path) {
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute_batch(v45_shape::REDUCE_V49_TO_V48)
        .expect("reducing v49 to v48 must succeed");
    conn.execute_batch(
        "PRAGMA user_version = 48;
         UPDATE reader_compat SET min_reader_schema = 48 WHERE singleton = 1;",
    )
    .unwrap();
}

#[test]
fn schema_49_layout_splits_sketches_and_interns_nodes_and_clone_blocks() {
    let dir = scratch("layout");
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    assert_eq!(CURRENT_SCHEMA_VERSION, 49);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 49);
    commit(&store, &fixture_extractions());
    drop(store);

    let conn = Connection::open(&db_path).unwrap();

    // Physical tables exist and omit inline body_sketch / raw name / block_kind.
    assert_eq!(
        object_type(&conn, "body_sketches").as_deref(),
        Some("table")
    );
    assert_eq!(object_type(&conn, "node_rows").as_deref(), Some("table"));
    assert_eq!(
        object_type(&conn, "clone_block_rows").as_deref(),
        Some("table")
    );

    let node_cols = table_columns(&conn, "node_rows");
    assert!(
        !node_cols.contains("body_sketch"),
        "node_rows must not store inline body_sketch"
    );
    assert!(!node_cols.contains("name"), "node_rows must intern name");
    assert!(
        !node_cols.contains("qualified_name"),
        "node_rows must intern qualified_name"
    );
    assert!(node_cols.contains("name_id"));
    assert!(node_cols.contains("qualified_name_id"));
    assert!(node_cols.contains("sketch_id"));

    let block_cols = table_columns(&conn, "clone_block_rows");
    assert!(
        !block_cols.contains("body_sketch"),
        "clone_block_rows must not store inline body_sketch"
    );
    assert!(
        !block_cols.contains("block_kind"),
        "clone_block_rows must intern block_kind"
    );
    assert!(block_cols.contains("block_kind_id"));
    assert!(block_cols.contains("sketch_id"));

    // Compatibility views exist and are backed by body_sketches / node_rows.
    assert_eq!(object_type(&conn, "payload_nodes").as_deref(), Some("view"));
    assert_eq!(
        object_type(&conn, "payload_clone_blocks").as_deref(),
        Some("view")
    );
    assert_eq!(
        object_type(&conn, "generation_nodes").as_deref(),
        Some("view")
    );

    let pn_sql = view_sql(&conn, "payload_nodes");
    assert!(
        pn_sql.contains("node_rows"),
        "payload_nodes view must read node_rows: {pn_sql}"
    );
    assert!(
        pn_sql.contains("body_sketches"),
        "payload_nodes view must join body_sketches: {pn_sql}"
    );
    assert!(
        pn_sql.contains("symbol_texts"),
        "payload_nodes view must join symbol_texts: {pn_sql}"
    );

    let pcb_sql = view_sql(&conn, "payload_clone_blocks");
    assert!(
        pcb_sql.contains("clone_block_rows"),
        "payload_clone_blocks view must read clone_block_rows: {pcb_sql}"
    );
    assert!(
        pcb_sql.contains("body_sketches"),
        "payload_clone_blocks view must join body_sketches: {pcb_sql}"
    );
    assert!(
        pcb_sql.contains("symbol_texts"),
        "payload_clone_blocks view must join symbol_texts: {pcb_sql}"
    );

    // Integer name_id index replaces raw text index.
    assert_eq!(
        object_type(&conn, "idx_node_rows_name").as_deref(),
        Some("index")
    );
    assert_eq!(object_type(&conn, "idx_payload_nodes_name"), None);

    // Identical sketches across billing.py and fulfillment.py deduplicate in body_sketches,
    // and every sketch blob stays 128 bytes (SHINGLE_SKETCH_LEN * 4).
    let sketch_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM body_sketches", [], |r| r.get(0))
        .unwrap();
    let total_refs: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM node_rows WHERE sketch_id IS NOT NULL)
                  + (SELECT COUNT(*) FROM clone_block_rows WHERE sketch_id IS NOT NULL)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(sketch_count > 0, "fixture must produce body sketches");
    assert!(
        total_refs > sketch_count,
        "identical sketches across files must deduplicate (refs={total_refs}, unique={sketch_count})"
    );
    let bad_len: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM body_sketches WHERE length(sketch) != 128",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bad_len, 0, "every MinHash sketch must remain 128 bytes");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v48_store_migrates_in_place_with_exact_view_and_query_parity() {
    let dir = scratch("migrate-parity");
    let db_path = dir.join("devmap.sqlite");

    // Seed a current store and capture its query answers as the fresh-build baseline.
    let (
        gen_id,
        fresh_clone_candidates,
        fresh_block_candidates,
        fresh_sizes,
        fresh_by_name,
        fresh_all_symbols,
    ) = {
        let store = Store::open(&db_path).unwrap();
        let gen_id = commit(&store, &fixture_extractions());
        let (clones, _) = store
            .clone_candidates_for_generation(gen_id)
            .unwrap()
            .unwrap();
        let blocks = store
            .clone_block_candidates_for_generation(gen_id)
            .unwrap()
            .unwrap();
        let empty = HashSet::new();
        let sizes = store.latest_symbol_sizes_excluding(&empty).unwrap();
        let by_name = store
            .symbols_by_names_in_generation(
                gen_id,
                &["process_orders", "helper_alpha", "unique_worker"],
            )
            .unwrap();
        let all = store.all_symbols().unwrap();
        (gen_id, clones, blocks, sizes, by_name, all)
    };
    assert!(
        fresh_clone_candidates.iter().any(|c| c.sketch.is_some()),
        "fixture must produce symbol body_sketch blobs"
    );
    assert!(
        fresh_block_candidates.iter().any(|b| b.sketch.is_some()),
        "fixture must produce block body_sketch blobs"
    );

    // Reduce to a real v48 store on disk and capture its exact raw relation contents.
    reduce_to_v48(&db_path);
    let (v48_nodes, v48_blocks, v48_gen_nodes) = {
        let conn = Connection::open(&db_path).unwrap();
        (
            rows(
                &conn,
                "SELECT * FROM payload_nodes ORDER BY payload_id, ord_in_file",
            ),
            rows(
                &conn,
                "SELECT * FROM payload_clone_blocks ORDER BY payload_id, ord_in_file",
            ),
            rows(&conn, "SELECT * FROM generation_nodes ORDER BY 1, 2, 3, 4"),
        )
    };
    assert!(!v48_nodes.is_empty(), "fixture must populate payload_nodes");
    assert!(
        !v48_blocks.is_empty(),
        "fixture must populate payload_clone_blocks"
    );

    // Migrate in-place from v48 -> v49.
    let store = Store::open(&db_path).expect("v48 -> v49 in-place migration must succeed");

    let (v49_clone_candidates, _) = store
        .clone_candidates_for_generation(gen_id)
        .unwrap()
        .unwrap();
    let v49_block_candidates = store
        .clone_block_candidates_for_generation(gen_id)
        .unwrap()
        .unwrap();
    let empty = HashSet::new();
    let v49_sizes = store.latest_symbol_sizes_excluding(&empty).unwrap();
    let v49_by_name = store
        .symbols_by_names_in_generation(
            gen_id,
            &["process_orders", "helper_alpha", "unique_worker"],
        )
        .unwrap();
    let v49_all_symbols = store.all_symbols().unwrap();
    drop(store);

    let conn = Connection::open(&db_path).unwrap();
    let v49_nodes = rows(
        &conn,
        "SELECT * FROM payload_nodes ORDER BY payload_id, ord_in_file",
    );
    let v49_blocks = rows(
        &conn,
        "SELECT * FROM payload_clone_blocks ORDER BY payload_id, ord_in_file",
    );
    let v49_gen_nodes = rows(&conn, "SELECT * FROM generation_nodes ORDER BY 1, 2, 3, 4");

    assert_eq!(
        v49_nodes, v48_nodes,
        "payload_nodes view must match v48 bit-for-bit"
    );
    assert_eq!(
        v49_blocks, v48_blocks,
        "payload_clone_blocks view must match v48 bit-for-bit"
    );
    assert_eq!(
        v49_gen_nodes, v48_gen_nodes,
        "generation_nodes view must match v48 bit-for-bit"
    );

    assert_eq!(v49_clone_candidates.len(), fresh_clone_candidates.len());
    for (a, b) in v49_clone_candidates.iter().zip(&fresh_clone_candidates) {
        assert_eq!(a.file_path, b.file_path);
        assert_eq!(a.symbol_name, b.symbol_name);
        assert_eq!(a.qualified_name, b.qualified_name);
        assert_eq!(a.exact, b.exact);
        assert_eq!(a.structural, b.structural);
        assert_eq!(a.nodes, b.nodes);
        assert_eq!(a.sketch, b.sketch);
        assert_eq!(a.is_block, b.is_block);
        assert_eq!(a.block_kind, b.block_kind);
    }

    assert_eq!(v49_block_candidates.len(), fresh_block_candidates.len());
    for (a, b) in v49_block_candidates.iter().zip(&fresh_block_candidates) {
        assert_eq!(a.file_path, b.file_path);
        assert_eq!(a.symbol_name, b.symbol_name);
        assert_eq!(a.qualified_name, b.qualified_name);
        assert_eq!(a.exact, b.exact);
        assert_eq!(a.structural, b.structural);
        assert_eq!(a.nodes, b.nodes);
        assert_eq!(a.sketch, b.sketch);
        assert_eq!(a.is_block, b.is_block);
        assert_eq!(a.block_kind, b.block_kind);
    }

    assert_eq!(v49_sizes, fresh_sizes);
    assert_eq!(v49_by_name.len(), fresh_by_name.len());
    assert_eq!(v49_all_symbols.len(), fresh_all_symbols.len());

    let fk_errors = rows(&conn, "PRAGMA foreign_key_check");
    assert!(
        fk_errors.is_empty(),
        "foreign_key_check errors: {fk_errors:?}"
    );
    let integrity = rows(&conn, "PRAGMA integrity_check");
    assert_eq!(integrity, vec!["Text(\"ok\")"]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn query_plans_avoid_body_sketches_and_use_integer_name_index() {
    let dir = scratch("eqp");
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    commit(&store, &fixture_extractions());
    drop(store);

    let conn = Connection::open(&db_path).unwrap();

    // 1. latest_symbol_sizes_excluding query plan must read node_rows and never touch body_sketches.
    let sizes_eqp = rows(
        &conn,
        "EXPLAIN QUERY PLAN
         SELECT p.path, nm.text, qn.text, n.kind, n.span_start, n.span_end,
                n.is_exported, n.body_nodes
         FROM generations g
         JOIN file_rows r
           ON g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
         JOIN node_rows n ON n.payload_id = r.payload_id
         JOIN symbol_texts nm ON nm.id = n.name_id
         JOIN symbol_texts qn ON qn.id = n.qualified_name_id
         JOIN paths p ON p.id = r.file_id
         WHERE g.id = 1
           AND n.kind != 'File'
         ORDER BY r.row_id, n.ord_in_file",
    );
    let sizes_plan = sizes_eqp.join("\n");
    assert!(
        sizes_plan.contains("SEARCH n USING PRIMARY KEY"),
        "expected PRIMARY KEY lookup on node_rows (alias n) in latest_symbol_sizes_excluding plan:\n{sizes_plan}"
    );
    assert!(
        !sizes_plan.contains("body_sketches"),
        "latest_symbol_sizes_excluding must not touch body_sketches:\n{sizes_plan}"
    );

    // 2. symbols_by_names_in_generation query plan must use idx_node_rows_name.
    let by_name_eqp = rows(
        &conn,
        "EXPLAIN QUERY PLAN
         SELECT r.row_id, n.ord_in_file, nm.text, qn.text, n.kind, p.path,
                n.span_start, n.span_end, n.is_exported, f.content_hash
         FROM symbol_texts nm
         JOIN node_rows n ON n.name_id = nm.id
         JOIN symbol_texts qn ON qn.id = n.qualified_name_id
         JOIN file_rows r
           ON r.payload_id = n.payload_id
          AND r.valid_from <= 1
          AND (r.valid_to IS NULL OR r.valid_to > 1)
         JOIN paths p ON p.id = r.file_id
         JOIN file_payloads f ON f.payload_id = r.payload_id
         WHERE nm.text IN ('process_orders', 'helper_alpha')",
    );
    let by_name_plan = by_name_eqp.join("\n");
    assert!(
        by_name_plan.contains("idx_node_rows_name"),
        "expected idx_node_rows_name in symbols_by_names_in_generation plan:\n{by_name_plan}"
    );
    assert!(
        !by_name_plan.contains("body_sketches"),
        "symbols_by_names_in_generation must not touch body_sketches:\n{by_name_plan}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn prune_deletes_unreferenced_node_rows_and_retires_unreferenced_body_sketches() {
    let dir = scratch("prune");
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();

    // Generation 1: billing.py (has process_orders) + fulfillment.py (shares process_orders + unique_worker).
    commit(&store, &fixture_extractions());

    // Generation 2: remove fulfillment.py (so unique_worker's sketches become unreferenced,
    // while process_orders's sketches remain referenced by billing.py).
    commit(&store, &[extract_file("billing.py", RICH_BODY_A)]);

    let sketches_before: i64 = {
        let conn = Connection::open(&db_path).unwrap();
        conn.query_row("SELECT COUNT(*) FROM body_sketches", [], |r| r.get(0))
            .unwrap()
    };

    // Prune generation 1, keeping only generation 2.
    let pruned = store.prune_generations_except_latest(1).unwrap();
    assert_eq!(pruned, 1, "generation 1 should be pruned");
    drop(store);

    let conn = Connection::open(&db_path).unwrap();

    // No rows remain for fulfillment.py.
    let leftover_fulfillment: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM node_rows n
             JOIN symbol_texts qn ON qn.id = n.qualified_name_id
             WHERE qn.text LIKE 'fulfillment.py%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(leftover_fulfillment, 0);

    // Unique sketches from fulfillment.py were retired, while shared sketches from billing.py survive.
    let sketches_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM body_sketches", [], |r| r.get(0))
        .unwrap();
    assert!(
        sketches_after > 0 && sketches_after < sketches_before,
        "expected unreferenced sketches retired and shared sketches retained (before={sketches_before}, after={sketches_after})"
    );

    // Zero orphaned body_sketches rows remain.
    let orphaned: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM body_sketches bs
             WHERE NOT EXISTS (SELECT 1 FROM node_rows n WHERE n.sketch_id = bs.id)
               AND NOT EXISTS (SELECT 1 FROM clone_block_rows b WHERE b.sketch_id = bs.id)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        orphaned, 0,
        "no orphaned body_sketches rows may remain after prune"
    );

    let fk_errors = rows(&conn, "PRAGMA foreign_key_check");
    assert!(
        fk_errors.is_empty(),
        "foreign_key_check errors: {fk_errors:?}"
    );
    let integrity = rows(&conn, "PRAGMA integrity_check");
    assert_eq!(integrity, vec!["Text(\"ok\")"]);

    let _ = fs::remove_dir_all(&dir);
}
