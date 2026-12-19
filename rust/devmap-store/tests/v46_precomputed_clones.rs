//! Integration tests for schema v46 precomputed per-generation clone summary
//! tables (`generation_clone_meta` and `generation_clone_groups`).
//!
//! Covers:
//! - Schema v46 creation with `MIN_READER_SCHEMA_VERSION = 30` and `(46, 30)` floor
//! - Cold build population matching `compute_precomputed_clones`
//! - Unchanged incremental build carry-forward (zero LSH recomputation)
//! - Changed incremental build recomputation and generation pruning cleanup
//! - v45 -> v46 schema migration

use devmap_analyze::{analyze, compute_precomputed_clones, CloneCandidate, CloneGranularity};
use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::{
    GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION,
    SCHEMA_READER_FLOORS,
};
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
        "devmap-v46-clones-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn dup_fn_body(fn_name: &str, var_a: &str, var_b: &str, extra_stmt: &str) -> String {
    format!(
        "def {fn_name}({var_a}, {var_b}):\n\
         \x20\x20\x20\x20total = 0\n\
         \x20\x20\x20\x20for idx in range(len({var_a})):\n\
         \x20\x20\x20\x20\x20\x20\x20\x20item = {var_a}[idx]\n\
         \x20\x20\x20\x20\x20\x20\x20\x20if item > 0:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20total += item * {var_b}\n\
         \x20\x20\x20\x20\x20\x20\x20\x20elif item < 0:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20total -= item\n\
         \x20\x20\x20\x20\x20\x20\x20\x20else:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20total += 1\n\
         \x20\x20\x20\x20{extra_stmt}\n\
         \x20\x20\x20\x20return total\n"
    )
}

fn sample_files() -> Vec<(&'static str, String)> {
    let exact_body = dup_fn_body("compute_exact", "values", "scale", "total += 2");
    let structural_body = dup_fn_body("compute_struct", "nums", "factor", "total += 2");
    let near_body = dup_fn_body(
        "compute_near",
        "values",
        "scale",
        "total += 2\n    if total > 100:\n        total = 100",
    );
    vec![
        ("src/a.py", exact_body.clone()),
        (
            "src/b.py",
            format!("{exact_body}\n{structural_body}\n{near_body}"),
        ),
        ("tests/test_dup.py", exact_body),
    ]
}

fn run_pipeline(
    files: &[(&str, String)],
) -> (
    Vec<devmap_extract::model::Extraction>,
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
fn v46_schema_populates_precomputed_clone_tables_and_preserves_v30_floor() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 46);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    assert_eq!(SCHEMA_READER_FLOORS.last(), Some(&(46, 30)));

    let dir = tmp_dir("populate");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = sample_files();
    let (extractions, resolution, analysis) = run_pipeline(&files);
    let gen_id = store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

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

    // Compare persisted meta and groups against direct computation from live candidates.
    let (mut cands, unsigned) = store.latest_clone_candidates().unwrap();
    cands.extend(store.latest_clone_block_candidates().unwrap());
    cands.retain(|c: &CloneCandidate| !devmap_extract::languages::is_test_path(&c.file_path));
    let expected = compute_precomputed_clones(&cands, unsigned);
    assert!(
        !expected.groups.is_empty(),
        "fixture should produce clone groups"
    );

    let meta = store
        .precomputed_clone_meta(gen_id)
        .unwrap()
        .expect("v46 generation_clone_meta row");
    assert_eq!(meta.signed_symbols, expected.signed_symbols);
    assert_eq!(meta.unsigned_symbols, expected.unsigned_symbols);
    assert_eq!(meta.lsh_buckets_skipped, expected.lsh_buckets_skipped);
    assert_eq!(
        meta.lsh_candidates_affected,
        expected.lsh_candidates_affected
    );
    assert_eq!(meta.lsh_incomplete, expected.lsh_incomplete);
    assert_eq!(
        meta.symbol_lsh_buckets_skipped,
        expected.symbol_lsh_buckets_skipped
    );
    assert_eq!(
        meta.symbol_lsh_candidates_affected,
        expected.symbol_lsh_candidates_affected
    );
    assert_eq!(meta.symbol_lsh_incomplete, expected.symbol_lsh_incomplete);
    assert_eq!(meta.groups_total, expected.groups.len());

    let persisted = store
        .precomputed_clone_groups(gen_id, CloneGranularity::All, None, 0, false)
        .unwrap();
    assert_eq!(persisted.len(), expected.groups.len());
    for ((got, _), exp) in persisted.iter().zip(expected.groups.iter()) {
        assert_eq!(got.kind, exp.group.kind);
        assert_eq!(got.signature, exp.group.signature);
        assert_eq!(got.min_nodes, exp.group.min_nodes);
        assert_eq!(got.is_block, exp.group.is_block);
        assert_eq!(got.members.len(), exp.group.members.len());
    }

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v46_unchanged_incremental_build_copies_forward_without_recomputing() {
    let dir = tmp_dir("unchanged-carry");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = sample_files();
    let (extractions, resolution, analysis) = run_pipeline(&files);
    let gen1 = store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    // Stamp a sentinel in gen1's `generation_clone_meta` so we can prove gen2
    // copied forward from SQL rather than recomputing LSH.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE generation_clone_meta SET signed_symbols = 98765 WHERE generation_id = ?1",
            [gen1],
        )
        .unwrap();
    }

    // Commit gen2 with identical extractions (zero file payload changes).
    let gen2 = store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    assert_ne!(gen1, gen2);

    let meta2 = store
        .precomputed_clone_meta(gen2)
        .unwrap()
        .expect("gen2 meta copied forward");
    assert_eq!(
        meta2.signed_symbols, 98765,
        "unchanged build must copy forward generation_clone_meta without recomputing LSH"
    );

    let g1 = store
        .precomputed_clone_groups(gen1, CloneGranularity::All, None, 0, false)
        .unwrap();
    let g2 = store
        .precomputed_clone_groups(gen2, CloneGranularity::All, None, 0, false)
        .unwrap();
    assert_eq!(g1.len(), g2.len());
    assert!(!g2.is_empty());

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v46_changed_build_recomputes_and_prune_deletes_old_generations() {
    let dir = tmp_dir("changed-prune");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files1 = sample_files();
    let (ext1, res1, ana1) = run_pipeline(&files1);
    let gen1 = store.save_generation(&ext1, &res1, &ana1).unwrap();

    // Add a new file with another exact duplicate so gen2 has changed payloads.
    let mut files2 = sample_files();
    files2.push((
        "src/c.py",
        dup_fn_body("compute_exact", "values", "scale", "total += 2"),
    ));
    let (ext2, res2, ana2) = run_pipeline(&files2);
    let arch2 = devmap_store::derive_generation_architecture(0, &ext2, &res2, &ana2);
    let gen2 = store
        .save_generation_with_opts(
            &ext2[3..],
            &res2,
            &ana2,
            GenerationWriteOpts {
                affected_paths: vec!["src/c.py".to_string()],
                architecture: Some(arch2),
                ..Default::default()
            },
        )
        .unwrap();

    let meta1 = store.precomputed_clone_meta(gen1).unwrap().unwrap();
    let meta2 = store.precomputed_clone_meta(gen2).unwrap().unwrap();
    assert!(
        meta2.signed_symbols > meta1.signed_symbols,
        "changed build must recompute generation_clone_meta"
    );

    // Prune keeping only the latest generation (gen2).
    let pruned = store.prune_generations_except_latest(1).unwrap();
    assert_eq!(pruned, 1);

    let conn = Connection::open(&db).unwrap();
    for table in ["generation_clone_meta", "generation_clone_groups"] {
        let old_count: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE generation_id = ?1"),
                [gen1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            old_count, 0,
            "{table} must have 0 rows for pruned generation {gen1}"
        );
        let new_count: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE generation_id = ?1"),
                [gen2],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            new_count > 0,
            "{table} must retain rows for live generation {gen2}"
        );
    }

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v45_store_migrates_cleanly_to_v46() {
    let dir = tmp_dir("migrate-v45");
    let db = dir.join("devmap.sqlite");
    {
        let store = Store::open(&db).unwrap();
        let files = sample_files();
        let (ext, res, ana) = run_pipeline(&files);
        store.save_generation(&ext, &res, &ana).unwrap();
    }
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP TABLE generation_clone_groups;
             DROP TABLE generation_clone_meta;
             PRAGMA user_version = 45;",
        )
        .unwrap();
    }

    let store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let uv: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(uv, 46);
    for table in ["generation_clone_meta", "generation_clone_groups"] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "migrated store must have table {table}");
    }
    // Pre-existing v45 generation has no precomputed clone meta yet -> returns None cleanly.
    let gen_id = store.latest_generation_id().unwrap().unwrap();
    assert!(store.precomputed_clone_meta(gen_id).unwrap().is_none());

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}
