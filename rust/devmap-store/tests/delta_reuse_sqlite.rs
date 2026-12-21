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
        resolver_snapshot_blob: Some(encode_resolver_snapshot_zst(&resolver1).unwrap()),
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
        resolver_snapshot_blob: Some(encode_resolver_snapshot_zst(&resolver2).unwrap()),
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
    assert_eq!(
        saved_blob, initial_blob,
        "resolver_snapshot_blob: None must preserve existing blob bytes verbatim"
    );

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
