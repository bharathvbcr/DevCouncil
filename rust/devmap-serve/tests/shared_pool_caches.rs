use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use devmap_serve::mcp::{handle_line, StoreSlot, ToolSet};
use devmap_serve::protocol::DaemonReaderPool;
use devmap_serve::repo_scope::{
    OpenReservation, PoolCheckout, StoreFileIdentity, StoreLease, StoreLru, POOLED_READER_MEMORY,
};
use devmap_store::{GenerationWriteOpts, Store};
use serde_json::{json, Value};

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-shared-pool-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn build_indexed_repo(tag: &str) -> (PathBuf, PathBuf, u32) {
    let dir = scratch_dir(tag);
    let src_a = dir.join("src/a.py");
    let src_b = dir.join("src/b.py");
    std::fs::create_dir_all(src_a.parent().unwrap()).unwrap();
    let code_a = r#"
from b import helper

def alpha(x):
    """Alpha docstring for parity testing."""
    x.ping()
    return helper(x) + 1
"#;
    let code_b = r#"
class A:
    def ping(self):
        return 1

class B:
    def ping(self):
        return 2

def helper(y):
    """Helper docstring for parity testing."""
    return y * 2
"#;
    std::fs::write(&src_a, code_a).unwrap();
    std::fs::write(&src_b, code_b).unwrap();

    let extractions = vec![
        devmap_extract::extract_file("src/a.py", code_a),
        devmap_extract::extract_file("src/b.py", code_b),
    ];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let db = devmap_extract::paths::store_path(&dir);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let gen_id = store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(dir.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    drop(store);
    (dir, db, gen_id)
}

/// Strip volatile timing / age fields from MCP tool responses so parity
/// comparisons check exact semantic and structural equality.
fn strip_volatile_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("verified_age_ms");
            map.remove("elapsed_ms");
            map.remove("duration_ms");
            for v in map.values_mut() {
                strip_volatile_fields(v);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_volatile_fields(v);
            }
        }
        _ => {}
    }
}

async fn call_tool(slot: &Arc<StoreSlot>, id: u64, name: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments
        }
    })
    .to_string();
    let reply = handle_line(slot, &frame)
        .await
        .unwrap_or_else(|| panic!("tool {name} returned no reply"));
    assert_eq!(
        reply["result"]["isError"],
        json!(false),
        "tool {name} failed: {reply}"
    );
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("tool response text");
    let mut parsed: Value = serde_json::from_str(text).expect("tool response JSON");
    strip_volatile_fields(&mut parsed);
    parsed
}

#[tokio::test]
async fn query_parity_single_handle_vs_shared_four_handle_pool() {
    let (dir, db, _gen_id) = build_indexed_repo("parity");

    let single_store = Store::open_read_only_with(&db, POOLED_READER_MEMORY).unwrap();
    single_store.enable_lazy_source_verification();
    let single_slot =
        Arc::new(StoreSlot::ready(&db, Arc::new(single_store)).with_tool_set(ToolSet::All));
    let pooled_slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));

    let calls: Vec<(&str, Value)> = vec![
        ("devmap_status", json!({})),
        ("devmap_impact", json!({"target": "alpha", "depth": 3})),
        ("devmap_ask", json!({"query": "alpha helper"})),
        ("devmap_diagnostics", json!({"check": "dead_symbols"})),
        ("devmap_search", json!({"query": "helper"})),
    ];

    // Run single-handle sequentially as reference.
    let mut single_answers = Vec::new();
    for (idx, (name, args)) in calls.iter().enumerate() {
        single_answers.push(call_tool(&single_slot, idx as u64 + 1, name, args.clone()).await);
    }

    // Run all 5 tools concurrently on the 4-handle shared pool to exercise
    // sibling handle creation and shared-cache reads under contention.
    let mut tasks = Vec::new();
    for (idx, (name, args)) in calls.iter().enumerate() {
        let slot = Arc::clone(&pooled_slot);
        let name = (*name).to_string();
        let args = args.clone();
        tasks.push(tokio::spawn(async move {
            call_tool(&slot, idx as u64 + 100, &name, args).await
        }));
    }
    let mut pooled_answers = Vec::new();
    for task in tasks {
        pooled_answers.push(task.await.expect("pooled task joined"));
    }

    for (idx, ((name, _), (single, pooled))) in calls
        .iter()
        .zip(single_answers.iter().zip(pooled_answers.iter()))
        .enumerate()
    {
        assert_eq!(
            single, pooled,
            "query parity mismatch on call #{idx} ({name})"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn daemon_reader_pool_shares_all_generation_caches_and_lazy_walk_with_primary() {
    let (dir, db, gen_id) = build_indexed_repo("daemon-pool");

    let primary = Arc::new(Store::open(&db).unwrap());
    primary.enable_lazy_source_verification();
    let pool = DaemonReaderPool::from_store(Arc::clone(&primary));
    let cancel = devmap_query::Cancel::new();

    let lease1 = pool
        .checkout(Duration::from_secs(2), &cancel)
        .await
        .expect("lease1");
    let lease2 = pool
        .checkout(Duration::from_secs(2), &cancel)
        .await
        .expect("lease2");

    // Warm all four heavy caches through primary and verify both pooled readers
    // return pointer-equal Arcs.
    let p_edges = primary.generation_edges().unwrap().expect("edges");
    let p_summary = primary
        .generation_summary_snapshot(gen_id)
        .unwrap()
        .expect("summary_snapshot");
    let p_attr = primary
        .scoped_attribution_index(gen_id)
        .unwrap()
        .expect("scoped_attribution_index");
    let p_docs = primary
        .latest_docstrings_until(&mut || false)
        .unwrap()
        .expect("docstrings");

    for lease in [&lease1, &lease2] {
        let r_edges = lease.generation_edges().unwrap().expect("reader edges");
        let r_summary = lease
            .generation_summary_snapshot(gen_id)
            .unwrap()
            .expect("reader summary_snapshot");
        let r_attr = lease
            .scoped_attribution_index(gen_id)
            .unwrap()
            .expect("reader scoped_attribution_index");
        let r_docs = lease
            .latest_docstrings_until(&mut || false)
            .unwrap()
            .expect("reader docstrings");

        assert!(Arc::ptr_eq(&p_edges, &r_edges));
        assert!(Arc::ptr_eq(&p_summary, &r_summary));
        assert!(Arc::ptr_eq(&p_attr, &r_attr));
        assert!(Arc::ptr_eq(&p_docs, &r_docs));
    }

    // Handle 1 triggers one lazy freshness walk; handle 2 performs zero
    // duplicate walks.
    lease1.enable_lazy_source_verification();
    lease2.enable_lazy_source_verification();
    let v1 = lease1.query_source_freshness();
    assert_eq!(v1.fresh, Some(true), "{v1:?}");
    assert_eq!(lease1.lazy_walk_count(), 1);
    let v2 = lease2.query_source_freshness();
    assert_eq!(v2.fresh, Some(true), "{v2:?}");
    assert_eq!(lease2.lazy_walk_count(), 1);

    drop((lease1, lease2));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A daemon retires when its store file is replaced, but queries can run before
/// it notices. A reader opened then is on the new file, and the primary's decoded
/// caches are the old one's.
#[cfg(unix)]
#[tokio::test]
async fn a_daemon_reader_on_a_replaced_file_keeps_its_own_caches() {
    let (dir, db, _) = build_indexed_repo("daemon-replaced");
    let (other_dir, other_db, _) = build_indexed_repo("daemon-replacement");
    let primary = Arc::new(Store::open(&db).unwrap());
    let pool = DaemonReaderPool::from_store(Arc::clone(&primary));
    let old_edges = primary.generation_edges().unwrap().expect("edges");
    primary.set_watcher_live(true);

    std::fs::rename(&other_db, &db).unwrap();
    let lease = pool
        .checkout(Duration::from_secs(2), &devmap_query::Cancel::new())
        .await
        .expect("lease");
    assert!(
        !Arc::ptr_eq(
            &old_edges,
            &lease.generation_edges().unwrap().expect("reader edges")
        ),
        "a reader on the new file answered from the old file's edges"
    );
    assert!(
        !lease.watcher_live(),
        "the primary's watcher vouches for the primary's file only"
    );

    drop(lease);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&other_dir);
}

#[test]
fn store_lru_shares_caches_across_siblings_and_allocates_fresh_container_on_file_replace() {
    let (dir, db, gen_id) = build_indexed_repo("store-lru");
    let identity1 = StoreFileIdentity::of(&std::fs::metadata(&db).unwrap(), &db);
    let cache = Arc::new(Mutex::new(StoreLru::new().with_pool_cap(4)));
    let notify = Arc::new(tokio::sync::Notify::new());

    // Handle 1: cold miss via attach_checked_out.
    let mut s1 = Store::open_read_only_with(&db, POOLED_READER_MEMORY).unwrap();
    s1.enable_lazy_source_verification();
    let (meta1, shared1, evicted) = cache
        .lock()
        .unwrap()
        .attach_checked_out(db.clone(), identity1);
    assert!(evicted.is_empty());
    let shared1 = shared1.expect("shared caches for handle 1");
    s1.attach_shared_caches(Arc::clone(&shared1));
    let s1 = Arc::new(s1);
    let (k1, e1) = meta1.expect("lease meta 1");
    let lease1 = StoreLease::pooled(
        Arc::clone(&s1),
        Arc::downgrade(&cache),
        Arc::clone(&notify),
        k1,
        e1,
    );

    // Handle 2: NeedOpen receives the exact same SharedGenerationCaches.
    let PoolCheckout::NeedOpen {
        key: k2,
        epoch: e2,
        identity: checked,
        shared_caches: shared2,
        dropped,
    } = cache
        .lock()
        .unwrap()
        .checkout_verified(&db, |p| std::fs::metadata(p))
    else {
        panic!("expected NeedOpen for handle 2");
    };
    assert!(dropped.is_empty());
    assert_eq!(checked, identity1);
    assert!(Arc::ptr_eq(&shared1, &shared2));
    let mut s2 = Store::open_read_only_with(&db, POOLED_READER_MEMORY).unwrap();
    s2.enable_lazy_source_verification();
    s2.attach_shared_caches(shared2);
    let s2 = Arc::new(s2);
    let lease2 = OpenReservation::new(Arc::downgrade(&cache), Arc::clone(&notify), k2, e2)
        .into_lease(Arc::clone(&s2));

    // Verify pointer-equal Arcs for all 4 heavy caches and zero duplicate walks.
    assert!(Arc::ptr_eq(
        &s1.generation_edges().unwrap().unwrap(),
        &s2.generation_edges().unwrap().unwrap()
    ));
    assert!(Arc::ptr_eq(
        &s1.generation_summary_snapshot(gen_id).unwrap().unwrap(),
        &s2.generation_summary_snapshot(gen_id).unwrap().unwrap()
    ));
    assert!(Arc::ptr_eq(
        &s1.scoped_attribution_index(gen_id).unwrap().unwrap(),
        &s2.scoped_attribution_index(gen_id).unwrap().unwrap()
    ));
    assert!(Arc::ptr_eq(
        &s1.latest_docstrings_until(&mut || false).unwrap().unwrap(),
        &s2.latest_docstrings_until(&mut || false).unwrap().unwrap()
    ));
    assert_eq!(s1.query_source_freshness().fresh, Some(true));
    assert_eq!(s1.lazy_walk_count(), 1);
    assert_eq!(s2.query_source_freshness().fresh, Some(true));
    assert_eq!(s2.lazy_walk_count(), 1);

    drop((lease1, lease2));

    // Replace the store file on disk (different inode / StoreFileIdentity).
    // Windows refuses that while a pooled handle holds the file open, and there
    // the modification time is part of the identity.
    if cfg!(unix) {
        let copy_path = db.with_extension("replacement.sqlite");
        std::fs::copy(&db, &copy_path).unwrap();
        std::fs::rename(&copy_path, &db).unwrap();
    } else {
        let file = std::fs::File::options().write(true).open(&db).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        file.set_modified(later).unwrap();
    }

    let evicted_checkout = cache
        .lock()
        .unwrap()
        .checkout_verified(Path::new(&db), |p| std::fs::metadata(p));
    assert!(
        matches!(evicted_checkout, PoolCheckout::Evicted { .. }),
        "file replacement must evict old LruEntry and its SharedGenerationCaches"
    );

    let identity2 = StoreFileIdentity::of(&std::fs::metadata(&db).unwrap(), &db);
    let (_meta3, shared3, _) = cache
        .lock()
        .unwrap()
        .attach_checked_out(db.clone(), identity2);
    let shared3 = shared3.expect("fresh shared caches after replacement");
    assert!(
        !Arc::ptr_eq(&shared1, &shared3),
        "replaced store file must allocate a brand-new SharedGenerationCaches container"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
