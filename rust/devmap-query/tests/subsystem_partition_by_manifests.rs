//! Deterministic subsystem partitioning by build manifests, Go packages, and
//! directory rollups.

#![cfg(feature = "parse")]

use std::collections::BTreeSet;
use std::path::PathBuf;

use devmap_analyze::model::{AnalysisStatus, AnalysisSummary, CommunityReport};
use devmap_extract::extract_file;
use devmap_query::manifest::{generate_lean_manifest_json, generate_manifest_with_edges};
use devmap_query::model::{Budget, FreshnessInfo};
use devmap_resolve::Resolver;
use serde_json::Value;

fn scratch_repo(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-partition-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &std::path::Path, rel: &str, contents: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(full, contents).unwrap();
}

#[test]
fn polyglot_manifests_go_packages_and_rollups_partition_without_cap_and_fold_tests() {
    let root = scratch_repo("polyglot");

    // Workspace + member Cargo crates, plus a nested fixture package.json that
    // must NOT override production package roots.
    write_file(
        &root,
        "rust/Cargo.toml",
        "[workspace]\nmembers = [\"core\", \"cli\"]\n",
    );
    write_file(
        &root,
        "rust/core/Cargo.toml",
        "[package]\nname = \"core\"\n",
    );
    write_file(&root, "rust/cli/Cargo.toml", "[package]\nname = \"cli\"\n");
    write_file(
        &root,
        "rust/testdata/cpp_probe/package.json",
        r#"{"name":"probe"}"#,
    );

    // Coarse Go module with multiple packages and a testdata fixture dir.
    write_file(&root, "backend/go.mod", "module example.com/backend\n");

    // Nested JS, Python, Swift, and Gradle packages.
    write_file(
        &root,
        "web/dashboard/package.json",
        r#"{"name":"dashboard"}"#,
    );
    write_file(
        &root,
        "ml/ranker/pyproject.toml",
        "[project]\nname = \"ranker\"\n",
    );
    write_file(
        &root,
        "ios/kit/Package.swift",
        "// swift-tools-version:5.9\n",
    );
    write_file(&root, "android/app/build.gradle", "plugins {}\n");

    let extractions = vec![
        // Rust crates + crate tests
        extract_file("rust/core/src/lib.rs", "pub fn core_fn() -> i32 { 1 }\n"),
        extract_file("rust/core/tests/core_test.rs", "fn test_core() { assert_eq!(1, 1); }\n"),
        extract_file("rust/cli/src/main.rs", "fn main() {}\n"),
        // Testdata fixture under rust workspace root
        extract_file("rust/testdata/cpp_probe/probe.cpp", "int main() { return 0; }\n"),
        // Go packages under one go.mod
        extract_file("backend/policy/policy.go", "package policy\n\nfunc Allow() bool { return true }\n"),
        extract_file("backend/policy/policy_test.go", "package policy\n\nfunc TestAllow() {}\n"),
        extract_file(
            "backend/gate/gate.go",
            "package gate\n\nimport \"example.com/backend/policy\"\n\nfunc Check() bool { return policy.Allow() }\n",
        ),
        extract_file("backend/policy/testdata/fixture.go", "package fixture\n\nfunc F() {}\n"),
        // JS, Python, Swift, Gradle packages
        extract_file("web/dashboard/src/index.ts", "export function render() { return 1; }\n"),
        extract_file("ml/ranker/src/rank.py", "def rank(x):\n    return x\n"),
        extract_file("ios/kit/Sources/Kit.swift", "public func kit() -> Int { return 1 }\n"),
        extract_file("android/app/src/Main.kt", "fun main() {}\n"),
        // Files outside any declared manifest -> rolled up to depth <= 2
        extract_file("docs/architecture/deep/spec.md", "# Spec\n"),
        extract_file("scripts/ci/release/check.py", "def check():\n    return True\n"),
    ];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();

    // Even with >20 synthetic communities, consumer repo_map.json partitions by
    // manifests/Go packages/rollups and is not capped by SUBSYSTEM_CAP.
    let communities: Vec<CommunityReport> = (0..30)
        .map(|i| CommunityReport {
            community_id: i,
            name: format!("community-{i}"),
            members: vec![extractions[i as usize % extractions.len()]
                .file_path
                .clone()],
            cohesion_score: 0.5,
            ..Default::default()
        })
        .collect();
    let analysis = AnalysisSummary {
        total_files: extractions.len(),
        total_symbols: extractions.len(),
        total_edges: resolution.edges.len(),
        communities,
        status: AnalysisStatus::Ok,
        ..Default::default()
    };

    let (lean_1, json_1) = generate_manifest_with_edges(
        &extractions,
        &analysis,
        FreshnessInfo::new("head".into(), 1, 0),
        &resolution.edges,
        Some(&root),
    );
    let (_, json_2) = generate_manifest_with_edges(
        &extractions,
        &analysis,
        FreshnessInfo::new("head".into(), 1, 0),
        &resolution.edges,
        Some(&root),
    );

    let _ = std::fs::remove_dir_all(&root);

    let map_1: Value = serde_json::from_str(&json_1).expect("valid JSON");
    let map_2: Value = serde_json::from_str(&json_2).expect("valid JSON");

    // Determinism: byte-identical subsystems across repeated builds.
    assert_eq!(
        serde_json::to_string(&map_1["subsystems"]).unwrap(),
        serde_json::to_string(&map_2["subsystems"]).unwrap(),
        "two consecutive builds must produce byte-identical subsystems"
    );

    // Lean manifest remains bounded by SUBSYSTEM_CAP and Budget::MANIFEST.
    assert!(lean_1.subsystems.len() <= 20);
    let lean_json = generate_lean_manifest_json(
        &extractions,
        &analysis,
        FreshnessInfo::new("head".into(), 1, 0),
    );
    assert!(lean_json.len() <= Budget::MANIFEST as usize * 4);

    let subs = map_1["subsystems"].as_array().expect("subsystems array");
    let areas: BTreeSet<&str> = subs.iter().filter_map(|s| s["area"].as_str()).collect();

    for expected in [
        "rust/core",
        "rust/cli",
        "rust",
        "backend/policy",
        "backend/gate",
        "web/dashboard",
        "ml/ranker",
        "ios/kit",
        "android/app",
        "docs/architecture",
        "scripts/ci",
    ] {
        assert!(
            areas.contains(expected),
            "expected subsystem {expected:?} missing from {areas:?}"
        );
    }

    // Standalone test/fixture directories must not become package roots.
    assert!(
        !areas.contains("rust/testdata/cpp_probe"),
        "testdata probe fixture must not override rust workspace root: {areas:?}"
    );
    assert!(
        !areas.contains("rust/core/tests"),
        "crate tests/ directory must fold into rust/core: {areas:?}"
    );
    assert!(
        !areas.contains("backend/policy/testdata"),
        "Go package testdata must fold into backend/policy: {areas:?}"
    );

    // Tests are folded into their owning package subsystem's role_file_counts.
    let rust_core = subs.iter().find(|s| s["area"] == "rust/core").unwrap();
    assert_eq!(rust_core["role_file_counts"]["tests"], 1);
    let policy = subs.iter().find(|s| s["area"] == "backend/policy").unwrap();
    assert_eq!(policy["role_file_counts"]["tests"], 2);
    let rust_root = subs.iter().find(|s| s["area"] == "rust").unwrap();
    assert_eq!(rust_root["role_file_counts"]["tests"], 1);

    // All neighbors and handoff_paths resolve to emitted subsystems.
    for sub in subs {
        for neighbor in sub["neighbors"].as_array().expect("neighbors") {
            let name = neighbor.as_str().unwrap();
            assert!(
                areas.contains(name),
                "neighbor {name:?} of {} is not an emitted subsystem",
                sub["area"]
            );
        }
    }

    // True partition totals in liveness_meta.subsystems.
    let meta = &map_1["liveness_meta"]["subsystems"];
    assert_eq!(meta["shown"], subs.len());
    assert_eq!(meta["total"], subs.len());
    assert_eq!(meta["truncated"], false);
    assert_eq!(meta["dropped_no_area"], 0);
}
