//! Regression tests for per-file unresolved namesake deduplication,
//! confidence-tiered impact merging (`proven` vs `scoped_candidate`),
//! and explicit zero-caller outside-scope diagnostics.

use std::collections::BTreeSet;

use devmap_extract::{extract_file, PackageBoundary, PackageManifestSet};
use devmap_query::{HonestyCategory, Request, Rung, StoreQueryEngine, MAX_NAMESAKE_SITES_PER_NAME};
use devmap_resolve::{CallerConfidenceTier, Resolver};
use devmap_store::{GenerationWriteOpts, Store};

fn store_of(files: &[(&str, String)]) -> Store {
    store_of_with_packages(files, None)
}

fn store_of_with_packages(
    files: &[(&str, String)],
    package_manifests: Option<PackageManifestSet>,
) -> Store {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                package_manifests,
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();
    store
}

fn two_ts_packages() -> PackageManifestSet {
    PackageManifestSet::from_packages(vec![
        PackageBoundary {
            package_id: "npm:pkg_a".into(),
            name: "pkg-a".into(),
            ecosystem: "npm".into(),
            root_dir: "pkg_a".into(),
            manifest_path: "pkg_a/package.json".into(),
            is_root: false,
            member_prefixes: vec!["pkg_a".into()],
            dependencies: vec![],
        },
        PackageBoundary {
            package_id: "npm:pkg_b".into(),
            name: "pkg-b".into(),
            ecosystem: "npm".into(),
            root_dir: "pkg_b".into(),
            manifest_path: "pkg_b/package.json".into(),
            is_root: false,
            member_prefixes: vec!["pkg_b".into()],
            dependencies: vec![],
        },
    ])
}

fn req(target: &str) -> Request<String> {
    Request {
        query: target.to_string(),
        token_budget: 200_000,
        min_confidence: 0.0,
        max_depth: 3,
    }
}

#[test]
fn unresolved_namesakes_deduplicates_by_file_and_tracks_truncation_counts() {
    let ledger = "class Ledger:\n    def settle(self):\n        return 1\n".to_string();
    let mut files = vec![("ledger.py", ledger)];

    // 205 distinct files so the 200-file cap is exceeded by 5 files.
    // The last 3 files each contain 2 unresolved calls to `settle`, so
    // `truncated_files == 5` and `truncated_sites == 8`.
    let total_files = MAX_NAMESAKE_SITES_PER_NAME + 5;
    let mut owned_names = Vec::with_capacity(total_files);
    for idx in 0..total_files {
        owned_names.push(format!("callers/file_{idx:03}.py"));
    }
    let mut owned_bodies = Vec::with_capacity(total_files);
    for idx in 0..total_files {
        let body = if idx >= total_files - 3 {
            format!(
                "def caller_a_{idx}(book):\n    return book.settle()\n\n\ndef caller_b_{idx}(book):\n    return book.settle()\n"
            )
        } else if idx == 0 {
            // Multiple sites in a single kept file still deduplicate to 1 representative site.
            "def first_a(book):\n    return book.settle()\n\n\ndef first_b(book):\n    return book.settle()\n"
                .to_string()
        } else {
            format!("def caller_{idx}(book):\n    return book.settle()\n")
        };
        owned_bodies.push(body);
    }
    for (name, body) in owned_names.iter().zip(owned_bodies.into_iter()) {
        files.push((name.as_str(), body));
    }

    let store = store_of(&files);
    let engine = StoreQueryEngine::new(&store);
    let answer = engine.impact(req("ledger.py::Ledger.settle")).unwrap();

    let namesakes = answer
        .unresolved_namesakes
        .expect("unresolved_namesakes must be populated");
    assert_eq!(MAX_NAMESAKE_SITES_PER_NAME, 200);
    assert_eq!(namesakes.sites.len(), MAX_NAMESAKE_SITES_PER_NAME);
    let distinct_files: BTreeSet<&str> = namesakes
        .sites
        .iter()
        .map(|s| s.source_file.as_str())
        .collect();
    assert_eq!(
        distinct_files.len(),
        MAX_NAMESAKE_SITES_PER_NAME,
        "sites must be deduplicated by source_file"
    );
    assert!(namesakes.truncated);
    assert_eq!(namesakes.truncated_files, 5);
    assert_eq!(namesakes.truncated_sites, 8);
}

#[test]
fn tiered_impact_merges_package_and_import_scoped_candidates_and_labels_proven() {
    let files = vec![
        (
            "pkg_a/package.json",
            r#"{"name": "pkg-a", "version": "1.0.0"}"#.to_string(),
        ),
        (
            "pkg_a/service.ts",
            "export class Ledger {\n  settle(): number {\n    return 1;\n  }\n}\n".to_string(),
        ),
        (
            "pkg_a/typed.ts",
            "import { Ledger } from './service';\n\nexport function runTyped(): number {\n  const book = new Ledger();\n  return book.settle();\n}\n".to_string(),
        ),
        (
            "pkg_a/in_pkg_untyped.ts",
            "export function runInPkg(book: any): number {\n  return book.settle();\n}\n"
                .to_string(),
        ),
        (
            "pkg_b/package.json",
            r#"{"name": "pkg-b", "version": "1.0.0"}"#.to_string(),
        ),
        (
            "pkg_b/imported_untyped.ts",
            "import { Ledger } from '../pkg_a/service';\n\nexport function runImported(book: any): number {\n  void Ledger;\n  return book.settle();\n}\n".to_string(),
        ),
        (
            "pkg_b/outside_untyped.ts",
            "export function runOutside(book: any): number {\n  return book.settle();\n}\n"
                .to_string(),
        ),
    ];

    let store = store_of_with_packages(&files, Some(two_ts_packages()));
    let engine = StoreQueryEngine::new(&store);
    let answer = engine
        .impact(req("pkg_a/service.ts::Ledger.settle"))
        .unwrap();

    let proven_edge = answer
        .items
        .iter()
        .find(|e| e.source_symbol.ends_with("runTyped"))
        .expect("proven caller must be present");
    assert_eq!(
        proven_edge.confidence_tier,
        Some(CallerConfidenceTier::Proven)
    );

    let in_pkg_edge = answer
        .items
        .iter()
        .find(|e| e.source_symbol.ends_with("runInPkg"))
        .expect("same-package UninferredReceiver caller must be merged as scoped_candidate");
    assert_eq!(
        in_pkg_edge.confidence_tier,
        Some(CallerConfidenceTier::ScopedCandidate)
    );

    let imported_edge = answer
        .items
        .iter()
        .find(|e| e.source_symbol.ends_with("runImported"))
        .expect("import-scoped UninferredReceiver caller must be merged as scoped_candidate");
    assert_eq!(
        imported_edge.confidence_tier,
        Some(CallerConfidenceTier::ScopedCandidate)
    );

    assert!(
        !answer
            .items
            .iter()
            .any(|e| e.source_symbol.ends_with("runOutside")),
        "unscoped outside-package caller must NOT be merged into impact edges: {:?}",
        answer.items
    );

    // Deterministic rung filter excludes scoped_candidate edges.
    let det = engine
        .impact_at_rung(
            req("pkg_a/service.ts::Ledger.settle"),
            Some(Rung::Deterministic),
            None,
        )
        .unwrap();
    assert!(det
        .items
        .iter()
        .any(|e| e.source_symbol.ends_with("runTyped")
            && e.confidence_tier == Some(CallerConfidenceTier::Proven)));
    assert!(
        !det.items
            .iter()
            .any(|e| e.confidence_tier == Some(CallerConfidenceTier::ScopedCandidate)),
        "Deterministic rung must not include scoped_candidate edges"
    );

    // Layered impact also preserves confidence tiers.
    let layered = engine
        .impact_layered(req("pkg_a/service.ts::Ledger.settle"))
        .unwrap();
    assert!(layered.edges.items.iter().any(|e| {
        e.source_symbol.ends_with("runTyped")
            && e.confidence_tier == Some(CallerConfidenceTier::Proven)
    }));
    assert!(layered.edges.items.iter().any(|e| {
        e.source_symbol.ends_with("runInPkg")
            && e.confidence_tier == Some(CallerConfidenceTier::ScopedCandidate)
    }));
}

#[test]
fn zero_caller_target_emits_explicit_diagnostic_when_outside_scope_sites_exist() {
    let files = vec![
        (
            "pkg_a/package.json",
            r#"{"name": "pkg-a", "version": "1.0.0"}"#.to_string(),
        ),
        (
            "pkg_a/ledger.ts",
            "export class Ledger {\n  settle(): number {\n    return 1;\n  }\n}\n".to_string(),
        ),
        (
            "pkg_b/package.json",
            r#"{"name": "pkg-b", "version": "1.0.0"}"#.to_string(),
        ),
        (
            "pkg_b/outside.ts",
            "export function runOutside(book: any): number {\n  return book.settle();\n}\n"
                .to_string(),
        ),
    ];

    let store = store_of_with_packages(&files, Some(two_ts_packages()));
    let engine = StoreQueryEngine::new(&store);
    let answer = engine
        .impact(req("pkg_a/ledger.ts::Ledger.settle"))
        .unwrap();

    assert!(
        answer.items.is_empty(),
        "expected zero proven or scoped callers, got: {:?}",
        answer.items
    );
    let namesakes = answer
        .unresolved_namesakes
        .as_ref()
        .expect("unresolved_namesakes must be present");
    assert!(
        namesakes.outside_scope_sites >= 1,
        "expected outside_scope_sites >= 1, got: {namesakes:?}"
    );
    let note = answer
        .walk_incomplete
        .as_deref()
        .expect("walk_incomplete diagnostic must be emitted instead of a silent miss");
    assert!(
        note.contains("0 proven callers") && note.contains("outside"),
        "diagnostic should explain zero proven/scoped callers with outside-scope sites: {note:?}"
    );
    assert!(
        answer
            .honesty
            .caveats
            .iter()
            .any(|c| c.category() == HonestyCategory::UnresolvedAttribution),
        "honesty caveats must record UnresolvedAttribution: {:?}",
        answer.honesty.caveats
    );
}
