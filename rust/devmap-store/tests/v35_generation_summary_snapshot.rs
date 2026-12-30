//! Integration tests for schema v41 `generation_summary_snapshots`:
//! - Commit-time persistence alongside `generation_edge_snapshots`
//! - Exact parity with live SQLite `unattributed_sites_naming`,
//!   `unattributed_sites_within`, and `unattributed_sites_in_files`
//! - Incremental differential writes with partial `extractions` slices
//! - Corruption, format-version mismatch, missing-row, and pruning fallbacks

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::{
    GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION, GENERATION_RETENTION, SCHEMA_READER_FLOORS,
    SUMMARY_SNAPSHOT_FORMAT_VERSION, SUMMARY_UNATTRIBUTED_SITES_PER_KEY,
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
        "devmap-v35-{label}-{}-{stamp}-{seq}",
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
            "def caller_a(obj):\n    obj.target_fn()\n    obj.no_such_symbol()\n    unbound_free()\n",
        ),
        (
            "src/b.py",
            "def caller_b(obj):\n    obj.target_fn()\n",
        ),
        (
            "src/c.py",
            "def caller_c(obj):\n    obj.target_fn()\n",
        ),
        (
            "src/d.py",
            "def caller_d(obj):\n    obj.target_fn()\n",
        ),
        (
            "src/e.py",
            "def caller_e(obj):\n    obj.target_fn()\n",
        ),
        (
            // CFML is the linked grammar with no call extractor; HCL has had
            // one since #192, so a .tf file is no longer call-blind.
            "infra/quiet.cfm",
            "<cfset probe = 1>\n",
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
fn summary_snapshot_persists_and_matches_live_sqlite_ledger() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 49);
    assert!(SCHEMA_READER_FLOORS.contains(&(35, 30)));

    let dir = tmp_dir("parity");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = sample_files();
    let (extractions, resolution, analysis) = run_pipeline(&files);
    let gen_id = store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    // Verify table row exists with expected format version.
    {
        let conn = Connection::open(&db).unwrap();
        let (ver, blob_len): (i64, i64) = conn
            .query_row(
                "SELECT format_version, length(snapshot_blob)
                   FROM generation_summary_snapshots
                  WHERE generation_id = ?1",
                [gen_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(ver, i64::from(SUMMARY_SNAPSHOT_FORMAT_VERSION));
        assert!(blob_len > 0);
    }

    let summary = store
        .generation_summary_snapshot(gen_id)
        .unwrap()
        .expect("summary snapshot must exist");
    assert_eq!(summary.generation_id(), gen_id);

    // Distinct live symbol names.
    assert!(summary.contains_symbol_name("target_fn"));
    assert!(summary.contains_symbol_name("helper"));
    assert!(!summary.contains_symbol_name("no_such_symbol"));

    // File metadata (language, clean, call-blind).
    let py_meta = summary.file_meta("src/core.py").expect("core.py metadata");
    assert_eq!(py_meta.language, "python");
    assert_eq!(py_meta.display_language, "python");
    assert!(py_meta.is_clean);
    assert!(!py_meta.is_call_blind);

    let cfm_meta = summary
        .file_meta("infra/quiet.cfm")
        .expect("quiet.cfm metadata");
    assert!(cfm_meta.is_call_blind);
    assert!(summary.file_meta("does/not/exist.py").is_none());

    // Exact parity with live SQLite for `by_callee`, `by_source_symbol`, and `by_source_file`.
    let callee_keys = vec![
        "target_fn".to_string(),
        "no_such_symbol".to_string(),
        "unbound_free".to_string(),
    ];
    let live_callees = store
        .unattributed_sites_naming(gen_id, &callee_keys, SUMMARY_UNATTRIBUTED_SITES_PER_KEY)
        .unwrap()
        .unwrap();
    for key in &callee_keys {
        let (live_rows, live_trunc) = &live_callees[key];
        let (snap_rows, snap_trunc) = summary.unattributed_by_callee(key);
        assert_eq!(
            snap_trunc, *live_trunc,
            "truncation mismatch for callee {key}"
        );
        let live_pairs: Vec<(&str, &str, bool)> = live_rows
            .iter()
            .map(|r| {
                (
                    r.source_file.as_str(),
                    r.callee_name.as_str(),
                    r.receiver.as_deref().is_some_and(|rv| rv.contains("::")),
                )
            })
            .collect();
        let snap_pairs: Vec<(&str, &str, bool)> = snap_rows
            .iter()
            .map(|r| (r.source_file, r.callee_name, r.receiver_is_qualified_path))
            .collect();
        assert_eq!(snap_pairs, live_pairs, "sites mismatch for callee {key}");
    }
    // `target_fn` has 5 unattributed receiver callers -> capped at 4 and truncated=true.
    let (target_sites, target_trunc) = summary.unattributed_by_callee("target_fn");
    assert!(target_trunc);
    assert_eq!(target_sites.len(), SUMMARY_UNATTRIBUTED_SITES_PER_KEY);

    let sym_keys = vec![
        "src/a.py::caller_a".to_string(),
        "src/b.py::caller_b".to_string(),
    ];
    let live_syms = store
        .unattributed_sites_within(gen_id, &sym_keys, SUMMARY_UNATTRIBUTED_SITES_PER_KEY)
        .unwrap()
        .unwrap();
    for key in &sym_keys {
        let (live_rows, live_trunc) = &live_syms[key];
        let (snap_rows, snap_trunc) = summary.unattributed_by_source_symbol(key);
        assert_eq!(
            snap_trunc, *live_trunc,
            "truncation mismatch for symbol {key}"
        );
        let live_pairs: Vec<(&str, &str)> = live_rows
            .iter()
            .map(|r| (r.source_file.as_str(), r.callee_name.as_str()))
            .collect();
        let snap_pairs: Vec<(&str, &str)> = snap_rows
            .iter()
            .map(|r| (r.source_file, r.callee_name))
            .collect();
        assert_eq!(snap_pairs, live_pairs, "sites mismatch for symbol {key}");
    }

    let file_keys = vec!["src/a.py".to_string(), "src/core.py".to_string()];
    let live_files = store
        .unattributed_sites_in_files(gen_id, &file_keys, SUMMARY_UNATTRIBUTED_SITES_PER_KEY)
        .unwrap()
        .unwrap();
    for key in &file_keys {
        let (live_rows, live_trunc) = &live_files[key];
        let (snap_rows, snap_trunc) = summary.unattributed_by_source_file(key);
        assert_eq!(
            snap_trunc, *live_trunc,
            "truncation mismatch for file {key}"
        );
        let live_pairs: Vec<(&str, &str)> = live_rows
            .iter()
            .map(|r| (r.source_file.as_str(), r.callee_name.as_str()))
            .collect();
        let snap_pairs: Vec<(&str, &str)> = snap_rows
            .iter()
            .map(|r| (r.source_file, r.callee_name))
            .collect();
        assert_eq!(snap_pairs, live_pairs, "sites mismatch for file {key}");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn incremental_partial_slice_commit_updates_summary_snapshot() {
    let dir = tmp_dir("incremental");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files1 = vec![
        ("src/a.py", "def alpha():\n    return 1\n"),
        ("src/b.py", "def beta():\n    return 2\n"),
    ];
    let (ext1, res1, ana1) = run_pipeline(&files1);
    let g1 = store.save_generation(&ext1, &res1, &ana1).unwrap();
    let s1 = store.generation_summary_snapshot(g1).unwrap().unwrap();
    assert!(s1.contains_symbol_name("alpha"));
    assert!(s1.contains_symbol_name("beta"));
    assert!(s1.file_meta("src/a.py").is_some());
    assert!(s1.file_meta("src/b.py").is_some());

    // Partial-slice differential write: modify `src/b.py` (rename beta -> gamma),
    // carry `src/a.py` forward without passing it in `extractions`.
    let files2_full = vec![
        ("src/a.py", "def alpha():\n    return 1\n"),
        ("src/b.py", "def gamma():\n    return 3\n"),
    ];
    let (ext2_full, res2, ana2) = run_pipeline(&files2_full);
    // #497: a differential write that carries files forward must bring the
    // whole-tree architecture, derived over the full merged extractions.
    let architecture = devmap_store::derive_generation_architecture(0, &ext2_full, &res2, &ana2);
    let fresh_only: Vec<_> = ext2_full
        .into_iter()
        .filter(|e| e.file_path == "src/b.py")
        .collect();
    let g2 = store
        .save_generation_with_opts(
            &fresh_only,
            &res2,
            &ana2,
            GenerationWriteOpts {
                affected_paths: vec!["src/b.py".to_string()],
                architecture: Some(architecture),
                ..Default::default()
            },
        )
        .unwrap();

    let s2 = store.generation_summary_snapshot(g2).unwrap().unwrap();
    assert!(s2.contains_symbol_name("alpha"));
    assert!(!s2.contains_symbol_name("beta"));
    assert!(s2.contains_symbol_name("gamma"));
    assert!(s2.file_meta("src/a.py").is_some());
    assert!(s2.file_meta("src/b.py").is_some());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_missing_and_pruned_summary_snapshots_fall_back_cleanly() {
    let dir = tmp_dir("fallback");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = sample_files();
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

    let pruned_gen = gens[0];
    let latest_gen = *gens.last().unwrap();

    // Pruned generation's summary snapshot row was removed and lookup returns None.
    assert!(store
        .generation_summary_snapshot(pruned_gen)
        .unwrap()
        .is_none());
    assert!(store
        .generation_summary_snapshot(latest_gen)
        .unwrap()
        .is_some());
    {
        let conn = Connection::open(&db).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM generation_summary_snapshots WHERE generation_id = ?1",
                [pruned_gen],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    // Corrupt blob -> returns Ok(None) on fresh Store handle.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE generation_summary_snapshots SET snapshot_blob = x'deadbeef' WHERE generation_id = ?1",
            [latest_gen],
        )
        .unwrap();
    }
    let fresh = Store::open(&db).unwrap();
    assert!(fresh
        .generation_summary_snapshot(latest_gen)
        .unwrap()
        .is_none());

    // Wrong format version -> returns Ok(None).
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE generation_summary_snapshots SET format_version = 999 WHERE generation_id = ?1",
            [latest_gen],
        )
        .unwrap();
    }
    let fresh = Store::open(&db).unwrap();
    assert!(fresh
        .generation_summary_snapshot(latest_gen)
        .unwrap()
        .is_none());

    // Deleted row -> returns Ok(None).
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM generation_summary_snapshots", [])
            .unwrap();
    }
    let fresh = Store::open(&db).unwrap();
    assert!(fresh
        .generation_summary_snapshot(latest_gen)
        .unwrap()
        .is_none());

    let _ = fs::remove_dir_all(&dir);
}
