//! Comprehensive parity and regression tests for cold `persist:write`
//! optimizations:
//! 1. In-memory `path_ids` lookup inside `intern_ledger_texts` (0 SQL queries).
//! 2. Deferred `edge_facts` secondary index creation on empty table (and never
//!    dropped on incremental updates).
//! 3. Zero SQLite re-reads of `file_payloads`/`payload_nodes` during summary,
//!    attribution, and god-node computation when `StagedSummaryMetadata` is
//!    supplied (or collected inline during `write_staged_payloads_tx`).
//! 4. Fast `architecture_totals_with_context_view` in `build_history` matching
//!    full `analyze_architecture_with_context_view`.
//! 5. Single-pass `streamed_unresolved` consumption fusing
//!    `ScopedAttributionStreamBuilder` and `GenerationSummarySnapshotBuilder`
//!    into the ledger insert pass.
//! 6. Reused in-memory `symbol_texts` map when writing `god_node_reports`.
//! 7. Zero-copy wire-compatible `WireEdgeSlice` serialization in
//!    `persist_delta_state_in_tx` producing byte-for-byte identical
//!    `delta_file_state.edges_blob` and clean incremental delta reload.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::{analyze, analyze_with_packages_streaming, DiscoveryCoverage};
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::interned::{InternedResolutionResult, InterningResolutionChunkSink};
use devmap_resolve::resolver::SeamIndexState;
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::payload_stage::{PayloadStagingDb, PreparedStagedBatch};
use devmap_store::reuse_cache::Stage2SidecarWriter;
use devmap_store::{
    derive_generation_architecture, encode_resolver_snapshot_zst, encode_seam_state_zst,
    serialize_delta_limits_json, serialize_delta_usage_json, DeltaGenerationPersist,
    GenerationSidecars, GenerationWriteOpts, StagedSummaryMetadata, Store, CURRENT_SCHEMA_VERSION,
    MIN_READER_SCHEMA_VERSION,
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
            "devmap-cold-opt-parity-{label}-{}-{stamp}-{seq}",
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

/// Multi-language corpus exercising:
/// - cross-subsystem cycles (`api/handler.py` <-> `core/engine.py`)
/// - high-degree hub symbol (`hub_dispatch`) so `god_node_reports` is populated
/// - multiple unresolved classes (missing functions, builtins, external-like calls)
fn rich_corpus_extractions() -> Vec<Extraction> {
    vec![
        extract_file(
            "core/engine.py",
            "\
from api.handler import handle_event

def hub_dispatch(x):
    a = worker_one(x)
    b = worker_two(a)
    c = worker_three(b)
    d = worker_four(c)
    e = worker_five(d)
    f = handle_event(e)
    return f + missing_core_fn(x)

def worker_one(v):
    return v + 1

def worker_two(v):
    return v + 2

def worker_three(v):
    return v + 3

def worker_four(v):
    return v + 4

def worker_five(v):
    return v + 5
",
        ),
        extract_file(
            "api/handler.py",
            "\
from core.engine import hub_dispatch, worker_one, worker_two, worker_three

def handle_event(x):
    return hub_dispatch(x) + unknown_api_helper(x)

def route_a(x):
    return hub_dispatch(x) + worker_one(x)

def route_b(x):
    return hub_dispatch(x) + worker_two(x)

def route_c(x):
    return hub_dispatch(x) + worker_three(x)

def route_d(x):
    return hub_dispatch(x) + len([x])
",
        ),
        extract_file(
            "web/app.ts",
            "\
export function boot(items: number[]) {
  items.push(1);
  return missingTsHelper(items) + renderView(items);
}

export function renderView(items: number[]) {
  return items.length + missingUiWidget(items);
}
",
        ),
        extract_file(
            "svc/math.rs",
            "\
pub fn add(a: i32, b: i32) -> i32 { a + b }
pub fn mul(a: i32, b: i32) -> i32 { a * b }
pub fn run() -> i32 { add(1, 2) + mul(3, 4) + unknown_rs_fn() }
",
        ),
    ]
}

fn edge_fact_index_names(conn: &Connection) -> BTreeSet<String> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master
              WHERE type = 'index'
                AND tbl_name = 'edge_facts'
                AND sql IS NOT NULL",
        )
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<BTreeSet<_>, _>>()
        .unwrap()
}

fn query_symbols(
    conn: &Connection,
    gen_id: u32,
) -> Vec<(String, String, String, String, i64, i64)> {
    let mut stmt = conn
        .prepare(
            "SELECT p.path, gn.name, gn.qualified_name, gn.kind, gn.span_start, gn.span_end
               FROM generation_nodes gn
               JOIN paths p ON p.id = gn.file_id
              WHERE gn.generation_id = ?1
              ORDER BY p.path, gn.qualified_name, gn.kind, gn.span_start, gn.span_end",
        )
        .unwrap();
    stmt.query_map(params![gen_id], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
        ))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn query_edges(
    conn: &Connection,
    gen_id: u32,
) -> Vec<(String, String, String, String, String, i64)> {
    let mut stmt = conn
        .prepare(
            "SELECT sp.path, tp.path, ss.text, ts.text, ef.edge_kind, CAST(ROUND(ef.confidence * 1000.0) AS INTEGER)
               FROM edge_facts ef
               JOIN paths sp ON sp.id = ef.source_file_id
               JOIN paths tp ON tp.id = ef.target_file_id
               JOIN symbol_texts ss ON ss.id = ef.source_id
               JOIN symbol_texts ts ON ts.id = ef.target_id
              WHERE ef.valid_from <= ?1 AND (ef.valid_to IS NULL OR ef.valid_to > ?1)
              ORDER BY sp.path, tp.path, ss.text, ts.text, ef.edge_kind, ef.confidence",
        )
        .unwrap();
    stmt.query_map(params![gen_id], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
        ))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn query_unresolved(
    conn: &Connection,
    gen_id: u32,
) -> Vec<(String, String, String, String, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT p.path, u.source_symbol, u.callee_name, cl.text, rs.text
               FROM unresolved_rows u
               JOIN paths p ON p.id = u.source_file_id
               JOIN unresolved_texts cl ON cl.id = u.classification_id
               JOIN unresolved_texts rs ON rs.id = u.reason_id
              WHERE u.valid_from <= ?1 AND (u.valid_to IS NULL OR u.valid_to > ?1)
              ORDER BY p.path, u.source_symbol, u.callee_name, cl.text, rs.text",
        )
        .unwrap();
    stmt.query_map(params![gen_id], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        ))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn query_scoped_attribution(
    conn: &Connection,
    gen_id: u32,
) -> Vec<(String, String, String, String, i64)> {
    let mut stmt = conn
        .prepare(
            "SELECT scope_kind, scope_id, callee_name, sites_json, overflow_count
               FROM generation_scoped_attribution_buckets
              WHERE generation_id = ?1
              ORDER BY scope_kind, scope_id, callee_name",
        )
        .unwrap();
    stmt.query_map(params![gen_id], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        ))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn query_build_history(conn: &Connection, gen_id: u32) -> (i64, i64, i64, i64, i64, i64, i64, i64) {
    conn.query_row(
        "SELECT symbols, edges, files, languages_covered,
                subsystem_cycles, boundary_violations, cross_subsystem_edges,
                parse_failed
           FROM build_history
          WHERE generation_id = ?1",
        params![gen_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        },
    )
    .unwrap()
}

type GodNodeRow = (i64, String, String, i64, i64, i64, Option<i64>, Option<i64>);

fn query_god_nodes(conn: &Connection, gen_id: u32) -> Vec<GodNodeRow> {
    let mut stmt = conn
        .prepare(
            "SELECT g.ordinal, p.path, st.text, g.degree, g.fan_in, g.fan_out, g.body_nodes, g.byte_span
               FROM god_node_lists l
               JOIN god_node_reports g ON g.list_id = l.list_id
               JOIN paths p ON p.id = g.file_id
               JOIN symbol_texts st ON st.id = g.symbol_id
              WHERE l.generation_id = ?1
              ORDER BY g.ordinal",
        )
        .unwrap();
    stmt.query_map(params![gen_id], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
            row.get(7)?,
        ))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn query_import_cycles(conn: &Connection, gen_id: u32) -> Vec<(i64, i64, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT ordinal, length, nodes_json
               FROM generation_import_cycles
              WHERE generation_id = ?1
              ORDER BY ordinal",
        )
        .unwrap();
    stmt.query_map(params![gen_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn query_file_coupling(conn: &Connection, gen_id: u32) -> Vec<(String, i64, i64)> {
    let mut stmt = conn
        .prepare(
            "SELECT path, fan_in, call_fan_in
               FROM generation_file_coupling
              WHERE generation_id = ?1
              ORDER BY path",
        )
        .unwrap();
    stmt.query_map(params![gen_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn query_delta_edge_blobs(conn: &Connection) -> BTreeMap<String, Vec<u8>> {
    let mut stmt = conn
        .prepare(
            "SELECT p.path, d.edges_blob
               FROM delta_file_state d
               JOIN paths p ON p.id = d.file_id
              ORDER BY p.path",
        )
        .unwrap();
    stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })
    .unwrap()
    .collect::<Result<BTreeMap<_, _>, _>>()
    .unwrap()
}

#[test]
fn cold_persist_optimizations_match_baseline_across_all_query_surfaces_and_preserve_incremental_safety(
) {
    assert_eq!(CURRENT_SCHEMA_VERSION, 49);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 48);

    let dir = TempDir::new("full");
    let baseline_db = dir.path().join("baseline.sqlite");
    let optimized_db = dir.path().join("optimized.sqlite");

    let extractions = rich_corpus_extractions();
    let limits = ResolutionLimits::default();

    // --- 1. Baseline unstaged, non-streamed write ---
    let mut base_resolver = Resolver::new();
    base_resolver.index_extractions(&extractions);
    let base_res = base_resolver.resolve_all(&extractions).unwrap();
    let base_analysis = analyze(&extractions, &base_res);
    let base_arch = derive_generation_architecture(1, &extractions, &base_res, &base_analysis);
    let base_snapshot_blob = encode_resolver_snapshot_zst(&base_resolver).unwrap();
    let base_seam_blob =
        encode_seam_state_zst(&SeamIndexState::from_extractions(&extractions)).unwrap();
    let deps_all: BTreeMap<String, Vec<u64>> = extractions
        .iter()
        .map(|e| (e.file_path.clone(), vec![101]))
        .collect();

    let base_store = Store::open(&baseline_db).unwrap();
    let base_gen = base_store
        .save_generation_with_opts(
            &extractions,
            &base_res,
            &base_analysis,
            GenerationWriteOpts {
                architecture: Some(base_arch.clone()),
                delta_state: Some(DeltaGenerationPersist {
                    resolver_snapshot_blob: Some(base_snapshot_blob.clone()),
                    resolver_patch: None,
                    seam_state_blob: base_seam_blob.clone(),
                    limits_json: serialize_delta_limits_json(&limits).unwrap(),
                    usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                    affected_file_deps: deps_all.clone(),
                    full_replace_file_state: true,
                }),
                ..Default::default()
            },
        )
        .unwrap();

    // --- 2. Optimized cold staged + streamed unresolved + StagedSummaryMetadata + empty extractions ---
    let mut opt_resolver = Resolver::new();
    opt_resolver.index_extractions(&extractions);
    let sink_dir = dir.path().join("stage2");
    fs::create_dir_all(&sink_dir).unwrap();
    let sidecar_writer = Stage2SidecarWriter::new(&sink_dir, false).unwrap();
    let mut chunk_sink = InterningResolutionChunkSink::with_sidecar(sidecar_writer);
    let summary = opt_resolver
        .resolve_all_streaming_with_limits_reusing(
            &extractions,
            limits,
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
    let opt_analysis = analyze_with_packages_streaming(
        &extractions,
        &streamed_res,
        unresolved_sidecar.analysis_summary(),
        None,
        DiscoveryCoverage::default(),
        None,
        None,
    );
    let staged_summary = StagedSummaryMetadata::from_extractions(&extractions);

    let stage_dir = dir.path().join("stage1");
    fs::create_dir_all(&stage_dir).unwrap();
    let mut staging_db = PayloadStagingDb::create_in_dir(&stage_dir).unwrap();
    staging_db
        .append_batch(PreparedStagedBatch::prepare(0, &extractions).unwrap())
        .unwrap();

    let opt_store = Store::open(&optimized_db).unwrap();
    let (opt_gen, _breakdown) = opt_store
        .save_generation_staged_with_policy(
            &[],
            &streamed_res,
            &opt_analysis,
            GenerationWriteOpts {
                architecture: Some(base_arch),
                staged_summary: Some(staged_summary),
                delta_state: Some(DeltaGenerationPersist {
                    resolver_snapshot_blob: Some(base_snapshot_blob),
                    resolver_patch: None,
                    seam_state_blob: base_seam_blob,
                    limits_json: serialize_delta_limits_json(&limits).unwrap(),
                    usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                    affected_file_deps: deps_all,
                    full_replace_file_state: true,
                }),
                ..Default::default()
            },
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

    // --- 3. Verify all 7 optimization invariants on cold persist ---
    let cold_stats = opt_store
        .last_persist_stats()
        .expect("cold persist stats must be recorded");
    assert!(
        cold_stats.edge_indexes_deferred,
        "cold write into empty edge_facts must defer secondary index build"
    );
    assert_eq!(
        cold_stats.ledger_path_sql_queries, 0,
        "intern_ledger_texts must perform 0 SELECT id FROM paths queries on cold write"
    );
    assert_eq!(
        cold_stats.summary_payload_rereads, 0,
        "staged cold write with StagedSummaryMetadata must perform 0 SQLite payload re-reads"
    );
    assert_eq!(
        cold_stats.streamed_unresolved_passes, 1,
        "streamed_unresolved must be decompressed in a single fused pass"
    );
    assert!(
        cold_stats.fast_arch_history_totals,
        "build_history must use fast architecture_totals_with_context_view"
    );
    assert!(
        cold_stats.zero_copy_delta_edges,
        "delta_file_state persistence must use zero-copy WireEdgeSlice serialization"
    );

    let base_conn = Connection::open(&baseline_db).unwrap();
    let opt_conn = Connection::open(&optimized_db).unwrap();

    // All 7 edge_facts secondary indexes must be present after rebuild.
    let base_indexes = edge_fact_index_names(&base_conn);
    let opt_indexes = edge_fact_index_names(&opt_conn);
    assert_eq!(
        opt_indexes.len(),
        7,
        "expected 7 edge_facts secondary indexes, got: {opt_indexes:?}"
    );
    assert_eq!(
        opt_indexes, base_indexes,
        "rebuilt edge_facts indexes must match schema baseline"
    );

    // --- 4. Verify 100% parity across every read query surface ---
    assert_eq!(
        query_symbols(&opt_conn, opt_gen),
        query_symbols(&base_conn, base_gen),
        "generation_nodes mismatch"
    );
    assert_eq!(
        query_edges(&opt_conn, opt_gen),
        query_edges(&base_conn, base_gen),
        "edge_facts mismatch"
    );
    assert_eq!(
        query_unresolved(&opt_conn, opt_gen),
        query_unresolved(&base_conn, base_gen),
        "unresolved_rows mismatch"
    );
    assert_eq!(
        opt_store.latest_unresolved_class_counts().unwrap(),
        base_store.latest_unresolved_class_counts().unwrap(),
        "latest_unresolved_class_counts mismatch"
    );
    assert_eq!(
        query_scoped_attribution(&opt_conn, opt_gen),
        query_scoped_attribution(&base_conn, base_gen),
        "scoped_attribution_buckets mismatch"
    );
    assert_eq!(
        opt_store.generation_summary_snapshot(opt_gen).unwrap(),
        base_store.generation_summary_snapshot(base_gen).unwrap(),
        "generation_summary_snapshot mismatch"
    );
    assert_eq!(
        query_build_history(&opt_conn, opt_gen),
        query_build_history(&base_conn, base_gen),
        "build_history (including architecture totals) mismatch"
    );
    let base_god_nodes = query_god_nodes(&base_conn, base_gen);
    let opt_god_nodes = query_god_nodes(&opt_conn, opt_gen);
    assert_eq!(opt_god_nodes, base_god_nodes, "god_node_reports mismatch");
    if !opt_god_nodes.is_empty() {
        assert!(
            cold_stats.reused_symbol_texts_for_god_nodes,
            "god_node_reports must reuse in-memory symbol_texts map"
        );
    }
    assert_eq!(
        query_import_cycles(&opt_conn, opt_gen),
        query_import_cycles(&base_conn, base_gen),
        "generation_import_cycles mismatch"
    );
    assert_eq!(
        query_file_coupling(&opt_conn, opt_gen),
        query_file_coupling(&base_conn, base_gen),
        "generation_file_coupling mismatch"
    );

    // Byte-for-byte parity of delta_file_state.edges_blob + clean reload.
    let base_blobs = query_delta_edge_blobs(&base_conn);
    let opt_blobs = query_delta_edge_blobs(&opt_conn);
    assert!(!opt_blobs.is_empty(), "delta_file_state must be populated");
    assert_eq!(
        opt_blobs, base_blobs,
        "delta_file_state.edges_blob must be byte-for-byte identical between owned and WireEdgeSlice"
    );
    let (reloaded_opt, _) = opt_store.load_delta_resolution_edges().unwrap();
    let (reloaded_base, _) = base_store.load_delta_resolution_edges().unwrap();
    assert_eq!(
        reloaded_opt.edges.len(),
        reloaded_base.edges.len(),
        "reloaded delta edges count mismatch"
    );

    // --- 5. Incremental build safety: never drop edge_facts indexes ---
    let edited_ts = extract_file(
        "web/app.ts",
        "export function boot(items: number[]) {\n  return incrementalMissingCall(items);\n}\n",
    );
    let mut merged = extractions.clone();
    merged[2] = edited_ts.clone();
    let mut inc_resolver = Resolver::new();
    inc_resolver.index_extractions(&merged);
    let inc_res = inc_resolver.resolve_all(&merged).unwrap();
    let inc_analysis = analyze(&merged, &inc_res);
    let inc_arch = derive_generation_architecture(opt_gen + 1, &merged, &inc_res, &inc_analysis);
    let _inc_gen = opt_store
        .save_generation_with_opts(
            &[edited_ts],
            &inc_res,
            &inc_analysis,
            GenerationWriteOpts {
                affected_paths: vec!["web/app.ts".to_string()],
                architecture: Some(inc_arch),
                ..Default::default()
            },
        )
        .unwrap();

    let inc_stats = opt_store
        .last_persist_stats()
        .expect("incremental persist stats must be recorded");
    assert!(
        !inc_stats.edge_indexes_deferred,
        "incremental update must NEVER drop edge_facts secondary indexes"
    );
    assert_eq!(
        edge_fact_index_names(&opt_conn),
        base_indexes,
        "all 7 edge_facts secondary indexes must remain intact after incremental update"
    );
}
