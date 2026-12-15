//! End-to-end tests for containment tree, multi-level Louvain dendrogram,
//! SCC-condensed topological architectural layers, `code_graph`/`viz` node
//! enrichment, and `impact_layered` architectural layer groupings.

use std::collections::BTreeSet;
use std::path::Path;

use devmap_analyze::model::{AnalysisSummary, CommunityReport};
use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_query::code_graph::build_code_graph_value;
use devmap_query::manifest::generate_manifest_with_edges;
use devmap_query::model::FreshnessInfo;
use devmap_query::viz::{build_payload, VizOptions};
use devmap_query::{Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use serde_json::Value;

fn freshness() -> FreshnessInfo {
    FreshnessInfo::new("deadbeef".to_string(), 1, 0)
}

#[test]
fn repo_map_emits_devcouncil_crate_roots_and_orchestrator_areas_deterministically() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/")
        .parent()
        .expect("repo root");

    let devmap_crates = [
        "rust/devmap-analyze",
        "rust/devmap-cli",
        "rust/devmap-extract",
        "rust/devmap-query",
        "rust/devmap-resolve",
        "rust/devmap-serve",
        "rust/devmap-store",
    ];
    let orchestrator_areas = [
        "backend/go_orchestrator/devcouncil/gating",
        "backend/go_orchestrator/devcouncil/gatescfg",
        "backend/go_orchestrator/devcouncil/prgate",
        "backend/go_orchestrator/devcouncil/prgateapp",
        "backend/go_orchestrator/devcouncil/stopgate",
        "backend/go_orchestrator/devcouncil/workflow",
    ];

    let mut extractions: Vec<Extraction> = Vec::new();
    for crate_dir in devmap_crates {
        let path = format!("{crate_dir}/src/lib.rs");
        extractions.push(extract_file(&path, "pub fn entry() -> i32 { 1 }\n"));
    }
    for area in orchestrator_areas {
        let path = format!("{area}/handler.go");
        extractions.push(extract_file(
            &path,
            "package handler\n\nfunc Run() int { return 1 }\n",
        ));
    }

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let (_, json_a) = generate_manifest_with_edges(
        &extractions,
        &analysis,
        freshness(),
        &resolution.edges,
        Some(repo_root),
    );
    let (_, json_b) = generate_manifest_with_edges(
        &extractions,
        &analysis,
        freshness(),
        &resolution.edges,
        Some(repo_root),
    );
    assert_eq!(
        json_a, json_b,
        "repeated repo_map.json renders must be byte-identical"
    );

    let map: Value = serde_json::from_str(&json_a).expect("valid repo_map JSON");
    let tree = map["containment_tree"]
        .as_array()
        .expect("containment_tree array");
    let by_area: std::collections::BTreeMap<&str, &Value> = tree
        .iter()
        .filter_map(|node| node["area"].as_str().map(|a| (a, node)))
        .collect();

    assert_eq!(by_area["."]["kind"], "root");
    assert_eq!(by_area["rust"]["kind"], "workspace");
    assert_eq!(by_area["rust"]["manifest"], "rust/Cargo.toml");
    assert_eq!(by_area["backend/go_orchestrator"]["kind"], "package");
    assert_eq!(
        by_area["backend/go_orchestrator"]["manifest"],
        "backend/go_orchestrator/go.mod"
    );

    for crate_dir in devmap_crates {
        let node = by_area
            .get(crate_dir)
            .unwrap_or_else(|| panic!("missing DevMap crate root {crate_dir} in containment_tree"));
        assert_eq!(node["kind"], "package");
        assert_eq!(node["parent_area"], "rust");
        assert_eq!(node["manifest"], format!("{crate_dir}/Cargo.toml"));
        assert!(node["layer"].is_string());
        assert!(node["layer_rank"].is_u64());
    }

    for area in orchestrator_areas {
        let node = by_area
            .get(area)
            .unwrap_or_else(|| panic!("missing orchestrator area {area} in containment_tree"));
        assert_eq!(node["parent_area"], "backend/go_orchestrator/devcouncil");
        assert!(node["layer"].is_string());
    }

    // Existing flat keys remain intact on subsystems[] alongside additive hierarchy fields.
    let subsystems = map["subsystems"].as_array().expect("subsystems array");
    assert!(!subsystems.is_empty());
    for sub in subsystems {
        for required_flat in [
            "area",
            "summary",
            "entry_points",
            "critical_files",
            "neighbors",
            "handoff_paths",
            "role_files",
            "role_file_counts",
        ] {
            assert!(
                sub.get(required_flat).is_some(),
                "subsystem lost flat key {required_flat}"
            );
        }
        for additive in [
            "parent_area",
            "child_areas",
            "containment_path",
            "kind",
            "layer",
            "layer_rank",
            "in_cycle",
            "scc_id",
        ] {
            assert!(
                sub.get(additive).is_some(),
                "subsystem missing additive key {additive}"
            );
        }
    }
}

#[test]
fn code_graph_and_viz_carry_hierarchy_and_layers_on_file_symbol_and_route_nodes() {
    let extractions = vec![
        extract_file("foundation/db.py", "def query():\n    return 1\n"),
        extract_file(
            "core/service.py",
            "from foundation.db import query\n\n\ndef fetch():\n    return query()\n",
        ),
        extract_file(
            "api/routes.py",
            "from core.service import fetch\n\n\n@app.get('/items')\ndef list_items():\n    return fetch()\n",
        ),
    ];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();

    // Synthesize a 2-level Louvain dendrogram so we verify multi-level louvain_path.
    let mut analysis = devmap_analyze::analyze(&extractions, &resolution);
    analysis.communities = vec![
        CommunityReport {
            community_id: 1,
            name: "community-1".to_string(),
            members: vec!["foundation/db.py".to_string()],
            cohesion_score: 0.5,
            level: 0,
            parent_id: Some(3),
            child_ids: Vec::new(),
            ..Default::default()
        },
        CommunityReport {
            community_id: 2,
            name: "community-2".to_string(),
            members: vec!["core/service.py".to_string(), "api/routes.py".to_string()],
            cohesion_score: 0.5,
            level: 0,
            parent_id: Some(3),
            child_ids: Vec::new(),
            ..Default::default()
        },
        CommunityReport {
            community_id: 3,
            name: "community-3".to_string(),
            members: vec![
                "api/routes.py".to_string(),
                "core/service.py".to_string(),
                "foundation/db.py".to_string(),
            ],
            cohesion_score: 1.0,
            level: 1,
            parent_id: None,
            child_ids: vec![1, 2],
            ..Default::default()
        },
    ];

    let graph_a = build_code_graph_value(
        &extractions,
        &analysis,
        &resolution.edges,
        &freshness(),
        None,
    )
    .expect("code graph builds");
    let graph_b = build_code_graph_value(
        &extractions,
        &analysis,
        &resolution.edges,
        &freshness(),
        None,
    )
    .expect("code graph builds");
    assert_eq!(
        serde_json::to_string(&graph_a).unwrap(),
        serde_json::to_string(&graph_b).unwrap(),
        "code_graph.json must be byte-identical across runs"
    );

    let nodes = graph_a["nodes"].as_array().expect("nodes array");
    let mut seen_kinds: BTreeSet<&str> = BTreeSet::new();
    for node in nodes {
        let kind = node["kind"].as_str().unwrap_or("");
        seen_kinds.insert(kind);
        // Flat keys remain intact.
        assert!(node["area"].is_string());
        assert!(node["community"].is_string());
        // Additive hierarchy & layer keys live in extras.
        let extras = &node["extras"];
        assert!(
            extras["containment_path"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "node {kind} missing extras.containment_path"
        );
        assert_eq!(
            extras["louvain_path"].as_array().map(Vec::len),
            Some(2),
            "node {kind} should carry 2-level louvain_path"
        );
        assert!(extras["layer"].is_string());
        assert!(extras["layer_rank"].is_u64());
        assert!(extras["in_cycle"].is_boolean());
    }
    assert!(seen_kinds.contains("file"));
    assert!(seen_kinds.contains("function"));
    assert!(seen_kinds.contains("route"));

    // Visualization projection carries flat keys + additive hierarchy/layer fields.
    let viz_file = build_payload(&graph_a, &VizOptions::default());
    let viz_sym = build_payload(
        &graph_a,
        &VizOptions {
            symbols: true,
            ..VizOptions::default()
        },
    );
    for payload in [&viz_file, &viz_sym] {
        assert!(payload["layers"].is_object());
        for node in payload["nodes"].as_array().expect("viz nodes") {
            assert!(node["area"].is_string());
            assert!(node["community"].is_string());
            assert!(node["containment_path"]
                .as_array()
                .is_some_and(|a| !a.is_empty()));
            assert_eq!(node["louvain_path"].as_array().map(Vec::len), Some(2));
            assert!(node["layer"].is_string());
            assert!(node["layer_rank"].is_u64());
            assert!(node["in_cycle"].is_boolean());
        }
    }
}

#[test]
fn impact_layered_returns_bfs_bands_and_architectural_layers_with_cycles() {
    let extractions = vec![
        extract_file("foundation/base.py", "def base():\n    return 1\n"),
        extract_file(
            "cyc_a/a.py",
            "from foundation.base import base\nfrom cyc_b.b import b_fn\n\n\ndef a_fn():\n    return base() + b_fn()\n",
        ),
        extract_file(
            "cyc_b/b.py",
            "from cyc_a.a import a_fn\n\n\ndef b_fn():\n    return a_fn()\n",
        ),
        extract_file(
            "interface/cli.py",
            "from cyc_a.a import a_fn\n\n\ndef main():\n    return a_fn()\n",
        ),
    ];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("save generation");

    let engine = StoreQueryEngine::new(&store);
    let req = Request {
        query: "base".to_string(),
        token_budget: 4_000,
        min_confidence: 0.0,
        max_depth: 4,
    };

    let answer_a = engine.impact_layered(req.clone()).expect("impact_layered");
    let answer_b = engine.impact_layered(req).expect("impact_layered repeat");

    assert_eq!(
        serde_json::to_string(&answer_a).unwrap(),
        serde_json::to_string(&answer_b).unwrap(),
        "impact_layered must be byte-identical across repeated runs"
    );

    // Existing BFS hop bands remain populated.
    assert!(
        !answer_a.blast_radius.layers.items.is_empty(),
        "BFS hop layers must remain intact"
    );

    // Architectural layer groupings are populated and flag cyclic SCCs.
    let arch = &answer_a.blast_radius.architectural_layers;
    assert!(
        arch.len() >= 2,
        "expected multiple architectural layers in blast radius, got {arch:?}"
    );
    assert!(
        arch.iter().any(|g| g.in_cycle),
        "cyclic modules cyc_a <-> cyc_b must be flagged with in_cycle: true: {arch:?}"
    );
    // Ordered monotonically by layer_rank.
    for pair in arch.windows(2) {
        assert!(pair[0].layer_rank <= pair[1].layer_rank);
    }
}

#[test]
fn legacy_analysis_summary_renders_through_manifest_and_code_graph() {
    let legacy_json = r#"{
        "total_files": 1,
        "total_symbols": 1,
        "total_edges": 0,
        "dead_symbols": [],
        "communities": [
            {
                "community_id": 1,
                "name": "community-1",
                "members": ["pkg/mod.py"],
                "cohesion_score": 0.0
            }
        ],
        "status": "Ok"
    }"#;
    let summary: AnalysisSummary =
        serde_json::from_str(legacy_json).expect("legacy AnalysisSummary deserializes");
    let extractions = vec![extract_file("pkg/mod.py", "def run():\n    return 1\n")];

    let (_, manifest_json) =
        generate_manifest_with_edges(&extractions, &summary, freshness(), &[], None);
    let manifest: Value = serde_json::from_str(&manifest_json).expect("manifest JSON");
    assert_eq!(manifest["subsystems"][0]["area"], "pkg");
    assert_eq!(
        manifest["subsystems"][0]["architectural_layer"],
        "foundation"
    );
    assert_eq!(manifest["files"][0]["layer"], "foundation");

    let graph = build_code_graph_value(&extractions, &summary, &[], &freshness(), None)
        .expect("code graph builds");
    let node = &graph["nodes"][0];
    assert_eq!(node["community"], "community-1");
    assert_eq!(
        node["extras"]["louvain_path"],
        serde_json::json!(["community-1"])
    );
}
