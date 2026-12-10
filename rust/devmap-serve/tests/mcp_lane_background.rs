#![cfg(unix)]

//! Integration tests for background lane graph & watcher management in `devmap-serve`.
//!
//! Verifies:
//! 1. Warm MCP calls read `Arc<LaneSnapshot>` with zero synchronous `git status`,
//!    `git diff`, or `merge_generation_edges` stalls.
//! 2. Editing a file and syncing `delta.sqlite` (`devmap seed --sync-delta`)
//!    triggers an asynchronous background snapshot swap observed by subsequent
//!    MCP queries.
//! 3. Unsynced dirty worktree edits are tracked asynchronously while `.gitignore`
//!    build artifacts do not trigger background git reconciliations.
//! 4. Simulated watcher registration failure (`inotify` exhaustion) and watcher
//!    queue overflow fall back cleanly to synchronous stat-gated refresh without
//!    returning false "complete" freshness verdicts.
//! 5. Idle worktree watchers shut down and release watch counts after
//!    `STORE_IDLE_TTL` or when `stack_lease.json` is retired.
//! 6. Concurrent MCP requests and `sync_worktree` writes publish snapshots
//!    race-free.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use devmap_serve::lane_manager::{LaneManager, LaneManagerConfig, WatcherHealth};
use devmap_serve::mcp::{handle_line, StoreSlot};
use devmap_serve::repo_scope::{Clock, STORE_IDLE_TTL};
use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-lane-bg-{name}-{}-{}",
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
        .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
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

struct LaneFixture {
    root: PathBuf,
    anchor: PathBuf,
    worktree: PathBuf,
}

impl Drop for LaneFixture {
    fn drop(&mut self) {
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
        unlock(&self.root);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn setup_lane(name: &str, with_gitignore: bool) -> LaneFixture {
    let root = scratch(name);
    let anchor = root.join("anchor");
    let worktree = root.join("lane-wt");
    std::fs::create_dir_all(&anchor).unwrap();
    git(&anchor, &["init", "-q", "-b", "main"]);
    if with_gitignore {
        std::fs::write(anchor.join(".gitignore"), "ignored_build/\n*.tmp\n").unwrap();
    }
    std::fs::write(
        anchor.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn base_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "init"]);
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
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let src = std::fs::read_to_string(anchor.join("lib.rs")).unwrap();
        let extractions = vec![devmap_extract::extract_file("lib.rs", &src)];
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
    }
    devmap_query::stacked::provision_stacked_worktree(&anchor, &worktree).unwrap();

    // Sync an initial delta edit so `merged_edges` is exercised.
    std::fs::write(
        worktree.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn delta_caller_v1() -> i32 { shared_target() }\n",
    )
    .unwrap();
    {
        let mut stacked = devmap_query::stacked::StackedStore::open(&worktree).unwrap();
        stacked.sync_worktree().unwrap();
    }

    LaneFixture {
        root,
        anchor,
        worktree,
    }
}

async fn call(slot: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    });
    handle_line(slot, &frame.to_string())
        .await
        .expect("a response frame")
}

fn structured(response: &Value) -> &Value {
    assert_eq!(response["result"]["isError"], json!(false), "{response}");
    &response["result"]["structuredContent"]
}

async fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    pred()
}

#[tokio::test]
async fn warm_mcp_calls_serve_cached_snapshot_with_zero_sync_git_or_edge_merge() {
    let lane = setup_lane("warm-zero-stall", false);
    let slot = Arc::new(StoreSlot::resolving(
        None,
        lane.worktree.clone(),
        Some(lane.anchor.clone()),
    ));
    let repo = lane.worktree.display().to_string();

    // Cold call warms the lane snapshot and registers the background watcher.
    let first = call(
        &slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;
    assert_eq!(first["result"]["isError"], json!(false), "{first}");

    let lm = slot.lane_manager();
    let managed = lm
        .get_lane(&lane.worktree)
        .expect("lane must be registered after first call");
    assert_eq!(managed.watcher_health(), WatcherHealth::Healthy);

    let before = lm.stats();
    assert_eq!(before.cold_opens, 1);

    // Run 5 warm MCP queries of different kinds.
    for (tool, args) in [
        (
            "devmap_impact",
            json!({ "repo_path": repo, "target": "shared_target" }),
        ),
        (
            "devmap_search",
            json!({ "repo_path": repo, "query": "delta_caller_v1" }),
        ),
        (
            "devmap_neighbors",
            json!({ "repo_path": repo, "targets": ["shared_target"] }),
        ),
        (
            "devmap_skeleton",
            json!({ "repo_path": repo, "file": "lib.rs" }),
        ),
        (
            "devmap_impact",
            json!({ "repo_path": repo, "target": "shared_target" }),
        ),
    ] {
        let resp = call(&slot, tool, args).await;
        assert_eq!(resp["result"]["isError"], json!(false), "{tool}: {resp}");
    }

    let after = lm.stats();
    assert_eq!(
        after.snapshot_hits,
        before.snapshot_hits + 5,
        "every warm call must hit the cached Arc<LaneSnapshot>"
    );
    assert_eq!(
        after.sync_freshness_checks, before.sync_freshness_checks,
        "warm calls must not spawn synchronous git status/diff"
    );
    assert_eq!(
        after.sync_delta_reloads, before.sync_delta_reloads,
        "warm calls must not synchronously reload delta or rebuild merged_edges"
    );
    assert_eq!(after.cold_opens, 1);
}

#[tokio::test]
async fn background_delta_refresh_swaps_snapshot_before_next_mcp_query() {
    let lane = setup_lane("bg-delta-swap", false);
    let slot = Arc::new(StoreSlot::resolving(
        None,
        lane.worktree.clone(),
        Some(lane.anchor.clone()),
    ));
    let repo = lane.worktree.display().to_string();

    // Warm the lane.
    let first = call(
        &slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;
    assert_eq!(first["result"]["isError"], json!(false), "{first}");

    let lm = slot.lane_manager();
    let managed = lm.get_lane(&lane.worktree).expect("managed lane");
    let rev_before = managed.delta_revision();
    let bg_reloads_before = lm.stats().bg_delta_reloads;

    // Simulate an edit followed by `devmap seed --sync-delta` (`sync_worktree`).
    std::fs::write(
        lane.worktree.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn bg_swapped_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    {
        let mut stacked = devmap_query::stacked::StackedStore::open(&lane.worktree).unwrap();
        stacked.sync_worktree().unwrap();
    }

    // Without making any MCP call, the background watcher must detect the
    // `delta.sqlite` change, rebuild `merged_edges`, and swap the snapshot.
    let swapped = wait_until(Duration::from_secs(5), || {
        managed.delta_revision() > rev_before && lm.stats().bg_delta_reloads > bg_reloads_before
    })
    .await;
    assert!(
        swapped,
        "expected background delta refresh to swap snapshot (rev={}, stats={:?})",
        managed.delta_revision(),
        lm.stats()
    );

    let stats_before_query = lm.stats();
    let impact = call(
        &slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;
    let body = structured(&impact).to_string();
    assert!(
        body.contains("bg_swapped_caller"),
        "MCP query must observe the background-swapped snapshot: {body}"
    );
    assert!(
        !body.contains("delta_caller_v1"),
        "old delta caller must be replaced: {body}"
    );

    let stats_after_query = lm.stats();
    assert_eq!(
        stats_after_query.snapshot_hits,
        stats_before_query.snapshot_hits + 1
    );
    assert_eq!(
        stats_after_query.sync_delta_reloads, stats_before_query.sync_delta_reloads,
        "query must not reload delta synchronously after background swap"
    );
    assert_eq!(
        stats_after_query.sync_freshness_checks, stats_before_query.sync_freshness_checks,
        "query must not run synchronous git status after background swap"
    );
}

#[tokio::test]
async fn dirty_unsynced_edit_tracked_in_background_and_gitignored_artifacts_ignored() {
    let lane = setup_lane("dirty-and-gitignore", true);
    let slot = Arc::new(StoreSlot::resolving(
        None,
        lane.worktree.clone(),
        Some(lane.anchor.clone()),
    ));
    let repo = lane.worktree.display().to_string();

    // Warm the lane.
    let _ = call(
        &slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;

    let lm = slot.lane_manager();
    let reconciles_before = lm.stats().bg_freshness_reconciles;

    // Write gitignored build artifacts; these must NOT trigger background git reconciliations.
    std::fs::create_dir_all(lane.worktree.join("ignored_build")).unwrap();
    std::fs::write(
        lane.worktree.join("ignored_build/generated.rs"),
        "pub fn noise() {}\n",
    )
    .unwrap();
    std::fs::write(lane.worktree.join("scratch.tmp"), "temp").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        lm.stats().bg_freshness_reconciles,
        reconciles_before,
        "gitignored build artifacts must not trigger background git reconciliations"
    );

    // Now write a real indexable source file without syncing delta.sqlite.
    std::fs::write(
        lane.worktree.join("unsynced_extra.rs"),
        "pub fn unsynced_helper() -> i32 { 7 }\n",
    )
    .unwrap();

    let reconciled = wait_until(Duration::from_secs(5), || {
        lm.stats().bg_freshness_reconciles > reconciles_before
    })
    .await;
    assert!(
        reconciled,
        "background freshness tracker must reconcile after indexable source edit"
    );

    let sync_checks_before = lm.stats().sync_freshness_checks;
    let impact = call(
        &slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;
    let incomplete = structured(&impact)["walk_incomplete"]
        .as_str()
        .unwrap_or_default();
    assert!(
        incomplete.contains("unsynced_extra.rs"),
        "cached background verdict must report unsynced_extra.rs: {impact}"
    );
    assert_eq!(
        lm.stats().sync_freshness_checks,
        sync_checks_before,
        "attach_incompleteness must read cached verdict without spawning synchronous git status"
    );
}

#[tokio::test]
async fn watcher_failure_and_overflow_fall_back_without_false_complete_verdict() {
    // Part A: Simulated inotify / watcher registration failure.
    {
        let lane = setup_lane("watcher-fail", false);
        let lm = Arc::new(LaneManager::with_config(LaneManagerConfig {
            force_watcher_failure: true,
            ..LaneManagerConfig::default()
        }));
        let slot = Arc::new(
            StoreSlot::resolving(None, lane.worktree.clone(), Some(lane.anchor.clone()))
                .with_lane_manager(Arc::clone(&lm)),
        );
        let repo = lane.worktree.display().to_string();

        let first = call(
            &slot,
            "devmap_impact",
            json!({ "repo_path": repo, "target": "shared_target" }),
        )
        .await;
        assert_eq!(first["result"]["isError"], json!(false), "{first}");
        assert_eq!(lm.stats().watcher_fallbacks, 1);
        assert!(matches!(
            lm.get_lane(&lane.worktree).unwrap().watcher_health(),
            WatcherHealth::Degraded(_)
        ));

        // Edit a file without syncing: degraded fallback must NOT claim complete.
        std::fs::write(
            lane.worktree.join("dirty_degraded.rs"),
            "pub fn degraded_only() -> i32 { 2 }\n",
        )
        .unwrap();
        let sync_before = lm.stats().sync_freshness_checks;
        let second = call(
            &slot,
            "devmap_impact",
            json!({ "repo_path": repo, "target": "shared_target" }),
        )
        .await;
        let incomplete = structured(&second)["walk_incomplete"]
            .as_str()
            .unwrap_or_default();
        assert!(
            incomplete.contains("dirty_degraded.rs"),
            "degraded watcher must fall back synchronously and report dirty_degraded.rs: {second}"
        );
        assert!(
            lm.stats().sync_freshness_checks > sync_before,
            "degraded lane must run synchronous freshness fallback"
        );
    }

    // Part B: Simulated watcher queue overflow.
    {
        let lane = setup_lane("watcher-overflow", false);
        let slot = Arc::new(StoreSlot::resolving(
            None,
            lane.worktree.clone(),
            Some(lane.anchor.clone()),
        ));
        let repo = lane.worktree.display().to_string();

        let _ = call(
            &slot,
            "devmap_impact",
            json!({ "repo_path": repo, "target": "shared_target" }),
        )
        .await;
        let lm = slot.lane_manager();
        assert_eq!(
            lm.get_lane(&lane.worktree).unwrap().watcher_health(),
            WatcherHealth::Healthy
        );

        std::fs::write(
            lane.worktree.join("overflow_dirty.rs"),
            "pub fn overflow_fn() -> i32 { 3 }\n",
        )
        .unwrap();
        assert!(lm.simulate_overflow_for(&lane.worktree));
        assert!(lm.stats().watcher_overflows >= 1);

        let resp = call(
            &slot,
            "devmap_impact",
            json!({ "repo_path": repo, "target": "shared_target" }),
        )
        .await;
        let incomplete = structured(&resp)["walk_incomplete"]
            .as_str()
            .unwrap_or_default();
        assert!(
            incomplete.contains("overflow_dirty.rs"),
            "overflowed watcher must not return a false complete verdict: {resp}"
        );

        // Once reconciled, watcher health recovers to Healthy.
        let recovered = wait_until(Duration::from_secs(5), || {
            lm.get_lane(&lane.worktree)
                .is_some_and(|l| l.watcher_health() == WatcherHealth::Healthy)
        })
        .await;
        assert!(recovered, "overflowed lane should recover to Healthy");
    }
}

#[tokio::test]
async fn idle_ttl_and_lease_retirement_tear_down_watchers_and_release_handles() {
    // Part A: Idle TTL eviction using a manual clock.
    {
        let lane = setup_lane("idle-ttl", false);
        let base = Instant::now();
        let offset_ms = Arc::new(AtomicU64::new(0));
        let reader = Arc::clone(&offset_ms);
        let clock: Clock =
            Arc::new(move || base + Duration::from_millis(reader.load(Ordering::SeqCst)));

        let lm = Arc::new(LaneManager::with_config(LaneManagerConfig {
            clock,
            ..LaneManagerConfig::default()
        }));
        let slot = Arc::new(
            StoreSlot::resolving(None, lane.worktree.clone(), Some(lane.anchor.clone()))
                .with_lane_manager(Arc::clone(&lm)),
        );
        let repo = lane.worktree.display().to_string();

        let _ = call(
            &slot,
            "devmap_impact",
            json!({ "repo_path": repo, "target": "shared_target" }),
        )
        .await;
        assert_eq!(lm.stats().active_lanes, 1);
        assert!(lm.stats().active_watches > 0);

        // Just before STORE_IDLE_TTL: still retained.
        offset_ms.fetch_add((STORE_IDLE_TTL.as_millis() as u64) - 1, Ordering::SeqCst);
        assert!(lm.evict_idle().is_empty());
        assert_eq!(lm.stats().active_lanes, 1);

        // At STORE_IDLE_TTL: evicted and watches released on drop.
        offset_ms.fetch_add(1, Ordering::SeqCst);
        let evicted = lm.evict_idle();
        assert_eq!(evicted.len(), 1);
        drop(evicted);
        assert_eq!(lm.stats().active_lanes, 0);
        assert_eq!(
            lm.stats().active_watches,
            0,
            "dropping evicted lane must release all OS watch counts"
        );
    }

    // Part B: Retiring `stack_lease.json` tears down the lane automatically.
    {
        let lane = setup_lane("lease-retire", false);
        let slot = Arc::new(StoreSlot::resolving(
            None,
            lane.worktree.clone(),
            Some(lane.anchor.clone()),
        ));
        let repo = lane.worktree.display().to_string();

        let _ = call(
            &slot,
            "devmap_impact",
            json!({ "repo_path": repo, "target": "shared_target" }),
        )
        .await;
        let lm = slot.lane_manager();
        assert_eq!(lm.stats().active_lanes, 1);
        assert!(lm.stats().active_watches > 0);

        std::fs::remove_file(devmap_extract::paths::stack_lease_path(&lane.worktree)).unwrap();

        let retired = wait_until(Duration::from_secs(5), || {
            lm.stats().active_lanes == 0 && lm.stats().active_watches == 0
        })
        .await;
        assert!(
            retired,
            "removing stack_lease.json must tear down the background lane watcher (stats={:?})",
            lm.stats()
        );
    }
}

#[tokio::test]
async fn concurrent_mcp_queries_and_delta_syncs_publish_snapshots_race_free() {
    let lane = setup_lane("concurrent-publish", false);
    let slot = Arc::new(StoreSlot::resolving(
        None,
        lane.worktree.clone(),
        Some(lane.anchor.clone()),
    ));
    let repo = lane.worktree.display().to_string();

    // Warm the lane first.
    let _ = call(
        &slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;

    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for worker in 0..6 {
        let slot = Arc::clone(&slot);
        let repo = repo.clone();
        let done = Arc::clone(&done);
        readers.push(tokio::spawn(async move {
            let mut count = 0usize;
            while !done.load(Ordering::Acquire) || count < 10 {
                let resp = if (count + worker).is_multiple_of(2) {
                    call(
                        &slot,
                        "devmap_impact",
                        json!({ "repo_path": repo, "target": "shared_target" }),
                    )
                    .await
                } else {
                    call(
                        &slot,
                        "devmap_search",
                        json!({ "repo_path": repo, "query": "shared_target" }),
                    )
                    .await
                };
                assert_eq!(
                    resp["result"]["isError"],
                    json!(false),
                    "worker {worker} iter {count} failed: {resp}"
                );
                count += 1;
                if count >= 40 {
                    break;
                }
            }
            count
        }));
    }

    // Concurrently write and sync delta.sqlite 8 times.
    let wt = lane.worktree.clone();
    let writer = tokio::task::spawn_blocking(move || {
        for i in 1..=8 {
            std::fs::write(
                wt.join("lib.rs"),
                format!(
                    "pub fn shared_target() -> i32 {{ 1 }}\npub fn concurrent_caller_{i}() -> i32 {{ shared_target() }}\n"
                ),
            )
            .unwrap();
            let mut stacked = devmap_query::stacked::StackedStore::open(&wt).unwrap();
            stacked.sync_worktree().unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
    });

    writer.await.unwrap();
    done.store(true, Ordering::Release);
    for handle in readers {
        assert!(handle.await.unwrap() >= 10);
    }

    // Final query must observe the final synced caller.
    let final_impact = call(
        &slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;
    let body = structured(&final_impact).to_string();
    assert!(
        body.contains("concurrent_caller_8"),
        "final query must observe concurrent_caller_8: {body}"
    );
}

#[tokio::test]
async fn devmap_status_runs_synchronous_reconciliation_barrier_and_caps_enforce_bounds() {
    // 1. `devmap_status` runs a synchronous reconciliation barrier so status output stays authoritative.
    let lane = setup_lane("status-barrier", false);
    let slot = Arc::new(StoreSlot::resolving(
        None,
        lane.worktree.clone(),
        Some(lane.anchor.clone()),
    ));
    let repo = lane.worktree.display().to_string();

    let _ = call(
        &slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;
    let lm = slot.lane_manager();
    let sync_before = lm.stats().sync_freshness_checks;

    let status = call(&slot, "devmap_status", json!({ "repo_path": repo })).await;
    assert_eq!(structured(&status)["stacked"]["dirty_files"], json!(1));
    assert!(
        lm.stats().sync_freshness_checks > sync_before,
        "devmap_status must execute a synchronous reconciliation barrier"
    );

    // 2. Global watch budget cap degrades cleanly rather than exceeding bounded watcher limits.
    let capped_lm = Arc::new(LaneManager::with_config(LaneManagerConfig {
        max_watches_per_lane: 1,
        max_total_watches: 1,
        ..LaneManagerConfig::default()
    }));
    let capped_slot = Arc::new(
        StoreSlot::resolving(None, lane.worktree.clone(), Some(lane.anchor.clone()))
            .with_lane_manager(Arc::clone(&capped_lm)),
    );
    let resp = call(
        &capped_slot,
        "devmap_impact",
        json!({ "repo_path": repo, "target": "shared_target" }),
    )
    .await;
    assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    assert_eq!(
        capped_lm.stats().active_watches,
        0,
        "exceeding watch budget must release partial watches and degrade cleanly"
    );
    assert_eq!(capped_lm.stats().watcher_fallbacks, 1);
}
