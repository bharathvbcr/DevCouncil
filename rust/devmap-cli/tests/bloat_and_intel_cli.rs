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

    // Top-level CompositeCompleteness contract on clean CLI JSON for neighbors, bloat, and intel.
    let neighbors = run_devmap_json(&root, &db, &["neighbors", "huge_worker"]);
    for (name, payload) in [
        ("neighbors", &neighbors),
        ("bloat", &bloat),
        ("intel", &intel),
    ] {
        assert!(
            payload["truncated"].is_boolean(),
            "{name} must expose top-level boolean truncated: {payload}"
        );
        assert!(
            payload["source_freshness"].is_object(),
            "{name} must expose top-level source_freshness: {payload}"
        );
        assert!(
            payload.get("walk_incomplete").is_none(),
            "clean {name} must omit walk_incomplete: {payload}"
        );
        assert!(
            payload.get("honesty").is_none(),
            "clean {name} must omit empty honesty: {payload}"
        );
    }
}

#[test]
fn cli_bloat_and_intel_render_corpus_honesty_caveats_on_partial_parse() {
    let root = temp_root("partial-corpus");
    let db = root.join("index.sqlite");

    write(&root, "src/ok.py", "def healthy():\n    return 1\n");
    // Unparseable Python triggers AnalysisStatus::Partial in extraction coverage.
    write(
        &root,
        "src/broken.py",
        "def broken(:\n    if ???:\n        return ((((\n",
    );

    run_devmap_json(&root, &db, &["build", root.to_str().unwrap()]);

    for cmd in ["bloat", "intel"] {
        let json_out = run_devmap_json(&root, &db, &[cmd]);
        assert!(
            json_out["walk_incomplete"]
                .as_str()
                .is_some_and(|s| s.contains("partial")),
            "{cmd} --json must expose top-level partial corpus walk_incomplete: {json_out}"
        );
        assert!(
            json_out["honesty"]["caveats"]
                .as_array()
                .is_some_and(|c| !c.is_empty()),
            "{cmd} --json must expose top-level honesty caveats: {json_out}"
        );

        let text_output = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .current_dir(&root)
            .args(["--db"])
            .arg(&db)
            .arg(cmd)
            .output()
            .expect("run devmap text mode");
        assert!(
            text_output.status.success(),
            "devmap {cmd} failed: {}",
            String::from_utf8_lossy(&text_output.stderr)
        );
        let stdout = String::from_utf8_lossy(&text_output.stdout);
        assert!(
            stdout.contains("warning:") && stdout.contains("partial"),
            "{cmd} text output must render corpus honesty warning:\n{stdout}"
        );
    }
}

#[test]
fn cli_five_check_and_composite_commands_emit_completeness_and_text_footers() {
    let root = temp_root("five-reports-completeness");
    let db = root.join("index.sqlite");

    // Initialize a real git repo so `diff-check` has a valid `<since>..HEAD` range.
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);

    // Two mutually importing packages create a cycle and boundary violations for `arch-check --limit 1`.
    write(
        &root,
        ".devcouncil/boundaries.toml",
        r#"
[defaults]
granularity = "directory"
min_confidence = 0.0
default_layer_checks = false

[[rules]]
from = "pkg_a"
to = "pkg_b"
action = "deny"
reason = "pkg_a must not depend on pkg_b"
"#,
    );
    write(
        &root,
        "pkg_a/one.py",
        "from pkg_b.one import b1, b2\n\ndef a1():\n    return b1() + b2()\n",
    );
    write(
        &root,
        "pkg_b/one.py",
        "from pkg_a.one import a1\n\ndef b1():\n    return 1\n\ndef b2():\n    return a1()\n",
    );
    write(
        &root,
        "tests/test_a.py",
        "from pkg_a.one import a1\n\ndef test_a1():\n    assert a1() == 1\n",
    );
    git(&["add", "."]);
    git(&["commit", "-m", "base"]);
    let base_sha = git(&["rev-parse", "HEAD"]);

    write(
        &root,
        "pkg_a/one.py",
        "from pkg_b.one import b1, b2\n\ndef a1():\n    return b1() + b2() + 1\n",
    );
    git(&["add", "."]);
    git(&["commit", "-m", "head"]);

    run_devmap_json(&root, &db, &["build", root.to_str().unwrap()]);

    // 1. Clean JSON completeness contract across all 5 commands.
    let arch_json = run_devmap_json(&root, &db, &["arch-check"]);
    let diff_json = run_devmap_json(&root, &db, &["diff-check", "--since", &base_sha]);
    let diag_json = run_devmap_json(&root, &db, &["diagnostics", "--no-churn"]);
    let affected_json = run_devmap_json(&root, &db, &["affected", "a1"]);
    let preview_file = root.join("candidate.py");
    std::fs::write(
        &preview_file,
        "from pkg_b.one import b1, b2\n\ndef a1():\n    return b1() + b2() + 2\n",
    )
    .expect("write candidate.py");
    let preview_json = run_devmap_json(
        &root,
        &db,
        &[
            "preview",
            "--file",
            "pkg_a/one.py",
            "--content",
            preview_file.to_str().unwrap(),
        ],
    );

    for (name, payload) in [
        ("arch-check", &arch_json),
        ("diff-check", &diff_json),
        ("diagnostics", &diag_json),
        ("preview", &preview_json),
        ("affected", &affected_json),
    ] {
        assert!(
            payload["truncated"].is_boolean(),
            "{name} --json must expose top-level boolean truncated: {payload}"
        );
        assert!(
            payload["source_freshness"].is_object(),
            "{name} --json must expose top-level source_freshness: {payload}"
        );
        assert!(
            payload.get("walk_incomplete").is_none(),
            "clean {name} --json must omit walk_incomplete: {payload}"
        );
        assert!(
            payload.get("honesty").is_none(),
            "clean {name} --json must omit empty honesty: {payload}"
        );
    }

    // 2. `arch-check --limit 1` sets `truncated: true` in JSON and prints omitted counts in text mode.
    let arch_limited_json = run_devmap_json(&root, &db, &["arch-check", "--limit", "1"]);
    assert_eq!(
        arch_limited_json["truncated"],
        serde_json::json!(true),
        "arch-check --limit 1 must set top-level truncated=true when violations exceed limit: {arch_limited_json}"
    );
    let arch_limited_text = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .current_dir(&root)
        .args(["--db"])
        .arg(&db)
        .args(["arch-check", "--limit", "1"])
        .output()
        .expect("run devmap arch-check --limit 1");
    assert!(
        arch_limited_text.status.success(),
        "arch-check --limit 1 failed: {}",
        String::from_utf8_lossy(&arch_limited_text.stderr)
    );
    let arch_limited_stdout = String::from_utf8_lossy(&arch_limited_text.stdout);
    assert!(
        arch_limited_stdout.contains("omitted by --limit"),
        "arch-check text mode must report omitted items under --limit: {arch_limited_stdout}"
    );

    // 3. Make the working tree stale after build and verify text mode emits freshness warning for arch-check, diff-check, and preview.
    write(
        &root,
        "pkg_b/one.py",
        "from pkg_a.one import a1\n\ndef b1():\n    return 99\n\ndef b2():\n    return a1()\n",
    );

    for (label, args) in [
        ("arch-check", vec!["arch-check".to_string()]),
        (
            "diff-check",
            vec!["diff-check".to_string(), "--since".to_string(), base_sha],
        ),
        (
            "preview",
            vec![
                "preview".to_string(),
                "--file".to_string(),
                "pkg_a/one.py".to_string(),
                "--content".to_string(),
                preview_file.to_str().unwrap().to_string(),
            ],
        ),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .current_dir(&root)
            .args(["--db"])
            .arg(&db)
            .args(&args)
            .output()
            .expect("run devmap text mode");
        assert!(
            out.status.success(),
            "devmap {label} text mode failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains("stale") || combined.contains("changed since"),
            "devmap {label} text mode must emit source_freshness warning on stale store: {combined}"
        );
    }
}
