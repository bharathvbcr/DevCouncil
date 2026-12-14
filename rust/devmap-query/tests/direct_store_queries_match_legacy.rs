//! Parity tests proving that direct indexed SQLite queries and streaming export
//! (`cypher::run_from_store`, `api_routes::{route_map,shape_check,api_impact}_from_store`,
//! `viz::{build_payload,render_html}_from_store`, `export::export_graphml_from_store`)
//! produce identical results to the legacy `graph_core_for_store` /
//! `build_code_graph_value` paths across duplicate nodes, edge-only routes,
//! unhandled routes, middleware bindings, and non-matching route filters.

use std::path::PathBuf;

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, ExtractedMiddleware, ExtractedRoute, MiddlewareScope, Span};
use devmap_query::api_routes::{
    api_impact, api_impact_from_store, retain_matching_routes, route_map, route_map_from_store,
    shape_check, shape_check_from_store, ScanBudget,
};
use devmap_query::viz::{
    build_payload, build_payload_from_store, render_html, render_html_from_store, VizOptions,
};
use devmap_query::{
    build_code_graph_value, cypher, export, graph_core_for_store, Cancel, FreshnessInfo,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-direct-parity-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Fixture {
    _dir: PathBuf,
    root: PathBuf,
    store: Store,
    full_graph: serde_json::Value,
    core_graph: serde_json::Value,
}

fn build_fixture(tag: &str) -> Fixture {
    let dir = scratch_dir(tag);
    let root = dir.join("repo");
    std::fs::create_dir_all(root.join("core")).unwrap();
    std::fs::create_dir_all(root.join("api")).unwrap();
    std::fs::create_dir_all(root.join("web")).unwrap();
    std::fs::create_dir_all(root.join("cyc")).unwrap();

    let files: &[(&str, &str)] = &[
        (
            "core/hub.py",
            "def shared():\n    return 1\n\n\ndef unused_dead():\n    return 42\n",
        ),
        (
            "api/server.js",
            "function authMiddleware(req, res, next) { next(); }\n\
             function listItems(req, res) {\n\
                 res.json({ id: 1, title: 'x' });\n\
             }\n\
             function orphanHandler(req, res) {\n\
                 res.json({ ok: true });\n\
             }\n\
             app.get('/api/items', authMiddleware, listItems);\n",
        ),
        (
            "web/client.ts",
            "export async function loadItems() {\n\
                 const res = await fetch('/api/items');\n\
                 const data = await res.json();\n\
                 return [data.id, data.missingField];\n\
             }\n",
        ),
        (
            "cyc/a.py",
            "from cyc.b import bee\n\n\ndef ay():\n    return bee()\n",
        ),
        (
            "cyc/b.py",
            "from cyc.a import ay\n\n\ndef bee():\n    return 1\n\n\ndef bee():\n    return 2\n",
        ),
    ];

    let mut extractions = Vec::new();
    for (rel, content) in files {
        std::fs::write(root.join(rel), content).unwrap();
        let mut ext = extract_file(rel, content);
        if *rel == "api/server.js" {
            // Add an explicit unhandled route (route node with no HandlesRoute edge)
            // and a route with middleware metadata so payload_routes exercises every column.
            ext.routes.push(ExtractedRoute {
                path_pattern: "/api/unhandled".to_string(),
                http_method: "POST".to_string(),
                handler_name: String::new(),
                handler_inline: false,
                framework: "express".to_string(),
                span: Span {
                    start_byte: 0,
                    end_byte: 20,
                },
                middleware: Some(vec![ExtractedMiddleware {
                    name: "authMiddleware".to_string(),
                    qualifier: None,
                    expression: "authMiddleware".to_string(),
                    scope: MiddlewareScope::Route,
                    span: Span {
                        start_byte: 0,
                        end_byte: 14,
                    },
                }]),
            });
        }
        extractions.push(ext);
    }

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).unwrap();

    // Add an edge-only route (HandlesRoute edge with no corresponding ExtractedRoute node).
    let mut edge_only = resolution.edges[0].clone();
    edge_only.source_symbol = "DELETE /api/edge-only".to_string();
    edge_only.target_symbol = "api/server.js::orphanHandler".to_string();
    edge_only.edge_kind = EdgeKind::HandlesRoute;
    edge_only.confidence = devmap_extract::Confidence(0.9);
    edge_only.source_file = "api/server.js".to_string();
    edge_only.target_file = "api/server.js".to_string();
    resolution.edges.push(edge_only);

    let analysis = analyze(&extractions, &resolution);
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    store
        .save_generation_with_metadata(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
            "deadbeef",
        )
        .unwrap();

    let core_graph = graph_core_for_store(&store).unwrap();
    let stored_edges: Vec<_> = store
        .latest_edges(0.0)
        .unwrap()
        .into_iter()
        .map(devmap_query::resolved_edge_from_stored)
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();
    let full_graph = build_code_graph_value(
        &extractions,
        &analysis,
        &stored_edges,
        &FreshnessInfo::new("deadbeef".into(), 1, 0),
        Some(&root.to_string_lossy()),
    )
    .unwrap();

    Fixture {
        _dir: dir,
        root,
        store,
        full_graph,
        core_graph,
    }
}

#[test]
fn direct_cypher_matches_legacy_on_nodes_edges_routes_and_refusals() {
    let f = build_fixture("cypher");
    let cancel = Cancel::new();

    let queries = [
        ("MATCH (a) RETURN a.name LIMIT 200", 50),
        (
            "MATCH (a) WHERE a.kind = \"route\" RETURN a.id LIMIT 50",
            50,
        ),
        (
            "MATCH (a) WHERE a.path CONTAINS \"cyc/\" RETURN a.id LIMIT 50",
            50,
        ),
        ("MATCH (a)-[r:CALLS]->(b) RETURN a.id, r, b.id LIMIT 50", 50),
        (
            "MATCH (a)-[r:IMPORTS|CALLS]->(b) RETURN a.id, r, b.id LIMIT 50",
            50,
        ),
        (
            "MATCH (a)-[r:HANDLES_ROUTE]->(b) RETURN a.id, r, b.id LIMIT 50",
            50,
        ),
        (
            "MATCH (a)-[r:REGISTERS]->(b) RETURN a.id, r, b.id LIMIT 50",
            50,
        ),
        ("CREATE (n:Evil) RETURN n", 50),
        (
            "MATCH (a) WHERE a.name = \"x\" OR a.name = \"y\" RETURN a.name",
            50,
        ),
    ];

    for (q, limit) in queries {
        let legacy = cypher::run(&f.core_graph, q, limit);
        let direct = cypher::run_from_store(&f.store, q, limit, &cancel).unwrap();
        assert_eq!(direct, legacy, "cypher mismatch for query: {q}");
    }
}

#[test]
fn direct_routes_shape_check_and_api_impact_match_legacy() {
    let f = build_fixture("routes");
    let budget = ScanBudget::default();

    // 1. Unfiltered routes
    let legacy_routes = route_map(&f.root, &f.core_graph, &budget);
    let direct_routes = route_map_from_store(&f.root, &f.store, &budget, None).unwrap();
    assert_eq!(direct_routes, legacy_routes, "unfiltered routes mismatch");

    // Verify fixture actually exercised unhandled, edge-only, and middleware routes.
    let routes_arr = direct_routes["routes"].as_array().unwrap();
    assert!(
        routes_arr.iter().any(|r| r["path"] == "/api/unhandled"
            && r["handlers"].as_array().unwrap().is_empty()
            && r["middleware"].as_array().is_some_and(|m| !m.is_empty())),
        "fixture must include an unhandled route with middleware: {direct_routes}"
    );
    assert!(
        routes_arr
            .iter()
            .any(|r| r["path"] == "/api/edge-only" && r["verb"] == "DELETE"),
        "fixture must include an edge-only route: {direct_routes}"
    );

    // 2. Filtered routes (matching)
    let mut legacy_filtered = route_map(&f.root, &f.core_graph, &budget);
    retain_matching_routes(&mut legacy_filtered, "/api/items");
    let direct_filtered =
        route_map_from_store(&f.root, &f.store, &budget, Some("/api/items")).unwrap();
    assert_eq!(direct_filtered, legacy_filtered, "filtered routes mismatch");

    // 3. Shape check (unfiltered and filtered)
    let legacy_shape = shape_check(&f.root, &f.core_graph, &budget, None);
    let direct_shape = shape_check_from_store(&f.root, &f.store, &budget, None).unwrap();
    assert_eq!(
        direct_shape, legacy_shape,
        "unfiltered shape_check mismatch"
    );

    let legacy_shape_f = shape_check(&f.root, &f.core_graph, &budget, Some("/api/items"));
    let direct_shape_f =
        shape_check_from_store(&f.root, &f.store, &budget, Some("/api/items")).unwrap();
    assert_eq!(
        direct_shape_f, legacy_shape_f,
        "filtered shape_check mismatch"
    );

    // 4. API impact on matching, unhandled, edge-only, and non-matching routes
    for target in [
        "/api/items",
        "POST /api/unhandled",
        "DELETE /api/edge-only",
        "GET /api/does-not-exist",
    ] {
        let legacy_impact = api_impact(&f.root, &f.core_graph, &budget, target);
        let direct_impact = api_impact_from_store(&f.root, &f.store, &budget, target).unwrap();
        assert_eq!(
            direct_impact, legacy_impact,
            "api_impact mismatch for {target}"
        );
    }

    // 5. Non-matching route must perform ZERO scan_sites file reads
    let non_match =
        api_impact_from_store(&f.root, &f.store, &budget, "GET /api/does-not-exist").unwrap();
    assert_eq!(non_match["found"], serde_json::json!(false));
    assert_eq!(non_match["scan"]["files_read"], serde_json::json!(0));
    assert_eq!(non_match["scan"]["files_eligible"], serde_json::json!(0));

    let non_match_routes =
        route_map_from_store(&f.root, &f.store, &budget, Some("/api/does-not-exist")).unwrap();
    assert_eq!(non_match_routes["routes"].as_array().unwrap().len(), 0);
    assert_eq!(non_match_routes["scan"]["files_read"], serde_json::json!(0));
}

#[test]
fn direct_viz_and_streaming_export_match_legacy() {
    let f = build_fixture("viz_export");

    for (symbols, max_nodes) in [(false, 100), (false, 2), (true, 100), (true, 3)] {
        let options = VizOptions {
            symbols,
            max_nodes,
            title: "Parity".to_string(),
        };
        let legacy_payload = build_payload(&f.full_graph, &options);
        let direct_payload = build_payload_from_store(&f.store, &options).unwrap();
        assert_eq!(
            direct_payload, legacy_payload,
            "viz payload mismatch for symbols={symbols}, max_nodes={max_nodes}"
        );

        let legacy_html = render_html(&f.full_graph, &options);
        let (direct_html, _) = render_html_from_store(&f.store, &options).unwrap();
        assert_eq!(
            direct_html, legacy_html,
            "viz HTML mismatch for symbols={symbols}, max_nodes={max_nodes}"
        );
    }

    let (legacy_xml, legacy_report) = export::export_graphml(&f.full_graph);
    let mut buf = Vec::new();
    let direct_report = export::export_graphml_from_store(&f.store, &mut buf).unwrap();
    let direct_xml = String::from_utf8(buf).unwrap();
    assert_eq!(
        direct_report.nodes, legacy_report.nodes,
        "GraphML nodes mismatch"
    );
    assert_eq!(
        direct_report.edges, legacy_report.edges,
        "GraphML edges mismatch"
    );
    assert_eq!(
        direct_report.edges_dangling, legacy_report.edges_dangling,
        "GraphML edges_dangling mismatch"
    );
    assert_eq!(
        direct_report.characters_replaced, legacy_report.characters_replaced,
        "GraphML characters_replaced mismatch"
    );
    assert_eq!(
        direct_report.id_collisions, legacy_report.id_collisions,
        "GraphML id_collisions mismatch"
    );
    assert_eq!(
        direct_report.duplicate_nodes, legacy_report.duplicate_nodes,
        "GraphML duplicate_nodes mismatch"
    );
    assert_eq!(direct_xml, legacy_xml, "GraphML XML mismatch");
}

#[test]
fn direct_store_queries_respect_cancellation() {
    let f = build_fixture("cancel");
    let cancel = Cancel::new();
    cancel.cancel();

    let err = cypher::run_from_store(&f.store, "MATCH (a) RETURN a.name", 50, &cancel)
        .expect_err("cancelled cypher must error");
    assert!(err.is::<devmap_query::QueryCancelled>());

    let budget = ScanBudget {
        cancel: cancel.clone(),
        ..Default::default()
    };
    let err = route_map_from_store(&f.root, &f.store, &budget, None)
        .expect_err("cancelled routes must error");
    assert!(err.is::<devmap_query::QueryCancelled>());

    let err = api_impact_from_store(&f.root, &f.store, &budget, "/api/items")
        .expect_err("cancelled api_impact must error");
    assert!(err.is::<devmap_query::QueryCancelled>());

    let err = shape_check_from_store(&f.root, &f.store, &budget, None)
        .expect_err("cancelled shape_check must error");
    assert!(err.is::<devmap_query::QueryCancelled>());
}

#[test]
fn direct_snapshots_manifest_and_code_graph_match_legacy_with_zero_decompressions() {
    let f = build_fixture("direct_all_surfaces");
    let extractions = f.store.latest_extractions().unwrap();
    let analysis = f.store.latest_analysis().unwrap().unwrap();
    let stored_edges: Vec<_> = f
        .store
        .latest_edges(0.0)
        .unwrap()
        .into_iter()
        .map(devmap_query::resolved_edge_from_stored)
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();
    let edge_index = f.store.generation_edges().unwrap();
    let freshness = FreshnessInfo::new("deadbeef".into(), 1, 0);

    // 1. Snapshots parity (full, single-file, budgeted) + zero decompressions.
    for (query, token_budget) in [
        ("", 2000),
        ("", 30),
        ("core/hub.py", 2000),
        ("nonexistent.py", 2000),
    ] {
        let req = devmap_query::Request {
            query: query.to_string(),
            token_budget,
            min_confidence: 0.0,
            max_depth: 1,
        };
        let legacy = devmap_query::semantic_snapshots(&extractions, req.clone());
        let before = devmap_store::extraction_decompression_count();
        let direct = devmap_query::semantic_snapshots_from_store(&f.store, req).unwrap();
        let after = devmap_store::extraction_decompression_count();
        assert_eq!(
            after - before,
            0,
            "semantic_snapshots_from_store must not decompress extraction_json (query={query:?}, budget={token_budget})"
        );
        assert_eq!(
            serde_json::to_value(&direct).unwrap(),
            serde_json::to_value(&legacy).unwrap(),
            "snapshots mismatch (query={query:?}, budget={token_budget})"
        );
    }

    // 2. Manifest (`repo_map.json`) parity + zero decompressions.
    let (legacy_lean, legacy_map_json) =
        devmap_query::manifest::generate_manifest_with_edges_and_inventory_cap(
            &extractions,
            &analysis,
            freshness.clone(),
            &stored_edges,
            Some(&f.root),
            Some(999),
        );
    let before = devmap_store::extraction_decompression_count();
    let (direct_lean, direct_map_json) =
        devmap_query::generate_manifest_from_store_with_inventory_cap(
            &f.store,
            &analysis,
            edge_index.as_deref(),
            freshness.clone(),
            Some(&f.root),
            Some(999),
        )
        .unwrap();
    let after = devmap_store::extraction_decompression_count();
    assert_eq!(
        after - before,
        0,
        "generate_manifest_from_store must not decompress extraction_json"
    );
    assert_eq!(
        serde_json::to_value(&direct_lean).unwrap(),
        serde_json::to_value(&legacy_lean).unwrap(),
        "lean manifest mismatch"
    );
    let legacy_map_val: serde_json::Value = serde_json::from_str(&legacy_map_json).unwrap();
    let direct_map_val: serde_json::Value = serde_json::from_str(&direct_map_json).unwrap();
    assert_eq!(direct_map_val, legacy_map_val, "repo_map.json mismatch");

    // 3. Streaming `code_graph.json` (verbose + compact) parity + zero decompressions.
    let (legacy_verbose, legacy_compact) =
        devmap_query::code_graph::generate_code_graph_encodings_with_inventory_cap(
            &extractions,
            &analysis,
            &stored_edges,
            &freshness,
            Some(&f.root.to_string_lossy()),
            true,
            Some(999),
        )
        .unwrap();
    let verbose_path = f._dir.join("code_graph.json");
    let compact_path = f._dir.join("code_graph.compact.json");
    let before = devmap_store::extraction_decompression_count();
    devmap_query::write_code_graph_from_store(
        &f.store,
        &analysis,
        edge_index.as_deref(),
        &freshness,
        Some(&f.root.to_string_lossy()),
        &verbose_path,
        Some(&compact_path),
        true,
        Some(999),
    )
    .unwrap();
    let after = devmap_store::extraction_decompression_count();
    assert_eq!(
        after - before,
        0,
        "write_code_graph_from_store must not decompress extraction_json"
    );
    let legacy_cg: serde_json::Value = serde_json::from_str(&legacy_verbose).unwrap();
    let direct_cg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&verbose_path).unwrap()).unwrap();
    assert_eq!(direct_cg, legacy_cg, "verbose code_graph.json mismatch");

    let legacy_compact_val: serde_json::Value =
        serde_json::from_str(legacy_compact.as_deref().unwrap()).unwrap();
    let direct_compact_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&compact_path).unwrap()).unwrap();
    assert_eq!(
        devmap_query::decode_compact(&direct_compact_val).unwrap(),
        devmap_query::decode_compact(&legacy_compact_val).unwrap(),
        "compact code_graph.json decoded mismatch"
    );

    // 4. Oversized stub handling on streaming `code_graph.json`.
    let stub_path = f._dir.join("code_graph.stub.json");
    let stub_compact_path = f._dir.join("code_graph.stub.compact.json");
    devmap_query::code_graph::write_code_graph_from_store_with_limit(
        &f.store,
        &analysis,
        edge_index.as_deref(),
        &freshness,
        Some(&f.root.to_string_lossy()),
        &stub_path,
        Some(&stub_compact_path),
        true,
        None,
        64, // tiny ceiling forces oversized stub
    )
    .unwrap();
    let stub_text = std::fs::read_to_string(&stub_path).unwrap();
    assert!(
        devmap_query::code_graph::code_graph_json_is_export_stub(&stub_text),
        "oversized streaming export must write a stub: {stub_text}"
    );
    assert!(
        !stub_compact_path.exists(),
        "oversized stub must not write a compact graph"
    );

    // 5. GraphML & HTML viz also perform zero decompressions.
    let before = devmap_store::extraction_decompression_count();
    let mut xml_buf = Vec::new();
    export::export_graphml_from_store(&f.store, &mut xml_buf).unwrap();
    let _ = build_payload_from_store(&f.store, &VizOptions::default()).unwrap();
    let after = devmap_store::extraction_decompression_count();
    assert_eq!(
        after - before,
        0,
        "export_graphml_from_store and build_payload_from_store must not decompress extraction_json"
    );
}

#[test]
fn streaming_code_graph_preserves_unreadable_source_provenance() {
    let dir = scratch_dir("unreadable_source");
    let mut ext = extract_file("ghost/a.py", "def ghost():\n    return 1\n");
    // Drop in-memory source_code and omit repo_root so start_line / end_line
    // stay NULL in SQLite, exercising the fallback path and provenance counter.
    ext.source_code = None;
    let extractions = vec![ext];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    store
        .save_generation_with_metadata(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
            "deadbeef",
        )
        .unwrap();

    let edge_index = store.generation_edges().unwrap();
    let freshness = FreshnessInfo::new("deadbeef".into(), 1, 0);
    let out_path = dir.join("code_graph.json");
    devmap_query::write_code_graph_from_store(
        &store,
        &analysis,
        edge_index.as_deref(),
        &freshness,
        None,
        &out_path,
        None,
        true,
        None,
    )
    .unwrap();

    let direct: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
    assert_eq!(
        direct["meta"]["devmap_rust"]["files_without_readable_source"],
        serde_json::json!(1)
    );
    let fn_node = direct["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == "ghost")
        .expect("ghost symbol present");
    assert_eq!(fn_node["line"], serde_json::json!(0));
    assert_eq!(fn_node["end_line"], serde_json::json!(0));
    assert!(
        fn_node["extras"]["line_resolution"]
            .as_str()
            .is_some_and(|s| s.starts_with("unavailable:")),
        "missing line_resolution marker: {fn_node}"
    );
}

#[test]
fn migrated_v39_to_v40_store_matches_fresh_v40_across_all_surfaces() {
    let f = build_fixture("migrated_v40");

    // Checkpoint WAL so the copied single file contains the full database, then
    // strip v40 columns back to schema 39 and reopen with Store::open to
    // exercise the real v39 -> v40 migration backfill path end-to-end.
    let src_db = f._dir.join("devmap.sqlite");
    {
        let conn = rusqlite::Connection::open(&src_db).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let migrated_db = f._dir.join("migrated.sqlite");
    std::fs::copy(&src_db, &migrated_db).unwrap();
    {
        let conn = rusqlite::Connection::open(&migrated_db).unwrap();
        conn.execute_batch(
            "ALTER TABLE file_payloads DROP COLUMN wiring_json;
             ALTER TABLE payload_nodes DROP COLUMN start_line;
             ALTER TABLE payload_nodes DROP COLUMN end_line;
             ALTER TABLE payload_routes DROP COLUMN start_line;
             ALTER TABLE payload_routes DROP COLUMN end_line;
             PRAGMA user_version = 39;",
        )
        .unwrap();
    }

    let migrated_store = Store::open(&migrated_db).unwrap();
    let analysis = migrated_store.latest_analysis().unwrap().unwrap();
    let edge_index = migrated_store.generation_edges().unwrap();
    let fresh_edge_index = f.store.generation_edges().unwrap();
    let freshness = FreshnessInfo::new("deadbeef".into(), 1, 0);

    // After migration completes, every direct-store surface must perform ZERO
    // extraction_json decompressions and match the fresh v35 store identically.
    let before = devmap_store::extraction_decompression_count();

    // 1. repo_map.json
    let (_, fresh_map) = devmap_query::generate_manifest_from_store(
        &f.store,
        &analysis,
        fresh_edge_index.as_deref(),
        freshness.clone(),
        Some(&f.root),
    )
    .unwrap();
    let (_, migrated_map) = devmap_query::generate_manifest_from_store(
        &migrated_store,
        &analysis,
        edge_index.as_deref(),
        freshness.clone(),
        Some(&f.root),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&migrated_map).unwrap(),
        serde_json::from_str::<serde_json::Value>(&fresh_map).unwrap(),
        "migrated repo_map.json mismatch"
    );

    // 2. code_graph.json
    let fresh_cg_path = f._dir.join("fresh_cg.json");
    let migrated_cg_path = f._dir.join("migrated_cg.json");
    devmap_query::write_code_graph_from_store(
        &f.store,
        &analysis,
        fresh_edge_index.as_deref(),
        &freshness,
        Some(&f.root.to_string_lossy()),
        &fresh_cg_path,
        None,
        true,
        None,
    )
    .unwrap();
    devmap_query::write_code_graph_from_store(
        &migrated_store,
        &analysis,
        edge_index.as_deref(),
        &freshness,
        Some(&f.root.to_string_lossy()),
        &migrated_cg_path,
        None,
        true,
        None,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &std::fs::read_to_string(&migrated_cg_path).unwrap()
        )
        .unwrap(),
        serde_json::from_str::<serde_json::Value>(
            &std::fs::read_to_string(&fresh_cg_path).unwrap()
        )
        .unwrap(),
        "migrated code_graph.json mismatch"
    );

    // 3. snapshots
    let req = devmap_query::Request {
        query: String::new(),
        token_budget: 2000,
        min_confidence: 0.0,
        max_depth: 1,
    };
    let fresh_snaps = devmap_query::semantic_snapshots_from_store(&f.store, req.clone()).unwrap();
    let migrated_snaps = devmap_query::semantic_snapshots_from_store(&migrated_store, req).unwrap();
    assert_eq!(
        serde_json::to_value(&migrated_snaps).unwrap(),
        serde_json::to_value(&fresh_snaps).unwrap(),
        "migrated snapshots mismatch"
    );

    // 4. GraphML
    let mut fresh_xml = Vec::new();
    let mut migrated_xml = Vec::new();
    export::export_graphml_from_store(&f.store, &mut fresh_xml).unwrap();
    export::export_graphml_from_store(&migrated_store, &mut migrated_xml).unwrap();
    assert_eq!(migrated_xml, fresh_xml, "migrated GraphML mismatch");

    // 5. HTML viz
    let opts = VizOptions {
        symbols: true,
        max_nodes: 100,
        title: "Migrated".to_string(),
    };
    let fresh_viz = build_payload_from_store(&f.store, &opts).unwrap();
    let migrated_viz = build_payload_from_store(&migrated_store, &opts).unwrap();
    assert_eq!(migrated_viz, fresh_viz, "migrated HTML viz mismatch");

    let after = devmap_store::extraction_decompression_count();
    assert_eq!(
        after - before,
        0,
        "migrated v35 store must perform zero extraction_json decompressions across all 5 surfaces"
    );
}

#[test]
fn block_layout_to_writer_matches_lay_out_byte_for_byte() {
    let mut nodes = Vec::new();
    for i in 0..400 {
        nodes.push(serde_json::json!({
            "id": format!("src/f{i}.rs::fn_{i}"),
            "kind": "function",
            "line": i + 1,
            "name": format!("fn_{i}"),
        }));
    }
    let compact = serde_json::to_string(&serde_json::json!({
        "schema_version": 2,
        "nodes": nodes,
        "edges": [],
    }))
    .unwrap();

    let expected_fresh = devmap_query::block_layout::lay_out(
        &compact,
        None,
        devmap_query::CODE_GRAPH_EXPORT_MAX_BYTES,
    );
    let mut actual_fresh = Vec::new();
    devmap_query::block_layout::lay_out_to_writer(
        compact.as_bytes(),
        None,
        devmap_query::CODE_GRAPH_EXPORT_MAX_BYTES,
        &mut actual_fresh,
    )
    .unwrap();
    assert_eq!(
        actual_fresh, expected_fresh,
        "fresh lay_out_to_writer mismatch"
    );

    let expected_relayout = devmap_query::block_layout::lay_out(
        &compact,
        Some(&expected_fresh),
        devmap_query::CODE_GRAPH_EXPORT_MAX_BYTES,
    );
    let mut actual_relayout = Vec::new();
    devmap_query::block_layout::lay_out_to_writer(
        compact.as_bytes(),
        Some(&expected_fresh),
        devmap_query::CODE_GRAPH_EXPORT_MAX_BYTES,
        &mut actual_relayout,
    )
    .unwrap();
    assert_eq!(
        actual_relayout, expected_relayout,
        "relayout lay_out_to_writer mismatch"
    );
}
