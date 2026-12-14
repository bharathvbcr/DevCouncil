//! End-to-end CLI tests for symbol-scoped suppression directives
//! (`devmap:allow-dead`, `devmap:allow-clone`) and committed baseline files
//! (`--write-baseline`, `--baseline`, `--include-suppressed`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|err| panic!("devmap {args:?}: {err}"))
}

fn run_json(root: &Path, args: &[&str]) -> Value {
    let output = run(root, args);
    assert!(
        output.status.success(),
        "devmap {args:?} failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!("invalid JSON from devmap {args:?} ({err}):\n{stdout}");
    })
}

fn temp_repo(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-directives-cli-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    // Minimal manifest so Python files are in a repo root.
    std::fs::write(
        root.join("setup.py"),
        "from setuptools import setup\n\nsetup()\n",
    )
    .unwrap();
    root
}

#[test]
fn dead_directives_baseline_budgeting_and_audit_end_to_end() {
    let root = temp_repo("dead-e2e");

    std::fs::write(
        root.join("pkg/app.py"),
        "\
# devmap:allow-dead: invoked via plugin registry
def allowed_hook():
    return 1

# devmap:allow-dead
def bare_directive_fn():
    return 2

# devmap:allow-dead: stale on a live symbol
def live_helper():
    return 3

def entry():
    return live_helper()

def dead_one():
    return 10

def dead_two():
    return 20
",
    )
    .unwrap();

    std::fs::write(
        root.join("pkg/legacy.py"),
        "\
# devcouncil: allow-unwired — legacy plugin entrypoint
def legacy_fn():
    return 99
",
    )
    .unwrap();

    let build = run(&root, &["build", "--root", root.to_str().unwrap()]);
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // 1. Query dead symbols without baseline.
    let dead = run_json(
        &root,
        &[
            "dead",
            "--root",
            root.to_str().unwrap(),
            "--include-suppressed",
            "--json",
        ],
    );
    let items = dead["items"].as_array().expect("items array");
    let names: Vec<&str> = items
        .iter()
        .filter_map(|item| item["symbol_name"].as_str())
        .collect();
    assert!(names.contains(&"dead_one"), "{names:?}");
    assert!(names.contains(&"dead_two"), "{names:?}");
    assert!(names.contains(&"bare_directive_fn"), "{names:?}");
    assert!(!names.contains(&"allowed_hook"), "{names:?}");
    assert!(!names.contains(&"legacy_fn"), "{names:?}");

    let suppressions = &dead["suppressions"];
    assert_eq!(suppressions["inline_suppressed"], 1);
    let diagnostics = suppressions["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert!(
        diagnostics.iter().any(|d| d["kind"] == "missing_reason"),
        "expected missing_reason diagnostic: {diagnostics:?}"
    );
    assert!(
        diagnostics.iter().any(|d| d["kind"] == "stale_directive"),
        "expected stale_directive diagnostic: {diagnostics:?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d["kind"] == "deprecated_file_exemption"),
        "expected deprecated_file_exemption diagnostic: {diagnostics:?}"
    );

    // 2. Write baseline for dead symbols.
    let write_dead = run_json(
        &root,
        &[
            "dead",
            "--root",
            root.to_str().unwrap(),
            "--write-baseline",
            ".devmap/baseline.json",
            "--json",
        ],
    );
    assert!(
        write_dead["baseline"].is_string()
            || write_dead["written"].is_string()
            || root.join(".devmap/baseline.json").exists()
    );
    assert!(root.join(".devmap/baseline.json").exists());

    // 3. Subsequent run with --baseline reports zero active findings.
    let after_baseline = run_json(
        &root,
        &[
            "dead",
            "--root",
            root.to_str().unwrap(),
            "--baseline",
            ".devmap/baseline.json",
            "--json",
        ],
    );
    assert_eq!(after_baseline["items"].as_array().unwrap().len(), 0);
    assert_eq!(after_baseline["total"], 0);
    assert_eq!(after_baseline["hidden"], 0);
    assert_eq!(after_baseline["truncated"], false);
    assert!(
        after_baseline["suppressions"]["baseline_suppressed"]
            .as_u64()
            .unwrap()
            >= 3
    );

    // 4. Add a new dead function and remove `dead_two` (making its baseline entry stale).
    // Verify filtering happens before token budgeting so total/hidden/truncated are exact.
    std::fs::write(
        root.join("pkg/app.py"),
        "\
# devmap:allow-dead: invoked via plugin registry
def allowed_hook():
    return 1

# devmap:allow-dead
def bare_directive_fn():
    return 2

# devmap:allow-dead: stale on a live symbol
def live_helper():
    return 3

def entry():
    return live_helper()

def dead_one():
    return 10

def newly_introduced_dead():
    return 30
",
    )
    .unwrap();

    let rebuild = run(&root, &["build", "--root", root.to_str().unwrap()]);
    assert!(rebuild.status.success());

    let delta = run_json(
        &root,
        &[
            "dead",
            "--root",
            root.to_str().unwrap(),
            "--baseline",
            ".devmap/baseline.json",
            "--budget",
            "200",
            "--json",
        ],
    );
    let delta_names: Vec<&str> = delta["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["symbol_name"].as_str())
        .collect();
    assert_eq!(delta_names, vec!["newly_introduced_dead"]);
    assert_eq!(delta["total"], 1);
    assert_eq!(delta["hidden"], 0);
    assert_eq!(delta["truncated"], false);

    let delta_diags = delta["suppressions"]["diagnostics"]
        .as_array()
        .expect("diagnostics");
    assert!(
        delta_diags
            .iter()
            .any(|d| d["kind"] == "stale_baseline" && d["target"] == "pkg/app.py::dead_two"),
        "expected pkg/app.py::dead_two stale_baseline diagnostic: {delta_diags:?}"
    );

    // 5. Path traversal in --baseline is rejected.
    let traversal = run(
        &root,
        &[
            "dead",
            "--root",
            root.to_str().unwrap(),
            "--baseline",
            "../outside.json",
            "--json",
        ],
    );
    assert!(
        !traversal.status.success(),
        "path traversal must fail: stdout={} stderr={}",
        String::from_utf8_lossy(&traversal.stdout),
        String::from_utf8_lossy(&traversal.stderr)
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn clones_directives_and_shared_baseline_preserve_dead_section() {
    let root = temp_repo("clones-e2e");

    let body = concat!(
        "    total = 0\n",
        "    scale = 1\n",
        "    for idx, item in enumerate(items):\n",
        "        if item > 10:\n",
        "            total += (item * 2) + idx\n",
        "            scale += 1\n",
        "        elif item > 5:\n",
        "            total += (item + 1) * scale\n",
        "        else:\n",
        "            total -= item + idx\n",
        "    if scale > 1:\n",
        "        total = total // scale\n",
        "    return total\n",
    );
    std::fs::write(
        root.join("pkg/a.py"),
        format!("def dup_one(items):\n{body}\n\ndef orphan_dead():\n    return 1\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("pkg/b.py"),
        format!("def dup_two(items):\n{body}\n"),
    )
    .unwrap();

    let build = run(&root, &["build", "--root", root.to_str().unwrap()]);
    assert!(build.status.success());

    // Write dead baseline first, then clones baseline to the same file.
    let _ = run_json(
        &root,
        &[
            "dead",
            "--root",
            root.to_str().unwrap(),
            "--write-baseline",
            ".devmap/baseline.json",
            "--json",
        ],
    );
    let _ = run_json(
        &root,
        &[
            "clones",
            "--root",
            root.to_str().unwrap(),
            "--write-baseline",
            ".devmap/baseline.json",
            "--json",
        ],
    );

    let baseline_json: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".devmap/baseline.json")).unwrap())
            .unwrap();
    assert!(
        !baseline_json["dead_symbols"].as_array().unwrap().is_empty(),
        "writing clones baseline must preserve dead_symbols section: {baseline_json}"
    );
    assert!(
        !baseline_json["clones"].as_array().unwrap().is_empty(),
        "clones section must be populated: {baseline_json}"
    );

    // Subsequent clones run with --baseline reports zero active groups.
    let clones_after = run_json(
        &root,
        &[
            "clones",
            "--root",
            root.to_str().unwrap(),
            "--baseline",
            ".devmap/baseline.json",
            "--json",
        ],
    );
    assert_eq!(clones_after["groups"]["items"].as_array().unwrap().len(), 0);
    assert_eq!(clones_after["groups"]["total"], 0);
    assert_eq!(clones_after["suppressions"]["baseline_suppressed"], 1);

    let _ = std::fs::remove_dir_all(&root);
}
