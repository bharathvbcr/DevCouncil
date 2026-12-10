//! Parity, short-circuit, and cancellation tests for the store-backed graph
//! query paths (`cypher::run_store`, `viz::build_file_payload_from_store`,
//! `export::export_graphml_from_store`, and `api_routes::*_for_store`).

use std::path::PathBuf;

use devmap_extract::extract_file;
use devmap_query::api_routes::{
    api_impact, api_impact_for_store, route_map, route_map_for_store, shape_check,
    shape_check_for_store, ScanBudget,
};
use devmap_query::cancel::{Cancel, QueryCancelled};
use devmap_query::cypher;
use devmap_query::export::{export_graphml, export_graphml_from_store};
use devmap_query::viz::{build_file_payload_from_store, build_payload, VizOptions};
use devmap_query::{build_code_graph_value, build_graph_core_value, FreshnessInfo};
use devmap_resolve::Resolver;
use devmap_store::Store;

fn build_fixture() -> (PathBuf, Store, serde_json::Value, serde_json::Value) {
    let dir = std::env::temp_dir().join(format!(
        "devmap-store-parity-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::create_dir_all(dir.join("web")).unwrap();
    std::fs::create_dir_all(dir.join("docs")).unwrap();

    let files = [
        (
            "app/routes.py",
            "from flask import Flask, jsonify\napp = Flask(__name__)\n\n\n@app.route(\"/users\", methods=[\"GET\"])\ndef list_users():\n    return jsonify({\"id\": 1, \"name\": \"ada\"})\n\n\ndef helper():\n    return list_users()\n",
        ),
        (
            "web/client.ts",
            "export async function loadUsers() {\n  const res = await fetch(\"/users\");\n  const data = await res.json();\n  return data.name;\n}\n",
        ),
        ("docs/README.md", "# Project\n\nSome documentation.\n"),
    ];
    for (rel, body) in &files {
        std::fs::write(dir.join(rel), body).unwrap();
    }

    let extractions: Vec<_> = files
        .iter()
        .map(|(rel, body)| extract_file(rel, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let artifact = build_code_graph_value(
        &extractions,
        &analysis,
        &resolution.edges,
        &FreshnessInfo::new("head".into(), 1, 0),
        None,
    )
    .unwrap();
    let core = build_graph_core_value(&extractions, &analysis, &resolution.edges, None);
    (dir, store, artifact, core)
}

#[test]
fn cypher_run_store_matches_legacy_run_and_honours_cancel() {
    let (dir, store, _artifact, core) = build_fixture();
    let live = Cancel::new();

    for query in [
        "MATCH (a) RETURN a.name, a.kind, a.path ORDER BY a.name LIMIT 50",
        "MATCH (a)-[r:calls]->(b) RETURN a.name, r.kind, b.name LIMIT 50",
        "MATCH (a)-[r:routes_to]->(b) RETURN a.name, b.name LIMIT 50",
    ] {
        let legacy = cypher::run(&core, query, 50);
        let direct = cypher::run_store(&store, query, 50, &live).unwrap();
        assert_eq!(direct, legacy, "cypher mismatch for query: {query}");
    }

    let cancelled = Cancel::new();
    cancelled.cancel();
    let err = cypher::run_store(&store, "MATCH (a) RETURN a.name LIMIT 5", 5, &cancelled)
        .expect_err("pre-cancelled cypher::run_store must fail");
    assert!(
        err.downcast_ref::<QueryCancelled>().is_some(),
        "expected QueryCancelled, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn html_file_payload_from_store_matches_legacy_file_payload() {
    let (dir, store, artifact, _core) = build_fixture();
    let opts = VizOptions {
        symbols: false,
        ..VizOptions::default()
    };
    let legacy = build_payload(&artifact, &opts);
    let direct = build_file_payload_from_store(&store, &opts).unwrap();

    assert_eq!(direct["level"], legacy["level"]);
    assert_eq!(direct["counts"], legacy["counts"]);
    assert_eq!(direct["links"], legacy["links"]);
    assert_eq!(direct["communities"], legacy["communities"]);
    assert_eq!(direct["generation_id"], serde_json::json!(1));

    let legacy_nodes = legacy["nodes"].as_array().unwrap();
    let direct_nodes = direct["nodes"].as_array().unwrap();
    assert_eq!(direct_nodes.len(), legacy_nodes.len());
    for (d, l) in direct_nodes.iter().zip(legacy_nodes.iter()) {
        for key in [
            "id",
            "name",
            "kind",
            "path",
            "area",
            "community",
            "language",
            "documentation",
            "line",
            "degree",
        ] {
            assert_eq!(
                d[key], l[key],
                "node field `{key}` mismatch for {}",
                l["id"]
            );
        }
        if l["path"] == "docs/README.md" {
            assert_eq!(d["liveness"], "not_applicable");
            assert_eq!(d["liveness_reason"], l["liveness_reason"]);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn streaming_graphml_export_matches_legacy_export() {
    let (dir, store, artifact, _core) = build_fixture();
    let (legacy_xml, legacy_report) = export_graphml(&artifact);

    let mut streamed = Vec::new();
    let (direct_report, bytes) = export_graphml_from_store(&store, &mut streamed).unwrap();
    let direct_xml = String::from_utf8(streamed).unwrap();

    assert_eq!(direct_report.nodes, legacy_report.nodes);
    assert_eq!(direct_report.edges, legacy_report.edges);
    assert_eq!(direct_report.edges_dangling, legacy_report.edges_dangling);
    assert_eq!(
        direct_report.characters_replaced,
        legacy_report.characters_replaced
    );
    assert_eq!(direct_report.id_collisions, legacy_report.id_collisions);
    assert_eq!(direct_report.duplicate_nodes, legacy_report.duplicate_nodes);
    assert_eq!(bytes, direct_xml.len());
    // Strip the `unwired` line when comparing exact XML since `export_graphml_from_store`
    // deliberately skips decoding `file_payloads` wiring lists.
    let strip_unwired = |xml: &str| -> String {
        xml.lines()
            .filter(|line| !line.contains(r#"<data key="unwired">"#))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(strip_unwired(&direct_xml), strip_unwired(&legacy_xml));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn api_routes_store_paths_match_legacy_and_skip_scan_sites_on_miss() {
    let (dir, store, _artifact, core) = build_fixture();
    let live = Cancel::new();
    let budget = ScanBudget::default();

    let legacy_routes = route_map(&dir, &core, &budget);
    let direct_routes = route_map_for_store(&store, &dir, &budget, None, &live).unwrap();
    assert_eq!(direct_routes, legacy_routes);

    let legacy_shape = shape_check(&dir, &core, &budget, None);
    let direct_shape = shape_check_for_store(&store, &dir, &budget, None, &live).unwrap();
    assert_eq!(direct_shape, legacy_shape);

    let legacy_impact = api_impact(&dir, &core, &budget, "GET /users");
    let direct_impact = api_impact_for_store(&store, &dir, &budget, "GET /users", &live).unwrap();
    assert_eq!(direct_impact, legacy_impact);

    // Non-matching route must skip scan_sites entirely (0 files attempted / read).
    let miss = api_impact_for_store(&store, &dir, &budget, "GET /does-not-exist", &live).unwrap();
    assert_eq!(miss["found"], serde_json::json!(false));
    assert_eq!(miss["scan"]["files_attempted"], serde_json::json!(0));
    assert_eq!(miss["scan"]["files_read"], serde_json::json!(0));

    // Pre-cancelled token returns QueryCancelled.
    let cancelled = Cancel::new();
    cancelled.cancel();
    let err = route_map_for_store(&store, &dir, &budget, None, &cancelled)
        .expect_err("pre-cancelled route_map_for_store must fail");
    assert!(
        err.downcast_ref::<QueryCancelled>().is_some(),
        "expected QueryCancelled, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
