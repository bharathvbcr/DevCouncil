//! End-to-end CLI tests for symbol-scoped inline suppression directives,
//! `.devmap/suppressions.toml` (and `.devcouncil/suppressions.toml` fallback),
//! `--include-suppressed`, `--audit-suppressions`, and read-only guarantees.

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
        "devmap-suppressions-{tag}-{}-{stamp}-{seq}",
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

fn run_devmap(root: &Path, db: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_devmap"))
        .current_dir(root)
        .args(["--db"])
        .arg(db)
        .args(args)
        .output()
        .expect("run devmap")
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

fn build_index(root: &Path, db: &Path) {
    let output = run_devmap(root, db, &["build", "--root", root.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "devmap build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn symbol_scoped_inline_suppression_hides_only_targeted_dead_symbol_and_is_read_only() {
    let root = temp_root("inline-dead");
    let db = root.join("index.sqlite");

    // Two dead Python functions in the same file: only `plugin_entry`
    // is annotated with `devmap: allow(dead, reason="plugin entry")`.
    write(
        &root,
        "src/plugins.py",
        r#"def live_entry(val):
    return helper_fn(val)


def helper_fn(val):
    total = val + 1
    return total * 2


# devmap: allow(dead, reason="plugin entry")
def plugin_entry(val):
    total = val + 10
    return total * 3


def truly_dead(val):
    total = val + 20
    return total * 4
"#,
    );

    build_index(&root, &db);

    // Remove any `.devmap/` created by `build` so we can assert that read-only
    // diagnostic queries never recreate `.devmap/`.
    let _ = fs::remove_dir_all(root.join(".devmap"));
    assert!(!root.join(".devmap").exists());

    // 1. Default JSON output suppresses `plugin_entry` while keeping `truly_dead`.
    let dead_json = run_devmap_json(&root, &db, &["dead", "--include-suppressed"]);
    let items = dead_json["items"].as_array().expect("items array");
    let names: Vec<&str> = items
        .iter()
        .filter_map(|r| r["symbol_name"].as_str())
        .collect();
    assert!(
        !names.contains(&"plugin_entry"),
        "annotated symbol must be suppressed: {names:?}"
    );
    assert!(
        names.contains(&"truly_dead"),
        "sibling dead symbol must remain visible: {names:?}"
    );
    assert_eq!(dead_json["suppressed_count"], 1, "{dead_json}");
    let suppressed = dead_json["suppressed_items"]
        .as_array()
        .expect("suppressed_items array");
    assert_eq!(suppressed.len(), 1);
    assert_eq!(suppressed[0]["symbol_name"], "plugin_entry");
    assert_eq!(suppressed[0]["reason"], "plugin entry");
    assert_eq!(suppressed[0]["source"], "inline");

    // 2. Human-readable output also omits `plugin_entry` and prints suppressed count.
    let human = run_devmap(&root, &db, &["dead", "--include-suppressed"]);
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("truly_dead"), "{stdout}");
    assert!(stdout.contains("suppressed: 1 item(s)"), "{stdout}");
    assert!(stdout.contains("plugin entry"), "{stdout}");

    // 3. Query execution must remain strictly read-only (never creates `.devmap/`).
    assert!(
        !root.join(".devmap").exists(),
        "query must never create .devmap/"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn toml_allowlist_and_legacy_fallback_suppress_dead_clones_bloat_and_diagnostics_with_audit() {
    let root = temp_root("toml-e2e");
    let db = root.join("index.sqlite");

    let mut big_fn = String::from("def huge_worker(x):\n    acc = 0\n");
    for i in 0..45 {
        big_fn.push_str(&format!("    if x > {i}:\n        acc += x + {i}\n"));
    }
    big_fn.push_str("    return acc\n");

    let clone_body = r#"def _clone_alpha(items):
    total = 0
    for item in items:
        if item > 10:
            total += item * 2
        elif item > 5:
            total += item + 3
        else:
            total += item
    return total
"#;
    let clone_body_b = clone_body.replace("_clone_alpha", "_clone_beta");

    write(
        &root,
        "src/app.py",
        &format!(
            "def main():\n    return huge_worker(5)\n\n# devmap: allow(dead, reason=\"stale inline directive on live fn\")\ndef live_called(v):\n    return v + 1\n\ndef test_entry():\n    return live_called(3)\n\ndef allowlisted_dead(v):\n    total = v + 99\n    return total * 2\n\n{big_fn}\n{clone_body}\n"
        ),
    );
    write(&root, "src/dup.py", &clone_body_b);

    build_index(&root, &db);

    // Baseline clones & bloat should have findings before allowlist.
    let base_clones = run_devmap_json(&root, &db, &["clones"]);
    let clone_groups = base_clones["groups"]["items"]
        .as_array()
        .expect("clone groups");
    assert!(
        !clone_groups.is_empty(),
        "fixture must produce at least one clone group"
    );
    let clone_sig = clone_groups[0]["signature"]
        .as_u64()
        .expect("clone signature");

    let base_bloat = run_devmap_json(&root, &db, &["bloat", "--min-nodes", "20"]);
    let base_oversized = base_bloat["oversized_symbols"]["items"]
        .as_array()
        .expect("oversized items");
    assert!(
        base_oversized
            .iter()
            .any(|s| s["symbol_name"] == "huge_worker"),
        "fixture must flag huge_worker as oversized"
    );

    // Write `.devcouncil/suppressions.toml` first to verify legacy fallback discovery.
    let toml_content = format!(
        r##"
[[suppressions]]
kind = "dead"
path = "src/app.py"
symbol = "allowlisted_dead"
reason = "Invoked dynamically by plugin loader"

[[suppressions]]
kind = "clone"
signature = "#{clone_sig:016x}"
reason = "Intentional duplicate parser"

[[suppressions]]
kind = "bloat"
path = "src/app.py"
symbol = "huge_worker"
reason = "Generated state machine"

[[suppressions]]
kind = "dead"
path = "src/nonexistent.py"
symbol = "ghost_fn"
reason = "Old rule that no longer matches"

[[suppressions]]
kind = "dead"
path = "src/app.py"
symbol = "expired_symbol"
reason = "Temporary migration shim"
expires = "2020-01-01"
"##
    );
    write(&root, ".devcouncil/suppressions.toml", &toml_content);

    // Verify legacy fallback suppresses dead, clones, bloat, and diagnostics.
    let dead_after = run_devmap_json(
        &root,
        &db,
        &["dead", "--include-suppressed", "--audit-suppressions"],
    );
    assert!(
        !dead_after["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["symbol_name"] == "allowlisted_dead"),
        "allowlist must suppress allowlisted_dead"
    );
    assert!(
        dead_after["suppressed_count"].as_u64().unwrap_or(0) >= 1,
        "{dead_after}"
    );
    let stale = dead_after["stale_suppressions"]
        .as_array()
        .expect("stale_suppressions array");
    assert!(
        stale
            .iter()
            .any(|s| s["stale_reason"] == "expired" && s["symbol"] == "expired_symbol"),
        "audit must report expired allowlist entry: {stale:?}"
    );
    assert!(
        stale
            .iter()
            .any(|s| s["stale_reason"] == "unmatched" && s["symbol"] == "ghost_fn"),
        "audit must report unmatched allowlist entry: {stale:?}"
    );
    assert!(
        stale
            .iter()
            .any(|s| s["stale_reason"] == "unmatched" && s["source"] == "inline"),
        "audit must report unmatched inline directive: {stale:?}"
    );

    // Clones suppressed by signature.
    let clones_after = run_devmap_json(&root, &db, &["clones", "--include-suppressed"]);
    assert!(
        clones_after["groups"]["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "clone group must be suppressed: {clones_after}"
    );
    assert_eq!(clones_after["suppressed_count"], 1);

    // Bloat suppressed by path + symbol.
    let bloat_after = run_devmap_json(
        &root,
        &db,
        &["bloat", "--min-nodes", "20", "--include-suppressed"],
    );
    assert!(
        !bloat_after["oversized_symbols"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol_name"] == "huge_worker"),
        "huge_worker must be suppressed: {bloat_after}"
    );
    assert_eq!(bloat_after["suppressed_count"], 1);

    // Move allowlist to primary `.devmap/suppressions.toml` and verify `diagnostics`.
    fs::remove_file(root.join(".devcouncil/suppressions.toml")).unwrap();
    write(&root, ".devmap/suppressions.toml", &toml_content);

    let diag_after = run_devmap_json(
        &root,
        &db,
        &[
            "diagnostics",
            "--no-churn",
            "--include-suppressed",
            "--audit-suppressions",
        ],
    );
    assert!(
        diag_after["suppressed_count"].as_u64().unwrap_or(0) >= 2,
        "diagnostics must aggregate dead + clone suppressions: {diag_after}"
    );
    assert!(
        !diag_after["stale_suppressions"]
            .as_array()
            .unwrap()
            .is_empty(),
        "diagnostics audit must report stale suppressions"
    );

    // Human-readable diagnostics output prints suppressed + stale counts.
    let diag_human = run_devmap(
        &root,
        &db,
        &[
            "diagnostics",
            "--no-churn",
            "--include-suppressed",
            "--audit-suppressions",
        ],
    );
    assert!(diag_human.status.success());
    let diag_stdout = String::from_utf8_lossy(&diag_human.stdout);
    assert!(diag_stdout.contains("suppressed:"), "{diag_stdout}");
    assert!(diag_stdout.contains("stale suppressions:"), "{diag_stdout}");

    // Path traversal in `--suppressions` must be rejected.
    let bad = run_devmap(&root, &db, &["dead", "--suppressions", "../escape.toml"]);
    assert!(
        !bad.status.success(),
        "path traversal in --suppressions must be rejected"
    );

    let _ = fs::remove_dir_all(&root);
}
