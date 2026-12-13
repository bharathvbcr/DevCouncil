//! Schema v35: payload-bucketed literal value index (`idx_payload_literals_bucket_value`).
//!
//! Verifies:
//! 1. Forward migration from v34 (`idx_payload_literals_value`) to v35 drops the
//!    unpartitioned global index, creates `idx_payload_literals_bucket_value`,
//!    and preserves exact & substring `search_literals` parity.
//! 2. `EXPLAIN QUERY PLAN` for exact `search_literals` probes
//!    `idx_payload_literals_bucket_value` rather than scanning `payload_literals`.
//! 3. A 20-file incremental build on a `Copy`-seeded 16 KiB-page store avoids
//!    whole-index B-tree page churn compared to the unpartitioned v34 index.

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
        "devmap-v35-{label}-{}-{unique}",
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
fn v34_store_migrates_cleanly_to_v35_and_preserves_literal_query_parity() {
    let dir = tmp_dir("migrate");
    let db = dir.join("devmap.sqlite");

    // Build a populated store, then downgrade it to v34 shape (with unpartitioned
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
             PRAGMA user_version = 34;",
        )
        .expect("downgrade to v34");
    }

    // Re-opening through `Store::open` must migrate v34 -> v35.
    let migrated = Store::open(&db).expect("migrate v34 -> v35");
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
    assert_eq!(CURRENT_SCHEMA_VERSION, 37);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 37);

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
         SELECT p.path, l.line, l.span_start, l.value,
                COALESCE(n.qualified_name, ''), COALESCE(n.name, '')
           FROM literal_buckets b
          CROSS JOIN payload_literals l
             ON (l.payload_id / {bucket_size}) = b.bucket AND l.value = ?
           JOIN file_rows r ON r.payload_id = l.payload_id
           JOIN generations g
             ON g.id = ? AND g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
           JOIN paths p ON p.id = r.file_id
           LEFT JOIN payload_nodes n
             ON n.payload_id = l.payload_id AND n.ord_in_file = l.symbol_ord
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

/// Append the first 20 edited files' payloads and literals to `path` with raw
/// inserts and nothing else, so two index shapes can be compared on exactly the
/// same literal writes.
fn raw_literal_inserts(path: &std::path::Path, edited_extractions: &[Extraction]) {
    let conn = Connection::open(path).expect("open lane");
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
                    (payload_id, line, span_start, value, symbol_ord)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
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
                    // v37 stores the enclosing symbol's place, not its names;
                    // both index shapes get the same rows either way.
                    -1_i64,
                ])
                .expect("lit");
        }
    }
    drop(insert_fp);
    drop(insert_lit);
    conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("commit raw literal inserts");
}

#[test]
fn copy_seeded_20_file_incremental_build_eliminates_global_literal_index_page_churn() {
    let dir = tmp_dir("copy-divergence");
    let anchor_v35 = dir.join("anchor_v35.sqlite");

    // 512 files * 80 scattered literals = 40,960 literals across 8 buckets (64 files/bucket).
    let file_count = 512usize;
    let literals_per_file = 80usize;
    let base_extractions: Vec<Extraction> = (0..file_count)
        .map(|i| synthetic_extraction(i, 0, literals_per_file))
        .collect();

    {
        let store = Store::open(&anchor_v35).expect("open v35 anchor");
        save_all(&store, &base_extractions);
        store.checkpoint_wal().expect("checkpoint anchor");
    }

    // Build an equivalent v34-indexed baseline copy (unpartitioned `idx_payload_literals_value`)
    // from the exact same data so we can compare 16 KiB page divergence apples-to-apples.
    let anchor_v34_shape = dir.join("anchor_v34_shape.sqlite");
    fs::copy(&anchor_v35, &anchor_v34_shape).expect("copy to v34 shape");
    {
        let conn = Connection::open(&anchor_v34_shape).expect("open v34 shape");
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

    // Measure v35 Copy-seeded lane page divergence on the 20-file incremental build.
    let lane_v35 = dir.join("lane_v35.sqlite");
    fs::copy(&anchor_v35, &lane_v35).expect("seed v35 lane");
    let v35_before = fs::read(&lane_v35).expect("read v35 before");
    let sample_edited_lit = edited_extractions[19].literals[40].value.clone();
    {
        let store = Store::open(&lane_v35).expect("open v35 lane");
        save_all(&store, &edited_extractions);
        let t0 = Instant::now();
        let found = store
            .search_literals(&sample_edited_lit, true, 10)
            .expect("exact search on v35")
            .expect("generation exists");
        let elapsed = t0.elapsed();
        assert_eq!(found.total, 1);
        assert_eq!(found.rows[0].value, sample_edited_lit);
        assert!(
            elapsed.as_millis() < 500,
            "exact literal search on bucketed index took too long: {elapsed:?}"
        );
        store.checkpoint_wal().expect("checkpoint v35 lane");
    }
    let v35_after = fs::read(&lane_v35).expect("read v35 after");
    let v35_changed_pages = count_changed_16k_pages(&v35_before, &v35_after);

    // Measure legacy unpartitioned index page divergence for the same 20-file literal writes.
    let lane_v34 = dir.join("lane_v34.sqlite");
    fs::copy(&anchor_v34_shape, &lane_v34).expect("seed v34 lane");
    let v34_before = fs::read(&lane_v34).expect("read v34 before");
    raw_literal_inserts(&lane_v34, &edited_extractions);
    let v34_after = fs::read(&lane_v34).expect("read v34 after");
    let v34_changed_pages = count_changed_16k_pages(&v34_before, &v34_after);

    // The same raw literal writes on the bucketed index. The full
    // `save_generation` above also writes every other per-generation table this
    // branch keeps (edge snapshots, status summary, `ask_fts`, routes), which
    // the v34 side does not, so the like-for-like comparison is this one.
    let lane_v35_raw = dir.join("lane_v35_raw.sqlite");
    fs::copy(&anchor_v35, &lane_v35_raw).expect("seed v35 raw lane");
    let v35_raw_before = fs::read(&lane_v35_raw).expect("read v35 raw before");
    raw_literal_inserts(&lane_v35_raw, &edited_extractions);
    let v35_raw_after = fs::read(&lane_v35_raw).expect("read v35 raw after");
    let v35_raw_changed_pages = count_changed_16k_pages(&v35_raw_before, &v35_raw_after);

    eprintln!(
        "20-file literal writes: v35 bucketed {v35_raw_changed_pages} pages vs v34 unpartitioned {v34_changed_pages} pages; \
         full v35 save_generation {v35_changed_pages} pages ({:.2} MiB)",
        (v35_changed_pages * 16) as f64 / 1024.0,
    );

    assert!(
        v35_raw_changed_pages * 2 < v34_changed_pages,
        "expected v35 bucketed literal index to cut Copy-lane page divergence of the same \
         literal writes by >50%: v35={v35_raw_changed_pages} vs v34={v34_changed_pages} pages",
    );
    assert!(
        v35_changed_pages < v34_changed_pages,
        "a whole v35 20-file save_generation ({v35_changed_pages} pages) should still dirty \
         fewer pages than the v34 literal inserts alone ({v34_changed_pages} pages)",
    );

    let _ = fs::remove_dir_all(&dir);
}
