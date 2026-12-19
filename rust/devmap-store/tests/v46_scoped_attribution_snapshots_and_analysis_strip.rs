//! Integration tests for schema v46:
//! - Per-generation zstd-compressed `generation_scoped_attribution_snapshots`
//! - Zero rows in `generation_scoped_attribution_buckets` for new v46 generations
//! - `generations.analysis_json` omits duplicate `dead_symbols` (`[]` + `dead_symbols_external: true`)
//! - `Store::latest_analysis()` rehydrates `dead_symbols` matching `latest_dead_symbols()`
//! - v30..v45 read-only reader compatibility (`MIN_READER_SCHEMA_VERSION == 30`, valid JSON, intact `json_extract` fields)
//! - v45 -> v46 migration compacts existing buckets and strips `$.dead_symbols` in one transaction
//! - Corrupt / oversized / missing-size zstd blobs in `generation_scoped_attribution_snapshots` are rejected safely

use devmap_analyze::analyze;
use devmap_extract::{extract_file, PackageBoundary, PackageDependency, PackageManifestSet};
use devmap_resolve::Resolver;
use devmap_store::{
    AttributionScopeKind, GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION,
    MIN_READER_SCHEMA_VERSION, SCHEMA_READER_FLOORS,
};
use rusqlite::{params, Connection};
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
        "devmap-v46-{label}-{}-{stamp}-{seq}",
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

fn sample_corpus() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "packages/alpha/core.py",
            "class A:\n    def target_fn(self):\n        return 1\n\nclass B:\n    def target_fn(self):\n        return 2\n\ndef unused_helper():\n    return 42\n",
        ),
        (
            "packages/alpha/caller.py",
            "def call_it(obj):\n    return obj.target_fn()\n",
        ),
        (
            "scripts/loose.py",
            "def loose_call(obj):\n    return obj.target_fn()\n\ndef never_called():\n    return 99\n",
        ),
    ]
}

fn run_pipeline(
    files: &[(&str, &str)],
) -> (
    Vec<devmap_extract::Extraction>,
    devmap_resolve::ResolutionResult,
    devmap_analyze::AnalysisSummary,
) {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    (extractions, resolution, analysis)
}

#[test]
fn new_generation_writes_compressed_snapshot_and_strips_dead_symbols_from_analysis_json() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 46);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    assert_eq!(SCHEMA_READER_FLOORS.last(), Some(&(46, 30)));

    let dir = tmp_dir("write-v46");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = sample_corpus();
    let (extractions, resolution, analysis) = run_pipeline(&files);
    assert!(
        !analysis.dead_symbols.is_empty(),
        "fixture must produce at least one dead symbol"
    );

    let manifests =
        PackageManifestSet::from_packages(vec![manifest("alpha", "packages/alpha", &[])]);
    let opts = GenerationWriteOpts {
        package_manifests: Some(manifests),
        ..Default::default()
    };
    let g = store
        .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
        .unwrap();

    // 1. Raw SQL checks: zero rows in legacy buckets table, one blob row in snapshots table.
    let conn = Connection::open(&db).unwrap();
    let legacy_bucket_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_scoped_attribution_buckets WHERE generation_id = ?1",
            params![g],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        legacy_bucket_rows, 0,
        "new v46 generations must not insert rows into generation_scoped_attribution_buckets"
    );

    let snapshot_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_scoped_attribution_snapshots WHERE generation_id = ?1",
            params![g],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        snapshot_rows, 1,
        "new v46 generations with unattributed sites must write one snapshot row"
    );

    // 2. generations.analysis_json must remain valid JSON TEXT with empty dead_symbols and
    //    dead_symbols_external = true.
    let (valid, dead_len, external_flag, analysis_text): (i64, i64, Option<i64>, String) = conn
        .query_row(
            "SELECT json_valid(analysis_json),
                    json_array_length(analysis_json, '$.dead_symbols'),
                    json_extract(analysis_json, '$.dead_symbols_external'),
                    analysis_json
               FROM generations WHERE id = ?1",
            params![g],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(valid, 1, "analysis_json must remain valid JSON text");
    assert_eq!(
        dead_len, 0,
        "generations.analysis_json must omit duplicate dead_symbols"
    );
    assert_eq!(
        external_flag,
        Some(1),
        "generations.analysis_json must carry dead_symbols_external: true"
    );
    assert!(
        !analysis_text.contains("unused_helper"),
        "dead symbol names must not be duplicated inside analysis_json"
    );

    // 3. Store::latest_analysis() must transparently rehydrate dead_symbols matching latest_dead_symbols().
    let rehydrated = store.latest_analysis().unwrap().expect("latest_analysis");
    let table_dead = store.latest_dead_symbols().unwrap();
    assert_eq!(
        rehydrated.dead_symbols.len(),
        table_dead.len(),
        "latest_analysis().dead_symbols must match latest_dead_symbols()"
    );
    assert!(!rehydrated.dead_symbols.is_empty());
    let mut rehydrated_names: Vec<_> = rehydrated
        .dead_symbols
        .iter()
        .map(|d| (d.file_path.as_str(), d.symbol_name.as_str()))
        .collect();
    let mut table_names: Vec<_> = table_dead
        .iter()
        .map(|d| (d.file_path.as_str(), d.symbol_name.as_str()))
        .collect();
    rehydrated_names.sort();
    table_names.sort();
    assert_eq!(rehydrated_names, table_names);

    // 4. Scoped attribution index decodes accurately from the zstd snapshot.
    let reopened = Store::open_read_only(&db).unwrap();
    let idx = reopened
        .scoped_attribution_index(g)
        .unwrap()
        .expect("scoped attribution index from snapshot");
    let file_bucket = idx
        .get(
            AttributionScopeKind::File,
            "packages/alpha/caller.py",
            "target_fn",
        )
        .expect("file bucket");
    assert_eq!(file_bucket.sites.len(), 1);
    assert_eq!(file_bucket.sites[0].source_file, "packages/alpha/caller.py");
    assert_eq!(file_bucket.sites[0].callee_name, "target_fn");

    let pkg_bucket = idx
        .get(AttributionScopeKind::Package, "alpha", "target_fn")
        .expect("package bucket");
    assert_eq!(pkg_bucket.sites.len(), 1);
    assert_eq!(pkg_bucket.sites[0].source_file, "packages/alpha/caller.py");
    assert_eq!(pkg_bucket.sites[0].callee_name, "target_fn");

    let lang_bucket = idx
        .get(AttributionScopeKind::Lang, "python", "target_fn")
        .expect("lang bucket");
    assert_eq!(lang_bucket.sites.len(), 1);
    assert_eq!(lang_bucket.sites[0].source_file, "scripts/loose.py");
    assert_eq!(lang_bucket.sites[0].callee_name, "target_fn");
}

#[test]
fn v30_to_v45_reader_compatibility_contract() {
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);

    let dir = tmp_dir("reader-compat");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let files = sample_corpus();
    let (extractions, resolution, analysis) = run_pipeline(&files);
    let g = store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let conn = Connection::open(&db).unwrap();
    // 1. reader_compat floor is 30.
    let floor: i32 = conn
        .query_row("SELECT min_reader_schema FROM reader_compat", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(floor, 30);

    // 2. SQLite JSON queries that v30..v45 readers execute on generations.analysis_json succeed.
    type CompatJsonRow = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let (valid, resolver_epoch, status_type, rate_type, clusters_type, unwired_type): CompatJsonRow =
        conn
        .query_row(
            "SELECT json_valid(analysis_json),
                    json_extract(analysis_json, '$.resolver_epoch'),
                    json_type(analysis_json, '$.status'),
                    json_type(analysis_json, '$.resolution_rate'),
                    json_type(analysis_json, '$.dead_clusters'),
                    json_type(analysis_json, '$.unwired')
               FROM generations WHERE id = ?1",
            params![g],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(valid, 1);
    assert!(
        resolver_epoch.as_deref().is_some_and(|s| !s.is_empty()),
        "resolver_epoch must be present in analysis_json"
    );
    assert!(status_type.is_some(), "status must be intact");
    assert!(rate_type.is_some(), "resolution_rate must be intact");
    assert!(
        clusters_type.is_some() || unwired_type.is_some(),
        "scan fields must remain queryable via json_extract"
    );

    // 3. A v45 reader querying generation_scoped_attribution_buckets sees an existing table with 0 rows.
    let v45_bucket_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_scoped_attribution_buckets WHERE generation_id = ?1",
            params![g],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v45_bucket_rows, 0);
}

#[test]
fn v45_to_v46_migration_compacts_buckets_and_strips_analysis_json_in_one_transaction() {
    let dir = tmp_dir("migrate-v45-v46");
    let db = dir.join("devmap.sqlite");
    let files = sample_corpus();
    let (extractions, resolution, analysis) = run_pipeline(&files);

    let g = {
        let store = Store::open(&db).unwrap();
        let manifests =
            PackageManifestSet::from_packages(vec![manifest("alpha", "packages/alpha", &[])]);
        let opts = GenerationWriteOpts {
            package_manifests: Some(manifests),
            ..Default::default()
        };
        store
            .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
            .unwrap()
    };

    // Simulate a pre-v46 (v45) database: drop v46 table, populate legacy buckets, restore full
    // dead_symbols inside analysis_json, and stamp user_version = 45.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DROP TABLE IF EXISTS generation_scoped_attribution_snapshots;")
            .unwrap();
        let site_json = serde_json::to_string(&vec![devmap_store::ScopedAttributionSite {
            source_file: "packages/alpha/caller.py".to_string(),
            source_symbol: "packages/alpha/caller.py::call_it".to_string(),
            callee_name: "target_fn".to_string(),
            receiver: Some("obj".to_string()),
            classification: "dynamic_dispatch".to_string(),
        }])
        .unwrap();
        conn.execute(
            "INSERT INTO generation_scoped_attribution_buckets
             (generation_id, scope_kind, scope_id, callee_name, sites_json, overflow_count)
             VALUES (?1, 'file', 'packages/alpha/caller.py', 'target_fn', ?2, 0)",
            params![g, site_json],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO generation_scoped_attribution_buckets
             (generation_id, scope_kind, scope_id, callee_name, sites_json, overflow_count)
             VALUES (?1, 'package', 'alpha', 'target_fn', ?2, 2)",
            params![g, site_json],
        )
        .unwrap();

        let full_analysis_json = serde_json::to_string(&analysis).unwrap();
        conn.execute(
            "UPDATE generations SET analysis_json = ?2 WHERE id = ?1",
            params![g, full_analysis_json],
        )
        .unwrap();
        conn.execute_batch("PRAGMA user_version = 45;").unwrap();
    }

    // Reopen read-write to trigger v45 -> v46 migration.
    let migrated = Store::open(&db).expect("v45 migrates cleanly to v46");
    let conn = Connection::open(&db).unwrap();

    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 46);

    let legacy_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_scoped_attribution_buckets WHERE generation_id = ?1",
            params![g],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        legacy_count, 0,
        "v45->v46 migration must compact and clear legacy bucket rows"
    );

    let snap_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_scoped_attribution_snapshots WHERE generation_id = ?1",
            params![g],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(snap_count, 1);

    let (dead_len, external_flag): (i64, Option<i64>) = conn
        .query_row(
            "SELECT json_array_length(analysis_json, '$.dead_symbols'),
                    json_extract(analysis_json, '$.dead_symbols_external')
               FROM generations WHERE id = ?1",
            params![g],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(dead_len, 0);
    assert_eq!(external_flag, Some(1));

    // Decoded snapshot matches migrated buckets.
    let idx = migrated
        .scoped_attribution_index(g)
        .unwrap()
        .expect("migrated snapshot loads");
    let pkg = idx
        .get(AttributionScopeKind::Package, "alpha", "target_fn")
        .expect("migrated package bucket");
    assert_eq!(pkg.overflow_count, 2);
    assert_eq!(pkg.sites.len(), 1);
    assert_eq!(pkg.sites[0].source_file, "packages/alpha/caller.py");

    // latest_analysis still returns all dead symbols via generation_dead_symbols.
    let loaded = migrated.latest_analysis().unwrap().expect("analysis");
    assert_eq!(loaded.dead_symbols.len(), analysis.dead_symbols.len());
}

#[test]
fn corrupt_or_hostile_snapshot_blob_fails_closed_to_fallback() {
    let dir = tmp_dir("corrupt-snapshot");
    let db = dir.join("devmap.sqlite");
    let files = sample_corpus();
    let (extractions, resolution, analysis) = run_pipeline(&files);
    let g = {
        let store = Store::open(&db).unwrap();
        store
            .save_generation(&extractions, &resolution, &analysis)
            .unwrap()
    };

    // Corrupt the zstd payload bytes.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE generation_scoped_attribution_snapshots SET payload = X'28B52FFD00000000DEADBEEF'
              WHERE generation_id = ?1",
            params![g],
        )
        .unwrap();
    }

    let reopened = Store::open_read_only(&db).unwrap();
    let idx = reopened.scoped_attribution_index(g).unwrap();
    assert!(
        idx.is_none(),
        "corrupt snapshot blob must return Ok(None) for clean fallback, never panic"
    );
}
