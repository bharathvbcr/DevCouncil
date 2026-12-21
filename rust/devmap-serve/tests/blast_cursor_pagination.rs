//! End-to-end MCP regression tests for `BlastBandCursor` pagination across
//! `devmap_impact`, `devmap_explore`, `devmap_affected_tests`, and
//! `devmap_blast`, plus validation and wire-budget refusal checks.

use std::collections::BTreeSet;
use std::sync::Arc;

use devmap_serve::mcp::{handle_line, tool_budget_spec, StoreSlot, ToolSet};
use devmap_store::Store;
use serde_json::{json, Value};

const DEPTH1_CALLERS: usize = 65;
const DEPTH2_CALLERS: usize = 5;

struct Fixture {
    _dir: TempDir,
    store: Arc<StoreSlot>,
    generation_id: i64,
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let unique = format!(
            "devmap-blast-cursor-{tag}-{}-{}",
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

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wide_fanout_fixture(tag: &str) -> Fixture {
    let dir = TempDir::new(tag);
    let root = dir.path();

    let core_src = "def hub(x):\n    return x + 1\n";

    let mut callers_src = String::from("from core import hub\n\n");
    for i in 0..DEPTH1_CALLERS {
        callers_src.push_str(&format!("def caller_{i:02}(x):\n    return hub(x)\n\n"));
    }

    let mut outer_src = String::from("from callers import caller_00\n\n");
    for i in 0..DEPTH2_CALLERS {
        outer_src.push_str(&format!(
            "def outer_{i:02}(x):\n    return caller_00(x)\n\n"
        ));
    }

    let test_src = "from core import hub\n\ndef test_hub_direct():\n    assert hub(1) == 2\n";

    std::fs::write(root.join("core.py"), core_src).unwrap();
    std::fs::write(root.join("callers.py"), &callers_src).unwrap();
    std::fs::write(root.join("outer.py"), &outer_src).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/test_hub.py"), test_src).unwrap();

    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "initial"]);
    let head = run_git(&["rev-parse", "HEAD"]);

    let sources = [
        ("core.py", core_src),
        ("callers.py", callers_src.as_str()),
        ("outer.py", outer_src.as_str()),
        ("tests/test_hub.py", test_src),
    ];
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
    store.restamp_latest_head(&head).expect("restamp head");
    let generation_id = store
        .latest_generation_id()
        .expect("latest generation query")
        .expect("generation present");

    Fixture {
        _dir: dir,
        store: Arc::new(
            StoreSlot::ready("blast-cursor-test", Arc::new(store)).with_tool_set(ToolSet::All),
        ),
        generation_id: i64::from(generation_id),
    }
}

async fn call_mcp(store: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": arguments
        }
    });
    handle_line(store, &frame.to_string())
        .await
        .expect("tools/call must return a JSON-RPC response frame")
}

fn unwrap_tool_json(frame: &Value, context: &str) -> Value {
    assert!(
        frame.get("error").is_none(),
        "{context}: unexpected JSON-RPC error: {frame}"
    );
    let result = frame
        .get("result")
        .unwrap_or_else(|| panic!("{context}: missing result in {frame}"));
    assert_ne!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "{context}: unexpected tool error: {result}"
    );
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{context}: missing text content in {result}"));
    serde_json::from_str(text)
        .unwrap_or_else(|err| panic!("{context}: invalid JSON payload ({err}): {text}"))
}

fn assert_rejected(frame: &Value, expected_substr: &str, context: &str) {
    if let Some(err) = frame.get("error") {
        let msg = err["message"].as_str().unwrap_or_default().to_lowercase();
        assert!(
            msg.contains(&expected_substr.to_lowercase()),
            "{context}: JSON-RPC error {err} did not contain {expected_substr:?}"
        );
        return;
    }
    let result = frame
        .get("result")
        .unwrap_or_else(|| panic!("{context}: missing both error and result: {frame}"));
    assert_eq!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "{context}: expected rejection (isError: true or JSON-RPC error), got: {frame}"
    );
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    assert!(
        text.contains(&expected_substr.to_lowercase()),
        "{context}: error text {text:?} did not contain {expected_substr:?}"
    );
}

fn expected_all_callers() -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for i in 0..DEPTH1_CALLERS {
        set.insert(format!("callers.py::caller_{i:02}"));
    }
    for i in 0..DEPTH2_CALLERS {
        set.insert(format!("outer.py::outer_{i:02}"));
    }
    set.insert("tests/test_hub.py::test_hub_direct".to_string());
    set
}

fn collect_blast_radius_nodes(
    blast_radius: &Value,
    seen: &mut BTreeSet<String>,
    context: &str,
) -> usize {
    let mut added = 0;
    let items = blast_radius["layers"]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{context}: missing layers.items in {blast_radius}"));
    for band in items {
        let nodes = band["nodes"]
            .as_array()
            .unwrap_or_else(|| panic!("{context}: missing band.nodes in {band}"));
        for node in nodes {
            let name = node
                .as_str()
                .or_else(|| node.get("qualified_name").and_then(Value::as_str))
                .unwrap_or_else(|| panic!("{context}: missing symbol name in {node}"))
                .to_string();
            assert!(
                seen.insert(name.clone()),
                "{context}: duplicate symbol {name:?} across cursor pages"
            );
            added += 1;
        }
    }
    added
}

#[tokio::test]
async fn mcp_cursor_round_trip_for_impact_explore_affected_and_blast() {
    let fx = wide_fanout_fixture("roundtrip");
    let expected = expected_all_callers();

    // 1. devmap_impact (layers: true)
    {
        let mut seen = BTreeSet::new();
        let mut cursor: Option<Value> = None;
        let mut pages = 0;
        loop {
            let mut args = json!({
                "target": "hub",
                "layers": true,
                "depth": 2,
                "budget": 20_000
            });
            if let Some(c) = cursor.take() {
                args["cursor"] = c;
            }
            let payload = unwrap_tool_json(
                &call_mcp(&fx.store, "devmap_impact", args).await,
                "devmap_impact",
            );
            let br = &payload["blast_radius"];
            let added = collect_blast_radius_nodes(br, &mut seen, "devmap_impact");
            assert!(added > 0, "devmap_impact page {pages} returned 0 nodes");
            pages += 1;
            if let Some(next) = br.get("next_cursor").filter(|v| !v.is_null()) {
                assert_eq!(next["generation_id"].as_i64(), Some(fx.generation_id));
                cursor = Some(next.clone());
            } else {
                break;
            }
            assert!(pages <= 10, "devmap_impact pagination did not terminate");
        }
        assert!(pages >= 2, "expected multiple pages for devmap_impact");
        assert_eq!(seen, expected, "devmap_impact union mismatch");
    }

    // 2. devmap_explore
    {
        let mut seen = BTreeSet::new();
        let mut cursor: Option<Value> = None;
        let mut pages = 0;
        loop {
            let mut args = json!({
                "query": "hub",
                "depth": 2,
                "budget": 20_000
            });
            if let Some(c) = cursor.take() {
                args["cursor"] = c;
            }
            let payload = unwrap_tool_json(
                &call_mcp(&fx.store, "devmap_explore", args).await,
                "devmap_explore",
            );
            let br = &payload["blast_radius"];
            let added = collect_blast_radius_nodes(br, &mut seen, "devmap_explore");
            assert!(added > 0, "devmap_explore page {pages} returned 0 nodes");
            pages += 1;
            if let Some(next) = br.get("next_cursor").filter(|v| !v.is_null()) {
                assert_eq!(next["generation_id"].as_i64(), Some(fx.generation_id));
                cursor = Some(next.clone());
            } else {
                break;
            }
            assert!(pages <= 10, "devmap_explore pagination did not terminate");
        }
        assert!(pages >= 2, "expected multiple pages for devmap_explore");
        for i in 0..DEPTH1_CALLERS {
            let sym = format!("callers.py::caller_{i:02}");
            assert!(seen.contains(&sym), "devmap_explore missing {sym}");
        }
        for i in 0..DEPTH2_CALLERS {
            let sym = format!("outer.py::outer_{i:02}");
            assert!(seen.contains(&sym), "devmap_explore missing {sym}");
        }
    }

    // 3. devmap_affected_tests
    {
        let mut seen = BTreeSet::new();
        let mut cursor: Option<Value> = None;
        let mut pages = 0;
        loop {
            let mut args = json!({
                "targets": ["hub"],
                "depth": 2,
                "budget": 20_000
            });
            if let Some(c) = cursor.take() {
                args["cursor"] = c;
            }
            let payload = unwrap_tool_json(
                &call_mcp(&fx.store, "devmap_affected_tests", args).await,
                "devmap_affected_tests",
            );
            let br = &payload["blast_radius"];
            let added = collect_blast_radius_nodes(br, &mut seen, "devmap_affected_tests");
            assert!(
                added > 0,
                "devmap_affected_tests page {pages} returned 0 nodes"
            );
            pages += 1;
            if let Some(next) = br.get("next_cursor").filter(|v| !v.is_null()) {
                assert_eq!(next["generation_id"].as_i64(), Some(fx.generation_id));
                cursor = Some(next.clone());
            } else {
                break;
            }
            assert!(
                pages <= 10,
                "devmap_affected_tests pagination did not terminate"
            );
        }
        assert!(
            pages >= 2,
            "expected multiple pages for devmap_affected_tests"
        );
        assert!(
            expected.is_subset(&seen),
            "devmap_affected_tests missing expected callers: {:?}",
            expected.difference(&seen).collect::<Vec<_>>()
        );
    }

    // 4. devmap_blast (using `at` line range on core.py::hub)
    {
        let mut seen = BTreeSet::new();
        let mut cursor: Option<Value> = None;
        let mut pages = 0;
        loop {
            let mut args = json!({
                "at": "core.py:1-2",
                "depth": 2
            });
            if let Some(c) = cursor.take() {
                args["cursor"] = c;
            }
            let payload = unwrap_tool_json(
                &call_mcp(&fx.store, "devmap_blast", args).await,
                "devmap_blast",
            );
            let impacted = payload["impacted"]
                .as_array()
                .unwrap_or_else(|| panic!("devmap_blast: missing impacted in {payload}"));
            assert!(
                !impacted.is_empty(),
                "devmap_blast page {pages} returned 0 impacted nodes"
            );
            for node in impacted {
                let name = node
                    .get("qualified_name")
                    .or_else(|| node.get("symbol"))
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| panic!("devmap_blast: missing symbol name in {node}"))
                    .to_string();
                assert!(
                    seen.insert(name.clone()),
                    "devmap_blast: duplicate symbol {name:?} across cursor pages"
                );
            }
            pages += 1;
            if let Some(next) = payload.get("next_cursor").filter(|v| !v.is_null()) {
                assert_eq!(next["generation_id"].as_i64(), Some(fx.generation_id));
                cursor = Some(next.clone());
            } else {
                break;
            }
            assert!(pages <= 10, "devmap_blast pagination did not terminate");
        }
        assert!(pages >= 2, "expected multiple pages for devmap_blast");
        assert_eq!(seen, expected, "devmap_blast union mismatch");
    }
}

#[tokio::test]
async fn mcp_cursor_validation_and_generation_fail_closed() {
    let fx = wide_fanout_fixture("validation");
    let valid_cursor = json!({"depth": 1, "generation_id": fx.generation_id});
    let stale_cursor = json!({"depth": 1, "generation_id": fx.generation_id + 999});

    // devmap_impact without layers: true rejects cursor
    assert_rejected(
        &call_mcp(
            &fx.store,
            "devmap_impact",
            json!({"target": "hub", "cursor": valid_cursor}),
        )
        .await,
        "layers",
        "impact without layers",
    );
    assert_rejected(
        &call_mcp(
            &fx.store,
            "devmap_impact",
            json!({"target": "hub", "layers": false, "cursor": valid_cursor}),
        )
        .await,
        "layers",
        "impact with layers=false",
    );

    let tool_bases: [(&str, Value); 4] = [
        ("devmap_impact", json!({"target": "hub", "layers": true})),
        ("devmap_explore", json!({"query": "hub"})),
        ("devmap_affected_tests", json!({"targets": ["hub"]})),
        ("devmap_blast", json!({"at": "core.py:1-2"})),
    ];

    for (tool, base) in &tool_bases {
        // page_limit: 0 rejected
        let mut args = base.clone();
        args["cursor"] = json!({"depth": 1, "page_limit": 0});
        assert_rejected(
            &call_mcp(&fx.store, tool, args).await,
            "page_limit",
            &format!("{tool} page_limit=0"),
        );

        // depth: 0 rejected
        let mut args = base.clone();
        args["cursor"] = json!({"depth": 0});
        assert_rejected(
            &call_mcp(&fx.store, tool, args).await,
            "depth",
            &format!("{tool} depth=0"),
        );

        // stale generation_id fails closed
        let mut args = base.clone();
        args["cursor"] = stale_cursor.clone();
        assert_rejected(
            &call_mcp(&fx.store, tool, args).await,
            "generation",
            &format!("{tool} stale generation_id"),
        );

        // unknown top-level key rejected (additionalProperties: false)
        let mut args = base.clone();
        args["unknown_top_level_key"] = json!(true);
        assert_rejected(
            &call_mcp(&fx.store, tool, args).await,
            "unknown",
            &format!("{tool} unknown top-level key"),
        );

        // unknown nested key inside cursor rejected (additionalProperties: false)
        let mut args = base.clone();
        args["cursor"] = json!({"depth": 1, "bogus_field": 42});
        assert_rejected(
            &call_mcp(&fx.store, tool, args).await,
            "bogus_field",
            &format!("{tool} unknown cursor key"),
        );
    }
}

#[test]
fn wire_budget_paged_refusal_uses_live_tool_narrowing_params_never_limit() {
    for (tool_name, expected_param) in [
        ("devmap_blast", "depth"),
        ("devmap_impact", "budget"),
        ("devmap_affected_tests", "budget"),
    ] {
        let spec = tool_budget_spec(tool_name)
            .unwrap_or_else(|| panic!("missing tool_budget_spec for {tool_name}"));
        let nodes: Vec<Value> = (0..20)
            .map(|i| {
                json!({
                    "qualified_name": format!("pkg.mod_{i:02}.fn_{i:02}"),
                    "file": format!("src/pkg/mod_{i:02}.py"),
                    "summary": "x".repeat(120),
                })
            })
            .collect();
        let payload = json!({
            "blast_radius": {
                "layers": {
                    "items": [{
                        "depth": 1,
                        "nodes": nodes,
                    }],
                    "total": 20,
                    "shown": 20,
                    "hidden": 0,
                    "truncated": false
                },
                "next_cursor": {
                    "depth": 1,
                    "after_symbol": "pkg.mod_19.fn_19",
                    "generation_id": 7
                }
            }
        });

        let err = devmap_wire_budget::fit_json(Some(&spec), payload, 600)
            .expect_err(&format!("{tool_name}: expected Refusal::Paged error"));
        assert!(
            err.contains("cursor cannot be moved without skipping rows"),
            "{tool_name}: expected paged refusal message, got: {err}"
        );
        assert!(
            !err.contains("smaller `limit`"),
            "{tool_name} Refusal::Paged must not suggest `limit`, got: {err}"
        );
        assert!(
            err.contains(&format!("`{expected_param}`")),
            "{tool_name} Refusal::Paged should cite `{expected_param}`, got: {err}"
        );
    }
}
