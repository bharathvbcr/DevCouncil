#![cfg(unix)]

//! Integration tests for `StoreSlot`'s `LaneLru` caching of `StackedStore`:
//! - cache hit across warm MCP calls in a leased worktree,
//! - delta refresh when `delta.sqlite` changes while retaining the base handle,
//! - eviction when the lease is retired or `devmap.sqlite` appears beside it
//!   (preserving stale-lease refusal semantics),
//! - idle lane eviction through `IdleSweeper`, and
//! - `devmap_status` bypassing the freshness TTL cache.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use devmap_serve::mcp::{handle_line, StoreSlot};
use devmap_serve::repo_scope::{
    open_lane_for_call, Clock, IdleSweeper, LaneLookup, LaneLru, LaneStamp, StoreLru,
    STORE_IDLE_TTL,
};
use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-lane-cache-{name}-{}-{}",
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

fn remove_tree(root: &Path) {
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                remove_tree(&p);
            } else if let Ok(mut perm) = std::fs::metadata(&p).map(|m| m.permissions()) {
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                let _ = std::fs::set_permissions(&p, perm);
            }
        }
    }
    let _ = std::fs::remove_dir_all(root);
}

struct TestLane {
    root: PathBuf,
    worktree: PathBuf,
}

fn build_test_lane(name: &str) -> TestLane {
    let root = scratch(name);
    let anchor = root.join("anchor");
    std::fs::create_dir_all(anchor.join("src")).unwrap();
    std::fs::write(
        anchor.join("src/lib.rs"),
        "pub fn base_fn() -> i32 { 1 }\npub fn caller_fn() -> i32 { base_fn() }\n",
    )
    .unwrap();
    git(&anchor, &["init", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-m", "initial"]);

    let store_path = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    let store = devmap_store::Store::open(&store_path).unwrap();
    store
        .bind_repo_root(&anchor.canonicalize().unwrap())
        .unwrap();
    let src = std::fs::read_to_string(anchor.join("src/lib.rs")).unwrap();
    let extractions = vec![devmap_extract::extract_file("src/lib.rs", &src)];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let head = git(&anchor, &["rev-parse", "HEAD"]);
    store
        .save_generation_with_metadata(
            &extractions,
            &resolution,
            &analysis,
            devmap_store::GenerationWriteOpts::default(),
            &head,
        )
        .unwrap();
    drop(store);

    let worktree = root.join("lane");
    git(
        &anchor,
        &["worktree", "add", "-b", "lane", worktree.to_str().unwrap()],
    );
    devmap_query::stacked::provision_stacked_worktree(&anchor, &worktree).unwrap();

    TestLane { root, worktree }
}

async fn call_mcp(slot: &Arc<StoreSlot>, tool: &str, args: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": args
        }
    });
    handle_line(slot, &req.to_string())
        .await
        .expect("JSON-RPC response")
}

#[test]
fn lane_lru_hit_delta_refresh_eviction_and_idle_sweep() {
    let lane = build_test_lane("lru-lifecycle");
    let wt = lane.worktree.canonicalize().unwrap();

    let now = Arc::new(Mutex::new(Instant::now()));
    let clock: Clock = {
        let now = Arc::clone(&now);
        Arc::new(move || *now.lock().unwrap())
    };
    let stores = Arc::new(Mutex::new(StoreLru::with_clock(Arc::clone(&clock))));
    let lanes = Arc::new(Mutex::new(LaneLru::with_clock(Arc::clone(&clock))));

    // 1. Miss -> open -> insert -> Hit reuses exact Arc<StackedStore>.
    assert!(matches!(
        lanes.lock().unwrap().get_verified(&wt, LaneStamp::probe),
        LaneLookup::Miss
    ));
    let stamp1 = LaneStamp::probe(&wt).expect("lane stamp present");
    let stacked1 = Arc::new(open_lane_for_call(&wt).unwrap().expect("lane opens"));
    let evicted = lanes
        .lock()
        .unwrap()
        .insert(wt.clone(), Arc::clone(&stacked1), stamp1);
    drop(evicted);

    match lanes.lock().unwrap().get_verified(&wt, LaneStamp::probe) {
        LaneLookup::Hit(hit) => assert!(Arc::ptr_eq(&stacked1, &hit)),
        _ => panic!("expected cache hit on unchanged lane"),
    }

    // 2. Syncing a new file updates delta.sqlite -> DeltaChanged retains base handle.
    std::fs::write(
        wt.join("src/added.rs"),
        "pub fn delta_only_fn() -> i32 { 99 }\n",
    )
    .unwrap();
    {
        let mut writer = devmap_query::stacked::StackedStore::open(&wt).unwrap();
        writer.sync_worktree().unwrap();
    }
    let (prior, stamp2) = match lanes.lock().unwrap().get_verified(&wt, LaneStamp::probe) {
        LaneLookup::DeltaChanged { prior, stamp } => (prior, stamp),
        _ => panic!("expected DeltaChanged after delta.sqlite sync"),
    };
    let refreshed = Arc::new(prior.refresh_delta().unwrap());
    assert!(
        std::ptr::eq(prior.base_store(), refreshed.base_store()),
        "delta refresh must keep the same base Store connection"
    );
    let evicted = lanes
        .lock()
        .unwrap()
        .insert(wt.clone(), Arc::clone(&refreshed), stamp2);
    drop(evicted);
    drop(prior);

    // 3. IdleSweeper evicts the idle lane after STORE_IDLE_TTL.
    let _sweeper = IdleSweeper::start_with_lanes(
        Arc::downgrade(&stores),
        Arc::downgrade(&lanes),
        Duration::from_millis(5),
    )
    .expect("sweeper starts");
    *now.lock().unwrap() += STORE_IDLE_TTL + Duration::from_secs(1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !lanes.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        lanes.lock().unwrap().is_empty(),
        "IdleSweeper must evict idle lanes"
    );

    // 4. Re-insert, then place devmap.sqlite beside lease -> Evicted.
    let stamp3 = LaneStamp::probe(&wt).expect("lane stamp present");
    let evicted = lanes
        .lock()
        .unwrap()
        .insert(wt.clone(), Arc::clone(&refreshed), stamp3);
    drop(evicted);
    let standalone = devmap_extract::paths::store_path(&wt);
    std::fs::write(&standalone, b"placeholder").unwrap();
    match lanes.lock().unwrap().get_verified(&wt, LaneStamp::probe) {
        LaneLookup::Evicted(handles) => {
            assert_eq!(handles.len(), 1);
            drop(handles);
        }
        _ => panic!("placing devmap.sqlite beside lease must evict cached lane"),
    }

    drop(refreshed);
    drop(stacked1);
    remove_tree(&lane.root);
}

#[tokio::test]
async fn store_slot_caches_lane_refreshes_delta_and_evicts_on_stale_lease_and_status() {
    let lane = build_test_lane("mcp-end-to-end");
    let slot = Arc::new(StoreSlot::resolving(None, lane.worktree.clone(), None));
    let wt_str = lane.worktree.display().to_string();

    // 1. Warm calls succeed and answer from cached lane.
    let first = call_mcp(
        &slot,
        "devmap_search",
        json!({ "query": "base_fn", "repo_path": wt_str }),
    )
    .await;
    assert_eq!(first["result"]["isError"], json!(false), "{first}");

    let second = call_mcp(
        &slot,
        "devmap_impact",
        json!({ "target": "base_fn", "repo_path": wt_str }),
    )
    .await;
    assert_eq!(second["result"]["isError"], json!(false), "{second}");

    // 2. Sync a delta edit and verify the next MCP call sees the updated symbol/edges.
    std::fs::write(
        lane.worktree.join("src/extra.rs"),
        "pub fn synced_after_cache() -> i32 { base_fn() }\n",
    )
    .unwrap();
    {
        let mut writer = devmap_query::stacked::StackedStore::open(&lane.worktree).unwrap();
        writer.sync_worktree().unwrap();
    }
    let after_sync = call_mcp(
        &slot,
        "devmap_search",
        json!({ "query": "synced_after_cache", "repo_path": wt_str }),
    )
    .await;
    assert_eq!(
        after_sync["result"]["isError"],
        json!(false),
        "{after_sync}"
    );
    let body_text = after_sync["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        body_text.contains("synced_after_cache"),
        "delta refresh must serve newly synced symbol: {body_text}"
    );

    // 3. Edit an unsynced file on disk within the 2s freshness TTL, then call
    //    `devmap_status` to bypass/invalidate freshness cache. The subsequent
    //    query must immediately report the unsynced file in `walk_incomplete`.
    std::fs::write(
        lane.worktree.join("src/unsynced_live.rs"),
        "pub fn unsynced_fn() {}\n",
    )
    .unwrap();
    let status = call_mcp(&slot, "devmap_status", json!({ "repo_path": wt_str })).await;
    assert_eq!(status["result"]["isError"], json!(false), "{status}");

    let after_status = call_mcp(
        &slot,
        "devmap_impact",
        json!({ "target": "base_fn", "repo_path": wt_str }),
    )
    .await;
    assert_eq!(
        after_status["result"]["isError"],
        json!(false),
        "{after_status}"
    );
    let incomplete = after_status["result"]["structuredContent"]["walk_incomplete"]
        .as_str()
        .unwrap_or("");
    assert!(
        incomplete.contains("src/unsynced_live.rs"),
        "devmap_status must invalidate freshness TTL so unsynced file is reported immediately: {after_status}"
    );

    // 4. Placing devmap.sqlite beside the lease must evict the cached lane and
    //    preserve stale-lease refusal semantics.
    let standalone = devmap_extract::paths::store_path(&lane.worktree);
    let _ = devmap_store::Store::open(&standalone).unwrap();
    let refused = call_mcp(
        &slot,
        "devmap_impact",
        json!({ "target": "base_fn", "repo_path": wt_str }),
    )
    .await;
    assert_eq!(
        refused["result"]["isError"],
        json!(true),
        "stale lease beside devmap.sqlite must be refused: {refused}"
    );
    let refused_text = refused["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        refused_text.contains("stale stack lease"),
        "must preserve stale-lease refusal message: {refused_text}"
    );

    // 5. Retiring the lease routes calls to the standalone StoreLru.
    std::fs::remove_file(devmap_extract::paths::stack_lease_path(&lane.worktree)).unwrap();
    let standalone_status = call_mcp(&slot, "devmap_status", json!({ "repo_path": wt_str })).await;
    assert_eq!(
        standalone_status["result"]["isError"],
        json!(false),
        "after retiring lease, standalone store answers: {standalone_status}"
    );
    assert!(
        standalone_status["result"]["structuredContent"]
            .get("stacked")
            .is_none(),
        "retired lease must route to standalone StoreLru without stacked metadata: {standalone_status}"
    );

    remove_tree(&lane.root);
}
