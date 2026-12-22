use devmap_analyze::analyze;
use devmap_analyze::model::{AnalysisStatus, AnalysisSummary, CommunityReport};
use devmap_extract::extract_file;
use devmap_extract::model::{Confidence, EdgeKind};
use devmap_query::{generate_manifest_with_edges, FreshnessInfo};
use devmap_resolve::model::ResolvedEdge;
use devmap_resolve::Resolver;
use serde_json::Value;

fn freshness() -> FreshnessInfo {
    FreshnessInfo::new("head".into(), 1, 0)
}

fn edge(source: &str, target: &str, kind: EdgeKind) -> ResolvedEdge {
    ResolvedEdge {
        source_file: source.to_string(),
        source_symbol: format!("{source}::caller"),
        target_file: target.to_string(),
        target_symbol: format!("{target}::callee"),
        edge_kind: kind,
        confidence: Confidence(0.95),
        resolution: None,
        evidence: None,
        details: None,
        access_mode: None,
        confidence_tier: None,
    }
}

#[test]
fn subsystems_exclude_tests_and_out_of_area_paths_and_surface_lib_rs_and_main_go() {
    let extractions = vec![
        // Rust library crate with an alphabetically earlier test file and out-of-area
        // community leakage; `lib.rs` is a verified TargetRoot with public exports.
        extract_file(
            "rust/core/src/lib.rs",
            "pub fn init() {}\npub struct Engine;\nfn private_helper() {}\n",
        ),
        extract_file("rust/core/src/alpha_internal.rs", "pub fn helper() {}\n"),
        extract_file(
            "rust/core/src/alpha_test.rs",
            "#[test]\nfn test_alpha() {}\n",
        ),
        // Go executable subsystem with `main.go` (ScriptEntry) and a test file.
        extract_file("backend/cmd/app/main.go", "package main\nfunc main() {}\n"),
        extract_file(
            "backend/cmd/app/app_test.go",
            "package main\nfunc TestApp() {}\n",
        ),
        // External callers in another subsystem.
        extract_file("backend/svc/a.go", "package svc\nfunc CallA() {}\n"),
        extract_file("backend/svc/b.go", "package svc\nfunc CallB() {}\n"),
        extract_file("backend/svc/c.go", "package svc\nfunc CallC() {}\n"),
    ];

    // Cross-area callers into `rust/core/src/lib.rs` (2 callers) and `alpha_internal.rs` (1 caller).
    // Plus Imports edges so `build_dependents` ranks `lib.rs` above `alpha_internal.rs`.
    let edges = vec![
        edge(
            "backend/svc/a.go",
            "rust/core/src/lib.rs",
            EdgeKind::Imports,
        ),
        edge(
            "backend/svc/b.go",
            "rust/core/src/lib.rs",
            EdgeKind::Imports,
        ),
        edge(
            "backend/svc/c.go",
            "rust/core/src/alpha_internal.rs",
            EdgeKind::Calls,
        ),
        edge(
            "backend/svc/a.go",
            "backend/cmd/app/main.go",
            EdgeKind::Calls,
        ),
    ];

    // Community 1 intentionally lists a test file and an out-of-area file first alphabetically.
    let communities = vec![
        CommunityReport {
            community_id: 1,
            name: "community-1".into(),
            members: vec![
                "backend/svc/a.go".into(),
                "rust/core/src/alpha_internal.rs".into(),
                "rust/core/src/alpha_test.rs".into(),
                "rust/core/src/lib.rs".into(),
            ],
            cohesion_score: 0.7,
            ..Default::default()
        },
        CommunityReport {
            community_id: 2,
            name: "community-2".into(),
            members: vec![
                "backend/cmd/app/app_test.go".into(),
                "backend/cmd/app/main.go".into(),
            ],
            cohesion_score: 0.9,
            ..Default::default()
        },
        CommunityReport {
            community_id: 3,
            name: "community-3".into(),
            members: vec![
                "backend/svc/a.go".into(),
                "backend/svc/b.go".into(),
                "backend/svc/c.go".into(),
            ],
            cohesion_score: 0.8,
            ..Default::default()
        },
    ];

    let analysis = AnalysisSummary {
        total_files: extractions.len(),
        total_symbols: extractions.iter().map(|e| e.symbols.len()).sum(),
        total_edges: edges.len(),
        communities,
        status: AnalysisStatus::Ok,
        ..Default::default()
    };

    let (_, json) =
        generate_manifest_with_edges(&extractions, &analysis, freshness(), &edges, None);
    let map: Value = serde_json::from_str(&json).expect("valid manifest json");
    let subs = map["subsystems"].as_array().expect("subsystems array");

    // Rust library subsystem derived area from dominant production membership (`rust/core/src`),
    // not from alphabetical first member (`backend/svc/a.go`) or test file.
    let core = subs
        .iter()
        .find(|s| s["area"] == "rust/core/src")
        .expect("rust/core/src subsystem present");
    assert_eq!(
        core["entry_points"],
        serde_json::json!(["rust/core/src/lib.rs"])
    );
    assert_eq!(
        core["critical_files"],
        serde_json::json!(["rust/core/src/lib.rs", "rust/core/src/alpha_internal.rs"])
    );
    assert_eq!(
        core["boundary_surfaces"],
        serde_json::json!([
            {
                "path": "rust/core/src/lib.rs",
                "cross_area_callers": 2,
                "public_symbols": 2,
            },
            {
                "path": "rust/core/src/alpha_internal.rs",
                "cross_area_callers": 1,
                "public_symbols": 1,
            }
        ])
    );

    // Go executable subsystem surfaces `main.go` and excludes `app_test.go`.
    let app = subs
        .iter()
        .find(|s| s["area"] == "backend/cmd/app")
        .expect("backend/cmd/app subsystem present");
    assert_eq!(
        app["entry_points"],
        serde_json::json!(["backend/cmd/app/main.go"])
    );
    assert_eq!(
        app["critical_files"],
        serde_json::json!(["backend/cmd/app/main.go"])
    );
    assert_eq!(
        app["boundary_surfaces"],
        serde_json::json!([
            {
                "path": "backend/cmd/app/main.go",
                "cross_area_callers": 1,
                "public_symbols": 0,
            }
        ])
    );

    // Non-entry library/service subsystem has empty `entry_points`.
    let svc = subs
        .iter()
        .find(|s| s["area"] == "backend/svc")
        .expect("backend/svc subsystem present");
    assert_eq!(svc["entry_points"], serde_json::json!([]));
    assert_eq!(svc["boundary_surfaces"], serde_json::json!([]));

    // Provenance and truncation metadata.
    assert_eq!(
        map["meta"]["devmap_rust"]["boundary_surfaces_computed"],
        true
    );
    assert_eq!(
        map["liveness_meta"]["subsystems"]["boundary_surfaces_shown"],
        3
    );
    assert_eq!(
        map["liveness_meta"]["subsystems"]["boundary_surfaces_total"],
        3
    );
    assert_eq!(
        map["liveness_meta"]["subsystems"]["boundary_surfaces_truncated"],
        false
    );
}

#[test]
fn boundary_surfaces_cap_and_truncation_counts_are_reported_deterministically() {
    let mut extractions = vec![extract_file("caller/app.py", "def run():\n    pass\n")];
    let mut edges = Vec::new();
    let mut lib_members = Vec::new();
    for i in 0..9 {
        let path = format!("lib/mod_{i:02}.py");
        extractions.push(extract_file(
            &path,
            "def public_api():\n    return 1\ndef _private():\n    return 0\n",
        ));
        lib_members.push(path.clone());
        edges.push(edge("caller/app.py", &path, EdgeKind::Imports));
    }

    let communities = vec![
        CommunityReport {
            community_id: 1,
            name: "community-1".into(),
            members: lib_members,
            cohesion_score: 0.9,
            ..Default::default()
        },
        CommunityReport {
            community_id: 2,
            name: "community-2".into(),
            members: vec!["caller/app.py".into()],
            cohesion_score: 1.0,
            ..Default::default()
        },
    ];
    let analysis = AnalysisSummary {
        total_files: extractions.len(),
        total_symbols: extractions.iter().map(|e| e.symbols.len()).sum(),
        total_edges: edges.len(),
        communities,
        status: AnalysisStatus::Ok,
        ..Default::default()
    };

    let (_, json_a) =
        generate_manifest_with_edges(&extractions, &analysis, freshness(), &edges, None);
    let (_, json_b) =
        generate_manifest_with_edges(&extractions, &analysis, freshness(), &edges, None);
    assert_eq!(
        json_a, json_b,
        "manifest serialization must be deterministic"
    );

    let map: Value = serde_json::from_str(&json_a).unwrap();
    let lib = map["subsystems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["area"] == "lib")
        .unwrap();
    let surfaces = lib["boundary_surfaces"].as_array().unwrap();
    assert_eq!(
        surfaces.len(),
        6,
        "boundary_surfaces is capped at 6 per subsystem"
    );
    assert_eq!(surfaces[0]["path"], "lib/mod_00.py");
    assert_eq!(surfaces[0]["public_symbols"], 1);
    assert_eq!(surfaces[0]["cross_area_callers"], 1);

    let meta = &map["liveness_meta"]["subsystems"];
    assert_eq!(meta["boundary_surfaces_shown"], 6);
    assert_eq!(meta["boundary_surfaces_total"], 9);
    assert_eq!(meta["boundary_surfaces_truncated"], true);
}

#[test]
fn end_to_end_analyze_and_manifest_surfaces_dominant_area_and_boundaries() {
    let extractions = vec![
        extract_file("pkg/core/api.py", "def serve():\n    return 1\n"),
        extract_file(
            "pkg/core/internal.py",
            "from pkg.core.api import serve\ndef run():\n    return serve()\n",
        ),
        extract_file(
            "pkg/app/main.py",
            "from pkg.core.api import serve\nif __name__ == '__main__':\n    serve()\n",
        ),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let summary = analyze(&extractions, &resolution);

    let (_, json) =
        generate_manifest_with_edges(&extractions, &summary, freshness(), &resolution.edges, None);
    let map: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        map["meta"]["devmap_rust"]["boundary_surfaces_computed"],
        true
    );
}
