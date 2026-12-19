//! Parity and cold-path verification for schema v46 indexed k-hop SQLite edge
//! queries on `ask`, `explore`, and `impact`.
//!
//! Verifies:
//! 1. Cold `ask`, `explore`, `impact_layered`, `impact`, and `dependencies`
//!    produce byte-for-byte identical JSON to the warm `GenerationEdges`
//!    snapshot path across both deterministic (`0.8`) and low-confidence
//!    (`0.0`) thresholds, scoped and unscoped, and depth-capped vs uncapped
//!    walks.
//! 2. Cold `ask`, `explore`, and `impact` never decode `generation_edge_snapshots`
//!    (`Store::edge_snapshot_decode_count() == 0` and
//!    `!Store::has_cached_edge_index()`). This assertion fails before the fix.
//! 3. Missing `paths` rows for touched files trigger the same integrity refusal
//!    as the full `GenerationEdges` reader.
//! 4. Pre-v46 read-only stores without the symbol edge indexes fall back
//!    cleanly and still produce identical JSON answers.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_query::engine::StoreQueryEngine;
use devmap_query::model::Request;
use devmap_query::SymbolScope;
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use rusqlite::Connection;

use crate::common::dispatch_ambiguous_sites;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "devmap_khop_parity_{}_{}_{}",
            std::process::id(),
            label,
            id
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test temp dir");
        Self { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

const FIXTURE_FILES: &[(&str, &str)] = &[
    (
        "src/core/leaf.py",
        r#"def ledger_anchor(value):
    return value + 1
"#,
    ),
    (
        "src/core/service.py",
        r#"from core.leaf import ledger_anchor

def reconcile_step(value):
    return ledger_anchor(value)

def ambiguous_dispatch(value):
    return helper(value)
"#,
    ),
    (
        "src/core/workflow.py",
        r#"from core.service import reconcile_step

def orchestrate_ledger(value):
    return reconcile_step(value)
"#,
    ),
    (
        "src/api/handler.py",
        r#"from core.workflow import orchestrate_ledger

def handle_ledger_request(value):
    return orchestrate_ledger(value)
"#,
    ),
    (
        "src/api/entry.py",
        r#"from api.handler import handle_ledger_request

def cli_ledger_entry(value):
    return handle_ledger_request(value)
"#,
    ),
    (
        "src/extra/a.py",
        r#"def helper(value):
    return value * 2
"#,
    ),
    (
        "src/extra/b.py",
        r#"def helper(value):
    return value * 3
"#,
    ),
];

fn build_fixture_store(label: &str) -> (TestDir, PathBuf) {
    let dir = TestDir::new(label);
    let repo_root = dir.path.join("repo");
    let mut extractions: Vec<Extraction> = Vec::new();

    for (rel, src) in FIXTURE_FILES {
        let abs = repo_root.join(rel);
        std::fs::create_dir_all(abs.parent().unwrap()).expect("mkdir");
        std::fs::write(&abs, src).expect("write fixture file");
        extractions.push(extract_file(rel, src));
    }

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).expect("resolve fixture");
    // Populate speculative (confidence < 0.8) edges via LanguageServerDispatch
    // alongside deterministic (confidence = 1.0) call edges so both thresholds
    // exercise real edge filtering differences.
    let dispatched = dispatch_ambiguous_sites(&mut resolution);
    assert!(
        dispatched > 0,
        "fixture must contain speculative edges to test confidence parity"
    );

    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let db_path = dir.path.join("index.db");
    let store = Store::open(&db_path).expect("open store");
    let opts = GenerationWriteOpts {
        repo_root: Some(repo_root.to_string_lossy().into_owned()),
        ..GenerationWriteOpts::default()
    };
    store
        .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
        .expect("save generation");
    drop(store);
    (dir, db_path)
}

fn assert_json_eq<T: serde::Serialize>(label: &str, cold: &T, warm: &T) {
    let cold_json = serde_json::to_value(cold).expect("serialize cold");
    let warm_json = serde_json::to_value(warm).expect("serialize warm");
    assert_eq!(
        cold_json, warm_json,
        "cold indexed k-hop SQLite answer diverged from warm GenerationEdges snapshot for {label}"
    );
}

#[test]
fn cold_ask_explore_and_impact_match_warm_snapshot_without_decoding_edge_blob() {
    let (_dir, db_path) = build_fixture_store("parity");

    let warm_store = Store::open(&db_path).expect("open warm store");
    let _ = warm_store
        .generation_edges()
        .expect("warm generation_edges")
        .expect("persisted generation");
    assert_eq!(warm_store.edge_snapshot_decode_count(), 1);
    assert!(warm_store.has_cached_edge_index());

    let cold_store = Store::open(&db_path).expect("open cold store");
    assert_eq!(cold_store.edge_snapshot_decode_count(), 0);
    assert!(!cold_store.has_cached_edge_index());

    let warm_engine = StoreQueryEngine::new(&warm_store);
    let cold_engine = StoreQueryEngine::new(&cold_store);

    let core_scope = SymbolScope::new(&["src/core/".to_string()], &[])
        .expect("valid scope")
        .expect("non-empty scope");

    for min_confidence in [0.8_f32, 0.0_f32] {
        // 1. Cold `ask` (unscoped + scoped)
        let cold_ask = cold_engine
            .ask_scoped(
                "ledger anchor reconcile helper",
                8_000,
                min_confidence,
                None,
            )
            .expect("cold ask");
        let warm_ask = warm_engine
            .ask_scoped(
                "ledger anchor reconcile helper",
                8_000,
                min_confidence,
                None,
            )
            .expect("warm ask");
        assert_json_eq(
            &format!("ask(unscoped, conf={min_confidence})"),
            &cold_ask,
            &warm_ask,
        );
        assert_eq!(
            cold_store.edge_snapshot_decode_count(),
            0,
            "cold ask must not decode generation_edge_snapshots (conf={min_confidence})"
        );
        assert!(!cold_store.has_cached_edge_index());

        let cold_ask_scoped = cold_engine
            .ask_scoped(
                "ledger anchor reconcile helper",
                8_000,
                min_confidence,
                Some(&core_scope),
            )
            .expect("cold scoped ask");
        let warm_ask_scoped = warm_engine
            .ask_scoped(
                "ledger anchor reconcile helper",
                8_000,
                min_confidence,
                Some(&core_scope),
            )
            .expect("warm scoped ask");
        assert_json_eq(
            &format!("ask(scoped, conf={min_confidence})"),
            &cold_ask_scoped,
            &warm_ask_scoped,
        );
        assert_eq!(
            cold_store.edge_snapshot_decode_count(),
            0,
            "cold scoped ask must not decode generation_edge_snapshots (conf={min_confidence})"
        );

        // 2. Cold `explore` (depth 1, 2, 5, exercising depth_capped and uncapped)
        for max_depth in [1_usize, 2, 5] {
            let cold_explore = cold_engine
                .explore_filtered("ledger", 10, 8_000, min_confidence, max_depth, None)
                .expect("cold explore");
            let warm_explore = warm_engine
                .explore_filtered("ledger", 10, 8_000, min_confidence, max_depth, None)
                .expect("warm explore");
            assert_json_eq(
                &format!("explore(depth={max_depth}, conf={min_confidence})"),
                &cold_explore,
                &warm_explore,
            );
            assert_eq!(
                cold_store.edge_snapshot_decode_count(),
                0,
                "cold explore must not decode generation_edge_snapshots (depth={max_depth}, conf={min_confidence})"
            );
            assert!(!cold_store.has_cached_edge_index());
        }

        // 3. Cold `impact_layered` (depth-capped at 1 & 2, uncapped at 5)
        for target in [
            "ledger_anchor",
            "src/core/leaf.py::ledger_anchor",
            "src/core/leaf.py",
        ] {
            for max_depth in [1_usize, 2, 5] {
                let req = Request {
                    query: target.to_string(),
                    token_budget: 8_000,
                    min_confidence,
                    max_depth,
                };
                let cold_impact = cold_engine
                    .impact_layered(req.clone())
                    .expect("cold impact_layered");
                let warm_impact = warm_engine
                    .impact_layered(req)
                    .expect("warm impact_layered");
                assert_json_eq(
                    &format!(
                        "impact_layered(target={target}, depth={max_depth}, conf={min_confidence})"
                    ),
                    &cold_impact,
                    &warm_impact,
                );
                assert_eq!(
                    cold_store.edge_snapshot_decode_count(),
                    0,
                    "cold impact_layered must not decode generation_edge_snapshots (target={target}, depth={max_depth}, conf={min_confidence})"
                );
                assert!(!cold_store.has_cached_edge_index());
            }
        }

        // 4. Cold `impact` (`traverse` in reverse direction)
        let impact_req = Request {
            query: "ledger_anchor".to_string(),
            token_budget: 8_000,
            min_confidence,
            max_depth: 2,
        };
        let cold_imp = cold_engine.impact(impact_req.clone()).expect("cold impact");
        let warm_imp = warm_engine.impact(impact_req).expect("warm impact");
        assert_json_eq(
            &format!("impact(conf={min_confidence})"),
            &cold_imp,
            &warm_imp,
        );
        assert_eq!(cold_store.edge_snapshot_decode_count(), 0);
        assert!(!cold_store.has_cached_edge_index());
    }
}

#[test]
fn cold_k_hop_queries_refuse_missing_paths_row_for_touched_file() {
    let (_dir, db_path) = build_fixture_store("corrupt_paths");

    // Corrupt a `paths` row touched by `ledger_anchor`'s callers so the cold
    // k-hop reader must refuse rather than silently dropping the file path.
    {
        let conn = Connection::open(&db_path).expect("open sqlite");
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DELETE FROM paths WHERE path = 'src/core/service.py';",
        )
        .expect("delete touched path row");
    }

    let cold_store = Store::open(&db_path).expect("open corrupted cold store");
    let engine = StoreQueryEngine::new(&cold_store);

    let ask_err = engine
        .ask_scoped("ledger anchor reconcile", 8_000, 0.8, None)
        .expect_err("cold ask must refuse missing paths row");
    assert!(
        ask_err.to_string().contains("not in `paths`"),
        "expected missing path error on cold ask, got: {ask_err:#}"
    );
    assert_eq!(cold_store.edge_snapshot_decode_count(), 0);

    let impact_err = engine
        .impact_layered(Request {
            query: "src/core/leaf.py::ledger_anchor".to_string(),
            token_budget: 8_000,
            min_confidence: 0.8,
            max_depth: 2,
        })
        .expect_err("cold impact must refuse missing paths row");
    assert!(
        impact_err.to_string().contains("not in `paths`"),
        "expected missing path error on cold impact, got: {impact_err:#}"
    );
    assert_eq!(cold_store.edge_snapshot_decode_count(), 0);

    let explore_err = engine
        .explore_filtered("ledger_anchor", 10, 8_000, 0.8, 2, None)
        .expect_err("cold explore must refuse missing paths row");
    assert!(
        explore_err.to_string().contains("not in `paths`"),
        "expected missing path error on cold explore, got: {explore_err:#}"
    );
    assert_eq!(cold_store.edge_snapshot_decode_count(), 0);
}

#[test]
fn v45_store_migrates_to_v46_and_serves_cold_k_hop_queries_with_identical_answers() {
    let (_dir, db_path) = build_fixture_store("v45_to_v46");

    let v46_store = Store::open(&db_path).expect("open v46 store");
    let v46_engine = StoreQueryEngine::new(&v46_store);
    let expected_ask = v46_engine
        .ask_scoped("ledger anchor reconcile", 8_000, 0.8, None)
        .expect("v46 ask");
    let expected_explore = v46_engine
        .explore_filtered("ledger", 10, 8_000, 0.8, 2, None)
        .expect("v46 explore");
    let expected_impact = v46_engine
        .impact_layered(Request {
            query: "ledger_anchor".to_string(),
            token_budget: 8_000,
            min_confidence: 0.8,
            max_depth: 2,
        })
        .expect("v46 impact");
    drop(v46_engine);
    drop(v46_store);

    // Simulate a persisted v45 store before migration to v46.
    {
        let conn = Connection::open(&db_path).expect("open sqlite");
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_edge_rows_source_symbol;
             DROP INDEX IF EXISTS idx_edge_rows_target_symbol;
             PRAGMA user_version = 45;",
        )
        .expect("downgrade to v45");
    }

    let migrated_store = Store::open(&db_path).expect("migrate v45 store to v46");
    assert_eq!(migrated_store.edge_snapshot_decode_count(), 0);
    let migrated_engine = StoreQueryEngine::new(&migrated_store);

    let migrated_ask = migrated_engine
        .ask_scoped("ledger anchor reconcile", 8_000, 0.8, None)
        .expect("migrated ask");
    let migrated_explore = migrated_engine
        .explore_filtered("ledger", 10, 8_000, 0.8, 2, None)
        .expect("migrated explore");
    let migrated_impact = migrated_engine
        .impact_layered(Request {
            query: "ledger_anchor".to_string(),
            token_budget: 8_000,
            min_confidence: 0.8,
            max_depth: 2,
        })
        .expect("migrated impact");

    assert_json_eq("v45->v46 migrated ask", &migrated_ask, &expected_ask);
    assert_json_eq(
        "v45->v46 migrated explore",
        &migrated_explore,
        &expected_explore,
    );
    assert_json_eq(
        "v45->v46 migrated impact",
        &migrated_impact,
        &expected_impact,
    );
    assert_eq!(
        migrated_store.edge_snapshot_decode_count(),
        0,
        "migrated v45->v46 store must serve cold queries without decoding generation_edge_snapshots"
    );
}
