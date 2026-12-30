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
    // bumps merged beside it in wave 2 brought the pin to v37, wave 3's
    // #373 (v38) and #353 (v39) to v39, and wave 4's #408 (v40) and #417
    // (v41) to v41.
    assert_eq!(CURRENT_SCHEMA_VERSION, 49);
    let (store, _, _, _) = build_fixture();
    let engine = StoreQueryEngine::new(&store);

    let report = engine
        .bloat(4000, None, None, None, false)
        .expect("bloat query succeeds");
    assert!(report.total_symbols > 0);
    assert_eq!(
        report.total_symbols,
        report.measured_symbols + report.unmeasured_symbols
    );
    assert!(
        !report.churn_computed,
        "in-memory store without repo root should report churn_computed: false"
    );
    assert!(!report.churn_unavailable_reason.is_empty());
    assert!(
        report
            .oversized_symbols
            .items
            .iter()
            .all(|s| s.kind != devmap_extract::model::SymbolKind::File),
        "SymbolKind::File must never appear in oversized_symbols"
    );
    assert!(
        report
            .oversized_symbols
            .items
            .iter()
            .any(|s| s.symbol_name == "mega_handler"
                && s.body_nodes.is_some()
                && s.bloat_score > 0.0),
        "mega_handler must be flagged as oversized: {:?}",
        report.oversized_symbols.items
    );
    assert!(
        report
            .god_files
            .items
            .iter()
            .any(|f| f.file_path == "src/bloat/god_module.py"
                && f.symbol_count >= 30
                && f.bloat_score > 0.0),
        "god_module.py must be flagged as a god file: {:?}",
        report.god_files.items
    );

    // Path prefix filtering narrows results and denominators to `src/bloat`.
    let scoped = engine
        .bloat(4000, None, None, Some("src/bloat"), false)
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
        .bloat(1, Some(1), Some(1), None, false)
        .expect("tight bloat query succeeds");
    assert!(tight.oversized_symbols.total > 0);
    assert_eq!(
        tight.oversized_symbols.shown + tight.oversized_symbols.hidden,
        tight.oversized_symbols.total
    );
}

#[test]
fn bloat_excludes_tests_by_default_includes_with_flag_and_ranks_by_coupling() {
    let mut big_body = String::from("def big_fn(x):\n    total = 0\n");
    for i in 0..45 {
        big_body.push_str(&format!("    if x > {i}:\n        total += x * {i} + 1\n"));
    }
    big_body.push_str("    return total\n");

    let extractions = vec![
        extract_file("src/static_mod.py", &big_body),
        extract_file("src/coupled_mod.py", &big_body),
        extract_file(
            "src/caller_a.py",
            "from src.coupled_mod import big_fn\n\ndef ca():\n    return big_fn(1)\n",
        ),
        extract_file(
            "src/caller_b.py",
            "from src.coupled_mod import big_fn\n\ndef cb():\n    return big_fn(2)\n",
        ),
        extract_file("tests/test_big.py", &big_body),
    ];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = analyze(&extractions, &resolution);

    let store = Store::open_in_memory().expect("open store");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");

    // Verify Store::latest_symbol_sizes itself excludes SymbolKind::File.
    let (sizes, _) = store.latest_symbol_sizes().expect("latest_symbol_sizes");
    assert!(sizes
        .iter()
        .all(|rec| rec.kind != devmap_extract::model::SymbolKind::File));

    let engine = StoreQueryEngine::new(&store);
    let default_report = engine
        .bloat(4000, None, None, None, false)
        .expect("default bloat");
    assert!(
        default_report
            .oversized_symbols
            .items
            .iter()
            .all(|s| !s.file_path.starts_with("tests/")),
        "test paths must be excluded by default: {:?}",
        default_report.oversized_symbols.items
    );
    assert_eq!(default_report.oversized_symbols.items.len(), 2);
    assert_eq!(
        default_report.oversized_symbols.items[0].file_path, "src/coupled_mod.py",
        "coupled symbol must outrank identical-size static symbol"
    );
    assert!(default_report.oversized_symbols.items[0].fan_in >= 2);
    assert!(
        default_report.oversized_symbols.items[0].bloat_score
            > default_report.oversized_symbols.items[1].bloat_score
    );

    let with_tests = engine
        .bloat(4000, None, None, None, true)
        .expect("bloat with include_tests");
    assert!(
        with_tests
            .oversized_symbols
            .items
            .iter()
            .any(|s| s.file_path == "tests/test_big.py"),
        "include_tests=true must include test paths"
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
fn bloat_and_graph_intel_surface_partial_corpus_caveats_on_precomputed_and_live_paths() {
    let (_, extractions, resolution, mut analysis) = build_fixture();
    analysis.status = devmap_analyze::model::AnalysisStatus::Partial {
        reason: "2 files failed to parse".to_string(),
    };

    // 1. Persisted store with precomputed intel (exercises bloat + precomputed graph_intel).
    let db = crate::testdir::create("bloat-partial").join("store.sqlite");
    let precomputed_store = Store::open(&db).expect("open precomputed store");
    precomputed_store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("persist partial generation");

    let gen_id = precomputed_store
        .latest_generation_id()
        .expect("gen id")
        .expect("persisted generation");
    assert!(
        precomputed_store
            .precomputed_intel_meta(gen_id)
            .expect("precomputed meta")
            .is_some(),
        "generation must start on the precomputed intel path"
    );

    let precomputed_engine = StoreQueryEngine::new(&precomputed_store);
    let bloat = precomputed_engine
        .bloat(8000, None, None, None, false)
        .expect("bloat on partial corpus");
    assert!(
        bloat
            .oversized_symbols
            .walk_incomplete
            .as_deref()
            .is_some_and(|s| s.contains("2 files failed to parse")),
        "bloat.oversized_symbols must carry corpus gap: {:?}",
        bloat.oversized_symbols.walk_incomplete
    );
    assert!(
        bloat
            .god_files
            .walk_incomplete
            .as_deref()
            .is_some_and(|s| s.contains("2 files failed to parse")),
        "bloat.god_files must carry corpus gap: {:?}",
        bloat.god_files.walk_incomplete
    );
    assert_eq!(
        bloat.completeness.honesty.caveats.len(),
        1,
        "top-level bloat completeness must deduplicate corpus gap across sections: {:?}",
        bloat.completeness.honesty
    );
    assert!(bloat
        .completeness
        .walk_incomplete
        .as_deref()
        .is_some_and(|s| s.contains("2 files failed to parse")));

    let intel_precomputed = precomputed_engine
        .graph_intel(8000, None, None)
        .expect("precomputed graph_intel on partial corpus");
    for (label, resp_walk) in [
        (
            "god_nodes",
            intel_precomputed.god_nodes.walk_incomplete.as_deref(),
        ),
        (
            "circular_imports",
            intel_precomputed
                .circular_imports
                .walk_incomplete
                .as_deref(),
        ),
        (
            "hotspots",
            intel_precomputed.hotspots.walk_incomplete.as_deref(),
        ),
    ] {
        assert!(
            resp_walk.is_some_and(|s| s.contains("2 files failed to parse")),
            "precomputed graph_intel.{label} must carry corpus gap: {resp_walk:?}"
        );
    }
    assert_eq!(
        intel_precomputed.completeness.honesty.caveats.len(),
        1,
        "precomputed graph_intel completeness must deduplicate corpus gap: {:?}",
        intel_precomputed.completeness.honesty
    );

    // 2. Delete generation_intel_meta so graph_intel exercises the live fallback path.
    {
        let conn = rusqlite::Connection::open(&db).expect("open sqlite for live path");
        conn.execute("DELETE FROM generation_intel_meta", [])
            .expect("delete generation_intel_meta");
    }
    assert!(
        precomputed_store
            .precomputed_intel_meta(gen_id)
            .expect("precomputed meta after delete")
            .is_none(),
        "live fallback path must be active after deleting generation_intel_meta"
    );
    let intel_live = precomputed_engine
        .graph_intel(8000, None, None)
        .expect("live graph_intel on partial corpus");
    for (label, resp_walk) in [
        ("god_nodes", intel_live.god_nodes.walk_incomplete.as_deref()),
        (
            "circular_imports",
            intel_live.circular_imports.walk_incomplete.as_deref(),
        ),
        ("hotspots", intel_live.hotspots.walk_incomplete.as_deref()),
    ] {
        assert!(
            resp_walk.is_some_and(|s| s.contains("2 files failed to parse")),
            "live graph_intel.{label} must carry corpus gap: {resp_walk:?}"
        );
    }
    assert_eq!(
        intel_live.completeness.honesty.caveats.len(),
        1,
        "live graph_intel completeness must deduplicate corpus gap: {:?}",
        intel_live.completeness.honesty
    );

    drop(precomputed_engine);
    drop(precomputed_store);
    let _ = std::fs::remove_file(&db);
}

#[test]
fn inline_rust_cfg_test_excluded_from_default_clones_and_bloat_but_restored_with_include_tests() {
    // Build a non-test Rust file containing:
    // 1) A small production function.
    // 2) Duplicate inline #[cfg(test)] functions with a duplicated compound block.
    // 3) An oversized inline #[cfg(test)] function exceeding the bloat threshold.
    let mut big_test_body =
        String::from("    fn oversized_inline_test(x: i32) -> i32 {\n        let mut total = x;\n");
    for i in 1..=80 {
        big_test_body.push_str(&format!(
            "        if total % {i} == 0 {{ total += {i}; }} else {{ total += 1; }}\n"
        ));
    }
    big_test_body.push_str("        total\n    }\n");

    let dup_body = r#"        let mut acc = x;
        for step in 0..8 {
            if step % 2 == 0 {
                let delta = step * 3 + 1;
                acc = acc.wrapping_add(delta);
                acc ^= delta << 1;
            } else {
                let delta = step * 5 + 2;
                acc = acc.wrapping_sub(delta);
                acc ^= delta >> 1;
            }
        }
        acc
"#;

    let rust_src = format!(
        r#"pub fn prod_ok(x: i32) -> i32 {{
    x + 1
}}

#[cfg(test)]
mod tests {{
    fn dup_inline_test_a(x: i32) -> i32 {{
{dup_body}    }}

    fn dup_inline_test_b(x: i32) -> i32 {{
{dup_body}    }}

{big_test_body}}}
"#
    );

    let extractions = vec![extract_file("src/lib.rs", &rust_src)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = analyze(&extractions, &resolution);

    let store = Store::open_in_memory().expect("open store");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");

    let engine = StoreQueryEngine::new(&store);

    // 1. Default clones (symbols and all/blocks) must exclude inline #[cfg(test)] duplicates.
    let default_clones = engine
        .clones_with_options(
            8000,
            &devmap_query::CloneQueryOptions {
                granularity: devmap_analyze::CloneGranularity::All,
                include_tests: false,
                ..Default::default()
            },
        )
        .expect("default clones");
    assert!(
        default_clones.groups.items.is_empty(),
        "inline #[cfg(test)] functions and blocks must be excluded from default clones: {:?}",
        default_clones.groups.items
    );

    // 2. include_tests=true must restore the inline #[cfg(test)] clone group(s).
    let with_test_clones = engine
        .clones_with_options(
            8000,
            &devmap_query::CloneQueryOptions {
                granularity: devmap_analyze::CloneGranularity::All,
                include_tests: true,
                ..Default::default()
            },
        )
        .expect("clones with include_tests");
    assert!(
        with_test_clones.groups.items.iter().any(|g| {
            g.members
                .iter()
                .any(|m| m.symbol_name == "dup_inline_test_a")
                && g.members
                    .iter()
                    .any(|m| m.symbol_name == "dup_inline_test_b")
        }),
        "include_tests=true must restore inline #[cfg(test)] clones: {:?}",
        with_test_clones.groups.items
    );

    // 3. Default bloat must exclude oversized_inline_test in src/lib.rs.
    let default_bloat = engine
        .bloat(4000, None, None, None, false)
        .expect("default bloat");
    assert!(
        default_bloat
            .oversized_symbols
            .items
            .iter()
            .all(|s| s.symbol_name != "oversized_inline_test"),
        "inline #[cfg(test)] oversized symbol must be excluded from default bloat: {:?}",
        default_bloat.oversized_symbols.items
    );

    // 4. include_tests=true must restore oversized_inline_test.
    let with_test_bloat = engine
        .bloat(4000, None, None, None, true)
        .expect("bloat with include_tests");
    assert!(
        with_test_bloat
            .oversized_symbols
            .items
            .iter()
            .any(|s| s.symbol_name == "oversized_inline_test"),
        "include_tests=true must restore oversized_inline_test: {:?}",
        with_test_bloat.oversized_symbols.items
    );
}
