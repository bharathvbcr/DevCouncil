//! End-to-end CLI tests for `devmap bloat` and `devmap intel`, including
//! parity with `code_graph.json` on a git repository with real commit history.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn temp_root(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock must be after epoch")
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "devmap-bloat-intel-{tag}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).expect("create fixture tree");
    root
}

fn write(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent");
    }
    fs::write(path, body).expect("write fixture file");
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "user.name=fixture",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_devmap_json(root: &Path, db: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .current_dir(root)
        .args(["--json", "--db"])
        .arg(db)
        .args(args)
        .output()
        .expect("run devmap");
    assert!(
        output.status.success(),
        "devmap {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid json output")
}

#[test]
fn cli_bloat_and_intel_match_code_graph_json_and_support_scoping() {
    let root = temp_root("e2e");
    let db = root.join("index.sqlite");

    let mut big_fn = String::from("def huge_worker(x):\n    acc = 0\n");
    for i in 0..45 {
        big_fn.push_str(&format!("    if x > {i}:\n        acc += x + {i}\n"));
    }
    big_fn.push_str("    return acc\n");
    write(&root, "src/core/hot.py", &big_fn);
    write(
        &root,
        "src/app/caller1.py",
        "from core.hot import huge_worker\n\ndef c1():\n    return huge_worker(1)\n",
    );
    write(
        &root,
        "src/app/caller2.py",
        "from core.hot import huge_worker\n\ndef c2():\n    return huge_worker(2)\n",
    );
    write(
        &root,
        "src/cyc/a.py",
        "from cyc.b import b_fn\n\ndef a_fn():\n    return b_fn()\n",
    );
    write(
        &root,
        "src/cyc/b.py",
        "from cyc.a import a_fn\n\ndef b_fn():\n    return 1\n",
    );

    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "initial"]);
    for rev in 1..=3 {
        let updated = format!("{big_fn}\n# rev {rev}\n");
        write(&root, "src/core/hot.py", &updated);
        git(&root, &["add", "src/core/hot.py"]);
        git(&root, &["commit", "-qm", &format!("touch hot {rev}")]);
    }

    run_devmap_json(&root, &db, &["build", root.to_str().unwrap()]);
    run_devmap_json(&root, &db, &["manifest", root.to_str().unwrap()]);

    let bloat = run_devmap_json(&root, &db, &["bloat", "--path", "src/core"]);
    let oversized = bloat["oversized_symbols"]["items"]
        .as_array()
        .expect("oversized items");
    assert!(
        oversized
            .iter()
            .any(|s| s["symbol_name"] == "huge_worker"
                && s["body_nodes"].as_u64().unwrap_or(0) >= 150),
        "expected huge_worker in bloat output: {bloat}"
    );
    assert!(bloat["measured_symbols"].as_u64().unwrap_or(0) >= 1);

    let intel = run_devmap_json(&root, &db, &["intel", "--budget", "16000"]);
    let graph_path = devmap_extract::paths::code_graph_path(&root);
    let graph: Value =
        serde_json::from_str(&fs::read_to_string(&graph_path).expect("read code_graph.json"))
            .expect("parse code_graph.json");

    assert_eq!(intel["hotspots_computed"], Value::Bool(true));
    assert_eq!(intel["god_nodes"]["items"], graph["meta"]["god_nodes"]);
    assert_eq!(
        intel["circular_imports"]["items"],
        graph["meta"]["circular_imports"]
    );
    assert_eq!(intel["hotspots"]["items"], graph["meta"]["hotspots"]);

    // Kind-filtered query returns only the requested section.
    let only_cycles = run_devmap_json(
        &root,
        &db,
        &["intel", "--kind", "circular_imports", "--path", "src/cyc"],
    );
    assert_eq!(
        only_cycles["circular_imports"]["items"]
            .as_array()
            .expect("cycles")
            .len(),
        1
    );
    assert!(only_cycles["god_nodes"]["items"]
        .as_array()
        .expect("god_nodes")
        .is_empty());
}
