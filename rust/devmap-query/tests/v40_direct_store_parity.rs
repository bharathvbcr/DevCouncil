//! Schema v40 direct-store parity, streaming byte-budget, and zero-decompression tests.
//!
//! Proves that:
//! 1. `semantic_snapshots_from_store`, `generate_manifest_from_store_inputs`, and
//!    `generate_code_graph_encodings_from_store_inputs` produce byte-equivalent output
//!    to the extraction-based paths across multi-language fixtures with routes,
//!    middleware, dynamic imports, entry roots, liveness exemptions, and dead symbols.
//! 2. `generate_code_graph_encodings_from_store_inputs_with_limit` enforces the byte
//!    budget both via the early lower-bound check (before reading source or git) and
//!    via the streaming `BudgetedJsonWriter`.
//! 3. After corrupting every `file_payloads.extraction_json` blob in a v40 store so
//!    `store.latest_extractions()` fails, `semantic_snapshots_from_store`,
//!    `StoreArtifactInputs::load`, `generate_manifest_from_store_inputs`,
//!    `generate_code_graph_encodings_from_store_inputs`, `write_consumer_artifacts_default`,
//!    `export_graphml_from_store`, and `render_html_from_store` all succeed with
//!    byte-identical output.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::model::{
    ExtractedMiddleware, ExtractedRoute, Extraction, MiddlewareScope, Span, WiringAnnotation,
    WiringKind,
};
use devmap_query::freshness::InventoryLimits;
use devmap_query::guides::HandWrittenGuides;
use devmap_query::viz::{render_html_from_store, VizOptions};
use devmap_query::{
    decode_compact, export, generate_code_graph_encodings,
    generate_code_graph_encodings_from_store_inputs,
    generate_code_graph_encodings_from_store_inputs_with_limit,
    generate_manifest_from_store_inputs, generate_manifest_with_edges_and_packages,
    semantic_snapshots, semantic_snapshots_from_store, write_consumer_artifacts_default,
    ConsumerArtifactRequest, FreshnessInfo, GuideRefreshMode, Request, StoreArtifactInputs,
};
use devmap_resolve::{ResolvedEdge, Resolver};
use devmap_store::{GenerationWriteOpts, Store};

fn scratch_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v40-parity-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn snap_req(path: &str, budget: u32) -> Request<String> {
    Request {
        query: path.to_string(),
        token_budget: budget,
        min_confidence: 0.0,
        max_depth: 1,
    }
}

struct ParityFixture {
    dir: PathBuf,
    root: PathBuf,
    db_path: PathBuf,
    store: Store,
    extractions: Vec<Extraction>,
    edges: Vec<ResolvedEdge>,
    analysis: devmap_analyze::AnalysisSummary,
    freshness: FreshnessInfo,
}

fn build_parity_fixture(label: &str) -> ParityFixture {
    let dir = scratch_dir(label);
    let root = dir.join("repo");
    std::fs::create_dir_all(root.join("core")).unwrap();
    std::fs::create_dir_all(root.join("api")).unwrap();
    std::fs::create_dir_all(root.join("web")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();

    let files: &[(&str, &str)] = &[
        (
            "core/entry.py",
            "from core.hub import shared\n\n\ndef main():\n    return shared()\n",
        ),
        (
            "core/hub.py",
            "def shared():\n    return 1\n\n\ndef unused_dead():\n    return 42\n",
        ),
        ("core/unwired.py", "def lonely_helper():\n    return 7\n"),
        (
            "api/server.js",
            "function authMiddleware(req, res, next) { next(); }\n\
             function listItems(req, res) {\n\
                 res.json({ id: 1, title: 'x' });\n\
             }\n\
             app.get('/api/items', authMiddleware, listItems);\n",
        ),
        (
            "web/client.ts",
            "export async function loadItems() {\n\
                 const res = await fetch('/api/items');\n\
                 return res.json();\n\
             }\n",
        ),
        (
            "tests/test_hub.py",
            "from core.hub import shared\n\n\ndef test_shared():\n    assert shared() == 1\n",
        ),
    ];

    let span0 = Span {
        start_byte: 0,
        end_byte: 10,
    };

    let mut extractions = Vec::new();
    for (rel, content) in files {
        std::fs::write(root.join(rel), content).unwrap();
        let mut ext = extract_file(rel, content);
        match *rel {
            "core/entry.py" => {
                ext.wiring.push(WiringAnnotation {
                    kind: WiringKind::ScriptEntry,
                    target_symbol: "core/entry.py::main".to_string(),
                    details: "if __name__ == '__main__'".to_string(),
                });
                ext.wiring.push(WiringAnnotation {
                    kind: WiringKind::DynamicImport,
                    target_symbol: "core/entry.py::main".to_string(),
                    details: "plugins.loader".to_string(),
                });
            }
            "api/server.js" => {
                ext.wiring.push(WiringAnnotation {
                    kind: WiringKind::FrameworkDecorator,
                    target_symbol: "api/server.js::listItems".to_string(),
                    details: "express.app".to_string(),
                });
                ext.routes.push(ExtractedRoute {
                    path_pattern: "/api/unhandled".to_string(),
                    http_method: "POST".to_string(),
                    handler_name: String::new(),
                    handler_inline: false,
                    framework: "express".to_string(),
                    span: span0.clone(),
                    middleware: Some(vec![ExtractedMiddleware {
                        name: "authMiddleware".to_string(),
                        qualifier: None,
                        expression: "authMiddleware".to_string(),
                        scope: MiddlewareScope::Route,
                        span: span0.clone(),
                    }]),
                });
            }
            "web/client.ts" => {
                ext.wiring.push(WiringAnnotation {
                    kind: WiringKind::AllowUnwired,
                    target_symbol: "web/client.ts".to_string(),
                    details: "bundle_entry".to_string(),
                });
            }
            _ => {}
        }
        extractions.push(ext);
    }

    // Keep extractions sorted by file_path to match store ordering.
    extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolved = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolved);

    let db_path = dir.join("map.db");
    let store = Store::open(&db_path).expect("store opens");
    let gen_id = store
        .save_generation_with_metadata(
            &extractions,
            &resolved,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
            "v40-parity-head",
        )
        .expect("save_generation_with_metadata succeeds");

    let freshness = FreshnessInfo::new("v40-parity-head".to_string(), gen_id, 0);

    ParityFixture {
        dir,
        root,
        db_path,
        store,
        extractions,
        edges: resolved.edges,
        analysis,
        freshness,
    }
}

#[test]
fn direct_store_snapshots_manifest_and_code_graph_match_extractions_byte_for_byte() {
    let fx = build_parity_fixture("byte-parity");
    let root_str = fx.root.to_string_lossy().to_string();

    // 1. Semantic snapshots: all files + single file.
    let snap_all_ext = semantic_snapshots(&fx.extractions, snap_req("", 4000));
    let snap_all_store = semantic_snapshots_from_store(&fx.store, snap_req("", 4000))
        .expect("semantic_snapshots_from_store all");
    assert_eq!(
        serde_json::to_string(&snap_all_ext).unwrap(),
        serde_json::to_string(&snap_all_store).unwrap(),
        "semantic_snapshots_from_store (all files) must match extraction-based output"
    );

    let snap_one_ext = semantic_snapshots(&fx.extractions, snap_req("core/hub.py", 4000));
    let snap_one_store = semantic_snapshots_from_store(&fx.store, snap_req("core/hub.py", 4000))
        .expect("semantic_snapshots_from_store single file");
    assert_eq!(
        serde_json::to_string(&snap_one_ext).unwrap(),
        serde_json::to_string(&snap_one_store).unwrap(),
        "semantic_snapshots_from_store (single file) must match extraction-based output"
    );

    // 2. Manifest: extraction path vs direct-store StoreArtifactInputs path.
    let inputs = StoreArtifactInputs::load(&fx.store).expect("StoreArtifactInputs::load succeeds");
    let (_, manifest_ext_json) = generate_manifest_with_edges_and_packages(
        &fx.extractions,
        &fx.analysis,
        fx.freshness.clone(),
        &fx.edges,
        Some(&fx.root),
        None,
        Some(&inputs.package_manifests),
    );
    let (_, manifest_store_json) =
        generate_manifest_from_store_inputs(&inputs, fx.freshness.clone(), Some(&fx.root), None);
    assert_eq!(
        manifest_ext_json, manifest_store_json,
        "generate_manifest_from_store_inputs must be byte-identical to extraction-based manifest"
    );

    // 3. Code graph (verbose + compact): extraction path vs direct-store path.
    // Pass `inputs.edges` (the stored edges) just as the legacy `store.latest_extractions()` +
    // `store.latest_edges()` path did, so `resolution_source` matches ("stored").
    let (cg_ext_verbose, cg_ext_compact) = generate_code_graph_encodings(
        &fx.extractions,
        &fx.analysis,
        &inputs.edges,
        &fx.freshness,
        Some(&root_str),
        true,
    )
    .expect("extraction-based code_graph succeeds");
    let (cg_store_verbose, cg_store_compact) = generate_code_graph_encodings_from_store_inputs(
        &inputs,
        &fx.freshness,
        Some(&root_str),
        true,
        None,
    )
    .expect("direct-store code_graph succeeds");
    assert_eq!(
        cg_ext_verbose, cg_store_verbose,
        "direct-store verbose code_graph.json must be byte-identical to extraction-based output"
    );
    assert_eq!(
        cg_ext_compact, cg_store_compact,
        "direct-store compact code_graph.compact.json must be byte-identical to extraction-based output"
    );

    // Compact decode round-trip matches verbose graph's core fields.
    let compact_val: serde_json::Value =
        serde_json::from_str(cg_store_compact.as_deref().unwrap()).unwrap();
    let decoded = decode_compact(&compact_val).expect("decode_compact succeeds");
    let verbose_val: serde_json::Value = serde_json::from_str(&cg_store_verbose).unwrap();
    assert_eq!(decoded["nodes"], verbose_val["nodes"]);
    assert_eq!(decoded["edges"], verbose_val["edges"]);

    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[test]
fn streaming_code_graph_writer_enforces_early_lower_bound_and_mid_stream_budget() {
    let fx = build_parity_fixture("streaming-budget");
    let root_str = fx.root.to_string_lossy().to_string();
    let inputs = StoreArtifactInputs::load(&fx.store).unwrap();

    let (full_json, _) = generate_code_graph_encodings_from_store_inputs(
        &inputs,
        &fx.freshness,
        Some(&root_str),
        false,
        None,
    )
    .unwrap();
    let full_len = full_json.len() as u64;
    assert!(full_len > 500, "expected non-trivial full code_graph.json");

    // 1. Tiny limit triggers early lower-bound refusal before reading source/git.
    let (early_stub, early_compact) = generate_code_graph_encodings_from_store_inputs_with_limit(
        &inputs,
        &fx.freshness,
        Some(&root_str),
        true,
        None,
        64,
    )
    .expect("early lower-bound refusal returns a valid stub");
    assert!(
        early_compact.is_none(),
        "omitted graph emits no compact encoding"
    );
    let early_val: serde_json::Value = serde_json::from_str(&early_stub).unwrap();
    assert_eq!(
        early_val["meta"]["graph_export_stub"],
        serde_json::Value::Bool(true)
    );
    assert_eq!(
        early_val["meta"]["graph_export_limit_bytes"],
        serde_json::json!(64)
    );

    // 2. Limit just below full_len (but above early lower bound) triggers BudgetedJsonWriter overflow.
    let mid_limit = full_len.saturating_sub(16);
    let (mid_stub, mid_compact) = generate_code_graph_encodings_from_store_inputs_with_limit(
        &inputs,
        &fx.freshness,
        Some(&root_str),
        true,
        None,
        mid_limit,
    )
    .expect("mid-stream budget overflow returns a valid stub");
    assert!(mid_compact.is_none());
    let mid_val: serde_json::Value = serde_json::from_str(&mid_stub).unwrap();
    assert_eq!(
        mid_val["meta"]["graph_export_stub"],
        serde_json::Value::Bool(true)
    );
    assert_eq!(
        mid_val["meta"]["graph_export_limit_bytes"],
        serde_json::json!(mid_limit)
    );

    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[test]
fn v40_artifacts_snapshots_export_and_html_never_decompress_extraction_json() {
    let fx = build_parity_fixture("zero-decompress-e2e");
    let root_str = fx.root.to_string_lossy().to_string();

    // Capture baseline outputs before corrupting extraction_json.
    let baseline_snapshots = semantic_snapshots_from_store(&fx.store, snap_req("", 4000)).unwrap();
    let baseline_inputs = StoreArtifactInputs::load(&fx.store).unwrap();
    let (_, baseline_manifest) = generate_manifest_from_store_inputs(
        &baseline_inputs,
        fx.freshness.clone(),
        Some(&fx.root),
        None,
    );
    let (baseline_cg, baseline_compact) = generate_code_graph_encodings_from_store_inputs(
        &baseline_inputs,
        &fx.freshness,
        Some(&root_str),
        true,
        None,
    )
    .unwrap();

    let mut baseline_graphml = Vec::new();
    export::export_graphml_from_store(&fx.store, &mut baseline_graphml).unwrap();
    let baseline_html = render_html_from_store(&fx.store, &VizOptions::default())
        .expect("baseline render_html_from_store");

    drop(fx.store);

    // Corrupt every extraction_json blob so any decompression fails immediately.
    {
        let conn = rusqlite::Connection::open(&fx.db_path).unwrap();
        let rows = conn
            .execute("UPDATE file_payloads SET extraction_json = X'DEADBEEF'", [])
            .unwrap();
        assert_eq!(rows, fx.extractions.len());
    }

    let store = Store::open(&fx.db_path).expect("v40 store opens with corrupted extraction_json");
    assert!(
        store.latest_extractions().is_err(),
        "sanity check: latest_extractions() must fail when extraction_json is corrupted"
    );

    // 1. semantic_snapshots_from_store
    let after_snapshots = semantic_snapshots_from_store(&store, snap_req("", 4000))
        .expect("semantic_snapshots_from_store must not decompress extraction_json");
    assert_eq!(
        serde_json::to_string(&after_snapshots).unwrap(),
        serde_json::to_string(&baseline_snapshots).unwrap()
    );

    // 2. StoreArtifactInputs + manifest + code_graph
    let after_inputs = StoreArtifactInputs::load(&store)
        .expect("StoreArtifactInputs::load must not decompress extraction_json");
    let (_, after_manifest) = generate_manifest_from_store_inputs(
        &after_inputs,
        fx.freshness.clone(),
        Some(&fx.root),
        None,
    );
    assert_eq!(after_manifest, baseline_manifest);

    let (after_cg, after_compact) = generate_code_graph_encodings_from_store_inputs(
        &after_inputs,
        &fx.freshness,
        Some(&root_str),
        true,
        None,
    )
    .expect("generate_code_graph_encodings_from_store_inputs must not decompress");
    assert_eq!(after_cg, baseline_cg);
    assert_eq!(after_compact, baseline_compact);

    // 3. write_consumer_artifacts_default (writes guides, repo_map.json, code_graph.json, compact)
    let out_dir = fx.dir.join("out_artifacts");
    std::fs::create_dir_all(&out_dir).unwrap();
    let manifest_out = out_dir.join("repo_map.json");
    let graph_out = out_dir.join("code_graph.json");
    let compact_out = out_dir.join("code_graph.compact.json");
    let req = ConsumerArtifactRequest {
        path: &fx.root,
        db: &fx.db_path,
        output: &manifest_out,
        graph_output: &graph_out,
        compact_graph_output: Some(&compact_out),
        include_code_graph: true,
        force: true,
        supplied_stamps: None,
        inventory: InventoryLimits::default(),
        guides: GuideRefreshMode::Explicit(HandWrittenGuides::Preserve),
        cancel: None,
        build_cancel: None,
    };
    let outcome = write_consumer_artifacts_default(&store, req)
        .expect("write_consumer_artifacts_default must not decompress extraction_json");
    assert!(outcome.output.is_file());
    assert!(outcome.graph_output.as_ref().unwrap().is_file());
    assert!(outcome.compact_graph_output.as_ref().unwrap().is_file());

    // 4. export_graphml_from_store (exercises compute_store_file_flags)
    let mut after_graphml = Vec::new();
    export::export_graphml_from_store(&store, &mut after_graphml)
        .expect("export_graphml_from_store must not decompress extraction_json");
    assert_eq!(after_graphml, baseline_graphml);

    // 5. render_html_from_store (exercises compute_store_file_flags)
    let after_html = render_html_from_store(&store, &VizOptions::default())
        .expect("render_html_from_store must not decompress extraction_json");
    assert_eq!(after_html, baseline_html);

    let _ = std::fs::remove_dir_all(&fx.dir);
}
