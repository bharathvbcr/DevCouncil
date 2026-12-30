use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

#[test]
fn singleflight_coalesces_concurrent_leaders_to_one_decode() {
    let cache = Arc::new(SingleflightCache::<String>::new());
    let decodes = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));

    let results: Vec<Arc<String>> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for i in 0..4 {
            let cache = Arc::clone(&cache);
            let decodes = Arc::clone(&decodes);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            handles.push(scope.spawn(move || match cache.acquire_or_wait(7) {
                SingleflightAcquire::Hit(gen, val) => {
                    assert_eq!(gen, 7);
                    val
                }
                SingleflightAcquire::Leader(guard) => {
                    decodes.fetch_add(1, Ordering::SeqCst);
                    entered.wait();
                    release.wait();
                    let val = Arc::new(format!("decoded-by-{i}"));
                    guard.publish(7, Arc::clone(&val));
                    val
                }
            }));
        }
        // Wait for the leader to claim in-flight, give sibling threads a moment
        // to block on the Condvar, then release the leader.
        entered.wait();
        std::thread::sleep(Duration::from_millis(20));
        release.wait();

        handles
            .into_iter()
            .map(|h| h.join().expect("thread joined"))
            .collect()
    });

    assert_eq!(
        decodes.load(Ordering::SeqCst),
        1,
        "concurrent cold callers must coalesce into one leader decode"
    );
    for val in &results[1..] {
        assert!(
            Arc::ptr_eq(&results[0], val),
            "every waiter must clone the exact Arc published by the leader"
        );
    }
}

#[test]
fn singleflight_leader_panic_wakes_waiters_without_deadlock() {
    let cache = Arc::new(SingleflightCache::<String>::new());
    let entered = Arc::new(Barrier::new(2));
    let proceed_to_panic = Arc::new(Barrier::new(2));

    let cache_leader = Arc::clone(&cache);
    let entered_leader = Arc::clone(&entered);
    let panic_leader = Arc::clone(&proceed_to_panic);
    let leader = std::thread::spawn(move || {
        let _guard = match cache_leader.acquire_or_wait(1) {
            SingleflightAcquire::Leader(guard) => guard,
            SingleflightAcquire::Hit(_, _) => panic!("expected leader"),
        };
        entered_leader.wait();
        panic_leader.wait();
        panic!("simulated leader panic during decode");
    });

    // Wait until leader holds in_flight, then spawn waiter that blocks on Condvar.
    entered.wait();
    let cache_waiter = Arc::clone(&cache);
    let waiter = std::thread::spawn(move || match cache_waiter.acquire_or_wait(1) {
        SingleflightAcquire::Hit(_, val) => val,
        SingleflightAcquire::Leader(guard) => {
            let val = Arc::new("recovered-by-waiter".to_string());
            guard.publish(1, Arc::clone(&val));
            val
        }
    });

    std::thread::sleep(Duration::from_millis(20));
    proceed_to_panic.wait();

    assert!(leader.join().is_err(), "leader must panic");
    let recovered = waiter
        .join()
        .expect("waiter must wake after leader panic without deadlock");
    assert_eq!(recovered.as_str(), "recovered-by-waiter");
}

#[test]
fn singleflight_waiter_cancellation_exits_promptly_and_leader_drop_wakes_others() {
    let cache = Arc::new(SingleflightCache::<String>::new());
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));

    let cache_leader = Arc::clone(&cache);
    let entered_leader = Arc::clone(&entered);
    let release_leader = Arc::clone(&release);
    let leader = std::thread::spawn(move || {
        let guard = match cache_leader.acquire_or_wait(3) {
            SingleflightAcquire::Leader(guard) => guard,
            SingleflightAcquire::Hit(_, _) => panic!("expected leader"),
        };
        entered_leader.wait();
        release_leader.wait();
        // Drop without publishing (simulating leader error / cancellation).
        drop(guard);
    });

    entered.wait();

    // Cancelled waiter must exit promptly while leader is still in flight.
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_trigger = Arc::clone(&stop_flag);
    let cache_cancelled = Arc::clone(&cache);
    let cancelled_waiter = std::thread::spawn(move || {
        cache_cancelled
            .acquire_or_wait_until(3, &mut || stop_flag.load(Ordering::Acquire))
            .is_none()
    });
    std::thread::sleep(Duration::from_millis(15));
    stop_trigger.store(true, Ordering::Release);
    assert!(
        cancelled_waiter.join().expect("cancelled waiter joined"),
        "cancelled waiter must return None without waiting for the leader"
    );

    // Non-cancelled waiter wakes when leader drops guard without publishing.
    let cache_waiter = Arc::clone(&cache);
    let waiter = std::thread::spawn(move || match cache_waiter.acquire_or_wait(3) {
        SingleflightAcquire::Hit(_, val) => val,
        SingleflightAcquire::Leader(guard) => {
            let val = Arc::new("published-after-leader-abort".to_string());
            guard.publish(3, Arc::clone(&val));
            val
        }
    });
    std::thread::sleep(Duration::from_millis(15));
    release.wait();

    leader.join().expect("leader joined");
    let published = waiter.join().expect("waiter joined");
    assert_eq!(published.as_str(), "published-after-leader-abort");
}

#[cfg(feature = "parse")]
mod store_backed {
    use super::*;

    fn build_fixture_store(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, u32) {
        let dir = std::env::temp_dir().join(format!(
            "devmap-shared-caches-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_a = dir.join("src/a.py");
        let src_b = dir.join("src/b.py");
        std::fs::create_dir_all(src_a.parent().unwrap()).unwrap();
        let code_a = r#"
from b import helper

def alpha(x):
    """Alpha docstring."""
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
    """Helper docstring."""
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

        let db = dir.join(".devmap/devmap.sqlite");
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
        (dir, db, gen_id)
    }

    #[test]
    fn sibling_handles_share_all_heavy_caches_and_lazy_walk_state() {
        let (dir, db, gen_id) = build_fixture_store("siblings");

        let h1 = Store::open_read_only(&db).unwrap();
        h1.enable_lazy_source_verification();
        let mut h2 = Store::open_read_only(&db).unwrap();
        h2.share_caches_from(&h1);
        h2.enable_lazy_source_verification();
        let mut h3 = Store::open_read_only(&db).unwrap();
        h3.attach_shared_caches(h1.shared_caches());
        h3.enable_lazy_source_verification();

        // Populate all four heavy caches concurrently across sibling handles.
        let (e1, e2, e3, s1, s2, s3, a1, a2, a3, d1, d2, d3) = std::thread::scope(|scope| {
            let t1 = scope.spawn(|| {
                let e = h1.generation_edges().unwrap().expect("edges");
                let s = h1
                    .generation_summary_snapshot(gen_id)
                    .unwrap()
                    .expect("summary_snapshot");
                let a = h1
                    .scoped_attribution_index(gen_id)
                    .unwrap()
                    .expect("scoped_attribution_index");
                let d = h1
                    .latest_docstrings_until(&mut || false)
                    .unwrap()
                    .expect("docstrings");
                (e, s, a, d)
            });
            let t2 = scope.spawn(|| {
                let e = h2.generation_edges().unwrap().expect("edges");
                let s = h2
                    .generation_summary_snapshot(gen_id)
                    .unwrap()
                    .expect("summary_snapshot");
                let a = h2
                    .scoped_attribution_index(gen_id)
                    .unwrap()
                    .expect("scoped_attribution_index");
                let d = h2
                    .latest_docstrings_until(&mut || false)
                    .unwrap()
                    .expect("docstrings");
                (e, s, a, d)
            });
            let t3 = scope.spawn(|| {
                let e = h3.generation_edges().unwrap().expect("edges");
                let s = h3
                    .generation_summary_snapshot(gen_id)
                    .unwrap()
                    .expect("summary_snapshot");
                let a = h3
                    .scoped_attribution_index(gen_id)
                    .unwrap()
                    .expect("scoped_attribution_index");
                let d = h3
                    .latest_docstrings_until(&mut || false)
                    .unwrap()
                    .expect("docstrings");
                (e, s, a, d)
            });
            let (e1, s1, a1, d1) = t1.join().unwrap();
            let (e2, s2, a2, d2) = t2.join().unwrap();
            let (e3, s3, a3, d3) = t3.join().unwrap();
            (e1, e2, e3, s1, s2, s3, a1, a2, a3, d1, d2, d3)
        });

        assert!(Arc::ptr_eq(&e1, &e2) && Arc::ptr_eq(&e1, &e3));
        assert!(Arc::ptr_eq(&s1, &s2) && Arc::ptr_eq(&s1, &s3));
        assert!(Arc::ptr_eq(&a1, &a2) && Arc::ptr_eq(&a1, &a3));
        assert!(Arc::ptr_eq(&d1, &d2) && Arc::ptr_eq(&d1, &d3));

        // Handle 1 triggers one lazy freshness walk; handle 2 and 3 reuse it
        // with zero duplicate working-tree traversals.
        let v1 = h1.query_source_freshness();
        assert_eq!(v1.fresh, Some(true), "{v1:?}");
        assert_eq!(h1.lazy_walk_count(), 1);
        let v2 = h2.query_source_freshness();
        assert_eq!(v2.fresh, Some(true), "{v2:?}");
        assert_eq!(h2.lazy_walk_count(), 1);
        let v3 = h3.query_source_freshness();
        assert_eq!(v3.fresh, Some(true), "{v3:?}");
        assert_eq!(h3.lazy_walk_count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_fts_clears_all_shared_caches_without_lock_order_deadlock() {
        let (dir, db, gen_id) = build_fixture_store("repair");

        let primary = Store::open(&db).unwrap();
        let mut reader = Store::open_read_only(&db).unwrap();
        reader.share_caches_from(&primary);

        let edges_before = reader.generation_edges().unwrap().expect("edges");
        let summary_before = reader
            .generation_summary_snapshot(gen_id)
            .unwrap()
            .expect("summary_snapshot");
        let attr_before = reader
            .scoped_attribution_index(gen_id)
            .unwrap()
            .expect("scoped_attribution_index");
        let docs_before = reader
            .latest_docstrings_until(&mut || false)
            .unwrap()
            .expect("docstrings");

        // Concurrent reader probing summary_snapshot & scoped_attribution_index
        // while primary runs repair_fts must never deadlock (strict lock order:
        // conn -> SharedGenerationCaches).
        std::thread::scope(|scope| {
            let r = &reader;
            let reader_thread = scope.spawn(move || {
                for _ in 0..8 {
                    let _ = r.generation_summary_snapshot(gen_id);
                    let _ = r.scoped_attribution_index(gen_id);
                }
            });
            primary.repair_fts().unwrap();
            reader_thread.join().unwrap();
        });

        // After repair_fts completes, a clean repair must have cleared all four
        // shared heavy caches (run one final repair to assert post-repair empty
        // state deterministically after the concurrent reader exits).
        primary.repair_fts().unwrap();

        let edges_after = reader.generation_edges().unwrap().expect("edges");
        let summary_after = reader
            .generation_summary_snapshot(gen_id)
            .unwrap()
            .expect("summary_snapshot");
        let attr_after = reader
            .scoped_attribution_index(gen_id)
            .unwrap()
            .expect("scoped_attribution_index");
        let docs_after = reader
            .latest_docstrings_until(&mut || false)
            .unwrap()
            .expect("docstrings");

        assert!(!Arc::ptr_eq(&edges_before, &edges_after));
        assert!(!Arc::ptr_eq(&summary_before, &summary_after));
        assert!(!Arc::ptr_eq(&attr_before, &attr_after));
        assert!(!Arc::ptr_eq(&docs_before, &docs_after));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
