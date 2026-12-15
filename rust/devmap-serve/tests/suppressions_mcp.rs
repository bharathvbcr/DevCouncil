//! MCP end-to-end tests for suppression options (`suppressions_path`,
//! `include_suppressed`, `audit_suppressions`) across `devmap_dead_symbols`,
//! `devmap_clones`, `devmap_bloat`, and `devmap_diagnostics`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_serve::mcp::{handle_line, StoreSlot};
use devmap_store::Store;
use serde_json::{json, Value};

fn temp_root(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock must be after epoch")
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "devmap-mcp-suppressions-{tag}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).expect("create fixture tree");
    root
}

fn build_slot(root: &Path) -> Arc<StoreSlot> {
    let mut big_fn = String::from("def huge_worker(x):\n    acc = 0\n");
    for i in 0..45 {
        big_fn.push_str(&format!("    if x > {i}:\n        acc += x + {i}\n"));
    }
    big_fn.push_str("    return acc\n");

    let clone_a = r#"def _clone_alpha(items):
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
    let clone_b = clone_a.replace("_clone_alpha", "_clone_beta");

    let app_src = format!(
        "def main():\n    return huge_worker(1)\n\n# devmap: allow(dead, reason=\"plugin entry\")\ndef plugin_entry(v):\n    total = v + 10\n    return total * 3\n\ndef truly_dead(v):\n    total = v + 20\n    return total * 4\n\n{big_fn}\n{clone_a}\n"
    );

    fs::write(root.join("src/app.py"), &app_src).unwrap();
    fs::write(root.join("src/dup.py"), &clone_b).unwrap();

    let files = [
        ("src/app.py", app_src.as_str()),
        ("src/dup.py", clone_b.as_str()),
    ];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| devmap_extract::extract_file(path, src))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let db = root.join("index.sqlite");
    let store = Store::open(&db).expect("open store");
    let opts = devmap_store::GenerationWriteOpts {
        repo_root: Some(root.to_str().unwrap().to_string()),
        ..Default::default()
    };
    store
        .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
        .expect("save generation");
    Arc::new(StoreSlot::ready(
        db.to_string_lossy().into_owned(),
        Arc::new(store),
    ))
}

async fn call_tool(slot: &Arc<StoreSlot>, name: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments
        }
    });
    handle_line(slot, &frame.to_string())
        .await
        .expect("MCP response frame")
}

#[tokio::test]
async fn mcp_diagnostic_tools_accept_suppression_args_and_reject_unknown_properties() {
    let root = temp_root("mcp-tools");
    let slot = build_slot(&root);

    // Discover clone signature first.
    let base_clones = call_tool(&slot, "devmap_clones", json!({})).await;
    assert_eq!(
        base_clones["result"]["isError"],
        json!(false),
        "{base_clones}"
    );
    let clone_sig = base_clones["result"]["structuredContent"]["groups"]["items"][0]["signature"]
        .as_u64()
        .expect("clone signature");

    // Write custom allowlist at `custom/suppressions.toml`.
    fs::create_dir_all(root.join("custom")).unwrap();
    fs::write(
        root.join("custom/suppressions.toml"),
        format!(
            r##"
[[suppressions]]
kind = "clone"
signature = "#{clone_sig:016x}"
reason = "Intentional MCP clone"

[[suppressions]]
kind = "bloat"
path = "src/app.py"
symbol = "huge_worker"
reason = "Generated worker"

[[suppressions]]
kind = "dead"
path = "src/missing.py"
symbol = "_expired"
reason = "Old shim"
expires = "2020-01-01"
"##
        ),
    )
    .unwrap();

    // 1. devmap_dead_symbols accepts suppressions_path, include_suppressed, audit_suppressions.
    let dead = call_tool(
        &slot,
        "devmap_dead_symbols",
        json!({
            "suppressions_path": "custom/suppressions.toml",
            "include_suppressed": true,
            "audit_suppressions": true
        }),
    )
    .await;
    assert_eq!(dead["result"]["isError"], json!(false), "{dead}");
    let dead_sc = &dead["result"]["structuredContent"];
    assert_eq!(dead_sc["suppressed_count"], json!(1));
    assert_eq!(
        dead_sc["suppressed_items"][0]["symbol_name"],
        json!("plugin_entry")
    );
    assert!(
        dead_sc["stale_suppressions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["stale_reason"] == "expired"),
        "expected expired rule in stale_suppressions: {dead_sc}"
    );

    // 2. devmap_clones accepts suppression args.
    let clones = call_tool(
        &slot,
        "devmap_clones",
        json!({
            "suppressions_path": "custom/suppressions.toml",
            "include_suppressed": true,
            "audit_suppressions": true
        }),
    )
    .await;
    assert_eq!(clones["result"]["isError"], json!(false), "{clones}");
    let clones_sc = &clones["result"]["structuredContent"];
    assert_eq!(clones_sc["suppressed_count"], json!(1));
    assert!(clones_sc["groups"]["items"].as_array().unwrap().is_empty());

    // 3. devmap_bloat accepts suppression args.
    let bloat = call_tool(
        &slot,
        "devmap_bloat",
        json!({
            "min_nodes": 20,
            "suppressions_path": "custom/suppressions.toml",
            "include_suppressed": true,
            "audit_suppressions": true
        }),
    )
    .await;
    assert_eq!(bloat["result"]["isError"], json!(false), "{bloat}");
    let bloat_sc = &bloat["result"]["structuredContent"];
    assert_eq!(bloat_sc["suppressed_count"], json!(1));

    // 4. devmap_diagnostics accepts suppression args for dead_symbols and clones.
    let diag_dead = call_tool(
        &slot,
        "devmap_diagnostics",
        json!({
            "check": "dead_symbols",
            "suppressions_path": "custom/suppressions.toml",
            "include_suppressed": true,
            "audit_suppressions": true
        }),
    )
    .await;
    assert_eq!(diag_dead["result"]["isError"], json!(false), "{diag_dead}");
    assert_eq!(
        diag_dead["result"]["structuredContent"]["suppressed_count"],
        json!(1)
    );

    let diag_clones = call_tool(
        &slot,
        "devmap_diagnostics",
        json!({
            "check": "clones",
            "suppressions_path": "custom/suppressions.toml",
            "include_suppressed": true,
            "audit_suppressions": true
        }),
    )
    .await;
    assert_eq!(
        diag_clones["result"]["isError"],
        json!(false),
        "{diag_clones}"
    );
    assert_eq!(
        diag_clones["result"]["structuredContent"]["suppressed_count"],
        json!(1)
    );

    // 5. Unknown properties are still rejected (`additionalProperties: false`).
    for (tool, args) in [
        ("devmap_dead_symbols", json!({"bogus_flag": true})),
        ("devmap_clones", json!({"bogus_flag": true})),
        ("devmap_bloat", json!({"bogus_flag": true})),
        (
            "devmap_diagnostics",
            json!({"check": "dead_symbols", "bogus_flag": true}),
        ),
    ] {
        let resp = call_tool(&slot, tool, args).await;
        let rejected = resp.get("error").is_some() || resp["result"]["isError"] == json!(true);
        assert!(
            rejected,
            "{tool} must reject unknown property 'bogus_flag': {resp}"
        );
    }

    // 6. Path traversal in suppressions_path is rejected.
    let traversal = call_tool(
        &slot,
        "devmap_dead_symbols",
        json!({"suppressions_path": "../escape.toml"}),
    )
    .await;
    let traversal_rejected =
        traversal.get("error").is_some() || traversal["result"]["isError"] == json!(true);
    assert!(
        traversal_rejected,
        "devmap_dead_symbols must reject '../escape.toml': {traversal}"
    );

    let _ = fs::remove_dir_all(&root);
}
