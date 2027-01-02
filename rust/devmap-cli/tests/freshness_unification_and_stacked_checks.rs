//! Regression tests for unified freshness digests (`c3`), read-only default
//! `devmap freshness`, lazy source verification on stacked worktree lanes
//! (CLI + MCP), and read-only `devmap doctor` freshness diagnostics.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn devmap_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        // Git for Windows checks files out with CRLF under its default
        // autocrlf=true, which would make a clean lane differ from its donor.
        .args(["-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_devmap(root: &Path, args: &[&str]) -> Output {
    // The assertions below need the completed lazy verdict, not whether the
    // walk beats the one-shot CLI default (30ms), which a debug binary on a
    // loaded runner can miss and then answers `fresh: null` by design. That
    // budget also bounds `devmap doctor`'s stacked-lane check. Give the walk
    // the same room the sibling parity tests do; `cli_lazy_freshness_walk`
    // covers the default budget and its overrun.
    Command::new(devmap_bin())
        .arg("--root")
        .arg(root)
        .args(args)
        .current_dir(root)
        .env_remove("DEVMAP_HOME")
        .env_remove("DEVMAP_NO_CLI_FRESHNESS")
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("TOKIO_WORKER_THREADS", "2")
        .env("RAYON_NUM_THREADS", "2")
        .output()
        .expect("run devmap")
}

fn run_json(root: &Path, args: &[&str]) -> Value {
    let out = run_devmap(root, args);
    assert!(
        out.status.success(),
        "devmap {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|err| panic!("devmap {args:?} did not emit valid JSON ({err}): {stdout}"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    crate::testdir::create(&format!("freshness-{tag}"))
        .canonicalize()
        .unwrap()
}

fn init_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/a.py"),
        "def alpha():\n    return beta()\n\n\ndef beta():\n    return 1\n",
    )
    .unwrap();
    fs::write(
        root.join("src/b.py"),
        "from a import alpha\n\n\ndef gamma():\n    return alpha()\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "initial"]);
}

#[test]
fn manifest_and_freshness_agree_on_fresh_tree_and_freshness_is_read_only_by_default() {
    let base = scratch_dir("manifest-freshness");
    let root = base.join("repo");
    init_git_repo(&root);

    let built = run_json(&root, &["--json", "build", ".", "--manifest", "--force"]);
    assert_eq!(
        built["manifest"]["freshness_source"],
        Value::String("kernel".into())
    );

    let map_path = devmap_extract::paths::repo_map_path(&root);
    let map: Value = serde_json::from_str(&fs::read_to_string(&map_path).unwrap()).unwrap();
    let head = map["generated_head"].as_str().expect("generated_head");
    let indexed = map["indexed_hash"].as_str().expect("indexed_hash");
    let content = map["content_fingerprint"]
        .as_str()
        .expect("content_fingerprint");
    assert!(
        content.starts_with("c3:"),
        "manifest must stamp c3 content_fingerprint: {content}"
    );

    let cache_path = devmap_extract::paths::content_cache_path(&root);
    assert!(
        !cache_path.exists(),
        "build --manifest must not create content_hashes.json"
    );

    // Default `devmap freshness` agrees with `devmap manifest` and stays read-only.
    let fresh = run_json(
        &root,
        &[
            "--json",
            "freshness",
            ".",
            "--expect-head",
            head,
            "--expect-indexed-hash",
            indexed,
            "--expect-content-fingerprint",
            content,
        ],
    );
    assert_eq!(
        fresh["stale"],
        Value::Bool(false),
        "fresh tree must agree with manifest stamps: {fresh}"
    );
    assert_eq!(
        fresh["checked"]["content"]["match"],
        Value::Bool(true),
        "content_fingerprint must match manifest: {fresh}"
    );
    assert_eq!(
        fresh["content_fingerprint"],
        Value::String(content.to_string())
    );
    assert!(
        !cache_path.exists(),
        "devmap freshness must be read-only by default and not create {}",
        cache_path.display()
    );

    // `--no-cache-write` remains accepted as a backwards-compatible no-op.
    let compat = run_json(
        &root,
        &[
            "--json",
            "freshness",
            ".",
            "--no-cache-write",
            "--expect-content-fingerprint",
            content,
        ],
    );
    assert_eq!(compat["stale"], Value::Bool(false), "{compat}");
    assert!(
        !cache_path.exists(),
        "--no-cache-write must not write cache/content_hashes.json"
    );

    // `devmap doctor` reports matching repo_map stamps and remains read-only.
    let doctor = run_json(&root, &["--json", "doctor"]);
    assert_eq!(
        doctor["freshness"]["repo_map"]["present"],
        Value::Bool(true),
        "{doctor}"
    );
    assert_eq!(
        doctor["freshness"]["repo_map"]["stamp_match"],
        Value::Bool(true),
        "doctor must report repo_map stamp match: {doctor}"
    );
    assert_eq!(
        doctor["freshness"]["repo_map"]["stale"],
        Value::Bool(false),
        "{doctor}"
    );
    assert_eq!(
        doctor["freshness"]["content_cache"]["present"],
        Value::Bool(false),
        "{doctor}"
    );
    assert!(
        !cache_path.exists(),
        "devmap doctor must not create cache/content_hashes.json"
    );

    // Explicit `--write-cache` persists the memo under scheme `c3`.
    let with_cache = run_json(
        &root,
        &[
            "--json",
            "freshness",
            ".",
            "--write-cache",
            "--expect-content-fingerprint",
            content,
        ],
    );
    assert_eq!(with_cache["stale"], Value::Bool(false), "{with_cache}");
    assert!(
        cache_path.is_file(),
        "--write-cache must persist {}",
        cache_path.display()
    );
    let cache_json: Value =
        serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
    assert_eq!(cache_json["scheme"], Value::String("c3".into()));

    let doctor_after_cache = run_json(&root, &["--json", "doctor"]);
    assert_eq!(
        doctor_after_cache["freshness"]["content_cache"]["present"],
        Value::Bool(true),
        "{doctor_after_cache}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn clean_stacked_lane_verifies_source_freshness_in_cli_mcp_and_doctor() {
    let base = scratch_dir("stacked-freshness");
    let main = base.join("main");
    init_git_repo(&main);

    git(&main, &["worktree", "add", "-q", "--detach", "../lane"]);
    let lane = base.join("lane").canonicalize().unwrap();

    run_json(&main, &["--json", "build", ".", "--manifest", "--force"]);
    let seeded = run_json(&lane, &["--json", "seed", "--stacked"]);
    assert_eq!(seeded["mode"], Value::String("stacked".into()), "{seeded}");

    // 1. CLI read over a clean stacked lane verifies source_freshness lazily.
    let cli_search = run_json(&lane, &["--json", "search", "--", "alpha"]);
    assert_eq!(
        cli_search["source_freshness"]["fresh"],
        Value::Bool(true),
        "clean stacked lane CLI query must report non-null fresh=true: {cli_search}"
    );

    // 2. MCP `open_lane_for_call` enables lazy verification on `base_store()`.
    let mcp_lane = devmap_serve::repo_scope::open_lane_for_call(&lane)
        .expect("open_lane_for_call")
        .expect("lane should be leased");
    assert!(!mcp_lane.has_delta_changes());
    assert!(
        mcp_lane.base_store().lazy_source_verification_enabled(),
        "open_lane_for_call must enable lazy verification on base_store()"
    );
    // Same reason as `run_devmap`: the in-process default walk budget is a
    // latency bound, not part of what this step checks.
    mcp_lane
        .base_store()
        .enable_lazy_source_verification_with_budget(std::time::Duration::from_secs(10));
    let mcp_verdict =
        devmap_query::SourceFreshness::from_store(mcp_lane.base_store().query_source_freshness());
    assert_eq!(
        mcp_verdict.fresh,
        Some(true),
        "clean stacked lane via open_lane_for_call must report fresh=Some(true): {mcp_verdict:?}"
    );
    drop(mcp_lane);

    // 3. `devmap doctor` reports the clean stacked lane's verified freshness.
    let doctor_lane = run_json(&lane, &["--json", "doctor"]);
    assert_eq!(
        doctor_lane["freshness"]["stacked_lane"]["leased"],
        Value::Bool(true),
        "{doctor_lane}"
    );
    assert_eq!(
        doctor_lane["freshness"]["stacked_lane"]["has_delta_changes"],
        Value::Bool(false),
        "{doctor_lane}"
    );
    assert_eq!(
        doctor_lane["freshness"]["stacked_lane"]["source_freshness"]["fresh"],
        Value::Bool(true),
        "doctor on clean stacked lane must report fresh=true: {doctor_lane}"
    );

    // 4. With an uncommitted stacked delta edit, `delta_source_freshness` is
    //    preserved (unverified, naming the stacked delta).
    fs::write(
        lane.join("src/a.py"),
        "def alpha():\n    return beta()\n\n\ndef beta():\n    return 2\n",
    )
    .unwrap();
    run_json(&lane, &["--json", "seed", "--sync-delta"]);

    let dirty_search = run_json(&lane, &["--json", "search", "--", "alpha"]);
    assert!(
        dirty_search["source_freshness"]["fresh"].is_null(),
        "dirty stacked lane must keep unverified delta_source_freshness: {dirty_search}"
    );
    assert!(
        dirty_search["source_freshness"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("stacked delta")),
        "{dirty_search}"
    );

    let doctor_dirty = run_json(&lane, &["--json", "doctor"]);
    assert_eq!(
        doctor_dirty["freshness"]["stacked_lane"]["has_delta_changes"],
        Value::Bool(true),
        "{doctor_dirty}"
    );
    assert!(
        doctor_dirty["freshness"]["stacked_lane"]["source_freshness"]["fresh"].is_null(),
        "{doctor_dirty}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn stacked_lane_cli_cypher_merges_edits_additions_and_tombstones() {
    let base = scratch_dir("stacked-cypher-cli");
    let main = base.join("main");
    init_git_repo(&main);

    // Add a second file that we will delete in the stacked lane.
    fs::write(
        main.join("src/doomed.py"),
        "def doomed_sym():\n    return 0\n",
    )
    .unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "add doomed"]);

    git(&main, &["worktree", "add", "-q", "--detach", "../lane"]);
    let lane = base.join("lane").canonicalize().unwrap();

    run_json(&main, &["--json", "build", ".", "--manifest", "--force"]);
    let seeded = run_json(&lane, &["--json", "seed", "--stacked"]);
    assert_eq!(seeded["mode"], Value::String("stacked".into()), "{seeded}");

    // Modify src/a.py, add src/fresh.py, delete src/doomed.py, and sync delta.
    fs::write(
        lane.join("src/a.py"),
        "from src.fresh import added_sym\n\ndef alpha():\n    return added_sym()\n",
    )
    .unwrap();
    fs::write(
        lane.join("src/fresh.py"),
        "def added_sym():\n    return 99\n",
    )
    .unwrap();
    fs::remove_file(lane.join("src/doomed.py")).unwrap();
    run_json(&lane, &["--json", "seed", "--sync-delta"]);

    // 1. CLI `devmap --json cypher` must succeed on the stacked lane and reflect delta edits.
    let node_json = run_json(&lane, &["--json", "cypher", "MATCH (a) RETURN a LIMIT 200"]);
    assert_eq!(node_json["ok"], Value::Bool(true), "{node_json}");
    let names: Vec<&str> = node_json["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["a_name"].as_str())
        .collect();
    assert!(
        names.contains(&"alpha"),
        "modified symbol missing: {names:?}"
    );
    assert!(
        names.contains(&"added_sym"),
        "added symbol missing: {names:?}"
    );
    assert!(
        !names.contains(&"doomed_sym"),
        "deleted symbol must be omitted: {names:?}"
    );
    assert!(
        node_json["source_freshness"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("stacked delta")),
        "stacked CLI cypher JSON must carry delta source_freshness: {node_json}"
    );

    // 2. CLI `devmap cypher` (human-readable text mode) must also succeed and include added_sym.
    let text_out = run_devmap(&lane, &["cypher", "MATCH (a) RETURN a LIMIT 200"]);
    assert!(
        text_out.status.success(),
        "devmap cypher text mode failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&text_out.stdout),
        String::from_utf8_lossy(&text_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        stdout.contains("added_sym"),
        "expected added_sym in text output:\n{stdout}"
    );
    assert!(
        !stdout.contains("doomed_sym"),
        "doomed_sym must not appear in text output:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn cli_and_mcp_stacked_status_match_for_dirty_tombstoned_and_unsynced_files() {
    let base = scratch_dir("stacked-status-parity");
    let main = base.join("main");
    init_git_repo(&main);

    fs::write(
        main.join("src/doomed.py"),
        "def doomed_sym():\n    return 0\n",
    )
    .unwrap();
    fs::write(
        main.join("src/unsynced.py"),
        "def original_unsynced():\n    return 1\n",
    )
    .unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "add doomed and unsynced"]);

    git(&main, &["worktree", "add", "-q", "--detach", "../lane"]);
    let lane = base.join("lane").canonicalize().unwrap();

    run_json(&main, &["--json", "build", ".", "--manifest", "--force"]);
    let seeded = run_json(&lane, &["--json", "seed", "--stacked"]);
    assert_eq!(seeded["mode"], Value::String("stacked".into()), "{seeded}");

    // 1 dirty file + 1 tombstoned file synced into delta.sqlite.
    fs::write(lane.join("src/a.py"), "def alpha():\n    return 42\n").unwrap();
    fs::remove_file(lane.join("src/doomed.py")).unwrap();
    run_json(&lane, &["--json", "seed", "--sync-delta"]);

    // Plus 1 unsynced edit not yet in delta.sqlite.
    fs::write(
        lane.join("src/unsynced.py"),
        "def edited_unsynced():\n    return 99\n",
    )
    .unwrap();

    let cli_status = run_json(&lane, &["--json", "status"]);
    assert_eq!(
        cli_status["index_state"],
        Value::String("stale".into()),
        "CLI stacked status with unsynced edit must be stale: {cli_status}"
    );
    assert_eq!(
        cli_status["is_fresh"],
        Value::Bool(false),
        "CLI stacked status with unsynced edit must report is_fresh=false: {cli_status}"
    );
    // In StackedStatus, modified_files tracks both edited and tombstoned entries,
    // so 1 edited + 1 tombstoned gives dirty_files=2, tombstoned_files=1, plus 1
    // unsynced file => pending_count = dirty_files + tombstoned_files + unsynced = 4.
    assert_eq!(
        cli_status["stacked"]["dirty_files"],
        serde_json::json!(2),
        "{cli_status}"
    );
    assert_eq!(
        cli_status["stacked"]["tombstoned_files"],
        serde_json::json!(1),
        "{cli_status}"
    );
    assert_eq!(
        cli_status["pending_count"],
        serde_json::json!(4),
        "CLI stacked pending_count must include dirty + tombstoned + unsynced: {cli_status}"
    );
    assert_eq!(
        cli_status["source_freshness"]["fresh"],
        Value::Bool(false),
        "CLI stacked status with unsynced edit must report source_freshness.fresh=false: {cli_status}"
    );
    assert!(
        cli_status["recovery_action"]["command"]
            .as_str()
            .is_some_and(|c| c.contains("devmap seed --sync-delta")),
        "CLI stacked status with unsynced edit must suggest devmap seed --sync-delta: {cli_status}"
    );

    // Compare against MCP `devmap_status` over the same stacked lane.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mcp_status = rt.block_on(async {
        let slot = std::sync::Arc::new(
            devmap_serve::mcp::StoreSlot::resolving(None, lane.clone(), Some(main.clone()))
                .with_tool_set(devmap_serve::mcp::ToolSet::All),
        );
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "devmap_status",
                "arguments": {
                    "repo_path": lane.display().to_string()
                }
            }
        });
        let parsed = devmap_serve::mcp::handle_line(&slot, &req.to_string())
            .await
            .expect("mcp reply");
        assert_eq!(
            parsed["result"]["isError"],
            serde_json::json!(false),
            "{parsed}"
        );
        parsed["result"]["structuredContent"].clone()
    });

    for field in [
        "index_state",
        "is_fresh",
        "pending_count",
        "source_freshness",
        "recovery_action",
    ] {
        assert_eq!(
            cli_status[field], mcp_status[field],
            "CLI and MCP stacked status diverged on field `{field}`:\ncli: {cli_status}\nmcp: {mcp_status}"
        );
    }

    let _ = fs::remove_dir_all(&base);
}
