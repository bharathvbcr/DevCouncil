//! Schema v31 acceptance tests: normalized `symbols` table, static reason
//! templates in `unresolved_texts`, partial `idx_unresolved_rows_live_source`
//! index, global live-row count guard, scoped incremental diff plans, v30 -> v31
//! migration parity, and `symbols` retirement during retention pruning.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::model::{
    Resolution, ResolutionResult, UnresolvedClass, UnresolvedKind, UnresolvedReference,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use rusqlite::Connection;

#[allow(dead_code)]
#[path = "support/v27_shape.rs"]
mod v27_shape;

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

#[test]
fn fresh_store_stamps_v31_and_uses_scoped_diff_indexes() {
    let dir = tmp_dir("fresh-plans");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    drop(store);

    let conn = Connection::open(&db).unwrap();
    let user_version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_version, 40);
    assert_eq!(CURRENT_SCHEMA_VERSION, 40);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 40);

    let min_reader: i32 = conn
        .query_row(
            "SELECT min_reader_schema FROM reader_compat WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(min_reader, 40);

    let explain = |sql: &str| -> Vec<String> {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map([1i64], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };

    let edge_plan = explain(
        "SELECT edge_id, source_file_id, target_file_id, source_symbol, target_symbol,
                edge_kind, confidence, resolution, candidate_total
           FROM edge_rows
          WHERE source_file_id = ?1 AND valid_to IS NULL",
    );
    assert!(
        edge_plan
            .iter()
            .any(|step| step.contains("SEARCH") && step.contains("idx_edge_rows_source")),
        "expected SEARCH using idx_edge_rows_source, got: {edge_plan:?}"
    );

    let unresolved_plan = explain(
        "SELECT unresolved_id, source_file_id, source_symbol_id, callee_name,
                reason_id, classification_id, receiver
           FROM unresolved_rows
          WHERE source_file_id = ?1 AND valid_to IS NULL",
    );
    assert!(
        unresolved_plan.iter().any(|step| {
            step.contains("SEARCH") && step.contains("idx_unresolved_rows_live_source")
        }),
        "expected SEARCH using idx_unresolved_rows_live_source, got: {unresolved_plan:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reason_templates_compact_unresolved_texts_while_preserving_exact_rendered_reasons() {
    let dir = tmp_dir("templates");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = [
        ("src/a.py", "def fa():\n    return 1\n"),
        ("src/b.py", "def fb():\n    return 2\n"),
        ("src/c.py", "def fc():\n    return 3\n"),
    ];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();

    let mut unresolved = Vec::new();
    for (file, _) in &files {
        for idx in 0..20 {
            let callee = format!("missing_fn_{idx}");
            unresolved.push(UnresolvedReference {
                source_file: (*file).into(),
                source_symbol: format!("{file}::caller"),
                callee_name: callee.clone(),
                kind: UnresolvedKind::Call,
                resolution: std::sync::Arc::new(Resolution::Unresolved {
                    reason: format!(
                        "no resolution ladder rung matched \"{callee}\" in {file} family Python"
                    ),
                }),
                class: UnresolvedClass::Unresolved,
                receiver: None,
                site: None,
            });
        }
    }
    // Add edge-case non-template fallback reason with quotes and backslashes.
    unresolved.push(UnresolvedReference {
        source_file: "src/a.py".into(),
        source_symbol: "src/a.py::caller".into(),
        callee_name: "edge_callee".into(),
        kind: UnresolvedKind::Call,
        resolution: std::sync::Arc::new(Resolution::Unresolved {
            reason: "custom fallback with \"quotes\" and \\ backslash".into(),
        }),
        class: UnresolvedClass::Unresolved,
        receiver: None,
        site: None,
    });

    let expected: Vec<(String, String, String, String)> = unresolved
        .iter()
        .map(|u| {
            (
                u.source_file.clone(),
                u.source_symbol.clone(),
                u.callee_name.clone(),
                format!("{:?}", u.resolution),
            )
        })
        .collect();

    let resolution = ResolutionResult {
        edges: Vec::new(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
        unresolved,
    };
    let analysis = analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();

    // Check rendered output via `generation_unresolved` view and `latest_unresolved` API.
    let conn = Connection::open(&db).unwrap();
    let actual: Vec<(String, String, String, String)> = conn
        .prepare(
            "SELECT source_file, source_symbol, callee_name, reason
               FROM generation_unresolved",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let expected_set: BTreeSet<_> = expected.into_iter().collect();
    let actual_set: BTreeSet<_> = actual.into_iter().collect();
    assert_eq!(actual_set, expected_set);

    let latest_tuples = store.latest_unresolved(1000).unwrap();
    assert_eq!(latest_tuples.len(), 61);
    assert!(latest_tuples.iter().any(|(sym, callee, reason)| {
        sym == "src/a.py::caller"
            && callee == "missing_fn_0"
            && reason == "Unresolved { reason: \"no resolution ladder rung matched \\\"missing_fn_0\\\" in src/a.py family Python\" }"
    }));

    // Verify unresolved_texts is compacted: 60 templatized rows collapsed into 1 template,
    // plus 1 fallback for the literal-placeholder edge case, plus 1 classification label = 3 rows.
    let text_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM unresolved_texts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        text_count, 3,
        "expected 1 static template + 1 literal-placeholder fallback + 1 classification"
    );

    // Verify symbols table holds only the 3 distinct source_symbol values across 61 rows.
    let sym_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sym_count, 3);

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v39_to_v40_migration_preserves_every_rendered_reason_including_legacy_fallbacks() {
    let dir = tmp_dir("v39-migration");
    let db = dir.join("devmap.sqlite");
    {
        let store = Store::open(&db).unwrap();
        let extractions = vec![
            extract_file("pkg/one.py", "def alpha():\n    return 1\n"),
            extract_file("pkg/two.py", "def beta():\n    return 2\n"),
        ];
        let unresolved = vec![
            UnresolvedReference {
                source_file: "pkg/one.py".into(),
                source_symbol: "pkg/one.py::alpha".into(),
                callee_name: "ghost_a".into(),
                kind: UnresolvedKind::Call,
                resolution: std::sync::Arc::new(Resolution::Unresolved {
                    reason:
                        "no resolution ladder rung matched \"ghost_a\" in pkg/one.py family Python"
                            .into(),
                }),
                class: UnresolvedClass::Unresolved,
                receiver: None,
                site: None,
            },
            UnresolvedReference {
                source_file: "pkg/two.py".into(),
                source_symbol: "pkg/two.py::beta".into(),
                callee_name: "ghost_b".into(),
                kind: UnresolvedKind::Call,
                resolution: std::sync::Arc::new(Resolution::Unresolved {
                    reason:
                        "no resolution ladder rung matched \"ghost_b\" in pkg/two.py family Python"
                            .into(),
                }),
                class: UnresolvedClass::Unresolved,
                receiver: Some("self".into()),
                site: None,
            },
            UnresolvedReference {
                source_file: "pkg/two.py".into(),
                source_symbol: "pkg/two.py::beta".into(),
                callee_name: "legacy_call".into(),
                kind: UnresolvedKind::Call,
                resolution: std::sync::Arc::new(Resolution::Unresolved {
                    reason: "custom legacy diagnostic without file or callee".into(),
                }),
                class: UnresolvedClass::External {
                    module: "ext".into(),
                },
                receiver: None,
                site: None,
            },
        ];
        let resolution = ResolutionResult {
            edges: Vec::new(),
            receiver_types: Default::default(),
            reexport_chains: Default::default(),
            unresolved,
        };
        let analysis = analyze(&extractions, &resolution);
        store
            .save_generation(&extractions, &resolution, &analysis)
            .unwrap();
    }

    let read_view =
        |conn: &Connection| -> Vec<(i64, String, String, String, String, String, Option<String>)> {
            conn.prepare(
            "SELECT generation_id, source_file, source_symbol, callee_name, reason, classification, receiver
               FROM generation_unresolved
              ORDER BY generation_id, source_file, source_symbol, callee_name, reason",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        };

    let before = {
        let conn = Connection::open(&db).unwrap();
        let rows = read_view(&conn);
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(v27_shape::REDUCE_V40_TO_V39).unwrap();
        conn.execute_batch("PRAGMA user_version = 39;").unwrap();
        rows
    };
    assert_eq!(before.len(), 3);

    // Reopen triggers v39 -> v40 migration.
    let store = Store::open(&db).expect("v39 store must migrate cleanly to v40");
    let conn = Connection::open(&db).unwrap();
    let after = read_view(&conn);
    assert_eq!(after, before);

    // Verify `unresolved_sites_naming` works via `idx_unresolved_rows_callee`.
    let named = store
        .unresolved_sites_naming(1, &["ghost_a".to_string(), "legacy_call".to_string()], 10)
        .unwrap()
        .expect("generation 1 must exist");
    assert_eq!(named["ghost_a"].0.len(), 1);
    assert_eq!(named["ghost_a"].0[0].source_symbol, "pkg/one.py::alpha");
    assert_eq!(named["ghost_a"].0[0].source_file, "pkg/one.py");
    assert_eq!(named["legacy_call"].0.len(), 1);
    assert_eq!(named["legacy_call"].0[0].source_symbol, "pkg/two.py::beta");
    assert_eq!(named["legacy_call"].0[0].source_file, "pkg/two.py");

    // Check foreign keys and integrity.
    let fk_errors: i64 = conn
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk_errors, 0);

    // The two templatizable rows must share a single template row in `unresolved_texts`.
    let template_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM unresolved_texts WHERE text LIKE '%{{file}}%' AND text LIKE '%{{callee}}%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(template_rows, 1);

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn out_of_band_deletions_trigger_global_count_guard_and_restore_rows() {
    let dir = tmp_dir("count-guard");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = [
        ("a.py", "def helper():\n    return 1\n"),
        (
            "b.py",
            "from a import helper\ndef main():\n    return helper() + missing_call()\n",
        ),
    ];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let conn = Connection::open(&db).unwrap();
    let edge_count_before: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM edge_rows WHERE valid_to IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let unresolved_count_before: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM unresolved_rows WHERE valid_to IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(edge_count_before > 0);
    assert!(unresolved_count_before > 0);

    // Delete live rows out-of-band without touching digest_rows.
    conn.execute("DELETE FROM edge_rows WHERE valid_to IS NULL", [])
        .unwrap();
    conn.execute("DELETE FROM unresolved_rows WHERE valid_to IS NULL", [])
        .unwrap();

    // Re-save identical inputs: global live-row count guard must detect the mismatch
    // and fall back to full scan, restoring both tables.
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let edge_count_after: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM edge_rows WHERE valid_to IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let unresolved_count_after: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM unresolved_rows WHERE valid_to IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(edge_count_after, edge_count_before);
    assert_eq!(unresolved_count_after, unresolved_count_before);

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pruning_retires_unreferenced_symbols_and_preserves_referenced_ones() {
    let dir = tmp_dir("symbol-prune");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let commit = |sym: &str, callee: &str| {
        let extractions = vec![extract_file("mod.py", "def f():\n    return 1\n")];
        let resolution = ResolutionResult {
            edges: Vec::new(),
            receiver_types: Default::default(),
            reexport_chains: Default::default(),
            unresolved: vec![UnresolvedReference {
                source_file: "mod.py".into(),
                source_symbol: sym.into(),
                callee_name: callee.into(),
                kind: UnresolvedKind::Call,
                resolution: std::sync::Arc::new(Resolution::Unresolved {
                    reason: format!("no definition found for '{callee}' in 'mod.py'"),
                }),
                class: UnresolvedClass::Unresolved,
                receiver: None,
                site: None,
            }],
        };
        let analysis = analyze(&extractions, &resolution);
        store
            .save_generation(&extractions, &resolution, &analysis)
            .unwrap();
    };

    commit("mod.py::old_sym", "old_callee");
    commit("mod.py::mid_sym", "mid_callee");
    commit("mod.py::live_sym", "live_callee");

    assert_eq!(store.prune_generations_except_latest(1).unwrap(), 2);

    let conn = Connection::open(&db).unwrap();
    let symbols: Vec<String> = conn
        .prepare("SELECT name FROM symbols ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(symbols, vec!["mod.py::live_sym"]);

    let fk_errors: i64 = conn
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk_errors, 0);

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}
