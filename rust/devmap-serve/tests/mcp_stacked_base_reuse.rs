#![cfg(unix)]

//! Regression tests proving that repeated stacked MCP calls reuse the
//! `StoreLru`-cached `Arc<Store>` base handle and its warm `edge_index`, while
//! keeping `delta.sqlite` reads fresh on every call and preserving
//! `MCP_READER_MEMORY`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_serve::mcp::{handle_line, StoreSlot};
use devmap_serve::repo_scope::{
    evict_lane_for_call, open_lane_for_call_with_base, MCP_READER_MEMORY, POOLED_READER_MEMORY,
};
use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-stacked-reuse-{name}-{}-{}",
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

fn remove(root: &Path) {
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
    std::fs::remove_dir_all(root).unwrap();
}

struct StackedFixture {
    root: PathBuf,
    anchor: PathBuf,
    worktree: PathBuf,
}

fn make_clean_lane(name: &str) -> StackedFixture {
    let root = scratch(name);
    let anchor = root.join("anchor");
    let worktree = root.join("lane-wt");
    std::fs::create_dir_all(&anchor).unwrap();
    git(&anchor, &["init", "-q", "-b", "main"]);
    std::fs::write(
        anchor.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\n\
         pub fn mid_caller() -> i32 { shared_target() }\n\
         pub fn top_caller() -> i32 { mid_caller() }\n",
    )
    .unwrap();
    git(&anchor, &["add", "lib.rs"]);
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

    StackedFixture {
        root,
        anchor,
        worktree,
    }
}

async fn call(slot: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}
    });
    handle_line(slot, &frame.to_string())
        .await
        .expect("a response frame")
}

#[tokio::test]
async fn repeated_stacked_mcp_calls_reuse_store_lru_base_and_warm_edge_index() {
    let lane = make_clean_lane("mcp-reuse");
    let slot = Arc::new(StoreSlot::resolving(
        None,
        lane.worktree.clone(),
        Some(lane.anchor.clone()),
    ));
    let repo = lane.worktree.display().to_string();

    // Prime StoreLru via open_for_call without running any graph query yet.
    let (cached_base, attr) = slot
        .open_for_call(Some(&repo))
        .expect("StoreSlot opens the lane's base.sqlite");
    assert_eq!(
        attr.store.file_name().and_then(|n| n.to_str()),
        Some("base.sqlite")
    );
    assert!(
        !cached_base.has_cached_edge_index(),
        "precondition: edge_index is cold before the first graph query"
    );
    assert_eq!(
        cached_base.memory_settings().unwrap(),
        POOLED_READER_MEMORY,
        "cached base carries POOLED_READER_MEMORY"
    );

    // 1. Real MCP impact call on the clean stacked worktree must populate the
    //    StoreLru-cached base's edge_index. If dispatch reopened base.sqlite
    //    fresh (pre-fix bug), cached_base.has_cached_edge_index() would remain false.
    let impact1 = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(impact1["result"]["isError"], json!(false), "{impact1}");
    assert!(
        cached_base.has_cached_edge_index(),
        "stacked MCP impact must warm the StoreLru-cached base.edge_index"
    );
    let (_, edges_after_first) = cached_base
        .generation_edges_with_id()
        .unwrap()
        .expect("base edge_index populated");

    // 2. Repeated stacked opens via open_lane_for_call_with_base share the exact
    //    same Arc<Store> pointer and GenerationEdges Arc.
    let stacked1 = open_lane_for_call_with_base(&lane.worktree, Some(Arc::clone(&cached_base)))
        .unwrap()
        .expect("leased lane");
    let stacked2 = open_lane_for_call_with_base(&lane.worktree, Some(Arc::clone(&cached_base)))
        .unwrap()
        .expect("leased lane");
    assert!(
        Arc::ptr_eq(&stacked1.base_store_arc(), &cached_base),
        "first stacked open must reuse StoreLru Arc<Store>"
    );
    assert!(
        Arc::ptr_eq(&stacked2.base_store_arc(), &cached_base),
        "second stacked open must reuse StoreLru Arc<Store>"
    );
    let cancel = devmap_query::Cancel::new();
    let (_, stacked_edges) = stacked2
        .generation_edges_with_id(&cancel)
        .unwrap()
        .expect("clean lane short-circuits to base edge_index");
    assert!(
        Arc::ptr_eq(&edges_after_first, &stacked_edges),
        "clean stacked lane must short-circuit to the warm base GenerationEdges Arc"
    );
    drop((stacked1, stacked2));

    // 3. After syncing a delta edit, the very next MCP call still reuses the
    //    same StoreLru base handle AND reflects the new delta caller immediately.
    std::fs::write(
        lane.worktree.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\n\
         pub fn mid_caller() -> i32 { shared_target() }\n\
         pub fn top_caller() -> i32 { mid_caller() }\n\
         pub fn fresh_delta_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    {
        let mut stacked = devmap_query::stacked::StackedStore::open(&lane.worktree).unwrap();
        stacked.sync_file_from_disk("lib.rs").unwrap();
    }
    let impact2 = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(impact2["result"]["isError"], json!(false), "{impact2}");
    let text = impact2["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains("fresh_delta_caller"),
        "dirty stacked MCP call must reflect fresh delta edits while reusing cached base: {text}"
    );
    let (cached_after_dirty, _) = slot.open_for_call(Some(&repo)).unwrap();
    assert!(
        Arc::ptr_eq(&cached_base, &cached_after_dirty),
        "StoreLru retains the same base Arc<Store> across clean and dirty calls"
    );

    // 4. Fallback with an unrelated Store still opens fresh and applies MCP_READER_MEMORY.
    evict_lane_for_call(&lane.worktree);
    let unrelated = Arc::new(devmap_store::Store::open_in_memory().unwrap());
    let fallback = open_lane_for_call_with_base(&lane.worktree, Some(Arc::clone(&unrelated)))
        .unwrap()
        .expect("fallback opens lane");
    assert!(!Arc::ptr_eq(&fallback.base_store_arc(), &unrelated));
    assert_eq!(
        fallback.base_store().memory_settings().unwrap(),
        MCP_READER_MEMORY,
        "fallback fresh base must still carry MCP_READER_MEMORY"
    );
    drop(fallback);

    remove(&lane.root);
}
