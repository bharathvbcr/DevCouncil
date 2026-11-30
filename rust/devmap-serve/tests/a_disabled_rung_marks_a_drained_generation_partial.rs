//! `DEVMAP_DISABLE_RUNG` is a measurement instrument, and `devmap build` marks a
//! store built under it `Partial` with the reason. The daemon builds production
//! generations too: its resync constructs a `Resolver` that reads the same
//! variable, and it persisted `Ok` for a generation resolved with a rung off.
//! A switch honoured by one surface and not the other is how a measurement
//! store passes as a map.
//!
//! One test, in its own process, because the variable is process state: the
//! unset direction runs first, then the variable is set and the same drain runs
//! again over a fresh tree.

use devmap_analyze::model::AnalysisStatus;
use devmap_serve::Daemon;
use devmap_store::Store;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn scratch(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "devmap-daemon-rung-{name}-{}-{stamp}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// The status the daemon's first drain over a two-file tree persisted.
fn status_after_a_drain(root: &Path) -> AnalysisStatus {
    std::fs::write(root.join("lib.py"), "def helper():\n    return 1\n").unwrap();
    std::fs::write(
        root.join("app.py"),
        "from lib import helper\n\n\ndef main():\n    return helper()\n",
    )
    .unwrap();
    let db_path = root.join("index.sqlite");
    let daemon = Daemon::new(Store::open(&db_path).unwrap(), root.to_path_buf());
    let reader = Store::open(&db_path).unwrap();
    reader
        .enqueue_pending_paths(&[
            root.join("lib.py").to_string_lossy().into_owned(),
            root.join("app.py").to_string_lossy().into_owned(),
        ])
        .unwrap();
    daemon.drain_pending_batch().unwrap();
    reader
        .latest_analysis()
        .unwrap()
        .expect("the drain persisted a generation")
        .status
}

#[test]
fn a_generation_resolved_with_a_rung_off_is_persisted_partial_by_the_daemon() {
    std::env::remove_var("DEVMAP_DISABLE_RUNG");
    let real_root = scratch("real");
    let real = status_after_a_drain(&real_root);
    assert!(
        matches!(real, AnalysisStatus::Ok),
        "a drain with no rung disabled stays Ok: got {real:?}"
    );

    std::env::set_var("DEVMAP_DISABLE_RUNG", "rust_type_path");
    let measured_root = scratch("measured");
    let measured = status_after_a_drain(&measured_root);
    std::env::remove_var("DEVMAP_DISABLE_RUNG");
    match measured {
        AnalysisStatus::Partial { reason } => assert!(
            reason.contains("rung `rust_type_path` disabled by `DEVMAP_DISABLE_RUNG`"),
            "the reason names the switch: {reason:?}"
        ),
        other => panic!("a measurement generation must not persist as {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&real_root);
    let _ = std::fs::remove_dir_all(&measured_root);
}
