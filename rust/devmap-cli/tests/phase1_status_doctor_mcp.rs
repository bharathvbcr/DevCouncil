//! Phase 1 CLI surfaces: status rebuild_required, doctor binaries, mcp --print-config.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-p1-cli-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(devmap())
        .args(args)
        .env_remove("DEVMAP_MCP_ANSWERS")
        .current_dir(root)
        .output()
        .unwrap_or_else(|e| panic!("devmap {args:?}: {e}"))
}

fn run_with_env(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(devmap());
    cmd.args(args)
        .env_remove("DEVMAP_MCP_ANSWERS")
        .current_dir(root);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output()
        .unwrap_or_else(|e| panic!("devmap {args:?}: {e}"))
}

fn one_json(output: &Output, what: &str) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or_else(|| {
        panic!(
            "{what}: empty stdout\nstderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    serde_json::from_str(line).unwrap_or_else(|e| panic!("{what}: {e}: {line}"))
}

#[test]
fn status_json_carries_rebuild_required_distinct_from_is_fresh() {
    let root = scratch("status-rebuild");
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    let build = run(&root, &["--json", "build", "."]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let status = one_json(&run(&root, &["--json", "status"]), "status");
    assert_eq!(status["rebuild_required"], false, "{status}");
    assert!(status["rebuild_reason"].is_null(), "{status}");
    assert_eq!(status["is_fresh"], true, "{status}");
}

#[test]
fn doctor_json_lists_binaries() {
    let root = scratch("doctor-bins");
    let out = run(&root, &["--json", "doctor"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "doctor");
    let bins = payload["binaries"]
        .as_array()
        .unwrap_or_else(|| panic!("binaries missing: {payload}"));
    assert!(!bins.is_empty(), "{payload}");
    assert!(payload.get("binary_skew_warning").is_some(), "{payload}");
}

#[test]
fn mcp_print_config_omits_db_by_default_and_uses_absolute_command() {
    let root = scratch("mcp-print");
    let out = run(&root, &["--json", "mcp", "--print-config"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --print-config");
    let args = payload["mcpServers"]["devmap"]["args"]
        .as_array()
        .expect("args");
    assert_eq!(args, &vec![json!("mcp")], "{payload}");
    let command = payload["mcpServers"]["devmap"]["command"]
        .as_str()
        .expect("command");
    assert!(
        Path::new(command).is_absolute(),
        "must write an absolute path: {command}"
    );
    assert_eq!(
        payload["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_TOOLS"],
        json!("core"),
        "mcp --print-config must emit DEVMAP_MCP_TOOLS=core by default: {payload}"
    );
    assert!(
        payload["mcpServers"]["devmap"]["env"]
            .get("DEVMAP_MCP_ANSWERS")
            .is_none(),
        "mcp --print-config must omit DEVMAP_MCP_ANSWERS by default: {payload}"
    );
}

#[test]
fn mcp_print_config_emits_full_answers_when_flag_requested() {
    let root = scratch("mcp-print-answers-full");
    let out = run(
        &root,
        &["--json", "mcp", "--answers", "full", "--print-config"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --answers full --print-config");
    let args = payload["mcpServers"]["devmap"]["args"]
        .as_array()
        .expect("args");
    assert_eq!(args, &vec![json!("mcp")], "{payload}");
    assert_eq!(
        payload["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_TOOLS"],
        json!("core"),
        "{payload}"
    );
    assert_eq!(
        payload["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_ANSWERS"],
        json!("full"),
        "mcp --answers full --print-config must emit DEVMAP_MCP_ANSWERS=full: {payload}"
    );
}

#[test]
fn mcp_print_config_emits_full_answers_from_env() {
    let root = scratch("mcp-print-answers-env");
    let out = run_with_env(
        &root,
        &["--json", "mcp", "--print-config"],
        &[("DEVMAP_MCP_ANSWERS", "full")],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "DEVMAP_MCP_ANSWERS=full mcp --print-config");
    let args = payload["mcpServers"]["devmap"]["args"]
        .as_array()
        .expect("args");
    assert_eq!(args, &vec![json!("mcp")], "{payload}");
    assert_eq!(
        payload["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_ANSWERS"],
        json!("full"),
        "DEVMAP_MCP_ANSWERS=full must be forwarded in env: {payload}"
    );
}

#[test]
fn mcp_print_config_emits_all_when_tools_all_requested() {
    let root = scratch("mcp-print-all");
    let out = run(
        &root,
        &["--json", "mcp", "--tools", "all", "--print-config"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --tools all --print-config");
    assert_eq!(
        payload["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_TOOLS"],
        json!("all"),
        "mcp --tools all --print-config must emit DEVMAP_MCP_TOOLS=all: {payload}"
    );
}

#[test]
fn mcp_print_config_keeps_explicit_db_override() {
    let root = scratch("mcp-print-db");
    let db = root.join("custom.sqlite");
    let out = run(
        &root,
        &[
            "--json",
            "--db",
            db.to_str().unwrap(),
            "mcp",
            "--print-config",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --print-config with --db");
    let args = payload["mcpServers"]["devmap"]["args"]
        .as_array()
        .expect("args");
    assert_eq!(args[0], "--db", "{payload}");
    assert_eq!(args[2], "mcp", "{payload}");
}

#[test]
fn mcp_print_config_forwards_root_flag() {
    let root = scratch("mcp-print-root");
    let out = run(
        &root,
        &[
            "--json",
            "--root",
            root.to_str().unwrap(),
            "mcp",
            "--print-config",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --print-config with --root");
    let args = payload["mcpServers"]["devmap"]["args"]
        .as_array()
        .expect("args");
    assert_eq!(
        args,
        &vec![json!("--root"), json!(root.to_str().unwrap()), json!("mcp")],
        "{payload}"
    );
    assert_eq!(
        payload["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_TOOLS"],
        json!("core"),
        "{payload}"
    );
}

#[test]
fn mcp_print_config_forwards_root_and_workspace_tools() {
    let root = scratch("mcp-print-root-ws");
    let out = run(
        &root,
        &[
            "--json",
            "--root",
            root.to_str().unwrap(),
            "mcp",
            "--workspace-tools",
            "--print-config",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --print-config with --root and --workspace-tools");
    let args = payload["mcpServers"]["devmap"]["args"]
        .as_array()
        .expect("args");
    assert_eq!(
        args,
        &vec![
            json!("--root"),
            json!(root.to_str().unwrap()),
            json!("mcp"),
            json!("--workspace-tools"),
        ],
        "{payload}"
    );
    assert_eq!(
        payload["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_TOOLS"],
        json!("core"),
        "{payload}"
    );
}

#[test]
fn mcp_print_config_forwards_db_and_workspace_tools() {
    let root = scratch("mcp-print-db-ws");
    let db = root.join("custom.sqlite");
    let out = run(
        &root,
        &[
            "--json",
            "--db",
            db.to_str().unwrap(),
            "mcp",
            "--workspace-tools",
            "--print-config",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --print-config with --db and --workspace-tools");
    let args = payload["mcpServers"]["devmap"]["args"]
        .as_array()
        .expect("args");
    assert_eq!(
        args,
        &vec![
            json!("--db"),
            json!(db.to_str().unwrap()),
            json!("mcp"),
            json!("--workspace-tools"),
        ],
        "{payload}"
    );
    assert_eq!(
        payload["mcpServers"]["devmap"]["env"]["DEVMAP_MCP_TOOLS"],
        json!("core"),
        "{payload}"
    );
}

#[test]
fn mcp_print_config_preserves_db_precedence_over_root() {
    let root = scratch("mcp-print-db-over-root");
    let db = root.join("custom.sqlite");
    let out = run(
        &root,
        &[
            "--json",
            "--db",
            db.to_str().unwrap(),
            "--root",
            root.to_str().unwrap(),
            "mcp",
            "--print-config",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --print-config with --db and --root");
    let args = payload["mcpServers"]["devmap"]["args"]
        .as_array()
        .expect("args");
    assert_eq!(
        args,
        &vec![json!("--db"), json!(db.to_str().unwrap()), json!("mcp")],
        "--db must take precedence over --root: {payload}"
    );
}

#[test]
fn mcp_print_config_http_ignores_stdio_flags() {
    let root = scratch("mcp-print-http");
    let out = run(
        &root,
        &[
            "--json",
            "--root",
            root.to_str().unwrap(),
            "mcp",
            "--http",
            "127.0.0.1:8080",
            "--workspace-tools",
            "--answers",
            "full",
            "--print-config",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "mcp --print-config with --http");
    let server = &payload["mcpServers"]["devmap"];
    assert_eq!(server["type"], json!("http"), "{payload}");
    assert_eq!(server["url"], json!("http://127.0.0.1:8080"), "{payload}");
    assert!(server.get("args").is_none(), "{payload}");
    assert!(server.get("env").is_none(), "{payload}");
}

#[test]
fn mcp_help_lists_all_five_workspace_tools() {
    let root = scratch("mcp-help");
    let out = run(&root, &["mcp", "--help"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("five workspace tools"),
        "help should mention five workspace tools:\n{help}"
    );
    assert!(
        !help.contains("three workspace tools"),
        "help must not contain stale three workspace tools wording:\n{help}"
    );
    for tool in [
        "devmap_workspace_search",
        "devmap_workspace_links",
        "devmap_federate_impact",
        "devmap_workspace_clones",
        "devmap_workspace_dead",
    ] {
        assert!(help.contains(tool), "help should mention {tool}:\n{help}");
    }
}
