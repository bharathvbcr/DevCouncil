//! Regression and query parity tests for retaining only the latest-generation
//! rows in `generation_edge_snapshots` and `generation_summary_snapshots`.
//!
//! Fails on unfixed code where both snapshot tables retain two full blob copies
//! under `GENERATION_RETENTION = 2`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_query::engine::StoreQueryEngine;
use devmap_query::model::Request;
use devmap_query::{cypher, Cancel};
use devmap_resolve::Resolver;
use devmap_store::{Store, GENERATION_RETENTION};
use rusqlite::Connection;

fn scratch_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-retain-latest-snapshots-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn save_corpus(store: &Store, files: &[(&str, &str)]) -> u32 {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap()
}

fn strip_volatile_fields(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Object(map) => {
            map.remove("generation_id");
            map.remove("verified_age_ms");
            for v in map.values_mut() {
                strip_volatile_fields(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_volatile_fields(v);
            }
        }
        _ => {}
    }
}

fn normalized_json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    let mut v = serde_json::to_value(value).unwrap();
    strip_volatile_fields(&mut v);
    v
}

#[test]
fn incremental_builds_retain_at_most_one_snapshot_row_and_preserve_query_parity() {
    let dir = scratch_dir("parity");
    let inc_db = dir.join("incremental.sqlite");
    let cold_db = dir.join("cold.sqlite");

    // Generation 1: initial multi-file corpus.
    let gen1_files = [
        (
            "src/core.py",
            "def leaf_helper(x):\n    return x + 1\n\ndef shared_kernel(x):\n    return leaf_helper(x) * 2\n",
        ),
        (
            "src/service.py",
            "from src.core import shared_kernel\n\ndef handle_request(req):\n    return shared_kernel(req)\n",
        ),
        (
            "src/api.py",
            "from src.service import handle_request\n\ndef api_entry(payload):\n    return handle_request(payload)\n",
        ),
    ];

    // Generation 2: edge-changing edit (adds a new caller to shared_kernel).
    let gen2_files = [
        gen1_files[0],
        gen1_files[1],
        (
            "src/api.py",
            "from src.service import handle_request\nfrom src.core import shared_kernel\n\ndef api_entry(payload):\n    return handle_request(payload) + shared_kernel(payload)\n",
        ),
    ];

    // Generation 3: comment/body-only edit that preserves edges and summary inputs
    // so the carry-forward header-patch path (`patch_snapshot_header_generation`) runs.
    let gen3_files = [
        (
            "src/core.py",
            "# carry-forward comment\ndef leaf_helper(x):\n    return x + 1\n\ndef shared_kernel(x):\n    return leaf_helper(x) * 2\n",
        ),
        gen2_files[1],
        gen2_files[2],
    ];

    let inc_store = Store::open(&inc_db).unwrap();
    let g1 = save_corpus(&inc_store, &gen1_files);
    let g2 = save_corpus(&inc_store, &gen2_files);
    let g3 = save_corpus(&inc_store, &gen3_files);
    assert!(g1 < g2 && g2 < g3);
    inc_store
        .prune_generations_except_latest(GENERATION_RETENTION)
        .unwrap();

    // Regression assertions: both snapshot tables retain at most 1 row (for the latest generation),
    // while `generations` still keeps `GENERATION_RETENTION` (2) generations.
    {
        let conn = Connection::open(&inc_db).unwrap();
        let gen_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM generations", [], |r| r.get(0))
            .unwrap();
        let edge_snap_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM generation_edge_snapshots", [], |r| {
                r.get(0)
            })
            .unwrap();
        let summary_snap_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM generation_summary_snapshots",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gen_count, GENERATION_RETENTION as i64);
        assert!(
            edge_snap_count <= 1,
            "generation_edge_snapshots must retain at most 1 row, got {edge_snap_count}"
        );
        assert!(
            summary_snap_count <= 1,
            "generation_summary_snapshots must retain at most 1 row, got {summary_snap_count}"
        );
        assert_eq!(edge_snap_count, 1);
        assert_eq!(summary_snap_count, 1);

        let edge_snap_gen: u32 = conn
            .query_row(
                "SELECT generation_id FROM generation_edge_snapshots",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let summary_snap_gen: u32 = conn
            .query_row(
                "SELECT generation_id FROM generation_summary_snapshots",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(edge_snap_gen, g3);
        assert_eq!(summary_snap_gen, g3);
    }

    // Superseded retained generation falls back cleanly to Ok(None) for summary snapshots,
    // while latest generation decodes cleanly.
    assert!(inc_store.generation_summary_snapshot(g2).unwrap().is_none());
    assert!(inc_store.generation_summary_snapshot(g3).unwrap().is_some());
    drop(inc_store);

    // Clone the incremental DB (now checkpointed after dropping the writer) and
    // drop both snapshot tables' rows to test exact byte-for-byte parity between
    // the 1-row snapshot fast path and the SQLite fallback path on the same
    // 2-retained-generation store.
    let fallback_db = dir.join("incremental_fallback.sqlite");
    fs::copy(&inc_db, &fallback_db).unwrap();
    {
        let conn = Connection::open(&fallback_db).unwrap();
        conn.execute("DELETE FROM generation_edge_snapshots", [])
            .unwrap();
        conn.execute("DELETE FROM generation_summary_snapshots", [])
            .unwrap();
    }

    // Build a fresh cold store from the exact final corpus (gen3_files) for
    // incremental-vs-cold parity.
    let cold_store = Store::open(&cold_db).unwrap();
    let _cold_g = save_corpus(&cold_store, &gen3_files);

    let inc_ro = Store::open_read_only(&inc_db).unwrap();
    // Warm both snapshots on `inc_ro` so the snapshot-backed path is exercised.
    assert!(inc_ro.generation_edges().unwrap().is_some());
    assert!(inc_ro.generation_summary_snapshot(g3).unwrap().is_some());

    let fallback_ro = Store::open_read_only(&fallback_db).unwrap();
    let cold_ro = Store::open_read_only(&cold_db).unwrap();

    let inc_engine = StoreQueryEngine::new(&inc_ro);
    let fallback_engine = StoreQueryEngine::new(&fallback_ro);
    let cold_engine = StoreQueryEngine::new(&cold_ro);

    // 1. explore
    for target in ["shared_kernel", "src/core.py::leaf_helper", "api_entry"] {
        let inc_ans = inc_engine.explore(target, 5, 4_000, 0.0, 3).unwrap();
        let fb_ans = fallback_engine.explore(target, 5, 4_000, 0.0, 3).unwrap();
        let cold_ans = cold_engine.explore(target, 5, 4_000, 0.0, 3).unwrap();
        assert_eq!(
            serde_json::to_string(&inc_ans).unwrap(),
            serde_json::to_string(&fb_ans).unwrap(),
            "explore snapshot-vs-fallback mismatch for {target}"
        );
        assert_eq!(
            serde_json::to_string(&inc_ans).unwrap(),
            serde_json::to_string(&cold_ans).unwrap(),
            "explore inc-vs-cold parity mismatch for {target}"
        );
    }

    // 2. neighbors
    for target in [
        "src/core.py::shared_kernel",
        "src/service.py::handle_request",
    ] {
        let inc_ans = inc_engine
            .neighbors(&[target.to_string()], 4_000, 0.0, 2)
            .unwrap();
        let fb_ans = fallback_engine
            .neighbors(&[target.to_string()], 4_000, 0.0, 2)
            .unwrap();
        let cold_ans = cold_engine
            .neighbors(&[target.to_string()], 4_000, 0.0, 2)
            .unwrap();
        assert_eq!(
            serde_json::to_string(&inc_ans).unwrap(),
            serde_json::to_string(&fb_ans).unwrap(),
            "neighbors snapshot-vs-fallback mismatch for {target}"
        );
        assert_eq!(
            serde_json::to_string(&inc_ans).unwrap(),
            serde_json::to_string(&cold_ans).unwrap(),
            "neighbors inc-vs-cold parity mismatch for {target}"
        );
    }

    // 3. impact (plain + layered)
    for target in ["src/core.py::leaf_helper", "src/core.py::shared_kernel"] {
        let req = Request {
            query: target.to_string(),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 3,
        };
        let inc_plain = inc_engine.impact(req.clone()).unwrap();
        let fb_plain = fallback_engine.impact(req.clone()).unwrap();
        let cold_plain = cold_engine.impact(req.clone()).unwrap();
        assert_eq!(
            serde_json::to_string(&inc_plain).unwrap(),
            serde_json::to_string(&fb_plain).unwrap(),
            "impact snapshot-vs-fallback mismatch for {target}"
        );
        assert_eq!(
            normalized_json(&inc_plain),
            normalized_json(&cold_plain),
            "impact inc-vs-cold parity mismatch for {target}"
        );

        let inc_layered = inc_engine
            .impact_layered_with_cursor(req.clone(), None)
            .unwrap();
        let fb_layered = fallback_engine
            .impact_layered_with_cursor(req.clone(), None)
            .unwrap();
        let cold_layered = cold_engine.impact_layered_with_cursor(req, None).unwrap();
        assert_eq!(
            serde_json::to_string(&inc_layered).unwrap(),
            serde_json::to_string(&fb_layered).unwrap(),
            "impact_layered snapshot-vs-fallback mismatch for {target}"
        );
        assert_eq!(
            normalized_json(&inc_layered),
            normalized_json(&cold_layered),
            "impact_layered inc-vs-cold parity mismatch for {target}"
        );
    }

    // 4. ask (exact JSON match vs fallback; same matched symbol set vs cold)
    let inc_ask = inc_engine
        .ask("shared kernel handle request api entry", 4_000, 0.0)
        .unwrap();
    let fb_ask = fallback_engine
        .ask("shared kernel handle request api entry", 4_000, 0.0)
        .unwrap();
    let cold_ask = cold_engine
        .ask("shared kernel handle request api entry", 4_000, 0.0)
        .unwrap();
    assert_eq!(
        serde_json::to_string(&inc_ask).unwrap(),
        serde_json::to_string(&fb_ask).unwrap(),
        "ask snapshot-vs-fallback mismatch"
    );
    let inc_ask_syms: std::collections::BTreeSet<&str> = inc_ask
        .items
        .iter()
        .map(|item| item.qualified_name.as_str())
        .collect();
    let cold_ask_syms: std::collections::BTreeSet<&str> = cold_ask
        .items
        .iter()
        .map(|item| item.qualified_name.as_str())
        .collect();
    assert_eq!(
        inc_ask_syms, cold_ask_syms,
        "ask inc-vs-cold symbol set mismatch"
    );

    // 5. status
    let inc_status = inc_ro.status("fixture").unwrap();
    let fb_status = fallback_ro.status("fixture").unwrap();
    let cold_status = cold_ro.status("fixture").unwrap();
    for (label, other) in [("fallback", &fb_status), ("cold", &cold_status)] {
        assert_eq!(
            inc_status.node_count, other.node_count,
            "status node_count mismatch ({label})"
        );
        assert_eq!(
            inc_status.edge_count, other.edge_count,
            "status edge_count mismatch ({label})"
        );
        assert_eq!(
            inc_status.pending_count, other.pending_count,
            "status pending_count mismatch ({label})"
        );
        assert_eq!(
            inc_status.degraded_reason, other.degraded_reason,
            "status degraded_reason mismatch ({label})"
        );
        assert_eq!(
            inc_status.quarantined_count, other.quarantined_count,
            "status quarantined_count mismatch ({label})"
        );
    }

    // 6. cypher
    let cancel = Cancel::new();
    for query in [
        "MATCH (a) RETURN a LIMIT 50",
        "MATCH (a)-[r:calls]->(b) RETURN a, r, b LIMIT 50",
    ] {
        let inc_cypher =
            normalized_json(&cypher::run_from_store(&inc_ro, query, 50, &cancel).unwrap());
        let fb_cypher =
            normalized_json(&cypher::run_from_store(&fallback_ro, query, 50, &cancel).unwrap());
        let cold_cypher =
            normalized_json(&cypher::run_from_store(&cold_ro, query, 50, &cancel).unwrap());
        assert_eq!(
            inc_cypher, fb_cypher,
            "cypher snapshot-vs-fallback mismatch for {query}"
        );
        assert_eq!(
            inc_cypher, cold_cypher,
            "cypher inc-vs-cold parity mismatch for {query}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
