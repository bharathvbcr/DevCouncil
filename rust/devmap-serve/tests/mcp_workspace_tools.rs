//! The workspace tools over MCP: `devmap_workspace_search`,
//! `devmap_workspace_links` and `devmap_federate_impact`.
//!
//! They are the one deliberate exception to "a call never reads outside its
//! repository", so what bounds them is pinned here: the registry comes from the
//! call's own repository and nowhere else; a registry Git tracks confines its
//! roots; no argument can widen either; a repository with no registry is told
//! so; and every row names the repository root it came from.

mod workspace_fixture;

use std::sync::Arc;

use devmap_serve::mcp::{handle_line, StoreSlot, ToolSet};
use serde_json::{json, Value};
use workspace_fixture::{Fixture, PolyrepoFixture};

async fn call(tool: &str, arguments: Value) -> Value {
    // Unpinned resolving slot: `repo_path` selects the repository, and the
    // store at its standard path, for every call here.
    let slot = Arc::new(
        StoreSlot::resolving(None, std::env::temp_dir(), None).with_tool_set(ToolSet::All),
    );
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments},
    });
    handle_line(&slot, &frame.to_string())
        .await
        .expect("a request must produce a response frame")["result"]
        .clone()
}

fn ok(result: &Value) -> &Value {
    assert_eq!(result["isError"], json!(false), "{result}");
    &result["structuredContent"]
}

fn fixture(label: &str) -> Fixture {
    Fixture::new(label).expect("git is required to decide whether the registry is trusted")
}

#[tokio::test]
async fn an_untracked_registry_answers_across_its_repositories_with_every_root_named() {
    let ws = fixture("untracked");
    let app = ws.app.display().to_string();
    let lib = ws.lib.display().to_string();

    let search = call(
        "devmap_workspace_search",
        json!({"repo_path": app, "query": "shared_helper"}),
    )
    .await;
    let search = ok(&search);
    assert_eq!(search["registry_root"], json!(app), "{search}");
    assert_eq!(search["repository"]["root"], json!(app), "{search}");
    assert_eq!(
        search["root_confinement"]["confined"],
        json!(false),
        "{search}"
    );
    assert_eq!(search["complete"], json!(true), "{search}");
    assert!(
        search["source_freshness"]["fresh"].is_null(),
        "no tree was walked, so freshness is not claimed: {search}"
    );
    assert!(
        search["source_freshness"]["reason"]
            .as_str()
            .is_some_and(|why| why.contains("`devmap workspace list --check-freshness`")),
        "`workspace list` walks no tree without the flag: {search}"
    );
    assert_eq!(search["repos_queried"], json!(2), "{search}");
    let from_lib = search["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["repo"] == "lib")
        .unwrap_or_else(|| panic!("no hit from lib: {search}"));
    assert_eq!(from_lib["repository"]["root"], json!(lib), "{search}");

    let links = call("devmap_workspace_links", json!({"repo_path": app})).await;
    let links = ok(&links);
    let import = links["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|link| link["from_repo"] == "app" && link["to_repo"] == "lib")
        .unwrap_or_else(|| panic!("no app -> lib import: {links}"));
    assert_eq!(import["from_repository"]["root"], json!(app));
    assert_eq!(import["to_repository"]["root"], json!(lib));
    assert_eq!(links["total"], links["shown"], "{links}");
    assert!(links["evidence_tiers"]["import"].is_string(), "{links}");

    let impact = call(
        "devmap_federate_impact",
        json!({"repo_path": app, "symbol": "shared_helper"}),
    )
    .await;
    let impact = ok(&impact);
    let proven = impact["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["repo"] == "app" && hit["kind"] == "import_and_call")
        .unwrap_or_else(|| panic!("no proven call from app: {impact}"));
    assert_eq!(proven["repository"]["root"], json!(app), "{impact}");
    assert_eq!(impact["complete"], json!(true), "{impact}");
    assert!(impact["evidence_tiers"]["defining_repo_import_and_call"].is_string());

    let clones = call("devmap_workspace_clones", json!({"repo_path": app})).await;
    let clones = ok(&clones);
    assert_eq!(clones["registry_root"], json!(app), "{clones}");
    assert_eq!(clones["complete"], json!(true), "{clones}");
    assert_eq!(clones["repos_total"], json!(2), "{clones}");
    assert!(clones["groups"].is_array(), "{clones}");
    assert!(clones["signed_symbols"].is_u64(), "{clones}");
    assert!(clones["unsigned_symbols"].is_u64(), "{clones}");

    let dead = call("devmap_workspace_dead", json!({"repo_path": app})).await;
    let dead = ok(&dead);
    assert_eq!(dead["registry_root"], json!(app), "{dead}");
    assert_eq!(dead["complete"], json!(true), "{dead}");
    assert_eq!(dead["repos_total"], json!(2), "{dead}");
    assert!(dead["unused_exports"].is_array(), "{dead}");
    assert!(dead["active_exports"].is_array(), "{dead}");
    assert!(dead["coverage_complete"].is_boolean(), "{dead}");
}

#[tokio::test]
async fn a_tracked_registry_is_confined_to_its_own_repository() {
    let ws = fixture("tracked");
    assert!(ws.track_registry(), "could not commit the registry");
    let app = ws.app.display().to_string();

    let search = call(
        "devmap_workspace_search",
        json!({"repo_path": app, "query": "shared_helper"}),
    )
    .await;
    let search = ok(&search);
    assert_eq!(
        search["root_confinement"]["confined"],
        json!(true),
        "{search}"
    );
    assert!(
        search["root_confinement"]["reason"]
            .as_str()
            .unwrap()
            .contains("tracked by git"),
        "{search}"
    );
    assert_eq!(search["complete"], json!(false), "{search}");
    let refused = search["unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["repo"] == "lib")
        .unwrap_or_else(|| panic!("lib was not reported unavailable: {search}"));
    assert!(
        refused["reason"].as_str().unwrap().contains("lies outside"),
        "{search}"
    );
    assert!(
        search["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["repo"] != "lib"),
        "a refused repository answered: {search}"
    );
}

#[tokio::test]
async fn a_repository_with_no_registry_is_told_so() {
    let ws = fixture("no-registry");
    std::fs::remove_file(ws.registry()).unwrap();
    for (tool, args) in [
        ("devmap_workspace_search", json!({"query": "shared_helper"})),
        ("devmap_workspace_links", json!({})),
        ("devmap_federate_impact", json!({"symbol": "shared_helper"})),
        ("devmap_workspace_clones", json!({})),
        ("devmap_workspace_dead", json!({})),
    ] {
        let mut args = args;
        args["repo_path"] = json!(ws.app.display().to_string());
        let result = call(tool, args).await;
        assert_eq!(result["isError"], json!(true), "{tool}: {result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("no workspace registry at"),
            "{tool}: {result}"
        );
    }
}

/// No argument names another manifest or lifts the confinement: the only
/// registry a call can reach is its own repository's.
#[tokio::test]
async fn no_argument_widens_what_a_workspace_call_reads() {
    let ws = fixture("no-widening");
    let app = ws.app.display().to_string();
    for (tool, extra) in [
        (
            "devmap_workspace_links",
            json!({"workspace": "/elsewhere/workspace.json"}),
        ),
        (
            "devmap_workspace_links",
            json!({"allow_external_roots": true}),
        ),
        (
            "devmap_federate_impact",
            json!({"symbol": "x", "workspace": "/elsewhere/workspace.json"}),
        ),
        (
            "devmap_workspace_clones",
            json!({"workspace": "/elsewhere/workspace.json"}),
        ),
        (
            "devmap_workspace_dead",
            json!({"allow_external_roots": true}),
        ),
    ] {
        let mut args = extra;
        args["repo_path"] = json!(app);
        let result = call(tool, args).await;
        assert_eq!(result["isError"], json!(true), "{tool}: {result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown argument"),
            "{tool}: {result}"
        );
    }
}

/// The other tools keep answering from the one repository a call names.
#[tokio::test]
async fn the_single_repository_tools_still_read_only_their_own_store() {
    let ws = fixture("scope");
    let result = call(
        "devmap_search",
        json!({"repo_path": ws.app.display().to_string(), "query": "unrelated"}),
    )
    .await;
    let found = ok(&result);
    assert_eq!(
        found["total"],
        json!(0),
        "devmap_search over app found lib's `unrelated`: {found}"
    );
}

async fn call_on(slot: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments},
    });
    handle_line(slot, &frame.to_string())
        .await
        .expect("a request must produce a response frame")["result"]
        .clone()
}

/// A server pinned with `--root` was registered under the promise that it
/// answers for that repository. It reads the registry's other repositories
/// only when started with `--workspace-tools`, and says so when it refuses.
#[tokio::test]
async fn a_pinned_server_reads_other_repositories_only_when_opted_in() {
    let ws = fixture("pinned");
    let app = ws.app.display().to_string();
    let calls = [
        (
            "devmap_workspace_search",
            json!({"repo_path": app, "query": "shared_helper"}),
        ),
        ("devmap_workspace_links", json!({"repo_path": app})),
        (
            "devmap_federate_impact",
            json!({"repo_path": app, "symbol": "shared_helper"}),
        ),
        ("devmap_workspace_clones", json!({"repo_path": app})),
        ("devmap_workspace_dead", json!({"repo_path": app})),
    ];

    let pinned = Arc::new(
        StoreSlot::resolving(None, ws.app.clone(), Some(ws.app.clone()))
            .with_tool_set(ToolSet::All),
    );
    for (tool, args) in &calls {
        let result = call_on(&pinned, tool, args.clone()).await;
        assert_eq!(result["isError"], json!(true), "{tool}: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("refused_by_pin") && text.contains("--workspace-tools"),
            "{tool}: the refusal must name the pin and the flag: {text}"
        );
    }
    // The pin still answers for its own repository.
    let own = call_on(
        &pinned,
        "devmap_search",
        json!({"repo_path": app, "query": "run"}),
    )
    .await;
    assert_eq!(own["isError"], json!(false), "{own}");

    let opted = Arc::new(
        StoreSlot::resolving(None, ws.app.clone(), Some(ws.app.clone()))
            .with_tool_set(ToolSet::All)
            .with_workspace_tools(true),
    );
    for (tool, args) in &calls {
        let result = call_on(&opted, tool, args.clone()).await;
        assert_eq!(result["isError"], json!(false), "{tool}: {result}");
    }
}

async fn call_ipc_federate_impact(owner: &std::path::Path, symbol: &str, limit: u32) -> Value {
    use devmap_serve::protocol::{handle_stream_with_state, ServeState};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let db = devmap_extract::paths::store_path(owner);
    let store = Arc::new(devmap_store::Store::open(&db).expect("open owner store"));
    let mut state = ServeState::default();
    state.owner_root = Some(owner.to_path_buf());

    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let server_task =
        tokio::spawn(async move { handle_stream_with_state(server, store, &state).await });

    let req = json!({
        "version": 1,
        "cmd": "federate_impact",
        "symbol": symbol,
        "limit": limit
    });
    client
        .write_all(format!("{req}\n").as_bytes())
        .await
        .expect("write ipc request");
    client.shutdown().await.expect("shutdown ipc writer");

    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader.read_line(&mut line).await.expect("read ipc reply");
    server_task.await.expect("server join").expect("server ok");

    let reply: Value = serde_json::from_str(line.trim()).expect("parse ipc reply");
    assert_eq!(reply["ok"], json!(true), "IPC request failed: {reply}");
    reply["result"].clone()
}

#[tokio::test]
async fn federated_impact_honesty_contract_holds_across_mcp_and_daemon_ipc() {
    let ws = fixture("honesty-contract");
    let app = ws.app.display().to_string();

    // 1. Clean workspace: complete=true, all_repos_examined=true, no walk_incomplete, no honesty.
    let mcp_clean = call(
        "devmap_federate_impact",
        json!({"repo_path": app, "symbol": "shared_helper"}),
    )
    .await;
    let mcp_clean = ok(&mcp_clean);
    let ipc_clean = call_ipc_federate_impact(&ws.app, "shared_helper", 100).await;
    for (surface, val) in [("mcp", mcp_clean), ("ipc", &ipc_clean)] {
        assert_eq!(val["complete"], json!(true), "{surface}: {val}");
        assert_eq!(val["all_repos_examined"], json!(true), "{surface}: {val}");
        assert!(val.get("walk_incomplete").is_none(), "{surface}: {val}");
        assert!(val.get("honesty").is_none(), "{surface}: {val}");
        assert_eq!(val["unavailable"], json!([]), "{surface}: {val}");
    }

    // 2. Truncated hit list (`limit: 1` when app has both import and call hits):
    //    all_repos_examined=true, complete=false, walk_incomplete non-null, honesty has node_limit.
    let mcp_trunc = call(
        "devmap_federate_impact",
        json!({"repo_path": app, "symbol": "shared_helper", "limit": 1}),
    )
    .await;
    let mcp_trunc = ok(&mcp_trunc);
    let ipc_trunc = call_ipc_federate_impact(&ws.app, "shared_helper", 1).await;
    assert_eq!(mcp_trunc["complete"], ipc_trunc["complete"]);
    assert_eq!(mcp_trunc["honesty"], ipc_trunc["honesty"]);
    for (surface, val) in [("mcp", mcp_trunc), ("ipc", &ipc_trunc)] {
        assert_eq!(val["truncated"], json!(true), "{surface}: {val}");
        assert_eq!(val["all_repos_examined"], json!(true), "{surface}: {val}");
        assert_eq!(val["complete"], json!(false), "{surface}: {val}");
        assert!(
            val["walk_incomplete"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{surface}: {val}"
        );
        let caveats = val["honesty"]["caveats"].as_array().expect("caveats");
        assert!(
            caveats.iter().any(|c| c["category"] == "node_limit"),
            "{surface}: expected node_limit caveat: {val}"
        );
    }

    // 3. Stale sibling store: all_repos_examined=true, unavailable=[], complete=false,
    //    walk_incomplete non-null, honesty has stale_store — across impact, search, and links.
    let lib_db = devmap_extract::paths::store_path(&ws.lib);
    devmap_store::Store::open(&lib_db)
        .expect("open lib store")
        .enqueue_pending_paths(&["pkg/__init__.py".to_string()])
        .expect("enqueue pending path");

    let mcp_stale = call(
        "devmap_federate_impact",
        json!({"repo_path": app, "symbol": "shared_helper"}),
    )
    .await;
    let mcp_stale = ok(&mcp_stale);
    let ipc_stale = call_ipc_federate_impact(&ws.app, "shared_helper", 100).await;
    assert_eq!(mcp_stale["complete"], ipc_stale["complete"]);
    assert_eq!(mcp_stale["honesty"], ipc_stale["honesty"]);
    for (surface, val) in [("mcp", mcp_stale), ("ipc", &ipc_stale)] {
        assert_eq!(val["all_repos_examined"], json!(true), "{surface}: {val}");
        assert_eq!(val["unavailable"], json!([]), "{surface}: {val}");
        assert_eq!(val["complete"], json!(false), "{surface}: {val}");
        assert!(
            val["walk_incomplete"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{surface}: {val}"
        );
        let caveats = val["honesty"]["caveats"].as_array().expect("caveats");
        assert!(
            caveats.iter().any(|c| c["category"] == "stale_store"),
            "{surface}: expected stale_store caveat: {val}"
        );
    }

    // `workspace_search` and `workspace_links` also fail closed on stale stores while keeping
    // `all_repos_examined: true`.
    let search_stale = call(
        "devmap_workspace_search",
        json!({"repo_path": app, "query": "shared_helper"}),
    )
    .await;
    let search_stale = ok(&search_stale);
    assert_eq!(
        search_stale["all_repos_examined"],
        json!(true),
        "{search_stale}"
    );
    assert_eq!(search_stale["complete"], json!(false), "{search_stale}");
    assert!(
        search_stale["honesty"]["caveats"]
            .as_array()
            .is_some_and(|cs| cs.iter().any(|c| c["category"] == "stale_store")),
        "{search_stale}"
    );

    let links_stale = call("devmap_workspace_links", json!({"repo_path": app})).await;
    let links_stale = ok(&links_stale);
    assert_eq!(
        links_stale["all_repos_examined"],
        json!(true),
        "{links_stale}"
    );
    assert_eq!(links_stale["complete"], json!(false), "{links_stale}");
    assert!(
        links_stale["honesty"]["caveats"]
            .as_array()
            .is_some_and(|cs| cs.iter().any(|c| c["category"] == "stale_store")),
        "{links_stale}"
    );
}

#[tokio::test]
async fn workspace_clones_accepts_near_granularity_similarity_and_include_tests() {
    let ws = fixture("clones-options");
    let app = ws.app.display().to_string();

    // Valid calls with all new parameters succeed.
    for args in [
        json!({"repo_path": app, "clone_kind": "near", "min_similarity": 0.85, "cross_repo_only": true}),
        json!({"repo_path": app, "granularity": "blocks"}),
        json!({"repo_path": app, "granularity": "all", "include_tests": true}),
    ] {
        let result = call("devmap_workspace_clones", args.clone()).await;
        let body = ok(&result);
        assert_eq!(body["complete"], json!(true), "{args}: {body}");
        assert!(body["groups"].is_array(), "{args}: {body}");
    }

    // Invalid clone_kind, legacy kind, granularity, and min_similarity are rejected cleanly.
    for bad_args in [
        json!({"repo_path": app, "clone_kind": "bogus"}),
        json!({"repo_path": app, "kind": "near"}),
        json!({"repo_path": app, "granularity": "lines"}),
        json!({"repo_path": app, "min_similarity": 0.0}),
        json!({"repo_path": app, "min_similarity": 1.5}),
    ] {
        let result = call("devmap_workspace_clones", bad_args.clone()).await;
        assert_eq!(
            result["isError"],
            json!(true),
            "expected invalid workspace_clones args to fail: {bad_args} -> {result}"
        );
    }
}

#[tokio::test]
async fn workspace_dead_returns_unified_supergraph_fields_and_applies_filters() {
    let ws = fixture("dead-filters");
    let app = ws.app.display().to_string();

    let full_resp = call("devmap_workspace_dead", json!({"repo_path": app})).await;
    let full = ok(&full_resp);
    assert!(full["internal_dead_symbols"].is_array(), "{full}");
    assert!(full["dead_clusters"].is_array(), "{full}");
    assert!(full["unreachable_files"].is_array(), "{full}");
    assert!(full["unwired_candidates"].is_array(), "{full}");
    assert!(full["unwired_excluded"].is_object(), "{full}");
    assert!(full["excluded"].is_object(), "{full}");

    let filtered_resp = call(
        "devmap_workspace_dead",
        json!({
            "repo_path": app,
            "path": "src",
            "language": "python",
            "kind": "function",
            "min_confidence": 0.4
        }),
    )
    .await;
    let filtered = ok(&filtered_resp);
    assert_eq!(filtered["complete"], json!(true), "{filtered}");
    assert!(filtered["internal_dead_symbols"].is_array(), "{filtered}");
    assert!(filtered["dead_clusters"].is_array(), "{filtered}");
    assert!(filtered["unwired_candidates"].is_array(), "{filtered}");

    // Invalid kind is rejected rather than silently returning unfiltered results.
    let bad = call(
        "devmap_workspace_dead",
        json!({"repo_path": app, "kind": "not_a_kind"}),
    )
    .await;
    assert_eq!(bad["isError"], json!(true), "{bad}");
}

fn polyrepo(label: &str) -> PolyrepoFixture {
    PolyrepoFixture::new(label).expect("git is required for polyrepo fixture")
}

async fn assert_all_five_workspace_tools_succeed(
    slot: &Arc<StoreSlot>,
    poly: &PolyrepoFixture,
    extra_args: Value,
    expected_resolved_from: &str,
) {
    let root = poly.root.display().to_string();
    let app = poly.app.display().to_string();
    let lib = poly.lib.display().to_string();

    let merge = |mut base: Value| -> Value {
        if let (Some(dst), Some(src)) = (base.as_object_mut(), extra_args.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        base
    };

    let search = call_on(
        slot,
        "devmap_workspace_search",
        merge(json!({"query": "shared_helper"})),
    )
    .await;
    let search = ok(&search);
    assert_eq!(search["registry_root"], json!(root), "{search}");
    assert_eq!(search["repository"]["root"], json!(root), "{search}");
    assert!(
        search["repository"]["store"].is_null(),
        "store-free polyrepo must report store: null: {search}"
    );
    assert_eq!(
        search["repository"]["resolved_from"],
        json!(expected_resolved_from),
        "{search}"
    );
    assert_eq!(search["repos_queried"], json!(2), "{search}");
    let from_lib = search["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["repo"] == "lib")
        .unwrap_or_else(|| panic!("no hit from lib: {search}"));
    assert_eq!(from_lib["repository"]["root"], json!(lib), "{search}");

    let links = call_on(slot, "devmap_workspace_links", merge(json!({}))).await;
    let links = ok(&links);
    assert_eq!(links["repository"]["root"], json!(root), "{links}");
    assert!(links["repository"]["store"].is_null(), "{links}");
    let import = links["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|link| link["from_repo"] == "app" && link["to_repo"] == "lib")
        .unwrap_or_else(|| panic!("no app -> lib import: {links}"));
    assert_eq!(import["from_repository"]["root"], json!(app));
    assert_eq!(import["to_repository"]["root"], json!(lib));

    let impact = call_on(
        slot,
        "devmap_federate_impact",
        merge(json!({"symbol": "shared_helper"})),
    )
    .await;
    let impact = ok(&impact);
    assert_eq!(impact["repository"]["root"], json!(root), "{impact}");
    assert!(impact["repository"]["store"].is_null(), "{impact}");
    assert_eq!(impact["complete"], json!(true), "{impact}");

    let clones = call_on(slot, "devmap_workspace_clones", merge(json!({}))).await;
    let clones = ok(&clones);
    assert_eq!(clones["repository"]["root"], json!(root), "{clones}");
    assert!(clones["repository"]["store"].is_null(), "{clones}");
    assert_eq!(clones["repos_total"], json!(2), "{clones}");

    let dead = call_on(slot, "devmap_workspace_dead", merge(json!({}))).await;
    let dead = ok(&dead);
    assert_eq!(dead["repository"]["root"], json!(root), "{dead}");
    assert!(dead["repository"]["store"].is_null(), "{dead}");
    assert_eq!(dead["repos_total"], json!(2), "{dead}");
}

#[tokio::test]
async fn unindexed_polyrepo_explicit_repo_path_runs_all_workspace_tools_and_logs_session() {
    let poly = polyrepo("explicit-repo-path");
    let slot = Arc::new(
        StoreSlot::resolving(None, std::env::temp_dir(), None).with_tool_set(ToolSet::All),
    );
    let root = poly.root.display().to_string();

    assert_all_five_workspace_tools_succeed(&slot, &poly, json!({"repo_path": root}), "repo_path")
        .await;

    // Telemetry must land under `<polyrepo>/.devmap/sessions/live.jsonl` without creating a SQLite store.
    assert!(
        !devmap_extract::paths::store_path(&poly.root).exists(),
        "workspace calls must never create a root SQLite store"
    );
    let live_log = poly.root.join(".devmap/sessions/live.jsonl");
    assert!(
        live_log.is_file(),
        "expected store-free workspace telemetry at {}",
        live_log.display()
    );

    // Single-repository tools must still reject the unindexed polyrepo root.
    let single = call_on(
        &slot,
        "devmap_search",
        json!({"repo_path": root, "query": "shared_helper"}),
    )
    .await;
    assert_eq!(
        single["isError"],
        json!(true),
        "single-repo tool must not fall back to workspace root: {single}"
    );
}

#[tokio::test]
async fn unindexed_polyrepo_implicit_mcp_roots_runs_all_workspace_tools() {
    let poly = polyrepo("implicit-mcp-roots");
    let slot = Arc::new(
        StoreSlot::resolving(None, std::env::temp_dir(), None).with_tool_set(ToolSet::All),
    );
    // Mixed IDE session: polyrepo container (workspace registry only) + indexed child `app`.
    slot.set_mcp_roots(vec![poly.root.clone(), poly.app.clone()]);

    assert_all_five_workspace_tools_succeed(&slot, &poly, json!({}), "mcp_roots").await;

    // Single-repo `devmap_status` resolves the unique indexed repo `app` and distinguishes
    // `candidate_roots` (indexed repos) from `workspace_roots` (workspace registries).
    let status = call_on(&slot, "devmap_status", json!({})).await;
    let status = ok(&status);
    assert_eq!(
        status["repository"]["root"],
        json!(poly.app.display().to_string()),
        "{status}"
    );
    assert!(
        status["repository"]["store"].is_string(),
        "store-backed status must keep string store path: {status}"
    );
    let candidate_roots = status["candidate_roots"]
        .as_array()
        .expect("candidate_roots");
    assert!(
        candidate_roots
            .iter()
            .any(|v| v.as_str() == Some(poly.app.to_str().unwrap())),
        "candidate_roots must include indexed app: {status}"
    );
    assert!(
        candidate_roots
            .iter()
            .all(|v| v.as_str() != Some(poly.root.to_str().unwrap())),
        "candidate_roots must not include unindexed polyrepo: {status}"
    );
    let workspace_roots = status["workspace_roots"]
        .as_array()
        .expect("workspace_roots must be reported when workspace registries exist");
    assert!(
        workspace_roots
            .iter()
            .any(|v| v.as_str() == Some(poly.root.to_str().unwrap())),
        "workspace_roots must include polyrepo container: {status}"
    );
}

#[tokio::test]
async fn unindexed_polyrepo_implicit_client_cwd_runs_all_workspace_tools() {
    let poly = polyrepo("implicit-client-cwd");
    let slot =
        Arc::new(StoreSlot::resolving(None, poly.root.clone(), None).with_tool_set(ToolSet::All));

    assert_all_five_workspace_tools_succeed(&slot, &poly, json!({}), "cwd").await;
}

#[tokio::test]
async fn unindexed_polyrepo_pinned_root_requires_workspace_tools_opt_in() {
    let poly = polyrepo("pinned-polyrepo");

    // Pinned without --workspace-tools must still refuse with refused_by_pin.
    let pinned_refused = Arc::new(
        StoreSlot::resolving(None, poly.root.clone(), Some(poly.root.clone()))
            .with_tool_set(ToolSet::All),
    );
    let refused = call_on(
        &pinned_refused,
        "devmap_workspace_search",
        json!({"query": "shared_helper"}),
    )
    .await;
    assert_eq!(refused["isError"], json!(true), "{refused}");
    let text = refused["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("refused_by_pin") && text.contains("--workspace-tools"),
        "expected pin refusal naming --workspace-tools: {text}"
    );

    // Pinned with --workspace-tools succeeds with implicit root and with explicit matching repo_path.
    let pinned_opted = Arc::new(
        StoreSlot::resolving(None, poly.root.clone(), Some(poly.root.clone()))
            .with_tool_set(ToolSet::All)
            .with_workspace_tools(true),
    );
    assert_all_five_workspace_tools_succeed(&pinned_opted, &poly, json!({}), "root").await;
    assert_all_five_workspace_tools_succeed(
        &pinned_opted,
        &poly,
        json!({"repo_path": poly.root.display().to_string()}),
        "repo_path",
    )
    .await;
}
