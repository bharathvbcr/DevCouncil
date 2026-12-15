use std::collections::{BTreeMap, BTreeSet};

use devmap_analyze::analyze;
use devmap_analyze::arch_model::ArchitectureModel;
use devmap_extract::extract_file;
use devmap_query::code_graph::build_code_graph_value;
use devmap_query::manifest::generate_manifest_with_edges;
use devmap_query::viz::{
    build_payload, build_payload_from_store, render_html_from_payload, VizOptions,
};
use devmap_query::{FreshnessInfo, Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::Store;

fn build_nested_fixture() -> (
    Vec<devmap_extract::model::Extraction>,
    devmap_resolve::model::ResolutionResult,
    devmap_analyze::model::AnalysisSummary,
) {
    let extractions = vec![
        extract_file(
            "rust/devmap-cli/src/main.ts",
            "import { runQuery } from '../../devmap-query/src/engine';\nexport function main() {\n  return runQuery();\n}\n",
        ),
        extract_file(
            "rust/devmap-query/src/engine.ts",
            "import { saveRow } from '../../devmap-store/src/db/write';\nexport function runQuery() {\n  return saveRow();\n}\n",
        ),
        extract_file(
            "rust/devmap-store/src/db/write.ts",
            "export function saveRow(): number {\n  return 42;\n}\n",
        ),
        extract_file(
            "rust/devmap-store/tests/write.test.ts",
            "import { saveRow } from '../src/db/write';\nexport function testSave() {\n  return saveRow();\n}\n",
        ),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve fixture");
    let analysis = analyze(&extractions, &resolution);
    (extractions, resolution, analysis)
}

#[test]
fn canonical_architecture_has_zero_dangling_parents_and_100_percent_cross_artifact_parity() {
    let (extractions, resolution, analysis) = build_nested_fixture();

    let dir = std::env::temp_dir().join(format!(
        "devmap-canonical-arch-parity-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("index.sqlite");
    let store = Store::open(&db_path).expect("open store");
    let gen_id = store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");

    // 1. SQLite canonical architecture tables: zero dangling parent_ids.
    let stored_arch = store
        .latest_architecture()
        .expect("load architecture")
        .expect("some architecture");
    assert_eq!(stored_arch.generation_id, gen_id);

    let sub_ids: BTreeSet<&str> = stored_arch
        .subsystems
        .iter()
        .map(|s| s.subsystem_id.as_str())
        .collect();
    for expected_parent in [
        "rust",
        "rust/devmap-cli",
        "rust/devmap-cli/src",
        "rust/devmap-query",
        "rust/devmap-query/src",
        "rust/devmap-store",
        "rust/devmap-store/src",
        "rust/devmap-store/src/db",
        "rust/devmap-store/tests",
    ] {
        assert!(
            sub_ids.contains(expected_parent),
            "expected materialized subsystem {expected_parent:?} in SQLite; have {sub_ids:?}"
        );
    }
    let dangling: Vec<_> = stored_arch
        .subsystems
        .iter()
        .filter_map(|s| {
            s.parent_id
                .as_deref()
                .filter(|p| !sub_ids.contains(*p))
                .map(|p| (s.subsystem_id.as_str(), p))
        })
        .collect();
    assert!(
        dangling.is_empty(),
        "found dangling parent_id rows in generation_subsystems: {dangling:?}"
    );

    let sub_by_id: BTreeMap<&str, _> = stored_arch
        .subsystems
        .iter()
        .map(|s| (s.subsystem_id.as_str(), s))
        .collect();
    let file_by_path: BTreeMap<&str, _> = stored_arch
        .files
        .iter()
        .map(|f| (f.file_path.as_str(), f))
        .collect();

    // 2. repo_map.json parity with SQLite.
    let freshness = FreshnessInfo {
        head_sha: "deadbeef".to_string(),
        generation_id: gen_id,
        pending_count: 0,
        stamped: Default::default(),
    };
    let (_, repo_map_str_a) = generate_manifest_with_edges(
        &extractions,
        &analysis,
        freshness.clone(),
        &resolution.edges,
        None,
    );
    let (_, repo_map_str_b) = generate_manifest_with_edges(
        &extractions,
        &analysis,
        freshness.clone(),
        &resolution.edges,
        None,
    );
    assert_eq!(
        repo_map_str_a, repo_map_str_b,
        "repo_map.json must be byte-identical across repeated builds"
    );
    let repo_map: serde_json::Value = serde_json::from_str(&repo_map_str_a).expect("valid JSON");

    for file_entry in repo_map["files"].as_array().expect("files array") {
        let path = file_entry["path"].as_str().unwrap();
        let stored_file = file_by_path
            .get(path)
            .unwrap_or_else(|| panic!("missing file {path} in SQLite"));
        assert_eq!(
            file_entry["subsystem_id"].as_str().unwrap(),
            stored_file.subsystem_id
        );
        assert_eq!(
            file_entry["semantic_layer"].as_str().unwrap(),
            stored_file.layer_name
        );
        assert_eq!(
            file_entry["topology_role"].as_str().unwrap(),
            stored_file.topology_role
        );
    }

    for sub_entry in repo_map["subsystems"].as_array().expect("subsystems array") {
        let sub_id = sub_entry["subsystem_id"].as_str().unwrap();
        let stored_sub = sub_by_id
            .get(sub_id)
            .unwrap_or_else(|| panic!("repo_map subsystem {sub_id} missing from SQLite"));
        assert_eq!(
            sub_entry["semantic_layer"].as_str().unwrap(),
            stored_sub.layer_name
        );
        assert_eq!(
            sub_entry["layer"].as_str().unwrap(),
            stored_sub.layer_name,
            "legacy layer field must match semantic_layer"
        );
        assert_eq!(
            sub_entry["topology_role"].as_str().unwrap(),
            stored_sub.topology_role
        );
        assert_eq!(
            sub_entry["parent_id"].as_str(),
            stored_sub.parent_id.as_deref()
        );
        assert_eq!(
            sub_entry["depth"].as_u64().unwrap(),
            u64::from(stored_sub.depth)
        );
    }

    // 3. code_graph.json parity with SQLite & determinism.
    let cg_a = build_code_graph_value(&extractions, &analysis, &resolution.edges, &freshness, None)
        .expect("code_graph a");
    let cg_b = build_code_graph_value(&extractions, &analysis, &resolution.edges, &freshness, None)
        .expect("code_graph b");
    assert_eq!(
        serde_json::to_string(&cg_a).unwrap(),
        serde_json::to_string(&cg_b).unwrap(),
        "code_graph.json must be byte-identical across repeated builds"
    );

    for node in cg_a["nodes"].as_array().expect("nodes") {
        let path = node["path"].as_str().unwrap();
        let stored_file = file_by_path
            .get(path)
            .unwrap_or_else(|| panic!("node path {path} missing from SQLite"));
        assert_eq!(
            node["subsystem_id"].as_str().unwrap(),
            stored_file.subsystem_id
        );
        assert_eq!(
            node["semantic_layer"].as_str().unwrap(),
            stored_file.layer_name
        );
        assert_eq!(
            node["topology_role"].as_str().unwrap(),
            stored_file.topology_role
        );
    }
    let cg_arch_subs = cg_a["architecture"]["subsystems"]
        .as_array()
        .expect("code_graph architecture.subsystems");
    assert_eq!(cg_arch_subs.len(), stored_arch.subsystems.len());
    for sub in cg_arch_subs {
        let sub_id = sub["subsystem_id"].as_str().unwrap();
        let stored_sub = sub_by_id.get(sub_id).unwrap();
        assert_eq!(
            sub["semantic_layer"].as_str().unwrap(),
            stored_sub.layer_name
        );
        assert_eq!(
            sub["topology_role"].as_str().unwrap(),
            stored_sub.topology_role
        );
        assert_eq!(sub["parent_id"].as_str(), stored_sub.parent_id.as_deref());
    }

    // 4. viz.rs parity: artifact-backed payload vs store-direct payload.
    let viz_opts = VizOptions::default();
    let payload_from_graph = build_payload(&cg_a, &viz_opts);
    let payload_from_store = build_payload_from_store(&store, &viz_opts).expect("store viz");
    assert_eq!(
        payload_from_graph["architecture"], payload_from_store["architecture"],
        "viz build_payload and build_payload_from_store must emit identical architecture summaries"
    );
    let html = render_html_from_payload(payload_from_store, &viz_opts);
    assert!(html.contains("subsystem_id"));
    assert!(html.contains("semantic_layer"));
    assert!(html.contains("topology_role"));

    // 5. impact_layered parity: preserves BFS depth while annotating canonical
    //    architectural layers and subsystems within the token budget.
    let engine = StoreQueryEngine::new(&store);
    let budget = 2_000u32;
    let impact = engine
        .impact_layered(Request {
            query: "rust/devmap-store/src/db/write.ts::saveRow".to_string(),
            token_budget: budget,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .expect("impact_layered");
    assert!(
        impact.edges.tokens_used + impact.blast_radius.layers.tokens_used <= budget,
        "impact_layered must preserve the token_budget split"
    );
    assert!(
        !impact.blast_radius.layers.items.is_empty(),
        "expected impacted BFS rings"
    );
    assert!(
        !impact.blast_radius.architectural_layers.is_empty(),
        "expected canonical architectural_layers grouping on BlastRadius"
    );
    for group in &impact.blast_radius.architectural_layers {
        for sub in &group.subsystems {
            let stored_sub = sub_by_id.get(sub.subsystem_id.as_str()).unwrap_or_else(|| {
                panic!("impact subsystem {} missing from SQLite", sub.subsystem_id)
            });
            assert_eq!(sub.semantic_layer, stored_sub.layer_name);
            assert_eq!(sub.topology_role, stored_sub.topology_role);
        }
    }

    // 6. Canonical ArchitectureModel determinism.
    let model_a = ArchitectureModel::build(&extractions, &resolution.edges, &analysis.communities);
    let model_b = ArchitectureModel::build(&extractions, &resolution.edges, &analysis.communities);
    assert_eq!(model_a, model_b);

    let _ = std::fs::remove_dir_all(&dir);
}
