//! Integration tests for schema v43 precomputed graph-intelligence tables:
//! - Additive v42->v43 migration preserving `MIN_READER_SCHEMA_VERSION == 30`
//! - Full and incremental build population of `generation_intel_meta`,
//!   `generation_god_nodes`, `generation_import_cycles`, and
//!   `generation_file_coupling`
//! - Pruning cleanup of superseded generations

use devmap_analyze::{analyze, compute_precomputed_intel, symbol_sizes_from_extractions};
use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::{
    GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION, GENERATION_RETENTION,
    MIN_READER_SCHEMA_VERSION,
};
use rusqlite::Connection;
use std::collections::BTreeSet;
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

fn sample_files() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "src/core.py",
            "def target_fn():\n    return 1\n\ndef helper():\n    return target_fn()\n",
        ),
        (
            "src/a.py",
            "from src.b import b_fn\nfrom src.core import target_fn\n\ndef a_fn():\n    return b_fn() + target_fn()\n",
        ),
        (
            "src/b.py",
            "from src.a import a_fn\nfrom src.core import target_fn\n\ndef b_fn():\n    return a_fn() + target_fn()\n",
        ),
        (
            "src/leaf.py",
            "def leaf_fn():\n    return 42\n",
        ),
        (
            "tests/test_core.py",
            "from src.core import target_fn\n\ndef test_target():\n    assert target_fn() == 1\n",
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
fn v43_schema_populates_precomputed_intel_tables_and_preserves_v30_floor() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 46);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);

    let dir = tmp_dir("populate");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = sample_files();
    let (extractions, resolution, analysis) = run_pipeline(&files);
    let gen_id = store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let known: BTreeSet<&str> = extractions.iter().map(|e| e.file_path.as_str()).collect();
    let sizes = symbol_sizes_from_extractions(&extractions);
    let expected = compute_precomputed_intel(&resolution.edges, &known, &sizes);
    assert!(!expected.god_nodes.is_empty());
    assert!(!expected.circular_imports.is_empty());
    assert!(!expected.file_coupling.is_empty());

    let conn = Connection::open(&db).unwrap();
    let user_ver: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_ver, 46);

    let reader_floor: i32 = conn
        .query_row(
            "SELECT min_reader_schema FROM reader_compat WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reader_floor, 30);

    let (god_total, cycle_total, coupling_total): (i64, i64, i64) = conn
        .query_row(
            "SELECT god_nodes_total, import_cycles_total, file_coupling_total
               FROM generation_intel_meta
              WHERE generation_id = ?1",
            [gen_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(god_total as usize, expected.god_nodes.len());
    assert_eq!(cycle_total as usize, expected.circular_imports.len());
    assert_eq!(coupling_total as usize, expected.file_coupling.len());

    let stored_gods: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_god_nodes WHERE generation_id = ?1",
            [gen_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_gods, god_total);

    let stored_cycles: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_import_cycles WHERE generation_id = ?1",
            [gen_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_cycles, cycle_total);

    let stored_coupling: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_file_coupling WHERE generation_id = ?1",
            [gen_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_coupling, coupling_total);
}

#[test]
fn v43_incremental_build_and_pruning_keep_tables_consistent() {
    let dir = tmp_dir("incremental_prune");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = sample_files();
    let (extractions, resolution, analysis) = run_pipeline(&files);
    let gen1 = store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    // Perform an incremental differential write with only 1 changed file.
    let mut updated_files = files.clone();
    updated_files[3] = (
        "src/leaf.py",
        "from src.core import target_fn\n\ndef leaf_fn():\n    return target_fn() + 1\n",
    );
    let (full_ext2, res2, ana2) = run_pipeline(&updated_files);
    let architecture = devmap_store::derive_generation_architecture(0, &full_ext2, &res2, &ana2);
    let changed_only = vec![full_ext2[3].clone()];
    let gen2 = store
        .save_generation_with_opts(
            &changed_only,
            &res2,
            &ana2,
            GenerationWriteOpts {
                affected_paths: vec!["src/leaf.py".to_string()],
                architecture: Some(architecture),
                ..Default::default()
            },
        )
        .unwrap();

    let known2: BTreeSet<&str> = full_ext2.iter().map(|e| e.file_path.as_str()).collect();
    let sizes2 = symbol_sizes_from_extractions(&full_ext2);
    let expected2 = compute_precomputed_intel(&res2.edges, &known2, &sizes2);

    let conn = Connection::open(&db).unwrap();
    let (god_total, cycle_total, coupling_total): (i64, i64, i64) = conn
        .query_row(
            "SELECT god_nodes_total, import_cycles_total, file_coupling_total
               FROM generation_intel_meta
              WHERE generation_id = ?1",
            [gen2],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(god_total as usize, expected2.god_nodes.len());
    assert_eq!(cycle_total as usize, expected2.circular_imports.len());
    assert_eq!(coupling_total as usize, expected2.file_coupling.len());

    // Push past GENERATION_RETENTION and prune; gen1 should be removed from all v43 tables.
    for _ in 0..(GENERATION_RETENTION + 2) {
        store.save_generation(&full_ext2, &res2, &ana2).unwrap();
    }
    let pruned = store
        .prune_generations_keeping(GENERATION_RETENTION, &[])
        .unwrap();
    assert!(pruned > 0);

    for table in [
        "generation_intel_meta",
        "generation_god_nodes",
        "generation_import_cycles",
        "generation_file_coupling",
    ] {
        let remaining: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE generation_id = ?1"),
                [gen1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "{table} should be pruned for gen {gen1}");
    }
}

#[test]
fn v42_store_migrates_cleanly_to_v43() {
    let dir = tmp_dir("migrate_v42_v43");
    let db = dir.join("devmap.sqlite");
    {
        let store = Store::open(&db).unwrap();
        let files = sample_files();
        let (extractions, resolution, analysis) = run_pipeline(&files);
        store
            .save_generation(&extractions, &resolution, &analysis)
            .unwrap();
    }
    // Simulate a v43 store by dropping the v46 symbol edge indexes, the v45 `ask_body_fts` table, and the four v44 tables, then stamping user_version = 43.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_edge_rows_source_symbol;
             DROP INDEX IF EXISTS idx_edge_rows_target_symbol;
             DROP TABLE IF EXISTS ask_body_fts;
             DROP TABLE generation_intel_meta;
             DROP TABLE generation_god_nodes;
             DROP TABLE generation_import_cycles;
             DROP TABLE generation_file_coupling;
             PRAGMA user_version = 43;",
        )
        .unwrap();
    }
    // Re-open as writer: migrates v43 -> v44 -> v45 -> v46 cleanly.
    let _store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let user_ver: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_ver, 46);
    for table in [
        "generation_intel_meta",
        "generation_god_nodes",
        "generation_import_cycles",
        "generation_file_coupling",
    ] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            exists, 1,
            "table {table} must exist after v43->v44 migration"
        );
    }
}
