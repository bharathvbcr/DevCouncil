//! Parity and regression tests for:
//! 1. Streaming SQL snapshots (`semantic_snapshots_from_store`) vs legacy
//!    `store.latest_extractions()` + `semantic_snapshots()`.
//! 2. Keyed `Store::scoped_attribution_buckets()` in `explore` and `impact`
//!    vs legacy full-table `Store::scoped_attribution_index()`.
//!
//! Includes explicit read-count regression assertions via `count_query_reads`
//! that fail if `snapshots` decodes any `extraction_json` blob or if `explore` /
//! `impact` scans all rows of `generation_scoped_attribution_buckets`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::{extract_file, PackageBoundary, PackageDependency, PackageManifestSet};
use devmap_query::{semantic_snapshots, semantic_snapshots_from_store, Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{
    count_query_reads, AttributionScopeKind, GenerationWriteOpts, ScopedBucketKey, Store,
};
use rusqlite::Connection;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-parity-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest(package_id: &str, root_dir: &str, declared_deps: &[&str]) -> PackageBoundary {
    PackageBoundary {
        package_id: package_id.to_string(),
        name: package_id.to_string(),
        ecosystem: "npm".to_string(),
        root_dir: root_dir.to_string(),
        manifest_path: format!("{root_dir}/package.json"),
        is_root: false,
        member_prefixes: vec![root_dir.to_string()],
        dependencies: declared_deps
            .iter()
            .map(|dep| PackageDependency {
                target_name: (*dep).to_string(),
                target_package_id: Some((*dep).to_string()),
                kind: "npm".to_string(),
            })
            .collect(),
    }
}

fn build_store(
    label: &str,
    files: &[(&str, String)],
    manifests: Vec<PackageBoundary>,
) -> (PathBuf, Store, u32) {
    let dir = tmp_dir(label);
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    let mut opts = GenerationWriteOpts::default();
    if !manifests.is_empty() {
        opts.package_manifests = Some(PackageManifestSet::from_packages(manifests));
    }
    let g = store
        .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
        .unwrap();
    (db, store, g)
}

#[test]
fn streaming_snapshots_matches_legacy_json_and_decodes_zero_extraction_blobs() {
    let files = vec![
        (
            "a_mod.py",
            "def alpha():\n    return 1\ndef _hidden():\n    return 2\nclass Beta:\n    def run(self):\n        return 3\n"
                .to_string(),
        ),
        (
            "b_lib.rs",
            "pub fn exported_rs() -> i32 { 1 }\nfn private_rs() -> i32 { 2 }\n".to_string(),
        ),
        (
            "c_pkg.go",
            "package main\nfunc ExportedGo() int { return 1 }\nfunc internalGo() int { return 2 }\n"
                .to_string(),
        ),
        (
            "d_web.ts",
            "export function exportedTs(): number { return 1; }\nfunction localTs(): number { return 2; }\n"
                .to_string(),
        ),
        (
            "e_header.h",
            "class CppWidget {\npublic:\n    int render();\n};\n".to_string(),
        ),
        ("f_empty.py", "# only a comment\n".to_string()),
    ];
    let (_db, store, _g) = build_store("snapshots-parity", &files, Vec::new());

    let cases = [
        ("unfiltered-generous", "", 100_000u32),
        ("unfiltered-tight-budget", "", 80u32),
        ("unfiltered-tiny-budget", "", 1u32),
        ("single-file-rust", "b_lib.rs", 2_000u32),
        ("single-file-c-header", "e_header.h", 2_000u32),
        ("single-file-trimmed", "  a_mod.py  ", 2_000u32),
        ("single-file-empty", "f_empty.py", 2_000u32),
        ("single-file-missing", "does_not_exist.py", 2_000u32),
    ];

    for (label, query, budget) in cases {
        let req = Request {
            query: query.to_string(),
            token_budget: budget,
            min_confidence: 0.0,
            max_depth: 1,
        };

        let (legacy_resp, legacy_counts) = count_query_reads(|| {
            let extractions = store.latest_extractions().unwrap();
            semantic_snapshots(&extractions, req.clone())
        });
        assert_eq!(
            legacy_counts.extraction_json_decodes,
            files.len(),
            "{label}: legacy path must decode every extraction_json blob"
        );

        let (streaming_resp, streaming_counts) =
            count_query_reads(|| semantic_snapshots_from_store(&store, req).unwrap());
        assert_eq!(
            streaming_counts.extraction_json_decodes, 0,
            "{label}: streaming SQL snapshots must decode 0 extraction_json blobs"
        );

        let legacy_json = serde_json::to_value(&legacy_resp).unwrap();
        let streaming_json = serde_json::to_value(&streaming_resp).unwrap();
        assert_eq!(
            streaming_json, legacy_json,
            "{label}: streaming snapshots JSON must match legacy semantic_snapshots exactly"
        );
    }

    // Empty store (no generations) must also match legacy JSON identically.
    let empty_dir = tmp_dir("snapshots-empty");
    let empty_store = Store::open(empty_dir.join("devmap.sqlite")).unwrap();
    let req = Request {
        query: String::new(),
        token_budget: 2_000,
        min_confidence: 0.0,
        max_depth: 1,
    };
    let legacy_empty = semantic_snapshots(&empty_store.latest_extractions().unwrap(), req.clone());
    let (streaming_empty, counts) =
        count_query_reads(|| semantic_snapshots_from_store(&empty_store, req).unwrap());
    assert_eq!(counts.extraction_json_decodes, 0);
    assert_eq!(
        serde_json::to_value(&streaming_empty).unwrap(),
        serde_json::to_value(&legacy_empty).unwrap()
    );
}

#[test]
fn keyed_scoped_attribution_matches_legacy_index_and_avoids_full_table_scan() {
    let mut files: Vec<(String, String)> = vec![
        (
            "packages/pkg_a/index.ts".to_string(),
            "export function render(): number { return 1; }\nexport function helper(): number { return render(); }\n"
                .to_string(),
        ),
        (
            "packages/pkg_b/types.ts".to_string(),
            "export class Foo { render() { return 1; } }\nexport class Bar { render() { return 2; } }\n"
                .to_string(),
        ),
        (
            "packages/pkg_b/caller.ts".to_string(),
            "export function run(x: any) { return x.render(); }\n".to_string(),
        ),
        // Cross-language unattributed namesake to exercise `other_language_sites`.
        (
            "scripts/other.py".to_string(),
            "class PyA:\n    def render(self):\n        return 1\nclass PyB:\n    def render(self):\n        return 2\ndef py_call(obj):\n    return obj.render()\n"
                .to_string(),
        ),
    ];

    let mut manifests = vec![
        manifest("pkg_a", "packages/pkg_a", &[]),
        manifest("pkg_b", "packages/pkg_b", &["pkg_a"]),
    ];

    // Add 25 unrelated packages with distinct unattributed calls so
    // `generation_scoped_attribution_buckets` has > 50 rows.
    for i in 0..25 {
        let pkg = format!("noise_{i:02}");
        manifests.push(manifest(&pkg, &format!("packages/{pkg}"), &[]));
        files.push((
            format!("packages/{pkg}/defs.ts"),
            format!(
                "export class C1 {{ noise_{i}() {{ return 1; }} }}\nexport class C2 {{ noise_{i}() {{ return 2; }} }}\n"
            ),
        ));
        files.push((
            format!("packages/{pkg}/call.ts"),
            format!("export function go_{i}(x: any) {{ return x.noise_{i}(); }}\n"),
        ));
    }

    let file_refs: Vec<(&str, String)> =
        files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
    let (db, store, generation) = build_store("keyed-attribution", &file_refs, manifests);

    // Count total rows in `generation_scoped_attribution_buckets`.
    let total_bucket_rows: usize = {
        let conn = Connection::open(&db).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM generation_scoped_attribution_buckets WHERE generation_id = ?1",
            [generation],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as usize
    };
    assert!(
        total_bucket_rows >= 50,
        "expected >= 50 scoped attribution rows in fixture, got {total_bucket_rows}"
    );

    // Confirm legacy `scoped_attribution_index` scans every row in the table.
    let (legacy_index, legacy_counts) =
        count_query_reads(|| store.scoped_attribution_index(generation).unwrap().unwrap());
    assert_eq!(
        legacy_counts.scoped_attribution_rows_scanned, total_bucket_rows,
        "legacy scoped_attribution_index scans all rows"
    );

    // Verify `scoped_attribution_buckets` returns identical bucket data as
    // `scoped_attribution_index` while scanning only matching requested keys.
    let probe_keys = vec![
        ScopedBucketKey::new(AttributionScopeKind::Package, "pkg_b", "render"),
        ScopedBucketKey::new(
            AttributionScopeKind::File,
            "packages/pkg_b/caller.ts",
            "render",
        ),
        ScopedBucketKey::new(AttributionScopeKind::Lang, "python", "render"),
        ScopedBucketKey::new(AttributionScopeKind::Package, "pkg_a", "render"),
    ];
    let (keyed_buckets, keyed_counts) = count_query_reads(|| {
        store
            .scoped_attribution_buckets(generation, &probe_keys)
            .unwrap()
            .unwrap()
    });
    assert!(
        keyed_counts.scoped_attribution_rows_scanned <= probe_keys.len(),
        "keyed lookup must only scan matching requested keys, scanned {}",
        keyed_counts.scoped_attribution_rows_scanned
    );
    for key in &probe_keys {
        assert_eq!(
            keyed_buckets.get(key),
            legacy_index.get(key.scope_kind, &key.scope_id, &key.callee_name),
            "keyed bucket must match legacy index for {key:?}"
        );
    }

    // Open a fresh Store (empty caches) to measure cold `impact` and `explore`.
    let cold_store = Store::open_read_only(&db).unwrap();
    let engine = StoreQueryEngine::new(&cold_store);

    let (impact_resp, impact_counts) = count_query_reads(|| {
        engine
            .impact(Request {
                query: "packages/pkg_a/index.ts::render".to_string(),
                token_budget: 16_000,
                min_confidence: 0.0,
                max_depth: 4,
            })
            .unwrap()
    });
    assert_eq!(
        impact_counts.extraction_json_decodes, 0,
        "cold impact must not decode extraction_json"
    );
    assert!(
        impact_counts.scoped_attribution_rows_scanned < total_bucket_rows / 4,
        "cold impact must not scan full attribution table: scanned {} of {total_bucket_rows}",
        impact_counts.scoped_attribution_rows_scanned
    );
    let namesakes = impact_resp
        .unresolved_namesakes
        .as_ref()
        .expect("impact should report unresolved_namesakes");
    assert!(
        namesakes
            .sites
            .iter()
            .any(|s| s.source_file == "packages/pkg_b/caller.ts"),
        "expected pkg_b/caller.ts in impact namesakes"
    );
    assert!(
        namesakes.other_language_sites >= 1,
        "expected Python cross-language namesake counted in other_language_sites, got {}",
        namesakes.other_language_sites
    );

    let (explore_resp, explore_counts) = count_query_reads(|| {
        engine
            .explore("packages/pkg_a/index.ts::render", 2, 16_000, 0.0, 10)
            .unwrap()
    });
    assert_eq!(
        explore_counts.extraction_json_decodes, 0,
        "cold explore must not decode extraction_json"
    );
    assert!(
        explore_counts.scoped_attribution_rows_scanned < total_bucket_rows / 4,
        "cold explore must not scan full attribution table: scanned {} of {total_bucket_rows}",
        explore_counts.scoped_attribution_rows_scanned
    );
    assert!(
        !explore_resp.definitions.items.is_empty(),
        "explore should return the target symbol"
    );

    // Verify malformed JSON in a probed bucket triggers clean fallback to
    // `unattributed_sites_naming` (Requirement 7).
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE attribution_bucket_rows
                SET sites_json = '{not-valid-json'
              WHERE set_id = (SELECT set_id FROM generation_attribution_sets
                               WHERE generation_id = ?1)
                AND scope_kind = 'package'
                AND scope_id = 'pkg_b'
                AND callee_name = 'render'",
            [generation],
        )
        .unwrap();
    }
    let fallback_store = Store::open_read_only(&db).unwrap();
    assert!(
        fallback_store
            .scoped_attribution_buckets(generation, &probe_keys)
            .unwrap()
            .is_none(),
        "malformed sites_json must return None to trigger fallback"
    );
    let fallback_impact = StoreQueryEngine::new(&fallback_store)
        .impact(Request {
            query: "packages/pkg_a/index.ts::render".to_string(),
            token_budget: 16_000,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .unwrap();
    let fallback_namesakes = fallback_impact
        .unresolved_namesakes
        .expect("fallback impact must still populate unresolved_namesakes");
    assert!(
        fallback_namesakes
            .sites
            .iter()
            .any(|s| s.source_file == "packages/pkg_b/caller.ts"),
        "fallback to unattributed_sites_naming must still find pkg_b/caller.ts"
    );
}
