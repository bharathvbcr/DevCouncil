//! A stored analysis that cannot be read must not answer like one that is not there.
//!
//! `Store::dead_page` reads its coverage disclosure with
//! `json_remove(analysis_json, '$.dead_symbols', '$.communities')`, so the two
//! unbounded arrays are dropped inside SQLite instead of crossing into this
//! process — measured on the benchmark corpus at 10,122,764 bytes in the column
//! against 200 that survive the strip.
//!
//! That is only safe while corruption and absence stay distinguishable. If a
//! malformed blob came back as SQL `NULL`, `dead_page` would report
//! `analysis: None`, `dead_symbol_coverage_gap` would render "the analysis
//! summary for this generation could not be read" — which is honest — but the
//! same `None` is what a generation with no analysis produces, and nothing
//! would have failed. This pins the stronger behaviour: the read *errors*.
//!
//! **This is a structural guard, not a red test, and it was checked rather than
//! assumed.** Run against the previous spelling — `SELECT analysis_json`, with
//! serde doing the rejecting — it still passes, because that spelling also
//! errored on a malformed blob. There is no pre-fix state in which it fails.
//! What it pins is the property the `json_remove` read now depends on: a
//! future change that let corruption arrive as SQL `NULL` — `json_extract`
//! behaves that way for a missing path — would turn "could not be read" into
//! "is not there", and this is what would catch it.
//!
//! No parsing frontend is used, so this target builds and runs with
//! `--no-default-features`, which is the shape an embedder links.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_store::Store;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Insert one `generations` row carrying `analysis_json` verbatim.
fn store_with_analysis(label: &str, analysis_json: &str) -> (Store, PathBuf) {
    let dir = tmp_dir(label);
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).expect("store opens");
    drop(store);
    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw open");
        conn.execute(
            "INSERT INTO generations (created_at, head_sha, analysis_json) VALUES (1.0, 'abc', ?1)",
            rusqlite::params![analysis_json],
        )
        .expect("insert generation");
    }
    (Store::open(&db_path).expect("store reopens"), db_path)
}

#[test]
fn a_malformed_analysis_blob_is_refused_rather_than_read_as_no_analysis() {
    // Control: a well-formed summary reads back, and the stripped columns do
    // not stop the disclosure fields arriving.
    let (healthy, _keep) = store_with_analysis(
        "analysis-ok",
        r#"{"total_files":3,"total_symbols":9,"total_edges":11,"status":"Ok",
            "unresolved_calls":4,"dead_symbols":[],"communities":[]}"#,
    );
    let page = healthy
        .dead_page(16)
        .expect("a healthy analysis reads")
        .expect("the store holds a generation");
    let analysis = page
        .analysis
        .expect("a well-formed summary must survive the strip");
    assert_eq!(analysis.total_files, 3);
    assert_eq!(
        analysis.unresolved_calls,
        Some(4),
        "the disclosure fields must survive json_remove, or the strip took too much"
    );

    // The real case: the column holds bytes that are not JSON.
    let (corrupt, _keep) = store_with_analysis("analysis-corrupt", "{not json at all");
    let outcome = corrupt.dead_page(16);
    assert!(
        outcome.is_err(),
        "a corrupt analysis must be an error, not `analysis: None` — None is what \
         a generation with no analysis produces, and the two must not be the same \
         answer. Got: {:?}",
        outcome.map(|page| page.map(|p| (p.generation, p.analysis.is_some())))
    );
}

#[test]
fn symbol_snapshots_reject_corrupt_or_partial_attribution_metadata() {
    for breakdown in [
        "{}",
        "[]",
        "1",
        r#"{"unresolved_sites":1}"#,
        r#"{"unresolved_sites":1,"explained_sites":-1}"#,
        r#"{"unresolved_sites":"1","explained_sites":0}"#,
    ] {
        let summary = format!(
            r#"{{"total_files":0,"total_symbols":0,"total_edges":0,"status":"Ok","unresolved_calls":1,"resolution_rate":{breakdown}}}"#
        );
        let (store, path) = store_with_analysis("invalid-attribution", &summary);
        assert!(store.all_symbols_page().is_err(), "{summary}");
        assert!(store.search_page("missing", 10).is_err(), "{summary}");
        assert!(store.dead_page(10).is_err(), "{summary}");
        drop(store);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

/// Status reads the persisted rate via `json_extract`. Absence must stay
/// `None` — unexplained is not zero — and a present object must round-trip
/// including `by_language`.
#[test]
fn latest_resolution_rate_treats_absence_as_unmeasured_not_zero() {
    let (absent, path) = store_with_analysis(
        "rate-absent",
        r#"{"total_files":1,"total_symbols":1,"total_edges":0,"status":"Ok",
            "dead_symbols":[],"communities":[]}"#,
    );
    assert_eq!(
        absent.latest_resolution_rate().unwrap(),
        None,
        "a pre-rate summary must not invent a zero resolution_rate"
    );
    drop(absent);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();

    let rate = serde_json::json!({
        "resolved_sites": 2,
        "unresolved_sites": 1,
        "explained_sites": 1,
        "gross_permille": 666,
        "net_permille": 1000,
        "by_language": {
            "python": {
                "extracts_calls": true,
                "resolved_sites": 2,
                "unresolved_sites": 1,
                "explained_sites": 1,
                "gross_permille": 666,
                "net_permille": 1000
            }
        }
    });
    let summary = format!(
        r#"{{"total_files":1,"total_symbols":2,"total_edges":2,"status":"Ok",
            "dead_symbols":[],"communities":[],"resolution_rate":{rate}}}"#
    );
    let (present, path) = store_with_analysis("rate-present", &summary);
    let loaded = present
        .latest_resolution_rate()
        .unwrap()
        .expect("a recorded rate must load");
    assert_eq!(loaded.resolved_sites, 2);
    assert_eq!(loaded.by_language["python"].net_permille, Some(1000));
    drop(present);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();

    let (corrupt, path) = store_with_analysis(
        "rate-corrupt",
        r#"{"total_files":0,"total_symbols":0,"total_edges":0,"status":"Ok",
            "dead_symbols":[],"communities":[],"resolution_rate":"not-an-object"}"#,
    );
    assert!(
        corrupt.latest_resolution_rate().is_err(),
        "a malformed rate must error, not read as unmeasured"
    );
    drop(corrupt);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn unwired_scan_distinguishes_absence_from_corruption() {
    let (absent, path) = store_with_analysis(
        "unwired-absent",
        r#"{"total_files":1,"total_symbols":1,"total_edges":0,"status":"Ok",
            "dead_symbols":[],"communities":[]}"#,
    );
    let page = absent
        .dead_page(16)
        .expect("older generation without unwired must load")
        .expect("generation exists");
    assert!(
        page.unwired.is_none(),
        "absent unwired must arrive as None, not empty"
    );
    drop(absent);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();

    let (corrupt, path) = store_with_analysis(
        "unwired-corrupt",
        r#"{"total_files":1,"total_symbols":1,"total_edges":0,"status":"Ok",
            "dead_symbols":[],"communities":[],"unwired":"not-an-object"}"#,
    );
    assert!(
        corrupt.dead_page(16).is_err(),
        "corrupt unwired blob must error rather than read as absent"
    );
    drop(corrupt);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[cfg(feature = "parse")]
#[test]
fn dead_page_filtered_narrows_rows_counts_unreachable_files_and_unwired_in_sql() {
    let extractions: Vec<devmap_extract::model::Extraction> =
        serde_json::from_value(serde_json::json!([
            {
                "file_path": "src/billing/unused.py",
                "language": "python",
                "content_hash": 1,
                "symbols": [
                    {
                        "name": "orphan_fn",
                        "qualified_name": "src/billing/unused.py::orphan_fn",
                        "kind": "Function",
                        "visibility": "Public",
                        "span": {"start_byte": 0, "end_byte": 10},
                        "is_exported": true,
                        "parent_name": null,
                        "signature": null,
                        "doc_comment": null
                    },
                    {
                        "name": "OrphanClass",
                        "qualified_name": "src/billing/unused.py::OrphanClass",
                        "kind": "Class",
                        "visibility": "Public",
                        "span": {"start_byte": 11, "end_byte": 20},
                        "is_exported": true,
                        "parent_name": null,
                        "signature": null,
                        "doc_comment": null
                    }
                ],
                "imports": [],
                "calls": [],
                "exports": [],
                "references": [],
                "routes": [],
                "wiring": [],
                "diagnostics": [],
                "parse_outcome": "Clean",
                "engine": {"TreeSitter": {"grammar": "python", "grammar_version": 1}}
            },
            {
                "file_path": "pkg/legacy/old.go",
                "language": "go",
                "content_hash": 2,
                "symbols": [
                    {
                        "name": "oldFunc",
                        "qualified_name": "pkg/legacy/old.go::oldFunc",
                        "kind": "Function",
                        "visibility": "Public",
                        "span": {"start_byte": 0, "end_byte": 10},
                        "is_exported": true,
                        "parent_name": null,
                        "signature": null,
                        "doc_comment": null
                    }
                ],
                "imports": [],
                "calls": [],
                "exports": [],
                "references": [],
                "routes": [],
                "wiring": [],
                "diagnostics": [],
                "parse_outcome": "Clean",
                "engine": {"TreeSitter": {"grammar": "go", "grammar_version": 1}}
            },
            {
                "file_path": "src/billing/helper.ts",
                "language": "typescript",
                "content_hash": 3,
                "symbols": [
                    {
                        "name": "helperFn",
                        "qualified_name": "src/billing/helper.ts::helperFn",
                        "kind": "Function",
                        "visibility": "Public",
                        "span": {"start_byte": 0, "end_byte": 10},
                        "is_exported": true,
                        "parent_name": null,
                        "signature": null,
                        "doc_comment": null
                    }
                ],
                "imports": [],
                "calls": [],
                "exports": [],
                "references": [],
                "routes": [],
                "wiring": [],
                "diagnostics": [],
                "parse_outcome": "Clean",
                "engine": {"TreeSitter": {"grammar": "typescript", "grammar_version": 1}}
            }
        ]))
        .expect("synthetic extractions");

    let resolution = devmap_resolve::Resolver::new()
        .resolve_all(&extractions)
        .expect("resolution");
    let analysis: devmap_analyze::AnalysisSummary = serde_json::from_value(serde_json::json!({
        "total_files": 3,
        "total_symbols": 4,
        "total_edges": resolution.edges.len(),
        "status": "Ok",
        "dead_symbols": [
            {
                "symbol_name": "orphan_fn",
                "file_path": "src/billing/unused.py",
                "confidence": 0.9,
                "is_exempt": false,
                "exemption_reason": null
            },
            {
                "symbol_name": "OrphanClass",
                "file_path": "src/billing/unused.py",
                "confidence": 0.65,
                "is_exempt": false,
                "exemption_reason": null
            },
            {
                "symbol_name": "oldFunc",
                "file_path": "pkg/legacy/old.go",
                "confidence": 0.95,
                "is_exempt": false,
                "exemption_reason": null
            },
            {
                "symbol_name": "helperFn",
                "file_path": "src/billing/helper.ts",
                "confidence": 0.9,
                "is_exempt": false,
                "exemption_reason": null
            }
        ],
        "communities": [],
        "dead_clusters": {
            "clusters": [],
            "unreachable_files": ["src/billing/unused.py", "pkg/legacy/old.go", "src/billing/helper.ts"],
            "entry_roots": 0,
            "truncated_clusters": 0,
            "refused_oversized_graph": false
        },
        "unwired": {
            "paths": ["src/billing/unused.py", "pkg/legacy/old.go", "src/billing/helper.ts"],
            "candidates": [
                {"path": "src/billing/unused.py", "confidence": 0.9, "reason": "direct_zero_inbound"},
                {"path": "pkg/legacy/old.go", "confidence": 0.9, "reason": "direct_zero_inbound"},
                {"path": "src/billing/helper.ts", "confidence": 0.9, "reason": "direct_zero_inbound"}
            ],
            "excluded_import_blind": 0,
            "excluded_non_code": 0,
            "excluded_not_code_reasons": {},
            "excluded_entry_roots": 0,
            "excluded_test_files": 0,
            "excluded_vendored": 0,
            "excluded_generated": 0
        }
    }))
    .expect("synthetic analysis");

    let store = Store::open_in_memory().expect("store opens");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");

    // Filter by path prefix
    let filter = devmap_store::DeadFilter {
        paths: vec!["src/billing".to_string()],
        ..Default::default()
    };
    let page = store
        .dead_page_filtered(16, Some(&filter))
        .unwrap()
        .unwrap();
    assert_eq!(page.total_non_exempt, 3);
    assert_eq!(
        page.dead_clusters.as_ref().unwrap().unreachable_files,
        vec!["src/billing/unused.py", "src/billing/helper.ts"]
    );
    assert_eq!(
        page.unwired.as_ref().unwrap().paths,
        vec!["src/billing/unused.py", "src/billing/helper.ts"]
    );

    // Filter by language + min_confidence
    let filter = devmap_store::DeadFilter {
        languages: vec!["go".to_string()],
        min_confidence: 0.9,
        ..Default::default()
    };
    let page = store
        .dead_page_filtered(16, Some(&filter))
        .unwrap()
        .unwrap();
    assert_eq!(page.total_non_exempt, 1);
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].symbol_name, "oldFunc");
    assert_eq!(
        page.dead_clusters.as_ref().unwrap().unreachable_files,
        vec!["pkg/legacy/old.go"]
    );
    assert_eq!(
        page.unwired.as_ref().unwrap().paths,
        vec!["pkg/legacy/old.go"]
    );

    // Filter by kind
    let filter = devmap_store::DeadFilter {
        kinds: vec!["Class".to_string()],
        ..Default::default()
    };
    let page = store
        .dead_page_filtered(16, Some(&filter))
        .unwrap()
        .unwrap();
    assert_eq!(page.total_non_exempt, 1);
    assert_eq!(page.rows[0].symbol_name, "OrphanClass");
}
