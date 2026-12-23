//! Suppression over MCP: `devmap_dead_symbols`, `devmap_clones`,
//! `devmap_bloat` and `devmap_diagnostics` hide waived findings only when the
//! request asks, and refuse the request that cannot mean anything.

use std::sync::Arc;

use devmap_serve::mcp::{handle_line, StoreSlot, ToolSet};
use devmap_store::Store;
use serde_json::{json, Value};

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let unique = format!(
            "devmap-mcp-suppressions-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn clone_body(name: &str) -> String {
    format!(
        "def {name}(alpha, beta, gamma, delta):\n\
         \x20   step1 = alpha + beta + 7\n\
         \x20   step2 = step1 * gamma - delta\n\
         \x20   step3 = step2 + alpha * 2\n\
         \x20   if step3 > 10:\n\
         \x20       return step3 - beta\n\
         \x20   return step3 + gamma\n"
    )
}

/// One finding of each kind, each waived inline; an allowlist that waives
/// the rest of `other.py`; a second allowlist at a custom path.
fn fixture(tag: &str) -> (TempDir, Arc<StoreSlot>) {
    let dir = TempDir::new(tag);
    let root = dir.0.canonicalize().expect("canonical root");

    let mut big = String::from("def big_dispatch(x):\n    total = 0\n");
    for i in 0..45 {
        big.push_str(&format!("    if x > {i}:\n        total += x * {i} + 1\n"));
    }
    big.push_str("    return total\n");

    let app = "def main_entry():\n    return 1\n\nif __name__ == \"__main__\":\n    main_entry()\n";
    let hooks = format!(
        "# devmap: allow(unwired, reason=\"loaded by path\")\n\n\
         # devmap: allow(dead, reason=\"called by the host\")\n\
         def on_load():\n    return 2\n\n\
         def not_waived():\n    return 3\n\n\
         # devmap: allow(clone, reason=\"kept in step by hand\")\n{}\n\
         # devmap: allow(bloat, reason=\"dispatch table\")\n{big}",
        clone_body("left_copy"),
    );
    let other = format!("{}\n", clone_body("right_copy"));
    let allow = "[[suppressions]]\nkind = \"dead\"\npath = \"other.py\"\nreason = \"scheduled for removal\"\n";
    let custom = "[[suppressions]]\nkind = \"dead\"\npath = \"hooks.py\"\nsymbol = \"not_waived\"\nreason = \"listed in the custom file\"\n\n\
                  [[suppressions]]\nkind = \"dead\"\npath = \"gone.py\"\nreason = \"matches nothing\"\n";

    let sources = [
        ("app.py", app),
        ("hooks.py", hooks.as_str()),
        ("other.py", other.as_str()),
    ];
    for (path, source) in sources {
        std::fs::write(root.join(path), source).unwrap();
    }
    std::fs::create_dir_all(root.join(".devmap")).unwrap();
    std::fs::write(root.join(".devmap/suppressions.toml"), allow).unwrap();
    std::fs::create_dir_all(root.join("custom")).unwrap();
    std::fs::write(root.join("custom/allow.toml"), custom).unwrap();

    let extractions: Vec<_> = sources
        .iter()
        .map(|(path, source)| devmap_extract::extract_file(path, source))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            devmap_store::GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .expect("generation");
    let slot = Arc::new(
        StoreSlot::ready("suppressions-test", Arc::new(store)).with_tool_set(ToolSet::All),
    );
    (dir, slot)
}

async fn call(store: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    });
    handle_line(store, &frame.to_string())
        .await
        .expect("tools/call must return a JSON-RPC response frame")
}

async fn answer(store: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let frame = call(store, tool, arguments.clone()).await;
    assert!(
        frame.get("error").is_none(),
        "{tool} {arguments}: unexpected JSON-RPC error: {frame}"
    );
    let result = &frame["result"];
    assert_ne!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "{tool} {arguments}: unexpected tool error: {result}"
    );
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{tool}: missing text content in {result}"));
    serde_json::from_str(text).unwrap_or_else(|err| panic!("{tool}: invalid JSON ({err}): {text}"))
}

async fn refusal(store: &Arc<StoreSlot>, tool: &str, arguments: Value) -> String {
    let frame = call(store, tool, arguments.clone()).await;
    if let Some(error) = frame.get("error") {
        return error.to_string();
    }
    let result = &frame["result"];
    assert_eq!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "{tool} {arguments} must be refused, got {result}"
    );
    result.to_string()
}

fn dead_names(payload: &Value) -> Vec<String> {
    let mut names: Vec<String> = payload["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|row| row["symbol_name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

fn has_suppressions_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key("suppressions") || map.values().any(has_suppressions_key)
        }
        Value::Array(items) => items.iter().any(has_suppressions_key),
        _ => false,
    }
}

/// Must-fix (b), on the wire the Go gates read. The warm path sends exactly
/// these argument shapes; nothing in the repository may change what they
/// return.
#[tokio::test]
async fn a_request_without_suppression_arguments_returns_every_finding() {
    let (_dir, store) = fixture("default");

    let dead = answer(&store, "devmap_dead_symbols", json!({"budget": 4000})).await;
    assert_eq!(
        dead_names(&dead),
        [
            "big_dispatch",
            "left_copy",
            "not_waived",
            "on_load",
            "right_copy"
        ]
    );
    assert!(dead["unwired_candidates"]
        .as_array()
        .expect("unwired scan ran")
        .contains(&json!("hooks.py")));
    assert!(!has_suppressions_key(&dead), "{dead}");

    let clones = answer(&store, "devmap_clones", json!({"budget": 4000})).await;
    assert_eq!(clones["groups"]["total"], json!(1), "{clones}");
    assert!(!has_suppressions_key(&clones), "{clones}");

    let bloat = answer(&store, "devmap_bloat", json!({"budget": 4000})).await;
    assert_eq!(bloat["oversized_symbols"]["total"], json!(1), "{bloat}");
    assert!(!has_suppressions_key(&bloat), "{bloat}");

    for check in ["dead_symbols", "clones", "snapshot"] {
        let mut arguments = json!({"check": check, "budget": 8000});
        if check == "snapshot" {
            arguments["no_churn"] = json!(true);
        }
        let payload = answer(&store, "devmap_diagnostics", arguments).await;
        assert!(!has_suppressions_key(&payload), "{check}: {payload}");
        if check == "snapshot" {
            assert_eq!(payload["dead"]["total"], dead["total"], "{payload}");
            assert_eq!(payload["clones"]["groups"]["total"], json!(1));
        }
    }

    // Stating the defaults is the same request.
    let explicit_off = answer(
        &store,
        "devmap_dead_symbols",
        json!({
            "budget": 4000,
            "apply_suppressions": false,
            "include_suppressed": false,
            "audit_suppressions": false
        }),
    )
    .await;
    assert_eq!(explicit_off, dead);
}

#[tokio::test]
async fn each_tool_hides_what_was_waived_when_asked_and_counts_it() {
    let (_dir, store) = fixture("apply");

    let dead = answer(
        &store,
        "devmap_dead_symbols",
        json!({"budget": 4000, "include_suppressed": true}),
    )
    .await;
    assert_eq!(
        dead_names(&dead),
        ["big_dispatch", "left_copy", "not_waived"]
    );
    assert_eq!(dead["total"], json!(3));
    let summary = &dead["suppressions"];
    assert_eq!(summary["suppressed_by_kind"]["dead"], json!(2), "{summary}");
    assert_eq!(summary["suppressed_by_kind"]["unwired"], json!(1));
    assert_eq!(summary["suppressed_count"], json!(3));
    assert_eq!(
        summary["allowlist_path"],
        json!(".devmap/suppressions.toml")
    );
    let items = summary["suppressed_items"].as_array().expect("listed");
    assert_eq!(items.len(), 3);
    assert!(items.iter().any(|item| {
        item["symbol_name"] == json!("on_load")
            && item["source"] == json!("inline")
            && item["reason"] == json!("called by the host")
    }));
    assert!(items.iter().any(|item| {
        item["symbol_name"] == json!("right_copy") && item["source"] == json!("allowlist")
    }));
    assert!(!dead["unwired_candidates"]
        .as_array()
        .expect("unwired scan ran")
        .contains(&json!("hooks.py")));

    // An explicit allowlist replaces the discovered one, and its audit over
    // the whole population can name the rule that matches nothing.
    let custom = answer(
        &store,
        "devmap_dead_symbols",
        json!({
            "budget": 4000,
            "suppressions_path": "custom/allow.toml",
            "audit_suppressions": true
        }),
    )
    .await;
    assert_eq!(
        dead_names(&custom),
        ["big_dispatch", "left_copy", "right_copy"]
    );
    let summary = &custom["suppressions"];
    assert_eq!(summary["allowlist_path"], json!("custom/allow.toml"));
    assert!(
        summary.get("unmatched_not_evaluated").is_none(),
        "{summary}"
    );
    let stale = summary["stale_suppressions"].as_array().expect("audited");
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0]["stale_reason"], json!("unmatched"));
    assert_eq!(stale[0]["file_path"], json!("gone.py"));

    // Narrowed, the same audit withholds the verdict.
    let narrowed = answer(
        &store,
        "devmap_dead_symbols",
        json!({
            "budget": 4000,
            "paths": ["hooks.py"],
            "suppressions_path": "custom/allow.toml",
            "audit_suppressions": true
        }),
    )
    .await;
    let summary = &narrowed["suppressions"];
    assert_eq!(summary["stale_suppressions"], json!([]), "{summary}");
    assert!(summary["unmatched_not_evaluated"].is_string(), "{summary}");

    let clones = answer(
        &store,
        "devmap_clones",
        json!({"budget": 4000, "apply_suppressions": true}),
    )
    .await;
    assert_eq!(clones["groups"]["total"], json!(0), "{clones}");
    assert_eq!(clones["suppressions"]["suppressed_count"], json!(1));

    let bloat = answer(
        &store,
        "devmap_bloat",
        json!({"budget": 4000, "apply_suppressions": true}),
    )
    .await;
    assert_eq!(bloat["oversized_symbols"]["total"], json!(0), "{bloat}");
    assert_eq!(bloat["suppressions"]["suppressed_count"], json!(1));

    let dead_check = answer(
        &store,
        "devmap_diagnostics",
        json!({"check": "dead_symbols", "budget": 4000, "apply_suppressions": true}),
    )
    .await;
    assert_eq!(dead_names(&dead_check), dead_names(&dead));
    assert_eq!(dead_check["suppressions"]["suppressed_count"], json!(3));

    let clones_check = answer(
        &store,
        "devmap_diagnostics",
        json!({"check": "clones", "budget": 4000, "apply_suppressions": true}),
    )
    .await;
    assert_eq!(clones_check["groups"]["total"], json!(0));
    assert_eq!(clones_check["suppressions"]["suppressed_count"], json!(1));

    let snapshot = answer(
        &store,
        "devmap_diagnostics",
        json!({"check": "snapshot", "budget": 8000, "no_churn": true, "apply_suppressions": true}),
    )
    .await;
    assert_eq!(snapshot["dead"]["total"], json!(3), "{snapshot}");
    assert_eq!(
        snapshot["dead"]["suppressions"]["suppressed_by_kind"]["dead"],
        json!(2)
    );
    assert_eq!(snapshot["clones"]["groups"]["total"], json!(0));
    assert_eq!(
        snapshot["clones"]["suppressions"]["suppressed_count"],
        json!(1)
    );
    assert_eq!(
        snapshot["unwired"]["suppressions"]["suppressed_count"],
        json!(1)
    );
    assert!(!snapshot["unwired"]["paths"]
        .as_array()
        .expect("paths")
        .contains(&json!("hooks.py")));
}

/// Must-fix (g). `graph_health` reads `code_graph.json` and has nothing to
/// suppress. Accepting the options and ignoring them would tell the caller
/// its allowlist had been applied, or audited, by a check that read none.
#[tokio::test]
async fn graph_health_refuses_every_suppression_argument() {
    let (_dir, store) = fixture("graph-health");
    for (argument, value) in [
        ("apply_suppressions", json!(true)),
        ("suppressions_path", json!("custom/allow.toml")),
        ("include_suppressed", json!(true)),
        ("audit_suppressions", json!(true)),
    ] {
        let mut arguments = json!({"check": "graph_health"});
        arguments[argument] = value;
        let refused = refusal(&store, "devmap_diagnostics", arguments).await;
        assert!(
            refused.contains(argument) && refused.contains("graph_health"),
            "{argument}: {refused}"
        );
    }
    // Stating the defaults is not a request for suppression: the check runs
    // (and, with no `code_graph.json` in this fixture, says it has no panels).
    for arguments in [
        json!({"check": "graph_health"}),
        json!({"check": "graph_health", "apply_suppressions": false, "audit_suppressions": false}),
    ] {
        let frame = call(&store, "devmap_diagnostics", arguments)
            .await
            .to_string();
        assert!(!frame.contains("cannot be used"), "{frame}");
        assert!(frame.contains("graph_health"), "{frame}");
    }
}

#[tokio::test]
async fn an_allowlist_path_that_leaves_the_repository_is_refused() {
    let (dir, store) = fixture("paths");
    let outside = dir.0.parent().unwrap().join(format!(
        "devmap-mcp-suppressions-outside-{}.toml",
        std::process::id()
    ));
    std::fs::write(&outside, "").unwrap();

    for tool in ["devmap_dead_symbols", "devmap_clones", "devmap_bloat"] {
        for path in ["../outside.toml", "custom/../../outside.toml", "   "] {
            let refused = refusal(&store, tool, json!({"suppressions_path": path})).await;
            assert!(
                refused.contains("suppressions_path"),
                "{tool} {path:?}: {refused}"
            );
        }
        let refused = refusal(
            &store,
            tool,
            json!({"suppressions_path": outside.to_string_lossy()}),
        )
        .await;
        assert!(
            refused.contains("suppressions_path") && refused.contains("outside"),
            "{tool}: {refused}"
        );
        let refused = refusal(&store, tool, json!({"suppressions_path": "missing.toml"})).await;
        assert!(refused.contains("could not be read"), "{tool}: {refused}");
    }
    let refused = refusal(
        &store,
        "devmap_diagnostics",
        json!({"check": "snapshot", "suppressions_path": "../outside.toml"}),
    )
    .await;
    assert!(refused.contains("suppressions_path"), "{refused}");

    // Unknown suppression-shaped arguments are still unknown arguments.
    let refused = refusal(
        &store,
        "devmap_dead_symbols",
        json!({"suppress_everything": true}),
    )
    .await;
    assert!(refused.contains("suppress_everything"), "{refused}");
    let _ = std::fs::remove_file(outside);
}
