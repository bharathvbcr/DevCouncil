//! End-to-end CLI tests for delegated incremental builds over `devmap-serve` IPC.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use devmap_serve::default_ipc_path_for;
use devmap_store::Store;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn unique_dir(tag: &str) -> PathBuf {
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-cli-delegated-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp repo");
    dir
}

fn devmap_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

fn default_db_for(root: &Path) -> PathBuf {
    let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    devmap_extract::paths::store_path(canon)
}

fn seed_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::write(
        root.join("src/lib.rs"),
        "pub mod math;\npub mod app;\npub fn entry() -> i32 { app::run() }\n",
    )
    .expect("write lib.rs");
    fs::write(
        root.join("src/math.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn mul(a: i32, b: i32) -> i32 { a * b }\n",
    )
    .expect("write math.rs");
    fs::write(
        root.join("src/app.rs"),
        "use crate::math::add;\npub fn run() -> i32 { add(1, 2) }\n",
    )
    .expect("write app.rs");
    fs::write(
        root.join("src/util.py"),
        "def helper(x):\n    return x + 1\ndef caller():\n    return helper(2)\n",
    )
    .expect("write util.py");
}

fn run_build_json(root: &Path, extra_args: &[&str]) -> serde_json::Value {
    let mut cmd = Command::new(devmap_bin());
    cmd.arg("--root")
        .arg(root)
        .arg("--json")
        .arg("build")
        .args(extra_args);
    let out = cmd.output().expect("spawn devmap build");
    assert!(
        out.status.success(),
        "devmap build failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid JSON from devmap build: {err}\nstdout={}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn edge_tuples(db: &Path) -> Vec<(String, String, String, String)> {
    let store = Store::open(db).expect("open store");
    let mut edges: Vec<(String, String, String, String)> = store
        .latest_edges(0.0)
        .expect("read edges")
        .into_iter()
        .map(|e| {
            (
                e.source_file,
                e.source_symbol,
                e.target_file,
                e.target_symbol,
            )
        })
        .collect();
    edges.sort();
    edges
}

#[test]
fn incremental_build_delegates_to_running_daemon_and_matches_full_parity() {
    let root = unique_dir("ipc");
    seed_repo(&root);
    let db = default_db_for(&root);
    let ipc_path = default_ipc_path_for(&root);
    let _ = fs::remove_file(&ipc_path);

    let child = Command::new(devmap_bin())
        .arg("--root")
        .arg(&root)
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn devmap serve");
    let _guard = ChildGuard(child);

    // Wait for the daemon IPC socket to appear.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ipc_path.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon IPC socket {} did not appear",
            ipc_path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // 1. First incremental build delegates to the running daemon.
    // (`devmap serve` may have already built generation 1 on startup, so
    // `unchanged` can be true or false here.)
    let res1 = run_build_json(&root, &[]);
    assert_eq!(res1["delegated"].as_bool(), Some(true), "res1={res1}");
    let gen1 = res1["generation_id"].as_i64().expect("gen1");
    assert!(gen1 >= 1);
    let files1 = res1["files_indexed"]
        .as_u64()
        .or_else(|| res1["files"].as_u64());
    assert_eq!(files1, Some(4), "res1={res1}");

    // 2. Second build with no edits delegates and returns unchanged=true.
    let res2 = run_build_json(&root, &[]);
    assert_eq!(res2["delegated"].as_bool(), Some(true), "res2={res2}");
    assert_eq!(res2["unchanged"].as_bool(), Some(true), "res2={res2}");
    assert_eq!(res2["generation_id"].as_i64(), Some(gen1));

    // 3. Edit a file and add a new file -> delegated incremental build updates graph.
    fs::write(
        root.join("src/app.rs"),
        "use crate::math::{add, mul};\npub fn run() -> i32 { mul(add(1, 2), 3) }\n",
    )
    .expect("edit app.rs");
    fs::write(
        root.join("src/extra.py"),
        "from util import helper\ndef run_extra():\n    return helper(7)\n",
    )
    .expect("add extra.py");

    let res3 = run_build_json(&root, &[]);
    assert_eq!(res3["delegated"].as_bool(), Some(true), "res3={res3}");
    assert_eq!(res3["unchanged"].as_bool(), Some(false), "res3={res3}");
    let gen3 = res3["generation_id"].as_i64().expect("gen3");
    assert!(gen3 > gen1);
    assert_eq!(res3["files_indexed"].as_u64(), Some(5));
    let delegated_edges = edge_tuples(&db);

    // 4. `--full` bypasses delegation and produces identical graph edges.
    let res_full = run_build_json(&root, &["--full"]);
    assert_ne!(
        res_full.get("delegated").and_then(|v| v.as_bool()),
        Some(true),
        "--full must bypass daemon delegation: {res_full}"
    );
    let full_edges = edge_tuples(&db);
    assert_eq!(
        delegated_edges, full_edges,
        "delegated incremental build must match --full graph parity"
    );

    drop(_guard);
    let _ = fs::remove_file(&ipc_path);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn incremental_build_falls_back_cleanly_when_no_daemon_is_running() {
    let root = unique_dir("fallback");
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::write(root.join("src/lib.rs"), "pub fn greet() -> i32 { 42 }\n").expect("write lib.rs");
    fs::write(root.join("src/util.py"), "def helper():\n    return 1\n").expect("write util.py");

    let ipc_path = default_ipc_path_for(&root);
    let _ = fs::remove_file(&ipc_path);

    let res = run_build_json(&root, &[]);
    assert_ne!(
        res.get("delegated").and_then(|v| v.as_bool()),
        Some(true),
        "build without daemon must fall back to local path: {res}"
    );
    assert_eq!(res["files_indexed"].as_u64(), Some(2));
    assert!(res["generation_id"].as_i64().unwrap_or(0) >= 1);

    let _ = fs::remove_dir_all(&root);
}
