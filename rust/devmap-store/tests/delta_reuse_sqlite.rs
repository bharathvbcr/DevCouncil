//! Integration tests for SQLite-backed delta reuse (`delta_resolution_meta` +
//! `delta_file_state`) migration, incremental row updates, and tiered FTS5
//! health probes.

use std::collections::BTreeMap;
use std::path::PathBuf;

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::resolver::SeamIndexState;
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::{
    encode_resolver_snapshot_zst, encode_seam_state_zst, serialize_delta_limits_json,
    serialize_delta_usage_json, DeltaGenerationPersist, GenerationWriteOpts, Store,
};
use rusqlite::Connection;

fn scratch_db(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-delta-sqlite-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("devmap.sqlite")
}

#[test]
fn pre_migration_store_heals_delta_tables_falls_back_cleanly_and_updates_only_affected_rows() {
    let db = scratch_db("migration-and-incremental");
    let store = Store::open(&db).unwrap();

    let ext_a = extract_file("src/a.py", "def fa():\n    return 1\n");
    let ext_b = extract_file("src/b.py", "def fb():\n    return 2\n");
    let ext_c = extract_file("src/c.py", "def fc():\n    return 3\n");
    let exts1 = vec![ext_a.clone(), ext_b.clone(), ext_c.clone()];

    let mut resolver1 = Resolver::new();
    resolver1.index_extractions(&exts1);
    let res1 = resolver1.resolve_all(&exts1).unwrap();
    let ana1 = analyze(&exts1, &res1);
    store
        .save_generation_with_opts(&exts1, &res1, &ana1, GenerationWriteOpts::default())
        .unwrap();
    drop(store);

    // Simulate a pre-migration store that lacks the new additive delta tables.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP TABLE IF EXISTS delta_file_state;
             DROP TABLE IF EXISTS delta_resolution_meta;",
        )
        .unwrap();
    }

    // Reopening heals the additive tables without bumping user_version, and
    // delta eligibility fails closed so the next build runs a full build.
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    assert!(
        store.check_delta_state_eligible(&limits).is_err(),
        "pre-migration store without delta metadata must fall back to full build"
    );
    assert_eq!(store.delta_file_state_count().unwrap(), 0);

    // Full build populates delta_resolution_meta and all 3 delta_file_state rows.
    let mut deps_all: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for ext in &exts1 {
        deps_all.insert(ext.file_path.clone(), vec![101, 202]);
    }
    let seam1 = SeamIndexState::from_extractions(&exts1);
    let delta_full = DeltaGenerationPersist {
        resolver_snapshot_blob: encode_resolver_snapshot_zst(&resolver1).unwrap(),
        seam_state_blob: encode_seam_state_zst(&seam1).unwrap(),
        limits_json: serialize_delta_limits_json(&limits).unwrap(),
        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
        affected_file_deps: deps_all,
        full_replace_file_state: true,
    };
    let gen2 = store
        .save_generation_with_opts(
            &exts1,
            &res1,
            &ana1,
            GenerationWriteOpts {
                delta_state: Some(delta_full),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        store.check_delta_state_eligible(&limits).is_ok(),
        "full build must populate eligible SQLite delta state"
    );
    assert_eq!(store.delta_file_state_count().unwrap(), 3);
    assert_eq!(store.delta_file_state_count_at_generation(gen2).unwrap(), 3);

    // Incremental build touching only `src/a.py` updates ONLY 1 row in
    // `delta_file_state`, leaving the other 2 untouched at `gen2`.
    let ext_a2 = extract_file("src/a.py", "def fa():\n    return 42\n");
    let exts2 = vec![ext_a2, ext_b, ext_c];
    let mut resolver2 = Resolver::new();
    resolver2.index_extractions(&exts2);
    let res2 = resolver2.resolve_all(&exts2).unwrap();
    let ana2 = analyze(&exts2, &res2);
    let mut deps_inc = BTreeMap::new();
    deps_inc.insert("src/a.py".to_string(), vec![303]);
    let seam2 = SeamIndexState::from_extractions(&exts2);
    let delta_inc = DeltaGenerationPersist {
        resolver_snapshot_blob: encode_resolver_snapshot_zst(&resolver2).unwrap(),
        seam_state_blob: encode_seam_state_zst(&seam2).unwrap(),
        limits_json: serialize_delta_limits_json(&limits).unwrap(),
        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
        affected_file_deps: deps_inc,
        full_replace_file_state: false,
    };
    let gen3 = store
        .save_generation_with_opts(
            &exts2,
            &res2,
            &ana2,
            GenerationWriteOpts {
                affected_paths: vec!["src/a.py".to_string()],
                architecture: Some(devmap_store::derive_generation_architecture(
                    0, &exts2, &res2, &ana2,
                )),
                delta_state: Some(delta_inc),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(store.delta_file_state_count().unwrap(), 3);
    assert_eq!(
        store.delta_file_state_count_at_generation(gen3).unwrap(),
        1,
        "incremental delta write must update only affected delta_file_state rows"
    );
    assert_eq!(
        store.delta_file_state_count_at_generation(gen2).unwrap(),
        2,
        "unaffected delta_file_state rows must stay untouched at the prior generation"
    );
    assert!(store.check_delta_state_eligible(&limits).is_ok());

    // Verify SQLite-backed loaders reconstruct meta, edges, and extractions.
    let loaded_meta = store.load_delta_resolution_meta().unwrap();
    assert_eq!(
        loaded_meta.file_index_deps.get("src/a.py"),
        Some(&vec![303])
    );
    assert_eq!(
        loaded_meta.file_index_deps.get("src/b.py"),
        Some(&vec![101, 202])
    );
    let (loaded_edges, _wired_to) = store.load_delta_resolution_edges().unwrap();
    assert_eq!(loaded_edges.edges.len(), res2.edges.len());
    let loaded_exts = store.load_delta_analysis_extractions().unwrap();
    assert_eq!(loaded_exts.len(), 3);

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn tiered_fts5_fast_probe_skips_deep_scan_and_catches_config_and_zero_hit_corruption() {
    let db = scratch_db("tiered-fts-fast");
    let store = Store::open(&db).unwrap();
    let exts = vec![
        extract_file("src/alpha.py", "def alpha_func():\n    return 1\n"),
        extract_file("src/beta.py", "def beta_func():\n    return alpha_func()\n"),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let res = resolver.resolve_all(&exts).unwrap();
    let ana = analyze(&exts, &res);
    store
        .save_generation_with_opts(&exts, &res, &ana, GenerationWriteOpts::default())
        .unwrap();
    drop(store);

    // Clear the integrity watermark to simulate a store whose watermark is
    // absent or invalidated — fast probe must STILL avoid the deep FTS5 scan.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM fts_integrity_watermark", [])
            .unwrap();
    }

    let store = Store::open(&db).unwrap();
    let deep_before = store.fts_deep_check_calls();
    assert!(
        store.search_index_fast_probe().unwrap().is_none(),
        "healthy store must pass fast FTS5 probe"
    );
    assert_eq!(
        store.fts_deep_check_calls(),
        deep_before,
        "fast probe must never invoke deep check_full_text_index_integrity"
    );
    let health = store.store_health().unwrap();
    assert!(health.search_index_damage.is_none());
    assert_eq!(
        store.fts_deep_check_calls(),
        deep_before,
        "store_health hot path must use fast FTS5 probe"
    );

    // Deep probe (`--full` path) bypasses watermark and runs the deep check.
    assert!(store.search_index_damage_deep().unwrap().is_none());
    assert!(
        store.fts_deep_check_calls() > deep_before,
        "search_index_damage_deep must run check_full_text_index_integrity"
    );
    // Corrupt `nodes_fts_config` via a second connection: fast probe must
    // detect it without running the deep check.
    let deep_before_corrupt = store.fts_deep_check_calls();
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM nodes_fts_config", []).unwrap();
    }
    let fast_damage = store.search_index_fast_probe().unwrap();
    assert!(
        fast_damage.is_some(),
        "fast FTS5 probe must catch empty/corrupt nodes_fts_config"
    );
    assert_eq!(
        store.fts_deep_check_calls(),
        deep_before_corrupt,
        "fast probe detection of nodes_fts_config corruption must stay in fast tier"
    );
    drop(store);

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn resolver_snapshot_sidecar_enforces_empty_sql_blob_retention_vacuum_and_fail_closed_digest() {
    let db = scratch_db("sidecar-retention-vacuum");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let manifests = devmap_extract::ProjectManifests::default();
    let sidecar_path = store
        .resolver_snapshot_sidecar_path()
        .expect("file-backed store must have resolver snapshot sidecar path");

    let ext_a = extract_file("src/a.py", "def fa():\n    return 1\n");
    let ext_b = extract_file("src/b.py", "def fb():\n    return fa()\n");
    let ext_c = extract_file("src/c.py", "def fc():\n    return fb()\n");
    let exts_cold = vec![ext_a, ext_b.clone(), ext_c.clone()];

    let run_build =
        |exts: &[devmap_extract::model::Extraction], affected: Vec<String>, full_replace: bool| {
            let mut resolver = Resolver::new();
            resolver.index_project_manifests(&manifests);
            resolver.index_extractions(exts);
            let res = resolver.resolve_all(exts).unwrap();
            let ana = analyze(exts, &res);
            let mut deps = BTreeMap::new();
            if full_replace {
                for ext in exts {
                    deps.insert(ext.file_path.clone(), vec![10, 20, 30, 40, 50, 60, 70, 80]);
                }
            } else {
                for path in &affected {
                    deps.insert(path.clone(), vec![11, 22, 33, 44, 55, 66, 77, 88]);
                }
            }
            let seam = SeamIndexState::from_extractions(exts);
            let delta = DeltaGenerationPersist {
                resolver_snapshot_blob: encode_resolver_snapshot_zst(&resolver).unwrap(),
                seam_state_blob: encode_seam_state_zst(&seam).unwrap(),
                limits_json: serialize_delta_limits_json(&limits).unwrap(),
                usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                affected_file_deps: deps,
                full_replace_file_state: full_replace,
            };
            let architecture = if affected.is_empty() {
                None
            } else {
                Some(devmap_store::derive_generation_architecture(
                    0, exts, &res, &ana,
                ))
            };
            store
                .save_generation_with_opts(
                    exts,
                    &res,
                    &ana,
                    GenerationWriteOpts {
                        affected_paths: affected,
                        architecture,
                        delta_state: Some(delta),
                        ..Default::default()
                    },
                )
                .unwrap()
        };

    // Place a dead-PID orphaned temp file to verify it is swept on write.
    let orphan_tmp = sidecar_path
        .parent()
        .unwrap()
        .join("resolver-snapshot.bin.zst.tmp.99999999.0");
    std::fs::write(&orphan_tmp, b"stale temp bytes").unwrap();

    // 1. Cold build (generation 1)
    run_build(&exts_cold, Vec::new(), true);
    assert!(
        !orphan_tmp.exists(),
        "dead-PID orphaned resolver snapshot temp file must be swept"
    );
    assert!(
        sidecar_path.is_file(),
        "resolver snapshot sidecar must be created beside devmap.sqlite"
    );
    store.check_delta_state_eligible(&limits).unwrap();
    store.load_delta_resolver(&manifests).unwrap();

    // 2. inc1 (generation 2)
    let ext_a_inc1 = extract_file("src/a.py", "def fa():\n    return 2\n");
    let exts_inc1 = vec![ext_a_inc1.clone(), ext_b.clone(), ext_c.clone()];
    run_build(&exts_inc1, vec!["src/a.py".to_string()], false);
    assert!(store.check_delta_state_eligible(&limits).is_ok());

    // 3. inc2 (generation 3 -> enforce DELTA_PRUNE_HIGH_WATER == GENERATION_RETENTION == 2)
    let ext_b_inc2 = extract_file("src/b.py", "def fb():\n    return fa() + 1\n");
    let exts_inc2 = vec![ext_a_inc1, ext_b_inc2, ext_c];
    run_build(&exts_inc2, vec!["src/b.py".to_string()], false);
    assert_eq!(devmap_store::DELTA_PRUNE_HIGH_WATER, 2);
    assert!(
        store.generation_count().unwrap() > devmap_store::DELTA_PRUNE_HIGH_WATER,
        "inc2 must exceed DELTA_PRUNE_HIGH_WATER so narrow delta builds prune back to 2"
    );
    store
        .prune_generations_keeping(devmap_store::GENERATION_RETENTION, &[])
        .unwrap();
    store.prune_extraction_cache().unwrap();
    store.vacuum_if_needed().unwrap();

    assert_eq!(store.generation_count().unwrap(), 2);

    // Verify SQLite invariants: empty resolver_snapshot_blob, compressed deps_blob,
    // and freelist_count * page_size < 16 MiB.
    {
        let conn = Connection::open(&db).unwrap();
        let blob_len: i64 = conn
            .query_row(
                "SELECT length(resolver_snapshot_blob) FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            blob_len, 0,
            "delta_resolution_meta.resolver_snapshot_blob must be empty (x'')"
        );

        let deps_blob: Vec<u8> = conn
            .query_row("SELECT deps_blob FROM delta_file_state LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            deps_blob.starts_with(b"DMDP"),
            "delta_file_state.deps_blob must use dictionary+zstd DMDP encoding"
        );

        let freelist_count: i64 = conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        assert!(
            freelist_count * page_size < Store::VACUUM_FREELIST_MIN_BYTES,
            "freelist bytes ({}) must stay below 16 MiB floor",
            freelist_count * page_size
        );
    }

    // Verify compressed deps_blob decodes cleanly via load_delta_resolution_meta.
    let meta = store.load_delta_resolution_meta().unwrap();
    assert_eq!(
        meta.file_index_deps.get("src/b.py"),
        Some(&vec![11, 22, 33, 44, 55, 66, 77, 88])
    );

    // No leftover temp files in directory.
    let lingering_temps: Vec<_> = std::fs::read_dir(sidecar_path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("resolver-snapshot.bin.zst.tmp.")
        })
        .collect();
    assert!(
        lingering_temps.is_empty(),
        "no temp files should remain after commit: {lingering_temps:?}"
    );

    // Corrupt sidecar (append trailing garbage): both eligibility and load must fail closed.
    let valid_bytes = std::fs::read(&sidecar_path).unwrap();
    let mut trailing = valid_bytes.clone();
    trailing.extend_from_slice(b"junk");
    std::fs::write(&sidecar_path, &trailing).unwrap();
    assert!(
        store.check_delta_state_eligible(&limits).is_err(),
        "corrupted sidecar must fail eligibility check"
    );
    assert!(
        store.load_delta_resolver(&manifests).is_err(),
        "corrupted sidecar must fail load_delta_resolver"
    );

    // Truncated sidecar must fail closed.
    std::fs::write(&sidecar_path, &valid_bytes[..valid_bytes.len() / 2]).unwrap();
    assert!(store.check_delta_state_eligible(&limits).is_err());
    assert!(store.load_delta_resolver(&manifests).is_err());

    // Missing sidecar must fail closed.
    std::fs::remove_file(&sidecar_path).unwrap();
    assert!(store.check_delta_state_eligible(&limits).is_err());
    assert!(store.load_delta_resolver(&manifests).is_err());

    // Restore valid sidecar and verify recovery.
    std::fs::write(&sidecar_path, &valid_bytes).unwrap();
    assert!(store.check_delta_state_eligible(&limits).is_ok());
    assert!(store.load_delta_resolver(&manifests).is_ok());

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
