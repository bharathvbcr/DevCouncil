//! Reads that look only where the answer can be, against the read they replaced.
//!
//! Each of these used to walk everything: every edge of the generation for one
//! file's, and the whole analysis document for the 0.4% of it that is not the
//! dead-symbol list. The test for each states the old question in SQL and
//! requires the same answer.

use super::*;
use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::Resolver;
use rusqlite::params;
use std::path::PathBuf;

fn save(store: &Store, extractions: &[Extraction]) -> u32 {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation(extractions, &resolution, &analysis)
        .unwrap()
}

fn corpus(suffix: &str) -> Vec<Extraction> {
    vec![
        extract_file(
            "src/a.py",
            &format!(
                "from src.b import shared\n\ndef _hidden():\n    return 'kernel_name{suffix}'\n\n\
                 def opened():\n    return shared(_hidden())\n"
            ),
        ),
        extract_file(
            "src/b.py",
            "def shared(x):\n    return inner(x)\n\ndef inner(x):\n    return 'two words'\n",
        ),
        extract_file(
            "src/c.py",
            "from src.b import shared\nfrom src.a import opened\n\n\
             def unused():\n    shared(1)\n    return opened()\n",
        ),
    ]
}

/// Two generations in a file: rows of the first are closed, so a lookup that
/// forgets the validity range answers for the wrong one.
fn two_generations(label: &str) -> (Store, u32, u32, PathBuf) {
    let dir =
        std::env::temp_dir().join(format!("devmap-scoped-read-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(dir.join("devmap.sqlite")).unwrap();
    let first = save(&store, &corpus(""));
    let second = save(&store, &corpus(" is now prose"));
    assert!(second > first);
    (store, first, second, dir)
}

#[test]
fn one_files_edges_are_the_edges_with_an_endpoint_in_it() {
    let (store, _, latest, dir) = two_generations("edges");
    for path in ["src/a.py", "src/b.py", "src/c.py", "src/absent.py"] {
        for min_confidence in [0.0f32, 0.95] {
            for (side, either) in [(EdgeSide::Outbound, false), (EdgeSide::Either, true)] {
                let conn = lock_conn(&store.conn).unwrap();
                let mut stmt = conn
                    .prepare(
                        "SELECT sp.path, tp.path, e.source_symbol, e.target_symbol,
                                e.edge_kind, e.confidence, e.resolution
                         FROM generation_edges e
                         JOIN paths sp ON sp.id = e.source_file_id
                         JOIN paths tp ON tp.id = e.target_file_id
                         WHERE e.generation_id = ?1
                           AND (sp.path = ?2 OR (?4 AND tp.path = ?2))
                           AND CAST(ROUND(e.confidence * 1000) AS INTEGER)
                               >= CAST(ROUND(?3 * 1000) AS INTEGER)
                         ORDER BY e.confidence DESC, sp.path, tp.path,
                                  e.source_symbol, e.target_symbol, e.edge_kind",
                    )
                    .unwrap();
                let whole: Vec<StoredEdge> = stmt
                    .query_map(params![latest, path, min_confidence, either], |row| {
                        Ok(StoredEdge {
                            source_file: row.get(0)?,
                            target_file: row.get(1)?,
                            source_symbol: row.get(2)?,
                            target_symbol: row.get(3)?,
                            edge_kind: row.get(4)?,
                            confidence: row.get(5)?,
                            resolution: row.get(6)?,
                        })
                    })
                    .unwrap()
                    .collect::<Result<_>>()
                    .unwrap();
                if path != "src/absent.py" && min_confidence == 0.0 {
                    assert!(!whole.is_empty(), "{path} has edges to compare");
                }
                let scoped =
                    Store::edges_for_file_in(&conn, latest, path, min_confidence, side).unwrap();
                assert_eq!(scoped, whole, "{path} {side:?} at {min_confidence}");
            }
        }
    }
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Either side of one file is a lookup, never a walk of the generation's edges.
#[test]
fn one_files_edges_are_looked_up_by_each_endpoint() {
    let (store, _, latest, dir) = two_generations("plan");
    let conn = lock_conn(&store.conn).unwrap();
    for (side, lookups) in [(EdgeSide::Outbound, 1), (EdgeSide::Either, 2)] {
        let plan: Vec<String> = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                Store::edges_for_file_sql(side)
            ))
            .unwrap()
            .query_map(params![latest, 1, 0.0], |row| row.get(3))
            .unwrap()
            .collect::<Result<_>>()
            .unwrap();
        let by_file = plan
            .iter()
            .filter(|step| {
                step.starts_with("SEARCH")
                    && (step.contains("(source_file_id=?") || step.contains("(target_file_id=?"))
            })
            .count();
        assert_eq!(by_file, lookups, "{side:?}: {plan:#?}");
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN f")),
            "{side:?}: {plan:#?}"
        );
    }
    drop(conn);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_bounded_analysis_is_what_sqlite_leaves_of_the_document() {
    let (store, _, latest, dir) = two_generations("analysis");
    let conn = lock_conn(&store.conn).unwrap();
    let stripped: String = conn
        .query_row(
            "SELECT json_remove(analysis_json, '$.dead_symbols', '$.communities')
             FROM generations WHERE id = ?1",
            params![latest],
            |row| row.get(0),
        )
        .unwrap();
    let whole: String = conn
        .query_row(
            "SELECT analysis_json FROM generations WHERE id = ?1",
            params![latest],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !whole.contains("\"dead_symbols\":[]"),
        "there is a list to cut: {whole}"
    );
    // A field added to the summary between the two arrays and `status` would be
    // in one of these and not in the other.
    let cut = Store::analysis_excerpt_in(&conn, latest)
        .unwrap()
        .expect("a document this store wrote is cut, not parsed");
    let value = |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap();
    assert_eq!(value(&cut), value(&stripped));
    drop(conn);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_analysis_whose_cuts_are_not_proven_is_not_cut() {
    let head = br#"{"total_files":1,"total_symbols":2,"total_edges":3,"dead_symbols":[{"a":1}]"#;
    let status = "\"Ok\"";
    let cut =
        |head: &[u8], tail: &str| super::query::analysis_excerpt(status, head, tail.as_bytes());
    assert_eq!(
        cut(head, r#"],"communities":[],"status":"Ok","unwired":null}"#).as_deref(),
        Some(r#"{"total_files":1,"total_symbols":2,"total_edges":3,"status":"Ok","unwired":null}"#)
    );
    // Schema 50+: `dead_symbols` is omitted, so `communities` is the first array.
    let head_v50 =
        br#"{"total_files":1,"total_symbols":2,"total_edges":3,"communities":[{"id":1}]"#;
    assert_eq!(
        cut(head_v50, r#"],"status":"Ok","unwired":null}"#).as_deref(),
        Some(r#"{"total_files":1,"total_symbols":2,"total_edges":3,"status":"Ok","unwired":null}"#)
    );
    // A `status` inside another object: its tail closes more than one.
    assert_eq!(
        cut(head, r#"{"x":[],"status":"Ok","b":1}],"communities":[]}"#),
        None
    );
    // A document whose first array is not at the top level.
    assert_eq!(
        cut(
            br#"{"other":{"n":1,"dead_symbols":["#,
            r#"],"status":"Ok","b":1}"#
        ),
        None
    );
    // Written another way, cut short, or without the list.
    assert_eq!(cut(head, r#"],"status": "Ok","b":1}"#), None);
    assert_eq!(cut(head, r#"],"status":"Ok","b":"#), None);
    assert_eq!(
        cut(br#"{"total_files":1}"#, r#"{"status":"Ok","b":1}"#),
        None
    );
}

#[test]
fn an_analysis_changed_behind_the_store_is_read_again() {
    let (store, _, latest, dir) = two_generations("changed");
    let unresolved = || {
        store
            .search_page("shared", 5)
            .unwrap()
            .unwrap()
            .analysis
            .unwrap()
            .unresolved_calls
    };
    unresolved();
    let other = Connection::open(dir.join("devmap.sqlite")).unwrap();
    other
        .execute(
            "UPDATE generations SET analysis_json = json_set(analysis_json, '$.unresolved_calls', 4242)
             WHERE id = ?1",
            params![latest],
        )
        .unwrap();
    assert_eq!(unresolved(), Some(4242));
    other
        .execute(
            "UPDATE generations SET analysis_json = '{not json' WHERE id = ?1",
            params![latest],
        )
        .unwrap();
    assert!(store.search_page("shared", 5).is_err());
    assert!(store.dead_page(5).is_err());
    drop(other);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn one_symbols_edges_are_the_edges_with_an_endpoint_matching_it() {
    let (store, _, latest, dir) = two_generations("sym-edges");
    assert_eq!(store.edge_snapshot_decode_calls(), 0);
    for symbol in [
        "src/a.py::opened",
        "src/b.py::shared",
        "src/b.py::inner",
        "src/c.py::unused",
        "src/absent.py::missing",
    ] {
        for min_confidence in [0.0f32, 0.95] {
            for (side, out_ok, in_ok) in [
                (SymbolEdgeSide::Outbound, true, false),
                (SymbolEdgeSide::Inbound, false, true),
                (SymbolEdgeSide::Either, true, true),
            ] {
                let conn = lock_conn(&store.conn).unwrap();
                let mut stmt = conn
                    .prepare(
                        "SELECT sp.path, tp.path, e.source_symbol, e.target_symbol,
                                e.edge_kind, e.confidence, e.resolution
                         FROM generation_edges e
                         JOIN paths sp ON sp.id = e.source_file_id
                         JOIN paths tp ON tp.id = e.target_file_id
                         WHERE e.generation_id = ?1
                           AND ((?4 AND e.source_symbol = ?2) OR (?5 AND e.target_symbol = ?2))
                           AND CAST(ROUND(e.confidence * 1000) AS INTEGER)
                               >= CAST(ROUND(?3 * 1000) AS INTEGER)",
                    )
                    .unwrap();
                let mut whole: Vec<StoredEdge> = stmt
                    .query_map(
                        params![latest, symbol, min_confidence, out_ok, in_ok],
                        |row| {
                            Ok(StoredEdge {
                                source_file: row.get(0)?,
                                target_file: row.get(1)?,
                                source_symbol: row.get(2)?,
                                target_symbol: row.get(3)?,
                                edge_kind: row.get(4)?,
                                confidence: row.get(5)?,
                                resolution: row.get(6)?,
                            })
                        },
                    )
                    .unwrap()
                    .collect::<Result<_>>()
                    .unwrap();
                whole.sort_by(|left, right| {
                    f64::from(right.confidence)
                        .total_cmp(&f64::from(left.confidence))
                        .then_with(|| left.source_file.cmp(&right.source_file))
                        .then_with(|| left.target_file.cmp(&right.target_file))
                        .then_with(|| left.source_symbol.cmp(&right.source_symbol))
                        .then_with(|| left.target_symbol.cmp(&right.target_symbol))
                        .then_with(|| left.edge_kind.cmp(&right.edge_kind))
                        .then_with(|| left.resolution.cmp(&right.resolution))
                });
                drop(stmt);
                drop(conn);

                let scoped = store
                    .edges_for_symbols_in_generation(latest, &[symbol], side, min_confidence, None)
                    .unwrap();
                assert_eq!(scoped, whole, "{symbol} {side:?} at {min_confidence}");
                if side == SymbolEdgeSide::Either {
                    let latest_scoped = store
                        .latest_edges_for_symbol(symbol, min_confidence)
                        .unwrap();
                    assert_eq!(latest_scoped, whole, "latest_edges_for_symbol {symbol}");
                }
            }
        }
    }
    assert_eq!(
        store.edge_snapshot_decode_calls(),
        0,
        "indexed symbol edge lookups must never decode generation_edge_snapshots"
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn one_symbols_edges_are_looked_up_by_each_symbol_index() {
    let (store, _, latest, dir) = two_generations("sym-plan");
    let conn = lock_conn(&store.conn).unwrap();
    for (side, expected_indexes) in [
        (
            SymbolEdgeSide::Outbound,
            vec![crate::schema::EDGE_FACTS_SOURCE_SYMBOL_INDEX],
        ),
        (
            SymbolEdgeSide::Inbound,
            vec![crate::schema::EDGE_FACTS_TARGET_SYMBOL_INDEX],
        ),
        (
            SymbolEdgeSide::Either,
            vec![
                crate::schema::EDGE_FACTS_SOURCE_SYMBOL_INDEX,
                crate::schema::EDGE_FACTS_TARGET_SYMBOL_INDEX,
            ],
        ),
    ] {
        let plan: Vec<String> = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                Store::edges_for_symbol_sql(side)
            ))
            .unwrap()
            .query_map(params![latest, 1, 0.0], |row| row.get(3))
            .unwrap()
            .collect::<Result<_>>()
            .unwrap();
        for idx in expected_indexes {
            assert!(
                plan.iter().any(|step| step.contains(idx)),
                "{side:?} missing {idx}: {plan:#?}"
            );
        }
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN e")),
            "{side:?} unexpectedly scanned edge_facts: {plan:#?}"
        );
    }
    drop(conn);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cold_edge_readiness_falls_back_when_indexes_missing_or_anomaly_present() {
    let (store, _, latest, dir) = two_generations("cold-ready");
    let db_path = dir.join("devmap.sqlite");
    // Off until a handle asks for it, however ready the store is.
    assert!(matches!(
        store.cold_edge_readiness().unwrap(),
        ColdEdgeReadiness::Fallback
    ));
    store.read_edges_by_index();
    assert!(matches!(
        store.cold_edge_readiness().unwrap(),
        ColdEdgeReadiness::Indexed { generation, .. } if generation == latest
    ));
    assert_eq!(store.edge_snapshot_decode_calls(), 0);

    // Warming the cache switches readiness to Cached so daemon/MCP keeps using memory.
    let _ = store.generation_edges().unwrap().unwrap();
    assert_eq!(store.edge_snapshot_decode_calls(), 1);
    assert!(matches!(
        store.cold_edge_readiness().unwrap(),
        ColdEdgeReadiness::Cached(generation, _) if generation == latest
    ));
    drop(store);

    // Dropping one of the optional symbol indexes keeps read-only open working
    // and routes cold_edge_readiness to Fallback.
    let raw = Connection::open(&db_path).unwrap();
    raw.execute_batch(&format!(
        "DROP INDEX {};",
        crate::schema::EDGE_FACTS_TARGET_SYMBOL_INDEX
    ))
    .unwrap();
    drop(raw);

    let ro = Store::open_read_only(&db_path).unwrap();
    ro.read_edges_by_index();
    assert!(matches!(
        ro.cold_edge_readiness().unwrap(),
        ColdEdgeReadiness::Fallback
    ));
    drop(ro);

    // Re-opening read-write heals the missing index automatically.
    let healed = Store::open(&db_path).unwrap();
    healed.read_edges_by_index();
    assert!(matches!(
        healed.cold_edge_readiness().unwrap(),
        ColdEdgeReadiness::Indexed { generation, .. } if generation == latest
    ));
    drop(healed);

    // Out-of-band live edge anomaly also forces Fallback.
    let raw = Connection::open(&db_path).unwrap();
    raw.execute(
        "UPDATE edge_facts SET resolution = NULL WHERE valid_to IS NULL",
        [],
    )
    .unwrap();
    drop(raw);

    let ro = Store::open_read_only(&db_path).unwrap();
    ro.read_edges_by_index();
    assert!(matches!(
        ro.cold_edge_readiness().unwrap(),
        ColdEdgeReadiness::Fallback
    ));
    drop(ro);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A path can hold the `::` that ends it in a symbol's name.
#[test]
fn a_symbol_is_found_in_a_file_whose_path_holds_the_separator() {
    let store = Store::open_in_memory().unwrap();
    let source = "def baz():\n    return 1\n";
    let generation = save(
        &store,
        &[
            extract_file("lib/Foo::Bar.py", source),
            extract_file("x.py", source),
        ],
    );
    let names = [
        "lib/Foo::Bar.py",
        "lib/Foo::Bar.py::baz",
        "x.py",
        "x.py::baz",
    ]
    .map(String::from);
    let found: Vec<String> = store
        .symbols_by_qualified_names_in_generation(generation, &names)
        .unwrap()
        .into_iter()
        .map(|symbol| symbol.qualified_name)
        .collect();
    assert_eq!(found, names);
}
