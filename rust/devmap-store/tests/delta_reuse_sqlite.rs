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
fn canonical_delta_reconstruction_empties_duplicate_blobs_prunes_to_two_generations_and_matches_cold_build(
) {
    use devmap_extract::model::EdgeKind;

    let db = scratch_db("canonical-delta-parity");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();

    // Corpus with calls, imports, ambiguous global bare calls, unresolved
    // relative imports, and receiver-based unresolved calls.
    let src_a_v1 = concat!(
        "from .missing_mod import ghost\n",
        "from .b import helper_b\n",
        "def shared_fn():\n    return 1\n",
        "def entry_a(obj):\n",
        "    helper_b()\n",
        "    shared_fn()\n",
        "    obj.unknown_method()\n",
        "    return ghost()\n",
    );
    let src_b_v1 = concat!(
        "def helper_b():\n    return 2\n",
        "def shared_fn():\n    return 3\n",
    );
    let src_c_v1 = concat!("def caller_c():\n", "    return shared_fn()\n",);

    let run_build = |store: &Store,
                     exts: &[devmap_extract::Extraction],
                     affected: Vec<String>,
                     full: bool|
     -> (devmap_resolve::ResolutionResult, u32) {
        let mut resolver = Resolver::new();
        resolver.index_extractions(exts);
        let res = resolver.resolve_all(exts).unwrap();
        let ana = analyze(exts, &res);
        let mut deps = BTreeMap::new();
        if full {
            for ext in exts {
                deps.insert(ext.file_path.clone(), vec![10, 20, 30, 40]);
            }
        } else {
            for path in &affected {
                deps.insert(path.clone(), vec![10, 25, 40, 55]);
            }
        }
        let seam = SeamIndexState::from_extractions(exts);
        let delta = DeltaGenerationPersist {
            resolver_snapshot_blob: encode_resolver_snapshot_zst(&resolver).unwrap(),
            seam_state_blob: encode_seam_state_zst(&seam).unwrap(),
            limits_json: serialize_delta_limits_json(&limits).unwrap(),
            usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
            affected_file_deps: deps,
            full_replace_file_state: full,
        };
        let gen_id = store
            .save_generation_with_opts(
                exts,
                &res,
                &ana,
                GenerationWriteOpts {
                    affected_paths: affected.clone(),
                    architecture: if full {
                        None
                    } else {
                        Some(devmap_store::derive_generation_architecture(
                            0, exts, &res, &ana,
                        ))
                    },
                    delta_state: Some(delta),
                    ..Default::default()
                },
            )
            .unwrap();
        // Mirror build.rs narrow delta maintenance gate using DELTA_PRUNE_HIGH_WATER.
        let skip_delta_maintenance = !full
            && !affected.is_empty()
            && affected.len() * 2 < exts.len()
            && store.generation_count().unwrap() <= devmap_store::DELTA_PRUNE_HIGH_WATER;
        if !skip_delta_maintenance {
            store
                .prune_generations_keeping(devmap_store::GENERATION_RETENTION, &[])
                .unwrap();
            store.prune_extraction_cache().unwrap();
        }
        if !skip_delta_maintenance || store.freelist_needs_vacuum_without_checkpoint().unwrap() {
            store.vacuum_if_needed().unwrap();
        }
        (res, gen_id)
    };

    // 1. Cold build (generation 1).
    let exts_cold = vec![
        extract_file("src/a.py", src_a_v1),
        extract_file("src/b.py", src_b_v1),
        extract_file("src/c.py", src_c_v1),
    ];
    let (_res1, _gen1) = run_build(&store, &exts_cold, Vec::new(), true);
    assert_eq!(store.generation_count().unwrap(), 1);

    // 2. inc1: edit src/a.py (generation 2).
    let src_a_v2 = concat!(
        "from .missing_mod import ghost\n",
        "from .b import helper_b\n",
        "def shared_fn():\n    return 10\n",
        "def entry_a(obj):\n",
        "    helper_b()\n",
        "    shared_fn()\n",
        "    obj.unknown_method()\n",
        "    return ghost()\n",
    );
    let exts_inc1 = vec![
        extract_file("src/a.py", src_a_v2),
        extract_file("src/b.py", src_b_v1),
        extract_file("src/c.py", src_c_v1),
    ];
    let (_res2, _gen2) = run_build(&store, &exts_inc1, vec!["src/a.py".to_string()], false);
    assert_eq!(store.generation_count().unwrap(), 2);

    // 3. inc2: edit src/b.py (generation 3 -> must prune back to 2).
    let src_b_v2 = concat!(
        "def helper_b():\n    return 20\n",
        "def shared_fn():\n    return 30\n",
    );
    let exts_inc2 = vec![
        extract_file("src/a.py", src_a_v2),
        extract_file("src/b.py", src_b_v2),
        extract_file("src/c.py", src_c_v1),
    ];
    let (res3, _gen3) = run_build(&store, &exts_inc2, vec!["src/b.py".to_string()], false);

    // Assert generation retention (2), empty duplicate edge/unresolved blobs,
    // and freelist < 16 MiB.
    assert_eq!(
        store.generation_count().unwrap(),
        2,
        "narrow delta inc2 must prune back to GENERATION_RETENTION (2)"
    );
    {
        let conn = Connection::open(&db).unwrap();
        let dup_blob_bytes: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(edges_blob) + LENGTH(unresolved_blob)), 0) FROM delta_file_state",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            dup_blob_bytes, 0,
            "delta_file_state.edges_blob and unresolved_blob must be empty"
        );
        let freelist_count: i64 = conn
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        assert!(
            freelist_count * page_size < 16 * 1024 * 1024,
            "freelist bytes ({}) must stay below 16 MiB",
            freelist_count * page_size
        );
    }

    // Reconstruct ResolutionEdgesSnapshot from canonical tables and verify
    // lossless parity against the fresh resolution `res3`.
    let (loaded, _wired_to) = store.load_delta_resolution_edges().unwrap();
    let expected_edges: Vec<_> = res3
        .edges
        .iter()
        .filter(|e| e.edge_kind != EdgeKind::WiredTo)
        .collect();
    assert_eq!(loaded.edges.len(), expected_edges.len());
    let edge_key = |e: &devmap_resolve::ResolvedEdge| {
        (
            e.source_file.clone(),
            e.target_file.clone(),
            e.source_symbol.clone(),
            e.target_symbol.clone(),
            format!("{:?}", e.edge_kind),
            e.confidence.0.to_bits(),
            e.resolution.as_deref().map(|r| r.kind().label()),
            e.evidence.map(|ev| ev.kind.label()),
        )
    };
    let mut got_edges: Vec<_> = loaded.edges.iter().map(edge_key).collect();
    let mut want_edges: Vec<_> = expected_edges.iter().map(|e| edge_key(e)).collect();
    got_edges.sort();
    want_edges.sort();
    assert_eq!(got_edges, want_edges);

    assert_eq!(loaded.unresolved.len(), res3.unresolved.len());
    let unresolved_key = |u: &devmap_resolve::UnresolvedReference| {
        (
            u.source_file.clone(),
            u.source_symbol.clone(),
            u.callee_name.clone(),
            u.kind,
            u.class.label().to_string(),
            u.receiver.clone(),
            format!("{:?}", u.resolution),
        )
    };
    let mut got_unres: Vec<_> = loaded.unresolved.iter().map(unresolved_key).collect();
    let mut want_unres: Vec<_> = res3.unresolved.iter().map(unresolved_key).collect();
    got_unres.sort();
    want_unres.sort();
    assert_eq!(got_unres, want_unres);

    // Verify deps_blob round-trips losslessly.
    let meta = store.load_delta_resolution_meta().unwrap();
    assert_eq!(
        meta.file_index_deps.get("src/a.py"),
        Some(&vec![10, 25, 40, 55])
    );
    assert_eq!(
        meta.file_index_deps.get("src/b.py"),
        Some(&vec![10, 25, 40, 55])
    );
    assert_eq!(
        meta.file_index_deps.get("src/c.py"),
        Some(&vec![10, 20, 30, 40])
    );

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
