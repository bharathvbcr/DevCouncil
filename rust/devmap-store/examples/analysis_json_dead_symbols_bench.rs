//! Measure the schema 50 `generations.analysis_json` savings:
//!
//! - `save_generation_timed` serialize time (`spent.serialize`) vs. inline
//!   `serde_json::to_string(&analysis)` baseline;
//! - `generations.analysis_json` byte size and on-disk SQLite size (schema 50
//!   omitted vs. inline legacy);
//! - `Store::latest_analysis()` latency and peak RSS delta (hydrated from
//!   `generation_dead_symbols` vs. inline JSON deserialization).
//!
//! Usage:
//! ```text
//! cargo run --release -p devmap-store --example analysis_json_dead_symbols_bench -- [--dead N] [--iters M]
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{bail, Result};
use devmap_analyze::model::{
    AnalysisStatus, AnalysisSummary, DeadEvidence, DeadSymbolReport, TestReachability,
};
use devmap_resolve::ResolutionResult;
use devmap_store::{GenerationWriteOpts, Store};
use rusqlite::{params, Connection};

/// Lightweight counting allocator wrapper to measure heap allocations and peak
/// live bytes during `latest_analysis()` calls.
struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static TOTAL_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            TOTAL_ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                let live = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
                TOTAL_ALLOC_BYTES.fetch_add(delta, Ordering::Relaxed);
                PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        out
    }
}

fn reset_alloc_window() -> usize {
    let base = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(base, Ordering::Relaxed);
    TOTAL_ALLOC_BYTES.store(0, Ordering::Relaxed);
    base
}

fn finish_alloc_window(base: usize) -> (usize, usize) {
    let peak = PEAK_BYTES.load(Ordering::Relaxed).saturating_sub(base);
    let total = TOTAL_ALLOC_BYTES.load(Ordering::Relaxed);
    (peak, total)
}

fn synthetic_analysis(dead_count: usize) -> AnalysisSummary {
    let mut dead_symbols = Vec::with_capacity(dead_count);
    for i in 0..dead_count {
        let is_exempt = i % 5 == 0;
        dead_symbols.push(DeadSymbolReport {
            symbol_name: format!(
                "src/module_{:03}/service_{:02}.rs::unused_handler_{i}",
                i % 64,
                i % 16
            ),
            file_path: format!("src/module_{:03}/service_{:02}.rs", i % 64, i % 16),
            confidence: if is_exempt { 0.3 } else { 0.9 },
            is_exempt,
            exemption_reason: is_exempt.then(|| "test_scope".to_string()),
            evidence: Some(DeadEvidence {
                sites: (i % 4) as u32,
                first_path: Some(format!("src/module_{:03}/caller.rs", i % 64)),
                first_byte: Some((i * 17) as u32),
                first_line: Some((i % 200 + 1) as u32),
            }),
            delta_status: None,
            test_reachability: Some(if i % 3 == 0 {
                TestReachability::TestedOnly
            } else {
                TestReachability::Unreferenced
            }),
            test_caller_count: Some((i % 3) as u32),
        });
    }
    AnalysisSummary {
        total_files: 0,
        total_symbols: 0,
        total_edges: 0,
        dead_symbols,
        communities: Vec::new(),
        status: AnalysisStatus::Ok,
        ..Default::default()
    }
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

fn main() -> Result<()> {
    let mut dead_count: usize = 10_000;
    let mut iters: usize = 5;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dead" => {
                dead_count = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--dead requires a value"))?
                    .parse()?;
            }
            "--iters" => {
                iters = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--iters requires a value"))?
                    .parse()?;
            }
            other => bail!("unknown argument: {other}"),
        }
    }
    if iters == 0 {
        bail!("--iters must be >= 1");
    }

    let analysis = synthetic_analysis(dead_count);
    let resolution = ResolutionResult {
        edges: Vec::new(),
        unresolved: Vec::new(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
    };

    // Baseline inline serialization cost (what schema 49 wrote into `generations.analysis_json`).
    let t = Instant::now();
    let inline_json = serde_json::to_string(&analysis)?;
    let baseline_serialize_ms = t.elapsed().as_secs_f64() * 1000.0;
    let baseline_analysis_json_bytes = inline_json.len();

    let dir =
        std::env::temp_dir().join(format!("devmap-analysis-json-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;

    let v50_db = dir.join("v50.sqlite");
    let store = Store::open(&v50_db)?;
    let t = Instant::now();
    let (gen_id, breakdown) = store.save_generation_timed(
        &[],
        &resolution,
        &analysis,
        GenerationWriteOpts::default(),
        "bench-head",
    )?;
    let save_total_ms = t.elapsed().as_secs_f64() * 1000.0;
    let v50_serialize_ms = breakdown.serialize * 1000.0;
    store.checkpoint_wal()?;

    let v50_analysis_json_bytes: usize = {
        let conn = Connection::open(&v50_db)?;
        let bytes: i64 = conn.query_row(
            "SELECT LENGTH(CAST(analysis_json AS BLOB)) FROM generations WHERE id = ?1",
            params![gen_id],
            |r| r.get(0),
        )?;
        usize::try_from(bytes)?
    };
    let v50_db_bytes = std::fs::metadata(&v50_db)?.len();

    // Measure `latest_analysis()` latency & heap allocations on schema 50 (hydrated).
    let mut v50_latencies = Vec::with_capacity(iters);
    let mut v50_peak_bytes = 0usize;
    let mut v50_total_alloc_bytes = 0usize;
    for _ in 0..iters {
        let base = reset_alloc_window();
        let t = Instant::now();
        let loaded = store.latest_analysis()?.expect("latest analysis");
        v50_latencies.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(loaded.dead_symbols.len(), dead_count);
        drop(loaded);
        let (peak, total) = finish_alloc_window(base);
        v50_peak_bytes = v50_peak_bytes.max(peak);
        v50_total_alloc_bytes = total;
    }
    drop(store);

    // Build an inline copy (simulating a schema 49 row with `$.dead_symbols` embedded)
    // to compare `latest_analysis()` latency and memory against schema 50 hydration.
    let inline_db = dir.join("inline.sqlite");
    std::fs::copy(&v50_db, &inline_db)?;
    {
        let conn = Connection::open(&inline_db)?;
        conn.execute(
            "UPDATE generations SET analysis_json = ?1 WHERE id = ?2",
            params![inline_json, gen_id],
        )?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    let inline_db_bytes = std::fs::metadata(&inline_db)?.len();
    let inline_store = Store::open_read_only(&inline_db)?;
    let mut inline_latencies = Vec::with_capacity(iters);
    let mut inline_peak_bytes = 0usize;
    let mut inline_total_alloc_bytes = 0usize;
    for _ in 0..iters {
        let base = reset_alloc_window();
        let t = Instant::now();
        let loaded = inline_store.latest_analysis()?.expect("inline analysis");
        inline_latencies.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(loaded.dead_symbols.len(), dead_count);
        drop(loaded);
        let (peak, total) = finish_alloc_window(base);
        inline_peak_bytes = inline_peak_bytes.max(peak);
        inline_total_alloc_bytes = total;
    }
    drop(inline_store);
    let _ = std::fs::remove_dir_all(&dir);

    println!(
        "{}",
        serde_json::json!({
            "dead_symbols": dead_count,
            "iters": iters,
            "save_generation": {
                "v50_serialize_ms": v50_serialize_ms,
                "baseline_inline_serialize_ms": baseline_serialize_ms,
                "save_total_ms": save_total_ms,
            },
            "generations_bytes": {
                "v50_analysis_json_bytes": v50_analysis_json_bytes,
                "baseline_inline_analysis_json_bytes": baseline_analysis_json_bytes,
                "saved_analysis_json_bytes": baseline_analysis_json_bytes.saturating_sub(v50_analysis_json_bytes),
                "v50_db_bytes": v50_db_bytes,
                "inline_db_bytes": inline_db_bytes,
            },
            "latest_analysis": {
                "v50_hydrated_median_ms": median(v50_latencies),
                "inline_json_median_ms": median(inline_latencies),
                "v50_peak_heap_bytes": v50_peak_bytes,
                "v50_total_alloc_bytes": v50_total_alloc_bytes,
                "inline_peak_heap_bytes": inline_peak_bytes,
                "inline_total_alloc_bytes": inline_total_alloc_bytes,
            }
        })
    );
    Ok(())
}
