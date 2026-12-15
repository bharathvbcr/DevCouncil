//! End-to-end tests for `devmap arch-check`, `.devcouncil/boundaries.toml`,
//! generation-over-generation structural diffs, `devmap history` metrics, and
//! `code_graph.json` `subsystem_cycles` emission.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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
        "devmap-arch-check-{tag}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create temp root");
    root
}

fn run_devmap(root: &Path, db: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devmap"))
        .current_dir(root)
        .env("DEVMAP_AUTOSPAWN", "0")
        .args(["--progress", "never", "--db"])
        .arg(db)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("devmap {args:?} failed to launch: {err}"))
}

fn build(root: &Path, db: &Path) {
    let out = run_devmap(root, db, &["--json", "build", root.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "devmap build failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn arch_check_enforces_boundaries_strict_mode_and_is_deterministic() {
    let root = temp_root("boundaries");
    let db = root.join("index.sqlite");

    fs::create_dir_all(root.join("pkg/ui")).unwrap();
    fs::create_dir_all(root.join("pkg/storage")).unwrap();
    fs::create_dir_all(root.join(".devcouncil")).unwrap();

    fs::write(
        root.join("pkg/storage/repo.py"),
        "def load_record():\n    return 1\n",
    )
    .unwrap();
    fs::write(
        root.join("pkg/ui/view.py"),
        "from pkg.storage.repo import load_record\n\ndef render():\n    return load_record()\n",
    )
    .unwrap();
    fs::write(
        root.join(".devcouncil/boundaries.toml"),
        r#"
[defaults]
min_confidence = 0.9

[[subsystems]]
name = "ui"
globs = ["pkg/ui/**"]

[[subsystems]]
name = "storage"
globs = ["pkg/storage/**"]

[[rules]]
from = "ui"
to = "storage"
action = "deny"
reason = "UI must not import storage directly"
"#,
    )
    .unwrap();

    build(&root, &db);

    // Strict mode must exit non-zero while still emitting valid JSON on stdout.
    let strict_out = run_devmap(&root, &db, &["--json", "arch-check", "--strict"]);
    assert!(
        !strict_out.status.success(),
        "strict mode must fail on boundary violation"
    );
    let report: Value = serde_json::from_slice(&strict_out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON: {e}: {}",
            String::from_utf8_lossy(&strict_out.stdout)
        )
    });
    assert_eq!(report["available"], Value::Bool(true), "report: {report}");
    assert_eq!(report["passed"], Value::Bool(false));
    assert!(
        report["boundary_violations_total"].as_u64().unwrap_or(0) >= 1,
        "expected boundary violation: {report}"
    );
    assert_eq!(
        report["boundary_violations"][0]["edge"]["source_subsystem"],
        "ui"
    );
    assert_eq!(
        report["boundary_violations"][0]["edge"]["target_subsystem"],
        "storage"
    );
    assert_eq!(
        report["boundary_violations"][0]["reason"],
        "UI must not import storage directly"
    );

    // Determinism: two consecutive non-strict JSON runs emit identical bytes.
    let run1 = run_devmap(&root, &db, &["--json", "arch-check"]);
    let run2 = run_devmap(&root, &db, &["--json", "arch-check"]);
    assert!(run1.status.success() && run2.status.success());
    assert_eq!(
        run1.stdout, run2.stdout,
        "arch-check JSON output must be deterministic across runs"
    );

    // Remove the forbidden dependency and rebuild: strict mode now passes.
    fs::write(
        root.join("pkg/ui/view.py"),
        "def render():\n    return 42\n",
    )
    .unwrap();
    build(&root, &db);

    let pass_out = run_devmap(&root, &db, &["--json", "arch-check", "--strict"]);
    assert!(
        pass_out.status.success(),
        "strict mode should pass after removing forbidden edge: stdout={} stderr={}",
        String::from_utf8_lossy(&pass_out.stdout),
        String::from_utf8_lossy(&pass_out.stderr)
    );
    let pass_report: Value = serde_json::from_slice(&pass_out.stdout).unwrap();
    assert_eq!(pass_report["passed"], Value::Bool(true));
    assert_eq!(pass_report["boundary_violations_total"], 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn history_deltas_and_since_diff_track_introduced_subsystem_cycle_and_code_graph() {
    let root = temp_root("cycle-diff");
    let db = root.join("index.sqlite");

    fs::create_dir_all(root.join("svc/alpha")).unwrap();
    fs::create_dir_all(root.join("svc/beta")).unwrap();

    // Generation 1: one-way dependency alpha -> beta (no cycle).
    fs::write(root.join("svc/beta/b.py"), "def beta_fn():\n    return 1\n").unwrap();
    fs::write(
        root.join("svc/alpha/a.py"),
        "from svc.beta.b import beta_fn\n\ndef alpha_fn():\n    return beta_fn()\n",
    )
    .unwrap();
    build(&root, &db);

    // Generation 2: beta now also calls alpha, introducing a subsystem cycle.
    fs::write(
        root.join("svc/beta/b.py"),
        "from svc.alpha.a import alpha_fn\n\ndef beta_fn():\n    return alpha_fn()\n",
    )
    .unwrap();
    build(&root, &db);

    // `devmap history --json` reports subsystem_cycles and +1 delta.
    let hist_out = run_devmap(&root, &db, &["--json", "history"]);
    assert!(
        hist_out.status.success(),
        "history failed: {}",
        String::from_utf8_lossy(&hist_out.stderr)
    );
    let hist: Value = serde_json::from_slice(&hist_out.stdout).unwrap();
    let entries = hist["history"].as_array().expect("history entries array");
    assert_eq!(entries.len(), 2, "expected 2 generations: {hist}");
    // History rows are returned newest-first.
    assert_eq!(entries[0]["generation_id"], 2);
    assert_eq!(entries[0]["subsystem_cycles"], 1);
    assert_eq!(entries[0]["delta"]["subsystem_cycles"], 1);
    assert_eq!(entries[1]["generation_id"], 1);
    assert_eq!(entries[1]["subsystem_cycles"], 0);
    assert!(
        entries[0]["cross_subsystem_edges"].as_i64().unwrap_or(0)
            > entries[1]["cross_subsystem_edges"].as_i64().unwrap_or(0),
        "expected cross_subsystem_edges to grow: {hist}"
    );

    // `devmap arch-check --since 1 --json` identifies the new cycle and added edge.
    let diff_out = run_devmap(&root, &db, &["--json", "arch-check", "--since", "1"]);
    assert!(
        diff_out.status.success(),
        "arch-check --since 1 failed: {}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let diff_report: Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert_eq!(diff_report["subsystem_cycles_total"], 1);
    let diff = &diff_report["diff"];
    assert_eq!(diff["baseline_generation"], 1);
    assert_eq!(diff["current_generation"], 2);
    assert_eq!(
        diff["new_cycles"].as_array().map(Vec::len),
        Some(1),
        "expected 1 new cycle in diff: {diff_report}"
    );
    assert_eq!(
        diff["resolved_cycles"].as_array().map(Vec::len),
        Some(0),
        "expected 0 resolved cycles in diff: {diff_report}"
    );
    assert!(
        !diff["added_cross_subsystem_edges"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected added cross-subsystem edges in diff: {diff_report}"
    );

    // `devmap manifest` emits subsystem_cycles + provenance counters in code_graph.json
    // alongside backward-compatible circular_imports.
    let manifest_out = run_devmap(&root, &db, &["--json", "manifest", root.to_str().unwrap()]);
    assert!(
        manifest_out.status.success(),
        "manifest failed: {}",
        String::from_utf8_lossy(&manifest_out.stderr)
    );
    let graph_path = devmap_extract::paths::code_graph_path(&root);
    let graph: Value =
        serde_json::from_str(&fs::read_to_string(&graph_path).unwrap()).expect("code_graph parses");
    assert!(
        graph["meta"]["circular_imports"].is_array(),
        "circular_imports must remain present: {}",
        graph["meta"]
    );
    let sub_cycles = graph["meta"]["subsystem_cycles"]
        .as_array()
        .expect("meta.subsystem_cycles array");
    assert_eq!(
        sub_cycles.len(),
        1,
        "expected 1 subsystem cycle in code_graph.json"
    );
    assert_eq!(
        graph["meta"]["devmap_rust"]["subsystem_cycles_computed"],
        true
    );
    assert_eq!(graph["meta"]["devmap_rust"]["subsystem_cycles_shown"], 1);
    assert_eq!(graph["meta"]["devmap_rust"]["subsystem_cycles_total"], 1);
    assert_eq!(
        graph["meta"]["devmap_rust"]["subsystem_cycles_truncated"],
        false
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn arch_check_limit_caps_violations_preserves_strict_verdict_and_wire_guidance() {
    let root = temp_root("limit-and-guidance");
    let db = root.join("index.sqlite");

    fs::create_dir_all(root.join("pkg/ui")).unwrap();
    fs::create_dir_all(root.join("pkg/storage")).unwrap();
    fs::create_dir_all(root.join(".devcouncil")).unwrap();

    fs::write(
        root.join("pkg/storage/repo.py"),
        "def load_a():\n    return 1\n\ndef load_b():\n    return 2\n\ndef load_c():\n    return 3\n",
    )
    .unwrap();
    fs::write(
        root.join("pkg/ui/view.py"),
        "from pkg.storage.repo import load_a, load_b, load_c\n\ndef render():\n    return load_a() + load_b() + load_c()\n",
    )
    .unwrap();
    fs::write(
        root.join(".devcouncil/boundaries.toml"),
        r#"
[defaults]
min_confidence = 0.9

[[subsystems]]
name = "ui"
globs = ["pkg/ui/**"]

[[subsystems]]
name = "storage"
globs = ["pkg/storage/**"]

[[rules]]
from = "ui"
to = "storage"
action = "deny"
reason = "UI must not depend on storage"
"#,
    )
    .unwrap();

    build(&root, &db);

    // `--limit 1` bounds `boundary_violations` to 1 while keeping totals exact and `--strict` failing.
    let limited_out = run_devmap(
        &root,
        &db,
        &["--json", "arch-check", "--limit", "1", "--strict"],
    );
    assert!(
        !limited_out.status.success(),
        "strict mode must still fail when --limit caps the returned violations"
    );
    let limited: Value = serde_json::from_slice(&limited_out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON: {e}: {}",
            String::from_utf8_lossy(&limited_out.stdout)
        )
    });
    assert_eq!(limited["passed"], Value::Bool(false));
    assert_eq!(
        limited["boundary_violations"].as_array().unwrap().len(),
        1,
        "expected boundary_violations capped at 1: {limited}"
    );
    assert!(
        limited["boundary_violations_total"].as_u64().unwrap_or(0) >= 2,
        "expected exact boundary_violations_total >= 2: {limited}"
    );

    // Wire-budget truncation on `arch-check` must cite `--limit` rather than generic fallback text.
    let trimmed_out = run_devmap(
        &root,
        &db,
        &["--json", "--max-json-bytes", "900", "arch-check"],
    );
    let stdout = String::from_utf8_lossy(&trimmed_out.stdout);
    assert!(
        stdout.contains("--limit"),
        "expected arch-check wire-budget output/refusal to cite --limit: {stdout}"
    );
    assert!(
        !stdout.contains("Ask for less"),
        "arch-check must not fall back to generic retry_guidance: {stdout}"
    );

    let _ = fs::remove_dir_all(&root);
}
