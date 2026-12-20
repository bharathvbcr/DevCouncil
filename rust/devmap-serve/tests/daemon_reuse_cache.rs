//! Daemon delta-sidecar sharing tests.
//!
//! Pins that `Daemon::drain_pending_batch` shares the 2-file delta sidecars
//! (`resolver-index.bin.zst`, `resolution-meta.bin.zst`) with `devmap-cli` via
//! `devmap_store::reuse_cache`, with zero `resolution-reuse-*` directories:
//!
//! 1. An initial drain writes the 2-file delta sidecar set and binds
//!    `generation.json` + `sidecar-stamp.json` + `budget.json` to the newly
//!    committed generation.
//! 2. A subsequent cold daemon drain after editing a single unrelated file
//!    reuses the delta sidecars + SQLite edges, updates `generation.json` to
//!    the new generation, and leaves the store with the exact same edges as a
//!    fresh cold drain.
//! 3. After a daemon drain, `devmap_store::reuse_cache::check_delta_sidecars_eligible`
//!    sees a bound delta sidecar cache ready for the next CLI build or daemon drain.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_resolve::ResolutionLimits;
use devmap_serve::Daemon;
use devmap_store::reuse_cache::{
    check_delta_sidecars_eligible, check_reuse_binding, delta_reuse_dir, reuse_binding_path,
    BUDGET_RECEIPT_FILE, RESOLUTION_META_SIDECAR, RESOLVER_INDEX_SIDECAR, SIDECAR_STAMP_FILE,
};
use devmap_store::Store;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-daemon-reuse-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

struct Fixture {
    dir: PathBuf,
    root: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let dir = tmp_dir(label);
        let root = dir.join("repo");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("lib.py"), "def helper():\n    return 1\n").unwrap();
        fs::write(
            root.join("app.py"),
            "from lib import helper\n\n\ndef main():\n    return helper()\n",
        )
        .unwrap();
        fs::write(root.join("other.py"), "def g():\n    return 1\n").unwrap();
        fs::write(root.join("z.py"), "def z():\n    return 1\n").unwrap();
        Self {
            db: dir.join("devmap.sqlite"),
            root,
            dir,
        }
    }

    fn daemon(&self) -> Daemon {
        Daemon::new(Store::open(&self.db).unwrap(), self.root.clone())
    }

    fn store(&self) -> Store {
        Store::open(&self.db).unwrap()
    }

    fn enqueue(&self, file: &str) {
        self.store()
            .enqueue_pending_paths(&[self.root.join(file).to_string_lossy().into_owned()])
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn daemon_drain_persists_and_reuses_resolution_cache_across_incremental_edits() {
    let fixture = Fixture::new("incremental");
    for file in ["lib.py", "app.py", "other.py", "z.py"] {
        fixture.enqueue(file);
    }
    assert_eq!(fixture.daemon().drain_pending_batch().unwrap(), 4);

    let store = fixture.store();
    let gen1 = store.latest_generation_id().unwrap().unwrap();
    let cache_dir = delta_reuse_dir(&fixture.root);
    assert!(
        reuse_binding_path(&cache_dir).exists(),
        "initial daemon drain must bind generation.json in the delta reuse cache"
    );
    assert!(
        check_reuse_binding(&cache_dir, &store).is_ok(),
        "delta reuse cache must be bound to the committed generation after initial drain: {:?}",
        check_reuse_binding(&cache_dir, &store)
    );
    assert!(
        check_delta_sidecars_eligible(&fixture.root, &store, &ResolutionLimits::default()).is_ok(),
        "delta sidecars must be eligible after initial drain: {:?}",
        check_delta_sidecars_eligible(&fixture.root, &store, &ResolutionLimits::default())
    );
    let actual_files: BTreeSet<String> = fs::read_dir(&cache_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let expected_files: BTreeSet<String> = [
        RESOLVER_INDEX_SIDECAR,
        RESOLUTION_META_SIDECAR,
        BUDGET_RECEIPT_FILE,
        SIDECAR_STAMP_FILE,
        "generation.json",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(
        actual_files, expected_files,
        "delta reuse dir must contain only the 2 sidecars plus metadata"
    );
    let state_dir = devmap_extract::paths::state_dir(&fixture.root);
    let has_legacy_reuse_dir = fs::read_dir(&state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("resolution-reuse-"))
        });
    assert!(
        !has_legacy_reuse_dir,
        "daemon drain must not create any legacy resolution-reuse-* directory"
    );

    // Edit an unrelated file and drain again with a fresh cold Daemon.
    fs::write(fixture.root.join("z.py"), "def z():\n    return 2\n").unwrap();
    fixture.enqueue("z.py");
    assert_eq!(fixture.daemon().drain_pending_batch().unwrap(), 1);

    let gen2 = store.latest_generation_id().unwrap().unwrap();
    assert!(gen2 > gen1, "second drain must commit a new generation");
    assert!(
        check_reuse_binding(&cache_dir, &store).is_ok(),
        "delta reuse cache must be rebound to the new generation after incremental drain: {:?}",
        check_reuse_binding(&cache_dir, &store)
    );
    assert!(
        check_delta_sidecars_eligible(&fixture.root, &store, &ResolutionLimits::default()).is_ok(),
        "delta sidecars must remain eligible for the next CLI build or daemon drain: {:?}",
        check_delta_sidecars_eligible(&fixture.root, &store, &ResolutionLimits::default())
    );

    // Graph parity: compare against a fresh cold daemon drain of the exact same tree.
    let cold = Fixture::new("cold");
    fs::write(cold.root.join("z.py"), "def z():\n    return 2\n").unwrap();
    for file in ["lib.py", "app.py", "other.py", "z.py"] {
        cold.enqueue(file);
    }
    assert_eq!(cold.daemon().drain_pending_batch().unwrap(), 4);
    assert_eq!(
        store.latest_edges_for_test().unwrap(),
        cold.store().latest_edges_for_test().unwrap(),
        "incremental daemon drain with delta sidecars must produce identical edges to a cold drain"
    );
}

#[test]
fn warm_daemon_reuses_workspace_state_and_incremental_analysis() {
    let fixture = Fixture::new("warm-inc");
    let daemon = fixture.daemon();

    // 1. Initial full build warms the workspace cache.
    let cold_json = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(cold_json["warm_daemon"], serde_json::json!(true));
    assert_eq!(cold_json["warm_cache_hit"], serde_json::json!(false));
    assert_eq!(daemon.warm_cache().stats().entries, 1);

    // 2. Local edit on z.py hits the warm cache and runs incremental analysis.
    fs::write(
        fixture.root.join("z.py"),
        "def z():\n    return 2\n# warm edit\n",
    )
    .unwrap();
    let inc_json = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(inc_json["warm_daemon"], serde_json::json!(true));
    assert_eq!(inc_json["warm_cache_hit"], serde_json::json!(true));
    assert_eq!(inc_json["incremental_analysis"], serde_json::json!(true));
    let stats = daemon.warm_cache().stats();
    assert!(stats.hits >= 1, "expected warm cache hit, stats={stats:?}");
    assert!(
        stats.incremental_analyses >= 1,
        "expected incremental analysis, stats={stats:?}"
    );

    // 3. Full parity with a fresh cold daemon on the identical tree.
    let cold_fixture = Fixture::new("warm-inc-cold");
    fs::write(
        cold_fixture.root.join("z.py"),
        "def z():\n    return 2\n# warm edit\n",
    )
    .unwrap();
    let cold_daemon = cold_fixture.daemon();
    cold_daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();

    let warm_store = fixture.store();
    let cold_store = cold_fixture.store();
    assert_eq!(
        warm_store.latest_edges_for_test().unwrap(),
        cold_store.latest_edges_for_test().unwrap(),
        "warm incremental build edges must match cold build"
    );
    assert_eq!(
        serde_json::to_string(&warm_store.latest_analysis().unwrap()).unwrap(),
        serde_json::to_string(&cold_store.latest_analysis().unwrap()).unwrap(),
        "warm incremental build analysis must match cold build"
    );

    // 4. --full request inside warm daemon falls back cleanly to full analysis.
    let full_json = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(full_json["incremental_analysis"], serde_json::json!(false));
    assert!(daemon.warm_cache().stats().full_fallbacks >= 1);

    // 5. Manifest change triggers full fallback cleanly.
    fs::write(
        fixture.root.join("pyproject.toml"),
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("z.py"),
        "def z():\n    return 3\n# after manifest\n",
    )
    .unwrap();
    let manifest_json = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(
        manifest_json["incremental_analysis"],
        serde_json::json!(false),
        "manifest change must fall back to full analysis"
    );
}

#[test]
fn warm_daemon_enforces_memory_cap_and_idle_eviction() {
    // 1. Tight memory cap (1 byte) refuses retention and counts eviction.
    let capped = Fixture::new("warm-cap");
    let capped_daemon = capped.daemon().with_warm_state_memory_cap(1);
    capped_daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    let cap_stats = capped_daemon.warm_cache().stats();
    assert_eq!(cap_stats.entries, 0, "oversized entry must not be retained");
    assert!(
        cap_stats.memory_cap_evictions >= 1,
        "expected memory_cap_evictions >= 1, got {cap_stats:?}"
    );

    // 2. Idle timeout evicts warm state once idle period elapses.
    let idle = Fixture::new("warm-idle");
    let idle_daemon = idle
        .daemon()
        .with_warm_state_idle_timeout(std::time::Duration::from_millis(25));
    idle_daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(idle_daemon.warm_cache().stats().entries, 1);
    std::thread::sleep(std::time::Duration::from_millis(40));
    let evicted = idle_daemon.warm_cache().evict_idle();
    assert_eq!(evicted, 1, "idle warm state must be evicted after timeout");
    assert_eq!(idle_daemon.warm_cache().stats().entries, 0);
    assert!(idle_daemon.warm_cache().stats().idle_evictions >= 1);
}
