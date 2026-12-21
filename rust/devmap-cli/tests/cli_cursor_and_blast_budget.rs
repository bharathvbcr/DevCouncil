//! End-to-end CLI integration tests for:
//! - `--cursor` pagination on `impact --layers`, `explore`, `affected`, and `blast`
//!   (both JSON and text output, deterministic multi-page stepping, and fail-closed
//!   `generation_id` mismatch).
//! - `devmap blast --budget <N>` capping JSON output identically in local mode and
//!   through a live `devmap serve` daemon.
//! - `devmap impact --layers --no-tests` reporting decremented `total_impacted`
//!   and refusing `--cursor` with `--no-tests` or without `--layers`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "devmap-cli-cursor-blast-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("src")).expect("create temp repo");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com")
        .env("GIT_COMMITTER_NAME", "Ada")
        .env("GIT_COMMITTER_EMAIL", "ada@example.com")
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_devmap(repo: &Path, args: &[&str], no_daemon: bool) -> Output {
    let mut cmd = Command::new(bin());
    cmd.arg("--root").arg(repo).args(args);
    if no_daemon {
        cmd.env("DEVMAP_NO_DAEMON", "1");
    } else {
        cmd.env_remove("DEVMAP_NO_DAEMON");
        cmd.env("DEVMAP_DAEMON_PROBE_TIMEOUT_MS", "2000");
    }
    cmd.output()
        .unwrap_or_else(|e| panic!("devmap {args:?}: {e}"))
}

fn run_json(repo: &Path, args: &[&str], no_daemon: bool) -> serde_json::Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let out = run_devmap(repo, &full, no_daemon);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "devmap {full:?} failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("devmap {full:?} invalid JSON ({e}): {stdout}"))
}

/// Build a git repository with one target symbol called by `caller_count`
/// distinct production functions and `test_count` test functions, then modify
/// the target function in a second commit and build the devmap index.
fn setup_fanin_repo(label: &str, caller_count: usize, test_count: usize) -> (TempRepo, String) {
    let repo = TempRepo::new(label);
    let root = repo.path();
    git(root, &["init", "--initial-branch=main"]);
    git(root, &["config", "user.name", "Ada"]);
    git(root, &["config", "user.email", "ada@example.com"]);

    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();

    let mut lib_base = String::from("pub fn core_target(x: u32) -> u32 {\n    x + 1\n}\n\n");
    for i in 0..caller_count {
        lib_base.push_str(&format!(
            "pub fn caller_{i:02}(x: u32) -> u32 {{\n    core_target(x)\n}}\n\n"
        ));
    }
    std::fs::write(root.join("src/lib.rs"), &lib_base).unwrap();

    if test_count > 0 {
        let mut tests_src = String::from("use fixture::core_target;\n\n");
        for i in 0..test_count {
            tests_src.push_str(&format!(
                "#[test]\nfn test_caller_{i:02}() {{\n    assert_eq!(core_target(1), 2);\n}}\n\n"
            ));
        }
        std::fs::write(root.join("tests/fanin_test.rs"), &tests_src).unwrap();
    }

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "base"]);
    let base_sha = git(root, &["rev-parse", "HEAD"]);

    let lib_changed = lib_base.replace("x + 1", "x + 2");
    std::fs::write(root.join("src/lib.rs"), &lib_changed).unwrap();
    git(root, &["add", "src/lib.rs"]);
    git(root, &["commit", "-m", "change core_target"]);

    let built = run_devmap(root, &["build"], true);
    assert!(
        built.status.success(),
        "devmap build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    (repo, base_sha)
}

#[test]
fn impact_explore_affected_paginate_deterministically_via_cli_cursor() {
    let (repo, _base) = setup_fanin_repo("bands", 6, 2);
    let root = repo.path();

    // Verify impact --layers pagination via --cursor with page_limit=2.
    let mut seen_impact = Vec::new();
    let mut cursor_json = Some(r#"{"depth":1,"page_limit":2}"#.to_string());
    let mut pages = 0usize;
    while let Some(cursor) = cursor_json.take() {
        pages += 1;
        assert!(pages <= 10, "pagination loop did not terminate");
        let val = run_json(
            root,
            &[
                "impact",
                "core_target",
                "--layers",
                "--depth",
                "2",
                "--cursor",
                &cursor,
            ],
            true,
        );
        let layers = val["blast_radius"]["layers"]["items"]
            .as_array()
            .expect("blast_radius.layers.items");
        for layer in layers {
            for node in layer["nodes"].as_array().expect("layer.nodes") {
                seen_impact.push(node.as_str().unwrap().to_string());
            }
        }
        if let Some(next) = val["blast_radius"].get("next_cursor") {
            if !next.is_null() {
                cursor_json = Some(serde_json::to_string(next).unwrap());
            }
        }
    }
    assert!(pages >= 3, "expected multiple pages, got {pages}");
    let unique_impact: BTreeSet<_> = seen_impact.iter().cloned().collect();
    assert_eq!(
        unique_impact.len(),
        seen_impact.len(),
        "impact pagination must not duplicate symbols: {seen_impact:?}"
    );
    assert!(
        unique_impact.len() >= 6,
        "expected all 6 callers across pages, got {unique_impact:?}"
    );

    // Text output of impact --layers surfaces `next_cursor:` when further pages remain.
    let text_out = run_devmap(
        root,
        &[
            "impact",
            "core_target",
            "--layers",
            "--cursor",
            r#"{"depth":1,"page_limit":2}"#,
        ],
        true,
    );
    assert!(
        text_out.status.success(),
        "{}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let text_stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text_stdout.contains("next_cursor: {"),
        "expected next_cursor in text output:\n{text_stdout}"
    );

    // Verify explore --cursor pagination.
    let explore_p1 = run_json(
        root,
        &[
            "explore",
            "core_target",
            "--cursor",
            r#"{"depth":1,"page_limit":2}"#,
        ],
        true,
    );
    let explore_next = explore_p1["blast_radius"]["next_cursor"].clone();
    assert!(
        !explore_next.is_null(),
        "explore page 1 should emit blast_radius.next_cursor: {explore_p1}"
    );
    let explore_p2 = run_json(
        root,
        &[
            "explore",
            "core_target",
            "--cursor",
            &serde_json::to_string(&explore_next).unwrap(),
        ],
        true,
    );
    let p1_nodes: BTreeSet<String> = explore_p1["blast_radius"]["layers"]["items"][0]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let p2_nodes: BTreeSet<String> = explore_p2["blast_radius"]["layers"]["items"][0]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!p1_nodes.is_empty() && !p2_nodes.is_empty());
    assert!(
        p1_nodes.is_disjoint(&p2_nodes),
        "explore page 1 and page 2 must be disjoint: {p1_nodes:?} vs {p2_nodes:?}"
    );

    // Verify affected --cursor pagination.
    let affected_p1 = run_json(
        root,
        &[
            "affected",
            "core_target",
            "--cursor",
            r#"{"depth":1,"page_limit":2}"#,
        ],
        true,
    );
    let affected_next = affected_p1["blast_radius"]["next_cursor"].clone();
    assert!(
        !affected_next.is_null(),
        "affected page 1 should emit blast_radius.next_cursor: {affected_p1}"
    );
    let affected_p2 = run_json(
        root,
        &[
            "affected",
            "core_target",
            "--cursor",
            &serde_json::to_string(&affected_next).unwrap(),
        ],
        true,
    );
    let ap1: BTreeSet<String> = affected_p1["blast_radius"]["layers"]["items"][0]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let ap2: BTreeSet<String> = affected_p2["blast_radius"]["layers"]["items"][0]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!ap1.is_empty() && !ap2.is_empty());
    assert!(ap1.is_disjoint(&ap2));

    // Generation mismatch fails closed.
    let bad_gen = run_devmap(
        root,
        &[
            "impact",
            "core_target",
            "--layers",
            "--cursor",
            r#"{"depth":1,"page_limit":2,"generation_id":9999}"#,
        ],
        true,
    );
    assert!(
        !bad_gen.status.success(),
        "mismatched generation_id must fail closed"
    );
}

#[test]
fn blast_paginates_via_cursor_and_fails_closed_on_generation_mismatch() {
    let (repo, base) = setup_fanin_repo("blast-pages", 6, 0);
    let root = repo.path();

    let mut seen = Vec::new();
    let mut cursor_json = Some(r#"{"depth":1,"page_limit":2}"#.to_string());
    let mut pages = 0usize;
    while let Some(cursor) = cursor_json.take() {
        pages += 1;
        assert!(pages <= 10, "blast pagination loop did not terminate");
        let val = run_json(
            root,
            &["blast", "--since", &base, "--cursor", &cursor],
            true,
        );
        let impacted = val["impacted"].as_array().expect("impacted array");
        assert!(
            impacted.len() <= 2,
            "page_limit=2 must cap impacted per page: {val}"
        );
        for sym in impacted {
            seen.push(sym["qualified_name"].as_str().unwrap().to_string());
        }
        if let Some(next) = val.get("next_cursor") {
            if !next.is_null() {
                cursor_json = Some(serde_json::to_string(next).unwrap());
            }
        }
    }
    assert_eq!(pages, 3, "6 callers with page_limit=2 should take 3 pages");
    let unique: BTreeSet<_> = seen.iter().cloned().collect();
    assert_eq!(
        unique.len(),
        6,
        "all 6 callers must be visited once: {seen:?}"
    );

    // Text output surfaces `next_cursor:` when further pages remain.
    let text_out = run_devmap(
        root,
        &[
            "blast",
            "--since",
            &base,
            "--cursor",
            r#"{"depth":1,"page_limit":2}"#,
        ],
        true,
    );
    assert!(
        text_out.status.success(),
        "{}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        stdout.contains("next_cursor: {"),
        "expected next_cursor in blast text output:\n{stdout}"
    );

    // Generation mismatch fails closed.
    let bad_gen = run_devmap(
        root,
        &[
            "blast",
            "--since",
            &base,
            "--cursor",
            r#"{"depth":1,"page_limit":2,"generation_id":9999}"#,
        ],
        true,
    );
    assert!(
        !bad_gen.status.success(),
        "blast with mismatched generation_id must fail closed"
    );
    let stderr = String::from_utf8_lossy(&bad_gen.stderr);
    assert!(
        stderr.contains("generation mismatch"),
        "expected generation mismatch error, got: {stderr}"
    );
}

struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_daemon(root: &Path) -> DaemonGuard {
    let sock = devmap_serve::default_ipc_path_for(root);
    let child = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "serve"])
        .env("DEVMAP_MAX_IDLE_SECS", "120")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devmap serve");
    let guard = DaemonGuard { child };
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if sock.exists() {
            let status = run_devmap(root, &["status", "--json"], false);
            if status.status.success() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    guard
}

#[test]
fn blast_budget_matches_between_daemon_and_local_modes() {
    let (repo, base) = setup_fanin_repo("blast-budget", 12, 0);
    let root = repo.path();

    let unbounded = run_json(root, &["blast", "--since", &base], true);
    let unbounded_bytes = serde_json::to_string(&unbounded).unwrap().len();
    assert!(
        unbounded_bytes > 1000,
        "fixture blast JSON should exceed 1000 bytes, got {unbounded_bytes}"
    );

    // Budget of 250 tokens (~1000 bytes) caps output in local mode.
    let local_budgeted = run_json(root, &["blast", "--since", &base, "--budget", "250"], true);
    let local_bytes = serde_json::to_string(&local_budgeted).unwrap().len();
    assert!(
        local_bytes < unbounded_bytes,
        "local --budget 250 ({local_bytes}B) should be smaller than unbounded ({unbounded_bytes}B)"
    );

    // Start live daemon and verify daemon-routed `devmap blast --budget 250` produces the same capped output.
    let _daemon = spawn_daemon(root);
    let daemon_budgeted = run_json(root, &["blast", "--since", &base, "--budget", "250"], false);
    assert_eq!(
        local_budgeted["impacted"], daemon_budgeted["impacted"],
        "daemon and local blast --budget must return identical impacted lists"
    );
    assert_eq!(
        local_budgeted.get("wire_budget"),
        daemon_budgeted.get("wire_budget"),
        "daemon and local blast --budget must produce identical wire_budget metadata"
    );
}

#[test]
fn impact_layers_no_tests_decrements_total_impacted_and_refuses_cursor() {
    let (repo, _base) = setup_fanin_repo("no-tests-layers", 2, 2);
    let root = repo.path();

    let all_out = run_devmap(root, &["impact", "core_target", "--layers"], true);
    assert!(all_out.status.success());
    let all_text = String::from_utf8_lossy(&all_out.stdout);
    assert!(
        all_text.contains("blast radius: 4 impacted"),
        "expected 4 total impacted (2 prod + 2 tests):\n{all_text}"
    );

    let filtered_out = run_devmap(
        root,
        &["impact", "core_target", "--layers", "--no-tests"],
        true,
    );
    assert!(filtered_out.status.success());
    let filtered_text = String::from_utf8_lossy(&filtered_out.stdout);
    assert!(
        filtered_text.contains("blast radius: 2 impacted"),
        "expected total_impacted decremented to 2 under --no-tests:\n{filtered_text}"
    );

    // Refusal before opening store: --cursor without --layers.
    let no_layers = run_devmap(
        root,
        &["impact", "core_target", "--cursor", r#"{"depth":1}"#],
        true,
    );
    assert!(!no_layers.status.success());
    assert!(String::from_utf8_lossy(&no_layers.stderr).contains("--cursor requires --layers"));

    // Refusal before opening store: --cursor with --no-tests.
    let with_no_tests = run_devmap(
        root,
        &[
            "impact",
            "core_target",
            "--layers",
            "--no-tests",
            "--cursor",
            r#"{"depth":1}"#,
        ],
        true,
    );
    assert!(!with_no_tests.status.success());
    assert!(String::from_utf8_lossy(&with_no_tests.stderr)
        .contains("--cursor cannot be combined with --no-tests"));
}
