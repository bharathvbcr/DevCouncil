//! Parity, fallback, read-only, and generation_summary tests for CSR v2 mmap
//! sidecars and persisted summary counters.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::csr::CsrGraphReader;
use devmap_store::{GenerationEdges, Store};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-csr-v2-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_fixture_store(label: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir(label);
    let src = dir.join("repo");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("base.py"),
        "def leaf(x):\n    return x + 1\n\ndef shared(x):\n    return leaf(x) * 2\n",
    )
    .unwrap();
    fs::write(
        src.join("mid.py"),
        "from base import shared, leaf\n\ndef middle(x):\n    return shared(x) + leaf(x)\n",
    )
    .unwrap();
    fs::write(
        src.join("app.py"),
        "from mid import middle\n\ndef entry():\n    return middle(10)\n",
    )
    .unwrap();

    let extractions = vec![
        extract_file("base.py", &fs::read_to_string(src.join("base.py")).unwrap()),
        extract_file("mid.py", &fs::read_to_string(src.join("mid.py")).unwrap()),
        extract_file("app.py", &fs::read_to_string(src.join("app.py")).unwrap()),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    (dir, db_path)
}

fn assert_edges_identical(mmap: &GenerationEdges, sql: &GenerationEdges) {
    assert_eq!(mmap.len(), sql.len());
    assert_eq!(mmap.is_empty(), sql.is_empty());
    assert_eq!(mmap.generation(), sql.generation());
    assert_eq!(mmap.symbol_count(), sql.symbol_count());
    assert_eq!(mmap.confidence_mismatches(), sql.confidence_mismatches());

    for id in 0..sql.len() as u32 {
        assert_eq!(
            mmap.source_symbol(id),
            sql.source_symbol(id),
            "edge {id} source_symbol"
        );
        assert_eq!(
            mmap.target_symbol(id),
            sql.target_symbol(id),
            "edge {id} target_symbol"
        );
        assert_eq!(
            mmap.source_file(id),
            sql.source_file(id),
            "edge {id} source_file"
        );
        assert_eq!(
            mmap.target_file(id),
            sql.target_file(id),
            "edge {id} target_file"
        );
        assert_eq!(
            mmap.confidence(id).to_bits(),
            sql.confidence(id).to_bits(),
            "edge {id} confidence"
        );
        assert_eq!(mmap.kind(id), sql.kind(id), "edge {id} kind");
        assert_eq!(
            mmap.kind_label(id),
            sql.kind_label(id),
            "edge {id} kind_label"
        );
        assert_eq!(
            mmap.resolution_label(id),
            sql.resolution_label(id),
            "edge {id} resolution_label"
        );
        assert_eq!(
            mmap.resolution(id),
            sql.resolution(id),
            "edge {id} resolution"
        );
        for min_conf in [0.0f32, 0.2, 0.4, 0.7, 0.9, 1.0] {
            assert_eq!(
                mmap.admits(id, min_conf),
                sql.admits(id, min_conf),
                "admits({id}, {min_conf}) differs"
            );
        }
    }

    // Symbol and file rank tables and bidirectional adjacencies match exactly.
    let m_sym_fwd: Vec<(&str, &[u32])> = mmap.symbols(false).collect();
    let s_sym_fwd: Vec<(&str, &[u32])> = sql.symbols(false).collect();
    assert_eq!(m_sym_fwd, s_sym_fwd, "forward symbols() differs");

    let m_sym_rev: Vec<(&str, &[u32])> = mmap.symbols(true).collect();
    let s_sym_rev: Vec<(&str, &[u32])> = sql.symbols(true).collect();
    assert_eq!(m_sym_rev, s_sym_rev, "reverse symbols() differs");

    let m_file_fwd: Vec<(&str, &[u32])> = mmap.files(false).collect();
    let s_file_fwd: Vec<(&str, &[u32])> = sql.files(false).collect();
    assert_eq!(m_file_fwd, s_file_fwd, "forward files() differs");

    let m_file_rev: Vec<(&str, &[u32])> = mmap.files(true).collect();
    let s_file_rev: Vec<(&str, &[u32])> = sql.files(true).collect();
    assert_eq!(m_file_rev, s_file_rev, "reverse files() differs");

    let mut symbols = BTreeSet::new();
    for id in 0..sql.len() as u32 {
        symbols.insert(sql.source_symbol(id));
        symbols.insert(sql.target_symbol(id));
    }
    assert!(!symbols.is_empty(), "fixture must produce edges");

    for sym in &symbols {
        assert_eq!(mmap.symbol_rank(sym), sql.symbol_rank(sym));
        assert_eq!(mmap.from_source_symbol(sym), sql.from_source_symbol(sym));
        assert_eq!(mmap.into_target_symbol(sym), sql.into_target_symbol(sym));
    }
    for rank in 0..sql.symbol_count() as u32 {
        assert_eq!(mmap.symbol_at_rank(rank), sql.symbol_at_rank(rank));
    }

    // Absent symbol lookups return empty slices on both.
    assert!(mmap.from_source_symbol("no::such::sym").is_empty());
    assert!(mmap.into_target_symbol("no::such::sym").is_empty());
    assert_eq!(mmap.symbol_rank("no::such::sym"), None);
}

#[test]
fn csr_v2_mmap_matches_sqlite_row_for_row_and_falls_back_cleanly() {
    let (dir, db_path) = build_fixture_store("parity");
    let csr_path = Store::csr_sidecar_path(&db_path);
    assert!(
        csr_path.is_file(),
        "save_generation must materialize CSR v2 sidecar"
    );

    // 1. Read-only open hits mmap CSR v2 directly.
    let ro = Store::open_read_only(&db_path).unwrap();
    assert!(
        ro.has_current_csr_v2_sidecar().unwrap(),
        "on-disk v2 CSR sidecar should be current"
    );
    let reader = ro
        .open_latest_csr_sidecar()
        .unwrap()
        .expect("v2 CSR sidecar should open");
    assert!(reader.is_v2(), "sidecar must be version 2");

    let (gen_mmap, mmap_edges) = ro.generation_edges_with_id().unwrap().unwrap();
    assert!(
        mmap_edges.is_mmap_backed(),
        "generation_edges_with_id must use mmap CSR v2 when sidecar is current"
    );

    // 2. Delete sidecar -> clean fallback to SQLite, read-only store never writes to disk.
    fs::remove_file(&csr_path).unwrap();
    let ro_missing = Store::open_read_only(&db_path).unwrap();
    assert!(!ro_missing.has_current_csr_v2_sidecar().unwrap());
    let (gen_sql, sql_edges) = ro_missing.generation_edges_with_id().unwrap().unwrap();
    assert_eq!(gen_mmap, gen_sql);
    assert!(
        !sql_edges.is_mmap_backed(),
        "missing sidecar must fall back to SQLite-built edges"
    );
    assert!(
        !csr_path.exists(),
        "read-only store must never recreate a missing CSR sidecar"
    );

    assert_edges_identical(&mmap_edges, &sql_edges);

    // 3. Corrupt / truncated sidecar -> clean fallback to SQLite without panic or error.
    fs::write(&csr_path, b"DEVMAP_CSR_CORRUPT_TRUNCATED").unwrap();
    let ro_corrupt = Store::open_read_only(&db_path).unwrap();
    assert!(!ro_corrupt.has_current_csr_v2_sidecar().unwrap());
    let (_, corrupt_fallback) = ro_corrupt.generation_edges_with_id().unwrap().unwrap();
    assert!(!corrupt_fallback.is_mmap_backed());
    assert_edges_identical(&mmap_edges, &corrupt_fallback);

    // 4. Stale-generation CSR v2 sidecar -> clean fallback to SQLite.
    let mut patched = sql_edges.as_ref().to_csr_writer().build();
    // Patch generation_id (bytes 16..24 in CsrHeader) to 999.
    patched[16..24].copy_from_slice(&999u64.to_le_bytes());
    assert!(CsrGraphReader::from_bytes(patched.clone()).is_ok());
    fs::write(&csr_path, &patched).unwrap();
    let ro_stale = Store::open_read_only(&db_path).unwrap();
    assert!(!ro_stale.has_current_csr_v2_sidecar().unwrap());
    let (_, stale_fallback) = ro_stale.generation_edges_with_id().unwrap().unwrap();
    assert!(!stale_fallback.is_mmap_backed());
    assert_edges_identical(&mmap_edges, &stale_fallback);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn generation_summary_persists_counts_and_partial_indexes_catch_tampering() {
    let (dir, db_path) = build_fixture_store("summary");
    let store = Store::open_read_only(&db_path).unwrap();
    let status = store.status(&db_path.to_string_lossy()).unwrap();
    let gen_id = status.latest_generation.expect("generation");
    assert_eq!(store.latest_generation_file_count().unwrap(), Some(3));
    assert!(status.node_count > 0);
    assert!(status.edge_count > 0);
    assert_eq!(store.edge_confidence_mismatches().unwrap(), Some(0));

    // Confirm `generation_summary` holds the exact persisted counters.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let (files, nodes, edges, mismatches, clean): (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT file_count, node_count, edge_count,
                        edge_confidence_mismatches, payload_encoding_clean
                   FROM generation_summary WHERE generation_id = ?1",
                [gen_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(files, 3);
        assert_eq!(nodes as usize, status.node_count);
        assert_eq!(edges as usize, status.edge_count);
        assert_eq!(mismatches, 0);
        assert_eq!(clean, 1);

        // Tamper with an edge confidence and verify `edge_confidence_mismatches`
        // catches it through the partial index.
        let changed = conn
            .execute(
                "UPDATE edge_rows SET confidence = 0.2
                  WHERE valid_to IS NULL AND resolution IS NOT NULL
                    AND CAST(ROUND(confidence * 1000) AS INTEGER) > 200",
                [],
            )
            .unwrap();
        assert!(changed > 0);
        let reopened = Store::open_read_only(&db_path).unwrap();
        assert_eq!(
            reopened.edge_confidence_mismatches().unwrap(),
            Some(changed)
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
