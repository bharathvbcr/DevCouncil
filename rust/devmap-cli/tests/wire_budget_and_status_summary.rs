//! Integration tests for CLI `--max-json-bytes` wire budgeting, `status --summary`,
//! and deduplicating `budget_refused` out of `coverage_gaps.parse_failed`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use devmap_analyze::analyze;
use devmap_extract::model::ParseOutcome;
use devmap_extract::{extract_file, extract_file_with_budget, Extraction};
use devmap_resolve::Resolver;
use devmap_store::Store;

const PY_SRC: &str = "def alpha():\n    return beta()\n\ndef beta():\n    return 1\n";

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-wire-budget-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn commit(store: &Store, extractions: &[Extraction]) {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation(extractions, &resolution, &analysis)
        .unwrap();
}

fn refused(path: &str) -> Extraction {
    let extraction = extract_file_with_budget(path, PY_SRC, Duration::ZERO);
    assert!(extraction.is_budget_refusal(), "fixture must be a refusal");
    extraction
}

fn parse_failed(path: &str) -> Extraction {
    let mut extraction = extract_file_with_budget(path, PY_SRC, Duration::from_secs(60));
    extraction.parse_outcome = ParseOutcome::Failed {
        reason: "syntax error in fixture".to_string(),
    };
    extraction
}

fn ok(path: &str) -> Extraction {
    let extraction = extract_file_with_budget(path, PY_SRC, Duration::from_secs(60));
    assert!(!extraction.is_parse_failure());
    extraction
}

fn run_json(dir: &Path, db: &Path, extra_args: &[&str]) -> (String, serde_json::Value) {
    let out = Command::new(devmap())
        .arg("--db")
        .arg(db)
        .arg("--json")
        .args(extra_args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|err| panic!("failed to run devmap {extra_args:?}: {err}"));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "devmap {extra_args:?} failed ({:?}):\nstdout: {stdout}\nstderr: {stderr}",
        out.status.code()
    );
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!("devmap {extra_args:?} stdout is not JSON ({err}): {stdout}\nstderr: {stderr}")
    });
    (stdout, parsed)
}

#[test]
fn status_deduplicates_budget_refused_from_coverage_gaps_parse_failed() {
    let dir = scratch("dedup");
    let db = dir.join("index.sqlite");
    let store = Store::open(&db).unwrap();
    commit(
        &store,
        &[
            refused("slow_a.py"),
            refused("slow_b.py"),
            parse_failed("broken.py"),
            ok("fine.py"),
        ],
    );
    drop(store);

    let (_stdout, status) = run_json(&dir, &db, &["status"]);

    // budget_refused lists the two budget-refused files.
    let budget_refused = &status["budget_refused"];
    assert_eq!(budget_refused["total"], 2, "{status}");
    let refused_paths: Vec<&str> = budget_refused["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["path"].as_str())
        .collect();
    assert_eq!(refused_paths, vec!["slow_a.py", "slow_b.py"], "{status}");

    // coverage_gaps.parse_failed must NOT repeat the budget_refused rows.
    let parse_failed_bucket = &status["coverage_gaps"]["parse_failed"];
    assert_eq!(parse_failed_bucket["total"], 1, "{status}");
    let parse_failed_paths: Vec<&str> = parse_failed_bucket["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["path"].as_str())
        .collect();
    assert_eq!(parse_failed_paths, vec!["broken.py"], "{status}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn status_summary_omits_coverage_gap_and_budget_refused_paths() {
    let dir = scratch("summary");
    let db = dir.join("index.sqlite");
    let store = Store::open(&db).unwrap();
    commit(
        &store,
        &[
            refused("slow_a.py"),
            parse_failed("broken.py"),
            ok("fine.py"),
        ],
    );
    drop(store);

    let (_stdout, status) = run_json(&dir, &db, &["status", "--summary"]);

    assert_eq!(status["budget_refused"]["total"], 1, "{status}");
    assert_eq!(status["budget_refused"]["shown"], 0, "{status}");
    assert_eq!(status["budget_refused"]["truncated"], true, "{status}");
    assert!(
        status["budget_refused"]["paths"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{status}"
    );

    assert_eq!(
        status["coverage_gaps"]["parse_failed"]["total"], 1,
        "{status}"
    );
    assert_eq!(
        status["coverage_gaps"]["parse_failed"]["shown"], 0,
        "{status}"
    );
    assert_eq!(
        status["coverage_gaps"]["parse_failed"]["truncated"], true,
        "{status}"
    );
    assert!(
        status["coverage_gaps"]["parse_failed"]["paths"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{status}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn max_json_bytes_trims_status_routes_and_blast_with_retry_guidance() {
    let dir = scratch("max-bytes");
    let db = dir.join("index.sqlite");
    let store = Store::open(&db).unwrap();

    // Build a corpus with many budget-refused files (for `status`),
    // many HTTP routes (for `routes`), and many callers of `core_target` (for `blast`).
    let mut extractions = Vec::new();
    for i in 0..35 {
        extractions.push(refused(&format!("pkg/slow_module_{i:02}.py")));
    }

    let mut routes_src = String::from("from fastapi import FastAPI\napp = FastAPI()\n\n");
    for i in 0..35 {
        routes_src.push_str(&format!(
            "@app.get('/api/v1/resource_{i:02}/items')\ndef get_resource_{i:02}():\n    return core_target()\n\n"
        ));
    }
    routes_src.push_str("def core_target():\n    return 42\n");
    extractions.push(extract_file("api/routes.py", &routes_src));

    commit(&store, &extractions);
    drop(store);

    // 1. `status` trimmed under `--max-json-bytes 6000` (full output with 35 refused files is ~10.5 KiB)
    let (status_raw, status_val) = run_json(&dir, &db, &["--max-json-bytes", "6000", "status"]);
    assert!(
        status_raw.trim().len() <= 6000,
        "status JSON exceeded cap: {} bytes",
        status_raw.trim().len()
    );
    assert_eq!(status_val["truncated"], true, "{status_val}");
    let status_trunc = &status_val["result_truncation"];
    assert!(status_trunc.is_object(), "{status_val}");
    assert!(
        status_trunc["retry_guidance"]
            .as_str()
            .unwrap_or_default()
            .contains("--summary"),
        "expected status retry_guidance to mention --summary: {status_val}"
    );

    // 1b. An impossibly small budget refuses cleanly with tool-accurate narrowing guidance.
    let tiny_out = Command::new(devmap())
        .arg("--db")
        .arg(&db)
        .args(["--json", "--max-json-bytes", "500", "status"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(
        !tiny_out.status.success(),
        "expected 500-byte cap to refuse"
    );
    let tiny_stdout = String::from_utf8_lossy(&tiny_out.stdout);
    assert!(
        tiny_stdout.contains("--summary"),
        "expected refusal to mention --summary: {tiny_stdout}"
    );

    // 2. `routes` trimmed under `--max-json-bytes 2500` (full output with 35 routes is ~17.9 KiB;
    //    the typed StoreVerdict envelope adds index_state, source_freshness, recovery_action, and
    //    walk_incomplete on this 35-refused-file fixture).
    let (routes_raw, routes_val) = run_json(&dir, &db, &["--max-json-bytes", "2500", "routes"]);
    assert!(
        routes_raw.trim().len() <= 2500,
        "routes JSON exceeded cap: {} bytes",
        routes_raw.trim().len()
    );
    assert_eq!(routes_val["truncated"], true, "{routes_val}");
    let routes_trunc = &routes_val["result_truncation"];
    assert!(routes_trunc.is_object(), "{routes_val}");
    assert!(
        !routes_trunc["arrays"].as_array().unwrap().is_empty(),
        "{routes_val}"
    );
    assert!(
        routes_trunc["retry_guidance"]
            .as_str()
            .unwrap_or_default()
            .contains("--filter"),
        "expected routes retry_guidance to mention --filter: {routes_val}"
    );

    // 3. `impact` trimmed under `--max-json-bytes 2000`
    let (impact_raw, impact_val) = run_json(
        &dir,
        &db,
        &["--max-json-bytes", "2000", "impact", "core_target"],
    );
    assert!(
        impact_raw.trim().len() <= 2000,
        "impact JSON exceeded cap: {} bytes",
        impact_raw.trim().len()
    );
    assert_eq!(impact_val["truncated"], true, "{impact_val}");
    let impact_trunc = &impact_val["result_truncation"];
    assert!(impact_trunc.is_object(), "{impact_val}");
    assert!(
        impact_trunc["retry_guidance"]
            .as_str()
            .unwrap_or_default()
            .contains("--depth"),
        "expected impact retry_guidance to mention --depth: {impact_val}"
    );

    // 4. `--max-json-bytes 0` is rejected cleanly.
    let zero_out = Command::new(devmap())
        .arg("--db")
        .arg(&db)
        .args(["--json", "--max-json-bytes", "0", "status"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(
        !zero_out.status.success(),
        "expected --max-json-bytes 0 to fail"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
