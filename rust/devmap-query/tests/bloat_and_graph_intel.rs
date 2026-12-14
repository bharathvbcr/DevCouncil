//! Store-backed bloat diagnostics and interactive graph intelligence parity
//! with `code_graph.json` on schema v30 stores.

#![cfg(feature = "parse")]

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_query::{build_code_graph_value, FreshnessInfo, GraphIntelKind, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{Store, CURRENT_SCHEMA_VERSION};

fn build_fixture() -> (
    Store,
    Vec<devmap_extract::model::Extraction>,
    devmap_resolve::model::ResolutionResult,
    devmap_analyze::model::AnalysisSummary,
) {
    // Build a large Python function (> 150 AST body_nodes) and a file with
    // enough functions to trigger bloat diagnostics, plus a hub and a genuine
    // import cycle alongside barrel files that must be excluded.
    let mut big_body = String::from("def mega_handler(x):\n    total = 0\n");
    for i in 0..45 {
        big_body.push_str(&format!("    if x > {i}:\n        total += x * {i} + 1\n"));
    }
    big_body.push_str("    return total\n");

    let mut god_file_src = String::new();
    for i in 0..32 {
        god_file_src.push_str(&format!("def exported_{i}(v):\n    return v + {i}\n\n"));
    }

    let extractions = vec![
        extract_file("src/bloat/mega.py", &big_body),
        extract_file("src/bloat/god_module.py", &god_file_src),
        extract_file(
            "src/core/hub.py",
            "def shared():\n    return 1\n\ndef also():\n    return 2\n",
        ),
        extract_file(
            "src/app/one.py",
            "from src.core.hub import shared\n\ndef one():\n    return shared() + shared()\n",
        ),
        extract_file(
            "src/app/two.py",
            "from src.core.hub import shared\n\ndef two():\n    return shared()\n",
        ),
        extract_file(
            "src/cyc/a.py",
            "from src.cyc.b import bee\n\ndef ay():\n    return bee()\n",
        ),
        extract_file(
            "src/cyc/b.py",
            "from src.cyc.a import ay\n\ndef bee():\n    return 1\n",
        ),
        extract_file(
            "src/barrel/__init__.py",
            "from src.barrel.sub import helper\n",
        ),
        extract_file(
            "src/barrel/sub.py",
            "from src.barrel import helper\n\ndef helper():\n    return 1\n",
        ),
    ];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = analyze(&extractions, &resolution);

    let store = Store::open_in_memory().expect("open store");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");

    (store, extractions, resolution, analysis)
}

#[test]
fn bloat_query_reads_v30_payload_nodes_with_denominators_and_path_scoping() {
    // `payload_nodes.body_nodes` arrived in v30 (#304); the store schema
    // bumps merged beside it in wave 2 brought the pin to v37, and wave 3's
    // #373 (v38) and #353 (v39) to v39.
    assert_eq!(CURRENT_SCHEMA_VERSION, 39);
    let (store, _, _, _) = build_fixture();
    let engine = StoreQueryEngine::new(&store);

    let report = engine
        .bloat(4000, None, None, None)
        .expect("bloat query succeeds");
    assert!(report.total_symbols > 0);
    assert_eq!(
        report.total_symbols,
        report.measured_symbols + report.unmeasured_symbols
    );
    assert!(
        report
            .oversized_symbols
            .items
            .iter()
            .any(|s| s.symbol_name == "mega_handler" && s.body_nodes.is_some()),
        "mega_handler must be flagged as oversized: {:?}",
        report.oversized_symbols.items
    );
    assert!(
        report
            .god_files
            .items
            .iter()
            .any(|f| f.file_path == "src/bloat/god_module.py" && f.symbol_count >= 30),
        "god_module.py must be flagged as a god file: {:?}",
        report.god_files.items
    );

    // Path prefix filtering narrows results and denominators to `src/bloat`.
    let scoped = engine
        .bloat(4000, None, None, Some("src/bloat"))
        .expect("scoped bloat query succeeds");
    assert_eq!(scoped.total_files, 2);
    assert!(scoped
        .oversized_symbols
        .items
        .iter()
        .all(|s| s.file_path.starts_with("src/bloat/")));
    assert!(scoped
        .god_files
        .items
        .iter()
        .all(|f| f.file_path.starts_with("src/bloat/")));

    // Tiny budget reports deterministic truncation metadata.
    let tight = engine
        .bloat(1, Some(1), Some(1), None)
        .expect("tight bloat query succeeds");
    assert!(tight.oversized_symbols.total > 0);
    assert_eq!(
        tight.oversized_symbols.shown + tight.oversized_symbols.hidden,
        tight.oversized_symbols.total
    );
}

#[test]
fn interactive_graph_intel_matches_code_graph_json_rankings() {
    let (store, extractions, resolution, analysis) = build_fixture();
    let engine = StoreQueryEngine::new(&store);

    let graph = build_code_graph_value(
        &extractions,
        &analysis,
        &resolution.edges,
        &FreshnessInfo::new("head".into(), 1, 0),
        None,
    )
    .expect("build code_graph.json");

    let interactive = engine
        .graph_intel(16_000, None, None)
        .expect("interactive graph_intel");

    // Top god nodes and circular imports must match code_graph.json exactly.
    let expected_gods: Vec<devmap_analyze::GodNode> =
        serde_json::from_value(graph["meta"]["god_nodes"].clone()).expect("god_nodes json");
    let interactive_gods_top: Vec<devmap_analyze::GodNode> = interactive
        .god_nodes
        .items
        .iter()
        .take(devmap_analyze::GOD_NODE_CAP)
        .cloned()
        .collect();
    assert_eq!(interactive_gods_top, expected_gods);

    let expected_cycles: Vec<devmap_analyze::ImportCycle> =
        serde_json::from_value(graph["meta"]["circular_imports"].clone())
            .expect("circular_imports json");
    assert_eq!(interactive.circular_imports.items, expected_cycles);
    assert_eq!(interactive.circular_imports.items.len(), 1);
    assert_eq!(
        interactive.circular_imports.items[0].nodes,
        vec!["src/cyc/a.py", "src/cyc/b.py"]
    );

    // No repo root recorded -> hotspots_computed is false with explicit reason.
    assert!(!interactive.hotspots_computed);
    assert!(!interactive.hotspots_unavailable_reason.is_empty());

    // Kind filtering + path scoping work deterministically.
    let scoped_gods = engine
        .graph_intel(4000, Some(GraphIntelKind::GodNodes), Some("src/core"))
        .expect("scoped god nodes");
    assert!(scoped_gods
        .god_nodes
        .items
        .iter()
        .all(|n| n.path.starts_with("src/core/")));
    assert!(scoped_gods.circular_imports.items.is_empty());
    assert!(scoped_gods.hotspots.items.is_empty());
}

#[test]
fn unified_diagnostics_includes_live_bloat_and_wave2_filters() {
    let (store, _extractions, _resolution, _analysis) = build_fixture();
    let engine = StoreQueryEngine::new(&store);

    let report = engine
        .diagnostics_with_options(
            8000,
            &devmap_query::DiagnosticsOptions {
                include_churn: false,
                bloat_min_nodes: Some(1),
                bloat_min_bytes: Some(1),
                ..devmap_query::DiagnosticsOptions::default()
            },
        )
        .expect("diagnostics_with_options");
    assert_eq!(report.generation_id, Some(1));
    assert!(report.bloat.total_symbols > 0);
    assert!(
        !report.bloat.oversized_symbols.items.is_empty(),
        "bloat section should populate oversized_symbols with min_nodes=1, min_bytes=1"
    );
    assert_eq!(report.graph_intel.circular_imports.len(), 1);
    assert!(!report.graph_intel.hotspots_computed);

    // Multi-path scoping narrows bloat, graph_intel, and unwired cleanly.
    let paths = vec!["src/core".to_string(), "src/cyc/a.py".to_string()];
    let scoped = engine
        .diagnostics_with_options(
            8000,
            &devmap_query::DiagnosticsOptions {
                paths: &paths,
                include_churn: false,
                bloat_min_nodes: Some(1),
                bloat_min_bytes: Some(1),
                ..devmap_query::DiagnosticsOptions::default()
            },
        )
        .expect("scoped diagnostics_with_options");
    assert_eq!(scoped.scoped_paths, vec!["src/core", "src/cyc/a.py"]);
    assert!(scoped
        .bloat
        .oversized_symbols
        .items
        .iter()
        .all(|s| s.file_path.starts_with("src/core/") || s.file_path == "src/cyc/a.py"));
    assert!(scoped
        .dead
        .items
        .iter()
        .all(|d| d.file_path.starts_with("src/core/") || d.file_path == "src/cyc/a.py"));
}
