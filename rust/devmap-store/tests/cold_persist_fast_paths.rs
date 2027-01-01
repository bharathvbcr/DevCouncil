//! Regression tests for cold persistence fast paths:
//! - `Store::latest_unresolved_class_counts` queries `ledger_rows` directly
//!   without scanning/joining `symbol_texts` via the v47 `unresolved_rows` view.
//! - `build_history` (`symbols`, `edges`, `files`, `languages_covered`) and
//!   `generation_status_summary` (`node_count`, `edge_count`, `payload_encoding_clean`)
//!   match direct SQL ground truth across cold, full-rewrite, staged/streamed,
//!   incremental, and legacy-unconverted payload writes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use std::sync::Arc;

use devmap_analyze::{analyze, analyze_with_packages_streaming, DiscoveryCoverage};
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::interned::{InternedResolutionResult, InterningResolutionChunkSink};
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::payload_stage::{PayloadStagingDb, PreparedStagedBatch};
use devmap_store::reuse_cache::Stage2SidecarWriter;
use devmap_store::{
    derive_generation_architecture, GenerationSidecars, GenerationWriteOpts, Store,
    CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION,
};
use rusqlite::{params, Connection};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "devmap-cold-persist-{label}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn multi_language_extractions() -> Vec<Extraction> {
    vec![
        extract_file(
            "src/alpha.py",
            "from beta import compute\n\ndef entry():\n    return compute(1) + unknown_py_call() + unknown_py_call()\n\ndef helper():\n    return len([1, 2, 3])\n",
        ),
        extract_file(
            "src/beta.py",
            "def compute(x):\n    return double(x) + another_missing_py()\n\ndef double(y):\n    return y * 2\n",
        ),
        extract_file(
            "web/app.ts",
            "export function boot(items: number[]) {\n  items.push(1);\n  return missingTsHelper(items);\n}\n",
        ),
        extract_file(
            "core/math.rs",
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn run() -> i32 { add(1, 2) + unknown_rs_fn() }\n",
        ),
    ]
}

fn assert_history_and_summary_parity(conn: &Connection, gen_id: u32) {
    let (h_symbols, h_edges, h_files, h_langs): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT symbols, edges, files, languages_covered
               FROM build_history
              WHERE generation_id = ?1",
            params![gen_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("build_history row must exist");

    let sql_symbols: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_nodes WHERE generation_id = ?1",
            params![gen_id],
            |row| row.get(0),
        )
        .unwrap();
    let sql_edges: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM edge_facts
              WHERE valid_from <= ?1 AND (valid_to IS NULL OR valid_to > ?1)",
            params![gen_id],
            |row| row.get(0),
        )
        .unwrap();
    let sql_files: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_files WHERE generation_id = ?1",
            params![gen_id],
            |row| row.get(0),
        )
        .unwrap();
    let sql_langs: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT language) FROM generation_files WHERE generation_id = ?1",
            params![gen_id],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(h_symbols, sql_symbols, "gen {gen_id}: symbols mismatch");
    assert_eq!(h_edges, sql_edges, "gen {gen_id}: edges mismatch");
    assert_eq!(h_files, sql_files, "gen {gen_id}: files mismatch");
    assert_eq!(
        h_langs, sql_langs,
        "gen {gen_id}: languages_covered mismatch"
    );

    let (s_nodes, s_edges, s_clean): (i64, i64, i64) = conn
        .query_row(
            "SELECT node_count, edge_count, payload_encoding_clean
               FROM generation_status_summary
              WHERE generation_id = ?1",
            params![gen_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("generation_status_summary row must exist");
    let sql_unconverted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_payloads
              WHERE typeof(extraction_json) <> 'blob' OR entry_wiring_json IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(
        s_nodes, sql_symbols,
        "gen {gen_id}: summary node_count mismatch"
    );
    assert_eq!(
        s_edges, sql_edges,
        "gen {gen_id}: summary edge_count mismatch"
    );
    assert_eq!(
        s_clean,
        i64::from(sql_unconverted == 0),
        "gen {gen_id}: payload_encoding_clean mismatch"
    );
}

fn sql_unresolved_class_counts(conn: &Connection) -> BTreeMap<String, usize> {
    let mut stmt = conn
        .prepare(
            "SELECT c.text, COUNT(*)
               FROM unresolved_rows u
               JOIN unresolved_texts c ON c.id = u.classification_id
              WHERE u.valid_to IS NULL
              GROUP BY c.text",
        )
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next().unwrap() {
        let label: String = row.get(0).unwrap();
        let count: i64 = row.get(1).unwrap();
        out.insert(label, usize::try_from(count).unwrap());
    }
    out
}

#[test]
fn latest_unresolved_class_counts_queries_ledger_rows_without_symbol_texts_scan() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 50);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 48);

    let dir = TempDir::new("eqp");
    let db = dir.path().join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let extractions = multi_language_extractions();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    let gen1 = store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();

    let conn = Connection::open(&db).unwrap();
    let plan_sql = format!(
        "EXPLAIN QUERY PLAN {}",
        Store::LATEST_UNRESOLVED_CLASS_COUNTS_SQL
    );
    let plan: Vec<String> = conn
        .prepare(&plan_sql)
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();

    assert!(
        plan.iter().any(|line| line.contains("ledger_rows")),
        "expected query plan to scan ledger_rows directly, got: {plan:?}"
    );
    assert!(
        !plan.iter().any(|line| {
            line.contains("symbol_texts")
                || line.contains("LEFT-JOIN")
                || line.contains("CORRELATED SCALAR SUBQUERY")
        }),
        "query plan must not join or scan symbol_texts via unresolved_rows view, got: {plan:?}"
    );

    let actual = store.latest_unresolved_class_counts().unwrap();
    let expected = sql_unresolved_class_counts(&conn);
    assert!(
        !actual.is_empty(),
        "fixture must produce at least one unresolved classification"
    );
    assert_eq!(actual, expected);
    assert_history_and_summary_parity(&conn, gen1);
}

#[test]
fn build_history_and_status_summary_parity_across_cold_staged_incremental_and_legacy() {
    let dir = TempDir::new("parity");
    let db = dir.path().join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    // 1. Cold build via staged payloads + streamed unresolved ledger.
    let extractions = multi_language_extractions();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let sink_dir = dir.path().join("stage2");
    fs::create_dir_all(&sink_dir).unwrap();
    let sidecar_writer = Stage2SidecarWriter::new(&sink_dir, false).unwrap();
    let mut chunk_sink = InterningResolutionChunkSink::with_sidecar(sidecar_writer);
    let summary = resolver
        .resolve_all_streaming_with_limits_reusing(
            &extractions,
            ResolutionLimits::default(),
            &BTreeMap::new(),
            2,
            &mut chunk_sink,
        )
        .unwrap();
    let (interner, pool, raw_edges, sidecar_writer) = chunk_sink.into_parts_with_sidecar();
    let (unresolved_sidecar, _) = sidecar_writer.finish().unwrap();
    let unresolved_sidecar = Arc::new(unresolved_sidecar);
    let streamed_res = InternedResolutionResult::finalize_from_streamed(
        summary,
        interner,
        pool,
        raw_edges,
        Vec::new(),
    );
    let analysis = analyze_with_packages_streaming(
        &extractions,
        &streamed_res,
        unresolved_sidecar.analysis_summary(),
        None,
        DiscoveryCoverage::default(),
        None,
        None,
    );

    let stage_dir = dir.path().join("stage1");
    fs::create_dir_all(&stage_dir).unwrap();
    let mut staging_db = PayloadStagingDb::create_in_dir(&stage_dir).unwrap();
    staging_db
        .append_batch(PreparedStagedBatch::prepare(0, &extractions).unwrap())
        .unwrap();

    let (gen1, _breakdown) = store
        .save_generation_staged_with_policy(
            &extractions,
            &streamed_res,
            &analysis,
            GenerationWriteOpts::default(),
            GenerationSidecars {
                streamed_unresolved: Some(unresolved_sidecar),
                ..Default::default()
            },
            "deadbeef",
            None,
            None,
            &staging_db,
        )
        .unwrap();

    let conn = Connection::open(&db).unwrap();
    assert_history_and_summary_parity(&conn, gen1);
    assert_eq!(
        store.latest_unresolved_class_counts().unwrap(),
        sql_unresolved_class_counts(&conn)
    );

    // 2. Full rewrite on existing store (prev_gen.is_some() && full_rewrite).
    let mut full_extractions = extractions.clone();
    full_extractions[2] = extract_file(
        "web/app.ts",
        "export function boot(items: number[]) {\n  items.pushed(1);\n  return brandNewMissingTs(items);\n}\n",
    );
    let mut resolver2 = Resolver::new();
    resolver2.index_extractions(&full_extractions);
    let res2 = resolver2.resolve_all(&full_extractions).unwrap();
    let analysis2 = analyze(&full_extractions, &res2);
    let gen2 = store
        .save_generation_with_opts(
            &full_extractions,
            &res2,
            &analysis2,
            GenerationWriteOpts::default(),
        )
        .unwrap();
    assert_history_and_summary_parity(&conn, gen2);
    assert_eq!(
        store.latest_unresolved_class_counts().unwrap(),
        sql_unresolved_class_counts(&conn)
    );

    // 3. Incremental build (prev_gen.is_some() && !full_rewrite): edit one file, carry the rest.
    let edited_ts = extract_file(
        "web/app.ts",
        "export function boot(items: number[]) {\n  return anotherIncrementalMissing();\n}\nexport function extra() { return 42; }\n",
    );
    let mut merged = full_extractions.clone();
    merged[2] = edited_ts.clone();
    let mut resolver3 = Resolver::new();
    resolver3.index_extractions(&merged);
    let res3 = resolver3.resolve_all(&merged).unwrap();
    let analysis3 = analyze(&merged, &res3);
    let arch3 = derive_generation_architecture(gen2 + 1, &merged, &res3, &analysis3);
    let gen3 = store
        .save_generation_with_opts(
            &[edited_ts],
            &res3,
            &analysis3,
            GenerationWriteOpts {
                affected_paths: vec!["web/app.ts".to_string()],
                architecture: Some(arch3),
                ..Default::default()
            },
        )
        .unwrap();
    assert_history_and_summary_parity(&conn, gen3);
    assert_eq!(
        store.latest_unresolved_class_counts().unwrap(),
        sql_unresolved_class_counts(&conn)
    );

    // 4. Legacy unconverted payload fallback: simulate a legacy store whose
    // previous generation had payload_encoding_clean == 0 and a text payload.
    conn.execute(
        "UPDATE file_payloads SET entry_wiring_json = NULL WHERE payload_id = (SELECT MIN(payload_id) FROM file_payloads)",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE generation_status_summary SET payload_encoding_clean = 0 WHERE generation_id = ?1",
        params![gen3],
    )
    .unwrap();
    let gen4 = store
        .save_generation_with_opts(&merged, &res3, &analysis3, GenerationWriteOpts::default())
        .unwrap();
    assert_history_and_summary_parity(&conn, gen4);
    let clean4: i64 = conn
        .query_row(
            "SELECT payload_encoding_clean FROM generation_status_summary WHERE generation_id = ?1",
            params![gen4],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        clean4, 0,
        "legacy unconverted payload must still be detected when prev_gen was not clean"
    );
}
