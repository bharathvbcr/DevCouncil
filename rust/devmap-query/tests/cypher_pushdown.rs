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
        assert_eq!(actual["index_state"], "ready", "{query}");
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

/// Edges sharing `(source, target, relationship, confidence)` collapse to one
/// row. When they disagree on their evidence tier, every execution path must
/// keep the same survivor — the smallest `(resolution_kind, resolution_source)`
/// pair, as `code_graph::graph_core` does — and not whichever edge the store
/// happened to yield first.
#[test]
fn cypher_rows_keep_the_smallest_evidence_of_edges_sharing_an_identity() {
    use devmap_extract::model::EdgeKind;
    use devmap_resolve::model::{Resolution, ResolvedEdge};
    use std::sync::Arc;

    let root = scratch_dir("evidence-dedup");
    let files = [
        (
            "src/alpha.py",
            "from src.beta import run_helper\n\ndef run_alpha():\n    return run_helper()\n\ndef café_worker():\n    return run_helper()\n",
        ),
        ("src/beta.py", "def run_helper():\n    return 42\n"),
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
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).unwrap();

    // Replace every call edge with two twins in the same confidence band and
    // different tiers. The store reads edges highest confidence first, so the
    // `ReceiverType` twin is the one a scan meets first, while the survivor is
    // the `LanguageServer` twin: the smaller label. Insertion order alternates
    // so it cannot produce the right survivor by accident either.
    let calls: Vec<ResolvedEdge> = resolution
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls)
        .cloned()
        .collect();
    assert!(
        calls.len() >= 3,
        "fixture must resolve its calls: {calls:?}"
    );
    resolution
        .edges
        .retain(|edge| edge.edge_kind != EdgeKind::Calls);
    for (index, edge) in calls.iter().enumerate() {
        let twin = |tier: Resolution| {
            ResolvedEdge::resolved(
                edge.source_file.clone(),
                edge.target_file.clone(),
                edge.source_symbol.clone(),
                edge.target_symbol.clone(),
                EdgeKind::Calls,
                Arc::new(tier),
                None,
            )
        };
        let receiver = twin(Resolution::ReceiverType {
            target_symbol: edge.target_symbol.clone(),
            target_file: edge.target_file.clone(),
            receiver_type: "Helper".to_string(),
        });
        let server = twin(Resolution::LanguageServer {
            target_symbol: edge.target_symbol.clone(),
            target_file: edge.target_file.clone(),
            server: "pyright".to_string(),
            server_version: "1".to_string(),
        });
        assert!(receiver.confidence.0 > server.confidence.0);
        if index % 2 == 0 {
            resolution.edges.extend([receiver, server]);
        } else {
            resolution.edges.extend([server, receiver]);
        }
    }

    let analysis = analyze(&extractions, &resolution);
    let store = Store::open(root.join("devmap.sqlite")).unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let graph = graph_core_for_store(&store).unwrap();
    let cancel = Cancel::new();

    // One query per execution path: the edge-snapshot scan, the SQL `GROUP BY`
    // (a filter disables the snapshot scan), and the in-memory edge index (a
    // non-ASCII needle disables pushdown altogether).
    let queries = [
        (
            "MATCH (a)-[r:calls]->(b) RETURN a, r, b LIMIT 50",
            calls.len(),
        ),
        (
            "MATCH (a)-[r:calls]->(b) WHERE starts with(b.path, 'src/') RETURN a, r, b LIMIT 50",
            calls.len(),
        ),
        (
            "MATCH (a)-[r:calls]->(b) WHERE contains(a.name, 'run') RETURN a, r, b LIMIT 50",
            1,
        ),
        (
            "MATCH (a)-[r:calls]->(b) WHERE contains(a.name, 'CAFÉ') RETURN a, r, b LIMIT 50",
            1,
        ),
    ];
    for (query, expected_rows) in queries {
        let from_store = cypher::run_from_store(&store, query, 50, &cancel).unwrap();
        let from_graph = cypher::run(&graph, query, 50);
        let rows = from_store["rows"].as_array().unwrap();
        assert_eq!(rows.len(), expected_rows, "{query}: {from_store}");
        assert_eq!(from_store["total"], expected_rows, "{query}: {from_store}");
        assert_eq!(from_store["rows"], from_graph["rows"], "{query}");
        for row in rows {
            assert_eq!(row["confidence"], "extracted", "{query}: {row}");
            assert_eq!(row["resolution_kind"], "LanguageServer", "{query}: {row}");
            assert_eq!(row["resolution_source"], "stored", "{query}: {row}");
        }
    }

    // A node row has no edge, so it carries none of the three.
    let nodes = cypher::run_from_store(&store, "MATCH (a) RETURN a LIMIT 50", 50, &cancel).unwrap();
    for row in nodes["rows"].as_array().unwrap() {
        for key in ["rel", "confidence", "resolution_kind", "resolution_source"] {
            assert!(row.get(key).is_none(), "`{key}` on a node row: {row}");
        }
    }

    let _ = fs::remove_dir_all(&root);
}
