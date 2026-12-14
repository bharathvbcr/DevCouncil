//! Benchmark `StackedStore::sync_worktree` and 20 consecutive
//! `open_lane_for_call` dispatches at 50, 100, and 200 dirty files.
//!
//! Run with:
//! `cargo run --release --locked -p devmap-serve --example stacked_lane_bench`

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use devmap_extract::paths::store_path;
use devmap_query::stacked::{provision_stacked_worktree, StackedStore};
use devmap_serve::repo_scope::open_lane_for_call;
use devmap_store::Store;

fn run_git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("git must run");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn generate_rust_file(idx: usize, rev: usize) -> String {
    format!(
        "pub struct Service{idx} {{ pub rev: usize }}\n\
         impl Service{idx} {{\n\
             pub fn new() -> Self {{ Self {{ rev: {rev} }} }}\n\
             pub fn compute(&self, x: usize) -> usize {{ helper_{idx}(x + self.rev) }}\n\
             pub fn status(&self) -> &'static str {{ \"ok_{idx}_{rev}\" }}\n\
         }}\n\
         pub fn helper_{idx}(v: usize) -> usize {{ v.wrapping_mul(3).wrapping_add({rev}) }}\n"
    )
}

fn setup_repo_and_lane(tag: &str, total_files: usize) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "devmap-stacked-bench-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let anchor = root.join("anchor");
    let src = anchor.join("src");
    fs::create_dir_all(&src).unwrap();

    run_git(&anchor, &["init", "-b", "main"]);
    run_git(&anchor, &["config", "user.email", "bench@example.com"]);
    run_git(&anchor, &["config", "user.name", "Bench"]);

    for i in 0..total_files {
        fs::write(src.join(format!("mod_{i:03}.rs")), generate_rust_file(i, 0)).unwrap();
    }
    run_git(&anchor, &["add", "."]);
    run_git(&anchor, &["commit", "-m", "initial"]);

    // Index anchor into its devmap store.
    let db_path = store_path(&anchor);
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let store = Store::open(&db_path).unwrap();
    let anchor_canon = anchor.canonicalize().unwrap();
    store.bind_repo_root(&anchor_canon).unwrap();
    let mut extractions = Vec::with_capacity(total_files);
    for i in 0..total_files {
        let rel = format!("src/mod_{i:03}.rs");
        let content = fs::read_to_string(anchor.join(&rel)).unwrap();
        extractions.push(devmap_extract::extract_file(&rel, &content));
    }
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolved = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolved);
    let head_out = Command::new("git")
        .current_dir(&anchor)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head_out.status.success());
    let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    store
        .save_generation_with_metadata(
            &extractions,
            &resolved,
            &analysis,
            devmap_store::GenerationWriteOpts::default(),
            &head_sha,
        )
        .unwrap();
    drop(store);

    let lane = root.join("lane");
    run_git(
        &anchor,
        &[
            "worktree",
            "add",
            "-b",
            "bench-lane",
            lane.to_str().unwrap(),
        ],
    );
    provision_stacked_worktree(&anchor, &lane).unwrap();

    (root, lane)
}

fn bench_dirty_count(dirty_files: usize) {
    let total_files = dirty_files.max(200);
    let (root, lane) = setup_repo_and_lane(&format!("n{dirty_files}"), total_files);

    // Dirty `dirty_files` files in the worktree.
    for i in 0..dirty_files {
        let path = lane.join(format!("src/mod_{i:03}.rs"));
        fs::write(&path, generate_rust_file(i, 1)).unwrap();
    }

    let mut stacked = StackedStore::open(&lane).unwrap();
    let t_sync = Instant::now();
    let report = stacked.sync_worktree().unwrap();
    let sync_ms = t_sync.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(report.synced_files, dirty_files);
    assert!(
        report.rebased_to_standalone.is_none(),
        "must stay in stacked mode (threshold is 250)"
    );
    drop(stacked);

    // Measure 20 consecutive `open_lane_for_call` + stacked query dispatches.
    let mut call_times_ms = Vec::with_capacity(20);
    let t_total = Instant::now();
    for i in 0..20 {
        let t_call = Instant::now();
        let lane_handle = open_lane_for_call(&lane)
            .unwrap()
            .expect("lane must be leased");
        let stacked_ref: &StackedStore = &lane_handle;
        let _st = stacked_ref.status().unwrap();
        let query = format!("helper_{}", i % dirty_files);
        let hits = stacked_ref.search_symbols(&query, 10).unwrap();
        assert!(!hits.is_empty());
        call_times_ms.push(t_call.elapsed().as_secs_f64() * 1000.0);
    }
    let total_20_ms = t_total.elapsed().as_secs_f64() * 1000.0;
    let first_ms = call_times_ms[0];
    let rest_avg_ms = call_times_ms[1..].iter().sum::<f64>() / (call_times_ms.len() - 1) as f64;

    println!(
        "dirty={dirty_files:3} | sync_worktree={sync_ms:8.2} ms | \
         20x open_lane+dispatch={total_20_ms:8.2} ms | first={first_ms:7.2} ms | \
         calls_2_20_avg={rest_avg_ms:7.3} ms"
    );

    let _ = fs::remove_dir_all(&root);
}

fn main() {
    println!("=== stacked_lane_bench ===");
    for &n in &[50usize, 100, 200] {
        bench_dirty_count(n);
    }
}
