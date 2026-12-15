//! End-to-end tests for package-anchored subsystems, store-backed package
//! ownership/dependent queries without `repo_root`, unowned file directory
//! fallback, and deterministic `repo_map.json` output.

use devmap_analyze::analyze_with_packages;
use devmap_extract::{collect_project_manifests, collect_sources, PackageManifestSet};
use devmap_query::{generate_manifest_with_edges_and_packages, FreshnessInfo, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use serde_json::Value;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn scratch_repo(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "devmap-pkg-subsystems-{name}-{}-{stamp}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &std::path::Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(full, content).unwrap();
}

#[test]
fn mixed_workspace_anchors_subsystems_and_serves_store_queries_without_repo_root() {
    let repo = scratch_repo("mixed");

    // Root Cargo workspace + 2 member crates (with nested subdirs inside alpha)
    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\"]\n",
    );
    write(
        &repo,
        "crates/alpha/Cargo.toml",
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "crates/alpha/src/lib.rs",
        "pub mod deep;\npub fn root_fn() -> i32 { deep::nested::leaf_fn() }\n",
    );
    write(
        &repo,
        "crates/alpha/src/deep/nested.rs",
        "pub fn leaf_fn() -> i32 { 7 }\n",
    );
    write(
        &repo,
        "crates/beta/Cargo.toml",
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nalpha = { path = \"../alpha\" }\n",
    );
    write(
        &repo,
        "crates/beta/src/main.rs",
        "fn main() { let _ = alpha::root_fn(); }\n",
    );

    // Go module in a separate top-level tree
    write(
        &repo,
        "services/go_api/go.mod",
        "module example.com/go_api\n\ngo 1.22\n",
    );
    write(
        &repo,
        "services/go_api/cmd/server/main.go",
        "package main\nfunc main() {}\n",
    );
    write(
        &repo,
        "services/go_api/internal/handler/http.go",
        "package handler\nfunc Handle() int { return 200 }\n",
    );

    // Unowned Python script outside any declared package
    write(
        &repo,
        "scripts/helper.py",
        "def run_helper():\n    return 1\n",
    );

    let manifests = collect_project_manifests(&repo).unwrap();
    let pkg_set = PackageManifestSet::from_project_manifests(&manifests);
    let sources = collect_sources(&repo).unwrap();
    let extractions: Vec<_> = sources
        .iter()
        .map(|(rel_path, content)| devmap_extract::extract_file(rel_path, content))
        .collect();

    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze_with_packages(
        &extractions,
        &resolution,
        Default::default(),
        Some(&pkg_set),
    );

    // Persist with repo_root: None to prove StoreQueryEngine reads purely from SQLite.
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: None,
                package_manifests: Some(pkg_set.clone()),
                ..Default::default()
            },
        )
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let owner = engine
        .package_for_file("crates/alpha/src/deep/nested.rs")
        .unwrap()
        .expect("nested file under crates/alpha must resolve to alpha package");
    assert_eq!(owner.package_id, "rust:crates/alpha");
    assert_eq!(owner.root_dir, "crates/alpha");

    let go_owner = engine
        .package_for_file("services/go_api/internal/handler/http.go")
        .unwrap()
        .expect("nested Go file must resolve to go_api module");
    assert_eq!(go_owner.package_id, "go:services/go_api");

    assert!(
        engine
            .package_for_file("scripts/helper.py")
            .unwrap()
            .is_none(),
        "unowned file should have no declared package owner"
    );

    let dependents = engine.package_dependents("rust:crates/alpha").unwrap();
    assert_eq!(dependents.len(), 1);
    assert_eq!(dependents[0].package_id, "rust:crates/beta");

    // Generate manifest twice from persisted store data (no repo_root needed for packages).
    let stored_pkgs = store.latest_package_manifests().unwrap();
    let fresh = FreshnessInfo::new("abc123".into(), 1, 0);
    let (_, json1) = generate_manifest_with_edges_and_packages(
        &extractions,
        &analysis,
        fresh.clone(),
        &resolution.edges,
        None,
        None,
        Some(&stored_pkgs),
    );
    let (_, json2) = generate_manifest_with_edges_and_packages(
        &extractions,
        &analysis,
        fresh,
        &resolution.edges,
        None,
        None,
        Some(&stored_pkgs),
    );
    assert_eq!(json1, json2, "consecutive renders must be byte-identical");

    let doc: Value = serde_json::from_str(&json1).unwrap();
    let subsystems = doc["subsystems"].as_array().unwrap();
    let areas: Vec<&str> = subsystems
        .iter()
        .filter_map(|s| s["area"].as_str())
        .collect();

    assert!(
        areas.contains(&"crates/alpha"),
        "crates/alpha must appear as a single package subsystem: {areas:?}"
    );
    assert!(
        areas.contains(&"crates/beta"),
        "crates/beta must appear as a single package subsystem: {areas:?}"
    );
    assert!(
        areas.contains(&"services/go_api"),
        "services/go_api must appear as a single package subsystem: {areas:?}"
    );
    assert!(
        areas.contains(&"scripts"),
        "unowned scripts/helper.py must fall back to directory area `scripts`: {areas:?}"
    );
    // Neither package may be fragmented into leaf subdirectories.
    assert!(
        !areas.iter().any(|a| a.starts_with("crates/alpha/")),
        "crates/alpha must not be split into leaf subdirs: {areas:?}"
    );
    assert!(
        !areas.iter().any(|a| a.starts_with("services/go_api/")),
        "services/go_api must not be split into leaf subdirs: {areas:?}"
    );

    // Check package metadata on beta references alpha as internal dependency.
    let beta_sub = subsystems
        .iter()
        .find(|s| s["area"].as_str() == Some("crates/beta"))
        .unwrap();
    assert_eq!(beta_sub["package"]["package_id"], "rust:crates/beta");
    let beta_deps: Vec<&str> = beta_sub["package"]["internal_dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        beta_deps.contains(&"crates/alpha"),
        "beta should list crates/alpha as internal dependency: {beta_deps:?}"
    );

    let _ = std::fs::remove_dir_all(&repo);
}
