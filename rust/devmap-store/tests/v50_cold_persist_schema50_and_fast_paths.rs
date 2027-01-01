//! Schema 50 (`ledger_texts` deferrable `idx_ledger_texts_key`) and cold-persist
//! fast-path parity & regression suite.
//!
//! Verifies:
//! 1. Cold staged build with `streamed_unresolved`, `streamed_delta_file_state`,
//!    `precomputed_intel`, `precomputed_arch_history`, and `staged_summaries`:
//!    - Defers and rebuilds `idx_ledger_texts_key` and `V47_EDGE_INDEXES`.
//!    - Fuses `streamed_unresolved` into a single pass (`unresolved_stream_fused`).
//!    - Performs zero fallback SQL `paths` queries in `intern_ledger_texts`.
//!    - Consumes caller-supplied `precomputed_intel` without recomputing.
//!    - Uses zero-copy `EdgeRef` delta serialization (`delta_edges_zero_copy`).
//!    - Produces byte-for-byte parity with a non-streamed baseline build.
//! 2. Schema 49 -> Schema 50 migration:
//!    - Preserves every `ledger_texts.id` (including non-contiguous IDs with gaps)
//!      and every `unresolved_texts` / `generation_unresolved` row verbatim.
//!    - Replaces `AUTOINCREMENT` + inline `UNIQUE` autoindex with
//!      `INTEGER PRIMARY KEY` + named `idx_ledger_texts_key`.
//!    - Is idempotent on reopen.
//!    - Keeps `MIN_READER_SCHEMA_VERSION == 48` and `v48_reader_requires.txt`
//!      compatibility intact.

#[path = "support/v45_shape.rs"]
mod v45_shape;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use devmap_analyze::{
    analyze, analyze_architecture_with_context_view, analyze_with_packages_streaming,
    compute_precomputed_intel_view, symbol_sizes_from_extractions, ArchContext,
    DEFAULT_SUBSYSTEM_MIN_CONFIDENCE,
};
use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, ParseOutcome};
use devmap_resolve::interned::{InternedResolutionResult, InterningResolutionChunkSink};
use devmap_resolve::model::ResolutionLimits;
use devmap_resolve::resolver::Resolver;
use devmap_store::architecture::derive_generation_architecture_view;
use devmap_store::payload_stage::{PayloadStagingDb, PreparedStagedBatch};
use devmap_store::reuse_cache::Stage2SidecarWriter;
use devmap_store::summary_snapshot::SummaryFileInput;
use devmap_store::{
    DeltaGenerationPersist, GenerationSidecars, GenerationWriteOpts, StagedBuildSummaries, Store,
    CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION, SCHEMA_READER_FLOORS,
};
use rusqlite::Connection;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "devmap-v50-fast-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_extractions() -> Vec<Extraction> {
    let sources: &[(&str, &str)] = &[
        (
            "src/core.ts",
            r#"
export function sharedHelper(x: number): number {
    return x + 1;
}
export function hub(a: number): number {
    return sharedHelper(a) + missingGlobalAlpha(a);
}
"#,
        ),
        (
            "src/app.ts",
            r#"
import { sharedHelper, hub } from "./core";
export function runApp(v: number): number {
    const x = sharedHelper(v) + hub(v);
    return x + externalMissingCall(v) + obj.missingMethod(v);
}
"#,
        ),
        (
            "src/cycle_a.py",
            r#"
import cycle_b

def a_fn():
    return cycle_b.b_fn() + unknown_py_call()
"#,
        ),
        (
            "src/cycle_b.py",
            r#"
import cycle_a

def b_fn():
    return cycle_a.a_fn()
"#,
        ),
    ];

    sources
        .iter()
        .enumerate()
        .map(|(idx, (path, src))| {
            let mut ext = extract_file(path, src);
            ext.content_hash = (idx as u64) + 1;
            ext
        })
        .collect()
}

fn build_staged_summaries(extractions: &[Extraction]) -> StagedBuildSummaries {
    let mut live_files = Vec::with_capacity(extractions.len());
    let mut live_symbol_names = BTreeSet::new();
    let mut parse_failed = 0i64;
    for ext in extractions {
        if ext.is_parse_failure() {
            parse_failed += 1;
        }
        let display_language = if ext.language == "c" {
            devmap_extract::model::code_language_of(&ext.language, &ext.engine).to_string()
        } else {
            ext.language.clone()
        };
        live_files.push(SummaryFileInput {
            path: ext.file_path.clone(),
            language: ext.language.clone(),
            display_language,
            is_clean: matches!(ext.parse_outcome, ParseOutcome::Clean),
            is_call_blind: devmap_extract::model::is_call_blind(
                &ext.language,
                &ext.engine,
                &ext.parse_outcome,
            ),
        });
        for sym in &ext.symbols {
            live_symbol_names.insert(sym.name.clone());
        }
    }
    StagedBuildSummaries {
        live_files,
        live_symbol_names,
        parse_failed,
    }
}

fn query_rows(conn: &Connection, sql: &str) -> Vec<Vec<String>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let cols = stmt.column_count();
    stmt.query_map([], |row| {
        let mut out = Vec::with_capacity(cols);
        for i in 0..cols {
            let val = row.get_ref(i)?;
            let s = match val {
                rusqlite::types::ValueRef::Null => "<NULL>".to_string(),
                rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                rusqlite::types::ValueRef::Real(v) => format!("{v:.6}"),
                rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
                rusqlite::types::ValueRef::Blob(b) => format!("blob:{}", b.len()),
            };
            out.push(s);
        }
        Ok(out)
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

#[test]
fn schema_50_defer_and_rebuild_indexes_single_pass_streaming_zero_path_sql_and_intel_handoff() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 50);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 48);
    assert!(SCHEMA_READER_FLOORS.contains(&(50, 48)));

    let dir = TempDir::new("fast-paths");
    let extractions = fixture_extractions();

    // 1. Baseline non-streamed cold build.
    let baseline_db = dir.path().join("baseline.sqlite");
    let baseline_store = Store::open(&baseline_db).unwrap();
    let mut base_resolver = Resolver::new();
    base_resolver.index_extractions(&extractions);
    let base_resolution = base_resolver.resolve_all(&extractions).unwrap();
    let base_analysis = analyze(&extractions, &base_resolution);
    let base_gen = baseline_store
        .save_generation_with_opts(
            &extractions,
            &base_resolution,
            &base_analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
    assert_eq!(base_gen, 1);

    // 2. Fast-path cold staged build with streamed unresolved, streamed delta
    //    file state, precomputed_intel, precomputed_arch_history, and staged_summaries.
    let fast_db = dir.path().join("fast.sqlite");
    let fast_store = Store::open(&fast_db).unwrap();
    let stage_dir = dir.path().join("stage");
    fs::create_dir_all(&stage_dir).unwrap();
    let mut staging_db = PayloadStagingDb::create_in_dir(&stage_dir).unwrap();
    let batch = PreparedStagedBatch::prepare(0, &extractions).unwrap();
    staging_db.append_batch(batch).unwrap();

    let mut fast_resolver = Resolver::new();
    fast_resolver.index_extractions(&extractions);
    let sidecar_writer = Stage2SidecarWriter::new(&stage_dir, true).unwrap();
    let mut chunk_sink = InterningResolutionChunkSink::with_sidecar(sidecar_writer);
    let summary = fast_resolver
        .resolve_all_streaming_with_limits_reusing(
            &extractions,
            ResolutionLimits::default(),
            &BTreeMap::new(),
            2,
            &mut chunk_sink,
        )
        .unwrap();
    let (interner, pool, raw_edges, sidecar_writer) = chunk_sink.into_parts_with_sidecar();
    let (streamed_unresolved, streamed_delta) = sidecar_writer.finish().unwrap();
    let streamed_delta = Arc::new(streamed_delta.expect("delta file state sidecar"));
    let streamed_unresolved = Arc::new(streamed_unresolved);
    let interned_res = InternedResolutionResult::finalize_from_streamed(
        summary,
        interner,
        pool,
        raw_edges,
        Vec::new(),
    );

    let fast_analysis = analyze_with_packages_streaming(
        &extractions,
        &interned_res,
        streamed_unresolved.analysis_summary(),
        None,
        devmap_analyze::DiscoveryCoverage::none(),
        None,
        None,
    );
    let arch = derive_generation_architecture_view(0, &extractions, &interned_res, &fast_analysis);
    let known_files: BTreeSet<&str> = extractions.iter().map(|e| e.file_path.as_str()).collect();
    let symbol_sizes = symbol_sizes_from_extractions(&extractions);
    let precomputed_intel =
        compute_precomputed_intel_view(&interned_res, &known_files, &symbol_sizes);
    let arch_ctx = ArchContext {
        granularity: Default::default(),
        package_roots: Vec::new(),
        subsystem_layers: arch
            .subsystems
            .iter()
            .map(|s| (s.subsystem_id.clone(), s.layer_name.clone()))
            .collect(),
        layer_ranks: arch
            .layers
            .iter()
            .map(|l| (l.layer_name.clone(), l.rank))
            .collect(),
        default_layer_checks: true,
    };
    let arch_summary = analyze_architecture_with_context_view(
        &interned_res,
        None,
        DEFAULT_SUBSYSTEM_MIN_CONFIDENCE,
        0,
        &arch_ctx,
    );
    let precomputed_arch_history = (
        arch_summary.subsystem_cycles_total as i64,
        arch_summary.boundary_violations_total as i64,
        arch_summary.cross_subsystem_edges_total as i64,
    );
    let staged_summaries = build_staged_summaries(&extractions);

    let opts = GenerationWriteOpts {
        architecture: Some(arch),
        precomputed_intel: Some(precomputed_intel),
        precomputed_arch_history: Some(precomputed_arch_history),
        staged_summaries: Some(staged_summaries),
        delta_state: Some(DeltaGenerationPersist {
            resolver_snapshot_blob: Some(Vec::new()),
            resolver_patch: None,
            seam_state_blob: Vec::new(),
            limits_json: "{}".to_string(),
            usage_json: "{}".to_string(),
            affected_file_deps: BTreeMap::new(),
            full_replace_file_state: true,
        }),
        ..Default::default()
    };
    let sidecars = GenerationSidecars {
        resolver_snapshot_file: None,
        streamed_delta_file_state: Some(streamed_delta),
        streamed_unresolved: Some(streamed_unresolved),
    };

    let (fast_gen, _spent) = fast_store
        .save_generation_staged_with_policy(
            &extractions,
            &interned_res,
            &fast_analysis,
            opts,
            sidecars,
            "deadbeef",
            None,
            None,
            &staging_db,
        )
        .unwrap();
    assert_eq!(fast_gen, 1);

    // Verify all cold-persist fast-path diagnostics fired.
    let stats = fast_store.last_persist_stats().expect("persist stats");
    assert!(
        stats.ledger_texts_key_index_deferred,
        "expected idx_ledger_texts_key to be deferred and rebuilt on empty-table cold write"
    );
    assert!(
        stats.edge_facts_indexes_deferred,
        "expected edge_facts secondary indexes to be deferred and rebuilt on empty-table cold write"
    );
    assert!(
        stats.unresolved_stream_fused,
        "expected streamed_unresolved to run in a single fused pass"
    );
    assert!(
        stats.streamed_attribution_and_summary,
        "expected streamed attribution and summary snapshot"
    );
    assert_eq!(
        stats.ledger_texts_path_sql_lookups, 0,
        "expected zero fallback SQL paths lookups during cold intern_ledger_texts"
    );
    assert!(
        stats.precomputed_intel_supplied,
        "expected caller-supplied precomputed_intel handoff"
    );
    assert!(
        stats.delta_edges_zero_copy,
        "expected zero-copy EdgeRef delta serialization"
    );

    // Verify Schema 50 DDL & indexes on disk.
    let fast_conn = Connection::open(&fast_db).unwrap();
    let ledger_texts_ddl: String = fast_conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'ledger_texts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !ledger_texts_ddl.contains("AUTOINCREMENT"),
        "Schema 50 ledger_texts must not use AUTOINCREMENT: {ledger_texts_ddl}"
    );
    assert!(
        !ledger_texts_ddl.contains("UNIQUE"),
        "Schema 50 ledger_texts must use explicit named index instead of inline UNIQUE: {ledger_texts_ddl}"
    );
    let has_named_idx: i64 = fast_conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_ledger_texts_key'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        has_named_idx, 1,
        "idx_ledger_texts_key must be recreated after cold write"
    );
    let has_edge_idx: i64 = fast_conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'edge_facts' AND name NOT LIKE 'sqlite_autoindex_%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        has_edge_idx, 7,
        "all 7 V47_EDGE_INDEXES must be recreated after cold write"
    );
    let integrity: String = fast_conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let fk_violations = query_rows(&fast_conn, "PRAGMA foreign_key_check");
    assert!(
        fk_violations.is_empty(),
        "unexpected FK violations: {fk_violations:?}"
    );

    // Verify exact parity between fast-path store and baseline store.
    let base_conn = Connection::open(&baseline_db).unwrap();
    for query in [
        "SELECT files, symbols, edges, dead_confident, dead_ambiguous, parse_failed, languages_covered, subsystem_cycles, boundary_violations, cross_subsystem_edges FROM build_history WHERE generation_id = 1",
        "SELECT sp.path, tp.path, e.source_symbol, e.target_symbol, e.edge_kind, e.confidence, e.resolution FROM generation_edges e JOIN paths sp ON sp.id = e.source_file_id JOIN paths tp ON tp.id = e.target_file_id WHERE e.generation_id = 1 ORDER BY 1, 2, 3, 4, 5",
        "SELECT source_file, source_symbol, callee_name, reason, classification, receiver FROM generation_unresolved WHERE generation_id = 1 ORDER BY 1, 2, 3, 4, 5, 6",
        "SELECT p.path, g.id, g.degree, g.fan_in, g.fan_out, g.body_nodes, g.byte_span FROM generation_god_nodes g JOIN paths p ON p.id = g.file_id WHERE g.generation_id = 1 ORDER BY g.degree DESC, g.id ASC",
        "SELECT ordinal, length, nodes_json FROM generation_import_cycles WHERE generation_id = 1 ORDER BY ordinal",
        "SELECT path, fan_in, call_fan_in, symbol_count, total_body_nodes, total_symbol_bytes FROM generation_file_coupling WHERE generation_id = 1 ORDER BY path",
    ] {
        assert_eq!(
            query_rows(&fast_conn, query),
            query_rows(&base_conn, query),
            "parity mismatch for query: {query}"
        );
    }

    // Verify generation_summary_snapshots parity.
    let fast_snap = fast_store.generation_summary_snapshot(1).unwrap().unwrap();
    let base_snap = baseline_store
        .generation_summary_snapshot(1)
        .unwrap()
        .unwrap();
    assert_eq!(
        format!("{fast_snap:?}"),
        format!("{base_snap:?}"),
        "generation_summary_snapshots must match baseline"
    );
}

#[test]
fn schema_49_to_50_upgrade_preserves_ledger_texts_ids_is_idempotent_and_keeps_v48_reader_compat() {
    let dir = TempDir::new("v49-to-v50");
    let db = dir.path().join("devmap.sqlite");
    let extractions = fixture_extractions();

    {
        let store = Store::open(&db).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = analyze(&extractions, &resolution);
        store
            .save_generation_with_opts(
                &extractions,
                &resolution,
                &analysis,
                GenerationWriteOpts::default(),
            )
            .unwrap();
    }

    // Downgrade to Schema 49 and introduce a non-contiguous ID gap in `ledger_texts`
    // to prove the migration preserves exact IDs rather than renumbering them.
    let (before_ledger_texts, before_unresolved_texts, before_gen_unresolved) = {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_V50_TO_V49).unwrap();
        // Bump one high-numbered synthetic row with a gap (id = 99999).
        conn.execute(
            "INSERT INTO ledger_text_shapes (head, mid, tail) VALUES ('synthetic gap text', '', '')",
            [],
        )
        .unwrap();
        let gap_shape: i64 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO ledger_texts (id, shape_id, symbol_id, file_id) VALUES (99999, ?1, 0, 0)",
            rusqlite::params![gap_shape],
        )
        .unwrap();
        let v: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 49);

        (
            query_rows(
                &conn,
                "SELECT id, shape_id, symbol_id, file_id FROM ledger_texts ORDER BY id",
            ),
            query_rows(&conn, "SELECT id, text FROM unresolved_texts ORDER BY id"),
            query_rows(
                &conn,
                "SELECT ordinal, source_file, source_symbol, callee_name, reason, classification, receiver FROM generation_unresolved WHERE generation_id = 1 ORDER BY ordinal",
            ),
        )
    };
    assert!(
        before_ledger_texts.iter().any(|row| row[0] == "99999"),
        "expected synthetic gap id 99999 before migration"
    );

    // Upgrade Schema 49 -> Schema 50.
    let migrated = Store::open(&db).unwrap();
    drop(migrated);

    // Reopen again to prove idempotency.
    let reopened = Store::open(&db).unwrap();
    drop(reopened);

    let conn = Connection::open(&db).unwrap();
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 50);
    let floor: i32 = conn
        .query_row(
            "SELECT min_reader_schema FROM reader_compat WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(floor, 48);

    let after_ledger_texts = query_rows(
        &conn,
        "SELECT id, shape_id, symbol_id, file_id FROM ledger_texts ORDER BY id",
    );
    let after_unresolved_texts =
        query_rows(&conn, "SELECT id, text FROM unresolved_texts ORDER BY id");
    let after_gen_unresolved = query_rows(
        &conn,
        "SELECT ordinal, source_file, source_symbol, callee_name, reason, classification, receiver FROM generation_unresolved WHERE generation_id = 1 ORDER BY ordinal",
    );

    assert_eq!(after_ledger_texts, before_ledger_texts);
    assert_eq!(after_unresolved_texts, before_unresolved_texts);
    assert_eq!(after_gen_unresolved, before_gen_unresolved);

    // Check `idx_ledger_texts_key` and foreign-key integrity.
    let idx_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_ledger_texts_key'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx_count, 1);
    let fk_violations = query_rows(&conn, "PRAGMA foreign_key_check");
    assert!(
        fk_violations.is_empty(),
        "FK violations after v49->v50: {fk_violations:?}"
    );

    // Verify v48 reader contract (`v48_reader_requires.txt`) still holds on the upgraded store.
    let v48_req = include_str!("support/v48_reader_requires.txt");
    for line in v48_req.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let first = parts.next().unwrap();
        if first == "index" {
            let idx_name = parts.next().unwrap();
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [idx_name],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "v48 reader requires index {idx_name}");
            continue;
        }
        let relation = first;
        let cols: Vec<String> = conn
            .prepare(&format!("PRAGMA table_info({relation})"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for required_col in parts {
            assert!(
                cols.iter().any(|c| c == required_col),
                "v48 reader requires {relation}.{required_col}, got columns {cols:?}"
            );
        }
    }
}
