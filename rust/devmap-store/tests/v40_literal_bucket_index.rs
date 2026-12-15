//! Schema v40: payload-bucketed literal value index (`idx_payload_literals_bucket_value`).
//!
//! Verifies:
//! 1. Forward migration from v39 (`idx_payload_literals_value`) to v40 drops the
//!    unpartitioned global index, creates `idx_payload_literals_bucket_value`,
//!    and preserves exact & substring `search_literals` parity.
//! 2. `EXPLAIN QUERY PLAN` for exact `search_literals` probes
//!    `idx_payload_literals_bucket_value` rather than scanning `payload_literals`.
//! 3. A 20-file incremental build on a `Copy`-seeded 16 KiB-page store avoids
//!    whole-index B-tree page churn compared to the unpartitioned v39 index.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::model::{ExtractedLiteral, Extraction};
use devmap_resolve::Resolver;
use devmap_store::{
    Store, CURRENT_SCHEMA_VERSION, LITERAL_VALUE_BUCKET_SIZE, MIN_READER_SCHEMA_VERSION,
};
use rusqlite::Connection;

fn tmp_dir(label: &str) -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "devmap-v40-{label}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn synthetic_extraction(file_idx: usize, rev: usize, literals_per_file: usize) -> Extraction {
    let file_path = format!(
        "crates/pkg_{:02}/src/file_{:04}.rs",
        file_idx % 16,
        file_idx
    );
    let body = format!("pub fn f_{file_idx}_{rev}() -> usize {{ {rev} }}\n");
    let mut ext = extract_file(&file_path, &body);
    let mut literals = Vec::with_capacity(literals_per_file);
    for j in 0..literals_per_file {
        // Scatter literal prefixes across a..z so an unpartitioned `(value)` B-tree
        // must touch leaf pages across the entire alphabetical keyspace.
        let prefix = (b'a' + ((file_idx * 7 + j * 13 + rev * 5) % 26) as u8) as char;
        let value = format!("{prefix}::lit_{j:03}_f{file_idx:04}_r{rev}");
        literals.push(ExtractedLiteral {
            value,
            start_byte: 100 + j * 24,
            line: (j + 1) as u32,
            enclosing_qualified_name: format!("pkg::file_{file_idx:04}::fn_{}", j % 4),
            enclosing_name: format!("fn_{}", j % 4),
        });
    }
    ext.literals = literals;
    ext
}

fn save_all(store: &Store, extractions: &[Extraction]) {
    let resolution = Resolver::new()
        .resolve_all(extractions)
        .expect("resolve_all");
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation(extractions, &resolution, &analysis)
        .expect("save_generation");
}

fn count_changed_16k_pages(before: &[u8], after: &[u8]) -> usize {
    const PAGE: usize = 16 * 1024;
    let total_pages = after.len().div_ceil(PAGE);
    let mut changed = 0usize;
    for page_idx in 0..total_pages {
        let start = page_idx * PAGE;
        let end_after = (start + PAGE).min(after.len());
        let after_slice = &after[start..end_after];
        let before_slice = if start < before.len() {
            let end_before = (start + PAGE).min(before.len());
            &before[start..end_before]
        } else {
            &[]
        };
        if before_slice != after_slice {
            changed += 1;
        }
    }
    changed
}

#[test]
fn v39_store_migrates_cleanly_to_v40_and_preserves_literal_query_parity() {
    let dir = tmp_dir("migrate");
    let db = dir.join("devmap.sqlite");

    // Build a populated store, then downgrade it to v39 shape (with unpartitioned
    // `idx_payload_literals_value`).
    let extractions: Vec<Extraction> = (0..140).map(|i| synthetic_extraction(i, 0, 8)).collect();
    {
        let store = Store::open(&db).expect("open fresh store");
        save_all(&store, &extractions);
    }

    let sample_value = extractions[135].literals[3].value.clone();
    let sample_substr = format!("f{:04}_r0", 135);

    {
        let conn = Connection::open(&db).expect("raw sqlite open");
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_payload_literals_bucket_value;
             CREATE INDEX IF NOT EXISTS idx_payload_literals_value
                 ON payload_literals (value);
             PRAGMA user_version = 39;",
        )
        .expect("downgrade to v39");
    }

    // Re-opening through `Store::open` must migrate v39 -> v40.
    let migrated = Store::open(&db).expect("migrate v39 -> v40");
    let exact_page = migrated
        .search_literals(&sample_value, true, 10)
        .expect("exact search")
        .expect("generation present");
    assert_eq!(exact_page.total, 1);
    assert_eq!(exact_page.rows.len(), 1);
    assert_eq!(exact_page.rows[0].value, sample_value);
    assert_eq!(exact_page.rows[0].file_path, extractions[135].file_path);

    let sub_page = migrated
        .search_literals(&sample_substr, false, 20)
        .expect("substring search")
        .expect("generation present");
    assert_eq!(sub_page.total, 8);
    assert_eq!(sub_page.rows.len(), 8);

    drop(migrated);

    // Confirm catalog state after migration.
    let conn = Connection::open(&db).expect("inspect catalog");
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("user_version");
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert_eq!(CURRENT_SCHEMA_VERSION, 40);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 40);

    let old_idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_payload_literals_value'",
            [],
            |r| r.get(0),
        )
        .expect("old index count");
    assert_eq!(old_idx, 0, "legacy unpartitioned index must be dropped");

    let new_idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_payload_literals_bucket_value'",
            [],
            |r| r.get(0),
        )
        .expect("new index count");
    assert_eq!(new_idx, 1, "bucketed literal index must exist");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn exact_literal_search_uses_idx_payload_literals_bucket_value_plan() {
    let dir = tmp_dir("plan");
    let db = dir.join("devmap.sqlite");
    let extractions: Vec<Extraction> = (0..130).map(|i| synthetic_extraction(i, 0, 10)).collect();
    {
        let store = Store::open(&db).expect("open store");
        save_all(&store, &extractions);
    }

    let conn = Connection::open(&db).expect("open raw");
    let bucket_size = LITERAL_VALUE_BUCKET_SIZE;
    let sql = format!(
        "EXPLAIN QUERY PLAN
         WITH literal_buckets(bucket) AS (
             SELECT DISTINCT r.payload_id / {bucket_size}
               FROM file_rows r
               JOIN generations g
                 ON g.id = ? AND g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
         )
         SELECT p.path, l.line, l.span_start, l.value, l.qualified_name, l.symbol_name
           FROM literal_buckets b
           JOIN payload_literals l
             ON (l.payload_id / {bucket_size}) = b.bucket AND l.value = ?
           JOIN file_rows r ON r.payload_id = l.payload_id
           JOIN generations g
             ON g.id = ? AND g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
           JOIN paths p ON p.id = r.file_id
          ORDER BY p.path, l.line, l.span_start
          LIMIT ?"
    );
    let mut stmt = conn.prepare(&sql).expect("prepare explain");
    let details: Vec<String> = stmt
        .query_map(
            rusqlite::params![1_i64, "a::lit_000_f0000_r0", 1_i64, 10_i64],
            |r| r.get::<_, String>(3),
        )
        .expect("explain query")
        .collect::<Result<_, _>>()
        .expect("collect plan");
    assert!(
        details
            .iter()
            .any(|line| line.contains("idx_payload_literals_bucket_value")),
        "expected exact literal search to use idx_payload_literals_bucket_value, got plan: {details:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn copy_seeded_20_file_incremental_build_eliminates_global_literal_index_page_churn() {
    let dir = tmp_dir("copy-divergence");
    let anchor_v40 = dir.join("anchor_v40.sqlite");

    // 512 files * 100 scattered literals = 51,200 literals across 8 buckets (64 files/bucket).
    let file_count = 512usize;
    let literals_per_file = 100usize;
    let base_extractions: Vec<Extraction> = (0..file_count)
        .map(|i| synthetic_extraction(i, 0, literals_per_file))
        .collect();

    {
        let store = Store::open(&anchor_v40).expect("open v40 anchor");
        save_all(&store, &base_extractions);
        store.checkpoint_wal().expect("checkpoint anchor");
    }

    // Build an equivalent v39-indexed baseline copy (unpartitioned `idx_payload_literals_value`)
    // from the exact same data so we can compare 16 KiB page divergence apples-to-apples.
    let anchor_v39_shape = dir.join("anchor_v39_shape.sqlite");
    fs::copy(&anchor_v40, &anchor_v39_shape).expect("copy to v39 shape");
    {
        let conn = Connection::open(&anchor_v39_shape).expect("open v39 shape");
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_payload_literals_bucket_value;
             CREATE INDEX idx_payload_literals_value ON payload_literals (value);
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .expect("swap to unpartitioned index");
    }

    // Prepare 20 edited files with scattered literal values across a..z.
    let mut edited_extractions = base_extractions.clone();
    for (i, item) in edited_extractions.iter_mut().enumerate().take(20) {
        *item = synthetic_extraction(i, 1, literals_per_file);
    }

    // Measure v40 Copy-seeded lane page divergence on the 20-file incremental build.
    let lane_v40 = dir.join("lane_v40.sqlite");
    fs::copy(&anchor_v40, &lane_v40).expect("seed v40 lane");
    let v40_before = fs::read(&lane_v40).expect("read v40 before");
    let sample_edited_lit = edited_extractions[19].literals[40].value.clone();
    {
        let store = Store::open(&lane_v40).expect("open v40 lane");
        save_all(&store, &edited_extractions);
        let t0 = Instant::now();
        let found = store
            .search_literals(&sample_edited_lit, true, 10)
            .expect("exact search on v40")
            .expect("generation exists");
        let elapsed = t0.elapsed();
        assert_eq!(found.total, 1);
        assert_eq!(found.rows[0].value, sample_edited_lit);
        assert!(
            elapsed.as_millis() < 500,
            "exact literal search on bucketed index took too long: {elapsed:?}"
        );
        store.checkpoint_wal().expect("checkpoint v40 lane");
    }
    let v40_after = fs::read(&lane_v40).expect("read v40 after");
    let v40_changed_pages = count_changed_16k_pages(&v40_before, &v40_after);

    // Measure legacy unpartitioned index page divergence for the same 20-file literal writes.
    let lane_v39 = dir.join("lane_v39.sqlite");
    fs::copy(&anchor_v39_shape, &lane_v39).expect("seed v39 lane");
    let v39_before = fs::read(&lane_v39).expect("read v39 before");
    {
        let conn = Connection::open(&lane_v39).expect("open v39 lane");
        conn.execute_batch("BEGIN IMMEDIATE;").expect("begin");
        let max_pid: i64 = conn
            .query_row("SELECT MAX(payload_id) FROM file_payloads", [], |r| {
                r.get(0)
            })
            .expect("max payload_id");
        let mut insert_fp = conn
            .prepare(
                "INSERT INTO file_payloads
                    (payload_id, file_id, content_hash, language, parse_outcome_json, engine_json, extraction_json, payload_digest)
                 SELECT ?1, file_id, content_hash + 999999, language, parse_outcome_json, engine_json, extraction_json, payload_digest
                   FROM file_payloads WHERE payload_id = ?2",
            )
            .expect("prepare fp");
        let mut insert_lit = conn
            .prepare(
                "INSERT OR IGNORE INTO payload_literals
                    (payload_id, line, span_start, value, qualified_name, symbol_name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .expect("prepare lit");
        for (offset, ext) in edited_extractions.iter().take(20).enumerate() {
            let new_pid = max_pid + 1 + offset as i64;
            let src_pid = (offset + 1) as i64;
            insert_fp
                .execute(rusqlite::params![new_pid, src_pid])
                .expect("fp");
            for lit in &ext.literals {
                insert_lit
                    .execute(rusqlite::params![
                        new_pid,
                        i64::from(lit.line),
                        i64::try_from(lit.start_byte).unwrap_or(i64::MAX),
                        &lit.value,
                        &lit.enclosing_qualified_name,
                        &lit.enclosing_name,
                    ])
                    .expect("lit");
            }
        }
        drop(insert_fp);
        drop(insert_lit);
        conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("commit v39");
    }
    let v39_after = fs::read(&lane_v39).expect("read v39 after");
    let v39_changed_pages = count_changed_16k_pages(&v39_before, &v39_after);

    // Measure apples-to-apples literal-insert page divergence on the v40 bucketed index
    // (same raw SQL inserts as the v39 baseline, isolating literal-index page churn from
    // unrelated v36–v39 generation tables written by `save_generation`).
    let lane_v40_lit = dir.join("lane_v40_lit.sqlite");
    fs::copy(&anchor_v40, &lane_v40_lit).expect("seed v40 lit lane");
    let v40_lit_before = fs::read(&lane_v40_lit).expect("read v40 lit before");
    {
        let conn = Connection::open(&lane_v40_lit).expect("open v40 lit lane");
        conn.execute_batch("BEGIN IMMEDIATE;").expect("begin");
        let max_pid: i64 = conn
            .query_row("SELECT MAX(payload_id) FROM file_payloads", [], |r| {
                r.get(0)
            })
            .expect("max payload_id");
        let mut insert_fp = conn
            .prepare(
                "INSERT INTO file_payloads
                    (payload_id, file_id, content_hash, language, parse_outcome_json, engine_json, extraction_json, payload_digest)
                 SELECT ?1, file_id, content_hash + 999999, language, parse_outcome_json, engine_json, extraction_json, payload_digest
                   FROM file_payloads WHERE payload_id = ?2",
            )
            .expect("prepare fp");
        let mut insert_lit = conn
            .prepare(
                "INSERT OR IGNORE INTO payload_literals
                    (payload_id, line, span_start, value, qualified_name, symbol_name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .expect("prepare lit");
        for (offset, ext) in edited_extractions.iter().take(20).enumerate() {
            let new_pid = max_pid + 1 + offset as i64;
            let src_pid = (offset + 1) as i64;
            insert_fp
                .execute(rusqlite::params![new_pid, src_pid])
                .expect("fp");
            for lit in &ext.literals {
                insert_lit
                    .execute(rusqlite::params![
                        new_pid,
                        i64::from(lit.line),
                        i64::try_from(lit.start_byte).unwrap_or(i64::MAX),
                        &lit.value,
                        &lit.enclosing_qualified_name,
                        &lit.enclosing_name,
                    ])
                    .expect("lit");
            }
        }
        drop(insert_fp);
        drop(insert_lit);
        conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("commit v40 lit");
    }
    let v40_lit_after = fs::read(&lane_v40_lit).expect("read v40 lit after");
    let v40_lit_changed_pages = count_changed_16k_pages(&v40_lit_before, &v40_lit_after);

    eprintln!(
        "v40 Copy-lane 20-file divergence: full save={v40_changed_pages} pages ({:.2} MiB), \
         literals-only={v40_lit_changed_pages} pages ({:.2} MiB) vs v39 unpartitioned literal index: \
         {v39_changed_pages} pages ({:.2} MiB)",
        (v40_changed_pages * 16) as f64 / 1024.0,
        (v40_lit_changed_pages * 16) as f64 / 1024.0,
        (v39_changed_pages * 16) as f64 / 1024.0,
    );

    assert!(
        v40_lit_changed_pages * 2 < v39_changed_pages,
        "expected v40 bucketed literal index to cut Copy-lane literal-insert page divergence by >50%: \
         v40_lit_changed_pages={v40_lit_changed_pages} ({:.2} MiB) vs v39_changed_pages={v39_changed_pages} ({:.2} MiB)",
        (v40_lit_changed_pages * 16) as f64 / 1024.0,
        (v39_changed_pages * 16) as f64 / 1024.0,
    );
    assert!(
        v40_changed_pages < v39_changed_pages,
        "expected full v40 save_generation ({v40_changed_pages} pages) to stay below v39 literal-only divergence ({v39_changed_pages} pages)"
    );

    let _ = fs::remove_dir_all(&dir);
}
