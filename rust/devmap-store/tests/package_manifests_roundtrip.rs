//! Schema v31 persistence, round-trip, and retention pruning tests for
//! generation-scoped package boundary tables (`generation_packages`,
//! `generation_package_members`, `generation_package_deps`).

use devmap_analyze::analyze_with_packages;
use devmap_extract::{extract_file, PackageBoundary, PackageDependency, PackageManifestSet};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use rusqlite::Connection;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_db(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "devmap-pkg-store-{name}-{}-{stamp}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("devmap.db")
}

#[test]
fn package_manifests_round_trip_and_prune_by_generation() {
    let db = temp_db("roundtrip");
    let store = Store::open(&db).unwrap();

    let ext_core = extract_file("crates/core/src/lib.rs", "pub fn answer() -> i32 { 42 }\n");
    let ext_app = extract_file(
        "crates/app/src/main.rs",
        "fn main() { let _ = core_pkg::answer(); }\n",
    );
    let extractions = vec![ext_core, ext_app];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();

    let set_v1 = PackageManifestSet::from_packages(vec![
        PackageBoundary {
            package_id: "rust:crates/core".into(),
            name: "core_pkg".into(),
            ecosystem: "rust".into(),
            root_dir: "crates/core".into(),
            manifest_path: "crates/core/Cargo.toml".into(),
            is_root: false,
            member_prefixes: vec!["crates/core".into()],
            dependencies: vec![],
        },
        PackageBoundary {
            package_id: "rust:crates/app".into(),
            name: "app_pkg".into(),
            ecosystem: "rust".into(),
            root_dir: "crates/app".into(),
            manifest_path: "crates/app/Cargo.toml".into(),
            is_root: false,
            member_prefixes: vec!["crates/app".into()],
            dependencies: vec![PackageDependency {
                target_name: "core_pkg".into(),
                target_package_id: Some("rust:crates/core".into()),
                kind: "cargo".into(),
            }],
        },
    ]);

    let analysis_v1 =
        analyze_with_packages(&extractions, &resolution, Default::default(), Some(&set_v1));
    let gen1 = store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis_v1,
            GenerationWriteOpts {
                package_manifests: Some(set_v1.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(gen1, 1);

    let loaded_v1 = store.latest_package_manifests().unwrap();
    assert_eq!(loaded_v1, set_v1);
    assert_eq!(
        loaded_v1
            .owner_of("crates/app/src/main.rs")
            .map(|p| p.package_id.as_str()),
        Some("rust:crates/app")
    );
    assert_eq!(
        loaded_v1.dependents_of("rust:crates/core").len(),
        1,
        "core should have app as dependent"
    );

    // Generation 2 adds a Go module so its fingerprint and rows differ.
    let mut packages_v2 = set_v1.packages.clone();
    packages_v2.push(PackageBoundary {
        package_id: "go:services/api".into(),
        name: "example.com/api".into(),
        ecosystem: "go".into(),
        root_dir: "services/api".into(),
        manifest_path: "services/api/go.mod".into(),
        is_root: false,
        member_prefixes: vec!["services/api".into()],
        dependencies: vec![],
    });
    let set_v2 = PackageManifestSet::from_packages(packages_v2);
    assert_ne!(set_v1.fingerprint, set_v2.fingerprint);

    let analysis_v2 =
        analyze_with_packages(&extractions, &resolution, Default::default(), Some(&set_v2));
    let gen2 = store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis_v2,
            GenerationWriteOpts {
                package_manifests: Some(set_v2.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(gen2, 2);

    assert_eq!(
        store.package_manifests_for_generation(gen1).unwrap(),
        set_v1
    );
    assert_eq!(
        store.package_manifests_for_generation(gen2).unwrap(),
        set_v2
    );
    assert_eq!(store.latest_package_manifests().unwrap(), set_v2);

    // Pruning to latest 1 generation must clean up gen1 rows across all 3 tables.
    store.prune_generations_except_latest(1).unwrap();
    let conn = Connection::open(&db).unwrap();
    for table in [
        "generation_packages",
        "generation_package_members",
        "generation_package_deps",
    ] {
        let gen1_rows: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE generation_id = ?1"),
                [gen1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(gen1_rows, 0, "pruned generation left rows in {table}");
    }
    assert_eq!(store.latest_package_manifests().unwrap(), set_v2);

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
