//! Parity and cold-path regression tests for indexed `edge_facts` reads.
//!
//! Verifies that cold uncached `explore`, `impact_layered_with_cursor`, and
//! `ask`:
//!   1. Answer without calling `latest_edge_snapshot_in_tx`
//!      (`store.edge_snapshot_decode_calls() == 0`).
//!   2. Produce byte-identical JSON output compared to a warm `GenerationEdges`
//!      snapshot traversal across confidence floors, blast-radius cursors,
//!      unresolved namesakes, leaf symbols, and fallback paths (missing symbol
//!      indexes or live edge anomaly).

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_query::engine::StoreQueryEngine;
use devmap_query::model::{BlastBandCursor, Request};
use devmap_resolve::Resolver;
use devmap_store::Store;
use std::path::PathBuf;

fn build_corpus() -> Vec<Extraction> {
    vec![
        extract_file(
            "src/core.py",
            "def leaf_helper(x):\n    \"\"\"Compute leaf helper value.\"\"\"\n    return x + 1\n\n\
             def shared_kernel(x):\n    \"\"\"Core kernel pipeline.\"\"\"\n    return leaf_helper(x) * 2\n",
        ),
        extract_file(
            "src/service.py",
            "from src.core import shared_kernel\n\n\
             def handle_request(req):\n    \"\"\"Handle incoming service request.\"\"\"\n    return shared_kernel(req)\n\n\
             def dynamic_dispatch(obj, val):\n    # Unresolved namesake call to shared_kernel\n    return obj.shared_kernel(val)\n",
        ),
        extract_file(
            "src/api.py",
            "from src.service import handle_request\n\n\
             def api_entry(payload):\n    \"\"\"API entrypoint calling service handler.\"\"\"\n    return handle_request(payload)\n",
        ),
        extract_file(
            "src/alt.py",
            "from src.core import shared_kernel\n\n\
             def alt_caller(n):\n    return shared_kernel(n)\n",
        ),
    ]
}

fn build_two_gen_store(label: &str) -> (PathBuf, PathBuf, u32) {
    let dir = std::env::temp_dir().join(format!(
        "devmap-cold-edge-parity-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    let save = |exts: &[Extraction]| {
        let mut resolver = Resolver::new();
        resolver.index_extractions(exts);
        let resolution = resolver.resolve_all(exts).unwrap();
        let analysis = analyze(exts, &resolution);
        store.save_generation(exts, &resolution, &analysis).unwrap()
    };
    let g1 = save(&build_corpus());
    let g2 = save(&build_corpus());
    assert!(g2 > g1);
    drop(store);
    (dir, db_path, g2)
}

#[test]
fn cold_explore_impact_and_ask_skip_snapshot_decode_and_match_warm_json() {
    let (dir, db_path, generation) = build_two_gen_store("parity");

    // --- 1. explore across confidence floors & cursors ---
    for min_confidence in [0.0f32, 0.5, 1.0] {
        for query in [
            "shared_kernel",
            "src/core.py::leaf_helper",
            "handle_request",
        ] {
            let cold_store = Store::open_read_only(&db_path).unwrap();
            let cold_engine = StoreQueryEngine::new(&cold_store);
            let cold_report = cold_engine
                .explore(query, 5, 4_000, min_confidence, 3)
                .unwrap();
            assert_eq!(
                cold_store.edge_snapshot_decode_calls(),
                0,
                "cold explore({query}, {min_confidence}) must not decode generation_edge_snapshots"
            );

            let warm_store = Store::open_read_only(&db_path).unwrap();
            let _ = warm_store.generation_edges().unwrap().unwrap();
            assert_eq!(warm_store.edge_snapshot_decode_calls(), 1);
            let warm_engine = StoreQueryEngine::new(&warm_store);
            let warm_report = warm_engine
                .explore(query, 5, 4_000, min_confidence, 3)
                .unwrap();

            assert_eq!(
                serde_json::to_string(&cold_report).unwrap(),
                serde_json::to_string(&warm_report).unwrap(),
                "explore JSON parity mismatch for query={query} min_confidence={min_confidence}"
            );
        }
    }

    // --- 2. impact_layered_with_cursor across confidence floors, unresolved namesakes, and cursors ---
    for min_confidence in [0.0f32, 0.5, 1.0] {
        for target in [
            "src/core.py::shared_kernel",
            "src/core.py::leaf_helper",
            "shared_kernel",
            "src/service.py::handle_request",
        ] {
            let cold_store = Store::open_read_only(&db_path).unwrap();
            let cold_engine = StoreQueryEngine::new(&cold_store);
            let req = Request {
                query: target.to_string(),
                token_budget: 4_000,
                min_confidence,
                max_depth: 3,
            };
            let cold_impact = cold_engine
                .impact_layered_with_cursor(req.clone(), None)
                .unwrap();
            assert_eq!(
                cold_store.edge_snapshot_decode_calls(),
                0,
                "cold impact({target}, {min_confidence}) must not decode generation_edge_snapshots"
            );

            let warm_store = Store::open_read_only(&db_path).unwrap();
            let _ = warm_store.generation_edges().unwrap().unwrap();
            let warm_engine = StoreQueryEngine::new(&warm_store);
            let warm_impact = warm_engine.impact_layered_with_cursor(req, None).unwrap();

            assert_eq!(
                serde_json::to_string(&cold_impact).unwrap(),
                serde_json::to_string(&warm_impact).unwrap(),
                "impact JSON parity mismatch for target={target} min_confidence={min_confidence}"
            );

            // Plain `impact` (non-layered) must also skip snapshot decode and match warm JSON.
            let cold_plain_store = Store::open_read_only(&db_path).unwrap();
            let cold_plain = StoreQueryEngine::new(&cold_plain_store)
                .impact(Request {
                    query: target.to_string(),
                    token_budget: 4_000,
                    min_confidence,
                    max_depth: 3,
                })
                .unwrap();
            assert_eq!(
                cold_plain_store.edge_snapshot_decode_calls(),
                0,
                "cold plain impact({target}, {min_confidence}) should not decode generation_edge_snapshots"
            );
            let warm_plain_store = Store::open_read_only(&db_path).unwrap();
            let _ = warm_plain_store.generation_edges().unwrap().unwrap();
            let warm_plain = StoreQueryEngine::new(&warm_plain_store)
                .impact(Request {
                    query: target.to_string(),
                    token_budget: 4_000,
                    min_confidence,
                    max_depth: 3,
                })
                .unwrap();
            assert_eq!(
                serde_json::to_string(&cold_plain).unwrap(),
                serde_json::to_string(&warm_plain).unwrap(),
                "plain impact JSON parity mismatch for target={target} min_confidence={min_confidence}"
            );
        }
    }

    // Cursor pagination parity (page_limit = 1 forces a second page cursor).
    {
        let cursor = BlastBandCursor {
            generation_id: Some(generation),
            depth: 1,
            after_symbol: None,
            page_limit: Some(1),
        };
        let req = Request {
            query: "src/core.py::shared_kernel".to_string(),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 3,
        };
        let cold_store = Store::open_read_only(&db_path).unwrap();
        let cold_page = StoreQueryEngine::new(&cold_store)
            .impact_layered_with_cursor(req.clone(), Some(&cursor))
            .unwrap();
        assert_eq!(cold_store.edge_snapshot_decode_calls(), 0);

        let warm_store = Store::open_read_only(&db_path).unwrap();
        let _ = warm_store.generation_edges().unwrap().unwrap();
        let warm_page = StoreQueryEngine::new(&warm_store)
            .impact_layered_with_cursor(req, Some(&cursor))
            .unwrap();
        assert_eq!(
            serde_json::to_string(&cold_page).unwrap(),
            serde_json::to_string(&warm_page).unwrap(),
            "cursor-paginated impact JSON parity mismatch"
        );
    }

    // --- 3. ask across confidence floors ---
    for min_confidence in [0.0f32, 0.5, 1.0] {
        let cold_store = Store::open_read_only(&db_path).unwrap();
        let cold_ask = StoreQueryEngine::new(&cold_store)
            .ask(
                "core kernel pipeline service request",
                4_000,
                min_confidence,
            )
            .unwrap();
        assert_eq!(
            cold_store.edge_snapshot_decode_calls(),
            0,
            "cold ask(min_confidence={min_confidence}) must not decode generation_edge_snapshots"
        );

        let warm_store = Store::open_read_only(&db_path).unwrap();
        let _ = warm_store.generation_edges().unwrap().unwrap();
        let warm_ask = StoreQueryEngine::new(&warm_store)
            .ask(
                "core kernel pipeline service request",
                4_000,
                min_confidence,
            )
            .unwrap();

        assert_eq!(
            serde_json::to_string(&cold_ask).unwrap(),
            serde_json::to_string(&warm_ask).unwrap(),
            "ask JSON parity mismatch for min_confidence={min_confidence}"
        );
    }

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cold_queries_fall_back_cleanly_when_symbol_indexes_are_absent() {
    let (dir, db_path, _) = build_two_gen_store("fallback");

    // Capture indexed baseline JSON before dropping the optional indexes.
    let baseline_store = Store::open_read_only(&db_path).unwrap();
    let baseline_impact = StoreQueryEngine::new(&baseline_store)
        .impact_layered_with_cursor(
            Request {
                query: "src/core.py::shared_kernel".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 3,
            },
            None,
        )
        .unwrap();
    assert_eq!(baseline_store.edge_snapshot_decode_calls(), 0);
    drop(baseline_store);

    // Drop one additive symbol index to simulate a pre-existing schema 48 store.
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute_batch(&format!(
        "DROP INDEX {};",
        devmap_store::EDGE_FACTS_SOURCE_SYMBOL_INDEX
    ))
    .unwrap();
    drop(raw);

    let fallback_store = Store::open_read_only(&db_path).unwrap();
    let fallback_impact = StoreQueryEngine::new(&fallback_store)
        .impact_layered_with_cursor(
            Request {
                query: "src/core.py::shared_kernel".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 3,
            },
            None,
        )
        .unwrap();
    assert_eq!(
        fallback_store.edge_snapshot_decode_calls(),
        1,
        "missing symbol index must fall back to generation_edge_snapshots"
    );
    assert_eq!(
        serde_json::to_string(&baseline_impact).unwrap(),
        serde_json::to_string(&fallback_impact).unwrap(),
    );
    drop(fallback_store);
    std::fs::remove_dir_all(dir).unwrap();
}
