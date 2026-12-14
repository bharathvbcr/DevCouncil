//! Cross-surface parity, grounded subsystem summaries, and determinism for
//! the `devmap-analyze` architecture pass.

#![cfg(feature = "parse")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_query::code_graph::generate_code_graph_json;
use devmap_query::map_preview::build_preview_payload;
use devmap_query::{generate_manifest_with_edges, FreshnessInfo};
use devmap_resolve::Resolver;
use serde_json::Value;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "devmap_{prefix}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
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

fn build_fixture_repo() -> (TempDir, Vec<devmap_extract::model::Extraction>) {
    let dir = TempDir::new("arch_parity");
    let root = dir.path();

    // 1. Entry crate with Cargo.toml description, calling orchestration.
    let cli_dir = root.join("crates/app_cli/src");
    fs::create_dir_all(&cli_dir).unwrap();
    fs::write(
        root.join("crates/app_cli/Cargo.toml"),
        "[package]\nname = \"app_cli\"\nversion = \"0.1.0\"\ndescription = \"CLI entry point for the fixture application\"\n",
    )
    .unwrap();
    let cli_main =
        "use app_orch::orchestrate;\n\npub fn main() {\n    cli_a();\n    orchestrate();\n}\n";
    let cli_a = "pub fn cli_a() { cli_b(); }\n";
    let cli_b = "pub fn cli_b() { cli_a(); }\n";
    fs::write(cli_dir.join("main.rs"), cli_main).unwrap();
    fs::write(cli_dir.join("a.rs"), cli_a).unwrap();
    fs::write(cli_dir.join("b.rs"), cli_b).unwrap();

    // 2. Orchestration crate with module docstring (no Cargo.toml description), calling foundation.
    let orch_dir = root.join("crates/app_orch/src");
    fs::create_dir_all(&orch_dir).unwrap();
    fs::write(
        root.join("crates/app_orch/Cargo.toml"),
        "[package]\nname = \"app_orch\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let orch_lib = "//! Coordinates [workflow](https://example.com) pipelines across domains.\n//! Second sentence ignored.\n\nuse app_core::core_util;\n\npub fn orchestrate() {\n    orch_a();\n    core_util();\n}\n";
    let orch_a = "pub fn orch_a() { orch_b(); }\n";
    let orch_b = "pub fn orch_b() { orch_a(); }\n";
    fs::write(orch_dir.join("lib.rs"), orch_lib).unwrap();
    fs::write(orch_dir.join("a.rs"), orch_a).unwrap();
    fs::write(orch_dir.join("b.rs"), orch_b).unwrap();

    // 3. Foundation crate with neither Cargo.toml description nor module docstring.
    let core_dir = root.join("crates/app_core/src");
    fs::create_dir_all(&core_dir).unwrap();
    fs::write(
        root.join("crates/app_core/Cargo.toml"),
        "[package]\nname = \"app_core\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let core_lib = "pub fn core_util() -> i32 {\n    core_a()\n}\n";
    let core_a = "pub fn core_a() -> i32 { core_b() }\n";
    let core_b = "pub fn core_b() -> i32 { 42 }\n";
    fs::write(core_dir.join("lib.rs"), core_lib).unwrap();
    fs::write(core_dir.join("a.rs"), core_a).unwrap();
    fs::write(core_dir.join("b.rs"), core_b).unwrap();

    let extractions = vec![
        extract_file("crates/app_cli/src/main.rs", cli_main),
        extract_file("crates/app_cli/src/a.rs", cli_a),
        extract_file("crates/app_cli/src/b.rs", cli_b),
        extract_file("crates/app_orch/src/lib.rs", orch_lib),
        extract_file("crates/app_orch/src/a.rs", orch_a),
        extract_file("crates/app_orch/src/b.rs", orch_b),
        extract_file("crates/app_core/src/lib.rs", core_lib),
        extract_file("crates/app_core/src/a.rs", core_a),
        extract_file("crates/app_core/src/b.rs", core_b),
    ];
    (dir, extractions)
}

#[test]
fn repo_map_code_graph_and_preview_agree_on_architecture_and_summaries() {
    let (dir, extractions) = build_fixture_repo();
    let root_str = dir.path().to_str().unwrap();

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    assert!(
        analysis.architecture.computed,
        "analyze() must compute ArchitectureSummary"
    );

    let freshness = FreshnessInfo::new("deadbeef".into(), 1, 0);
    let (_, map_json_1) = generate_manifest_with_edges(
        &extractions,
        &analysis,
        freshness.clone(),
        &resolution.edges,
        Some(dir.path()),
    );
    let (_, map_json_2) = generate_manifest_with_edges(
        &extractions,
        &analysis,
        freshness.clone(),
        &resolution.edges,
        Some(dir.path()),
    );
    assert_eq!(
        map_json_1, map_json_2,
        "repo_map.json must be byte-identical across repeated builds"
    );

    let graph_json_1 = generate_code_graph_json(
        &extractions,
        &analysis,
        &resolution.edges,
        &freshness,
        Some(root_str),
    )
    .unwrap();
    let graph_json_2 = generate_code_graph_json(
        &extractions,
        &analysis,
        &resolution.edges,
        &freshness,
        Some(root_str),
    )
    .unwrap();
    assert_eq!(
        graph_json_1, graph_json_2,
        "code_graph.json must be byte-identical across repeated builds"
    );

    let repo_map: Value = serde_json::from_str(&map_json_1).unwrap();
    let code_graph: Value = serde_json::from_str(&graph_json_1).unwrap();
    let preview = build_preview_payload(&repo_map);

    let rm_subs = repo_map["subsystems"].as_array().expect("subsystems array");
    assert_eq!(rm_subs.len(), 3, "expected 3 subsystems: {rm_subs:?}");

    let cg_subs: BTreeMap<&str, &Value> = code_graph["meta"]["architecture"]["subsystems"]
        .as_array()
        .expect("code_graph meta.architecture.subsystems")
        .iter()
        .map(|s| (s["area"].as_str().unwrap(), s))
        .collect();

    let preview_subs: BTreeMap<&str, &Value> = preview["subsystems"]
        .as_array()
        .expect("preview subsystems")
        .iter()
        .map(|s| (s["area"].as_str().unwrap(), s))
        .collect();

    let preview_nodes: BTreeMap<&str, &Value> = preview["nodes"]
        .as_array()
        .expect("preview nodes")
        .iter()
        .map(|n| (n["id"].as_str().unwrap(), n))
        .collect();

    // Cross-surface parity: repo_map, code_graph, and map_preview agree identically.
    for rm_sub in rm_subs {
        let area = rm_sub["area"].as_str().unwrap();
        let cg_sub = cg_subs
            .get(area)
            .unwrap_or_else(|| panic!("missing {area} in code_graph"));
        let pv_sub = preview_subs
            .get(area)
            .unwrap_or_else(|| panic!("missing {area} in map_preview subsystems"));
        let pv_node = preview_nodes
            .get(area)
            .unwrap_or_else(|| panic!("missing {area} in map_preview nodes"));

        for field in ["layer", "topological_depth", "in_cycle"] {
            assert_eq!(
                rm_sub[field], cg_sub[field],
                "repo_map vs code_graph mismatch on {area}.{field}"
            );
        }
        // repo_map's role buckets come from the manifest's multi-signal
        // classifier (main's #296) and code_graph's from the devmap-analyze
        // architecture pass (#299), so their role vocabularies differ; only
        // the preview, built from repo_map, must agree with it on counts.
        for field in ["layer", "topological_depth", "in_cycle", "role_file_counts"] {
            assert_eq!(
                rm_sub[field], pv_sub[field],
                "repo_map vs map_preview.subsystems mismatch on {area}.{field}"
            );
        }
        for field in ["layer", "topological_depth", "in_cycle"] {
            assert_eq!(
                rm_sub[field], pv_node[field],
                "repo_map vs map_preview.nodes mismatch on {area}.{field}"
            );
        }
    }

    let by_area: BTreeMap<&str, &Value> = rm_subs
        .iter()
        .map(|s| (s["area"].as_str().unwrap(), s))
        .collect();

    // Grounded summaries:
    // 1. Cargo.toml description surfaced for app_cli.
    let cli = by_area["crates/app_cli/src"];
    let cli_summary = cli["summary"].as_str().unwrap();
    assert!(
        cli_summary.contains("CLI entry point for the fixture application"),
        "expected Cargo.toml description in cli summary: {cli_summary}"
    );
    assert!(
        cli_summary.starts_with("crates/app_cli/src: entry layer, "),
        "expected the entry layer clause after the area prefix in cli summary: {cli_summary}"
    );

    // 2. Module docstring (markdown link stripped, first sentence only) surfaced for app_orch.
    let orch = by_area["crates/app_orch/src"];
    let orch_summary = orch["summary"].as_str().unwrap();
    assert!(
        orch_summary.contains("Coordinates workflow pipelines across domains."),
        "expected normalized module docstring in orch summary: {orch_summary}"
    );
    assert!(
        !orch_summary.contains("Second sentence"),
        "must only include first sentence: {orch_summary}"
    );
    assert!(
        !orch_summary.contains("https://example.com"),
        "must strip markdown links: {orch_summary}"
    );

    // 3. Undocumented subsystem falls back strictly to structural facts.
    let core = by_area["crates/app_core/src"];
    let core_summary = core["summary"].as_str().unwrap();
    assert!(
        core_summary.starts_with("crates/app_core/src: foundation layer, 3 files, rust"),
        "undocumented subsystem must use grounded structural summary: {core_summary}"
    );
    assert!(
        core_summary.contains("exports: "),
        "expected key exports in core summary: {core_summary}"
    );
}
