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

use devmap_serve::mcp::{handle_line, StoreSlot};
use serde_json::{json, Value};
use workspace_fixture::Fixture;

async fn call(tool: &str, arguments: Value) -> Value {
    // Any slot: `repo_path` selects the repository, and the store at its
    // standard path, for every call here.
    let slot = Arc::new(StoreSlot::new(
        std::env::temp_dir().join("devmap-ws-tools-unused.sqlite"),
    ));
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

    let pinned = Arc::new(StoreSlot::resolving(
        None,
        ws.app.clone(),
        Some(ws.app.clone()),
    ));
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
        StoreSlot::resolving(None, ws.app.clone(), Some(ws.app.clone())).with_workspace_tools(true),
    );
    for (tool, args) in &calls {
        let result = call_on(&opted, tool, args.clone()).await;
        assert_eq!(result["isError"], json!(false), "{tool}: {result}");
    }
}

#[tokio::test]
async fn workspace_clones_supports_near_blocks_include_tests_and_rejects_invalid_params() {
    let ws = fixture("clones-near-blocks");
    let near_a = r#"export function aggregateA(items: number[], factor: number, offset: number): number {
    let sum = 0;
    let count = 0;
    let peak = 0;
    for (let i = 0; i < items.length; i++) {
        const current = items[i] * factor + offset;
        if (current > 10) {
            sum += current;
            count += 1;
            if (current > peak) {
                peak = current;
            }
        } else if (current > 0) {
            sum += current * 2;
        }
    }
    if (count === 0) {
        return 0;
    }
    return sum / count + peak;
}
"#;
    let near_b = r#"export function aggregateB(items: number[], factor: number, offset: number): number {
    let sum = 0;
    let count = 0;
    let peak = 0;
    for (let i = 0; i < items.length; i++) {
        const current = items[i] * factor + offset;
        if (current > 10) {
            sum += current;
            count += 1;
            if (current > peak) {
                peak = current;
            }
        } else if (current > 0) {
            sum += current * 2;
            count += 0;
        }
    }
    if (count === 0) {
        return 0;
    }
    return sum / count + peak;
}
"#;
    let shared_loop = r#"    for (let idx = 0; idx < records.length; idx++) {
        const entry = records[idx] * 2 + 1;
        if (entry > 25) {
            acc += entry * 3 - 2;
            hits += 1;
            if (entry > maxSeen) {
                maxSeen = entry;
            }
        } else if (entry < -15) {
            acc -= entry * 2 + 1;
            misses += 1;
        } else if (entry > 0) {
            acc += entry + 4;
        } else {
            acc -= 1;
        }
    }"#;
    let block_a = format!(
        "export function runAlpha(records: number[]): number {{\n\
         let acc = 10;\n\
         let hits = 0;\n\
         let misses = 0;\n\
         let maxSeen = 0;\n\
         {shared_loop}\n\
         return acc + hits - misses + maxSeen + 1;\n\
         }}\n"
    );
    let block_b = format!(
        "export function runBeta(records: number[], tag: string): string {{\n\
         let acc = 0;\n\
         let hits = 0;\n\
         let misses = 0;\n\
         let maxSeen = 0;\n\
         const prefix = tag.trim();\n\
         {shared_loop}\n\
         return prefix + ':' + String(acc * 2 + hits + misses + maxSeen);\n\
         }}\n"
    );
    let test_dup = r#"export function testHelper(items: number[]): number {
    let acc = 0;
    for (let i = 0; i < items.length; i++) {
        if (items[i] % 2 === 0) {
            acc += items[i] * 7 + 3;
        } else {
            acc -= items[i] * 5;
        }
    }
    return acc;
}
"#;

    workspace_fixture::index(
        &ws.app,
        &[
            ("src/core.ts", &format!("{near_a}\n{block_a}\n")),
            ("tests/helper.test.ts", test_dup),
        ],
    );
    workspace_fixture::index(
        &ws.lib,
        &[
            ("src/core.ts", &format!("{near_b}\n{block_b}\n")),
            ("tests/helper.test.ts", test_dup),
        ],
    );

    let app = ws.app.display().to_string();

    // 1. kind: "near" returns cross-repo near-clone with similarity populated.
    let near = call(
        "devmap_workspace_clones",
        json!({"repo_path": app, "kind": "near", "cross_repo_only": true}),
    )
    .await;
    let near = ok(&near);
    assert!(
        near["groups"].as_array().unwrap().iter().any(|g| {
            g["kind"] == "Near"
                && g["cross_repo"] == true
                && g["repo_count"] == 2
                && g["similarity"].as_f64().is_some_and(|s| s >= 0.80)
        }),
        "expected cross-repo near group via MCP: {near}"
    );

    // 2. granularity: "blocks" returns block clones.
    let blocks = call(
        "devmap_workspace_clones",
        json!({"repo_path": app, "granularity": "blocks", "cross_repo_only": true}),
    )
    .await;
    let blocks = ok(&blocks);
    assert!(
        blocks["groups"].as_array().unwrap().iter().any(|g| {
            g["is_block"] == true
                && g["cross_repo"] == true
                && g["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|m| m["is_block"] == true && m["block_kind"].is_string())
        }),
        "expected cross-repo block group via MCP: {blocks}"
    );

    // 3. Test paths excluded by default and included with include_tests: true.
    let no_tests = call(
        "devmap_workspace_clones",
        json!({"repo_path": app, "cross_repo_only": true}),
    )
    .await;
    let no_tests = ok(&no_tests);
    assert!(no_tests["groups"].as_array().unwrap().iter().all(|g| {
        g["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["symbol_name"] != "testHelper")
    }));

    let with_tests = call(
        "devmap_workspace_clones",
        json!({"repo_path": app, "cross_repo_only": true, "include_tests": true}),
    )
    .await;
    let with_tests = ok(&with_tests);
    assert!(with_tests["groups"].as_array().unwrap().iter().any(|g| {
        g["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["symbol_name"] == "testHelper")
    }));

    // 4. Invalid kind, granularity, and min_similarity are rejected.
    for bad in [
        json!({"repo_path": app, "kind": "bogus"}),
        json!({"repo_path": app, "granularity": "lines"}),
        json!({"repo_path": app, "min_similarity": 0.0}),
        json!({"repo_path": app, "min_similarity": 1.2}),
    ] {
        let res = call("devmap_workspace_clones", bad.clone()).await;
        assert_eq!(
            res["isError"],
            json!(true),
            "expected error for {bad}: {res}"
        );
    }
}
