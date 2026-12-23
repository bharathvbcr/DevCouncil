//! Reads that look only where the answer can be, against the read they replaced.
//!
//! Each of these used to walk a whole table: every edge of the generation for
//! one file's, every node for a few symbols' export status, every literal for
//! one symbol's, and the whole analysis document for the 0.4% of it that is not
//! the dead-symbol list. The test for each states the old question in SQL or in
//! Rust and requires the same answer.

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

#[test]
fn a_symbols_export_status_is_found_in_its_own_file_or_anywhere() {
    let (store, first, latest, dir) = two_generations("exports");
    for generation in [first, latest] {
        let all = store
            .all_symbols_in_generation(generation)
            .unwrap()
            .unwrap();
        let mut names: Vec<String> = all.iter().map(|s| s.qualified_name.clone()).collect();
        names.push("src/a.py::absent".to_string());
        names.push("no/such/file.py::absent".to_string());
        let mut expected = std::collections::HashMap::new();
        for symbol in &all {
            *expected
                .entry(symbol.qualified_name.clone())
                .or_insert(false) |= symbol.is_exported;
        }
        assert!(expected.values().any(|e| *e) && expected.values().any(|e| !*e));
        assert_eq!(
            store
                .symbol_export_status_at_generation(generation, &names)
                .unwrap()
                .unwrap(),
            expected
        );
    }
    // A name no indexed path is a prefix of is still found.
    lock_conn(&store.conn)
        .unwrap()
        .execute(
            "UPDATE payload_nodes SET qualified_name = 'detached' WHERE name = 'inner'",
            [],
        )
        .unwrap();
    let detached = store
        .symbol_export_status_at_generation(latest, &["detached".to_string()])
        .unwrap()
        .unwrap();
    assert!(detached.contains_key("detached"), "{detached:?}");
    assert!(store
        .symbol_export_status_at_generation(latest + 1, &["detached".to_string()])
        .unwrap()
        .is_none());
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_symbols_literals_are_read_from_the_generation_and_file_asked_for() {
    let (store, first, latest, dir) = two_generations("literals");
    let writes = |generation, symbols: &[(&str, &str)]| {
        store
            .writes_identifier_literal_in(generation, symbols)
            .unwrap()
    };
    let hidden = ("src/a.py::_hidden", "src/a.py");
    assert_eq!(writes(first, &[hidden]), Some(true));
    // The next generation's literal is a sentence, which names nothing.
    assert_eq!(writes(latest, &[hidden]), Some(false));
    assert_eq!(
        writes(latest, &[("src/b.py::inner", "src/b.py")]),
        Some(false)
    );
    // A file that is not where the name says is looked past, not trusted.
    assert_eq!(
        writes(first, &[("src/a.py::_hidden", "src/b.py")]),
        Some(true)
    );
    assert_eq!(
        writes(first, &[("src/b.py::inner", "src/b.py"), hidden]),
        Some(true)
    );
    assert_eq!(writes(latest + 1, &[hidden]), None);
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
