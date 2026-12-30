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
    encode_resolver_snapshot_zst, encode_seam_state_zst, serialize_delta_limits_json,
    serialize_delta_usage_json, DeltaGenerationPersist, DeltaResolverPatchPersist,
    GenerationWriteOpts, Store, DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD,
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
    assert_eq!(store.delta_dependency_count().unwrap(), 0);
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);

    // Full build populates delta_resolution_meta, all 3 delta_file_state rows,
    // and all 6 dependencies.
    let mut deps_all: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for ext in &exts1 {
        deps_all.insert(ext.file_path.clone(), vec![101, 202]);
    }
    let seam1 = SeamIndexState::from_extractions(&exts1);
    let base_snapshot_blob = encode_resolver_snapshot_zst(&resolver1).unwrap();
    let delta_full = DeltaGenerationPersist {
        resolver_snapshot_blob: Some(base_snapshot_blob.clone()),
        resolver_patch: None,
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
    assert_eq!(store.delta_dependency_count().unwrap(), 6);
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);

    // Incremental build touching only `src/a.py` updates ONLY 1 row in
    // `delta_file_state`, appends 1 patch row to `delta_resolver_patches`, and does NOT rewrite
    // `delta_resolution_meta.resolver_snapshot_blob`.
    let ext_a2 = extract_file("src/a.py", "def fa():\n    return 42\n");
    let exts2 = vec![ext_a2.clone(), ext_b, ext_c];
    let mut resolver2 = Resolver::new();
    resolver2.index_extractions(&exts2);
    let res2 = resolver2.resolve_all(&exts2).unwrap();
    let ana2 = analyze(&exts2, &res2);
    let mut deps_inc = BTreeMap::new();
    deps_inc.insert("src/a.py".to_string(), vec![303]);
    let mut prior_hashes = BTreeMap::new();
    prior_hashes.insert("src/a.py".to_string(), ext_a.content_hash);
    let seam2 = SeamIndexState::from_extractions(&exts2);
    let delta_inc = DeltaGenerationPersist {
        resolver_snapshot_blob: None,
        resolver_patch: Some(DeltaResolverPatchPersist {
            changed_paths: vec!["src/a.py".to_string()],
            prior_hashes,
        }),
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
    // `src/a.py` moved from [101, 202] -> [303] (1 row); b and c keep [101, 202] (4 rows).
    assert_eq!(store.delta_dependency_count().unwrap(), 5);
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 1);
    assert!(store.check_delta_state_eligible(&limits).is_ok());

    // Confirm `delta_resolution_meta` was NOT rewritten by the narrow delta edit.
    {
        let conn = Connection::open(&db).unwrap();
        let (meta_gen, stored_blob): (i64, Vec<u8>) = conn
            .query_row(
                "SELECT generation_id, resolver_snapshot_blob FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(meta_gen, i64::from(gen2));
        assert!(
            stored_blob.is_empty(),
            "resolver_snapshot_blob must stay empty: the snapshot lives in the sidecar"
        );
        let sidecar_bytes = std::fs::read(store.resolver_snapshot_sidecar_path().unwrap()).unwrap();
        assert_eq!(sidecar_bytes, base_snapshot_blob);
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
    let base_blob = encode_resolver_snapshot_zst(&resolver).unwrap();
    store
        .save_generation_with_opts(
            &exts_init,
            &res_init,
            &ana_init,
            GenerationWriteOpts {
                delta_state: Some(DeltaGenerationPersist {
                    resolver_snapshot_blob: Some(base_blob.clone()),
                    resolver_patch: None,
                    seam_state_blob: encode_seam_state_zst(&seam_init).unwrap(),
                    limits_json: serialize_delta_limits_json(&limits).unwrap(),
                    usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                    affected_file_deps: deps_all,
                    full_replace_file_state: true,
                }),
                ..Default::default()
            },
        )
        .unwrap();

    // Perform `DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD - 1` edits, pruning
    // generations along the way so early `file_payloads` are evicted.
    for step in 1..DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD {
        let prev_hash = ext_a.content_hash;
        ext_a = extract_file("src/a.py", &format!("def fa():\n    return {step}\n"));
        let exts = vec![ext_a.clone(), ext_b.clone(), ext_c.clone()];
        let mut r = store.load_delta_resolver(&manifests).unwrap();
        let prev_ext = extract_file("src/a.py", &format!("def fa():\n    return {}\n", step - 1));
        let outcome = r.update_extractions_delta(
            std::slice::from_ref(&ext_a),
            std::slice::from_ref(&prev_ext),
            &[],
        );
        assert!(
            matches!(
                outcome,
                devmap_resolve::resolver::DeltaIndexOutcome::Applied { .. }
            ),
            "step {step} delta update must apply cleanly"
        );
        let res = r.resolve_all(&exts).unwrap();
        let ana = analyze(&exts, &res);
        let mut deps = BTreeMap::new();
        deps.insert("src/a.py".to_string(), vec![11 + step as u64]);
        let mut prior_hashes = BTreeMap::new();
        prior_hashes.insert("src/a.py".to_string(), prev_hash);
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
                        resolver_snapshot_blob: None,
                        resolver_patch: Some(DeltaResolverPatchPersist {
                            changed_paths: vec!["src/a.py".to_string()],
                            prior_hashes,
                        }),
                        seam_state_blob: encode_seam_state_zst(&seam).unwrap(),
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
        assert_eq!(store.delta_resolver_patch_count().unwrap(), step);
        assert!(store.check_delta_state_eligible(&limits).is_ok());
    }

    // Final edit at threshold compacts back into `delta_resolution_meta` and
    // clears all patch rows.
    let mut r = store.load_delta_resolver(&manifests).unwrap();
    let prev_ext = ext_a.clone();
    ext_a = extract_file("src/a.py", "def fa():\n    return 999\n");
    let exts_final = vec![ext_a.clone(), ext_b, ext_c];
    let outcome = r.update_extractions_delta(
        std::slice::from_ref(&ext_a),
        std::slice::from_ref(&prev_ext),
        &[],
    );
    assert!(matches!(
        outcome,
        devmap_resolve::resolver::DeltaIndexOutcome::Applied { .. }
    ));
    let res_final = r.resolve_all(&exts_final).unwrap();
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
                    resolver_snapshot_blob: Some(encode_resolver_snapshot_zst(&r).unwrap()),
                    resolver_patch: None,
                    seam_state_blob: encode_seam_state_zst(&seam_final).unwrap(),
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
                resolver_snapshot_blob: Some(encode_resolver_snapshot_zst(&resolver).unwrap()),
                resolver_patch: None,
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

    // Verify deps_blob + seam_state_blob decode cleanly via load_delta_resolution_meta.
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
    let initial_blob = encode_resolver_snapshot_zst(&resolver1).unwrap();
    let delta_full = DeltaGenerationPersist {
        resolver_snapshot_blob: Some(initial_blob.clone()),
        resolver_patch: None,
        seam_state_blob: encode_seam_state_zst(&seam1).unwrap(),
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

    // Persisting with resolver_snapshot_blob: None must preserve the existing
    // resolver_snapshot_blob bytes verbatim while advancing generation_id.
    let mut deps_inc = BTreeMap::new();
    deps_inc.insert("src/a.py".to_string(), vec![22]);
    let delta_preserve = DeltaGenerationPersist {
        resolver_snapshot_blob: None,
        resolver_patch: None,
        seam_state_blob: encode_seam_state_zst(&seam1).unwrap(),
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
    let sidecar_path = store.resolver_snapshot_sidecar_path().unwrap();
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
        "resolver_snapshot_blob must stay empty: the snapshot lives in the sidecar"
    );
    assert_eq!(
        std::fs::read(&sidecar_path).unwrap(),
        initial_blob,
        "resolver_snapshot_blob: None must preserve existing sidecar bytes verbatim"
    );

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// A build whose edit leaves the resolver unchanged records neither a snapshot
/// nor a patch. After an earlier patched build that advances `delta_patch_meta`
/// past the newest patch row, and the stored state must still be reusable.
#[test]
fn an_unmutated_build_after_a_patched_one_keeps_delta_state_eligible() {
    let db = scratch_db("unmutated-after-patched");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let ext_a1 = extract_file("src/a.py", "def fa():\n    return 1\n");
    let ext_a2 = extract_file("src/a.py", "def fa():\n    return 2\n");
    let ext_b = extract_file("src/b.py", "def fb():\n    return 3\n");

    let save =
        |a: &devmap_extract::Extraction, full: bool, patch: Option<DeltaResolverPatchPersist>| {
            let exts = vec![a.clone(), ext_b.clone()];
            let mut resolver = Resolver::new();
            resolver.index_extractions(&exts);
            let res = resolver.resolve_all(&exts).unwrap();
            let ana = analyze(&exts, &res);
            let mut deps = BTreeMap::from([("src/a.py".to_string(), vec![11u64])]);
            if full {
                deps.insert("src/b.py".to_string(), vec![11]);
            }
            let seam = SeamIndexState::from_extractions(&exts);
            store
                .save_generation_with_opts(
                    &exts,
                    &res,
                    &ana,
                    GenerationWriteOpts {
                        affected_paths: if full {
                            Vec::new()
                        } else {
                            vec!["src/a.py".to_string()]
                        },
                        architecture: Some(devmap_store::derive_generation_architecture(
                            0, &exts, &res, &ana,
                        )),
                        delta_state: Some(DeltaGenerationPersist {
                            resolver_snapshot_blob: full
                                .then(|| encode_resolver_snapshot_zst(&resolver).unwrap()),
                            resolver_patch: patch,
                            seam_state_blob: encode_seam_state_zst(&seam).unwrap(),
                            limits_json: serialize_delta_limits_json(&limits).unwrap(),
                            usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                            affected_file_deps: deps,
                            full_replace_file_state: full,
                        }),
                        ..Default::default()
                    },
                )
                .unwrap()
        };

    save(&ext_a1, true, None);
    save(
        &ext_a2,
        false,
        Some(DeltaResolverPatchPersist {
            changed_paths: vec!["src/a.py".to_string()],
            prior_hashes: BTreeMap::from([("src/a.py".to_string(), ext_a1.content_hash)]),
        }),
    );
    store.check_delta_state_eligible(&limits).unwrap();

    save(&ext_a2, false, None);
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 1);
    assert!(store.resolver_snapshot_sidecar_path().unwrap().exists());
    store.check_delta_state_eligible(&limits).unwrap();

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn all_delta_edge_loaders_read_patched_wired_to_edges_and_fall_back() {
    use std::collections::HashSet;
    use std::sync::Arc;

    use devmap_extract::EdgeKind;
    use devmap_resolve::{Resolution, ResolvedEdge};

    let db = scratch_db("delta-loaders-patched-wired-to");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();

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

    let wired_summary =
        |edges: &[ResolvedEdge]| -> Vec<(String, String, String, String, Option<String>)> {
            edges
                .iter()
                .map(|e| {
                    (
                        e.source_file.clone(),
                        e.target_file.clone(),
                        e.source_symbol.clone(),
                        e.target_symbol.clone(),
                        e.details.clone(),
                    )
                })
                .collect()
        };

    let save_with_wired = |a: &devmap_extract::Extraction,
                           full: bool,
                           patch: Option<DeltaResolverPatchPersist>,
                           wired_edges: Vec<ResolvedEdge>| {
        let exts = vec![a.clone(), ext_b.clone()];
        let mut resolver = Resolver::new();
        resolver.index_extractions(&exts);
        let mut res = resolver.resolve_all(&exts).unwrap();
        res.edges.extend(wired_edges);
        let ana = analyze(&exts, &res);
        let mut deps = BTreeMap::from([("src/a.py".to_string(), vec![11u64])]);
        if full {
            deps.insert("src/b.py".to_string(), vec![11]);
        }
        let seam = SeamIndexState::from_extractions(&exts);
        store
            .save_generation_with_opts(
                &exts,
                &res,
                &ana,
                GenerationWriteOpts {
                    affected_paths: if full {
                        Vec::new()
                    } else {
                        vec!["src/a.py".to_string()]
                    },
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &exts, &res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_snapshot_blob: full
                            .then(|| encode_resolver_snapshot_zst(&resolver).unwrap()),
                        resolver_patch: patch,
                        seam_state_blob: encode_seam_state_zst(&seam).unwrap(),
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                        affected_file_deps: deps,
                        full_replace_file_state: full,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    };

    let assert_all_loaders_wired_to = |store: &Store, expected: &[ResolvedEdge], context: &str| {
        let expected_summary = wired_summary(expected);

        let (_full_edges, full_wired) = store.load_delta_resolution_edges().unwrap();
        assert_eq!(
            wired_summary(&full_wired),
            expected_summary,
            "{context}: load_delta_resolution_edges mismatch"
        );

        let (_interned, interned_wired) = store
            .load_delta_resolution_edges_interned(&HashSet::new())
            .unwrap();
        assert_eq!(
            wired_summary(&interned_wired),
            expected_summary,
            "{context}: load_delta_resolution_edges_interned mismatch"
        );

        let scoped_paths = BTreeSet::from(["src/a.py".to_string()]);
        let (_scoped_edges, scoped_wired) = store
            .load_delta_resolution_edges_for_paths(&scoped_paths)
            .unwrap();
        assert_eq!(
            wired_summary(&scoped_wired),
            expected_summary,
            "{context}: load_delta_resolution_edges_for_paths mismatch"
        );
    };

    // 1. Base generation: `delta_patch_meta` is empty, so all three loaders
    //    fall back to `delta_resolution_meta`.
    let base_wired = vec![make_wired_to("process_invocation:base-bin")];
    save_with_wired(&ext_a1, true, None, base_wired.clone());
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);
    assert_all_loaders_wired_to(
        &store,
        &base_wired,
        "base generation (empty delta_patch_meta)",
    );

    // 2. Narrow patched generation: updated `WiredTo` edges live only in
    //    `delta_patch_meta` while `delta_resolution_meta` stays at base.
    let patched_wired = vec![make_wired_to("process_invocation:patched-bin")];
    save_with_wired(
        &ext_a2,
        false,
        Some(DeltaResolverPatchPersist {
            changed_paths: vec!["src/a.py".to_string()],
            prior_hashes: BTreeMap::from([("src/a.py".to_string(), ext_a1.content_hash)]),
        }),
        patched_wired.clone(),
    );
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 1);
    assert_all_loaders_wired_to(&store, &patched_wired, "patched generation");

    // 3. Unmutated generation while `patch_count > 0`: also writes only to
    //    `delta_patch_meta`.
    let cleared_wired: Vec<ResolvedEdge> = Vec::new();
    save_with_wired(&ext_a2, false, None, cleared_wired.clone());
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 1);
    assert_all_loaders_wired_to(&store, &cleared_wired, "unmutated post-patch generation");

    // 4. Legacy store without `delta_patch_meta` table: all three loaders must
    //    succeed and fall back to `delta_resolution_meta`.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DROP TABLE delta_patch_meta", []).unwrap();
    }
    assert_all_loaders_wired_to(&store, &base_wired, "legacy store without delta_patch_meta");

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn delta_file_state_stores_empty_edge_and_unresolved_blobs_and_reconstructs_canonically() {
    let db = scratch_db("canonical-reconstruction");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let manifests = devmap_extract::ProjectManifests::default();

    let ext_a = extract_file("src/a.py", "def fa():\n    return missing_a()\n");
    let ext_b = extract_file("src/b.py", "def fb():\n    return fa() + missing_b()\n");
    let exts = vec![ext_a.clone(), ext_b.clone()];

    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&exts);
    let res = resolver.resolve_all(&exts).unwrap();
    let ana = analyze(&exts, &res);

    assert!(
        !res.edges.is_empty(),
        "fixture must produce at least one resolved edge"
    );
    assert!(
        !res.unresolved.is_empty(),
        "fixture must produce at least one unresolved reference"
    );

    let deps: BTreeMap<String, Vec<u64>> = exts
        .iter()
        .map(|e| (e.file_path.clone(), vec![42]))
        .collect();
    let seam = SeamIndexState::from_extractions(&exts);
    store
        .save_generation_with_opts(
            &exts,
            &res,
            &ana,
            GenerationWriteOpts {
                delta_state: Some(DeltaGenerationPersist {
                    resolver_snapshot_blob: Some(encode_resolver_snapshot_zst(&resolver).unwrap()),
                    resolver_patch: None,
                    seam_state_blob: encode_seam_state_zst(&seam).unwrap(),
                    limits_json: serialize_delta_limits_json(&limits).unwrap(),
                    usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                    affected_file_deps: deps,
                    full_replace_file_state: true,
                }),
                ..Default::default()
            },
        )
        .unwrap();

    // Confirm edges_blob and unresolved_blob are 0 B on disk while deps_blob is populated.
    {
        let conn = Connection::open(&db).unwrap();
        let (edges_bytes, unres_bytes, deps_bytes): (i64, i64, i64) = conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(edges_blob)), 0),
                        COALESCE(SUM(LENGTH(unresolved_blob)), 0),
                        COALESCE(SUM(LENGTH(deps_blob)), 0)
                   FROM delta_file_state",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(edges_bytes, 0, "edges_blob must be empty x''");
        assert_eq!(unres_bytes, 0, "unresolved_blob must be empty x''");
        assert!(deps_bytes > 0, "deps_blob must remain populated");
    }

    let expected_non_wired = res
        .edges
        .iter()
        .filter(|e| e.edge_kind != devmap_extract::model::EdgeKind::WiredTo)
        .count();

    // 1. Full loader reconstructs all non-WiredTo edges and unresolved rows in source_file order.
    let (loaded, _wired) = store.load_delta_resolution_edges().unwrap();
    assert_eq!(loaded.edges.len(), expected_non_wired);
    assert_eq!(loaded.unresolved.len(), res.unresolved.len());
    assert!(loaded
        .edges
        .windows(2)
        .all(|w| w[0].source_file <= w[1].source_file));
    assert!(loaded
        .unresolved
        .windows(2)
        .all(|w| w[0].source_file <= w[1].source_file));

    // 2. Interned loader reconstructs the same counts and respects exclude_paths.
    let (interned_all, _) = store
        .load_delta_resolution_edges_interned(&std::collections::HashSet::new())
        .unwrap();
    assert_eq!(interned_all.edges.len(), expected_non_wired);
    assert_eq!(interned_all.unresolved.len(), res.unresolved.len());

    let (interned_excl, _) = store
        .load_delta_resolution_edges_interned(&std::collections::HashSet::from([
            "src/a.py".to_string()
        ]))
        .unwrap();
    let expected_b_unresolved = res
        .unresolved
        .iter()
        .filter(|u| u.source_file == "src/b.py")
        .count();
    assert_eq!(interned_excl.unresolved.len(), expected_b_unresolved);

    // 3. Scoped path loader reconstructs only the requested file's rows.
    let (scoped_b, _) = store
        .load_delta_resolution_edges_for_paths(&BTreeSet::from(["src/b.py".to_string()]))
        .unwrap();
    assert_eq!(scoped_b.unresolved.len(), expected_b_unresolved);
    assert!(scoped_b.edges.iter().all(|e| e.source_file == "src/b.py"));
    assert!(scoped_b
        .unresolved
        .iter()
        .all(|u| u.source_file == "src/b.py"));

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
