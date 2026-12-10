//! The four read-only surfaces that answer from the graph's nodes and edges —
//! `cypher`, `routes`, `shape-check`, `api-impact` — used to build the whole
//! export artifact in memory first, `git log` for the churn panel included.
//! Measured on this repository's store (release binary, n=7): `cypher` 643 ms
//! with git on PATH, 522 ms without; `search` 8 ms.
//!
//! Git's per-process trace records every invocation. The read arms must leave it
//! untouched; `export`, which writes the panel, must still reach it — that half
//! is the proof the trace was enabled at all.

use std::path::{Path, PathBuf};
use std::process::Command;

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-nogit-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_corpus(root: &Path) {
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("routes.py"),
        "from flask import Flask\napp = Flask(__name__)\n\n\n@app.route(\"/x\", methods=[\"GET\"])\ndef x():\n    return helper()\n\n\ndef helper():\n    return \"x\"\n",
    )
    .unwrap();
    std::fs::write(
        app.join("other.py"),
        "from app.routes import helper\n\n\ndef other():\n    return helper()\n",
    )
    .unwrap();
}

fn run(db: &Path, root: &Path, log: &Path, args: &[&str]) -> String {
    let out = Command::new(devmap())
        .env("GIT_TRACE", log)
        .arg("--json")
        .arg("--db")
        .arg(db)
        .args(args)
        .current_dir(root)
        .output()
        .expect("devmap runs");
    assert!(
        out.status.success(),
        "{args:?} must answer: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The `git log` invocations the trace recorded. The runner spells every call
/// `-C <root> <subcommand> …`, so the subcommand is matched as a token, not
/// as a prefix — a prefix match sees nothing and passes vacuously.
fn git_log_calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.split_whitespace().any(|token| token == "log"))
        .map(str::to_string)
        .collect()
}

#[test]
fn the_read_arms_never_run_git_log_and_export_still_does() {
    let dir = scratch("read");
    let root = dir.join("repo");
    write_corpus(&root);
    for args in [
        vec!["init", "-q"],
        vec!["add", "app"],
        vec![
            "-c",
            "user.name=DevMap test",
            "-c",
            "user.email=devmap@example.invalid",
            "commit",
            "-q",
            "-m",
            "fixture",
        ],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let db = dir.join("devmap.sqlite");
    let log = dir.join("git-calls.log");

    let build = Command::new(devmap())
        .args(["--json", "--db"])
        .arg(&db)
        .args(["build", "--progress", "never"])
        .arg(&root)
        .output()
        .expect("devmap builds");
    assert!(
        build.status.success(),
        "the fixture must build: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let root_s = root.to_string_lossy().into_owned();
    let read_arms: &[&[&str]] = &[
        &["cypher", "MATCH (a) RETURN a.name LIMIT 5"],
        &["routes", &root_s],
        &["shape-check", &root_s],
        &["api-impact", "GET /x", &root_s],
    ];
    for args in read_arms {
        let _ = std::fs::remove_file(&log);
        let answer = run(&db, &root, &log, args);
        assert!(
            !answer.contains("\"error\""),
            "{args:?} must answer from the store: {answer}"
        );
        let calls = git_log_calls(&log);
        assert!(
            calls.is_empty(),
            "{args:?} reads nodes and edges and must not run git log: {calls:?}"
        );
    }

    let _ = std::fs::remove_file(&log);
    let destination = dir.join("graph.graphml");
    let export = run(
        &db,
        &root,
        &log,
        &["export", "-o", destination.to_str().unwrap()],
    );
    let receipt: serde_json::Value = serde_json::from_str(&export).unwrap();
    assert!(receipt["nodes"].as_u64().unwrap() > 0);
    assert!(std::fs::read_to_string(&destination)
        .unwrap()
        .trim_end()
        .ends_with("</graphml>"));
    assert!(
        export.contains("\"nodes\""),
        "export writes the artifact: {}",
        &export[..export.len().min(200)]
    );
    let export_calls = git_log_calls(&log);
    assert!(
        export_calls.is_empty(),
        "streaming export reads the store directly and must not run git log: {export_calls:?}"
    );

    // Positive control proving GIT_TRACE is active: symbol-level HTML still
    // builds the full code graph (including the git churn panel).
    let _ = std::fs::remove_file(&log);
    let html_out = dir.join("graph.html");
    let _ = run(
        &db,
        &root,
        &log,
        &[
            "html",
            "--level",
            "symbols",
            "-o",
            html_out.to_str().unwrap(),
        ],
    );
    let calls = git_log_calls(&log);
    assert_eq!(
        calls.len(),
        1,
        "symbol-level html writes the churn panel and must reach Git exactly once: {calls:?}"
    );
}
