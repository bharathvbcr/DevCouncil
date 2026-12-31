//! Cross-tool contract tests for centralized health stamping.
//!
//! Guarantees that `devmap_routes`, `devmap_api_impact`, `devmap_shape_check`,
//! and `devmap_diagnostics` (`check="graph_health"`) never report
//! `index_state: "ready"` when the underlying store or artifact is stale,
//! degraded, or unbuilt.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use devmap_serve::mcp::{handle_line, structured_content_violation, StoreSlot, ToolSet};
use devmap_store::Store;
use serde_json::{json, Value};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Held by every test here that asks a store whether its sources changed. A
/// process runs at most `devmap_store::db::MAX_CONCURRENT_LAZY_WALKS` of those
/// checks at once, and a query past the cap answers "not checked" instead of
/// "stale", so tests running side by side could take each other's answer.
static SOURCE_WALKS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn scratch_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-health-contract-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir.canonicalize().expect("canonicalize scratch dir")
}

fn build_fixture(root: &Path, unavailable: Value) -> PathBuf {
    let app_py = "from fastapi import FastAPI\n\
app = FastAPI()\n\n\
@app.get(\"/api/users\")\n\
def get_users():\n\
    return {\"ids\": []}\n";
    let web_js = "export async function loadUsers() {\n\
    const res = await fetch(\"/api/users\");\n\
    const data = await res.json();\n\
    return data.ids;\n\
}\n";
    std::fs::write(root.join("app.py"), app_py).expect("write app.py");
    std::fs::write(root.join("web.js"), web_js).expect("write web.js");

    let files = [("app.py", app_py), ("web.js", web_js)];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| devmap_extract::extract_file(path, src))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let db = root.join(".devmap").join("devmap.sqlite");
    std::fs::create_dir_all(db.parent().unwrap()).expect("create .devmap");
    let store = Store::open(&db).expect("open store");
    let gen_id = store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            devmap_store::GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .expect("save generation");

    let cg_path = devmap_query::paths::code_graph_path(root);
    if let Some(parent) = cg_path.parent() {
        std::fs::create_dir_all(parent).expect("create code_graph.json parent dir");
    }
    let cg_doc = json!({
        "meta": {
            "god_nodes": [],
            "circular_imports": [],
            "hotspots": [],
            "devmap_rust": {
                "generation_id": gen_id,
                "analysis_status": "complete",
                "god_nodes_computed": true,
                "circular_imports_computed": true,
                "hotspots_computed": true,
                "unavailable": unavailable,
            }
        }
    });
    std::fs::write(&cg_path, serde_json::to_string_pretty(&cg_doc).unwrap())
        .expect("write code_graph.json");

    db
}

async fn call_tool(slot: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}
    });
    handle_line(slot, &frame.to_string())
        .await
        .expect("tool call must return a frame")
}

fn four_surfaces() -> [(&'static str, Value); 4] {
    [
        ("devmap_routes", json!({})),
        ("devmap_api_impact", json!({"route": "/api/users"})),
        ("devmap_shape_check", json!({})),
        ("devmap_diagnostics", json!({"check": "graph_health"})),
    ]
}

#[tokio::test]
async fn stale_store_never_reports_ready_across_four_surfaces() {
    let _walks = SOURCE_WALKS.lock().await;
    let root = scratch_dir("stale");
    let db = build_fixture(&root, json!([]));

    // Modify an indexed file after build so lazy source verification detects staleness.
    std::fs::write(
        root.join("app.py"),
        "from fastapi import FastAPI\n\
app = FastAPI()\n\n\
@app.get(\"/api/users\")\n\
def get_users():\n\
    return {\"ids\": [], \"extra\": True}\n",
    )
    .expect("modify app.py");

    let slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
    for (tool, args) in four_surfaces() {
        let reply = call_tool(&slot, tool, args).await;
        let result = &reply["result"];
        let sc = &result["structuredContent"];
        assert_eq!(
            sc["index_state"],
            json!("stale"),
            "{tool} must report index_state=stale on stale store: {reply}"
        );
        assert!(
            sc["recovery_action"].is_object() && sc["recovery_action"]["command"].is_string(),
            "{tool} must include recovery_action on stale store: {reply}"
        );
        assert_eq!(
            result["isError"],
            json!(false),
            "{tool} stale store is a warning, not an MCP error: {reply}"
        );
        assert!(
            structured_content_violation(tool, sc).is_none(),
            "{tool} violated outputSchema: {sc}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn degraded_store_never_reports_ready_across_four_surfaces() {
    let _walks = SOURCE_WALKS.lock().await;
    let root = scratch_dir("degraded");
    let db = build_fixture(&root, json!([]));

    // Damage the FTS index so Store::store_health reports Degraded.
    let raw = rusqlite::Connection::open(&db).expect("open raw sqlite");
    raw.execute("DELETE FROM nodes_fts", [])
        .expect("damage nodes_fts");
    drop(raw);

    let slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
    for (tool, args) in four_surfaces() {
        let reply = call_tool(&slot, tool, args).await;
        let result = &reply["result"];
        let sc = &result["structuredContent"];
        assert_eq!(
            sc["index_state"],
            json!("degraded"),
            "{tool} must report index_state=degraded on degraded store: {reply}"
        );
        assert!(
            sc["recovery_action"].is_object() && sc["recovery_action"]["command"].is_string(),
            "{tool} must include recovery_action on degraded store: {reply}"
        );
        assert_eq!(
            result["isError"],
            json!(false),
            "{tool} degraded store is a warning, not an MCP error: {reply}"
        );
        assert!(
            structured_content_violation(tool, sc).is_none(),
            "{tool} violated outputSchema: {sc}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn unbuilt_store_reports_unbuilt_and_is_error_across_four_surfaces() {
    let root = scratch_dir("unbuilt");
    let db = root.join(".devmap").join("devmap.sqlite");
    std::fs::create_dir_all(db.parent().unwrap()).expect("create .devmap");
    let _store = Store::open(&db).expect("open empty store");

    let slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
    for (tool, args) in four_surfaces() {
        let reply = call_tool(&slot, tool, args).await;
        let result = &reply["result"];
        let sc = &result["structuredContent"];
        assert_eq!(
            result["isError"],
            json!(true),
            "{tool} must set isError: true on unbuilt store: {reply}"
        );
        assert_eq!(
            sc["index_state"],
            json!("unbuilt"),
            "{tool} must report index_state=unbuilt on unbuilt store: {reply}"
        );
        assert!(
            sc["recovery_action"].is_object() && sc["recovery_action"]["command"].is_string(),
            "{tool} must include recovery_action on unbuilt store: {reply}"
        );
        assert!(
            structured_content_violation(tool, sc).is_none(),
            "{tool} violated outputSchema: {sc}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn graph_health_with_unavailable_panels_reports_degraded_even_on_fresh_store() {
    let _walks = SOURCE_WALKS.lock().await;
    let root = scratch_dir("graph-health-unavailable");
    let db = build_fixture(&root, json!(["hotspots"]));

    let slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
    let reply = call_tool(
        &slot,
        "devmap_diagnostics",
        json!({"check": "graph_health"}),
    )
    .await;
    let sc = &reply["result"]["structuredContent"];
    assert_eq!(
        sc["index_state"],
        json!("degraded"),
        "graph_health with non-empty unavailable must report degraded: {reply}"
    );
    assert!(
        sc["recovery_action"].is_object() && sc["recovery_action"]["command"].is_string(),
        "graph_health with non-empty unavailable must include recovery_action: {reply}"
    );
    assert!(
        structured_content_violation("devmap_diagnostics", sc).is_none(),
        "graph_health violated outputSchema: {sc}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn graph_health_from_an_older_generation_reports_stale() {
    let _walks = SOURCE_WALKS.lock().await;
    let root = scratch_dir("graph-health-old-generation");
    let db = build_fixture(&root, json!([]));

    // Advance the store without rewriting code_graph.json, as a `devmap build`
    // without `--manifest` does. Sources are unchanged, so only the artifact
    // is behind.
    let sources = ["app.py", "web.js"].map(|path| {
        let src = std::fs::read_to_string(root.join(path)).expect("read source");
        devmap_extract::extract_file(path, &src)
    });
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&sources);
    let resolution = resolver.resolve_all(&sources).expect("resolve");
    let analysis = devmap_analyze::analyze(&sources, &resolution);
    Store::open(&db)
        .expect("open store")
        .save_generation_with_opts(
            &sources,
            &resolution,
            &analysis,
            devmap_store::GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .expect("save second generation");

    let slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
    let reply = call_tool(
        &slot,
        "devmap_diagnostics",
        json!({"check": "graph_health"}),
    )
    .await;
    let sc = &reply["result"]["structuredContent"];
    assert_eq!(sc["index_state"], json!("stale"), "{reply}");
    assert_eq!(sc["stale"], json!(true), "{reply}");
    assert!(
        sc["stale_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("devmap build --manifest")),
        "{reply}"
    );
    assert!(
        structured_content_violation("devmap_diagnostics", sc).is_none(),
        "graph_health violated outputSchema: {sc}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn healthy_fresh_store_reports_ready_without_recovery_action_across_four_surfaces() {
    let _walks = SOURCE_WALKS.lock().await;
    let root = scratch_dir("healthy-fresh");
    let db = build_fixture(&root, json!([]));

    let slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
    for (tool, args) in four_surfaces() {
        let reply = call_tool(&slot, tool, args).await;
        let result = &reply["result"];
        let sc = &result["structuredContent"];
        assert_eq!(
            sc["index_state"],
            json!("ready"),
            "{tool} must report index_state=ready on healthy fresh store: {reply}"
        );
        assert!(
            sc.get("recovery_action").is_none(),
            "{tool} must omit recovery_action on healthy ready store: {reply}"
        );
        assert_eq!(
            result["isError"],
            json!(false),
            "{tool} must not set isError on healthy fresh store: {reply}"
        );
        assert!(
            structured_content_violation(tool, sc).is_none(),
            "{tool} violated outputSchema: {sc}"
        );
    }

    // Also verify api_impact miss path on a stale store reports stale, not ready.
    std::fs::write(
        root.join("app.py"),
        "from fastapi import FastAPI\napp = FastAPI()\n",
    )
    .expect("modify app.py");
    let stale_slot = Arc::new(StoreSlot::new(&db).with_tool_set(ToolSet::All));
    let miss_reply = call_tool(
        &stale_slot,
        "devmap_api_impact",
        json!({"route": "/api/does-not-exist"}),
    )
    .await;
    let miss_sc = &miss_reply["result"]["structuredContent"];
    assert_eq!(
        miss_sc["index_state"],
        json!("stale"),
        "devmap_api_impact miss on stale store must report stale: {miss_reply}"
    );
    assert!(
        miss_sc["recovery_action"].is_object(),
        "devmap_api_impact miss on stale store must include recovery_action: {miss_reply}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
