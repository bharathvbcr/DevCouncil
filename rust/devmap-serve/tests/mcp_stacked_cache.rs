#![cfg(unix)]

//! Regression tests for caching `Arc<StackedStore>` in `StoreSlot` with
//! lease, base, and delta freshness validation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Coordinates tests in this binary so tests asserting exact process-wide
/// `base_open_count` / `merge_edges_count` deltas run exclusively.
fn counter_lock() -> &'static tokio::sync::RwLock<()> {
    static LOCK: OnceLock<tokio::sync::RwLock<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::RwLock::new(()))
}

use devmap_query::stacked::{
    base_open_count, merge_edges_count, provision_stacked_worktree, StackedStore,
};
use devmap_serve::mcp::{handle_line, OpenedTarget, StoreSlot};
use devmap_serve::repo_scope::{Clock, MCP_READER_MEMORY, STORE_CACHE_CAP, STORE_IDLE_TTL};
use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-stacked-cache-{name}-{}-{}",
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
    let _ = std::fs::remove_dir_all(root);
}

fn index_repo(repo: &Path, files: &[&str]) {
    let head = git(repo, &["rev-parse", "HEAD"]);
    let db = devmap_extract::paths::store_path(repo);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = devmap_store::Store::open(&db).unwrap();
    store.bind_repo_root(&repo.canonicalize().unwrap()).unwrap();
    let extractions: Vec<_> = files
        .iter()
        .map(|rel| {
            let src = std::fs::read_to_string(repo.join(rel)).unwrap();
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
}

struct StackedFixture {
    root: PathBuf,
    anchor: PathBuf,
    worktree: PathBuf,
}

impl Drop for StackedFixture {
    fn drop(&mut self) {
        remove_tree(&self.root);
    }
}

fn make_fixture(name: &str) -> StackedFixture {
    let root = scratch(name);
    let anchor = root.join("anchor");
    let worktree = root.join("lane-wt");
    std::fs::create_dir_all(&anchor).unwrap();
    git(&anchor, &["init", "-q", "-b", "main"]);
    std::fs::write(
        anchor.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn base_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    std::fs::write(
        anchor.join("extra.rs"),
        "pub fn extra_caller() -> i32 { crate::shared_target() }\n",
    )
    .unwrap();
    git(&anchor, &["add", "lib.rs", "extra.rs"]);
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
    index_repo(&anchor, &["lib.rs", "extra.rs"]);
    provision_stacked_worktree(&anchor, &worktree).unwrap();
    StackedFixture {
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
        "params": {"name": tool, "arguments": arguments}
    });
    handle_line(slot, &frame.to_string())
        .await
        .expect("a response frame")
}

fn manual_clock() -> (Clock, Arc<AtomicU64>) {
    let base = Instant::now();
    let offset_ms = Arc::new(AtomicU64::new(0));
    let reader = Arc::clone(&offset_ms);
    let clock: Clock =
        Arc::new(move || base + Duration::from_millis(reader.load(Ordering::SeqCst)));
    (clock, offset_ms)
}

#[tokio::test]
async fn consecutive_stacked_calls_reuse_same_arc_without_base_reopen_or_edge_remerge() {
    let _exclusive = counter_lock().write().await;
    let fx = make_fixture("reuse");
    // Sync one edit so delta.sqlite is non-empty and merge_generation_edges runs once.
    std::fs::write(
        fx.worktree.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn delta_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    {
        let mut stacked = StackedStore::open(&fx.worktree).unwrap();
        stacked.sync_file_from_disk("lib.rs").unwrap();
    }

    let slot = Arc::new(StoreSlot::resolving(
        None,
        fx.worktree.clone(),
        Some(fx.anchor.clone()),
    ));
    let repo = fx.worktree.display().to_string();

    // First open warms the cache and verifies MCP_READER_MEMORY + repo_root_override.
    let (target1, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let stacked1 = Arc::clone(target1.as_stacked().expect("must open stacked lane"));
    assert_eq!(
        stacked1.base_store().memory_settings().unwrap(),
        MCP_READER_MEMORY
    );
    assert_eq!(
        stacked1
            .base_store()
            .latest_generation_repo_root()
            .unwrap()
            .as_deref(),
        Some(fx.worktree.to_string_lossy().as_ref())
    );

    // First impact call warms base.edge_index and merged_edges.
    let first = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(first["result"]["isError"], json!(false), "{first}");

    let opens_before = base_open_count();
    let merges_before = merge_edges_count();

    // Second open_target_for_call must return the exact same Arc<StackedStore> pointer.
    let (target2, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let stacked2 = target2.as_stacked().expect("still stacked");
    assert!(
        Arc::ptr_eq(&stacked1, stacked2),
        "consecutive stacked calls must reuse the cached Arc<StackedStore>"
    );

    // Subsequent impact and trace calls must not reopen base.sqlite or re-merge edges.
    for _ in 0..5 {
        let resp = call(
            &slot,
            "devmap_impact",
            json!({"repo_path": repo, "target": "shared_target"}),
        )
        .await;
        assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    }
    assert_eq!(
        base_open_count(),
        opens_before,
        "steady-state stacked calls must perform zero base.sqlite reopens"
    );
    assert_eq!(
        merge_edges_count(),
        merges_before,
        "steady-state stacked calls must perform zero merge_generation_edges rebuilds"
    );
}

#[tokio::test]
async fn clean_lane_read_never_creates_delta_or_sidecars() {
    let _shared = counter_lock().read().await;
    let fx = make_fixture("readonly");
    let delta = devmap_extract::paths::stack_delta_path(&fx.worktree);
    assert!(!delta.exists(), "clean lane starts without delta.sqlite");

    let slot = Arc::new(StoreSlot::resolving(
        None,
        fx.worktree.clone(),
        Some(fx.anchor.clone()),
    ));
    let repo = fx.worktree.display().to_string();

    for _ in 0..3 {
        let resp = call(
            &slot,
            "devmap_impact",
            json!({"repo_path": repo, "target": "shared_target"}),
        )
        .await;
        assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    }

    assert!(
        !delta.exists(),
        "read-only MCP calls must never create delta.sqlite"
    );
    let mut wal = delta.as_os_str().to_owned();
    wal.push("-wal");
    let mut shm = delta.as_os_str().to_owned();
    shm.push("-shm");
    assert!(
        !PathBuf::from(wal).exists(),
        "must never create -wal sidecar"
    );
    assert!(
        !PathBuf::from(shm).exists(),
        "must never create -shm sidecar"
    );
}

#[tokio::test]
async fn delta_edit_and_tombstone_reload_delta_over_shared_base_without_reopening_base() {
    let _exclusive = counter_lock().write().await;
    let fx = make_fixture("delta-refresh");
    let slot = Arc::new(StoreSlot::resolving(
        None,
        fx.worktree.clone(),
        Some(fx.anchor.clone()),
    ));
    let repo = fx.worktree.display().to_string();

    let (t1, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let s1 = Arc::clone(t1.as_stacked().unwrap());
    let base1 = s1.base_store_arc();

    let before = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(before["result"]["isError"], json!(false), "{before}");
    assert!(before.to_string().contains("base_caller"));

    let opens_before = base_open_count();

    // Sync a new edit into delta.sqlite.
    std::fs::write(
        fx.worktree.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn freshly_edited_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    {
        let mut writer = StackedStore::open(&fx.worktree).unwrap();
        writer.sync_file_from_disk("lib.rs").unwrap();
    }
    let opens_after_writer = base_open_count();

    let (t2, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let s2 = Arc::clone(t2.as_stacked().unwrap());
    assert!(
        !Arc::ptr_eq(&s1, &s2),
        "delta change must swap in a fresh Arc<StackedStore>"
    );
    assert!(
        Arc::ptr_eq(&base1, &s2.base_store_arc()),
        "delta-only refresh must keep the cached immutable Arc<Store> base"
    );
    assert_eq!(
        base_open_count(),
        opens_after_writer,
        "delta-only refresh must not reopen base.sqlite (opens_before={opens_before})"
    );

    let after_edit = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(
        after_edit["result"]["isError"],
        json!(false),
        "{after_edit}"
    );
    assert!(
        after_edit.to_string().contains("freshly_edited_caller"),
        "must reflect new delta edit: {after_edit}"
    );
    assert!(
        !after_edit.to_string().contains("base_caller"),
        "replaced base caller must be masked: {after_edit}"
    );

    // Tombstone extra.rs in delta.sqlite.
    std::fs::remove_file(fx.worktree.join("extra.rs")).unwrap();
    {
        let mut writer = StackedStore::open(&fx.worktree).unwrap();
        writer.record_deleted_file("extra.rs").unwrap();
    }
    let opens_after_tombstone_writer = base_open_count();

    let (t3, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let s3 = Arc::clone(t3.as_stacked().unwrap());
    assert!(!Arc::ptr_eq(&s2, &s3));
    assert!(
        Arc::ptr_eq(&base1, &s3.base_store_arc()),
        "tombstone refresh must still share the same Arc<Store> base"
    );
    assert_eq!(base_open_count(), opens_after_tombstone_writer);

    let after_tombstone = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(
        after_tombstone["result"]["isError"],
        json!(false),
        "{after_tombstone}"
    );
    assert!(
        !after_tombstone.to_string().contains("extra_caller"),
        "tombstoned file caller must disappear: {after_tombstone}"
    );
}

#[tokio::test]
async fn restack_evicts_and_reopens_full_sealed_base() {
    let _shared = counter_lock().read().await;
    let fx = make_fixture("restack");
    let slot = Arc::new(StoreSlot::resolving(
        None,
        fx.worktree.clone(),
        Some(fx.anchor.clone()),
    ));
    let repo = fx.worktree.display().to_string();

    let (t1, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let s1 = Arc::clone(t1.as_stacked().unwrap());
    let base1 = s1.base_store_arc();

    // Update anchor, re-index, and restack the worktree with a new base snapshot.
    std::fs::write(
        fx.anchor.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn restacked_base_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    git(&fx.anchor, &["add", "lib.rs"]);
    git(&fx.anchor, &["commit", "-qm", "restack"]);
    index_repo(&fx.anchor, &["lib.rs", "extra.rs"]);
    provision_stacked_worktree(&fx.anchor, &fx.worktree).unwrap();

    let (t2, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let s2 = Arc::clone(t2.as_stacked().unwrap());
    assert!(!Arc::ptr_eq(&s1, &s2));
    assert!(
        !Arc::ptr_eq(&base1, &s2.base_store_arc()),
        "restack must replace the cached Arc<Store> base via full sealed reopen"
    );

    let resp = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    assert!(
        resp.to_string().contains("restacked_base_caller"),
        "must answer from the new restacked base: {resp}"
    );
}

#[tokio::test]
async fn materialized_store_beside_stale_lease_refuses_and_removing_lease_falls_back_to_plain() {
    let _shared = counter_lock().read().await;
    let fx = make_fixture("materialize-and-retire");
    let slot = Arc::new(StoreSlot::resolving(
        None,
        fx.worktree.clone(),
        Some(fx.anchor.clone()),
    ));
    let repo = fx.worktree.display().to_string();

    // Warm the cached stacked lane.
    let (t1, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    assert!(matches!(t1, OpenedTarget::Stacked(_)));

    // Materialize a plain store.sqlite beside the stale stack_lease.json.
    index_repo(&fx.worktree, &["lib.rs", "extra.rs"]);

    let refused = call(&slot, "devmap_status", json!({"repo_path": repo})).await;
    assert_eq!(refused["result"]["isError"], json!(true), "{refused}");
    let text = refused["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("has its own store beside a stale stack lease"),
        "must return exact stale-lease recovery message: {text}"
    );
    assert!(
        text.contains("devmap seed --sync-delta"),
        "must name recovery command: {text}"
    );

    // Retire stack_lease.json; next call must fall back to the plain store.
    std::fs::remove_file(devmap_extract::paths::stack_lease_path(&fx.worktree)).unwrap();
    let (t2, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    assert!(
        matches!(t2, OpenedTarget::Plain(_)),
        "after removing stack_lease.json, slot must fall back to plain store"
    );
    let ok = call(&slot, "devmap_status", json!({"repo_path": repo})).await;
    assert_eq!(ok["result"]["isError"], json!(false), "{ok}");
}

#[tokio::test]
async fn tampering_with_base_sqlite_invalidates_cache_and_trips_seal_check() {
    use std::os::unix::fs::PermissionsExt;

    let _shared = counter_lock().read().await;
    let fx = make_fixture("tamper-base");
    let slot = Arc::new(StoreSlot::resolving(
        None,
        fx.worktree.clone(),
        Some(fx.anchor.clone()),
    ));
    let repo = fx.worktree.display().to_string();

    // Warm the cached stacked lane.
    let ok = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(ok["result"]["isError"], json!(false), "{ok}");

    // Tamper with base.sqlite on disk (chmod writable + append byte).
    let base_path = devmap_extract::paths::stack_lease_path(&fx.worktree)
        .parent()
        .unwrap()
        .join("stack")
        .join("base.sqlite");
    std::fs::set_permissions(&base_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&base_path)
            .unwrap();
        f.write_all(b"tamper").unwrap();
        f.sync_all().unwrap();
    }

    let tampered = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(
        tampered["result"]["isError"],
        json!(true),
        "tampered base.sqlite must be refused: {tampered}"
    );
}

#[tokio::test]
async fn idle_ttl_evicts_cached_stacked_lane() {
    let _shared = counter_lock().read().await;
    let fx = make_fixture("idle-ttl");
    let (clock, offset_ms) = manual_clock();
    let slot = Arc::new(
        StoreSlot::resolving(None, fx.worktree.clone(), Some(fx.anchor.clone())).with_clock(clock),
    );
    let repo = fx.worktree.display().to_string();

    let (t1, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let s1 = Arc::clone(t1.as_stacked().unwrap());
    let weak = Arc::downgrade(&s1);
    drop(t1);
    drop(s1);
    assert!(
        weak.upgrade().is_some(),
        "cached lane must remain alive before STORE_IDLE_TTL"
    );

    // Advance just past STORE_IDLE_TTL; next lookup evicts the idle lane and reopens fresh.
    offset_ms.fetch_add(STORE_IDLE_TTL.as_millis() as u64, Ordering::SeqCst);
    let (t2, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let s2 = t2.as_stacked().unwrap();
    assert!(
        weak.upgrade().is_none(),
        "idle stacked lane must be evicted and dropped after STORE_IDLE_TTL"
    );
    assert_eq!(
        s2.base_store().memory_settings().unwrap(),
        MCP_READER_MEMORY
    );
}

#[tokio::test]
async fn combined_plain_and_stacked_entries_respect_store_cache_cap() {
    let _shared = counter_lock().read().await;
    let fx = make_fixture("cap");
    let slot = StoreSlot::resolving(None, fx.worktree.clone(), None);
    let repo = fx.worktree.display().to_string();

    // Open the stacked lane first (entry #1).
    let (t1, _) = slot.open_target_for_call(Some(&repo)).unwrap();
    let weak_stacked = Arc::downgrade(t1.as_stacked().unwrap());
    drop(t1);
    assert!(weak_stacked.upgrade().is_some());

    // Open STORE_CACHE_CAP distinct plain stores so the oldest entry (our stacked lane)
    // is evicted to stay within STORE_CACHE_CAP (8).
    let mut extra_dirs = Vec::new();
    for i in 0..STORE_CACHE_CAP {
        let dir = scratch(&format!("cap-plain-{i}"));
        let db = devmap_extract::paths::store_path(&dir);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        drop(devmap_store::Store::open(&db).unwrap());
        let _ = slot
            .open_target_for_call(Some(&dir.display().to_string()))
            .unwrap();
        extra_dirs.push(dir);
    }

    assert!(
        weak_stacked.upgrade().is_none(),
        "combined plain + stacked cache must evict oldest entry past STORE_CACHE_CAP ({STORE_CACHE_CAP})"
    );

    for dir in extra_dirs {
        remove_tree(&dir);
    }
}
