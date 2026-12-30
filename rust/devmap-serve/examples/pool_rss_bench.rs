//! Measures concurrent MCP latency (1 `devmap_ask` + 4 pipelined `devmap_search`),
//! staggered handle-2 `devmap_impact` latency, and `VmRSS` / peak `VmHWM` across
//! pooled read-only `Store` handles (`STORE_POOL_CAP = 4`,
//! `POOLED_READER_MEMORY` = 4 MiB page cache) vs single-handle sharing.
//!
//! Run:
//! ```text
//! cargo run --release --example pool_rss_bench -p devmap-serve -- [path/to/devmap.sqlite] [--runs N]
//! ```
//!
//! When no store path is passed, builds a synthetic 120-file repository in a
//! temporary directory so the benchmark is self-contained.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use devmap_serve::mcp::{handle_line, StoreSlot, ToolSet};
use devmap_serve::repo_scope::{MCP_READER_MEMORY, POOLED_READER_MEMORY, STORE_POOL_CAP};
use devmap_store::{ReaderMemory, Store};
use serde_json::json;

#[derive(Debug, Clone, Copy, Default)]
struct MemSnapshot {
    rss_kib: u64,
    hwm_kib: u64,
}

fn read_mem_snapshot() -> Option<MemSnapshot> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let mut snap = MemSnapshot::default();
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                snap.rss_kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            } else if let Some(rest) = line.strip_prefix("VmHWM:") {
                snap.hwm_kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            }
        }
        Some(snap)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

struct Stats {
    min_ms: f64,
    max_ms: f64,
    median_ms: f64,
    spread_ms: f64,
}

fn summarize_ms(samples: &[Duration]) -> Stats {
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(|a, b| a.total_cmp(b));
    let min_ms = ms.first().copied().unwrap_or(0.0);
    let max_ms = ms.last().copied().unwrap_or(0.0);
    let median_ms = if ms.is_empty() {
        0.0
    } else if ms.len() % 2 == 1 {
        ms[ms.len() / 2]
    } else {
        (ms[ms.len() / 2 - 1] + ms[ms.len() / 2]) / 2.0
    };
    Stats {
        min_ms,
        max_ms,
        median_ms,
        spread_ms: max_ms - min_ms,
    }
}

fn build_synthetic_store() -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "devmap-pool-rss-bench-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let mut extractions = Vec::new();
    for i in 0..120 {
        let rel = format!("src/mod_{i:03}.py");
        let path = dir.join(&rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let prev = if i > 0 { i - 1 } else { 0 };
        let mut src = format!("from mod_{prev:03} import fn_{prev:03}_0\n\n");
        for j in 0..12 {
            src.push_str(&format!(
                "def fn_{i:03}_{j}(x):\n    \"\"\"Docstring for fn_{i:03}_{j}.\"\"\"\n    return fn_{prev:03}_0(x) + {j}\n\n"
            ));
        }
        std::fs::write(&path, &src).expect("write source");
        extractions.push(devmap_extract::extract_file(&rel, &src));
    }

    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let db = devmap_extract::paths::store_path(&dir);
    std::fs::create_dir_all(db.parent().expect("db parent")).expect("mkdir db");
    let store = Store::open(&db).expect("open store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            devmap_store::GenerationWriteOpts {
                repo_root: Some(dir.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .expect("save generation");
    drop(store);
    (dir, db)
}

fn pick_probe_symbol(db: &Path) -> (String, String) {
    let store = Store::open_read_only(db).expect("open store for probe");
    if let Ok(Some(edges)) = store.generation_edges() {
        if !edges.is_empty() {
            let sym = edges.source_symbol(0).to_string();
            let search_term = sym
                .rsplit(['.', ':', '/'])
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(&sym)
                .to_string();
            return (sym, search_term);
        }
    }
    ("fn_050_0".to_string(), "fn_010".to_string())
}

async fn run_pipeline(
    slot: &Arc<StoreSlot>,
    ask_query: &str,
    search_query: &str,
) -> (Duration, Vec<Duration>) {
    let ask_slot = Arc::clone(slot);
    let ask_q = ask_query.to_string();
    let ask_task = tokio::spawn(async move {
        let started = Instant::now();
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "devmap_ask", "arguments": {"query": ask_q}}
        })
        .to_string();
        let reply = handle_line(&ask_slot, &frame).await.expect("ask reply");
        assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
        started.elapsed()
    });

    let mut search_tasks = Vec::new();
    for i in 0..4 {
        let s = Arc::clone(slot);
        let sq = search_query.to_string();
        search_tasks.push(tokio::spawn(async move {
            let started = Instant::now();
            let frame = json!({
                "jsonrpc": "2.0",
                "id": i + 2,
                "method": "tools/call",
                "params": {"name": "devmap_search", "arguments": {"query": sq}}
            })
            .to_string();
            let reply = handle_line(&s, &frame).await.expect("search reply");
            assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
            started.elapsed()
        }));
    }

    let ask_elapsed = ask_task.await.expect("ask joined");
    let mut search_elapseds = Vec::new();
    for t in search_tasks {
        search_elapseds.push(t.await.expect("search joined"));
    }
    (ask_elapsed, search_elapseds)
}

async fn run_impact(slot: &Arc<StoreSlot>, symbol: &str, id: u64) -> Duration {
    let started = Instant::now();
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": "devmap_impact", "arguments": {"target": symbol, "depth": 2}}
    })
    .to_string();
    let reply = handle_line(slot, &frame).await.expect("impact reply");
    assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
    started.elapsed()
}

/// Measures handle-1 warm `devmap_impact` latency vs staggered handle-2
/// `devmap_impact` latency (while handle 1 is occupied by `devmap_ask`).
async fn measure_staggered_handle2(
    slot: &Arc<StoreSlot>,
    symbol: &str,
    ask_query: &str,
) -> (Duration, Duration) {
    let h1_warm = run_impact(slot, symbol, 100).await;

    let busy_slot = Arc::clone(slot);
    let ask_q = ask_query.to_string();
    let h1_busy = tokio::spawn(async move {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 101,
            "method": "tools/call",
            "params": {"name": "devmap_ask", "arguments": {"query": ask_q}}
        })
        .to_string();
        let reply = handle_line(&busy_slot, &frame).await.expect("ask reply");
        assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
    });

    // Give handle 1 a brief moment to check out before handle 2 opens/checks out.
    tokio::time::sleep(Duration::from_millis(2)).await;
    let h2_staggered = run_impact(slot, symbol, 102).await;
    h1_busy.await.expect("busy ask joined");
    (h1_warm, h2_staggered)
}

fn measure_rss_growth(
    db: &Path,
    label: &str,
    memory: ReaderMemory,
    count: usize,
    share_caches: bool,
) {
    let before = read_mem_snapshot().unwrap_or_default();
    let mut handles: Vec<Store> = Vec::with_capacity(count);
    for idx in 1..=count {
        let mut store = Store::open_read_only_with(db, memory).expect("open read-only");
        if share_caches {
            if let Some(first) = handles.first() {
                store.share_caches_from(first);
            }
        }
        // Warm status + edge_index + docstrings on each handle.
        let _ = store.status("rss-bench").expect("status");
        let _ = store.generation_edges().expect("generation_edges");
        let _ = store
            .latest_docstrings_until(&mut || false)
            .expect("docstrings");
        handles.push(store);
        let now = read_mem_snapshot().unwrap_or_default();
        let delta_mib = (now.rss_kib.saturating_sub(before.rss_kib)) as f64 / 1024.0;
        println!(
            "  [{label:<18} cache={} KiB] handles={idx}/{count}  VmRSS={:.2} MiB (+{:.2} MiB)  VmHWM={:.2} MiB",
            memory.cache_kib,
            now.rss_kib as f64 / 1024.0,
            delta_mib,
            now.hwm_kib as f64 / 1024.0
        );
    }
    drop(handles);
}

fn parse_args() -> (Option<PathBuf>, usize) {
    let mut db_arg = None;
    let mut runs = 3usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--runs" {
            if let Some(val) = args.next() {
                runs = val
                    .parse::<usize>()
                    .expect("--runs must be a positive integer")
                    .max(1);
            }
        } else if let Some(val) = arg.strip_prefix("--runs=") {
            runs = val
                .parse::<usize>()
                .expect("--runs must be a positive integer")
                .max(1);
        } else if db_arg.is_none() {
            db_arg = Some(PathBuf::from(arg));
        }
    }
    (db_arg, runs)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 6)]
async fn main() {
    let (db_arg, runs) = parse_args();
    let (temp_root, db) = match db_arg {
        Some(path) => (None, path),
        None => {
            let (dir, db) = build_synthetic_store();
            (Some(dir), db)
        }
    };

    let status = Store::open_read_only(&db)
        .expect("open store")
        .status("bench")
        .expect("status");
    let (probe_symbol, search_term) = pick_probe_symbol(&db);
    println!(
        "Store: {} (nodes={}, edges={}, STORE_POOL_CAP={}, runs={}, tool_set=all)",
        db.display(),
        status.node_count,
        status.edge_count,
        STORE_POOL_CAP,
        runs
    );
    println!("Probe: symbol={probe_symbol:?} search={search_term:?}");

    // 1. Interleaved repeated runs: single-handle (CallerOwned) vs pooled (StoreSlot::new)
    let mut single_ask_samples = Vec::with_capacity(runs);
    let mut pooled_ask_samples = Vec::with_capacity(runs);
    let mut single_search_max_samples = Vec::with_capacity(runs);
    let mut pooled_search_max_samples = Vec::with_capacity(runs);
    let mut pooled_h1_impact_samples = Vec::with_capacity(runs);
    let mut pooled_h2_impact_samples = Vec::with_capacity(runs);

    for run_idx in 0..runs {
        let single_first = run_idx % 2 == 0;
        if single_first {
            let single_store = Arc::new(
                Store::open_read_only_with(&db, MCP_READER_MEMORY)
                    .expect("open single-handle store"),
            );
            let single_slot =
                Arc::new(StoreSlot::ready(&db, single_store).with_tool_set(ToolSet::All));
            let _ = run_pipeline(&single_slot, &probe_symbol, &search_term).await;
            let (ask, searches) = run_pipeline(&single_slot, &probe_symbol, &search_term).await;
            single_ask_samples.push(ask);
            single_search_max_samples.push(searches.into_iter().max().unwrap_or_default());
            drop(single_slot);

            let pooled_slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
            let _ = run_pipeline(&pooled_slot, &probe_symbol, &search_term).await;
            let (ask, searches) = run_pipeline(&pooled_slot, &probe_symbol, &search_term).await;
            pooled_ask_samples.push(ask);
            pooled_search_max_samples.push(searches.into_iter().max().unwrap_or_default());
            let (h1, h2) =
                measure_staggered_handle2(&pooled_slot, &probe_symbol, &probe_symbol).await;
            pooled_h1_impact_samples.push(h1);
            pooled_h2_impact_samples.push(h2);
            drop(pooled_slot);
        } else {
            let pooled_slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
            let _ = run_pipeline(&pooled_slot, &probe_symbol, &search_term).await;
            let (ask, searches) = run_pipeline(&pooled_slot, &probe_symbol, &search_term).await;
            pooled_ask_samples.push(ask);
            pooled_search_max_samples.push(searches.into_iter().max().unwrap_or_default());
            let (h1, h2) =
                measure_staggered_handle2(&pooled_slot, &probe_symbol, &probe_symbol).await;
            pooled_h1_impact_samples.push(h1);
            pooled_h2_impact_samples.push(h2);
            drop(pooled_slot);

            let single_store = Arc::new(
                Store::open_read_only_with(&db, MCP_READER_MEMORY)
                    .expect("open single-handle store"),
            );
            let single_slot =
                Arc::new(StoreSlot::ready(&db, single_store).with_tool_set(ToolSet::All));
            let _ = run_pipeline(&single_slot, &probe_symbol, &search_term).await;
            let (ask, searches) = run_pipeline(&single_slot, &probe_symbol, &search_term).await;
            single_ask_samples.push(ask);
            single_search_max_samples.push(searches.into_iter().max().unwrap_or_default());
            drop(single_slot);
        }
    }

    let sa = summarize_ms(&single_ask_samples);
    let pa = summarize_ms(&pooled_ask_samples);
    let ss = summarize_ms(&single_search_max_samples);
    let ps = summarize_ms(&pooled_search_max_samples);
    let h1s = summarize_ms(&pooled_h1_impact_samples);
    let h2s = summarize_ms(&pooled_h2_impact_samples);

    println!(
        "\nInterleaved concurrent pipeline (n={runs}, 1 devmap_ask + 4 pipelined devmap_search):"
    );
    println!(
        "  single-handle ask       : min={:>7.2} ms  median={:>7.2} ms  spread={:>6.2} ms (max={:.2} ms)",
        sa.min_ms, sa.median_ms, sa.spread_ms, sa.max_ms
    );
    println!(
        "  pooled (cap={}) ask      : min={:>7.2} ms  median={:>7.2} ms  spread={:>6.2} ms (max={:.2} ms)",
        STORE_POOL_CAP, pa.min_ms, pa.median_ms, pa.spread_ms, pa.max_ms
    );
    println!(
        "  single-handle max-search: min={:>7.2} ms  median={:>7.2} ms  spread={:>6.2} ms (max={:.2} ms)",
        ss.min_ms, ss.median_ms, ss.spread_ms, ss.max_ms
    );
    println!(
        "  pooled max-search       : min={:>7.2} ms  median={:>7.2} ms  spread={:>6.2} ms (max={:.2} ms)",
        ps.min_ms, ps.median_ms, ps.spread_ms, ps.max_ms
    );

    println!("\nStaggered handle-2 devmap_impact latency (n={runs}):");
    println!(
        "  warm handle-1 impact    : min={:>7.2} ms  median={:>7.2} ms  spread={:>6.2} ms (max={:.2} ms)",
        h1s.min_ms, h1s.median_ms, h1s.spread_ms, h1s.max_ms
    );
    println!(
        "  staggered handle-2      : min={:>7.2} ms  median={:>7.2} ms  spread={:>6.2} ms (max={:.2} ms)",
        h2s.min_ms, h2s.median_ms, h2s.spread_ms, h2s.max_ms
    );

    // 2. VmRSS and peak VmHWM growth across pool size 1..=STORE_POOL_CAP
    println!("\nMemory growth across warm handles (status + edge_index + docstrings):");
    measure_rss_growth(
        &db,
        "shared-4MiB",
        POOLED_READER_MEMORY,
        STORE_POOL_CAP,
        true,
    );
    measure_rss_growth(
        &db,
        "unshared-4MiB",
        POOLED_READER_MEMORY,
        STORE_POOL_CAP,
        false,
    );

    if let Some(dir) = temp_root {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
