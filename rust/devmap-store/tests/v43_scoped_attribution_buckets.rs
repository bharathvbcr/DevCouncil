//! Integration tests for schema v43 `generation_scoped_attribution_buckets`:
//! - Schema version and v30 read-only reader floor compatibility
//! - Explained classes never enter `generation_scoped_attribution_buckets`
//! - Bounded top-`SUMMARY_UNATTRIBUTED_SITES_PER_KEY` sample sites + exact `overflow_count`
//! - Package-scoped (`package`) vs unpackaged (`lang`) bucketing + `file` bucketing
//! - Generation pruning deletes the stored `attribution_chunks` runs
//! - Incremental generation updates and `DeltaStore` scoped bucket round-trip / cascade

use devmap_analyze::analyze;
use devmap_extract::{extract_file, PackageBoundary, PackageDependency, PackageManifestSet};
use devmap_resolve::{Resolver, UNATTRIBUTED_LABELS};
use devmap_store::{
    AttributionScopeKind, DeltaStore, GenerationWriteOpts, ScopedAttributionBucket,
    ScopedBucketKey, Store, CURRENT_SCHEMA_VERSION, GENERATION_RETENTION,
    MIN_READER_SCHEMA_VERSION, SCHEMA_READER_FLOORS, SUMMARY_UNATTRIBUTED_SITES_PER_KEY,
};
use rusqlite::Connection;
use std::collections::BTreeMap;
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
        "devmap-v43-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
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

#[test]
fn schema_version_and_reader_floor_stay_v30_compatible() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 47);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 47);
    assert_eq!(SCHEMA_READER_FLOORS.last(), Some(&(47, 47)));

    let dir = tmp_dir("compat");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let files = vec![("src/a.py", "def run():\n    return 1\n")];
    let (extractions, resolution, analysis) = run_pipeline(&files);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    // A read-only open succeeds without write permissions or sidecar mutations.
    let ro = Store::open_read_only(&db).unwrap();
    let g = ro.latest_generation_id().unwrap().unwrap();
    // Generation with zero unattributed calls has no bucket rows (returns None).
    let idx = ro.scoped_attribution_index(g).unwrap();
    assert!(idx.is_none());
}

#[test]
fn explained_classes_never_enter_buckets_and_overflow_is_exact() {
    let dir = tmp_dir("explained-overflow");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    // 7 distinct files calling `obj.target_fn()` -> 7 unattributed sites for
    // `target_fn` in package `pkg/alpha`, exceeding SUMMARY_UNATTRIBUTED_SITES_PER_KEY (4)
    // with overflow_count == 3. Also include `obj.no_such_method()` (NoNamesake)
    // and `len(x)` (Builtin) which must NEVER enter any bucket.
    let files = vec![
        (
            "packages/alpha/core.py",
            "class A:\n    def target_fn(self):\n        return 1\nclass B:\n    def target_fn(self):\n        return 2\n",
        ),
        (
            "packages/alpha/c1.py",
            "def f1(obj, x):\n    len(x)\n    obj.no_such_method()\n    return obj.target_fn()\n",
        ),
        (
            "packages/alpha/c2.py",
            "def f2(obj):\n    return obj.target_fn()\n",
        ),
        (
            "packages/alpha/c3.py",
            "def f3(obj):\n    return obj.target_fn()\n",
        ),
        (
            "packages/alpha/c4.py",
            "def f4(obj):\n    return obj.target_fn()\n",
        ),
        (
            "packages/alpha/c5.py",
            "def f5(obj):\n    return obj.target_fn()\n",
        ),
        (
            "packages/alpha/c6.py",
            "def f6(obj):\n    return obj.target_fn()\n",
        ),
        (
            "packages/alpha/c7.py",
            "def f7(obj):\n    return obj.target_fn()\n",
        ),
        (
            "scripts/unpackaged.py",
            "def loose(obj):\n    return obj.target_fn()\n",
        ),
    ];

    let (extractions, resolution, analysis) = run_pipeline(&files);
    let manifests =
        PackageManifestSet::from_packages(vec![manifest("alpha", "packages/alpha", &[])]);
    let opts = GenerationWriteOpts {
        package_manifests: Some(manifests),
        ..Default::default()
    };
    let g = store
        .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
        .unwrap();

    let index = store
        .scoped_attribution_index(g)
        .unwrap()
        .expect("generation present");

    // Package bucket for `alpha` / `target_fn` is capped at 4 with overflow_count = 3.
    let pkg_bucket = index
        .get(AttributionScopeKind::Package, "alpha", "target_fn")
        .expect("package bucket for alpha/target_fn");
    assert_eq!(pkg_bucket.sites.len(), SUMMARY_UNATTRIBUTED_SITES_PER_KEY);
    assert_eq!(pkg_bucket.overflow_count, 3);
    assert!(pkg_bucket.is_truncated());
    for site in &pkg_bucket.sites {
        assert!(
            UNATTRIBUTED_LABELS.contains(&site.classification.as_str()),
            "unexpected classification in bucket: {}",
            site.classification
        );
    }

    // File bucket for `packages/alpha/c1.py` / `target_fn` has 1 site, 0 overflow.
    let file_bucket = index
        .get(
            AttributionScopeKind::File,
            "packages/alpha/c1.py",
            "target_fn",
        )
        .expect("file bucket for c1.py/target_fn");
    assert_eq!(file_bucket.sites.len(), 1);
    assert_eq!(file_bucket.overflow_count, 0);

    // Unpackaged file `scripts/unpackaged.py` falls into `('lang', 'python')`.
    let lang_bucket = index
        .get(AttributionScopeKind::Lang, "python", "target_fn")
        .expect("lang bucket for python/target_fn");
    assert_eq!(lang_bucket.sites.len(), 1);
    assert_eq!(lang_bucket.sites[0].source_file, "scripts/unpackaged.py");
    assert_eq!(lang_bucket.overflow_count, 0);

    // Explained classes (`Builtin` len, `NoNamesake` no_such_method) must never appear.
    assert!(index
        .get(AttributionScopeKind::Package, "alpha", "no_such_method")
        .is_none());
    assert!(index
        .get(AttributionScopeKind::Package, "alpha", "len")
        .is_none());
}

#[test]
fn pruning_deletes_old_generation_scoped_attribution_buckets() {
    let dir = tmp_dir("prune");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = vec![
        (
            "src/core.py",
            "class A:\n    def ping(self):\n        return 1\nclass B:\n    def ping(self):\n        return 2\n",
        ),
        ("src/caller.py", "def call_it(x):\n    return x.ping()\n"),
    ];
    let (extractions, resolution, analysis) = run_pipeline(&files);

    let mut gens = Vec::new();
    for _ in 0..=(GENERATION_RETENTION + 1) {
        let g = store
            .save_generation(&extractions, &resolution, &analysis)
            .unwrap();
        gens.push(g);
    }
    store
        .prune_generations_except_latest(GENERATION_RETENTION)
        .unwrap();

    let pruned = gens[0];
    let latest = *gens.last().unwrap();

    let conn = Connection::open(&db).unwrap();
    let pruned_rows: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(bucket_count), 0) FROM attribution_chunks
              WHERE valid_from <= ?1 AND (valid_to IS NULL OR valid_to > ?1)
                AND EXISTS (SELECT 1 FROM generations WHERE id = ?1)",
            [pruned],
            |r| r.get(0),
        )
        .unwrap();
    let latest_rows: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(bucket_count), 0) FROM attribution_chunks
              WHERE valid_from <= ?1 AND (valid_to IS NULL OR valid_to > ?1)
                AND EXISTS (SELECT 1 FROM generations WHERE id = ?1)",
            [latest],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pruned_rows, 0, "pruned generation buckets must be deleted");
    assert!(
        store.scoped_attribution_index(pruned).unwrap().is_none(),
        "a pruned generation has no buckets to read"
    );
    // One run serves every generation it is valid for; what a prune takes is a
    // run that ended before the oldest one kept.
    let unreachable: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM attribution_chunks
              WHERE valid_to <= (SELECT MIN(id) FROM generations)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unreachable, 0, "no run outlives every generation it served");
    assert!(latest_rows > 0, "latest generation buckets must remain");
}

#[test]
fn incremental_generation_and_delta_store_buckets_stay_accurate() {
    let dir = tmp_dir("incremental-delta");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    // Generation 1: caller in pkg alpha calls `x.ping()`.
    let files_v1 = vec![
        (
            "packages/alpha/core.py",
            "class A:\n    def ping(self):\n        return 1\nclass B:\n    def ping(self):\n        return 2\n",
        ),
        (
            "packages/alpha/caller.py",
            "def call_it(x):\n    return x.ping()\n",
        ),
    ];
    let (ext1, res1, ana1) = run_pipeline(&files_v1);
    let manifests_v1 =
        PackageManifestSet::from_packages(vec![manifest("alpha", "packages/alpha", &[])]);
    let opts1 = GenerationWriteOpts {
        package_manifests: Some(manifests_v1),
        ..Default::default()
    };
    let g1 = store
        .save_generation_with_opts(&ext1, &res1, &ana1, opts1)
        .unwrap();
    assert!(store
        .scoped_attribution_index(g1)
        .unwrap()
        .unwrap()
        .get(AttributionScopeKind::Package, "alpha", "ping")
        .is_some());

    // Generation 2: caller stops calling `x.ping()`.
    let files_v2 = vec![
        (
            "packages/alpha/core.py",
            "class A:\n    def ping(self):\n        return 1\nclass B:\n    def ping(self):\n        return 2\n",
        ),
        ("packages/alpha/caller.py", "def call_it(x):\n    return 0\n"),
    ];
    let (ext2, res2, ana2) = run_pipeline(&files_v2);
    let manifests_v2 =
        PackageManifestSet::from_packages(vec![manifest("alpha", "packages/alpha", &[])]);
    let opts2 = GenerationWriteOpts {
        package_manifests: Some(manifests_v2),
        ..Default::default()
    };
    let g2 = store
        .save_generation_with_opts(&ext2, &res2, &ana2, opts2)
        .unwrap();
    assert!(store
        .scoped_attribution_index(g2)
        .unwrap()
        .and_then(|idx| idx
            .get(AttributionScopeKind::Package, "alpha", "ping")
            .cloned())
        .is_none());

    // DeltaStore round-trip and ON DELETE CASCADE on remove_clean_file.
    let delta_path = dir.join("delta.sqlite");
    let delta = DeltaStore::open(&delta_path).unwrap();
    let sample_ext = extract_file(
        "packages/alpha/caller.py",
        "def call_it(x):\n    return x.ping()\n",
    );
    delta
        .upsert_extracted_file("packages/alpha/caller.py", "hash-1", &sample_ext, &[], 1)
        .unwrap();
    let mut delta_buckets = BTreeMap::new();
    delta_buckets.insert(
        ScopedBucketKey::new(AttributionScopeKind::Package, "alpha", "ping"),
        ScopedAttributionBucket::default(),
    );
    delta
        .replace_scoped_attribution_buckets("packages/alpha/caller.py", &delta_buckets)
        .unwrap();
    let loaded = delta.load_scoped_attribution_buckets().unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].callee_name, "ping");

    // Removing the file from delta cascades and deletes its scoped attribution buckets.
    delta.remove_clean_file("packages/alpha/caller.py").unwrap();
    let after_remove = delta.load_scoped_attribution_buckets().unwrap();
    assert!(after_remove.is_empty());
}

/// A build that leaves the attribution inputs alone writes no bucket: v46 named
/// the previous generation's set instead of copying it, and since v47 the runs
/// stay open over it. Either way the buckets outlive the generation that wrote
/// them for as long as a retained one reads them, and no longer.
#[test]
fn unchanged_buckets_are_shared_and_outlive_the_generation_that_wrote_them() {
    let dir = tmp_dir("shared-set");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let core = "class A:\n    def ping(self):\n        return 1\nclass B:\n    def ping(self):\n        return 2\n";
    let calling = [
        ("src/core.py", core),
        ("src/caller.py", "def call_it(x):\n    return x.ping()\n"),
    ];
    let silent = [
        ("src/core.py", core),
        ("src/caller.py", "def call_it(x):\n    return 0\n"),
    ];
    let save = |files: &[(&str, &str)], affected: &[&str]| {
        let (extractions, resolution, analysis) = run_pipeline(files);
        let opts = GenerationWriteOpts {
            affected_paths: affected.iter().map(|path| path.to_string()).collect(),
            architecture: Some(devmap_store::derive_generation_architecture(
                0,
                &extractions,
                &resolution,
                &analysis,
            )),
            ..Default::default()
        };
        store
            .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
            .unwrap()
    };
    let conn = Connection::open(&db).unwrap();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    let read_by = |generation: u32| -> i64 {
        conn.query_row(
            "SELECT COALESCE(SUM(bucket_count), 0) FROM attribution_chunks
              WHERE valid_from <= ?1 AND (valid_to IS NULL OR valid_to > ?1)
                AND EXISTS (SELECT 1 FROM generations WHERE id = ?1)",
            [generation],
            |r| r.get(0),
        )
        .unwrap()
    };
    const RUNS: &str = "SELECT COUNT(*) FROM attribution_chunks";
    const WRITTEN_BY_FIRST: &str =
        "SELECT COUNT(*) FROM attribution_chunks WHERE valid_from = (SELECT MIN(valid_from) FROM attribution_chunks)";

    let first = save(&calling, &[]);
    let runs = count(RUNS);
    let written = read_by(first);
    assert!(
        runs > 0 && written > 0,
        "fixture precondition: there are buckets"
    );
    let mut latest = first;
    for _ in 0..=GENERATION_RETENTION {
        latest = save(&calling, &["src/caller.py"]);
        assert_eq!(read_by(latest), written, "carried, not rewritten");
    }
    assert_eq!(
        count(RUNS),
        runs,
        "one copy however many generations read it"
    );
    assert_eq!(count(WRITTEN_BY_FIRST), runs);

    // The generation that wrote the runs goes; the ones reading them do not.
    store
        .prune_generations_except_latest(GENERATION_RETENTION)
        .unwrap();
    assert_eq!(read_by(first), 0);
    assert_eq!(read_by(latest), written);
    assert_eq!(count(RUNS), runs);
    assert!(store
        .scoped_attribution_index(latest)
        .unwrap()
        .is_some_and(|index| index
            .get(AttributionScopeKind::Lang, "python", "ping")
            .is_some()));

    // An edit that changes the buckets ends the runs it replaces, and they are
    // reclaimed with their last reader.
    let before_edit = latest;
    for _ in 0..GENERATION_RETENTION {
        latest = save(&silent, &["src/caller.py"]);
    }
    assert!(
        count("SELECT COUNT(*) FROM attribution_chunks WHERE valid_to IS NOT NULL") > 0,
        "the edit ended at least one run"
    );
    assert!(store
        .scoped_attribution_index(latest)
        .unwrap()
        .is_none_or(|index| index
            .get(AttributionScopeKind::Lang, "python", "ping")
            .is_none()));
    store
        .prune_generations_except_latest(GENERATION_RETENTION)
        .unwrap();
    assert_eq!(read_by(before_edit), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM attribution_chunks WHERE valid_to IS NOT NULL"),
        0,
        "a run that ended before the oldest retained generation is gone"
    );
}
