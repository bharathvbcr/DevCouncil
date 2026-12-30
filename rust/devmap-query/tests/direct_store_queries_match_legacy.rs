//! Parity tests proving that direct indexed SQLite queries and streaming export
//! (`cypher::run_from_store`, `api_routes::{route_map,shape_check,api_impact}_from_store`,
//! `viz::{build_payload,render_html}_from_store`, `export::export_graphml_from_store`)
//! produce identical results to the legacy `graph_core_for_store` /
//! `build_code_graph_value` paths across duplicate nodes, edge-only routes,
//! unhandled routes, middleware bindings, and non-matching route filters.

#[path = "../../devmap-store/tests/support/v45_shape.rs"]
mod v45_shape;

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

fn strip_store_freshness(mut v: serde_json::Value) -> serde_json::Value {
    if let Some(m) = v.as_object_mut() {
        m.remove("source_freshness");
    }
    v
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
        let mut legacy = cypher::run(&f.core_graph, q, limit);
        let mut direct = cypher::run_from_store(&f.store, q, limit, &cancel).unwrap();
        if direct["ok"] == serde_json::json!(true) {
            assert!(
                direct.get("source_freshness").is_some(),
                "store cypher must emit source_freshness for query: {q}"
            );
            assert!(
                legacy.get("source_freshness").is_some(),
                "legacy cypher must emit source_freshness for query: {q}"
            );
            // Only the store has an index state to report.
            assert_eq!(direct["index_state"], "ready", "{q}");
            if let Some(m) = direct.as_object_mut() {
                m.remove("index_state");
                m.remove("source_freshness");
                m.remove("honesty");
                m.remove("walk_incomplete");
            }
            if let Some(m) = legacy.as_object_mut() {
                m.remove("source_freshness");
                m.remove("honesty");
                m.remove("walk_incomplete");
            }
        }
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
    assert!(direct_routes.get("source_freshness").is_some());
    assert!(legacy_routes.get("source_freshness").is_some());
    assert_eq!(
        strip_store_freshness(direct_routes.clone()),
        strip_store_freshness(legacy_routes),
        "unfiltered routes mismatch"
    );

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
    assert_eq!(
        strip_store_freshness(direct_filtered),
        strip_store_freshness(legacy_filtered),
        "filtered routes mismatch"
    );

    // 3. Shape check (unfiltered and filtered)
    let legacy_shape = shape_check(&f.root, &f.core_graph, &budget, None);
    let direct_shape = shape_check_from_store(&f.root, &f.store, &budget, None).unwrap();
    assert_eq!(
        strip_store_freshness(direct_shape),
        strip_store_freshness(legacy_shape),
        "unfiltered shape_check mismatch"
    );

    let legacy_shape_f = shape_check(&f.root, &f.core_graph, &budget, Some("/api/items"));
    let direct_shape_f =
        shape_check_from_store(&f.root, &f.store, &budget, Some("/api/items")).unwrap();
    assert_eq!(
        strip_store_freshness(direct_shape_f),
        strip_store_freshness(legacy_shape_f),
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
        assert!(direct_impact.get("source_freshness").is_some());
        assert!(legacy_impact.get("source_freshness").is_some());
        assert_eq!(
            strip_store_freshness(direct_impact),
            strip_store_freshness(legacy_impact),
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
fn indexed_route_sites_serve_template_urls_without_disk_scan_and_fallback_on_v39() {
    let dir = scratch_dir("route-sites-v40");
    let root = dir.join("repo");
    std::fs::create_dir_all(root.join("api")).unwrap();
    std::fs::create_dir_all(root.join("web")).unwrap();
    std::fs::create_dir_all(root.join("lib")).unwrap();

    let files: &[(&str, &str)] = &[
        (
            "api/server.js",
            "function getUser(req, res) {\n\
                 res.json({ id: 1, name: 'alice' });\n\
             }\n\
             app.get('/api/users/:id', getUser);\n",
        ),
        (
            "web/users.ts",
            "export async function loadUser(userId: string, dynamicUrl: string) {\n\
                 const res = await fetch(`/api/users/${userId}`);\n\
                 const data = await res.json();\n\
                 await fetch(dynamicUrl);\n\
                 return [data.id, data.missingKey];\n\
             }\n",
        ),
        ("lib/noise.ts", "export const answer = 42;\n"),
    ];

    let mut extractions = Vec::new();
    for (rel, content) in files {
        std::fs::write(root.join(rel), content).unwrap();
        extractions.push(extract_file(rel, content));
    }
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
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
            "deadbeef",
        )
        .unwrap();

    let core_graph = graph_core_for_store(&store).unwrap();
    let budget = ScanBudget::default();

    let legacy_routes = route_map(&root, &core_graph, &budget);
    let direct_routes = route_map_from_store(&root, &store, &budget, None).unwrap();
    assert_eq!(
        strip_store_freshness(direct_routes.clone()),
        strip_store_freshness(legacy_routes.clone()),
        "v40 routes must match legacy"
    );

    let legacy_shape = shape_check(&root, &core_graph, &budget, None);
    let direct_shape = shape_check_from_store(&root, &store, &budget, None).unwrap();
    assert_eq!(
        strip_store_freshness(direct_shape),
        strip_store_freshness(legacy_shape.clone()),
        "v40 shape-check must match legacy"
    );

    // Verify template literal consumer and unreadable dynamic fetch were indexed.
    assert_eq!(direct_routes["scan"]["sites_found"], 1);
    assert_eq!(direct_routes["scan"]["sites_unreadable_shape"], 1);
    assert_eq!(
        direct_routes["routes"][0]["consumers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Remove non-handler files from disk: v40 route_map_from_store and
    // shape_check_from_store must still return the exact same output using
    // indexed `payload_route_sites` without reading client files from disk.
    std::fs::remove_file(root.join("web/users.ts")).unwrap();
    std::fs::remove_file(root.join("lib/noise.ts")).unwrap();

    let no_disk_routes = route_map_from_store(&root, &store, &budget, None).unwrap();
    assert_eq!(
        strip_store_freshness(no_disk_routes),
        strip_store_freshness(legacy_routes.clone()),
        "v40 routes must serve indexed sites without reading non-handler files from disk"
    );
    let no_disk_shape = shape_check_from_store(&root, &store, &budget, None).unwrap();
    assert_eq!(
        strip_store_freshness(no_disk_shape),
        strip_store_freshness(legacy_shape.clone()),
        "v40 shape-check must serve indexed sites without reading non-handler files from disk"
    );

    // Restore files on disk and simulate a migrated v39->v40 store whose
    // payloads have `route_sites_bytes = NULL` and no `payload_route_sites` rows.
    for (rel, content) in files {
        std::fs::write(root.join(rel), content).unwrap();
    }
    drop(store);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DELETE FROM payload_route_sites;
             UPDATE file_payloads SET route_sites_bytes = NULL;",
        )
        .unwrap();
    }
    let migrated_store = Store::open_read_only(&db_path).unwrap();
    let migrated_routes = route_map_from_store(&root, &migrated_store, &budget, None).unwrap();
    assert_eq!(
        strip_store_freshness(migrated_routes),
        strip_store_freshness(legacy_routes.clone()),
        "migrated v39->v40 store must fall back cleanly to scan_sites_for_files"
    );
    drop(migrated_store);

    // Simulate a true v39 store migrated to v40 on open (pre-v40 payloads lack
    // `payload_route_sites` rows and have `route_sites_bytes = NULL`).
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(v45_shape::REDUCE_TO_V45).unwrap();
        conn.execute_batch(
            "DROP TABLE payload_route_sites;
             DROP INDEX idx_payload_nodes_name;
             ALTER TABLE file_payloads DROP COLUMN route_sites_bytes;
             PRAGMA user_version = 39;",
        )
        .unwrap();
    }
    let v39_migrated_store = Store::open(&db_path).unwrap();
    let v39_routes = route_map_from_store(&root, &v39_migrated_store, &budget, None).unwrap();
    assert_eq!(
        strip_store_freshness(v39_routes),
        strip_store_freshness(legacy_routes),
        "legacy v39 store migrated to v40 must fall back cleanly to scan_sites_for_files"
    );
    let v39_shape = shape_check_from_store(&root, &v39_migrated_store, &budget, None).unwrap();
    assert_eq!(
        strip_store_freshness(v39_shape),
        strip_store_freshness(legacy_shape),
        "legacy v39 store migrated to v40 shape-check must match legacy"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A client call's URL can carry a credential. Neither the store nor
/// `devmap routes` keeps one: a secret file's URL is the withheld marker and
/// consumes no route, an ordinary file's keeps its path with the credential
/// shape redacted, and a row written before the rule is rewritten by the next
/// build (secret file) or redacted as it is read (ordinary file).
#[test]
fn route_site_urls_carry_no_credentials_in_the_store_or_in_routes() {
    use devmap_extract::secret::WITHHELD_LITERAL_VALUE;

    let dir = scratch_dir("route-sites-secret-url");
    let root = dir.join("repo");
    for sub in ["api", "secrets", "src"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    // Assembled at run time, and shaped unlike a placeholder.
    let secret_pw = ["q7", "Rw", "zK", "39", "vL", "tB", "x4", "Hn"].concat();
    let plain_pw = ["m2", "Jd", "wP", "85", "cY", "gS", "n6", "Ft"].concat();
    let client = |pw: &str| {
        let query = ["pass", "word=", pw].concat();
        format!(
            "export async function load() {{\n  const res = await fetch('/api/items?{query}');\n  const data = await res.json();\n  return data.name;\n}}\n"
        )
    };
    let secret_src = client(&secret_pw);
    let plain_src = client(&plain_pw);
    let files: Vec<(&str, String)> = vec![
        (
            "api/server.js",
            "function listItems(req, res) {\n    res.json({ name: 'a' });\n}\nfunction health(req, res) {\n    res.json({ ok: true });\n}\napp.get('/api/items', listItems);\napp.get('/health', health);\n"
                .to_string(),
        ),
        (
            "api/shown.js",
            "function shown(req) {\n    return { shown_key: 'shown_word: 1' };\n}\napp.get('/shown', shown);\n"
                .to_string(),
        ),
        (
            "secrets/server.js",
            "function hidden(req) {\n    return { hidden_key: 'hidden_word: 1' };\n}\napp.get('/hidden', hidden);\n"
                .to_string(),
        ),
        ("secrets/client.ts", secret_src),
        ("src/client.ts", plain_src),
    ];
    let mut extractions = Vec::new();
    for (rel, content) in &files {
        std::fs::write(root.join(rel), content).unwrap();
        extractions.push(extract_file(rel, content));
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    let db_path = dir.join("devmap.sqlite");
    let save = |store: &Store, sha: &str| {
        store
            .save_generation_with_metadata(
                &extractions,
                &resolution,
                &analysis,
                GenerationWriteOpts {
                    repo_root: Some(root.to_string_lossy().into_owned()),
                    ..Default::default()
                },
                sha,
            )
            .unwrap();
    };
    let stored_urls = |path: &str| -> Vec<String> {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT prs.url FROM payload_route_sites prs
                   JOIN file_payloads fp ON fp.payload_id = prs.payload_id
                   JOIN paths p ON p.id = fp.file_id
                  WHERE p.path = ?1 ORDER BY prs.payload_id, prs.ord_in_file",
            )
            .unwrap();
        let rows = stmt
            .query_map([path], |row| row.get::<_, String>(0))
            .unwrap();
        rows.map(Result::unwrap).collect()
    };
    let contains = |haystack: &[u8], needle: &str| {
        haystack
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    };
    let store_bytes = || -> Vec<u8> {
        let mut bytes = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                bytes.extend(std::fs::read(&path).unwrap());
            }
        }
        bytes
    };

    let store = Store::open(&db_path).unwrap();
    save(&store, "deadbeef");

    assert_eq!(
        stored_urls("secrets/client.ts"),
        vec![WITHHELD_LITERAL_VALUE.to_string()]
    );
    let plain_urls = stored_urls("src/client.ts");
    assert_eq!(plain_urls.len(), 1, "{plain_urls:?}");
    assert!(plain_urls[0].starts_with("/api/items?"), "{plain_urls:?}");
    assert!(!plain_urls[0].contains(&plain_pw), "{plain_urls:?}");

    let budget = ScanBudget::default();
    let check_routes = |routes: &serde_json::Value, what: &str| {
        let text = routes.to_string();
        assert!(!text.contains(&secret_pw), "{what}: {text}");
        assert!(!text.contains(&plain_pw), "{what}: {text}");
        let consumers = |path: &str| -> Vec<String> {
            routes["routes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|route| route["path"] == path)
                .flat_map(|route| route["consumers"].as_array().unwrap().clone())
                .map(|consumer| consumer["path"].as_str().unwrap().to_string())
                .collect()
        };
        // What a handler returns is read from its source, but not from a
        // secret file's.
        let returned = |path: &str| {
            let all = routes["routes"].as_array().unwrap();
            let route = all.iter().find(|route| route["path"] == path);
            let route = route.unwrap_or_else(|| panic!("{what}: no {path} in {text}"));
            assert_eq!(route["handlers"].as_array().unwrap().len(), 1, "{what}");
            (
                route["handler_keys_available"].clone(),
                route["handler_keys"].clone(),
            )
        };
        let keys = serde_json::json!(["shown_key", "shown_word"]);
        assert_eq!(returned("/shown"), (true.into(), keys), "{what}");
        assert_eq!(
            returned("/hidden"),
            (false.into(), serde_json::Value::Null),
            "{what}"
        );
        assert!(!text.contains("hidden_"), "{what}: {text}");
        // The ordinary file's call still reaches its route by path. The
        // secret file's is not a path: it consumes neither the route it was
        // written for nor the one-segment route its marker would match as a
        // wildcard.
        assert_eq!(
            consumers("/api/items"),
            vec!["src/client.ts"],
            "{what}: {text}"
        );
        assert_eq!(consumers("/health"), Vec::<String>::new(), "{what}: {text}");
        // So the scan cannot say that nothing else calls either route.
        assert_eq!(
            routes["scan"]["sites_unreadable_shape"], 1,
            "{what}: {text}"
        );
        assert_eq!(routes["scan"]["complete"], false, "{what}: {text}");
    };
    let direct = route_map_from_store(&root, &store, &budget, None).unwrap();
    check_routes(&direct, "indexed sites");
    let core_graph = graph_core_for_store(&store).unwrap();
    check_routes(&route_map(&root, &core_graph, &budget), "disk scan");

    drop(store);
    let bytes = store_bytes();
    assert!(!contains(&bytes, &secret_pw), "secret file URL at rest");
    assert!(!contains(&bytes, &plain_pw), "ordinary file URL at rest");

    // Rows as a build before the rule wrote them.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        for (path, pw) in [
            ("secrets/client.ts", &secret_pw),
            ("src/client.ts", &plain_pw),
        ] {
            let changed = conn
                .execute(
                    "UPDATE payload_route_sites SET url = ?2
                      WHERE payload_id IN (
                            SELECT fp.payload_id FROM file_payloads fp
                              JOIN paths p ON p.id = fp.file_id WHERE p.path = ?1)",
                    rusqlite::params![path, format!("/api/items?password={pw}")],
                )
                .unwrap();
            assert_eq!(changed, 1, "{path}");
        }
        // The secret file's row said more than its URL.
        conn.execute(
            "UPDATE payload_route_sites
                SET verb = ?1, response_var = ?1, keys_json = json_array(?1)
              WHERE payload_id IN (
                    SELECT fp.payload_id FROM file_payloads fp
                      JOIN paths p ON p.id = fp.file_id WHERE p.path = 'secrets/client.ts')",
            [&secret_pw],
        )
        .unwrap();
    }
    // Read before any rebuild: both answer as a fresh store does.
    let stale = Store::open(&db_path).unwrap();
    let before_rebuild = route_map_from_store(&root, &stale, &budget, None).unwrap();
    check_routes(&before_rebuild, "rows written before the rule");
    let read = stale.latest_route_sites_until(&mut || false).unwrap();
    let read = read.expect("indexed sites").rows;
    let secret = read.iter().find(|row| row.path == "secrets/client.ts");
    let secret = secret.expect("the secret file's call is still counted");
    assert_eq!(
        (
            secret.verb.as_str(),
            secret.response_var.as_str(),
            secret.keys_json.as_str()
        ),
        ("ANY", "", "[]")
    );

    // The next build rewrites the secret file's row in place.
    save(&stale, "deadbee2");
    assert_eq!(
        stored_urls("secrets/client.ts"),
        vec![WITHHELD_LITERAL_VALUE.to_string()]
    );
    drop(stale);
    assert!(
        !contains(&store_bytes(), &secret_pw),
        "secret file URL at rest after the scrub"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A generation written before the unwired scan was recorded is answered by the
/// scan's own owner, so its view is the one a recorded generation gives.
#[test]
fn a_generation_without_a_recorded_scan_has_the_same_unwired_files() {
    let files = [
        (
            "cmd/app/main.go",
            "package main\n\nfunc main() {\n\tconfigurePlatform()\n}\n",
        ),
        (
            "cmd/app/platform_unix.go",
            "//go:build unix\n\npackage main\n\nfunc configurePlatform() {}\n",
        ),
        (
            "cmd/app/platform_windows.go",
            "//go:build windows\n\npackage main\n\nfunc configurePlatform() {}\n",
        ),
        (
            "dead/a.py",
            "from dead.b import bee\n\n\ndef ay():\n    return bee()\n",
        ),
        ("dead/b.py", "def bee():\n    return 1\n"),
    ];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let recorded = analyze(&extractions, &resolution);
    let scan = recorded.unwired.clone().expect("the scan is recorded");
    assert_eq!(scan.paths, ["dead/a.py", "dead/b.py"]);
    let mut unrecorded = recorded.clone();
    unrecorded.unwired = None;

    let options = VizOptions {
        symbols: false,
        max_nodes: 100,
        title: "Unwired".to_string(),
    };
    let views: Vec<_> = [("recorded", recorded), ("unrecorded", unrecorded)]
        .into_iter()
        .map(|(tag, analysis)| {
            let dir = scratch_dir(tag);
            let store = Store::open(&dir.join("devmap.sqlite")).unwrap();
            store
                .save_generation_with_metadata(
                    &extractions,
                    &resolution,
                    &analysis,
                    GenerationWriteOpts::default(),
                    "deadbeef",
                )
                .unwrap();
            assert_eq!(
                store.latest_analysis().unwrap().unwrap().unwired.is_some(),
                tag == "recorded"
            );
            let payload = build_payload_from_store(&store, &options).unwrap();
            let mut graphml = Vec::new();
            export::export_graphml_from_store(&store, &mut graphml).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            (payload, String::from_utf8(graphml).unwrap())
        })
        .collect();
    assert_eq!(views[1], views[0]);
}
