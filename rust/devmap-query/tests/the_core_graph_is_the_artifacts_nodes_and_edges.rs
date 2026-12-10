//! `cypher`, `routes`, `shape-check` and `api-impact` read two arrays of the
//! exported graph — `nodes` and `edges` — and nothing else in it. Measured on
//! this repository's store (release binary, n=7):
//!
//! ```text
//! cypher       643 ms     search  8 ms
//! ```
//!
//! Every one of those milliseconds beyond the two arrays was the rest of the
//! artifact: a `git log` for the churn panel (122 ms), the intel panels, the
//! dead-code list, the subsystem summary. The core value stops at the arrays,
//! and this test is the proof that it stops *after* the same rows: node for
//! node and edge for edge, the core is what the artifact carries.

use devmap_analyze::model::{AnalysisStatus, AnalysisSummary};
use devmap_extract::extract_file;
use devmap_query::{build_code_graph_value, build_graph_core_value, FreshnessInfo};
use devmap_resolve::Resolver;

/// A corpus with declarations on several lines, one route, one import cycle
/// and one duplicate identity, so every branch of the node loop runs.
fn corpus() -> Vec<devmap_extract::model::Extraction> {
    vec![
        extract_file(
            "core/hub.py",
            "def shared():\n    return 1\n\n\ndef also():\n    return 2\n",
        ),
        extract_file(
            "app/one.py",
            "from core.hub import shared\n\n\ndef one():\n    return shared()\n",
        ),
        extract_file(
            "app/routes.py",
            "from flask import Flask\napp = Flask(__name__)\n\n\n@app.route(\"/x\", methods=[\"GET\"])\ndef x():\n    return \"x\"\n",
        ),
        extract_file(
            "cyc/a.py",
            "from cyc.b import bee\n\n\ndef ay():\n    return bee()\n",
        ),
        extract_file(
            "cyc/b.py",
            "from cyc.a import ay\n\n\ndef bee():\n    return 1\n\n\ndef bee():\n    return 2\n",
        ),
    ]
}

#[test]
fn the_core_graph_carries_the_artifacts_nodes_and_edges_and_nothing_else() {
    let extractions = corpus();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = AnalysisSummary {
        total_files: extractions.len(),
        total_symbols: extractions.iter().map(|ext| ext.symbols.len()).sum(),
        total_edges: resolution.edges.len(),
        status: AnalysisStatus::Ok,
        ..Default::default()
    };

    let artifact = build_code_graph_value(
        &extractions,
        &analysis,
        &resolution.edges,
        &FreshnessInfo::new("head".into(), 1, 0),
        None,
    )
    .expect("the artifact builds");
    let core = build_graph_core_value(&extractions, &analysis, &resolution.edges, None);

    assert_eq!(
        core["nodes"], artifact["nodes"],
        "the core's nodes must be the artifact's nodes, row for row"
    );
    assert_eq!(
        core["edges"], artifact["edges"],
        "the core's edges must be the artifact's edges, row for row"
    );
    assert!(
        !artifact["nodes"].as_array().unwrap().is_empty()
            && !artifact["edges"].as_array().unwrap().is_empty(),
        "an empty fixture proves nothing"
    );
    assert_eq!(core["schema_version"], artifact["schema_version"]);

    let mut keys: Vec<&str> = core
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["edges", "nodes", "schema_version"],
        "the core stops at the two arrays; a reader wanting a panel takes the artifact"
    );

    // TypedGraphCore built from extractions must match the artifact row for row.
    let typed_in_mem = devmap_query::TypedGraphCore::from_extractions(
        &extractions,
        &analysis,
        &resolution.edges,
        None,
    );
    let typed_in_mem_val = typed_in_mem.to_graph_core_value();
    assert_eq!(
        typed_in_mem_val["nodes"], artifact["nodes"],
        "TypedGraphCore::from_extractions nodes must match artifact row for row"
    );
    assert_eq!(
        typed_in_mem_val["edges"], artifact["edges"],
        "TypedGraphCore::from_extractions edges must match artifact row for row"
    );

    // TypedGraphCore built from Store (payload_nodes + GenerationEdges + route-only JSON)
    // must ALSO match the store-backed `build_graph_core_value` row for row.
    let store = devmap_store::Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let store_extractions = store.latest_extractions().unwrap();
    let store_analysis = store.latest_analysis().unwrap().unwrap();
    let store_edges: Vec<_> = store
        .latest_edges(0.0)
        .unwrap()
        .into_iter()
        .map(devmap_query::resolved_edge_from_stored)
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();
    let expected_from_store =
        build_graph_core_value(&store_extractions, &store_analysis, &store_edges, None);
    let typed_from_store = devmap_query::graph_core_for_store(&store).unwrap();
    let typed_from_store_val = typed_from_store.to_graph_core_value();
    assert_eq!(
        typed_from_store_val["nodes"], expected_from_store["nodes"],
        "store-backed TypedGraphCore nodes must match build_graph_core_value row for row"
    );
    assert_eq!(
        typed_from_store_val["edges"], expected_from_store["edges"],
        "store-backed TypedGraphCore edges must match build_graph_core_value row for row"
    );
}

#[test]
fn typed_graph_core_caches_per_generation_evicts_on_commit_and_never_poisons_on_cancel() {
    let extractions = corpus();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let store = devmap_store::Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    // A pre-cancelled request must abort without poisoning the cache.
    let cancelled = devmap_query::Cancel::new();
    cancelled.cancel();
    let err = devmap_query::graph_core_for_store_cancellable(&store, &cancelled)
        .expect_err("cancelled request must fail");
    assert!(err.downcast_ref::<devmap_query::QueryCancelled>().is_some());

    // First live call populates the generation cache; second call reuses the exact Arc.
    let first = devmap_query::graph_core_for_store(&store).unwrap();
    let second = devmap_query::graph_core_for_store(&store).unwrap();
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "repeated calls for the same generation must hit the Store cache"
    );

    // Committing a new generation must evict the prior entry and serve the new graph.
    let mut updated = extractions.clone();
    updated.push(extract_file(
        "app/added.py",
        "def newly_added():\n    return 42\n",
    ));
    let mut resolver2 = Resolver::new();
    resolver2.index_extractions(&updated);
    let resolution2 = resolver2.resolve_all(&updated).unwrap();
    let analysis2 = devmap_analyze::analyze(&updated, &resolution2);
    store
        .save_generation(&updated, &resolution2, &analysis2)
        .unwrap();

    let third = devmap_query::graph_core_for_store(&store).unwrap();
    assert!(
        !std::sync::Arc::ptr_eq(&first, &third),
        "new generation must not serve the stale cached TypedGraphCore"
    );
    assert!(
        third.find_node_by_id("app/added.py::newly_added").is_some(),
        "new generation's symbols must be visible immediately"
    );
}

#[test]
fn api_impact_for_unmatched_route_skips_scan_sites_completely() {
    let root = std::env::temp_dir().join(format!(
        "devmap-api-impact-skip-scan-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("client.ts"), "fetch('/x');\n").unwrap();

    let extractions = corpus();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let typed = devmap_query::TypedGraphCore::from_extractions(
        &extractions,
        &analysis,
        &resolution.edges,
        root.to_str(),
    );
    let impact = devmap_query::api_routes::api_impact(
        &root,
        &typed,
        &devmap_query::api_routes::ScanBudget::default(),
        "/api/does-not-exist",
    );
    assert_eq!(impact["found"], serde_json::json!(false));
    assert_eq!(
        impact["scan"]["files_read"],
        serde_json::json!(0),
        "api_impact must skip scan_sites completely when no route matches: {impact:#}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
