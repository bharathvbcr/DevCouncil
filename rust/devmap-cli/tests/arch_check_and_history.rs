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

    // Determinism: two consecutive non-strict JSON runs emit identical bytes,
    // apart from `verified_age_ms`, which is a clock reading: how long ago the
    // sources were checked. It is blanked in the text, not by reparsing, so key
    // order and formatting are still compared.
    let run1 = run_devmap(&root, &db, &["--json", "arch-check"]);
    let run2 = run_devmap(&root, &db, &["--json", "arch-check"]);
    assert!(run1.status.success() && run2.status.success());
    let without_age = |stdout: &[u8]| {
        let text = String::from_utf8(stdout.to_vec()).expect("UTF-8 output");
        let report: Value = serde_json::from_str(&text).expect("JSON output");
        let age = report["source_freshness"]["verified_age_ms"]
            .as_u64()
            .unwrap_or_else(|| panic!("no verified_age_ms: {report}"));
        let field = format!("\"verified_age_ms\":{age}");
        assert_eq!(text.matches(&field).count(), 1, "{text}");
        text.replace(&field, "\"verified_age_ms\":_")
    };
    assert_eq!(
        without_age(&run1.stdout),
        without_age(&run2.stdout),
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
fn arch_check_granularity_default_layer_checks_and_build_history_parity() {
    let root = temp_root("granularity-layers");
    let db = root.join("index.sqlite");

    // Create a Rust crate with an intra-crate submodule cycle (`src/a.rs` <-> `src/db/b.rs`)
    // and a layer-inverting call from `rust/app-store` (data) to `rust/app-api` (api).
    fs::create_dir_all(root.join("rust/app-store/src/db")).unwrap();
    fs::create_dir_all(root.join("rust/app-api/src")).unwrap();

    fs::write(
        root.join("rust/Cargo.toml"),
        "[workspace]\nmembers = [\"app-store\", \"app-api\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        root.join("rust/app-store/Cargo.toml"),
        "[package]\nname = \"app-store\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("rust/app-api/Cargo.toml"),
        "[package]\nname = \"app-api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    fs::write(
        root.join("rust/app-api/src/handler.rs"),
        "pub fn handle_req() -> i32 {\n    1\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("rust/app-store/src/a.rs"),
        "use crate::db::b::query_db;\n\npub fn run_store() -> i32 {\n    query_db()\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("rust/app-store/src/db/b.rs"),
        "use crate::a::run_store;\nuse app_api::handler::handle_req;\n\npub fn query_db() -> i32 {\n    run_store() + handle_req()\n}\n",
    )
    .unwrap();

    build(&root, &db);

    // 1. Default `package` mode: 0 intra-crate cycles, non-strict exits 0 even with violation.
    let pkg_out = run_devmap(&root, &db, &["--json", "arch-check"]);
    assert!(
        pkg_out.status.success(),
        "non-strict arch-check must exit 0: stderr={}",
        String::from_utf8_lossy(&pkg_out.stderr)
    );
    let pkg_report: Value = serde_json::from_slice(&pkg_out.stdout).unwrap();
    assert_eq!(pkg_report["granularity"], "package");
    assert_eq!(pkg_report["subsystem_cycles_total"], 0);

    // 2. `devmap build` (`devmap history`) records identical counts as default `arch-check`.
    let hist_out = run_devmap(&root, &db, &["--json", "history"]);
    assert!(hist_out.status.success());
    let hist: Value = serde_json::from_slice(&hist_out.stdout).unwrap();
    let latest = &hist["history"][0];
    assert_eq!(
        latest["subsystem_cycles"],
        pkg_report["subsystem_cycles_total"]
    );
    assert_eq!(
        latest["boundary_violations"],
        pkg_report["boundary_violations_total"]
    );

    // 3. `--granularity directory` reproduces the intra-crate Rust submodule cycle.
    let dir_out = run_devmap(
        &root,
        &db,
        &["--json", "arch-check", "--granularity", "directory"],
    );
    assert!(dir_out.status.success());
    let dir_report: Value = serde_json::from_slice(&dir_out.stdout).unwrap();
    assert_eq!(dir_report["granularity"], "directory");
    assert_eq!(dir_report["subsystem_cycles_total"], 1);

    // 4. `--granularity layer` groups by inferred architectural layer.
    let layer_out = run_devmap(
        &root,
        &db,
        &["--json", "arch-check", "--granularity", "layer"],
    );
    assert!(layer_out.status.success());
    let layer_report: Value = serde_json::from_slice(&layer_out.stdout).unwrap();
    assert_eq!(layer_report["granularity"], "layer");
    assert_eq!(layer_report["subsystem_cycles_total"], 0);

    // 5. Add a Python data -> api inversion to guarantee a resolved cross-layer edge,
    //    verify default_layer_direction fires, then verify `default_layer_checks = false` disables it.
    fs::create_dir_all(root.join("pkg/api")).unwrap();
    fs::create_dir_all(root.join("pkg/store")).unwrap();
    fs::write(
        root.join("pkg/api/routes.py"),
        "def endpoint():\n    return 1\n",
    )
    .unwrap();
    fs::write(
        root.join("pkg/store/db.py"),
        "from pkg.api.routes import endpoint\n\ndef fetch():\n    return endpoint()\n",
    )
    .unwrap();
    build(&root, &db);

    let inv_out = run_devmap(&root, &db, &["--json", "arch-check"]);
    assert!(inv_out.status.success());
    let inv_report: Value = serde_json::from_slice(&inv_out.stdout).unwrap();
    assert_eq!(inv_report["passed"], Value::Bool(false));
    assert!(
        inv_report["boundary_violations_total"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "expected default layer-direction violation: {inv_report}"
    );
    assert_eq!(
        inv_report["boundary_violations"][0]["action"],
        "default_layer_direction"
    );

    // Text output explicitly reports passed/failed and granularity.
    let text_out = run_devmap(&root, &db, &["arch-check"]);
    assert!(text_out.status.success());
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text.contains("granularity=package") && text.contains("failed"),
        "expected explicit granularity and failed status in text output: {text}"
    );

    // Disabling default_layer_checks via .devcouncil/boundaries.toml clears the violation.
    fs::create_dir_all(root.join(".devcouncil")).unwrap();
    fs::write(
        root.join(".devcouncil/boundaries.toml"),
        "[defaults]\ndefault_layer_checks = false\n",
    )
    .unwrap();
    let disabled_out = run_devmap(&root, &db, &["--json", "arch-check", "--strict"]);
    assert!(
        disabled_out.status.success(),
        "strict arch-check should pass when default_layer_checks = false: stdout={} stderr={}",
        String::from_utf8_lossy(&disabled_out.stdout),
        String::from_utf8_lossy(&disabled_out.stderr)
    );
    let disabled_report: Value = serde_json::from_slice(&disabled_out.stdout).unwrap();
    assert_eq!(disabled_report["passed"], Value::Bool(true));
    assert_eq!(disabled_report["boundary_violations_total"], 0);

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

#[test]
fn arch_check_strict_fails_closed_on_unbuilt_store() {
    let root = temp_root("strict-unbuilt");
    let db = root.join("index.sqlite");
    // Initialize an empty store with schema tables but no persisted generation.
    {
        let _store = devmap_store::Store::open(&db).expect("open empty store");
    }

    // Non-strict mode still exits 0 and emits the full JSON report.
    let non_strict = run_devmap(&root, &db, &["--json", "arch-check"]);
    assert!(
        non_strict.status.success(),
        "non-strict arch-check on unbuilt store must exit 0: stderr={}",
        String::from_utf8_lossy(&non_strict.stderr)
    );
    let non_strict_report: Value = serde_json::from_slice(&non_strict.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON: {e}: {}",
            String::from_utf8_lossy(&non_strict.stdout)
        )
    });
    assert_eq!(non_strict_report["available"], Value::Bool(false));
    assert_eq!(non_strict_report["passed"], Value::Bool(false));
    assert_eq!(non_strict_report["index_state"], "unbuilt");

    // Strict JSON mode must exit 1, emit exactly one valid JSON object on stdout,
    // and report the unbuilt index note on stderr.
    let strict_json = run_devmap(&root, &db, &["--json", "arch-check", "--strict"]);
    assert_eq!(
        strict_json.status.code(),
        Some(1),
        "strict arch-check on unbuilt store must exit 1: stdout={} stderr={}",
        String::from_utf8_lossy(&strict_json.stdout),
        String::from_utf8_lossy(&strict_json.stderr)
    );
    let strict_report: Value = serde_json::from_slice(&strict_json.stdout).unwrap_or_else(|e| {
        panic!(
            "strict JSON stdout must be a single valid JSON object: {e}: {}",
            String::from_utf8_lossy(&strict_json.stdout)
        )
    });
    assert_eq!(strict_report["available"], Value::Bool(false));
    assert_eq!(strict_report["passed"], Value::Bool(false));
    assert_eq!(strict_report["index_state"], "unbuilt");
    let stderr = String::from_utf8_lossy(&strict_json.stderr);
    assert!(
        stderr.contains("no generation is persisted"),
        "expected unbuilt index note on stderr, got: {stderr}"
    );

    // Strict human mode must also exit 1 and report the unbuilt index note.
    let strict_human = run_devmap(&root, &db, &["arch-check", "--strict"]);
    assert_eq!(
        strict_human.status.code(),
        Some(1),
        "strict human arch-check on unbuilt store must exit 1: stdout={} stderr={}",
        String::from_utf8_lossy(&strict_human.stdout),
        String::from_utf8_lossy(&strict_human.stderr)
    );
    let human_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&strict_human.stdout),
        String::from_utf8_lossy(&strict_human.stderr)
    );
    assert!(
        human_combined.contains("arch-check failed")
            && human_combined.contains("no generation is persisted"),
        "expected unbuilt index failure message in human output, got: {human_combined}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn arch_check_strict_fails_closed_on_missing_since_generation() {
    let root = temp_root("strict-missing-since");
    let db = root.join("index.sqlite");

    fs::create_dir_all(root.join("pkg/a")).unwrap();
    fs::write(root.join("pkg/a/mod.py"), "def ok():\n    return 1\n").unwrap();
    build(&root, &db);

    // Built clean index passes --strict without --since and with retained --since 1.
    let pass_plain = run_devmap(&root, &db, &["--json", "arch-check", "--strict"]);
    assert!(
        pass_plain.status.success(),
        "strict arch-check on clean built store must pass: stderr={}",
        String::from_utf8_lossy(&pass_plain.stderr)
    );
    let pass_since = run_devmap(
        &root,
        &db,
        &["--json", "arch-check", "--strict", "--since", "1"],
    );
    assert!(
        pass_since.status.success(),
        "strict arch-check with retained --since 1 must pass: stdout={} stderr={}",
        String::from_utf8_lossy(&pass_since.stdout),
        String::from_utf8_lossy(&pass_since.stderr)
    );
    let pass_since_report: Value = serde_json::from_slice(&pass_since.stdout).unwrap();
    assert_eq!(pass_since_report["passed"], Value::Bool(true));
    assert_eq!(pass_since_report["diff"]["available"], Value::Bool(true));

    // Non-strict mode with missing --since still exits 0 and emits the full report
    // with available=true, passed=false, and diff.available=false.
    let non_strict = run_devmap(&root, &db, &["--json", "arch-check", "--since", "999"]);
    assert!(
        non_strict.status.success(),
        "non-strict arch-check with missing --since must exit 0: stderr={}",
        String::from_utf8_lossy(&non_strict.stderr)
    );
    let non_strict_report: Value = serde_json::from_slice(&non_strict.stdout).unwrap();
    assert_eq!(non_strict_report["available"], Value::Bool(true));
    assert_eq!(non_strict_report["passed"], Value::Bool(false));
    assert_eq!(non_strict_report["diff"]["available"], Value::Bool(false));
    assert!(
        non_strict_report["diff"]["unavailable_reason"]
            .as_str()
            .is_some_and(|r| r.contains("999") && r.contains("not retained")),
        "expected unavailable_reason for missing gen 999: {non_strict_report}"
    );

    // Strict JSON mode with missing --since must exit 1, emit a single valid JSON object
    // on stdout, and report the unavailable --since reason on stderr.
    let strict_json = run_devmap(
        &root,
        &db,
        &["--json", "arch-check", "--strict", "--since", "999"],
    );
    assert_eq!(
        strict_json.status.code(),
        Some(1),
        "strict arch-check with missing --since must exit 1: stdout={} stderr={}",
        String::from_utf8_lossy(&strict_json.stdout),
        String::from_utf8_lossy(&strict_json.stderr)
    );
    let strict_report: Value = serde_json::from_slice(&strict_json.stdout).unwrap_or_else(|e| {
        panic!(
            "strict JSON stdout must be a single valid JSON object: {e}: {}",
            String::from_utf8_lossy(&strict_json.stdout)
        )
    });
    assert_eq!(strict_report["available"], Value::Bool(true));
    assert_eq!(strict_report["passed"], Value::Bool(false));
    assert_eq!(strict_report["diff"]["available"], Value::Bool(false));
    let stderr = String::from_utf8_lossy(&strict_json.stderr);
    assert!(
        stderr.contains("999") && stderr.contains("not retained"),
        "expected unavailable --since reason on stderr, got: {stderr}"
    );

    // Strict human mode with missing --since must also exit 1 and report the reason.
    let strict_human = run_devmap(&root, &db, &["arch-check", "--strict", "--since", "999"]);
    assert_eq!(
        strict_human.status.code(),
        Some(1),
        "strict human arch-check with missing --since must exit 1: stdout={} stderr={}",
        String::from_utf8_lossy(&strict_human.stdout),
        String::from_utf8_lossy(&strict_human.stderr)
    );
    let human_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&strict_human.stdout),
        String::from_utf8_lossy(&strict_human.stderr)
    );
    assert!(
        human_combined.contains("arch-check failed")
            && human_combined.contains("999")
            && human_combined.contains("not retained"),
        "expected unavailable --since failure message in human output, got: {human_combined}"
    );

    let _ = fs::remove_dir_all(&root);
}
