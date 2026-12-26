//! Tests for Option D bounded CLI lazy source-freshness verification:
//! default inline verification on small trees, budget overrun fallback, and
//! opt-out via `--no-freshness-walk` and `DEVMAP_NO_CLI_FRESHNESS`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn devmap() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

fn temp_repo(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "devmap-cli-lazy-{tag}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(root.join("src")).unwrap();
    let root = root.canonicalize().unwrap();
    std::fs::write(root.join("src/mod_a.py"), "def alpha():\n    return 1\n").unwrap();
    let built = Command::new(devmap())
        .current_dir(&root)
        .env("DEVMAP_AUTOSPAWN", "0")
        .args(["--progress", "never", "build", "."])
        .output()
        .expect("run build");
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    root
}

/// A walk that has to end with a verdict gets this long: on a busy machine the
/// default of 30 ms can pass before a walk over one file does.
const UNHURRIED: (&str, &str) = ("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000");

fn run_json(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Value {
    let mut cmd = Command::new(devmap());
    cmd.current_dir(root)
        .env("DEVMAP_AUTOSPAWN", "0")
        .env_remove("DEVMAP_NO_CLI_FRESHNESS")
        .env_remove("DEVMAP_CLI_FRESHNESS_BUDGET_MS")
        .args(["--json", "--progress", "never"])
        .args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run devmap");
    assert!(
        out.status.success(),
        "devmap {args:?} failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON stdout")
}

#[test]
fn cli_lazy_walk_verifies_clean_and_stale_trees_and_honours_opt_out_and_budget() {
    let root = temp_repo("walk");

    // 1. Clean tree: default CLI query verifies freshness inline without a prior `status`.
    let clean = run_json(&root, &["search", "alpha"], &[UNHURRIED]);
    assert_eq!(
        clean["source_freshness"]["fresh"],
        Value::Bool(true),
        "clean tree must report fresh=true: {clean}"
    );

    // 2. Opt-out via `--no-freshness-walk` skips the walk and reports unverified (`null`).
    let flag_opt_out = run_json(&root, &["--no-freshness-walk", "search", "alpha"], &[]);
    assert!(
        flag_opt_out["source_freshness"]["fresh"].is_null(),
        "--no-freshness-walk must report fresh=null: {flag_opt_out}"
    );

    // 3. Opt-out via `DEVMAP_NO_CLI_FRESHNESS=1` and `true` skips the walk,
    //    while `DEVMAP_NO_CLI_FRESHNESS=0` keeps the lazy walk enabled.
    for val in ["1", "true"] {
        let env_opt_out = run_json(
            &root,
            &["search", "alpha"],
            &[("DEVMAP_NO_CLI_FRESHNESS", val)],
        );
        assert!(
            env_opt_out["source_freshness"]["fresh"].is_null(),
            "DEVMAP_NO_CLI_FRESHNESS={val} must report fresh=null: {env_opt_out}"
        );
    }
    let env_enabled = run_json(
        &root,
        &["search", "alpha"],
        &[("DEVMAP_NO_CLI_FRESHNESS", "0"), UNHURRIED],
    );
    assert_eq!(
        env_enabled["source_freshness"]["fresh"],
        Value::Bool(true),
        "DEVMAP_NO_CLI_FRESHNESS=0 must keep lazy walk enabled: {env_enabled}"
    );

    // 4. Budget overrun (`DEVMAP_CLI_FRESHNESS_BUDGET_MS=0`) cancels promptly
    //    and reports `fresh=null` with the budget-overrun reason.
    let overrun = run_json(
        &root,
        &["search", "alpha"],
        &[("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "0")],
    );
    assert!(
        overrun["source_freshness"]["fresh"].is_null(),
        "budget overrun must report fresh=null: {overrun}"
    );
    let overrun_reason = overrun["source_freshness"]["reason"]
        .as_str()
        .expect("budget overrun reason");
    assert!(
        overrun_reason.contains("did not finish within 0ms"),
        "expected budget overrun reason, got: {overrun_reason}"
    );

    // 5. Edited tree without rebuilding or running `status`: default CLI query
    //    catches the edit and reports `fresh=false`.
    std::fs::write(root.join("src/mod_a.py"), "def alpha():\n    return 2\n").unwrap();
    let stale = run_json(&root, &["explore", "alpha"], &[UNHURRIED]);
    assert_eq!(
        stale["definitions"]["source_freshness"]["fresh"],
        Value::Bool(false),
        "edited tree must report fresh=false: {stale}"
    );
    let stale_reason = stale["definitions"]["source_freshness"]["reason"]
        .as_str()
        .expect("stale reason");
    assert!(
        stale_reason.contains("differs"),
        "expected stale diff reason, got: {stale_reason}"
    );

    // `--no-freshness-walk` on the edited tree still skips the walk.
    let stale_opt_out = run_json(&root, &["--no-freshness-walk", "explore", "alpha"], &[]);
    assert!(
        stale_opt_out["definitions"]["source_freshness"]["fresh"].is_null(),
        "--no-freshness-walk must report fresh=null on edited tree: {stale_opt_out}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn status_honours_no_freshness_walk_flag_and_env() {
    let root = temp_repo("status-opt-out");

    // Edit a tracked source file without rebuilding so a real walk would
    // report `source_freshness.fresh = false`.
    std::fs::write(root.join("src/mod_a.py"), "def alpha():\n    return 99\n").unwrap();

    // 1. `--no-freshness-walk` skips the working-tree walk, reports
    //    `source_freshness.fresh = null` with an explicit reason, and preserves
    //    all host contract fields.
    let flag_status = run_json(&root, &["--no-freshness-walk", "status"], &[]);
    assert!(
        flag_status["source_freshness"]["fresh"].is_null(),
        "status --no-freshness-walk must report source_freshness.fresh=null: {flag_status}"
    );
    assert!(
        flag_status["source_freshness_verified"].is_null(),
        "status --no-freshness-walk must report source_freshness_verified=null: {flag_status}"
    );
    let reason = flag_status["source_freshness"]["reason"]
        .as_str()
        .expect("opt-out reason must be non-null");
    assert!(
        reason.contains("--no-freshness-walk"),
        "expected opt-out reason mentioning --no-freshness-walk, got: {reason}"
    );
    assert_eq!(
        flag_status["schema_relation"],
        Value::String("current".into())
    );
    assert_eq!(flag_status["reader_ready"], Value::Bool(true));
    assert_eq!(flag_status["query_ready"], Value::Bool(true));
    assert_eq!(flag_status["rebuild_required"], Value::Bool(false));
    assert!(flag_status["generation_id"].as_u64().is_some());
    assert!(flag_status["host_contract_version"].as_u64().is_some());

    // 2. `DEVMAP_NO_CLI_FRESHNESS=1` behaves identically.
    let env_status = run_json(&root, &["status"], &[("DEVMAP_NO_CLI_FRESHNESS", "1")]);
    assert!(
        env_status["source_freshness"]["fresh"].is_null(),
        "DEVMAP_NO_CLI_FRESHNESS=1 status must report fresh=null: {env_status}"
    );
    assert!(
        env_status["source_freshness"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("--no-freshness-walk")),
        "expected opt-out reason: {env_status}"
    );

    // 3. Default `devmap status` (without opt-out) runs the single-pass walk
    //    and catches the edit.
    let default_status = run_json(&root, &["status"], &[]);
    assert_eq!(
        default_status["source_freshness"]["fresh"],
        Value::Bool(false),
        "default status must detect edited tree: {default_status}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
