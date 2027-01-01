//! What an MCP answer costs and says, on one repository whose hub is reached
//! from enough files that every list has something to cut.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use devmap_serve::mcp::{
    handle_line, structured_content_violation, tool_specs_in, StoreSlot, ToolSet,
};
use devmap_store::Store;
use serde_json::{json, Value};

/// Files that call the hub, each with a test file that calls it.
const CALLERS: usize = 80;

/// Hops of the call chain in `chain.py`, which reaches nothing else.
const HOPS: usize = 29;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    dir: TempDir,
    slot: Arc<StoreSlot>,
}

fn git(root: &Path, args: &[&str]) -> String {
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
}

/// `core.py::hub` called from [`CALLERS`] files, changed by the last commit.
/// `broken` adds a file with syntax errors that hide calls, which leaves every
/// build of the repository degraded.
fn fixture(tag: &str, broken: bool) -> Fixture {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "devmap-answer-shape-{tag}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let root = &dir.0;

    let mut sources: Vec<(String, String)> = Vec::new();
    for i in 0..CALLERS {
        sources.push((
            format!("caller_module_number_{i:03}.py"),
            format!("from core import hub\n\n\ndef caller_{i:03}(x):\n    return hub(x)\n"),
        ));
        sources.push((
            format!("tests/test_caller_number_{i:03}.py"),
            format!(
                "from caller_module_number_{i:03} import caller_{i:03}\n\n\n\
                 def test_caller_{i:03}():\n    assert caller_{i:03}(1)\n"
            ),
        ));
    }
    let mut chain = format!("def step_function_{HOPS:02}(x):\n    return x\n");
    for i in 0..HOPS {
        let next = i + 1;
        chain.push_str(&format!(
            "\n\ndef step_function_{i:02}(x):\n    return step_function_{next:02}(x)\n"
        ));
    }
    sources.push(("chain.py".into(), chain));
    if broken {
        sources.push((
            "broken.py".into(),
            "))) } def lost(x) hub(3) class {{ other lost_two(1) ((\n\ndef ok():\n    return 1\n"
                .into(),
        ));
    }
    let before = "def hub(x):\n    return x + 1\n";
    let after = "def hub(x):\n    return x + 2\n";
    std::fs::write(root.join("core.py"), before).unwrap();
    for (path, text) in &sources {
        std::fs::write(root.join(path), text).unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);
    std::fs::write(root.join("core.py"), after).unwrap();
    git(root, &["commit", "-q", "-am", "change hub"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    sources.push(("core.py".into(), after.into()));

    let extractions: Vec<_> = sources
        .iter()
        .map(|(path, text)| devmap_extract::extract_file(path, text))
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
    Fixture {
        slot: Arc::new(
            StoreSlot::ready("answer-shape-test", Arc::new(store)).with_tool_set(ToolSet::All),
        ),
        dir,
    }
}

impl Fixture {
    /// The tool result, with both copies checked against each other and the
    /// answer checked against the schema the tool publishes.
    async fn call(&self, tool: &str, arguments: Value) -> Value {
        let frame = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        });
        let reply = handle_line(&self.slot, &frame.to_string())
            .await
            .expect("reply");
        let result = reply["result"].clone();
        assert!(result.is_object(), "{tool}: {reply}");
        if result["isError"] != json!(true) {
            let answer = &result["structuredContent"];
            assert_eq!(
                &serde_json::from_str::<Value>(text(&result)).unwrap(),
                answer
            );
            assert_eq!(structured_content_violation(tool, answer), None);
        }
        result
    }

    async fn answer(&self, tool: &str, arguments: Value) -> Value {
        let result = self.call(tool, arguments).await;
        assert_ne!(result["isError"], json!(true), "{tool}: {}", text(&result));
        result["structuredContent"].clone()
    }

    async fn refusal(&self, tool: &str, arguments: Value) -> String {
        let result = self.call(tool, arguments).await;
        assert_eq!(result["isError"], json!(true), "{tool}: {}", text(&result));
        text(&result).to_string()
    }
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or("")
}

fn len(list: &Value) -> usize {
    list.as_array().expect("array").len()
}

/// `needle` counted over every string in the answer.
fn mentions(value: &Value, needle: &str) -> usize {
    value.to_string().matches(needle).count()
}

#[tokio::test]
async fn blast_answers_an_ordinary_change_by_listing_the_nearest_files_and_tests() {
    let fixture = fixture("blast", false);
    let report = fixture
        .answer("devmap_blast", json!({"since": "HEAD^1"}))
        .await;
    assert_eq!(len(&report["files"]), 50, "{report}");
    assert_eq!(len(&report["tests"]), 50);
    // core.py, every caller and every test.
    assert_eq!(report["files_total"], json!(1 + 2 * CALLERS));
    assert_eq!(report["tests_total"], json!(CALLERS));
    assert_eq!(report["truncated"], json!(true));
    assert_eq!(report["files"][0]["path"], json!("core.py"));
    let row = &report["impacted"][0];
    assert_eq!(
        row["qualified_name"],
        json!("caller_module_number_000.py::caller_000")
    );
    assert_eq!(row["line"], json!(4), "{row}");
}

#[tokio::test]
async fn a_blast_budget_trims_the_roll_ups_and_a_refusal_names_a_budget_that_works() {
    let fixture = fixture("blast-budget", false);
    let refusal = fixture
        .refusal("devmap_blast", json!({"since": "HEAD^1", "budget": 200}))
        .await;
    assert!(refusal.contains("`depth`"), "{refusal}");
    let enough: u64 = refusal
        .split_once("Raise `budget` to ")
        .and_then(|(_, rest)| rest.split_once(' '))
        .and_then(|(number, _)| number.parse().ok())
        .unwrap_or_else(|| panic!("no working budget named: {refusal}"));
    let report = fixture
        .answer("devmap_blast", json!({"since": "HEAD^1", "budget": enough}))
        .await;
    assert!(report.to_string().len() as u64 <= enough * 4);
    assert!(len(&report["files"]) < 50);
    assert_eq!(report["files_total"], json!(1 + 2 * CALLERS));
}

#[tokio::test]
async fn a_revision_git_cannot_resolve_is_an_error() {
    let fixture = fixture("bad-rev", false);
    let refusal = fixture
        .refusal("devmap_blast", json!({"since": "nosuchrev"}))
        .await;
    assert!(refusal.contains("nosuchrev"), "{refusal}");
    assert!(refusal.contains("unknown, not empty"), "{refusal}");
}

#[tokio::test]
async fn an_index_no_build_can_improve_is_degraded_without_advice_to_build() {
    let fixture = fixture("degraded", true);
    for (tool, arguments) in [
        ("devmap_status", json!({})),
        ("devmap_impact", json!({"target": "core.py::hub"})),
        ("devmap_explore", json!({"query": "hub"})),
        ("devmap_blast", json!({"since": "HEAD^1"})),
    ] {
        let answer = fixture.answer(tool, arguments).await;
        assert_eq!(answer["index_state"], json!("degraded"), "{tool}: {answer}");
        assert_eq!(mentions(&answer, "recovery_action"), 0, "{tool}: {answer}");
    }
}

#[tokio::test]
async fn caller_rows_say_where_the_caller_starts_and_carry_no_empty_fields() {
    let fixture = fixture("lines", false);
    for (tool, arguments, rows) in [
        (
            "devmap_impact",
            json!({"target": "core.py::hub", "depth": 1}),
            "/items",
        ),
        (
            "devmap_explore",
            json!({"query": "hub"}),
            "/definitions/items/0/callers/items",
        ),
        (
            "devmap_neighbors",
            json!({"targets": ["core.py::hub"]}),
            "/neighbors/0/callers/items",
        ),
    ] {
        let answer = fixture.answer(tool, arguments).await;
        let rows = answer.pointer(rows).and_then(Value::as_array);
        let rows = rows.unwrap_or_else(|| panic!("{tool}: {answer}"));
        assert!(!rows.is_empty(), "{tool}: {answer}");
        for row in rows.iter().filter(|row| row["edge_kind"] == json!("Calls")) {
            assert_eq!(row["source_line"], json!(4), "{tool}: {row}");
        }
        assert!(rows
            .iter()
            .all(|row| row.as_object().unwrap().values().all(|v| !v.is_null())));
    }

    // A file edited since it was indexed has no line known to be right.
    let path = fixture.dir.0.join("caller_module_number_000.py");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("# moved\n{text}")).unwrap();
    let answer = fixture
        .answer(
            "devmap_impact",
            json!({"target": "core.py::hub", "depth": 1}),
        )
        .await;
    let edited = |row: &&Value| row["source_file"] == json!("caller_module_number_000.py");
    let row = answer["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(edited)
        .unwrap();
    assert!(row.get("source_line").is_none(), "{row}");
}

#[tokio::test]
async fn an_edge_answer_costs_no_more_than_the_budget_asked_for() {
    let fixture = fixture("budget", false);
    for budget in [1000usize, 2000, 4000] {
        for (tool, arguments) in [
            (
                "devmap_impact",
                json!({"target": "core.py::hub", "budget": budget}),
            ),
            (
                "devmap_impact",
                json!({"target": "core.py::hub", "budget": budget, "layers": true}),
            ),
            ("devmap_explore", json!({"query": "hub", "budget": budget})),
        ] {
            let answer = fixture.answer(tool, arguments).await;
            let bytes = answer.to_string().len();
            // Attribution is added by the transport, after the answer is fitted.
            let attribution = answer["repository"].to_string().len() + 16;
            assert!(
                bytes <= budget * 4 + attribution,
                "{tool} at budget {budget} is {bytes} bytes"
            );
        }
    }
    let impact = fixture
        .answer(
            "devmap_impact",
            json!({"target": "core.py::hub", "budget": 2000}),
        )
        .await;
    let shown = len(&impact["items"]) as u64;
    assert_eq!(impact["shown"], json!(shown));
    assert_eq!(impact["truncated"], json!(true));
    assert_eq!(
        shown + impact["hidden"].as_u64().unwrap(),
        impact["total"].as_u64().unwrap()
    );
    // The budget is spent, not merely respected.
    assert!(
        impact.to_string().len() > 6000,
        "{}",
        impact.to_string().len()
    );

    // Neighbours buys each list separately, and an unaffordable list still
    // names its nearest row.
    let neighbors = fixture
        .answer(
            "devmap_neighbors",
            json!({"targets": ["core.py::hub"], "budget": 25}),
        )
        .await;
    let callers = &neighbors["neighbors"][0]["callers"];
    assert_eq!(len(&callers["items"]), 1, "{callers}");
    assert_eq!(callers["truncated"], json!(true), "{callers}");
    assert_eq!(neighbors["truncated"], json!(true), "{neighbors}");
}

#[tokio::test]
async fn neighbors_compact_shaping_sets_root_truncated_when_callers_dropped() {
    let fixture = fixture("neighbors-root-truncated", false);
    // 80 callers * 25 tokens/edge == 2000 tokens, so the engine returns all 80
    // with truncated=false; compact byte shaping then drops rows to fit 8000 bytes.
    let neighbors = fixture
        .answer(
            "devmap_neighbors",
            json!({"targets": ["core.py::hub"], "depth": 1, "budget": 2000}),
        )
        .await;
    let callers = &neighbors["neighbors"][0]["callers"];
    assert_eq!(callers["truncated"], json!(true), "{callers}");
    assert!(
        callers["hidden"].as_u64().unwrap_or(0) > 0,
        "expected compact shaping to drop callers: {callers}"
    );
    assert_eq!(
        neighbors["truncated"],
        json!(true),
        "root truncated must reflect compact edge trimming: {neighbors}"
    );
}

#[tokio::test]
async fn explore_compact_shaping_sets_root_truncated_when_callers_dropped() {
    // Build a small repository where all inner engine sections of devmap_explore
    // fit their token budgets (so the engine sets truncated=false), but long
    // target paths push the serialized JSON over budget * 4 bytes so fit_edges
    // trims callers on the compact MCP path.
    let long_symbol = format!("target_hub_entry_{}", "segment_".repeat(70));
    let mut sources: Vec<(String, String)> = vec![(
        "target_hub.py".into(),
        format!("def {long_symbol}(x):\n    return x + 1\n"),
    )];
    let caller_count = 15usize;
    for i in 0..caller_count {
        sources.push((
            format!("caller_{i:02}.py"),
            format!(
                "from target_hub import {long_symbol}\n\n\ndef invoke_{i:02}(x):\n    return {long_symbol}(x)\n"
            ),
        ));
    }

    let extractions: Vec<_> = sources
        .iter()
        .map(|(path, text)| devmap_extract::extract_file(path, text))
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
            devmap_store::GenerationWriteOpts::default(),
        )
        .expect("generation");
    let store = Arc::new(store);

    let full_slot = Arc::new(
        StoreSlot::ready("explore-root-truncated-full", Arc::clone(&store))
            .with_tool_set(ToolSet::All)
            .with_full_answers(true),
    );
    let compact_slot = Arc::new(
        StoreSlot::ready("explore-root-truncated-compact", store).with_tool_set(ToolSet::All),
    );

    let args = json!({"query": "target_hub_entry", "depth": 1, "budget": 3000});
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "devmap_explore", "arguments": args}
    })
    .to_string();

    // First verify the unshaped engine response has truncated=false everywhere.
    let full_reply = handle_line(&full_slot, &frame).await.expect("full reply");
    let full_answer = &full_reply["result"]["structuredContent"];
    assert_eq!(full_answer["truncated"], json!(false), "{full_answer}");
    assert_eq!(
        full_answer["definitions"]["items"][0]["callers"]["truncated"],
        json!(false),
        "{full_answer}"
    );
    assert_eq!(
        len(&full_answer["definitions"]["items"][0]["callers"]["items"]),
        caller_count,
        "{full_answer}"
    );

    // On the compact MCP path, fit_edges must trim callers and propagate root truncated=true.
    let compact_reply = handle_line(&compact_slot, &frame)
        .await
        .expect("compact reply");
    let compact_result = &compact_reply["result"];
    assert_ne!(compact_result["isError"], json!(true), "{compact_reply}");
    let explore = &compact_result["structuredContent"];
    assert_eq!(
        structured_content_violation("devmap_explore", explore),
        None
    );
    let callers = &explore["definitions"]["items"][0]["callers"];
    assert_eq!(callers["truncated"], json!(true), "{callers}");
    assert!(
        callers["hidden"].as_u64().unwrap_or(0) > 0,
        "expected compact shaping to drop callers: {callers}"
    );
    assert_eq!(
        explore["truncated"],
        json!(true),
        "root truncated must reflect compact edge trimming: {explore}"
    );
}

#[tokio::test]
async fn a_caveat_and_the_index_health_are_said_once() {
    let fixture = fixture("repeats", true);
    let answer = fixture
        .answer("devmap_explore", json!({"query": "hub"}))
        .await;
    assert_eq!(mentions(&answer, "\"index_state\""), 1, "{answer}");
    let answer = fixture
        .answer(
            "devmap_impact",
            json!({"target": "core.py::hub", "depth": 1}),
        )
        .await;
    let told = answer["walk_incomplete"].as_str().expect("a caveat");
    let caveats = answer["honesty"]["caveats"].as_array().unwrap();
    assert!(!caveats.is_empty(), "honesty still says there are caveats");
    for caveat in caveats {
        assert!(caveat["kind"].is_string());
        let repeated = caveat["message"].as_str().is_some_and(|m| told.contains(m));
        assert!(!repeated, "{caveat}");
    }
}

#[tokio::test]
async fn ask_evidence_lists_ten_ranked_files_and_counts_the_rest() {
    let fixture = fixture("evidence", false);
    let pack = fixture
        .answer(
            "devmap_ask_evidence",
            json!({"query": "which caller uses the hub"}),
        )
        .await;
    assert_eq!(len(&pack["ranked_files"]), 10);
    assert!(pack["ranked_files_total"].as_u64().unwrap() > 10);
}

#[tokio::test]
async fn a_wrong_type_names_the_argument_and_shows_the_right_one() {
    let fixture = fixture("types", false);
    for (tool, arguments, expected) in [
        (
            "devmap_affected_tests",
            json!({"targets": "hub"}),
            "`targets` must be an array, for example [\"hub\"], got a string",
        ),
        (
            "devmap_search",
            json!({"query": "hub", "kinds": "function"}),
            "`kinds` must be an array, for example [\"function\"], got a string",
        ),
        (
            "devmap_impact",
            json!({"target": "hub", "budget": "2000"}),
            "`budget` must be an integer, for example 2000, got a string",
        ),
        (
            "devmap_affected_tests",
            json!({"targets": [7]}),
            "`targets[0]` must be a string, got a number",
        ),
    ] {
        assert_eq!(fixture.refusal(tool, arguments).await, expected);
    }
}

#[tokio::test]
async fn affected_tests_for_an_unknown_name_says_what_to_try() {
    let fixture = fixture("unknown", false);
    let answer = fixture
        .answer("devmap_affected_tests", json!({"targets": ["caller_00"]}))
        .await;
    let recovery = &answer["tests"]["recovery"];
    assert_eq!(recovery["kind"], json!("symbol_not_found"), "{answer}");
    assert!(len(&recovery["suggestions"]) > 0, "{recovery}");
    assert_eq!(recovery["next_tool"], json!("devmap_search"));
}

#[tokio::test]
async fn a_walk_that_stopped_where_it_was_told_to_says_so() {
    let fixture = fixture("depth", false);
    let impact = |arguments: Value| fixture.answer("devmap_impact", arguments);
    let asked = impact(json!({"target": "core.py::hub", "depth": 1})).await;
    let told = asked["walk_incomplete"].as_str().expect("still flagged");
    assert!(told.contains("direct edges only (`depth` 1)"), "{told}");
    assert_eq!(mentions(&asked, "did not complete"), 0, "{asked}");
}

/// Half a path answers a question nobody asked, so a path between two symbols
/// is whole or absent, whatever its rows cost.
#[tokio::test]
async fn a_path_between_two_symbols_is_whole_or_absent() {
    let fixture = fixture("path", false);
    let trace = |to: usize, budget: usize| {
        let arguments = json!({
            "from": "chain.py::step_function_00",
            "to": format!("chain.py::step_function_{to:02}"),
            "depth": 40,
            "budget": budget,
        });
        fixture.answer("devmap_trace", arguments)
    };
    for (to, budget) in [(HOPS, 2000), (6, 500), (6, 150)] {
        let path = trace(to, budget).await;
        let rows = path["items"].as_array().unwrap();
        assert_eq!(rows.len(), to, "budget {budget}: {path}");
        assert_eq!(
            rows[to - 1]["target_symbol"],
            json!(format!("chain.py::step_function_{to:02}"))
        );
        assert_eq!(path["truncated"], json!(false), "{path}");
        assert_eq!(path["shown"], json!(to), "{path}");
        assert!(rows.iter().all(|row| row["source_line"].is_u64()), "{path}");
        // What it cost is still told, though nothing was cut to meet it.
        let spent = path["tokens_used"].as_u64().unwrap() as usize;
        assert!(spent * 4 >= path["items"].to_string().len() - 2, "{path}");
    }
    let refused = trace(HOPS, 500).await;
    assert_eq!(len(&refused["items"]), 0, "{refused}");
    assert_eq!(refused["truncated"], json!(true));
    assert_eq!(refused["hidden"], json!(HOPS));

    // Without `to` the answer is a ranked list, and is cut like one.
    let walk = fixture
        .answer(
            "devmap_trace",
            json!({"from": "chain.py::step_function_00", "depth": 40, "budget": 500}),
        )
        .await;
    assert_eq!(walk["truncated"], json!(true), "{walk}");
    assert!((1..HOPS).contains(&len(&walk["items"])), "{walk}");
}

/// A gate decides from these lists, so the server it starts sends what the
/// engine wrote: every row the budget bought before the model's shape cut it.
#[tokio::test]
async fn full_answers_are_not_cut_or_reworded() {
    let mut fixture = fixture("full", false);
    let ask = json!({"target": "core.py::hub", "depth": 1, "budget": 2000});
    let short = fixture.answer("devmap_impact", ask.clone()).await;
    fixture.slot = Arc::new(
        Arc::into_inner(fixture.slot)
            .expect("no call is running")
            .with_full_answers(true),
    );
    let full = fixture.answer("devmap_impact", ask).await;
    assert_eq!(len(&full["items"]), CALLERS, "{full}");
    assert!(len(&short["items"]) < CALLERS, "{short}");
    assert!(full["walk_incomplete"]
        .as_str()
        .is_some_and(|told| told.contains("stopped at depth 1")));
    // The roll-ups are whole here too, which leaves the report past its limit.
    let refusal = fixture
        .refusal("devmap_blast", json!({"since": "HEAD^1", "budget": 1000}))
        .await;
    assert!(refusal.contains("devmap_blast"), "{refusal}");
    let evidence = fixture
        .answer(
            "devmap_ask_evidence",
            json!({"query": "which caller uses the hub"}),
        )
        .await;
    assert!(len(&evidence["ranked_files"]) > 10);
}

#[test]
fn every_core_tool_opens_with_the_question_it_answers() {
    let specs = tool_specs_in(ToolSet::Core);
    let mut against_grep = 0;
    for spec in &specs {
        let (name, description) = (&spec["name"], spec["description"].as_str().unwrap());
        assert_eq!(description.matches("`repo_path`").count(), 1, "{name}");
        assert!(
            !description.contains("Always pass"),
            "{name}: {description}"
        );
        if name == "devmap_status" {
            continue;
        }
        let question = description.split_once("? ");
        let (question, _) = question.unwrap_or_else(|| panic!("{name}: {description}"));
        assert!(!question.contains(". "), "{name}: {description}");
        against_grep += usize::from(description.contains("grep"));
    }
    assert!(
        against_grep >= 6,
        "only {against_grep} say when to use grep"
    );
}
