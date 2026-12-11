//! Before-and-after benchmark for stacked worktree MCP calls (`impact` and `trace`).
//!
//! Run:
//! ```text
//! cargo run --release --example stacked_mcp_bench -p devmap-serve
//! ```
//!
//! Measures 25 consecutive `devmap_impact` and `devmap_trace` calls on a stacked
//! worktree with both clean and dirty deltas, comparing:
//! * **uncached (pre-fix baseline)** — a fresh `StoreSlot` per call, forcing a
//!   full `StackedStore` reopen (`base.sqlite`, `delta.sqlite`, `WorktreeOverlay`,
//!   and `merge_generation_edges`) on every call, as happened before `StoreSlot`
//!   cached `Arc<StackedStore>`.
//! * **cached (post-fix steady-state)** — reusing one `Arc<StoreSlot>` across all
//!   25 calls after a single cold open.
//!
//! Reports p50, p95, `base.sqlite` open counts, `merge_generation_edges` counts,
//! and RSS delta (KiB on Linux).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use devmap_query::stacked::{
    base_open_count, merge_edges_count, provision_stacked_worktree, StackedStore,
};
use devmap_serve::mcp::{handle_line, StoreSlot};
use serde_json::{json, Value};

const SAMPLES: usize = 25;
const MODULE_COUNT: usize = 120;
const FNS_PER_MODULE: usize = 16;

struct RowStats {
    label: String,
    samples: Vec<Duration>,
    base_opens: u64,
    edge_merges: u64,
    rss_delta_kib: Option<i64>,
}

impl RowStats {
    fn quantile(&self, q: f64) -> Duration {
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
        sorted[idx]
    }

    fn report(&self) -> String {
        let rss = match self.rss_delta_kib {
            Some(delta) => format!("{delta:+7} KiB"),
            None => "        N/A".to_string(),
        };
        format!(
            "{:<34} n={:<2}  p50={:>9.3?}  p95={:>9.3?}  opens={:<3}  merges={:<3}  rss_delta={}",
            self.label,
            self.samples.len(),
            self.quantile(0.50),
            self.quantile(0.95),
            self.base_opens,
            self.edge_merges,
            rss,
        )
    }
}

fn current_rss_kib() -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kib = rest.split_whitespace().next()?.parse::<i64>().ok()?;
                return Some(kib);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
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
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn build_fixture() -> anyhow::Result<(PathBuf, PathBuf, PathBuf)> {
    let root = std::env::temp_dir().join(format!(
        "devmap-stacked-bench-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    ));
    let anchor = root.join("anchor");
    let worktree = root.join("lane-wt");
    std::fs::create_dir_all(anchor.join("src"))?;
    git(&anchor, &["init", "-q", "-b", "main"]);

    let mut rel_files = Vec::with_capacity(MODULE_COUNT + 1);
    std::fs::write(
        anchor.join("src/core.rs"),
        "pub fn hot_sink(x: i32) -> i32 { x + 1 }\npub fn mid_hop(x: i32) -> i32 { hot_sink(x) }\n",
    )?;
    rel_files.push("src/core.rs".to_string());

    for m in 0..MODULE_COUNT {
        let rel = format!("src/mod_{m:03}.rs");
        let mut src = String::new();
        for f in 0..FNS_PER_MODULE {
            let fn_name = format!("m{m:03}_fn_{f:02}");
            let callee = if f == 0 {
                "mid_hop(x)".to_string()
            } else {
                format!("m{m:03}_fn_{:02}(x)", f - 1)
            };
            src.push_str(&format!(
                "pub fn {fn_name}(x: i32) -> i32 {{ crate::core::hot_sink(x) + {callee} }}\n"
            ));
        }
        std::fs::write(anchor.join(&rel), src)?;
        rel_files.push(rel);
    }

    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "bench fixture"]);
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
    std::fs::create_dir_all(anchor_db.parent().unwrap())?;
    let store = devmap_store::Store::open(&anchor_db)?;
    store.bind_repo_root(&anchor.canonicalize()?)?;
    let extractions: Vec<_> = rel_files
        .iter()
        .map(|rel| {
            let src = std::fs::read_to_string(anchor.join(rel)).unwrap();
            devmap_extract::extract_file(rel, &src)
        })
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions)?;
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store.save_generation_with_metadata(
        &extractions,
        &resolution,
        &analysis,
        devmap_store::GenerationWriteOpts::default(),
        &head,
    )?;
    let _ = store.write_latest_csr_sidecar()?;
    let status = store.status("bench")?;
    println!(
        "fixture: modules={} nodes={} edges={}",
        MODULE_COUNT, status.node_count, status.edge_count
    );
    drop(store);

    provision_stacked_worktree(&anchor, &worktree)?;
    Ok((
        root.canonicalize()?,
        anchor.canonicalize()?,
        worktree.canonicalize()?,
    ))
}

fn sync_dirty_delta(worktree: &Path) -> anyhow::Result<()> {
    let mut stacked = StackedStore::open(worktree)?;
    for m in 0..5 {
        let rel = format!("src/mod_{m:03}.rs");
        let mut src = std::fs::read_to_string(worktree.join(&rel))?;
        src.push_str(&format!(
            "pub fn dirty_caller_{m}(x: i32) -> i32 {{ crate::core::hot_sink(x) }}\n"
        ));
        std::fs::write(worktree.join(&rel), src)?;
        stacked.sync_file_from_disk(&rel)?;
    }
    let victim = "src/mod_099.rs";
    std::fs::remove_file(worktree.join(victim))?;
    stacked.record_deleted_file(victim)?;
    Ok(())
}

fn assert_ok(label: &str, response: &Value) {
    assert_eq!(
        response["result"]["isError"],
        json!(false),
        "{label} returned error: {response}"
    );
}

fn measure_uncached(
    runtime: &tokio::runtime::Runtime,
    anchor: &Path,
    worktree: &Path,
    label: &str,
    frame: &str,
) -> RowStats {
    let rss_before = current_rss_kib();
    let opens_before = base_open_count();
    let merges_before = merge_edges_count();
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        // Fresh StoreSlot per call reproduces pre-fix per-call StackedStore open+drop.
        let slot = Arc::new(StoreSlot::resolving(
            None,
            worktree.to_path_buf(),
            Some(anchor.to_path_buf()),
        ));
        let started = Instant::now();
        let resp = runtime
            .block_on(handle_line(&slot, frame))
            .expect("response");
        samples.push(started.elapsed());
        assert_ok(label, &resp);
    }
    RowStats {
        label: label.to_string(),
        samples,
        base_opens: base_open_count() - opens_before,
        edge_merges: merge_edges_count() - merges_before,
        rss_delta_kib: rss_before.and_then(|b| current_rss_kib().map(|a| a - b)),
    }
}

fn measure_cached(
    runtime: &tokio::runtime::Runtime,
    slot: &Arc<StoreSlot>,
    label: &str,
    frame: &str,
) -> RowStats {
    // One warm-up call to populate the cache and warm base.edge_index + merged_edges.
    let warm = runtime
        .block_on(handle_line(slot, frame))
        .expect("warmup response");
    assert_ok(label, &warm);

    let rss_before = current_rss_kib();
    let opens_before = base_open_count();
    let merges_before = merge_edges_count();
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let started = Instant::now();
        let resp = runtime
            .block_on(handle_line(slot, frame))
            .expect("response");
        samples.push(started.elapsed());
        assert_ok(label, &resp);
    }
    let row = RowStats {
        label: label.to_string(),
        samples,
        base_opens: base_open_count() - opens_before,
        edge_merges: merge_edges_count() - merges_before,
        rss_delta_kib: rss_before.and_then(|b| current_rss_kib().map(|a| a - b)),
    };
    assert_eq!(
        row.base_opens, 0,
        "{label}: cached steady-state must perform zero base.sqlite opens"
    );
    assert_eq!(
        row.edge_merges, 0,
        "{label}: cached steady-state must perform zero merge_generation_edges rebuilds"
    );
    row
}

fn cleanup(root: &Path) {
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

fn main() -> anyhow::Result<()> {
    let (root, anchor, worktree) = build_fixture()?;
    let runtime = tokio::runtime::Runtime::new()?;
    let repo = worktree.display().to_string();

    let impact_frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "devmap_impact", "arguments": {"repo_path": repo, "target": "hot_sink"}}
    })
    .to_string();
    let trace_frame = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": "devmap_trace", "arguments": {"repo_path": repo, "from": "m000_fn_05", "to": "hot_sink"}}
    })
    .to_string();

    let mut rows = Vec::new();

    // Clean delta (no delta.sqlite)
    rows.push(measure_uncached(
        &runtime,
        &anchor,
        &worktree,
        "uncached clean impact",
        &impact_frame,
    ));
    let clean_slot = Arc::new(StoreSlot::resolving(
        None,
        worktree.clone(),
        Some(anchor.clone()),
    ));
    rows.push(measure_cached(
        &runtime,
        &clean_slot,
        "cached   clean impact",
        &impact_frame,
    ));
    rows.push(measure_uncached(
        &runtime,
        &anchor,
        &worktree,
        "uncached clean trace",
        &trace_frame,
    ));
    rows.push(measure_cached(
        &runtime,
        &clean_slot,
        "cached   clean trace",
        &trace_frame,
    ));
    drop(clean_slot);

    // Dirty delta (5 modified files + 1 tombstoned file)
    sync_dirty_delta(&worktree)?;
    rows.push(measure_uncached(
        &runtime,
        &anchor,
        &worktree,
        "uncached dirty impact",
        &impact_frame,
    ));
    let dirty_slot = Arc::new(StoreSlot::resolving(
        None,
        worktree.clone(),
        Some(anchor.clone()),
    ));
    rows.push(measure_cached(
        &runtime,
        &dirty_slot,
        "cached   dirty impact",
        &impact_frame,
    ));
    rows.push(measure_uncached(
        &runtime,
        &anchor,
        &worktree,
        "uncached dirty trace",
        &trace_frame,
    ));
    rows.push(measure_cached(
        &runtime,
        &dirty_slot,
        "cached   dirty trace",
        &trace_frame,
    ));
    drop(dirty_slot);

    println!("{:-<108}", "");
    for row in &rows {
        println!("{}", row.report());
    }
    println!("{:-<108}", "");

    cleanup(&root);
    Ok(())
}
