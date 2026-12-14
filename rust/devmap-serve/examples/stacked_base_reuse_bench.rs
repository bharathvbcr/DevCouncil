//! Before-and-after benchmark measuring p50/p95 latency and RSS over 25
//! consecutive `devmap_impact` and `devmap_trace` calls on clean and dirty
//! stacked worktrees.
//!
//! Compares:
//! - **Baseline (pre-fix)**: per-call `open_lane_for_call(worktree)` which
//!   opens a fresh `base.sqlite` connection and reloads `GenerationEdges` on
//!   every call.
//! - **Post-fix (StoreLru base reuse)**: per-call `open_lane_for_call_with_base`
//!   reusing the `StoreLru`-cached `Arc<Store>` base handle, plus an end-to-end
//!   `StoreSlot` + `handle_line` MCP verification pass.
//!
//! Usage:
//! ```text
//! cargo run --release --locked -p devmap-serve --example stacked_base_reuse_bench -- [--modules 80] [--calls 25]
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use devmap_serve::mcp::{handle_line, StoreSlot};
use devmap_serve::repo_scope::{
    evict_lane_for_call, open_lane_for_call, open_lane_for_call_with_base, open_mcp_store,
    MCP_READER_MEMORY,
};
use serde_json::json;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-stacked-bench-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Bench",
            "-c",
            "user.email=bench@example.invalid",
        ])
        .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn remove_tree(root: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fn unlock(path: &Path) {
            let Ok(meta) = std::fs::symlink_metadata(path) else {
                return;
            };
            if meta.is_symlink() {
                return;
            }
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
            if meta.is_dir() {
                if let Ok(entries) = std::fs::read_dir(path) {
                    for entry in entries.flatten() {
                        unlock(&entry.path());
                    }
                }
            }
        }
        unlock(root);
    }
    let _ = std::fs::remove_dir_all(root);
}

fn current_rss_mib() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(kib) = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<f64>().ok())
                    {
                        return kib / 1024.0;
                    }
                }
            }
        }
    }
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok();
    out.and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<f64>()
            .ok()
            .map(|kib| kib / 1024.0)
    })
    .unwrap_or(0.0)
}

fn percentile_ms(samples: &[Duration], pct: f64) -> f64 {
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(|a, b| a.total_cmp(b));
    let idx = (((ms.len().saturating_sub(1)) as f64) * pct).round() as usize;
    ms[idx.min(ms.len() - 1)]
}

struct Stats {
    p50_ms: f64,
    p95_ms: f64,
    mean_ms: f64,
    rss_before_mib: f64,
    rss_after_mib: f64,
}

fn summarize(samples: &[Duration], rss_before_mib: f64, rss_after_mib: f64) -> Stats {
    let sum: f64 = samples.iter().map(|d| d.as_secs_f64() * 1000.0).sum();
    Stats {
        p50_ms: percentile_ms(samples, 0.50),
        p95_ms: percentile_ms(samples, 0.95),
        mean_ms: sum / samples.len().max(1) as f64,
        rss_before_mib,
        rss_after_mib,
    }
}

/// Build a synthetic Rust repository with `modules` files and ~25 functions/file
/// calling each other across modules to produce a substantial edge graph.
fn build_fixture(modules: usize) -> (PathBuf, PathBuf, PathBuf, usize) {
    let root = scratch("fixture");
    let anchor = root.join("anchor");
    let worktree = root.join("lane-wt");
    std::fs::create_dir_all(anchor.join("src")).unwrap();
    git(&anchor, &["init", "-q", "-b", "main"]);

    let mut file_paths = Vec::with_capacity(modules + 1);
    let hub_path = "src/hub.rs".to_string();
    std::fs::write(
        anchor.join(&hub_path),
        "pub fn hub_target() -> i32 { 42 }\n\
         pub fn hub_entry() -> i32 { hub_target() }\n",
    )
    .unwrap();
    file_paths.push(hub_path);

    let fns_per_module = 25usize;
    for m in 0..modules {
        let rel = format!("src/mod_{m:03}.rs");
        let mut src = String::with_capacity(4096);
        for f in 0..fns_per_module {
            if f == 0 {
                src.push_str(&format!(
                    "pub fn m{m}_f0() -> i32 {{ hub_target() + m{prev}_f0() }}\n",
                    prev = if m == 0 { 0 } else { m - 1 }
                ));
            } else {
                src.push_str(&format!(
                    "pub fn m{m}_f{f}() -> i32 {{ m{m}_f{prev}() + hub_target() }}\n",
                    prev = f - 1
                ));
            }
        }
        std::fs::write(anchor.join(&rel), src).unwrap();
        file_paths.push(rel);
    }

    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "seed synthetic graph"]);
    git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            worktree.to_str().unwrap(),
        ],
    );
    let head = git(&anchor, &["rev-parse", "HEAD"]);

    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    let edge_count = {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let extractions: Vec<_> = file_paths
            .iter()
            .map(|rel| {
                let src = std::fs::read_to_string(anchor.join(rel)).unwrap();
                devmap_extract::extract_file(rel, &src)
            })
            .collect();
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        store
            .save_generation_with_metadata(
                &extractions,
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
        let _ = store.write_latest_csr_sidecar().unwrap();
        store
            .status(&anchor_db.display().to_string())
            .unwrap()
            .edge_count as usize
    };
    devmap_query::stacked::provision_stacked_worktree(&anchor, &worktree).unwrap();
    (root, anchor, worktree, edge_count)
}

fn run_impact_arm(
    worktree: &Path,
    cached_base: Option<&Arc<devmap_store::Store>>,
    calls: usize,
) -> (Stats, usize) {
    let cancel = devmap_query::Cancel::new();
    let rss_before = current_rss_mib();
    let mut durations = Vec::with_capacity(calls);
    let mut reused_count = 0usize;
    let mut first_edges_ptr: Option<*const devmap_store::GenerationEdges> = None;

    for _ in 0..calls {
        let t0 = Instant::now();
        evict_lane_for_call(worktree);
        let stacked = match cached_base {
            Some(base) => open_lane_for_call_with_base(worktree, Some(Arc::clone(base)))
                .unwrap()
                .expect("leased"),
            None => open_lane_for_call(worktree).unwrap().expect("leased"),
        };
        if let Some(base) = cached_base {
            if Arc::ptr_eq(&stacked.base_store_arc(), base) {
                reused_count += 1;
            }
        }
        let engine = devmap_query::StoreQueryEngine::new(stacked.base_store())
            .with_stacked(Some(&stacked))
            .with_cancel(cancel.clone());
        let req = devmap_query::Request {
            query: "hub_target".to_string(),
            token_budget: 4000,
            min_confidence: 0.5,
            max_depth: 3,
        };
        let impact = engine.impact(req).unwrap();
        assert!(!impact.items.is_empty(), "impact must find callers");
        if let Some(base) = cached_base {
            let (_, edges) = base.generation_edges_with_id().unwrap().unwrap();
            let ptr = Arc::as_ptr(&edges);
            match first_edges_ptr {
                None => first_edges_ptr = Some(ptr),
                Some(prev) => assert_eq!(prev, ptr, "base edge_index must stay warm and identical"),
            }
        }
        durations.push(t0.elapsed());
    }
    let rss_after = current_rss_mib();
    (summarize(&durations, rss_before, rss_after), reused_count)
}

fn run_trace_arm(
    worktree: &Path,
    cached_base: Option<&Arc<devmap_store::Store>>,
    calls: usize,
    from_sym: &str,
) -> (Stats, usize) {
    let cancel = devmap_query::Cancel::new();
    let rss_before = current_rss_mib();
    let mut durations = Vec::with_capacity(calls);
    let mut reused_count = 0usize;

    for _ in 0..calls {
        let t0 = Instant::now();
        evict_lane_for_call(worktree);
        let stacked = match cached_base {
            Some(base) => open_lane_for_call_with_base(worktree, Some(Arc::clone(base)))
                .unwrap()
                .expect("leased"),
            None => open_lane_for_call(worktree).unwrap().expect("leased"),
        };
        if let Some(base) = cached_base {
            if Arc::ptr_eq(&stacked.base_store_arc(), base) {
                reused_count += 1;
            }
        }
        let engine = devmap_query::StoreQueryEngine::new(stacked.base_store())
            .with_stacked(Some(&stacked))
            .with_cancel(cancel.clone());
        let req = devmap_query::Request {
            query: from_sym.to_string(),
            token_budget: 4000,
            min_confidence: 0.5,
            max_depth: 6,
        };
        let trace = engine.trace(req).unwrap();
        assert!(!trace.items.is_empty(), "trace must find path");
        durations.push(t0.elapsed());
    }
    let rss_after = current_rss_mib();
    (summarize(&durations, rss_before, rss_after), reused_count)
}

fn print_row(label: &str, stats: &Stats, extra: &str) {
    println!(
        "{label:<34} p50={:>7.2}ms  p95={:>7.2}ms  mean={:>7.2}ms  rss={:>6.1}->{:>6.1} MiB  {extra}",
        stats.p50_ms, stats.p95_ms, stats.mean_ms, stats.rss_before_mib, stats.rss_after_mib
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut modules = 120usize;
    let mut calls = 25usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--modules" => {
                modules = args[i + 1].parse().expect("--modules");
                i += 2;
            }
            "--calls" => {
                calls = args[i + 1].parse().expect("--calls");
                i += 2;
            }
            other => panic!("unknown flag {other}"),
        }
    }

    let (root, anchor, worktree, edge_count) = build_fixture(modules);
    let trace_from = format!("m{}_f4", modules.saturating_sub(1));
    println!("Stacked base-reuse benchmark: modules={modules}, edges={edge_count}, calls={calls}");
    println!("{}", "-".repeat(104));

    let base_path = devmap_query::stacked::StackedStore::open(&worktree)
        .unwrap()
        .lease()
        .base_sqlite_path();
    let cached_base = Arc::new(open_mcp_store(&base_path).unwrap());
    assert_eq!(cached_base.memory_settings().unwrap(), MCP_READER_MEMORY);

    // Warm the cached_base edge_index once (first cold call).
    {
        let _ = cached_base.generation_edges_with_id().unwrap();
    }

    // --- Clean stacked worktree ---
    let (clean_impact_base, _) = run_impact_arm(&worktree, None, calls);
    let (clean_impact_reuse, reused_ci) = run_impact_arm(&worktree, Some(&cached_base), calls);
    let (clean_trace_base, _) = run_trace_arm(&worktree, None, calls, &trace_from);
    let (clean_trace_reuse, reused_ct) =
        run_trace_arm(&worktree, Some(&cached_base), calls, &trace_from);

    print_row(
        "clean impact  [baseline]",
        &clean_impact_base,
        "base_reused=0/25",
    );
    print_row(
        "clean impact  [post-fix]",
        &clean_impact_reuse,
        &format!(
            "base_reused={reused_ci}/{calls}  speedup={:.1}x",
            clean_impact_base.p50_ms / clean_impact_reuse.p50_ms.max(0.001)
        ),
    );
    print_row(
        "clean trace   [baseline]",
        &clean_trace_base,
        "base_reused=0/25",
    );
    print_row(
        "clean trace   [post-fix]",
        &clean_trace_reuse,
        &format!(
            "base_reused={reused_ct}/{calls}  speedup={:.1}x",
            clean_trace_base.p50_ms / clean_trace_reuse.p50_ms.max(0.001)
        ),
    );

    // --- Dirty stacked worktree (1 modified file synced into delta.sqlite) ---
    std::fs::write(
        worktree.join("src/mod_000.rs"),
        "pub fn m0_f0() -> i32 { hub_target() }\n\
         pub fn dirty_bench_caller() -> i32 { hub_target() }\n",
    )
    .unwrap();
    {
        let mut stacked = devmap_query::stacked::StackedStore::open(&worktree).unwrap();
        stacked.sync_file_from_disk("src/mod_000.rs").unwrap();
    }

    let (dirty_impact_base, _) = run_impact_arm(&worktree, None, calls);
    let (dirty_impact_reuse, reused_di) = run_impact_arm(&worktree, Some(&cached_base), calls);
    let (dirty_trace_base, _) = run_trace_arm(&worktree, None, calls, &trace_from);
    let (dirty_trace_reuse, reused_dt) =
        run_trace_arm(&worktree, Some(&cached_base), calls, &trace_from);

    print_row(
        "dirty impact  [baseline]",
        &dirty_impact_base,
        "base_reused=0/25",
    );
    print_row(
        "dirty impact  [post-fix]",
        &dirty_impact_reuse,
        &format!(
            "base_reused={reused_di}/{calls}  speedup={:.1}x",
            dirty_impact_base.p50_ms / dirty_impact_reuse.p50_ms.max(0.001)
        ),
    );
    print_row(
        "dirty trace   [baseline]",
        &dirty_trace_base,
        "base_reused=0/25",
    );
    print_row(
        "dirty trace   [post-fix]",
        &dirty_trace_reuse,
        &format!(
            "base_reused={reused_dt}/{calls}  speedup={:.1}x",
            dirty_trace_base.p50_ms / dirty_trace_reuse.p50_ms.max(0.001)
        ),
    );

    // --- End-to-end MCP handle_line verification over StoreSlot ---
    let slot = Arc::new(StoreSlot::resolving(
        None,
        worktree.clone(),
        Some(anchor.clone()),
    ));
    let repo = worktree.display().to_string();
    let (slot_base, _) = slot.open_for_call(Some(&repo)).unwrap();
    assert!(!slot_base.has_cached_edge_index());
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "devmap_impact", "arguments": {"repo_path": repo, "target": "hub_target"}}
    })
    .to_string();
    let rss_before = current_rss_mib();
    let mut mcp_durations = Vec::with_capacity(calls);
    for _ in 0..calls {
        let t0 = Instant::now();
        let resp = handle_line(&slot, &frame).await.expect("response");
        assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
        mcp_durations.push(t0.elapsed());
    }
    let rss_after = current_rss_mib();
    assert!(
        slot_base.has_cached_edge_index(),
        "MCP handle_line must warm StoreSlot's cached base.edge_index"
    );
    let mcp_stats = summarize(&mcp_durations[1..], rss_before, rss_after);
    print_row(
        "dirty MCP impact [StoreSlot warm]",
        &mcp_stats,
        "edge_index_warm=true",
    );

    remove_tree(&root);
}
