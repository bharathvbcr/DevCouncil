//! Measures concurrent MCP latency (1 `devmap_ask` + 4 pipelined `devmap_search`)
//! and RSS growth across pooled read-only `Store` handles (`STORE_POOL_CAP = 4`,
//! `POOLED_READER_MEMORY` = 4 MiB page cache) vs single-handle sharing.
//!
//! Run:
//! ```text
//! cargo run --release --example pool_rss_bench -p devmap-serve -- [path/to/devmap.sqlite]
//! ```
//!
//! When no store path is passed, builds a synthetic 120-file repository in a
//! temporary directory so the benchmark is self-contained.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use devmap_serve::mcp::{handle_line, StoreSlot};
use devmap_serve::repo_scope::{MCP_READER_MEMORY, POOLED_READER_MEMORY, STORE_POOL_CAP};
use devmap_store::{ReaderMemory, Store};
use serde_json::json;

fn read_rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest.split_whitespace().next()?.parse::<u64>().ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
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
                "def fn_{i:03}_{j}(x):\n    return fn_{prev:03}_0(x) + {j}\n\n"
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

async fn run_pipeline(slot: &Arc<StoreSlot>) -> (Duration, Vec<Duration>) {
    let ask_slot = Arc::clone(slot);
    let ask_task = tokio::spawn(async move {
        let started = Instant::now();
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "devmap_ask", "arguments": {"query": "fn_050_0"}}
        })
        .to_string();
        let reply = handle_line(&ask_slot, &frame).await.expect("ask reply");
        assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
        started.elapsed()
    });

    let mut search_tasks = Vec::new();
    for i in 0..4 {
        let s = Arc::clone(slot);
        search_tasks.push(tokio::spawn(async move {
            let started = Instant::now();
            let frame = json!({
                "jsonrpc": "2.0",
                "id": i + 2,
                "method": "tools/call",
                "params": {"name": "devmap_search", "arguments": {"query": "fn_010"}}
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

fn measure_rss_growth(db: &std::path::Path, label: &str, memory: ReaderMemory, count: usize) {
    let before = read_rss_kib().unwrap_or(0);
    let mut handles = Vec::with_capacity(count);
    for idx in 1..=count {
        let store = Store::open_read_only_with(db, memory).expect("open read-only");
        // Warm status + edge_index on each handle to measure worst-case footprint.
        let _ = store.status("rss-bench").expect("status");
        let _ = store.latest_edges(0.0).expect("latest_edges");
        handles.push(store);
        let now = read_rss_kib().unwrap_or(0);
        let delta_mib = (now.saturating_sub(before)) as f64 / 1024.0;
        println!(
            "  [{label:<14} cache={} KiB] handles={idx}/{count}  rss={:.2} MiB  (+{:.2} MiB)",
            memory.cache_kib,
            now as f64 / 1024.0,
            delta_mib
        );
    }
    drop(handles);
}

#[tokio::main(flavor = "multi_thread", worker_threads = 6)]
async fn main() {
    let (temp_root, db) = match std::env::args().nth(1) {
        Some(path) => (None, PathBuf::from(path)),
        None => {
            let (dir, db) = build_synthetic_store();
            (Some(dir), db)
        }
    };

    let status = Store::open_read_only(&db)
        .expect("open store")
        .status("bench")
        .expect("status");
    println!(
        "Store: {} (nodes={}, edges={}, STORE_POOL_CAP={})",
        db.display(),
        status.node_count,
        status.edge_count,
        STORE_POOL_CAP
    );

    // 1. Concurrent MCP pipeline: single-handle (CallerOwned) vs pooled (StoreSlot::new)
    let single_store = Arc::new(
        Store::open_read_only_with(&db, MCP_READER_MEMORY).expect("open single-handle store"),
    );
    let single_slot = Arc::new(StoreSlot::ready(&db, single_store));
    let _ = run_pipeline(&single_slot).await; // warmup
    let (single_ask, single_searches) = run_pipeline(&single_slot).await;

    let pooled_slot = Arc::new(StoreSlot::new(&db));
    let _ = run_pipeline(&pooled_slot).await; // warmup
    let (pooled_ask, pooled_searches) = run_pipeline(&pooled_slot).await;

    println!("\nConcurrent pipeline (1 devmap_ask + 4 pipelined devmap_search):");
    println!(
        "  single-handle : ask={:>7.2} ms  searches={:?}",
        single_ask.as_secs_f64() * 1000.0,
        single_searches
            .iter()
            .map(|d| format!("{:.2}ms", d.as_secs_f64() * 1000.0))
            .collect::<Vec<_>>()
    );
    println!(
        "  pooled (cap={}): ask={:>7.2} ms  searches={:?}",
        STORE_POOL_CAP,
        pooled_ask.as_secs_f64() * 1000.0,
        pooled_searches
            .iter()
            .map(|d| format!("{:.2}ms", d.as_secs_f64() * 1000.0))
            .collect::<Vec<_>>()
    );
    drop((single_slot, pooled_slot));

    // 2. RSS growth across pool size 1..=STORE_POOL_CAP
    println!("\nRSS growth across warm handles (status + edge_index loaded):");
    measure_rss_growth(&db, "pooled-4MiB", POOLED_READER_MEMORY, STORE_POOL_CAP);
    measure_rss_growth(&db, "mcp-16MiB", MCP_READER_MEMORY, STORE_POOL_CAP);

    if let Some(dir) = temp_root {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
