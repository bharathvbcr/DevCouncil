//! Schema 49: hash-index `symbol_texts` (`idx_symbol_texts_hash`) and drop
//! `idx_literal_values_text` with no replacement index.

#[path = "support/v45_shape.rs"]
mod v45_shape;

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::Resolver;
use devmap_store::{symbol_text_hash, Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use rusqlite::{params, Connection};
use std::fs;
use std::path::{Path, PathBuf};

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-v49-{label}-{}-{}",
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

const APP: &str = "import missing\n\n\ndef caller(items):\n    total = 0\n    \
for item in items:\n        if item > 3:\n            total += helper(item) + item.weigh()\n        \
elif item < 0:\n            total -= len(str(item))\n        else:\n            total += 1\n    \
missing.go()\n    return \"app-literal\", \"shared-literal\", \"ident_lit\", total\n\n\ndef helper(item):\n    \
return item, \"shared-literal\"\n";

fn extractions(round: usize) -> Vec<Extraction> {
    vec![
        extract_file("app.py", APP),
        extract_file(
            "lib.py",
            &format!(
                "from app import helper\n\n\ndef lib_{round}():\n    return helper(\"lib-literal-{round}\")\n"
            ),
        ),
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

const COMPAT_VIEWS: [&str; 8] = [
    "SELECT * FROM unresolved_rows ORDER BY 1",
    "SELECT * FROM unresolved_texts ORDER BY 1",
    "SELECT * FROM payload_literals ORDER BY 1, 3, 4, 5",
    "SELECT * FROM payload_clone_blocks ORDER BY 1, 2",
    "SELECT * FROM edge_rows ORDER BY 1",
    "SELECT * FROM generation_unresolved ORDER BY 1, 2",
    "SELECT * FROM generation_literals ORDER BY 1, 2, 4, 5, 6",
    "SELECT * FROM generation_edges ORDER BY 1, 2",
];

fn snapshot_views(path: &Path) -> Vec<Vec<String>> {
    let conn = Connection::open(path).unwrap();
    let out: Vec<Vec<String>> = COMPAT_VIEWS.iter().map(|sql| rows(&conn, sql)).collect();
    for (sql, result) in COMPAT_VIEWS.iter().zip(&out) {
        assert!(!result.is_empty(), "fixture left view empty: {sql}");
    }
    out
}

fn assert_v49_index_layout(conn: &Connection) {
    let count = |name: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
            [name],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        count("idx_symbol_texts_text"),
        0,
        "idx_symbol_texts_text must be absent in schema 49"
    );
    assert_eq!(
        count("idx_literal_values_text"),
        0,
        "idx_literal_values_text must be absent in schema 49"
    );
    assert_eq!(
        count("idx_symbol_texts_hash"),
        1,
        "idx_symbol_texts_hash must be present in schema 49"
    );
    let idx_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_symbol_texts_hash'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !idx_sql.to_uppercase().contains("UNIQUE"),
        "idx_symbol_texts_hash must be non-unique so 64-bit hash collisions can coexist, got: {idx_sql}"
    );
}

#[test]
fn schema_48_to_49_parity_and_index_layout() {
    let dir = scratch("parity");
    let db = dir.join("store.sqlite");

    let latest_gen = {
        let store = Store::open(&db).unwrap();
        commit(&store, &extractions(0));
        commit(&store, &extractions(1))
    };

    // Fresh schema 49 store assertions.
    {
        let conn = Connection::open(&db).unwrap();
        assert_v49_index_layout(&conn);
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
        let floor: i32 = conn
            .query_row("SELECT min_reader_schema FROM reader_compat", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(floor, MIN_READER_SCHEMA_VERSION);
    }

    let fresh_views = snapshot_views(&db);
    let (
        fresh_edges,
        fresh_exact_lit,
        fresh_substr_lit,
        fresh_callees,
        fresh_sources,
        fresh_ident_lit,
        fresh_dead,
    ) = {
        let store = Store::open_read_only(&db).unwrap();
        let edges = store.latest_edges(0.0).unwrap();
        let exact_lit = store
            .search_literals("shared-literal", true, 50)
            .unwrap()
            .unwrap();
        let substr_lit = store
            .search_literals("literal", false, 50)
            .unwrap()
            .unwrap();
        let callees = store
            .unattributed_sites_naming(latest_gen, &["go".to_string(), "weigh".to_string()], 50)
            .unwrap()
            .unwrap();
        let sources = store
            .unattributed_sites_within(latest_gen, &["app.py::caller".to_string()], 50)
            .unwrap()
            .unwrap();
        let ident_lit = store
            .writes_identifier_literal_in(latest_gen, &["app.py::caller"])
            .unwrap();
        let dead: Vec<String> = store
            .latest_dead_symbols()
            .unwrap()
            .into_iter()
            .map(|d| format!("{}|{}|{}", d.file_path, d.symbol_name, d.is_exempt))
            .collect();
        (
            edges, exact_lit, substr_lit, callees, sources, ident_lit, dead,
        )
    };
    assert_eq!(fresh_ident_lit, Some(true));
    assert!(!fresh_exact_lit.rows.is_empty());
    assert!(!fresh_substr_lit.rows.is_empty());

    // Reduce to schema 48 reference shape and verify old indexes are restored.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_V49_TO_V48).unwrap();
        let v48: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v48, 48);
        let old_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
                  AND name IN ('idx_symbol_texts_text', 'idx_literal_values_text')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_count, 2);
    }

    // Migrate v48 -> v49 in place via Store::open.
    {
        let store = Store::open(&db).expect("v48 store migrates cleanly to v49");
        let conn = Connection::open(&db).unwrap();
        assert_v49_index_layout(&conn);
        // Every symbol_texts row must have its exact deterministic text_hash.
        let mut stmt = conn
            .prepare("SELECT text, text_hash FROM symbol_texts")
            .unwrap();
        let pairs: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!pairs.is_empty());
        for (text, stored_hash) in pairs {
            assert_eq!(
                stored_hash,
                symbol_text_hash(&text),
                "backfilled text_hash mismatch for {text:?}"
            );
        }

        // Public query parity after migration.
        assert_eq!(store.latest_edges(0.0).unwrap(), fresh_edges);
        assert_eq!(
            format!(
                "{:?}",
                store
                    .search_literals("shared-literal", true, 50)
                    .unwrap()
                    .unwrap()
            ),
            format!("{fresh_exact_lit:?}")
        );
        assert_eq!(
            format!(
                "{:?}",
                store
                    .search_literals("literal", false, 50)
                    .unwrap()
                    .unwrap()
            ),
            format!("{fresh_substr_lit:?}")
        );
        assert_eq!(
            store
                .unattributed_sites_naming(latest_gen, &["go".to_string(), "weigh".to_string()], 50)
                .unwrap()
                .unwrap(),
            fresh_callees
        );
        assert_eq!(
            store
                .unattributed_sites_within(latest_gen, &["app.py::caller".to_string()], 50)
                .unwrap()
                .unwrap(),
            fresh_sources
        );
        assert_eq!(
            store
                .writes_identifier_literal_in(latest_gen, &["app.py::caller"])
                .unwrap(),
            fresh_ident_lit
        );
        let migrated_dead: Vec<String> = store
            .latest_dead_symbols()
            .unwrap()
            .into_iter()
            .map(|d| format!("{}|{}|{}", d.file_path, d.symbol_name, d.is_exempt))
            .collect();
        assert_eq!(migrated_dead, fresh_dead);
    }

    // All 8 compatibility views must match identically.
    let migrated_views = snapshot_views(&db);
    assert_eq!(migrated_views, fresh_views);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn forced_hash_collision_in_symbol_texts_coexists_and_resolves_accurately() {
    let dir = scratch("collision");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();

    let exts = vec![
        extract_file(
            "defs.py",
            "class A:\n    def collide_a(self):\n        return 1\n\nclass B:\n    def collide_b(self):\n        return 2\n",
        ),
        extract_file(
            "alpha.py",
            "def sym_a(item):\n    item.collide_a()\n    return \"not-an-ident!\"\n",
        ),
        extract_file(
            "beta.py",
            "def sym_b(item):\n    item.collide_b()\n    return \"valid_identifier\"\n",
        ),
    ];
    let gen = commit(&store, &exts);

    // Force hash collisions in symbol_texts:
    // - `collide_b` shares `symbol_text_hash("collide_a")`
    // - `beta.py::sym_b` shares `symbol_text_hash("alpha.py::sym_a")`
    {
        let conn = Connection::open(&db).unwrap();
        let hash_callee = symbol_text_hash("collide_a");
        let changed_callee = conn
            .execute(
                "UPDATE symbol_texts SET text_hash = ?1 WHERE text = 'collide_b'",
                params![hash_callee],
            )
            .unwrap();
        assert_eq!(changed_callee, 1);

        let hash_sym = symbol_text_hash("alpha.py::sym_a");
        let changed_sym = conn
            .execute(
                "UPDATE symbol_texts SET text_hash = ?1 WHERE text = 'beta.py::sym_b'",
                params![hash_sym],
            )
            .unwrap();
        assert_eq!(changed_sym, 1);

        // Confirm both distinct strings coexist under the same text_hash.
        let colliding_callees: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM symbol_texts WHERE text_hash = ?1",
                params![hash_callee],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(colliding_callees, 2);
    }

    // 1. Callee ledger lookup for `collide_a` must return ONLY `collide_a`, not `collide_b`.
    let by_callee = store
        .unattributed_sites_naming(gen, &["collide_a".to_string()], 50)
        .unwrap()
        .unwrap();
    let (sites, _) = &by_callee["collide_a"];
    assert!(!sites.is_empty(), "expected unresolved site for collide_a");
    assert!(
        sites.iter().all(|s| s.callee_name == "collide_a"),
        "hash collision leaked collide_b into collide_a results: {sites:?}"
    );

    // 2. SourceSymbol ledger lookup for `alpha.py::sym_a` must return ONLY `alpha.py::sym_a`.
    let by_source = store
        .unattributed_sites_within(gen, &["alpha.py::sym_a".to_string()], 50)
        .unwrap()
        .unwrap();
    let (src_sites, _) = &by_source["alpha.py::sym_a"];
    assert!(
        !src_sites.is_empty(),
        "expected unresolved site for alpha.py::sym_a"
    );
    assert!(
        src_sites
            .iter()
            .all(|s| s.source_symbol == "alpha.py::sym_a"),
        "hash collision leaked beta.py::sym_b into alpha.py::sym_a results: {src_sites:?}"
    );

    // 3. `writes_identifier_literal_in` for `alpha.py::sym_a` must be false
    //    (its literal is "not-an-ident!"), NOT polluted by colliding `beta.py::sym_b`
    //    whose literal is "valid_identifier".
    assert_eq!(
        store
            .writes_identifier_literal_in(gen, &["alpha.py::sym_a"])
            .unwrap(),
        Some(false),
        "hash collision leaked beta.py::sym_b's identifier literal into alpha.py::sym_a"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn incremental_literal_writes_deduplicate_without_duplicate_rows() {
    let dir = scratch("inc-literals");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();

    // Build an initial generation with many distinct literals.
    let mut base_src = String::from("def base():\n    vals = [\n");
    for i in 0..1000 {
        base_src.push_str(&format!("        \"lit-shared-{i}\",\n"));
    }
    base_src.push_str("    ]\n    return vals\n");

    let mut edit_src_v1 = String::from("def edited():\n    return \"lit-v1-only\"\n");
    commit(
        &store,
        &[
            extract_file("base.py", &base_src),
            extract_file("edit.py", &edit_src_v1),
        ],
    );

    // Incremental update: reuse 300 existing literals and introduce 200 new ones.
    edit_src_v1.clear();
    edit_src_v1.push_str("def edited():\n    vals = [\n");
    for i in 0..300 {
        edit_src_v1.push_str(&format!("        \"lit-shared-{i}\",\n"));
    }
    for i in 0..200 {
        edit_src_v1.push_str(&format!("        \"lit-new-{i}\",\n"));
    }
    edit_src_v1.push_str("    ]\n    return vals\n");

    commit(
        &store,
        &[
            extract_file("base.py", &base_src),
            extract_file("edit.py", &edit_src_v1),
        ],
    );

    let conn = Connection::open(&db).unwrap();
    assert_v49_index_layout(&conn);

    // No duplicate text rows in `literal_values`.
    let (total, distinct): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COUNT(DISTINCT text) FROM literal_values",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        total, distinct,
        "incremental literal writes must deduplicate without duplicate literal_values rows"
    );
    assert!(
        distinct >= 1200,
        "expected >= 1200 distinct literals, got {distinct}"
    );

    // Exact and substring literal search work without idx_literal_values_text.
    let exact_reused = store
        .search_literals("lit-shared-42", true, 50)
        .unwrap()
        .unwrap();
    assert_eq!(exact_reused.rows.len(), 2);
    let exact_new = store
        .search_literals("lit-new-99", true, 50)
        .unwrap()
        .unwrap();
    assert_eq!(exact_new.rows.len(), 1);
    let substr = store
        .search_literals("lit-new-", false, 50)
        .unwrap()
        .unwrap();
    assert_eq!(substr.rows.len(), 50);

    let _ = fs::remove_dir_all(&dir);
}
