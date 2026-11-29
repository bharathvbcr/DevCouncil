//! Measures `--release` cold-open CLI query latency and Option D bounded lazy
//! source-freshness walk overhead on a real repository store.
//!
//! Run:
//! ```text
//! cargo run --release --example cli_lazy_walk_bench -p devmap-cli -- <path/to/devmap.sqlite>
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use devmap_query::{Request, StoreQueryEngine};
use devmap_store::db::CLI_SOURCE_FRESHNESS_WALK_BUDGET;
use devmap_store::Store;

const WARMUP: usize = 3;
const SAMPLES: usize = 25;

fn quantile(sorted: &[Duration], pct: f64) -> f64 {
    let idx = ((sorted.len() as f64) * pct).floor() as usize;
    let clamped = idx.min(sorted.len().saturating_sub(1));
    sorted[clamped].as_secs_f64() * 1000.0
}

fn summarize(label: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let min = samples.first().unwrap().as_secs_f64() * 1000.0;
    let p50 = quantile(&samples, 0.50);
    let p95 = quantile(&samples, 0.95);
    let p99 = quantile(&samples, 0.99);
    let max = samples.last().unwrap().as_secs_f64() * 1000.0;
    println!(
        "{label:<42} n={:<2} min={min:6.2}ms  p50={p50:6.2}ms  p95={p95:6.2}ms  p99={p99:6.2}ms  max={max:6.2}ms",
        samples.len()
    );
}

fn run_search(db: &PathBuf, budget: Option<Duration>) -> (Duration, Option<bool>, Option<String>) {
    let t0 = Instant::now();
    let store = Store::open_read_only(db).expect("open_read_only");
    if let Some(budget) = budget {
        store.enable_lazy_source_verification_with_budget(budget);
    }
    let engine = StoreQueryEngine::new(&store);
    let resp = engine
        .search(Request {
            query: "StoreSlot".to_string(),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 1,
        })
        .expect("search");
    let elapsed = t0.elapsed();
    (
        elapsed,
        resp.source_freshness.fresh,
        resp.source_freshness.reason,
    )
}

fn run_walk_only(db: &PathBuf, budget: Duration) -> (Duration, Option<bool>, Option<String>) {
    let store = Store::open_read_only(db).expect("open_read_only");
    store.enable_lazy_source_verification_with_budget(budget);
    let t0 = Instant::now();
    let verdict = store.query_source_freshness();
    (t0.elapsed(), verdict.fresh, verdict.reason)
}

fn main() {
    let db: PathBuf = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".devcouncil/codeintel/devmap.sqlite"));
    assert!(db.is_file(), "store not found at {}", db.display());

    println!(
        "CLI Option D lazy freshness bench on {} (CLI_SOURCE_FRESHNESS_WALK_BUDGET={}ms)",
        db.display(),
        CLI_SOURCE_FRESHNESS_WALK_BUDGET.as_millis()
    );

    for _ in 0..WARMUP {
        let _ = run_search(&db, None);
        let _ = run_search(&db, Some(CLI_SOURCE_FRESHNESS_WALK_BUDGET));
    }

    let mut no_walk = Vec::with_capacity(SAMPLES);
    let mut with_walk = Vec::with_capacity(SAMPLES);
    let mut walk_only = Vec::with_capacity(SAMPLES);
    let mut paired_overhead = Vec::with_capacity(SAMPLES);
    let mut last_verdict = (None, None);

    for _ in 0..SAMPLES {
        let (t_off, _, _) = run_search(&db, None);
        let (t_on, fresh, reason) = run_search(&db, Some(CLI_SOURCE_FRESHNESS_WALK_BUDGET));
        let (t_walk, _, _) = run_walk_only(&db, CLI_SOURCE_FRESHNESS_WALK_BUDGET);
        no_walk.push(t_off);
        with_walk.push(t_on);
        walk_only.push(t_walk);
        paired_overhead.push(t_on.saturating_sub(t_off));
        last_verdict = (fresh, reason);
    }

    summarize("cold-open search (opt-out / no walk)", no_walk);
    summarize("cold-open search (CLI bounded walk)", with_walk);
    summarize("paired overhead (with - without)", paired_overhead);
    summarize("query_source_freshness() walk alone", walk_only);
    println!(
        "verdict: fresh={:?}, reason={:?}",
        last_verdict.0, last_verdict.1
    );
}
