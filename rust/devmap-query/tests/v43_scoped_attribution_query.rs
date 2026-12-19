//! Integration tests for schema v43 scoped attribution bucket queries:
//! - Cross-package bare-name collisions do not trigger false `walk_incomplete`
//! - Genuine unattributed sites in same package or dependent/importing package do
//! - Non-exported symbols only match same-file/same-package buckets, not dependent packages
//! - Multi-seed impact (>8 seeds) probes all seeds with `names_not_checked == 0`
//! - Missing v43 bucket rows fall back cleanly to `unattributed_sites_naming`

use devmap_analyze::analyze;
use devmap_extract::{extract_file, PackageBoundary, PackageDependency, PackageManifestSet};
use devmap_query::model::MAX_NAMESAKE_NAMES;
use devmap_query::{Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v43-query-{label}-{}-{stamp}-{seq}",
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

fn impact_req(target: &str) -> Request<String> {
    Request {
        query: target.to_string(),
        token_budget: 16_000,
        min_confidence: 0.0,
        max_depth: 4,
    }
}

#[test]
fn cross_package_bare_name_collision_does_not_trigger_walk_incomplete() {
    // Package `pkg_a` defines `export function render()` (exported).
    // Package `pkg_b` has NO dependency on `pkg_a`, defines two classes with
    // `render()` (so `x.render()` in `pkg_b` is genuinely unattributed), and
    // calls `x.render()`. Querying `pkg_a`'s `render` must NOT see `pkg_b`'s
    // unattributed site or mark `walk_incomplete`.
    let files = vec![
        (
            "packages/pkg_a/index.ts",
            "export function render(): number { return 1; }\n".to_string(),
        ),
        (
            "packages/pkg_b/types.ts",
            "export class Foo { render() { return 1; } }\nexport class Bar { render() { return 2; } }\n".to_string(),
        ),
        (
            "packages/pkg_b/caller.ts",
            "export function run(x: any) { return x.render(); }\n".to_string(),
        ),
    ];
    let manifests = vec![
        manifest("pkg_a", "packages/pkg_a", &[]),
        manifest("pkg_b", "packages/pkg_b", &[]),
    ];
    let (_db, store, _g) = build_store("cross-pkg", &files, manifests);
    let answer = StoreQueryEngine::new(&store)
        .impact(impact_req("packages/pkg_a/index.ts::render"))
        .unwrap();

    assert!(
        answer.walk_incomplete.is_none(),
        "unrelated package bare-name collision must not mark walk_incomplete: {:?}",
        answer.walk_incomplete
    );
    let namesakes = answer.unresolved_namesakes.expect("namesakes checked");
    assert!(
        namesakes.sites.is_empty(),
        "expected no namesake sites from unrelated pkg_b, got {:?}",
        namesakes.sites
    );
}

#[test]
fn genuine_unattributed_site_in_dependent_package_triggers_walk_incomplete_for_exported_symbol() {
    // `pkg_b` declares a dependency on `pkg_a`.
    // `pkg_a` exports `render`. `pkg_b` has an unattributed `x.render()`.
    // Querying `pkg_a`'s exported `render` MUST report the site and set `walk_incomplete`.
    let files = vec![
        (
            "packages/pkg_a/index.ts",
            "export function render(): number { return 1; }\n".to_string(),
        ),
        (
            "packages/pkg_b/types.ts",
            "export class Foo { render() { return 1; } }\nexport class Bar { render() { return 2; } }\n".to_string(),
        ),
        (
            "packages/pkg_b/caller.ts",
            "export function run(x: any) { return x.render(); }\n".to_string(),
        ),
    ];
    let manifests = vec![
        manifest("pkg_a", "packages/pkg_a", &[]),
        manifest("pkg_b", "packages/pkg_b", &["pkg_a"]),
    ];
    let (_db, store, _g) = build_store("dep-pkg-exported", &files, manifests);
    let answer = StoreQueryEngine::new(&store)
        .impact(impact_req("packages/pkg_a/index.ts::render"))
        .unwrap();

    assert!(
        answer.walk_incomplete.is_some(),
        "dependent package unattributed site for exported symbol must set walk_incomplete"
    );
    let namesakes = answer.unresolved_namesakes.expect("namesakes checked");
    assert!(
        namesakes
            .sites
            .iter()
            .any(|s| s.source_file == "packages/pkg_b/caller.ts"),
        "expected pkg_b/caller.ts in namesakes, got {:?}",
        namesakes.sites
    );
}

#[test]
fn non_exported_symbol_ignores_dependent_package_unattributed_sites() {
    // Same dependency `pkg_b -> pkg_a`, but `internal_render` in `pkg_a` is NOT
    // exported. `pkg_b` cannot call it, so `pkg_b`'s unattributed `x.internal_render()`
    // must NOT trigger `walk_incomplete` on `pkg_a`'s private function.
    let files = vec![
        (
            "packages/pkg_a/index.ts",
            "function internal_render(): number { return 1; }\nexport function pub() { return internal_render(); }\n".to_string(),
        ),
        (
            "packages/pkg_b/types.ts",
            "export class Foo { internal_render() { return 1; } }\nexport class Bar { internal_render() { return 2; } }\n".to_string(),
        ),
        (
            "packages/pkg_b/caller.ts",
            "export function run(x: any) { return x.internal_render(); }\n".to_string(),
        ),
    ];
    let manifests = vec![
        manifest("pkg_a", "packages/pkg_a", &[]),
        manifest("pkg_b", "packages/pkg_b", &["pkg_a"]),
    ];
    let (_db, store, _g) = build_store("dep-pkg-private", &files, manifests);
    let answer = StoreQueryEngine::new(&store)
        .impact(impact_req("packages/pkg_a/index.ts::internal_render"))
        .unwrap();

    let namesakes = answer.unresolved_namesakes.expect("namesakes checked");
    assert!(
        !namesakes
            .sites
            .iter()
            .any(|s| s.source_file == "packages/pkg_b/caller.ts"),
        "non-exported symbol must not match dependent package site: {:?}",
        namesakes.sites
    );
}

#[test]
fn multi_seed_over_eight_seeds_checks_all_names_with_zero_unchecked() {
    assert_eq!(MAX_NAMESAKE_NAMES, 512);
    let mut src = String::new();
    for i in 0..20 {
        src.push_str(&format!("def fn_{i}():\n    return {i}\n\n"));
    }
    let files = vec![("src/many.py", src)];
    let (_db, store, _g) = build_store("multi-seed", &files, Vec::new());

    let answer = StoreQueryEngine::new(&store)
        .impact(impact_req("src/many.py"))
        .unwrap();
    let namesakes = answer.unresolved_namesakes.expect("namesakes checked");
    assert_eq!(
        namesakes.names_not_checked, 0,
        "20 seeds must all be checked under MAX_NAMESAKE_NAMES=512"
    );
    assert_eq!(namesakes.names.len(), 20);
}

#[test]
fn missing_v43_buckets_fall_back_to_unattributed_sites_naming() {
    let files = vec![
        (
            "src/core.py",
            "class A:\n    def settle(self):\n        return 1\nclass B:\n    def settle(self):\n        return 2\n".to_string(),
        ),
        (
            "src/caller.py",
            "def run(book):\n    return book.settle()\n".to_string(),
        ),
    ];
    let (db, _store, g) = build_store("fallback", &files, Vec::new());

    // Simulate a pre-v43 generation with no rows in `generation_scoped_attribution_buckets`
    // or `generation_scoped_attribution_snapshots`.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "DELETE FROM generation_scoped_attribution_buckets WHERE generation_id = ?1",
            [g],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM generation_scoped_attribution_snapshots WHERE generation_id = ?1",
            [g],
        )
        .unwrap();
    }

    // Reopen to ensure no cached bucket index from write time.
    let reopened = Store::open(&db).unwrap();
    let answer = StoreQueryEngine::new(&reopened)
        .impact(impact_req("src/core.py::A.settle"))
        .unwrap();

    let namesakes = answer.unresolved_namesakes.expect("namesakes checked");
    assert_eq!(namesakes.sites.len(), 1);
    assert_eq!(namesakes.sites[0].source_file, "src/caller.py");
    assert!(answer.walk_incomplete.is_some());
}
