//! Integration tests for SQLite-backed delta reuse (`delta_resolution_meta` +
//! `delta_file_state`) migration, incremental row updates, and tiered FTS5
//! health probes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::resolver::SeamIndexState;
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::{
    serialize_delta_limits_json, serialize_delta_usage_json, DeltaGenerationPersist,
    GenerationWriteOpts, Store,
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

    let manifests = devmap_extract::ProjectManifests::default();
    let mut resolver1 = Resolver::new();
    resolver1.index_project_manifests(&manifests);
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
            "DROP TABLE IF EXISTS delta_patch_prior_payloads;
             DROP TABLE IF EXISTS delta_patch_meta;
             DROP TABLE IF EXISTS delta_resolver_patches;
             DROP TABLE IF EXISTS delta_bucket_deps;
             DROP TABLE IF EXISTS delta_file_state;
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
    assert_eq!(store.delta_bucket_deps_count().unwrap(), 0);
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);

    // Full build populates delta_resolution_meta, all 3 delta_file_state rows,
    // and all 6 delta_bucket_deps rows.
    let mut deps_all: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for ext in &exts1 {
        deps_all.insert(ext.file_path.clone(), vec![101, 202]);
    }
    let seam1 = SeamIndexState::from_extractions(&exts1);
    let seam_entries1 = seam1
        .to_file_entries()
        .into_iter()
        .map(|(p, e)| (p, Some(e)))
        .collect();
    let delta_full = DeltaGenerationPersist {
        resolver_state_file: None,
        resolver_exported_shards: Some(resolver1.export_indexed_shards().unwrap()),
        resolver_delta_patch: None,
        seam_file_entries: seam_entries1,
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
    assert_eq!(store.delta_bucket_deps_count().unwrap(), 6);
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);

    // Incremental build touching only `src/a.py` updates ONLY 1 row in
    // `delta_file_state`, updates `delta_bucket_deps` only for `src/a.py`,
    // applies a bounded shard patch directly to `resolver-state.sqlite`, and
    // keeps `delta_resolution_meta.resolver_snapshot_blob` empty.
    let ext_a2 = extract_file("src/a.py", "def fa():\n    return 42\n");
    let exts2 = vec![ext_a2.clone(), ext_b, ext_c];
    let mut lazy_resolver = store.load_delta_resolver(&manifests).unwrap();
    let outcome = lazy_resolver.update_extractions_delta(
        std::slice::from_ref(&ext_a2),
        std::slice::from_ref(&ext_a),
        &[],
    );
    let resolver_mutated = match outcome {
        devmap_resolve::resolver::DeltaIndexOutcome::Applied { .. } => true,
        other => panic!("expected Applied, got {other:?}"),
    };
    let shard_patch = lazy_resolver
        .take_dirty_shard_patch(resolver_mutated)
        .unwrap();
    let res2 = lazy_resolver.resolve_all(&exts2).unwrap();
    drop(lazy_resolver);
    let ana2 = analyze(&exts2, &res2);
    let mut deps_inc = BTreeMap::new();
    deps_inc.insert("src/a.py".to_string(), vec![303]);
    let seam2 = SeamIndexState::from_extractions(&exts2);
    let mut seam_entries2 = BTreeMap::new();
    seam_entries2.insert("src/a.py".to_string(), seam2.file_entry("src/a.py"));
    let delta_inc = DeltaGenerationPersist {
        resolver_state_file: None,
        resolver_exported_shards: None,
        resolver_delta_patch: Some(shard_patch),
        seam_file_entries: seam_entries2,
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
    // `src/a.py` moved from [101, 202] -> [303] (1 row); b and c keep [101, 202] (4 rows).
    assert_eq!(store.delta_bucket_deps_count().unwrap(), 5);
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);
    assert!(store.check_delta_state_eligible(&limits).is_ok());

    // Confirm `delta_resolution_meta` advanced to `gen3` with an empty
    // `resolver_snapshot_blob` while `resolver-state.sqlite` holds the indexed state.
    {
        let conn = Connection::open(&db).unwrap();
        let (meta_gen, stored_blob): (i64, Vec<u8>) = conn
            .query_row(
                "SELECT generation_id, resolver_snapshot_blob FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(meta_gen, i64::from(gen3));
        assert!(
            stored_blob.is_empty(),
            "resolver_snapshot_blob must stay empty: indexed state lives in resolver-state.sqlite"
        );
        assert!(store.resolver_state_sidecar_path().unwrap().is_file());

        // Confirm `EXPLAIN QUERY PLAN` for `delta_bucket_deps` uses PRIMARY KEY search.
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT DISTINCT p.path
                   FROM delta_bucket_deps b
                   JOIN paths p ON p.id = b.file_id
                  WHERE b.bucket_id IN (?1)",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([303i64], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("SEARCH b USING PRIMARY KEY"),
            "delta_bucket_deps query must use PRIMARY KEY search, got: {joined}"
        );
        assert!(
            !joined.contains("delta_file_state"),
            "delta_bucket_deps query must never scan delta_file_state, got: {joined}"
        );
    }

    // Verify targeted bucket lookup returns ONLY files depending on mutated buckets.
    let (_loaded_meta, inv_303) = store
        .load_delta_resolution_meta(&BTreeSet::from([303]), &BTreeSet::new())
        .unwrap();
    assert_eq!(inv_303, vec!["src/a.py".to_string()]);
    let (_loaded_meta, inv_101) = store
        .load_delta_resolution_meta(&BTreeSet::from([101]), &BTreeSet::new())
        .unwrap();
    assert_eq!(
        inv_101,
        vec!["src/b.py".to_string(), "src/c.py".to_string()]
    );
    let (_loaded_meta, inv_101_excluding_b) = store
        .load_delta_resolution_meta(
            &BTreeSet::from([101]),
            &BTreeSet::from(["src/b.py".to_string()]),
        )
        .unwrap();
    assert_eq!(inv_101_excluding_b, vec!["src/c.py".to_string()]);

    // Verify `load_delta_resolver` replays the pending patch accurately.
    let replayed_resolver = store.load_delta_resolver(&manifests).unwrap();
    let replayed_res = replayed_resolver.resolve_all(&exts2).unwrap();
    assert_eq!(replayed_res.edges.len(), res2.edges.len());

    let (loaded_edges, _wired_to) = store.load_delta_resolution_edges().unwrap();
    assert_eq!(loaded_edges.edges.len(), res2.edges.len());
    let loaded_exts = store.load_delta_analysis_extractions().unwrap();
    assert_eq!(loaded_exts.len(), 3);

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn delta_resolver_patches_replay_across_generation_prunes_and_compact_at_threshold() {
    let db = scratch_db("patch-replay-prune-compact");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let manifests = devmap_extract::ProjectManifests::default();

    let ext_b = extract_file("src/b.py", "def fb():\n    return 2\n");
    let ext_c = extract_file("src/c.py", "def fc():\n    return fb()\n");
    let mut ext_a = extract_file("src/a.py", "def fa():\n    return 0\n");

    let exts_init = vec![ext_a.clone(), ext_b.clone(), ext_c.clone()];
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&exts_init);
    let res_init = resolver.resolve_all(&exts_init).unwrap();
    let ana_init = analyze(&exts_init, &res_init);
    let mut deps_all = BTreeMap::new();
    deps_all.insert("src/a.py".to_string(), vec![11]);
    deps_all.insert("src/b.py".to_string(), vec![22]);
    deps_all.insert("src/c.py".to_string(), vec![33]);
    let seam_init = SeamIndexState::from_extractions(&exts_init);
    store
        .save_generation_with_opts(
            &exts_init,
            &res_init,
            &ana_init,
            GenerationWriteOpts {
                delta_state: Some(DeltaGenerationPersist {
                    resolver_state_file: None,
                    resolver_exported_shards: Some(resolver.export_indexed_shards().unwrap()),
                    resolver_delta_patch: None,
                    seam_file_entries: seam_init
                        .to_file_entries()
                        .into_iter()
                        .map(|(p, e)| (p, Some(e)))
                        .collect(),
                    limits_json: serialize_delta_limits_json(&limits).unwrap(),
                    usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                    affected_file_deps: deps_all,
                    full_replace_file_state: true,
                }),
                ..Default::default()
            },
        )
        .unwrap();

    // Perform 16 consecutive edits, pruning generations along the way so early
    // `file_payloads` are evicted. Each step patches `resolver-state.sqlite`
    // in place without accumulating `delta_resolver_patches` rows.
    for step in 1..16usize {
        let prev_ext = ext_a.clone();
        ext_a = extract_file("src/a.py", &format!("def fa():\n    return {step}\n"));
        let exts = vec![ext_a.clone(), ext_b.clone(), ext_c.clone()];
        let mut r = store.load_delta_resolver(&manifests).unwrap();
        let outcome = r.update_extractions_delta(
            std::slice::from_ref(&ext_a),
            std::slice::from_ref(&prev_ext),
            &[],
        );
        let mutated = match outcome {
            devmap_resolve::resolver::DeltaIndexOutcome::Applied { .. } => true,
            other => panic!("step {step} delta update must apply cleanly: {other:?}"),
        };
        let patch = r.take_dirty_shard_patch(mutated).unwrap();
        let res = r.resolve_all(&exts).unwrap();
        drop(r);
        let ana = analyze(&exts, &res);
        let mut deps = BTreeMap::new();
        deps.insert("src/a.py".to_string(), vec![11 + step as u64]);
        let seam = SeamIndexState::from_extractions(&exts);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &ana,
                GenerationWriteOpts {
                    affected_paths: vec!["src/a.py".to_string()],
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &exts, &res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_state_file: None,
                        resolver_exported_shards: None,
                        resolver_delta_patch: Some(patch),
                        seam_file_entries: BTreeMap::from([(
                            "src/a.py".to_string(),
                            seam.file_entry("src/a.py"),
                        )]),
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                        affected_file_deps: deps,
                        full_replace_file_state: false,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        if step % 3 == 0 {
            store.prune_generations_except_latest(2).unwrap();
        }
        assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);
        assert!(store.check_delta_state_eligible(&limits).is_ok());
    }

    // Final edit applies cleanly on top of all 15 in-place shard patches.
    let mut r = store.load_delta_resolver(&manifests).unwrap();
    let prev_ext = ext_a.clone();
    ext_a = extract_file("src/a.py", "def fa():\n    return 999\n");
    let exts_final = vec![ext_a.clone(), ext_b, ext_c];
    let outcome = r.update_extractions_delta(
        std::slice::from_ref(&ext_a),
        std::slice::from_ref(&prev_ext),
        &[],
    );
    let mutated = match outcome {
        devmap_resolve::resolver::DeltaIndexOutcome::Applied { .. } => true,
        other => panic!("final delta update must apply cleanly: {other:?}"),
    };
    let final_patch = r.take_dirty_shard_patch(mutated).unwrap();
    let res_final = r.resolve_all(&exts_final).unwrap();
    drop(r);
    let ana_final = analyze(&exts_final, &res_final);
    let mut deps_final = BTreeMap::new();
    deps_final.insert("src/a.py".to_string(), vec![999]);
    let seam_final = SeamIndexState::from_extractions(&exts_final);
    store
        .save_generation_with_opts(
            &exts_final,
            &res_final,
            &ana_final,
            GenerationWriteOpts {
                affected_paths: vec!["src/a.py".to_string()],
                architecture: Some(devmap_store::derive_generation_architecture(
                    0,
                    &exts_final,
                    &res_final,
                    &ana_final,
                )),
                delta_state: Some(DeltaGenerationPersist {
                    resolver_state_file: None,
                    resolver_exported_shards: None,
                    resolver_delta_patch: Some(final_patch),
                    seam_file_entries: BTreeMap::from([(
                        "src/a.py".to_string(),
                        seam_final.file_entry("src/a.py"),
                    )]),
                    limits_json: serialize_delta_limits_json(&limits).unwrap(),
                    usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                    affected_file_deps: deps_final,
                    full_replace_file_state: false,
                }),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);
    assert!(store.check_delta_state_eligible(&limits).is_ok());
    let compacted_resolver = store.load_delta_resolver(&manifests).unwrap();
    let compacted_res = compacted_resolver.resolve_all(&exts_final).unwrap();
    assert_eq!(compacted_res.edges.len(), res_final.edges.len());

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
        .resolver_state_sidecar_path()
        .expect("file-backed store must have resolver state sidecar path");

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
            let seam_file_entries = seam
                .to_file_entries()
                .into_iter()
                .map(|(p, e)| (p, Some(e)))
                .collect();
            let delta = DeltaGenerationPersist {
                resolver_state_file: None,
                resolver_exported_shards: Some(resolver.export_indexed_shards().unwrap()),
                resolver_delta_patch: None,
                seam_file_entries,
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

    // 1. Cold build (generation 1)
    run_build(&exts_cold, Vec::new(), true);
    assert!(
        sidecar_path.is_file(),
        "resolver-state.sqlite sidecar must be created beside devmap.sqlite"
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

    // Verify indexed delta_bucket_deps + seam_state_blob decode cleanly via load_delta_resolution_meta.
    let (_meta, invalidated) = store
        .load_delta_resolution_meta(
            &std::collections::BTreeSet::from([11u64]),
            &std::collections::BTreeSet::new(),
        )
        .unwrap();
    assert!(
        invalidated.contains(&"src/b.py".to_string()),
        "expected src/b.py to be invalidated by bucket 11, got {invalidated:?}"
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

    // Corrupt sidecar (bad magic in resolver_meta): both eligibility and load must fail closed.
    let valid_bytes = std::fs::read(&sidecar_path).unwrap();
    {
        let sidecar_conn = Connection::open(&sidecar_path).unwrap();
        sidecar_conn
            .execute(
                "UPDATE resolver_meta SET magic = x'0000000000000000' WHERE singleton = 1",
                [],
            )
            .unwrap();
    }
    assert!(
        store.check_delta_state_eligible(&limits).is_err(),
        "corrupted sidecar magic must fail eligibility check"
    );
    assert!(
        store.load_delta_resolver(&manifests).is_err(),
        "corrupted sidecar magic must fail load_delta_resolver"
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

#[test]
fn scoped_delta_edge_loader_and_preserved_resolver_snapshot() {
    let db = scratch_db("scoped-loader-preserved-blob");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();

    let ext_a = extract_file("src/a.py", "def fa():\n    return 1\n");
    let ext_b = extract_file("src/b.py", "def fb():\n    return 2\n");
    let ext_c = extract_file("src/c.py", "def fc():\n    return 3\n");
    let exts1 = vec![ext_a, ext_b.clone(), ext_c.clone()];
    let mut resolver1 = Resolver::new();
    resolver1.index_extractions(&exts1);
    let res1 = resolver1.resolve_all(&exts1).unwrap();
    let ana1 = analyze(&exts1, &res1);

    let mut deps_all: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for ext in &exts1 {
        deps_all.insert(ext.file_path.clone(), vec![11]);
    }
    let seam1 = SeamIndexState::from_extractions(&exts1);
    let delta_full = DeltaGenerationPersist {
        resolver_state_file: None,
        resolver_exported_shards: Some(resolver1.export_indexed_shards().unwrap()),
        resolver_delta_patch: None,
        seam_file_entries: seam1
            .to_file_entries()
            .into_iter()
            .map(|(p, e)| (p, Some(e)))
            .collect(),
        limits_json: serialize_delta_limits_json(&limits).unwrap(),
        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
        affected_file_deps: deps_all,
        full_replace_file_state: true,
    };
    store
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

    // Scoped loader must decode ONLY the requested path (1 row, not 3).
    let mut only_a = std::collections::BTreeSet::new();
    only_a.insert("src/a.py".to_string());
    let decoded_before = store.delta_file_state_rows_decoded();
    let (_scoped_edges, _wired_to) = store
        .load_delta_resolution_edges_for_paths(&only_a)
        .unwrap();
    assert_eq!(
        store.delta_file_state_rows_decoded() - decoded_before,
        1,
        "scoped delta loader must decode only the requested file row"
    );

    // Persisting with resolver_delta_patch: None (unmutated resolver) must
    // advance generation_id and rotate token in place while keeping sidecar valid.
    let mut deps_inc = BTreeMap::new();
    deps_inc.insert("src/a.py".to_string(), vec![22]);
    let delta_preserve = DeltaGenerationPersist {
        resolver_state_file: None,
        resolver_exported_shards: None,
        resolver_delta_patch: None,
        seam_file_entries: BTreeMap::new(),
        limits_json: serialize_delta_limits_json(&limits).unwrap(),
        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
        affected_file_deps: deps_inc,
        full_replace_file_state: false,
    };
    let gen2 = store
        .save_generation_with_opts(
            &exts1,
            &res1,
            &ana1,
            GenerationWriteOpts {
                affected_paths: vec!["src/a.py".to_string()],
                architecture: Some(devmap_store::derive_generation_architecture(
                    0, &exts1, &res1, &ana1,
                )),
                delta_state: Some(delta_preserve),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(store.check_delta_state_eligible(&limits).is_ok());
    let sidecar_path = store.resolver_state_sidecar_path().unwrap();
    drop(store);

    let conn = Connection::open(&db).unwrap();
    let (saved_gen, saved_blob): (i64, Vec<u8>) = conn
        .query_row(
            "SELECT generation_id, resolver_snapshot_blob FROM delta_resolution_meta WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(saved_gen, i64::from(gen2));
    assert!(
        saved_blob.is_empty(),
        "resolver_snapshot_blob must stay empty: indexed state lives in resolver-state.sqlite"
    );
    assert!(sidecar_path.is_file());

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// A build whose edit leaves the resolver unchanged keeps `resolver-state.sqlite`
/// valid and eligible after an earlier patched build.
#[test]
fn an_unmutated_build_after_a_patched_one_keeps_delta_state_eligible() {
    let db = scratch_db("unmutated-after-patched");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let manifests = devmap_extract::ProjectManifests::default();
    let ext_a1 = extract_file("src/a.py", "def fa():\n    return 1\n");
    let ext_a2 = extract_file("src/a.py", "def fa():\n    return 2\n");
    let ext_b = extract_file("src/b.py", "def fb():\n    return 3\n");

    // Cold build
    {
        let exts = vec![ext_a1.clone(), ext_b.clone()];
        let mut resolver = Resolver::new();
        resolver.index_project_manifests(&manifests);
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let ana = analyze(&exts, &res);
        let deps = BTreeMap::from([
            ("src/a.py".to_string(), vec![11u64]),
            ("src/b.py".to_string(), vec![11u64]),
        ]);
        let seam = SeamIndexState::from_extractions(&exts);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &ana,
                GenerationWriteOpts {
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &exts, &res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_state_file: None,
                        resolver_exported_shards: Some(resolver.export_indexed_shards().unwrap()),
                        resolver_delta_patch: None,
                        seam_file_entries: seam
                            .to_file_entries()
                            .into_iter()
                            .map(|(p, e)| (p, Some(e)))
                            .collect(),
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                        affected_file_deps: deps,
                        full_replace_file_state: true,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    // Patched delta build
    {
        let exts = vec![ext_a2.clone(), ext_b.clone()];
        let mut r = store.load_delta_resolver(&manifests).unwrap();
        let outcome = r.update_extractions_delta(
            std::slice::from_ref(&ext_a2),
            std::slice::from_ref(&ext_a1),
            &[],
        );
        let mutated = match outcome {
            devmap_resolve::resolver::DeltaIndexOutcome::Applied { .. } => true,
            other => panic!("expected Applied, got {other:?}"),
        };
        let patch = r.take_dirty_shard_patch(mutated).unwrap();
        let res = r.resolve_all(&exts).unwrap();
        drop(r);
        let ana = analyze(&exts, &res);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &ana,
                GenerationWriteOpts {
                    affected_paths: vec!["src/a.py".to_string()],
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &exts, &res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_state_file: None,
                        resolver_exported_shards: None,
                        resolver_delta_patch: Some(patch),
                        seam_file_entries: BTreeMap::new(),
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                        affected_file_deps: BTreeMap::from([("src/a.py".to_string(), vec![11u64])]),
                        full_replace_file_state: false,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    store.check_delta_state_eligible(&limits).unwrap();

    // Unmutated delta build (resolver_delta_patch: None)
    {
        let exts = vec![ext_a2.clone(), ext_b.clone()];
        let r = store.load_delta_resolver(&manifests).unwrap();
        let res = r.resolve_all(&exts).unwrap();
        drop(r);
        let ana = analyze(&exts, &res);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &ana,
                GenerationWriteOpts {
                    affected_paths: vec!["src/a.py".to_string()],
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &exts, &res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_state_file: None,
                        resolver_exported_shards: None,
                        resolver_delta_patch: None,
                        seam_file_entries: BTreeMap::new(),
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                        affected_file_deps: BTreeMap::from([("src/a.py".to_string(), vec![11u64])]),
                        full_replace_file_state: false,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);
    assert!(store.resolver_state_sidecar_path().unwrap().exists());
    store.check_delta_state_eligible(&limits).unwrap();

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// The three loaders of the previous generation's `WiredTo` edges agree after
/// a cold build, after a delta build that changes the edges, after one that
/// clears them, and on a store with no `delta_patch_meta` table.
#[test]
fn all_delta_edge_loaders_read_the_latest_wired_to_edges() {
    use std::collections::HashSet;
    use std::sync::Arc;

    use devmap_extract::EdgeKind;
    use devmap_resolve::{Resolution, ResolvedEdge};

    let db = scratch_db("delta-loaders-latest-wired-to");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let manifests = devmap_extract::ProjectManifests::default();

    let ext_a1 = extract_file("src/a.py", "def fa():\n    return 1\n");
    let ext_a2 = extract_file("src/a.py", "def fa():\n    return 2\n");
    let ext_b = extract_file("src/b.py", "def fb():\n    return 3\n");

    let make_wired_to = |detail: &str| {
        ResolvedEdge::resolved(
            "go/runner/runner.go".to_string(),
            "rust/src/main.rs".to_string(),
            "Run".to_string(),
            "rust/src/main.rs".to_string(),
            EdgeKind::WiredTo,
            Arc::new(Resolution::UniqueNamespaced {
                target_symbol: "rust/src/main.rs".to_string(),
                target_file: "rust/src/main.rs".to_string(),
            }),
            Some(detail.to_string()),
        )
    };
    let summary = |edges: &[ResolvedEdge]| -> Vec<(String, String, Option<String>)> {
        edges
            .iter()
            .map(|e| {
                (
                    e.source_file.clone(),
                    e.target_file.clone(),
                    e.details.clone(),
                )
            })
            .collect()
    };
    let assert_all_loaders = |expected: &[ResolvedEdge], context: &str| {
        let expected = summary(expected);
        let (_, full) = store.load_delta_resolution_edges().unwrap();
        assert_eq!(summary(&full), expected, "{context}: full loader");
        let (_, interned) = store
            .load_delta_resolution_edges_interned(&HashSet::new())
            .unwrap();
        assert_eq!(summary(&interned), expected, "{context}: interned loader");
        let scoped = BTreeSet::from(["src/a.py".to_string()]);
        let (_, for_paths) = store
            .load_delta_resolution_edges_for_paths(&scoped)
            .unwrap();
        assert_eq!(summary(&for_paths), expected, "{context}: scoped loader");
    };

    // 1. Cold build with one `WiredTo` edge.
    let base_wired = vec![make_wired_to("process_invocation:base-bin")];
    {
        let exts = vec![ext_a1.clone(), ext_b.clone()];
        let mut resolver = Resolver::new();
        resolver.index_project_manifests(&manifests);
        resolver.index_extractions(&exts);
        let mut res = resolver.resolve_all(&exts).unwrap();
        res.edges.extend(base_wired.clone());
        let ana = analyze(&exts, &res);
        let seam = SeamIndexState::from_extractions(&exts);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &ana,
                GenerationWriteOpts {
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &exts, &res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_state_file: None,
                        resolver_exported_shards: Some(resolver.export_indexed_shards().unwrap()),
                        resolver_delta_patch: None,
                        seam_file_entries: seam
                            .to_file_entries()
                            .into_iter()
                            .map(|(p, e)| (p, Some(e)))
                            .collect(),
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                        affected_file_deps: BTreeMap::from([
                            ("src/a.py".to_string(), vec![11u64]),
                            ("src/b.py".to_string(), vec![11u64]),
                        ]),
                        full_replace_file_state: true,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    assert_all_loaders(&base_wired, "cold generation");

    // A delta generation carrying `wired`, with `src/a.py` as the one changed file.
    let save_delta = |a: &devmap_extract::Extraction, wired: &[ResolvedEdge]| {
        let exts = vec![a.clone(), ext_b.clone()];
        let resolver = store.load_delta_resolver(&manifests).unwrap();
        let mut res = resolver.resolve_all(&exts).unwrap();
        drop(resolver);
        res.edges.extend(wired.iter().cloned());
        let ana = analyze(&exts, &res);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &ana,
                GenerationWriteOpts {
                    affected_paths: vec!["src/a.py".to_string()],
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &exts, &res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_state_file: None,
                        resolver_exported_shards: None,
                        resolver_delta_patch: None,
                        seam_file_entries: BTreeMap::new(),
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                        affected_file_deps: BTreeMap::from([(
                            "src/a.py".to_string(),
                            vec![11u64],
                        )]),
                        full_replace_file_state: false,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    };

    // 2. A delta build that changes the edge.
    let changed_wired = vec![make_wired_to("process_invocation:changed-bin")];
    save_delta(&ext_a2, &changed_wired);
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);
    assert_all_loaders(&changed_wired, "delta generation that changes the edge");

    // 3. A delta build that removes it.
    save_delta(&ext_a1, &[]);
    assert_all_loaders(&[], "delta generation that removes the edge");

    // 4. And one that brings it back.
    save_delta(&ext_a2, &base_wired);
    assert_all_loaders(&base_wired, "delta generation that restores the edge");

    // 5. A store without `delta_patch_meta`: every loader reads
    //    `delta_resolution_meta`.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DROP TABLE delta_patch_meta", []).unwrap();
    }
    assert_all_loaders(&base_wired, "store without delta_patch_meta");

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// Staging files a dead process left beside the store are removed when the
/// next resolver state is staged; a live process's are not.
#[test]
fn staging_a_resolver_state_sweeps_the_staging_files_of_dead_processes() {
    let db = scratch_db("resolver-state-temp-sweep");
    let dir = db.parent().unwrap().to_path_buf();
    // The pid of a process that has exited and been reaped.
    let dead = {
        let mut child = if cfg!(windows) {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "exit"]);
            command
        } else {
            std::process::Command::new("true")
        }
        .spawn()
        .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    };
    let own = std::process::id();
    let orphans = [
        format!("resolver-state.sqlite.{dead}.0.tmp"),
        format!("resolver-state.sqlite.{dead}.0.tmp-journal"),
        format!("resolver-state.sqlite.{dead}.swap.tmp"),
        format!("resolver-snapshot.bin.zst.tmp.{dead}.3"),
    ];
    let kept = [
        format!("resolver-state.sqlite.{own}.999.tmp"),
        "resolver-state.sqlite".to_string(),
        "resolver-state.sqlite-journal".to_string(),
        format!("resolver-state.sqlite.{dead}.note"),
        format!("other.{dead}.0.tmp"),
    ];
    for name in orphans.iter().chain(&kept) {
        std::fs::write(dir.join(name), b"x").unwrap();
    }

    let exts = vec![extract_file("src/a.py", "def fa():\n    return 1\n")];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let staged =
        devmap_store::write_indexed_resolver_state_to_temp_file(&resolver, Some(&db)).unwrap();

    for name in &orphans {
        assert!(!dir.join(name).exists(), "{name} was left behind");
    }
    for name in &kept {
        assert!(dir.join(name).exists(), "{name} was swept");
    }
    assert!(staged.path().is_file());
    let staged_path = staged.path().to_path_buf();
    drop(staged);
    assert!(
        !staged_path.exists(),
        "a staged state that was never committed removes itself"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The cold export refuses an indexed path with a `:` in it: a lazy lookup
/// finds a `{file}:...` key by the text before its first `:`.
#[test]
fn a_path_with_a_colon_is_refused_by_the_indexed_export() {
    let exts = vec![
        extract_file("src/a.py", "def fa():\n    return 1\n"),
        extract_file("src/odd:name.py", "def fo():\n    return 2\n"),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let error = resolver.export_indexed_shards().unwrap_err();
    assert!(error.contains("src/odd:name.py"), "{error}");
}
