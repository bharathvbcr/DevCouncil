//! Daemon resolution-reuse sharing tests.
//!
//! Pins that `Daemon::drain_pending_batch` shares the per-file resolution reuse
//! cache with `devmap-cli` via `devmap_store::reuse_cache`:
//!
//! 1. An initial drain writes per-file reuse blobs and binds `generation.json`
//!    to the newly committed generation.
//! 2. A subsequent drain after editing a single unrelated file reuses the
//!    cached blobs for unchanged files, updates `generation.json` to the new
//!    generation, and leaves the store with the exact same edges as a fresh
//!    cold drain.
//! 3. After a daemon drain, `devmap_store::reuse_cache::load_resolution_reuse`
//!    sees a bound cache ready for the next CLI build or daemon drain.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_serve::Daemon;
use devmap_store::reuse_cache::{
    check_reuse_binding, load_resolution_reuse, reuse_binding_path, reuse_dir, ChangedFileState,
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
    let cache_dir = reuse_dir(&fixture.root);
    assert!(
        reuse_binding_path(&cache_dir).exists(),
        "initial daemon drain must bind generation.json in the reuse cache"
    );
    assert!(
        check_reuse_binding(&cache_dir, &store).is_ok(),
        "reuse cache must be bound to the committed generation after initial drain: {:?}",
        check_reuse_binding(&cache_dir, &store)
    );

    // Edit an unrelated file and drain again.
    fs::write(fixture.root.join("z.py"), "def z():\n    return 2\n").unwrap();
    fixture.enqueue("z.py");
    assert_eq!(fixture.daemon().drain_pending_batch().unwrap(), 1);

    let gen2 = store.latest_generation_id().unwrap().unwrap();
    assert!(gen2 > gen1, "second drain must commit a new generation");
    assert!(
        check_reuse_binding(&cache_dir, &store).is_ok(),
        "reuse cache must be rebound to the new generation after incremental drain: {:?}",
        check_reuse_binding(&cache_dir, &store)
    );

    // A subsequent CLI build / daemon drain loading the reuse cache when
    // `z.py` is affected must find the other 3 unchanged files warm in the cache.
    let extractions = store.latest_extractions().unwrap();
    // Cached blobs are also validated against the recorded resolver index
    // dependencies, so the check needs the indexes this tree builds.
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let change_state = ChangedFileState {
        changed: BTreeSet::from(["z.py".to_string()]),
        can_reuse: true,
        can_narrow_write: true,
    };
    let loaded = load_resolution_reuse(
        &fixture.root,
        &store,
        &resolver,
        &extractions,
        Some(&change_state),
        false,
        false,
        false,
        &ResolutionLimits::default(),
    )
    .unwrap();
    assert_eq!(
        loaded.files.len(),
        3,
        "all 3 unaffected files must be warm in the reuse cache after daemon drain, diagnostics: {:?}",
        loaded.diagnostics
    );
    assert!(
        loaded.diagnostics.is_empty(),
        "unexpected reuse diagnostics after daemon drain: {:?}",
        loaded.diagnostics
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
        "incremental daemon drain with reuse must produce identical edges to a cold drain"
    );
}
