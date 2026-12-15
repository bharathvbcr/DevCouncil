//! Integration tests for deterministic package containment hierarchy and
//! dependency-DAG architectural layers in `devmap-query`.

#![cfg(feature = "parse")]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use devmap_analyze::model::{AnalysisStatus, AnalysisSummary, CommunityReport};
use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_query::code_graph::{build_code_graph_value, decode_compact, encode_compact};
use devmap_query::manifest::generate_manifest_with_edges;
use devmap_query::model::FreshnessInfo;
use devmap_query::viz::{build_payload, VizOptions};
use devmap_query::{Request, StoreQueryEngine};
use devmap_resolve::model::{Resolution, ResolvedEdge};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use serde_json::Value;

fn freshness() -> FreshnessInfo {
    FreshnessInfo::new("head-sha".to_string(), 1, 0)
}

fn analysis_with_communities(
    extractions: &[Extraction],
    edges_len: usize,
    communities: Vec<CommunityReport>,
) -> AnalysisSummary {
    AnalysisSummary {
        discovery_refused_files: None,
        total_files: extractions.len(),
        total_symbols: extractions.iter().map(|e| e.symbols.len()).sum(),
        total_edges: edges_len,
        dead_symbols: Vec::new(),
        communities,
        status: AnalysisStatus::Ok,
        unresolved_calls: 0,
        clone_coverage: Default::default(),
        ..Default::default()
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "devmap_hierarchy_test_{}_{}_{}",
            std::process::id(),
            label,
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create tempdir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn call_edge(src_file: &str, src_sym: &str, dst_file: &str, dst_sym: &str) -> ResolvedEdge {
    ResolvedEdge::resolved(
        src_file.to_string(),
        dst_file.to_string(),
        format!("{src_file}::{src_sym}"),
        format!("{dst_file}::{dst_sym}"),
        EdgeKind::Calls,
        Arc::new(Resolution::ReceiverType {
            target_file: dst_file.to_string(),
            target_symbol: format!("{dst_file}::{dst_sym}"),
            receiver_type: "T".to_string(),
        }),
        None,
    )
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&path, content).expect("write fixture file");
}

fn subsystem_by_area<'a>(map: &'a Value, area: &str) -> &'a Value {
    map["subsystems"]
        .as_array()
        .expect("subsystems is an array")
        .iter()
        .find(|entry| entry["area"].as_str() == Some(area))
        .unwrap_or_else(|| panic!("missing subsystem for area {area:?}"))
}

#[test]
fn manifest_anchored_containment_tree_and_topological_layers() {
    let dir = TempDir::new("manifest_tree");
    let root = dir.path();

    // Workspace + 7 DevMap crate roots.
    write_file(root, "rust/Cargo.toml", "[workspace]\n");
    let devmap_crates = [
        "rust/devmap-extract",
        "rust/devmap-resolve",
        "rust/devmap-analyze",
        "rust/devmap-store",
        "rust/devmap-query",
        "rust/devmap-serve",
        "rust/devmap-cli",
    ];
    let mut extractions = Vec::new();
    for crate_root in devmap_crates {
        write_file(root, &format!("{crate_root}/Cargo.toml"), "[package]\n");
        let src = format!("{crate_root}/src/lib.rs");
        let code = "pub fn run() {}\n";
        write_file(root, &src, code);
        extractions.push(extract_file(&src, code));
    }

    // Go orchestrator module + 6 gated AI orchestrator areas.
    write_file(
        root,
        "backend/go_orchestrator/go.mod",
        "module example.com/orch\n",
    );
    let orchestrator_areas = [
        "backend/go_orchestrator/gate",
        "backend/go_orchestrator/policy",
        "backend/go_orchestrator/repomap",
        "backend/go_orchestrator/devcouncil/gating",
        "backend/go_orchestrator/devcouncil/prgate",
        "backend/go_orchestrator/devcouncil/stopgate",
    ];
    for area in orchestrator_areas {
        let src = format!("{area}/main.go");
        let code = "package main\nfunc Run() {}\n";
        write_file(root, &src, code);
        extractions.push(extract_file(&src, code));
    }

    // JS and Python packages.
    write_file(root, "web/package.json", "{\"name\":\"web\"}\n");
    write_file(root, "web/src/index.ts", "export function boot() {}\n");
    extractions.push(extract_file(
        "web/src/index.ts",
        "export function boot() {}\n",
    ));

    write_file(root, "py_sdk/pyproject.toml", "[project]\nname='sdk'\n");
    write_file(root, "py_sdk/client.py", "def connect():\n    return 1\n");
    extractions.push(extract_file(
        "py_sdk/client.py",
        "def connect():\n    return 1\n",
    ));

    // Dependency chain across DevMap crates:
    // cli -> query -> store -> analyze -> resolve -> extract
    let edges = vec![
        call_edge(
            "rust/devmap-resolve/src/lib.rs",
            "run",
            "rust/devmap-extract/src/lib.rs",
            "run",
        ),
        call_edge(
            "rust/devmap-analyze/src/lib.rs",
            "run",
            "rust/devmap-resolve/src/lib.rs",
            "run",
        ),
        call_edge(
            "rust/devmap-store/src/lib.rs",
            "run",
            "rust/devmap-analyze/src/lib.rs",
            "run",
        ),
        call_edge(
            "rust/devmap-query/src/lib.rs",
            "run",
            "rust/devmap-store/src/lib.rs",
            "run",
        ),
        call_edge(
            "rust/devmap-cli/src/lib.rs",
            "run",
            "rust/devmap-query/src/lib.rs",
            "run",
        ),
        call_edge(
            "rust/devmap-serve/src/lib.rs",
            "run",
            "rust/devmap-query/src/lib.rs",
            "run",
        ),
    ];

    let analysis = analysis_with_communities(&extractions, edges.len(), Vec::new());
    let (_, json) =
        generate_manifest_with_edges(&extractions, &analysis, freshness(), &edges, Some(root));
    let map: Value = serde_json::from_str(&json).expect("valid repo_map JSON");

    // Provenance confirms manifest anchoring.
    let meta = &map["meta"]["devmap_rust"];
    assert_eq!(meta["subsystem_hierarchy_computed"], true);
    assert_eq!(meta["subsystem_layers_computed"], true);
    assert_eq!(meta["subsystem_hierarchy_manifest_anchored"], true);
    assert_eq!(meta["subsystem_hierarchy_fallback_reason"], "");

    // All 7 DevMap crate roots appear under `rust`.
    let rust_node = subsystem_by_area(&map, "rust");
    let rust_children: BTreeSet<&str> = rust_node["children"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for crate_root in devmap_crates {
        assert!(
            rust_children.contains(crate_root),
            "rust children should include {crate_root}; got {rust_children:?}"
        );
        let node = subsystem_by_area(&map, crate_root);
        assert_eq!(node["parent_area"], "rust");
        assert_eq!(
            node["hierarchy_path"],
            serde_json::json!(["rust", crate_root])
        );
    }

    // All 6 gated AI orchestrator areas appear in the containment tree under `backend/go_orchestrator`.
    for area in orchestrator_areas {
        let node = subsystem_by_area(&map, area);
        let path: Vec<&str> = node["hierarchy_path"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            path.first().copied(),
            Some("backend/go_orchestrator"),
            "{area} must be anchored under backend/go_orchestrator; got {path:?}"
        );
        assert_eq!(path.last().copied(), Some(area));
    }

    // JS and Python manifest roots appear.
    assert!(subsystem_by_area(&map, "web")["parent_area"].is_null());
    assert!(subsystem_by_area(&map, "py_sdk")["parent_area"].is_null());

    // Topological layer ranks increase strictly along the crate DAG.
    let extract_rank = subsystem_by_area(&map, "rust/devmap-extract")["layer_rank"]
        .as_u64()
        .unwrap();
    let resolve_rank = subsystem_by_area(&map, "rust/devmap-resolve")["layer_rank"]
        .as_u64()
        .unwrap();
    let analyze_rank = subsystem_by_area(&map, "rust/devmap-analyze")["layer_rank"]
        .as_u64()
        .unwrap();
    let store_rank = subsystem_by_area(&map, "rust/devmap-store")["layer_rank"]
        .as_u64()
        .unwrap();
    let query_rank = subsystem_by_area(&map, "rust/devmap-query")["layer_rank"]
        .as_u64()
        .unwrap();
    let cli_rank = subsystem_by_area(&map, "rust/devmap-cli")["layer_rank"]
        .as_u64()
        .unwrap();
    assert_eq!(extract_rank, 0);
    assert!(extract_rank < resolve_rank);
    assert!(resolve_rank < analyze_rank);
    assert!(analyze_rank < store_rank);
    assert!(store_rank < query_rank);
    assert!(query_rank < cli_rank);
    assert_eq!(
        subsystem_by_area(&map, "rust/devmap-extract")["layer"],
        "foundation"
    );
    assert_eq!(
        subsystem_by_area(&map, "rust/devmap-cli")["layer"],
        "application"
    );

    // Every subsystem preserves all 8 flat keys plus the 5 additive hierarchy/layer keys.
    for entry in map["subsystems"].as_array().unwrap() {
        for key in [
            "area",
            "summary",
            "entry_points",
            "critical_files",
            "neighbors",
            "handoff_paths",
            "role_files",
            "role_file_counts",
            "parent_area",
            "children",
            "hierarchy_path",
            "layer",
            "layer_rank",
        ] {
            assert!(
                entry.get(key).is_some(),
                "subsystem {} missing key {key}",
                entry["area"]
            );
        }
    }
}

#[test]
fn byte_identical_determinism_and_cycle_condensation_stability() {
    let dir = TempDir::new("cycle_determinism");
    let root = dir.path();

    let pkgs = ["pkg_base", "pkg_b", "pkg_c", "pkg_d", "pkg_app"];
    let mut extractions = Vec::new();
    for pkg in pkgs {
        write_file(root, &format!("{pkg}/pyproject.toml"), "[project]\n");
        let rel = format!("{pkg}/mod.py");
        let code = "def work():\n    return 1\n";
        write_file(root, &rel, code);
        extractions.push(extract_file(&rel, code));
    }

    // Cycle: pkg_b -> pkg_c -> pkg_d -> pkg_b, with pkg_b -> pkg_base and pkg_app -> pkg_d.
    let edges = vec![
        call_edge("pkg_b/mod.py", "work", "pkg_c/mod.py", "work"),
        call_edge("pkg_c/mod.py", "work", "pkg_d/mod.py", "work"),
        call_edge("pkg_d/mod.py", "work", "pkg_b/mod.py", "work"),
        call_edge("pkg_b/mod.py", "work", "pkg_base/mod.py", "work"),
        call_edge("pkg_app/mod.py", "work", "pkg_d/mod.py", "work"),
    ];

    let analysis = analysis_with_communities(&extractions, edges.len(), Vec::new());
    let (_, map_a) =
        generate_manifest_with_edges(&extractions, &analysis, freshness(), &edges, Some(root));

    // Permute extractions and edges in reverse order and regenerate.
    let mut rev_extractions = extractions.clone();
    rev_extractions.reverse();
    let mut rev_edges = edges.clone();
    rev_edges.reverse();
    let (_, map_b) = generate_manifest_with_edges(
        &rev_extractions,
        &analysis,
        freshness(),
        &rev_edges,
        Some(root),
    );

    assert_eq!(
        map_a, map_b,
        "repeated builds with permuted inputs must be byte-identical"
    );

    let parsed: Value = serde_json::from_str(&map_a).unwrap();
    assert_eq!(subsystem_by_area(&parsed, "pkg_base")["layer_rank"], 0);
    assert_eq!(
        subsystem_by_area(&parsed, "pkg_base")["layer"],
        "foundation"
    );
    for cyclic in ["pkg_b", "pkg_c", "pkg_d"] {
        assert_eq!(
            subsystem_by_area(&parsed, cyclic)["layer_rank"],
            1,
            "all members of the condensed SCC must share rank 1"
        );
        assert_eq!(subsystem_by_area(&parsed, cyclic)["layer"], "domain");
    }
    assert_eq!(subsystem_by_area(&parsed, "pkg_app")["layer_rank"], 2);
    assert_eq!(
        subsystem_by_area(&parsed, "pkg_app")["layer"],
        "application"
    );
}

#[test]
fn graceful_fallback_when_repo_root_is_none() {
    let extractions = vec![
        extract_file("pkg/core.py", "def base():\n    return 1\n"),
        extract_file("pkg/sub/feature.py", "def feat():\n    return 2\n"),
        extract_file("other/util.py", "def util():\n    return 3\n"),
    ];
    let communities = vec![
        CommunityReport {
            community_id: 0,
            name: "community-0".to_string(),
            members: vec!["pkg/core.py".to_string()],
            cohesion_score: 1.0,
            ..Default::default()
        },
        CommunityReport {
            community_id: 1,
            name: "community-1".to_string(),
            members: vec!["pkg/sub/feature.py".to_string()],
            cohesion_score: 1.0,
            ..Default::default()
        },
        CommunityReport {
            community_id: 2,
            name: "community-2".to_string(),
            members: vec!["other/util.py".to_string()],
            cohesion_score: 1.0,
            ..Default::default()
        },
    ];
    let analysis = analysis_with_communities(&extractions, 0, communities);
    let (_, json) = generate_manifest_with_edges(&extractions, &analysis, freshness(), &[], None);
    let map: Value = serde_json::from_str(&json).unwrap();

    let meta = &map["meta"]["devmap_rust"];
    assert_eq!(meta["subsystem_hierarchy_computed"], true);
    assert_eq!(meta["subsystem_hierarchy_manifest_anchored"], false);
    let reason = meta["subsystem_hierarchy_fallback_reason"]
        .as_str()
        .unwrap_or("");
    assert!(
        reason.contains("directory-prefix"),
        "fallback reason must disclose directory-prefix fallback; got {reason:?}"
    );

    let pkg = subsystem_by_area(&map, "pkg");
    let sub = subsystem_by_area(&map, "pkg/sub");
    assert_eq!(sub["parent_area"], "pkg");
    assert_eq!(sub["hierarchy_path"], serde_json::json!(["pkg", "pkg/sub"]));
    assert_eq!(pkg["children"], serde_json::json!(["pkg/sub"]));
}

#[test]
fn code_graph_and_viz_carry_hierarchy_path_and_layer_on_file_symbol_and_route_nodes() {
    let dir = TempDir::new("code_graph_viz");
    let root = dir.path();

    write_file(root, "core/pyproject.toml", "[project]\n");
    write_file(root, "api/pyproject.toml", "[project]\n");
    let core_src = "def lookup():\n    return 42\n";
    let api_src = "from flask import Flask\nfrom core.model import lookup\n\napp = Flask(__name__)\n\n@app.get(\"/items\")\ndef get_items():\n    return lookup()\n";
    write_file(root, "core/model.py", core_src);
    write_file(root, "api/routes.py", api_src);

    let extractions = vec![
        extract_file("core/model.py", core_src),
        extract_file("api/routes.py", api_src),
    ];
    let edges = vec![call_edge(
        "api/routes.py",
        "get_items",
        "core/model.py",
        "lookup",
    )];
    let analysis = analysis_with_communities(&extractions, edges.len(), Vec::new());

    let graph = build_code_graph_value(
        &extractions,
        &analysis,
        &edges,
        &freshness(),
        Some(root.to_str().unwrap()),
    )
    .expect("code_graph builds");

    // Verify compact encoding round-trip preserves extras.hierarchy_path and extras.layer.
    let compact = encode_compact(&graph).expect("encode_compact");
    let decoded = decode_compact(&compact).expect("decode_compact");
    assert_eq!(decoded, graph);

    let nodes = graph["nodes"].as_array().expect("nodes array");
    let mut saw_file = false;
    let mut saw_symbol = false;
    let mut saw_route = false;
    for node in nodes {
        let kind = node["kind"].as_str().unwrap_or("");
        let path = node["path"].as_str().unwrap_or("");
        let extras = &node["extras"];
        let hp = extras["hierarchy_path"]
            .as_array()
            .expect("extras.hierarchy_path is array");
        let layer = extras["layer"].as_str().expect("extras.layer is string");
        assert!(
            !hp.is_empty(),
            "hierarchy_path must be non-empty for {node}"
        );
        if path.starts_with("core/") {
            assert_eq!(layer, "foundation");
        } else if path.starts_with("api/") {
            assert_eq!(layer, "application");
        }
        match kind {
            "file" => saw_file = true,
            "route" => saw_route = true,
            _ => saw_symbol = true,
        }
    }
    assert!(
        saw_file && saw_symbol && saw_route,
        "expected file, symbol, and route nodes"
    );

    // Propagated into viz.rs for both file and symbol projections.
    for symbols in [false, true] {
        let viz = build_payload(
            &graph,
            &VizOptions {
                symbols,
                ..Default::default()
            },
        );
        let viz_nodes = viz["nodes"].as_array().expect("viz nodes array");
        assert!(!viz_nodes.is_empty());
        for node in viz_nodes {
            let hp = node["hierarchy_path"]
                .as_array()
                .expect("viz node carries hierarchy_path");
            let layer = node["layer"].as_str().expect("viz node carries layer");
            assert!(!hp.is_empty());
            assert!(!layer.is_empty());
        }
    }
}

#[test]
fn impact_layered_returns_architectural_layers_alongside_bfs_hop_bands() {
    let dir = TempDir::new("impact_layered");
    let root = dir.path();

    write_file(root, "core/pyproject.toml", "[project]\n");
    write_file(root, "domain/pyproject.toml", "[project]\n");
    write_file(root, "app/pyproject.toml", "[project]\n");

    let core_src = "def util_fn():\n    return 1\n";
    let domain_src = "from core.util import util_fn\n\ndef service_fn():\n    return util_fn()\n";
    let app_src =
        "from domain.service import service_fn\n\ndef handle():\n    return service_fn()\n";
    write_file(root, "core/util.py", core_src);
    write_file(root, "domain/service.py", domain_src);
    write_file(root, "app/handler.py", app_src);

    let extractions = vec![
        extract_file("core/util.py", core_src),
        extract_file("domain/service.py", domain_src),
        extract_file("app/handler.py", app_src),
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
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .expect("save generation");

    let engine = StoreQueryEngine::new(&store);
    let budget = 10_000u32;
    let answer = engine
        .impact_layered(Request {
            query: "util_fn".to_string(),
            token_budget: budget,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .expect("impact_layered succeeds");

    // Existing BFS hop bands stay intact.
    assert!(answer.blast_radius.layers.items.len() >= 2);
    assert!(
        answer.edges.tokens_used + answer.blast_radius.layers.tokens_used <= budget,
        "budget must stay bounded"
    );

    // Architectural layers group reached symbols by package DAG layer.
    let arch = &answer.blast_radius.architectural_layers;
    assert_eq!(
        arch.len(),
        2,
        "expected domain and application architectural layers; got {arch:?}"
    );
    assert_eq!(arch[0].layer, "domain");
    assert_eq!(arch[0].layer_rank, 1);
    assert_eq!(arch[0].packages, vec!["domain".to_string()]);
    assert!(arch[0]
        .nodes
        .iter()
        .any(|node| node.ends_with("::service_fn")));

    assert_eq!(arch[1].layer, "application");
    assert_eq!(arch[1].layer_rank, 2);
    assert_eq!(arch[1].packages, vec!["app".to_string()]);
    assert!(arch[1].nodes.iter().any(|node| node.ends_with("::handle")));

    // Repeated calls are identical.
    let again = engine
        .impact_layered(Request {
            query: "util_fn".to_string(),
            token_budget: budget,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .expect("second impact_layered succeeds");
    assert_eq!(
        answer.blast_radius.architectural_layers,
        again.blast_radius.architectural_layers
    );
}
