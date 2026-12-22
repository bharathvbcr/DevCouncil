//! Integration tests for SQLite-pushed Cypher queries (`cypher::run_from_store`).
//!
//! Verifies 100% JSON output parity against `graph_core_for_store` +
//! `cypher::run` across node-only, edge, multi-relationship, `EXTENDS` alias,
//! `contains(a.name, ...)`, `starts with(b.path, ...)`, routes, and non-ASCII
//! fallback queries, and proves `run_from_store` never reads `file_payloads` or
//! `generation_edge_snapshots`.

use std::fs;
use std::path::{Path, PathBuf};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_query::{cypher, graph_core_for_store, Cancel};
use devmap_resolve::Resolver;
use devmap_store::Store;

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-cypher-pushdown-{tag}-{}-{}",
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

fn build_fixture(root: &Path) -> Store {
    let files = [
        (
            "src/alpha.py",
            "from src.beta import HelperBase, run_helper\n\nclass AlphaChild(HelperBase):\n    def run_alpha(self):\n        return run_helper()\n\ndef café_worker():\n    return run_helper()\n",
        ),
        (
            "src/beta.py",
            "class HelperBase:\n    def base_method(self):\n        return 1\n\ndef run_helper():\n    return 42\n",
        ),
        (
            "src/routes.py",
            "from src.beta import run_helper\n\n@app.get('/health')\ndef health_check():\n    return run_helper()\n",
        ),
        (
            "lib/other.py",
            "from src.beta import run_helper\n\ndef other_caller():\n    return run_helper()\n",
        ),
    ];

    let mut extractions: Vec<Extraction> = Vec::new();
    for (rel, content) in files {
        let full = root.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, content).unwrap();
        extractions.push(extract_file(rel, content));
    }

    let db_path = root.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let edges = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &edges);
    store
        .save_generation(&extractions, &edges, &analysis)
        .unwrap();
    store
}

#[test]
fn cypher_pushdown_matches_code_graph_across_query_shapes() {
    let root = scratch_dir("parity");
    let store = build_fixture(&root);
    let graph = graph_core_for_store(&store).unwrap();
    let cancel = Cancel::new();

    let queries = [
        "MATCH (a) RETURN a LIMIT 3",
        "MATCH (a) RETURN a LIMIT 50",
        "MATCH (a) WHERE contains(a.name, 'helper') RETURN a LIMIT 5",
        "MATCH (a) WHERE contains(a.name, 'RUN') RETURN a LIMIT 2",
        "MATCH (a) WHERE contains(a.name, 'CAFÉ') RETURN a LIMIT 5",
        "MATCH (a)-[r:calls]->(b) RETURN a, r, b LIMIT 2",
        "MATCH (a)-[r:calls]->(b) RETURN a, r, b LIMIT 50",
        "MATCH (a)-[r:calls|imports]->(b) RETURN a, r, b LIMIT 4",
        "MATCH (a)-[r:EXTENDS]->(b) RETURN a, r, b LIMIT 10",
        "MATCH (a)-[r:calls]->(b) WHERE contains(a.name, 'run') AND starts with(b.path, 'src/') RETURN a, r, b LIMIT 10",
        "MATCH (a)-[r:calls]->(b) WHERE starts with(b.path, 'src/beta') RETURN a, r, b LIMIT 1",
        "MATCH (a)-[r:routes_to]->(b) RETURN a, r, b LIMIT 10",
    ];

    for query in queries {
        let mut expected = cypher::run(&graph, query, 50);
        let mut actual = cypher::run_from_store(&store, query, 50, &cancel).unwrap();
        assert!(
            actual.get("source_freshness").is_some(),
            "store-backed cypher must emit source_freshness for query: {query}"
        );
        assert!(
            expected.get("source_freshness").is_some(),
            "graph-only cypher must emit source_freshness for query: {query}"
        );
        // Store-backed queries report store freshness and corpus-level
        // unresolved-attribution caveats that the graph-only path cannot read.
        // `index_state` describes the store too.
        if actual["ok"] == serde_json::json!(true) {
            assert_eq!(actual["index_state"], "ready", "{query}");
        }
        if let Some(m) = actual.as_object_mut() {
            m.remove("index_state");
            m.remove("source_freshness");
            m.remove("honesty");
            m.remove("walk_incomplete");
        }
        if let Some(m) = expected.as_object_mut() {
            m.remove("source_freshness");
            m.remove("honesty");
            m.remove("walk_incomplete");
        }
        assert_eq!(
            actual, expected,
            "Cypher SQLite pushdown drifted from code_graph for query: {query}"
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cypher_pushdown_never_reads_file_payloads_or_edge_snapshots() {
    let root = scratch_dir("no-blobs");
    let _store = build_fixture(&root);
    let db_path = root.join("devmap.sqlite");

    let cancel = Cancel::new();
    let queries = [
        "MATCH (a) RETURN a LIMIT 3",
        "MATCH (a) WHERE contains(a.name, 'helper') RETURN a LIMIT 5",
        "MATCH (a)-[r:calls]->(b) RETURN a, r, b LIMIT 2",
        "MATCH (a)-[r:calls|imports]->(b) WHERE starts with(b.path, 'src/') RETURN a, r, b LIMIT 5",
    ];
    let expected: Vec<serde_json::Value> = {
        let store = Store::open(&db_path).unwrap();
        queries
            .iter()
            .map(|q| cypher::run_from_store(&store, q, 50, &cancel).unwrap())
            .collect()
    };

    // Clear `file_payloads` and `generation_edge_snapshots` so any code path
    // that attempts to load payloads or edge snapshots would return empty/broken
    // answers.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DELETE FROM file_payloads;
             DELETE FROM generation_edge_snapshots;",
        )
        .unwrap();
    }

    let store = Store::open(&db_path).unwrap();
    for (query, exp) in queries.iter().zip(expected.iter()) {
        let actual = cypher::run_from_store(&store, query, 50, &cancel).unwrap();
        assert_eq!(
            &actual, exp,
            "Cypher pushdown must not depend on file_payloads or generation_edge_snapshots: {query}"
        );
        assert!(
            actual["total"].as_u64().unwrap_or(0) > 0,
            "expected non-empty matches for {query}"
        );
    }

    let _ = fs::remove_dir_all(&root);
}
