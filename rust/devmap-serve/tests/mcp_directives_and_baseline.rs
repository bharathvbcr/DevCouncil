//! MCP tests for read-only `baseline` and `include_suppressed` arguments on
//! `devmap_dead_symbols` and `devmap_clones`, including path-traversal
//! rejection and read-only enforcement.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use devmap_analyze::{Baseline, BaselineCloneEntry, CloneKind};
use devmap_serve::mcp::{handle_line, StoreSlot};
use devmap_store::Store;
use serde_json::{json, Value};

fn temp_repo(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-mcp-directives-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".devmap")).unwrap();
    root
}

fn build_slot(root: &Path, files: &[(&str, &str)]) -> Arc<StoreSlot> {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| devmap_extract::extract_file(path, source))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let db_path = root.join(".devmap/devmap.sqlite");
    let store = Store::open(&db_path).expect("open store");
    store.bind_repo_root(root).expect("bind repo root");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");
    let root_str = root.to_string_lossy().to_string();
    Arc::new(StoreSlot::ready(&root_str, Arc::new(store)))
}

async fn call_tool(slot: &Arc<StoreSlot>, name: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    handle_line(slot, &frame.to_string())
        .await
        .expect("response frame")
}

#[tokio::test]
async fn mcp_dead_and_clones_support_read_only_baseline_and_reject_traversal() {
    let root = temp_repo("read-only");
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
    let a_py = format!(
        "# devmap:allow-dead: external hook\ndef hook():\n    return 1\n\ndef dead_existing():\n    return 2\n\ndef dup_a(items):\n{body}\n"
    );
    let b_py = format!("def dup_b(items):\n{body}\n");
    let slot = build_slot(
        &root,
        &[
            ("setup.py", "from setuptools import setup\n\nsetup()\n"),
            ("pkg/a.py", &a_py),
            ("pkg/b.py", &b_py),
        ],
    );

    // Get clone signature from an unfiltered call first.
    let initial_clones = call_tool(&slot, "devmap_clones", json!({})).await;
    assert_eq!(initial_clones["result"]["isError"], json!(false));
    let clone_payload: Value = serde_json::from_str(
        initial_clones["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let sig = clone_payload["groups"]["items"][0]["signature"]
        .as_u64()
        .expect("clone signature");
    let kind_str = clone_payload["groups"]["items"][0]["kind"]
        .as_str()
        .unwrap();
    let kind = match kind_str {
        "Exact" | "exact" => CloneKind::Exact,
        "Structural" | "structural" => CloneKind::Structural,
        other => panic!("unexpected kind {other}"),
    };

    // Write a baseline file with one existing dead symbol, one stale dead entry,
    // and the existing clone group.
    let baseline_path = root.join(".devmap/baseline.json");
    Baseline::write_dead_section(
        &baseline_path,
        BTreeSet::from([
            "pkg/a.py::dead_existing".to_string(),
            "pkg/a.py::removed_symbol".to_string(),
        ]),
    )
    .unwrap();
    Baseline::write_clones_section(
        &baseline_path,
        BTreeSet::from([BaselineCloneEntry {
            kind,
            signature: sig,
        }]),
    )
    .unwrap();

    // 1. devmap_dead_symbols with baseline + include_suppressed.
    let dead_resp = call_tool(
        &slot,
        "devmap_dead_symbols",
        json!({
            "baseline": ".devmap/baseline.json",
            "include_suppressed": true
        }),
    )
    .await;
    assert_eq!(
        dead_resp["result"]["isError"],
        json!(false),
        "unexpected error: {dead_resp}"
    );
    let dead_payload: Value =
        serde_json::from_str(dead_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let dead_names: Vec<&str> = dead_payload["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["symbol_name"].as_str())
        .collect();
    assert!(!dead_names.contains(&"dead_existing"), "{dead_names:?}");
    assert!(!dead_names.contains(&"hook"), "{dead_names:?}");
    assert_eq!(dead_payload["suppressions"]["baseline_suppressed"], 1);
    assert_eq!(dead_payload["suppressions"]["inline_suppressed"], 1);
    assert!(
        dead_payload["suppressions"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["kind"] == "stale_baseline" && d["target"] == "pkg/a.py::removed_symbol"),
        "{dead_payload}"
    );
    assert!(
        !dead_payload["suppressions"]["suppressed_dead"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{dead_payload}"
    );

    // 2. devmap_clones with baseline.
    let clones_resp = call_tool(
        &slot,
        "devmap_clones",
        json!({
            "baseline": ".devmap/baseline.json",
            "include_suppressed": true
        }),
    )
    .await;
    assert_eq!(
        clones_resp["result"]["isError"],
        json!(false),
        "unexpected error: {clones_resp}"
    );
    let clones_payload: Value = serde_json::from_str(
        clones_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        clones_payload["groups"]["items"].as_array().unwrap().len(),
        0
    );
    assert_eq!(clones_payload["suppressions"]["baseline_suppressed"], 1);

    // 3. Path traversal is rejected.
    let traversal = call_tool(
        &slot,
        "devmap_dead_symbols",
        json!({ "baseline": "../outside.json" }),
    )
    .await;
    assert_eq!(
        traversal["result"]["isError"],
        json!(true),
        "expected isError for path traversal: {traversal}"
    );

    // 4. Write capability is NOT exposed on MCP (additionalProperties: false / unknown field).
    let write_attempt = call_tool(
        &slot,
        "devmap_dead_symbols",
        json!({ "write_baseline": ".devmap/baseline.json" }),
    )
    .await;
    assert!(
        write_attempt["error"].is_object() || write_attempt["result"]["isError"] == json!(true),
        "MCP must reject write_baseline: {write_attempt}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
