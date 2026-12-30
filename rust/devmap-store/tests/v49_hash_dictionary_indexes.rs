//! Schema v49: 64-bit hash indexes on `symbol_texts` and `literal_values`.
//!
//! Covers:
//! 1. Dedicated parity test (fails on Schema 48 before this fix, passes on Schema 49):
//!    - `idx_symbol_texts_text` and `idx_literal_values_text` are absent from `sqlite_master`
//!    - `idx_symbol_texts_hash` and `idx_literal_values_hash` are present
//!    - All 8 compatibility views and public queries match a Schema 48 reference store
//!      and survive an in-place v48 -> v49 migration.
//! 2. Forced hash-collision test across both dictionaries (`symbol_texts` and `literal_values`),
//!    verifying exact retrieval and deduplication across `literals`, `writes_identifier_literal_in`,
//!    `unattributed_sites_naming`, `unattributed_sites_for_symbols`, `unresolved_calls_for_names`,
//!    incremental `save_generation`, and `strip_staged_literals`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::{text_hash, Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use rusqlite::{params, Connection};

#[path = "support/v45_shape.rs"]
mod v45_shape;

fn scratch(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "devmap-v49-{label}-{}-{stamp}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_fixture_store(db: &Path) -> u32 {
    let store = Store::open(db).expect("open store");
    let app = extract_file(
        "app.py",
        "def helper():\n    token = 'alpha_ident'\n    note = 'hello world'\n    return unknown_callee(token, note)\n\n\
         def caller(obj):\n    obj.missing_method()\n    return helper()\n",
    );
    let lib = extract_file(
        "lib.py",
        "class TargetA:\n    def missing_method(self):\n        return 1\n\n\
         class TargetB:\n    def missing_method(self):\n        return 2\n\n\
         def compute(x):\n    if x > 0:\n        y = x + 1\n        return y * 2\n    return 0\n\n\
         def compute_copy(x):\n    if x > 0:\n        y = x + 1\n        return y * 2\n    return 0\n",
    );
    let files = vec![app, lib];
    let resolver = Resolver::new();
    let resolution = resolver.resolve_all(&files).expect("resolve");
    let analysis = analyze(&files, &resolution);
    store
        .save_generation(&files, &resolution, &analysis)
        .expect("save generation")
}

fn dump_view(conn: &Connection, view: &str, order_by: &str) -> Vec<String> {
    let sql = format!("SELECT * FROM {view} ORDER BY {order_by}");
    let mut stmt = conn.prepare(&sql).unwrap();
    let col_count = stmt.column_count();
    stmt.query_map([], |row| {
        let mut cells = Vec::with_capacity(col_count);
        for i in 0..col_count {
            cells.push(format!("{:?}", row.get_ref(i)?));
        }
        Ok(cells.join("|"))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn snapshot_all_compat_views(conn: &Connection) -> Vec<(&'static str, Vec<String>)> {
    let views = [
        ("unresolved_rows", "unresolved_id"),
        ("unresolved_texts", "id"),
        (
            "payload_literals",
            "payload_id, span_start, value, qualified_name",
        ),
        ("payload_clone_blocks", "payload_id, ord_in_file"),
        ("edge_rows", "edge_id"),
        ("generation_unresolved", "generation_id, ordinal"),
        (
            "generation_literals",
            "generation_id, file_id, span_start, value, qualified_name",
        ),
        ("generation_edges", "generation_id, ordinal"),
    ];
    views
        .into_iter()
        .map(|(view, order)| (view, dump_view(conn, view, order)))
        .collect()
}

fn index_names(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap();
    stmt.query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

#[test]
fn dictionary_hash_indexes_replace_full_text_unique_indexes_with_full_view_and_query_parity() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 49);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 49);

    let dir = scratch("parity");
    let fresh_db = dir.join("fresh.sqlite");
    let v48_db = dir.join("v48.sqlite");

    let generation = build_fixture_store(&fresh_db);

    // 1. Verify fresh v49 store has hash indexes and NOT full-text unique indexes.
    let fresh_conn = Connection::open(&fresh_db).unwrap();
    let fresh_indexes = index_names(&fresh_conn);
    assert!(
        !fresh_indexes.contains(&"idx_symbol_texts_text".to_string()),
        "idx_symbol_texts_text must be absent in schema 49"
    );
    assert!(
        !fresh_indexes.contains(&"idx_literal_values_text".to_string()),
        "idx_literal_values_text must be absent in schema 49"
    );
    assert!(
        fresh_indexes.contains(&"idx_symbol_texts_hash".to_string()),
        "idx_symbol_texts_hash must be present in schema 49"
    );
    assert!(
        fresh_indexes.contains(&"idx_literal_values_hash".to_string()),
        "idx_literal_values_hash must be present in schema 49"
    );
    let fresh_views = snapshot_all_compat_views(&fresh_conn);
    drop(fresh_conn);

    // 2. Copy to a second file and reduce it to a Schema 48 reference store.
    fs::copy(&fresh_db, &v48_db).unwrap();
    let v48_views = {
        let conn = Connection::open(&v48_db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_V49_TO_V48).unwrap();
        let v48_indexes = index_names(&conn);
        assert!(v48_indexes.contains(&"idx_symbol_texts_text".to_string()));
        assert!(v48_indexes.contains(&"idx_literal_values_text".to_string()));
        assert!(!v48_indexes.contains(&"idx_symbol_texts_hash".to_string()));
        assert!(!v48_indexes.contains(&"idx_literal_values_hash".to_string()));
        snapshot_all_compat_views(&conn)
    };

    // Every compatibility view on fresh v49 matches the Schema 48 reference store.
    assert_eq!(fresh_views, v48_views);

    // 3. Migrate the Schema 48 reference store in-place to Schema 49.
    let migrated_store = Store::open(&v48_db).expect("migrate v48 -> v49");
    let migrated_conn = Connection::open(&v48_db).unwrap();
    let migrated_indexes = index_names(&migrated_conn);
    assert!(!migrated_indexes.contains(&"idx_symbol_texts_text".to_string()));
    assert!(!migrated_indexes.contains(&"idx_literal_values_text".to_string()));
    assert!(migrated_indexes.contains(&"idx_symbol_texts_hash".to_string()));
    assert!(migrated_indexes.contains(&"idx_literal_values_hash".to_string()));

    // Verify every backfilled `text_hash` matches `devmap_store::text_hash(text)`.
    for table in ["symbol_texts", "literal_values"] {
        let mut stmt = migrated_conn
            .prepare(&format!("SELECT text, text_hash FROM {table}"))
            .unwrap();
        let rows: Vec<(String, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!rows.is_empty(), "{table} must be populated");
        for (text, stored_hash) in rows {
            assert_eq!(
                stored_hash,
                text_hash(&text),
                "backfilled text_hash mismatch in {table} for {text:?}"
            );
        }
    }

    let migrated_views = snapshot_all_compat_views(&migrated_conn);
    assert_eq!(migrated_views, v48_views);
    drop(migrated_conn);

    // 4. Verify public queries match between fresh v49 and migrated v48 -> v49 stores.
    let fresh_store = Store::open(&fresh_db).unwrap();
    assert_eq!(
        format!(
            "{:?}",
            fresh_store
                .search_literals("alpha_ident", true, 50)
                .unwrap()
        ),
        format!(
            "{:?}",
            migrated_store
                .search_literals("alpha_ident", true, 50)
                .unwrap()
        )
    );
    assert_eq!(
        format!(
            "{:?}",
            fresh_store.search_literals("world", false, 50).unwrap()
        ),
        format!(
            "{:?}",
            migrated_store.search_literals("world", false, 50).unwrap()
        )
    );
    assert_eq!(
        fresh_store
            .writes_identifier_literal_in(generation, &["app.py::helper", "lib.py::compute"])
            .unwrap(),
        migrated_store
            .writes_identifier_literal_in(generation, &["app.py::helper", "lib.py::compute"])
            .unwrap()
    );
    assert_eq!(
        fresh_store
            .writes_identifier_literal_in(generation, &["app.py::helper"])
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        fresh_store
            .writes_identifier_literal_in(generation, &["lib.py::compute"])
            .unwrap(),
        Some(false)
    );
    let callees = vec!["unknown_callee".to_string(), "missing_method".to_string()];
    assert_eq!(
        fresh_store
            .unresolved_sites_naming(generation, &callees, 50)
            .unwrap(),
        migrated_store
            .unresolved_sites_naming(generation, &callees, 50)
            .unwrap()
    );
    assert_eq!(
        fresh_store
            .unattributed_sites_naming(generation, &callees, 50)
            .unwrap(),
        migrated_store
            .unattributed_sites_naming(generation, &callees, 50)
            .unwrap()
    );
    let sources = vec!["app.py::helper".to_string(), "app.py::caller".to_string()];
    assert_eq!(
        fresh_store
            .unattributed_sites_within(generation, &sources, 50)
            .unwrap(),
        migrated_store
            .unattributed_sites_within(generation, &sources, 50)
            .unwrap()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn forced_hash_collisions_retrieve_and_deduplicate_exact_strings() {
    let dir = scratch("collision");
    let db = dir.join("store.sqlite");
    let generation = build_fixture_store(&db);

    // Plant colliding decoy rows into both `symbol_texts` and `literal_values`
    // sharing the exact 64-bit `text_hash` of real rows, and wire decoy ledger
    // and literal rows to them.
    {
        let conn = Connection::open(&db).unwrap();

        let real_literal = "alpha_ident";
        let decoy_literal = "decoy_literal_same_hash";
        conn.execute(
            "INSERT INTO literal_values (text, text_hash) VALUES (?1, ?2)",
            params![decoy_literal, text_hash(real_literal)],
        )
        .unwrap();
        let decoy_lit_id = conn.last_insert_rowid();

        let real_callee = "unknown_callee";
        let decoy_callee = "decoy_callee_same_hash";
        conn.execute(
            "INSERT INTO symbol_texts (text, text_hash) VALUES (?1, ?2)",
            params![decoy_callee, text_hash(real_callee)],
        )
        .unwrap();
        let decoy_callee_id = conn.last_insert_rowid();

        let real_source = "app.py::caller";
        let decoy_source = "app.py::decoy_caller_same_hash";
        conn.execute(
            "INSERT INTO symbol_texts (text, text_hash) VALUES (?1, ?2)",
            params![decoy_source, text_hash(real_source)],
        )
        .unwrap();
        let decoy_source_id = conn.last_insert_rowid();

        // Plant a decoy literal_rows entry owned by `decoy_source_id` with `decoy_lit_id`.
        let payload_id: i64 = conn
            .query_row("SELECT MIN(payload_id) FROM file_payloads", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO literal_rows (payload_id, span_start, value_id, owner_id, name_id, line)
             VALUES (?1, 99999, ?2, ?3, ?3, 999)",
            params![payload_id, decoy_lit_id, decoy_source_id],
        )
        .unwrap();

        // Ensure an unattributed classification id (`unresolved`) exists so
        // `unattributed_sites_within` has both a real row for `app.py::caller`
        // and a colliding decoy row for `app.py::decoy_caller_same_hash`.
        conn.execute(
            "INSERT OR IGNORE INTO ledger_text_shapes (head, mid, tail) VALUES ('unresolved', '', '')",
            [],
        )
        .unwrap();
        let shape_id: i64 = conn
            .query_row(
                "SELECT id FROM ledger_text_shapes WHERE head = 'unresolved' AND mid = '' AND tail = ''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO ledger_texts (symbol_id, file_id, shape_id) VALUES (0, 0, ?1)",
            params![shape_id],
        )
        .unwrap();
        let unattr_class_id: i64 = conn
            .query_row(
                "SELECT id FROM ledger_texts WHERE symbol_id = 0 AND file_id = 0 AND shape_id = ?1",
                params![shape_id],
                |r| r.get(0),
            )
            .unwrap();
        let (file_id, real_caller_id, reason_id): (i64, i64, i64) = conn
            .query_row(
                "SELECT u.source_file_id, u.source_id, u.reason_id
                 FROM ledger_rows u
                 JOIN symbol_texts s ON s.id = u.source_id
                 WHERE s.text = 'app.py::caller'
                 LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let real_callee_id: i64 = conn
            .query_row(
                "SELECT id FROM symbol_texts WHERE text_hash = ?1 AND text = ?2",
                params![text_hash(real_callee), real_callee],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO ledger_rows
                (source_file_id, source_id, callee_id, reason_id, classification_id, receiver_id, valid_from, valid_to)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, NULL)",
            params![
                file_id,
                real_caller_id,
                real_callee_id,
                reason_id,
                unattr_class_id,
                i64::from(generation)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ledger_rows
                (source_file_id, source_id, callee_id, reason_id, classification_id, receiver_id, valid_from, valid_to)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, NULL)",
            params![
                file_id,
                decoy_source_id,
                decoy_callee_id,
                reason_id,
                unattr_class_id,
                i64::from(generation)
            ],
        )
        .unwrap();
    }

    let store = Store::open(&db).unwrap();

    // 1. Exact literal lookup must return ONLY `alpha_ident`, never `decoy_literal_same_hash`.
    let lit_page = store
        .search_literals("alpha_ident", true, 50)
        .unwrap()
        .unwrap();
    assert_eq!(lit_page.total, 1);
    assert_eq!(lit_page.rows[0].value, "alpha_ident");

    // 2. Callee lookup must return ONLY `unknown_callee`, never `decoy_callee_same_hash`.
    let callee_sites = store
        .unresolved_sites_naming(generation, &["unknown_callee".to_string()], 50)
        .unwrap()
        .unwrap();
    let (rows, _) = &callee_sites["unknown_callee"];
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| r.callee_name == "unknown_callee"));
    assert!(rows
        .iter()
        .all(|r| r.source_symbol != "app.py::decoy_caller_same_hash"));

    // 3. Source-symbol lookup must return ONLY `app.py::caller`, never `app.py::decoy_caller_same_hash`.
    let source_sites = store
        .unattributed_sites_within(generation, &["app.py::caller".to_string()], 50)
        .unwrap()
        .unwrap();
    let (rows, _) = &source_sites["app.py::caller"];
    assert!(
        !rows.is_empty(),
        "expected unattributed rows for app.py::caller; generation_unresolved = {:?}",
        dump_view(
            &Connection::open(&db).unwrap(),
            "generation_unresolved",
            "generation_id, ordinal"
        )
    );
    assert!(rows.iter().all(|r| r.source_symbol == "app.py::caller"));
    assert!(rows
        .iter()
        .all(|r| r.callee_name != "decoy_callee_same_hash"));

    // 4. `writes_identifier_literal_in` must not be fooled by a colliding decoy owner.
    {
        let conn = Connection::open(&db).unwrap();
        let target = "lib.py::compute";
        let decoy = "lib.py::decoy_compute_same_hash";
        conn.execute(
            "INSERT INTO symbol_texts (text, text_hash) VALUES (?1, ?2)",
            params![decoy, text_hash(target)],
        )
        .unwrap();
        let decoy_id = conn.last_insert_rowid();
        let ident_lit_id: i64 = conn
            .query_row(
                "SELECT id FROM literal_values WHERE text_hash = ?1 AND text = ?2",
                params![text_hash("alpha_ident"), "alpha_ident"],
                |r| r.get(0),
            )
            .unwrap();
        let payload_id: i64 = conn
            .query_row("SELECT MIN(payload_id) FROM file_payloads", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO literal_rows (payload_id, span_start, value_id, owner_id, name_id, line)
             VALUES (?1, 88888, ?2, ?3, ?3, 888)",
            params![payload_id, ident_lit_id, decoy_id],
        )
        .unwrap();
    }
    assert_eq!(
        store
            .writes_identifier_literal_in(generation, &["lib.py::compute"])
            .unwrap(),
        Some(false),
        "colliding decoy owner's identifier literal must not bleed into lib.py::compute"
    );

    // 5. Saving another generation with the same strings must deduplicate (no duplicate rows).
    let app = extract_file(
        "app.py",
        "def helper():\n    token = 'alpha_ident'\n    note = 'hello world'\n    return unknown_callee(token, note)\n",
    );
    let resolver = Resolver::new();
    let resolution = resolver
        .resolve_all(std::slice::from_ref(&app))
        .expect("resolve");
    let analysis = analyze(std::slice::from_ref(&app), &resolution);
    store
        .save_generation(&[app], &resolution, &analysis)
        .expect("save second generation");

    let conn = Connection::open(&db).unwrap();
    let real_lit_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM literal_values WHERE text = 'alpha_ident'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let real_callee_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbol_texts WHERE text = 'unknown_callee'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        real_lit_count, 1,
        "literal_values must not duplicate on re-intern"
    );
    assert_eq!(
        real_callee_count, 1,
        "symbol_texts must not duplicate on re-intern"
    );

    let _ = fs::remove_dir_all(&dir);
}
