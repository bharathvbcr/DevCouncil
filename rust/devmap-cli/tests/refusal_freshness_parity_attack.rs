//! Probe 6 of the refusal-freshness attack: the CLI and the MCP dispatch must
//! disclose the same `source_freshness` for the same question, refusal or not.
//!
//! The CLI is the real `devmap` binary reading the store a real `devmap build`
//! wrote. The MCP side is `devmap_serve::mcp::handle_line` over a read-only
//! store on the same file. Each is a fresh process/engine, so neither has a
//! status-primed cache and both should say exactly the same thing.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use devmap_serve::mcp::{handle_line, StoreSlot, ToolSet};
use devmap_store::Store;
use serde_json::{json, Value};

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn run(root: &Path, args: &[&str]) -> Output {
    // Parity tests compare the completed lazy verdict against MCP (whose
    // default budget is 10s). Give the debug binary enough budget for
    // `PathPolicy::for_root`'s `git ls-files` pass under test load;
    // `cli_lazy_freshness_walk` covers the default 30ms budget and overrun.
    Command::new(devmap())
        .args(args)
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"))
}

fn fixture(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-refusal-parity-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    std::fs::write(
        root.join("chain.py"),
        "def a():\n    return b()\n\n\ndef b():\n    return c()\n\n\ndef c():\n    return 1\n",
    )
    .unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "a@example.invalid"],
        vec!["config", "user.name", "attack"],
        vec!["add", "-A"],
        vec!["commit", "-q", "-m", "one"],
    ] {
        let ok = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(&args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }
    let built = run(&root, &["build", "."]);
    assert!(
        built.status.success(),
        "build: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    root
}

/// Every `source_freshness` object anywhere in `value`, serialised and sorted.
/// `verified_age_ms` is when each process read its verdict, not what it says, so
/// it is dropped before comparing.
fn freshness_objects(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                if key == "source_freshness" {
                    let mut inner = inner.clone();
                    if let Some(object) = inner.as_object_mut() {
                        object.remove("verified_age_ms");
                    }
                    out.push(inner.to_string());
                } else {
                    freshness_objects(inner, out);
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| freshness_objects(item, out)),
        _ => {}
    }
}

fn collected(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    freshness_objects(value, &mut out);
    out.sort();
    out
}

fn mcp_payload(slot: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}
    })
    .to_string();
    let reply = runtime
        .block_on(handle_line(slot, &frame))
        .expect("a request is answered");
    let result = &reply["result"];
    assert!(result.is_object(), "{tool}: {reply}");
    if let Some(structured) = result.get("structuredContent") {
        return structured.clone();
    }
    let text = result["content"][0]["text"].as_str().expect("text content");
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{tool}: not JSON ({e}): {text}"))
}

fn cli_json(root: &Path, args: &[&str]) -> Value {
    let out = run(root, args);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(stdout.lines().next().unwrap_or("null")).unwrap_or_else(|e| {
        panic!(
            "devmap {args:?}: stdout not JSON ({e}): {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn the_cli_and_the_mcp_dispatch_disclose_the_same_freshness_for_a_refusal() {
    let root = fixture("p6");
    let db = devmap_extract::paths::store_path(&root);
    let lazy_store = Store::open_read_only(&db).unwrap();
    lazy_store.enable_lazy_source_verification();
    // Full answers: the default shape does not repeat an inner verdict equal to
    // the answer's own, and the CLI prints both.
    let lazy_slot = Arc::new(
        StoreSlot::ready(db.clone(), Arc::new(lazy_store))
            .with_tool_set(ToolSet::All)
            .with_full_answers(true),
    );
    let unverified_store = Store::open_read_only(&db).unwrap();
    let unverified_slot = Arc::new(
        StoreSlot::ready(db.clone(), Arc::new(unverified_store))
            .with_tool_set(ToolSet::All)
            .with_full_answers(true),
    );

    // (label, CLI argv, MCP tool, MCP arguments)
    let cases: Vec<(&str, Vec<&str>, &str, Value)> = vec![
        (
            "impact unknown",
            vec!["impact", "zz_unknown", "--json"],
            "devmap_impact",
            json!({"target": "zz_unknown"}),
        ),
        (
            "impact unknown layers",
            vec!["impact", "zz_unknown", "--layers", "--json"],
            "devmap_impact",
            json!({"target": "zz_unknown", "layers": true}),
        ),
        (
            "impact known",
            vec!["impact", "c", "--json"],
            "devmap_impact",
            json!({"target": "c"}),
        ),
        (
            "trace unknown",
            vec!["trace", "zz_unknown", "--json"],
            "devmap_trace",
            json!({"from": "zz_unknown"}),
        ),
        (
            "deps unknown",
            vec!["deps", "zz_unknown", "--json"],
            "devmap_dependencies",
            json!({"target": "zz_unknown"}),
        ),
        (
            "explore unknown",
            vec!["explore", "zz_unknown", "--json"],
            "devmap_explore",
            json!({"query": "zz_unknown"}),
        ),
        (
            "affected unknown",
            vec!["affected", "zz_unknown", "--json"],
            "devmap_affected_tests",
            json!({"targets": ["zz_unknown"]}),
        ),
    ];
    let mut disagreements = Vec::new();
    for (label, argv, tool, arguments) in cases {
        let cli = collected(&cli_json(&root, &argv));
        let mcp = collected(&mcp_payload(&lazy_slot, tool, arguments.clone()));
        eprintln!("{label} (lazy): cli={cli:?} mcp={mcp:?}");
        if cli.is_empty() || mcp.is_empty() || cli != mcp {
            disagreements.push(format!("{label} (lazy):\n  cli={cli:?}\n  mcp={mcp:?}"));
        }

        let mut opt_out_argv = vec!["--no-freshness-walk"];
        opt_out_argv.extend_from_slice(&argv);
        let cli_opt_out = collected(&cli_json(&root, &opt_out_argv));
        let mcp_unverified = collected(&mcp_payload(&unverified_slot, tool, arguments));
        eprintln!("{label} (opt-out): cli={cli_opt_out:?} mcp={mcp_unverified:?}");
        if cli_opt_out.is_empty() || mcp_unverified.is_empty() || cli_opt_out != mcp_unverified {
            disagreements.push(format!(
                "{label} (opt-out):\n  cli={cli_opt_out:?}\n  mcp={mcp_unverified:?}"
            ));
        }
    }
    assert!(
        disagreements.is_empty(),
        "CLI and MCP disagree about source_freshness:\n{}",
        disagreements.join("\n")
    );
}
