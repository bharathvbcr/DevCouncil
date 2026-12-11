//! Benchmark harness for measuring cold `ask`, warm `ask`, and warm
//! `search_semantic` latency (p50/p95) and allocation counts on a fixed
//! 1,000-file / 10,000-symbol corpus.
//!
//! Run with:
//! `cargo test -p devmap-query --release --test bench_semantic_ask -- --ignored --nocapture`

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use devmap_extract::model::ParseOutcome;
use devmap_extract::treesitter::extract_treesitter_with_budget;
use devmap_query::StoreQueryEngine;
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn measure<T>(f: impl FnOnce() -> T) -> (f64, usize, T) {
    let alloc_before = ALLOCATIONS.load(Ordering::Relaxed);
    let t0 = Instant::now();
    let res = f();
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let alloc_after = ALLOCATIONS.load(Ordering::Relaxed);
    (ms, alloc_after - alloc_before, res)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn build_corpus_db(path: &std::path::Path, num_files: usize, syms_per_file: usize) {
    let domains = [
        "billing",
        "ledger",
        "scheduler",
        "telemetry",
        "authentication",
        "compression",
        "encryption",
        "routing",
        "cache",
        "parser",
    ];
    let budget = Duration::from_secs(600);
    let mut extractions = Vec::with_capacity(num_files);
    for f in 0..num_files {
        let domain = domains[f % domains.len()];
        let file_path = format!("src/{domain}/mod_{f:04}.py");
        let mut src = String::with_capacity(syms_per_file * 140);
        for s in 0..syms_per_file {
            src.push_str(&format!("def handle_{domain}_step_{f:04}_{s:02}(x):\n"));
            if s % 2 == 0 {
                src.push_str(&format!(
                    "    \"\"\"Processes {domain} workflow stage {s} in module {f}, validating checksums and retrying transient faults.\"\"\"\n"
                ));
            }
            if s + 1 < syms_per_file {
                src.push_str(&format!(
                    "    return handle_{domain}_step_{f:04}_{:02}(x)\n\n",
                    s + 1
                ));
            } else {
                src.push_str("    return x\n\n");
            }
        }
        let mut ext = extract_treesitter_with_budget(&file_path, "python", &src, budget);
        assert!(
            matches!(ext.parse_outcome, ParseOutcome::Clean),
            "clean parse for {file_path}"
        );
        for (s, sym) in ext.symbols.iter_mut().enumerate() {
            if s % 2 == 0 {
                sym.docstring = Some(format!(
                    "Processes {domain} workflow stage {s} in module {f}, validating checksums and retrying transient faults."
                ));
            }
        }
        extractions.push(ext);
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open(path).expect("open store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("save generation");
}

#[test]
#[ignore]
fn bench_ask_and_semantic_10k_symbols() {
    let dir =
        std::env::temp_dir().join(format!("devmap_bench_semantic_ask_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create bench dir");
    let db_path = dir.join("bench.sqlite");
    build_corpus_db(&db_path, 1_000, 10);

    let ask_query = "where does billing validate checksums and retry transient faults";
    let sem_query = "billing step module";

    // Cold ask: fresh Store::open_read_only for each sample (5 samples)
    let mut cold_ask_ms = Vec::new();
    let mut cold_ask_allocs = Vec::new();
    for _ in 0..5 {
        let store = Store::open_read_only(&db_path).expect("open ro");
        let engine = StoreQueryEngine::new(&store);
        let (ms, allocs, resp) = measure(|| engine.ask(ask_query, 2000, 1.0).expect("ask"));
        assert!(!resp.items.is_empty(), "cold ask should match");
        cold_ask_ms.push(ms);
        cold_ask_allocs.push(allocs);
    }

    // Warm ask & warm search_semantic on one open Store (15 samples each after 1 warmup)
    let store = Store::open_read_only(&db_path).expect("open ro");
    let engine = StoreQueryEngine::new(&store);
    let _ = engine.ask(ask_query, 2000, 1.0).expect("warmup ask");
    let _ = engine
        .search_semantic(sem_query, 2000)
        .expect("warmup semantic");

    let mut warm_ask_ms = Vec::new();
    let mut warm_ask_allocs = Vec::new();
    for _ in 0..15 {
        let (ms, allocs, resp) = measure(|| engine.ask(ask_query, 2000, 1.0).expect("warm ask"));
        assert!(!resp.items.is_empty());
        warm_ask_ms.push(ms);
        warm_ask_allocs.push(allocs);
    }

    let mut warm_sem_ms = Vec::new();
    let mut warm_sem_allocs = Vec::new();
    for _ in 0..15 {
        let (ms, allocs, resp) =
            measure(|| engine.search_semantic(sem_query, 2000).expect("warm sem"));
        assert!(!resp.items.is_empty());
        warm_sem_ms.push(ms);
        warm_sem_allocs.push(allocs);
    }

    cold_ask_ms.sort_by(|a, b| a.total_cmp(b));
    warm_ask_ms.sort_by(|a, b| a.total_cmp(b));
    warm_sem_ms.sort_by(|a, b| a.total_cmp(b));
    cold_ask_allocs.sort_unstable();
    warm_ask_allocs.sort_unstable();
    warm_sem_allocs.sort_unstable();

    println!("=== BENCHMARK (1,000 files, 10,000 symbols) ===");
    println!(
        "cold_ask:        p50={:.2} ms  p95={:.2} ms  median_allocs={}",
        percentile(&cold_ask_ms, 0.50),
        percentile(&cold_ask_ms, 0.95),
        cold_ask_allocs[cold_ask_allocs.len() / 2]
    );
    println!(
        "warm_ask:        p50={:.2} ms  p95={:.2} ms  median_allocs={}",
        percentile(&warm_ask_ms, 0.50),
        percentile(&warm_ask_ms, 0.95),
        warm_ask_allocs[warm_ask_allocs.len() / 2]
    );
    println!(
        "warm_semantic:   p50={:.2} ms  p95={:.2} ms  median_allocs={}",
        percentile(&warm_sem_ms, 0.50),
        percentile(&warm_sem_ms, 0.95),
        warm_sem_allocs[warm_sem_allocs.len() / 2]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
