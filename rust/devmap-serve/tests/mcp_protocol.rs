//! Protocol-level tests for the native MCP server.
//!
//! These drive `handle_line` and `serve_streams` rather than a spawned process:
//! a test that has to launch a binary to check a parse error is a test that
//! nobody runs and that reports failures as exit codes.
//!
//! Two properties are asserted throughout, because they are what an agent host
//! depends on and what silently breaks:
//!
//! 1. **A request gets exactly one response frame; a notification gets none.**
//!    Answering a notification desynchronizes a client that is matching frames
//!    to ids, and failing to answer a request hangs it forever.
//! 2. **A call that could not run says so.** `isError: true` with a reason, never
//!    an empty success. An agent that reads `{"items": []}` concludes nothing
//!    calls the function and deletes it.

use std::sync::Arc;

use devmap_serve::mcp::{
    handle_line, serve_streams, to_ipc_command, tool_specs, StoreSlot, ToolSet,
};
mod common;

use devmap_store::Store;
use serde_json::{json, Value};

/// A store with a real call graph, so an empty answer means something.
fn corpus() -> Arc<StoreSlot> {
    let files = [
        ("core.py", "def helper(rows):\n    return sum(rows)\n"),
        (
            "caller.py",
            "from core import helper\n\n\ndef run(rows):\n    return helper(rows)\n",
        ),
    ];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| devmap_extract::extract_file(path, source))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("generation");
    Arc::new(StoreSlot::ready("in-memory", Arc::new(store)))
}

/// A slot pointing at a path where no index exists and none will appear.
fn absent_index() -> Arc<StoreSlot> {
    Arc::new(StoreSlot::new(
        std::env::temp_dir().join("devmap-mcp-no-such-index/devmap.sqlite"),
    ))
}

async fn call(store: &Arc<StoreSlot>, tool: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}
    });
    handle_line(store, &frame.to_string())
        .await
        .expect("a request must produce a response frame")
}

/// The drift guard.
///
/// Every declared tool must translate into a command the socket protocol
/// actually has. The two lists live in one array precisely so this cannot break,
/// and this test is what proves the array is doing that job — a tool that
/// appears in `tools/list` and cannot be called is worse than one that is
/// absent, because the agent plans around it and fails at the last step.
#[test]
fn every_declared_tool_maps_to_a_command() {
    let specs = tool_specs();
    assert_eq!(
        specs.len(),
        34,
        "the tool surface changed; update this count"
    );
    for spec in &specs {
        let name = spec["name"].as_str().expect("tool name");
        // Minimum viable arguments per tool: the required fields only. Anything
        // optional must have a serde default, which is the other half of the
        // claim this test makes.
        let arguments = match name {
            "devmap_status"
            | "devmap_dead_symbols"
            | "devmap_clones"
            | "devmap_bloat"
            | "devmap_intel"
            | "devmap_architecture" => json!({}),
            "devmap_diagnostics" => json!({"check": "dead_symbols"}),
            "devmap_search" => json!({"query": "helper"}),
            "devmap_ask" | "devmap_ask_evidence" => json!({"query": "cache freshness"}),
            "devmap_skeleton" => json!({"file": "core.py"}),
            "devmap_dependencies" | "devmap_impact" => json!({"target": "core.py"}),
            "devmap_trace" => json!({"from": "helper"}),
            "devmap_neighbors" => json!({"targets": ["helper"]}),
            "devmap_preview" => json!({"file": "core.py", "content": "def helper():\n    pass\n"}),
            "devmap_explore" => json!({"query": "helper"}),
            "devmap_literals" => json!({"query": "session."}),
            "devmap_doc_drift" => json!({}),
            "devmap_arch_check" => json!({}),
            "devmap_affected_tests" => json!({"targets": ["helper"]}),
            "devmap_suspects" => json!({"symptom": "helper", "since": "HEAD~1"}),
            // `since` rather than no arguments: this test proves a declared
            // tool *deserializes* into a command, and blast's two selectors
            // are alternatives — one of them has to be present for the
            // argument set to be a valid call at all.
            "devmap_blast" => json!({"since": "HEAD~1"}),
            "devmap_routes" => json!({}),
            "devmap_api_impact" => json!({"route": "/api/users"}),
            "devmap_cypher" => json!({"query": "MATCH (a)-[r:calls]->(b) RETURN a, b"}),
            "devmap_access" | "devmap_writers" => json!({"target": "helper"}),
            "devmap_workspace_search" => json!({"query": "helper"}),
            "devmap_workspace_links" => json!({}),
            "devmap_federate_impact" => json!({"symbol": "helper"}),
            "devmap_semantic_conflicts" => json!({"target_a": "main", "target_b": "HEAD"}),
            "devmap_workspace_clones" => json!({}),
            "devmap_workspace_dead" => json!({}),
            other => panic!("tool {other} has no argument fixture in this test"),
        };
        to_ipc_command(name, Some(&arguments))
            .unwrap_or_else(|err| panic!("tool {name} does not deserialize: {}", err_text(&err)));
    }
}

fn err_text(err: &devmap_serve::mcp::RpcError) -> String {
    format!("{err:?}")
}

/// Every tool's declared schema must reject unknown fields.
///
/// Without `additionalProperties: false` a client can send a misspelled
/// argument, have the schema accept it, and get the default — which is a wrong
/// answer produced by a call that looked correct at every layer.
#[test]
fn every_tool_schema_refuses_unknown_arguments() {
    for spec in tool_specs() {
        let name = spec["name"].as_str().unwrap().to_string();
        assert_eq!(
            spec["inputSchema"]["additionalProperties"],
            json!(false),
            "{name} accepts unknown arguments"
        );
    }
}

/// The annotations must describe what the tools do.
///
/// A tool annotated `readOnlyHint: true` that writes is worse than an
/// unannotated one: a host may run it without asking. Every tool here routes to
/// a query, so every one is read-only — and this test is what makes adding a
/// writing tool break loudly instead of inheriting the wrong annotation.
#[test]
fn every_tool_is_annotated_read_only_and_non_destructive() {
    for spec in tool_specs() {
        let name = spec["name"].as_str().unwrap().to_string();
        let annotations = &spec["annotations"];
        assert_eq!(annotations["readOnlyHint"], json!(true), "{name}");
        assert_eq!(annotations["destructiveHint"], json!(false), "{name}");
        // Deliberately false: the index moves as the repository changes, so the
        // same question can get a different answer. Claiming idempotence invites
        // a client to cache an answer past the commit that invalidated it.
        assert_eq!(annotations["idempotentHint"], json!(false), "{name}");
        assert_eq!(annotations["openWorldHint"], json!(false), "{name}");
    }
}

/// R4 at the protocol edge: `tools/list` is a wire artifact and must not depend
/// on hash iteration order.
#[tokio::test]
async fn tools_list_is_byte_identical_across_calls() {
    let store = corpus();
    let frame = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    let first = handle_line(&store, frame).await.expect("response");
    let second = handle_line(&store, frame).await.expect("response");
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap(),
        "tools/list must be byte-identical between calls"
    );
}

/// A notification carries no id, so it must produce no frame at all.
#[tokio::test]
async fn a_notification_is_never_answered() {
    let store = corpus();
    for frame in [
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        // Even a notification naming a method we do not have stays unanswered:
        // replying would hand the client a frame with a null id it cannot match.
        r#"{"jsonrpc":"2.0","method":"notifications/somethingUnknown"}"#,
    ] {
        assert!(
            handle_line(&store, frame).await.is_none(),
            "notification was answered: {frame}"
        );
    }
}

/// A request always gets a frame, even when the method produces no result.
#[tokio::test]
async fn every_request_gets_exactly_one_frame() {
    let store = corpus();
    let response = handle_line(&store, r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
        .await
        .expect("ping must be answered");
    assert_eq!(response["id"], json!(7));
    assert_eq!(response["jsonrpc"], json!("2.0"));
    assert!(response.get("result").is_some(), "ping must carry a result");
}

#[tokio::test]
async fn an_unparseable_frame_reports_parse_error_against_a_null_id() {
    let store = corpus();
    let response = handle_line(&store, "{not json")
        .await
        .expect("a parse failure must still be reported");
    assert_eq!(response["error"]["code"], json!(-32700));
    assert_eq!(
        response["id"],
        Value::Null,
        "an unparsed frame has no id we can trust, so it must be reported against null"
    );
}

#[tokio::test]
async fn a_wrong_jsonrpc_version_is_refused() {
    let store = corpus();
    let response = handle_line(&store, r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#)
        .await
        .expect("response");
    assert_eq!(response["error"]["code"], json!(-32600));
}

#[tokio::test]
async fn an_unknown_method_is_method_not_found() {
    let store = corpus();
    let response = handle_line(
        &store,
        r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#,
    )
    .await
    .expect("response");
    assert_eq!(response["error"]["code"], json!(-32601));
}

/// An unrecognised protocol revision gets a counter-offer, not a refusal, and
/// the counter-offer is one this transport can actually speak.
#[tokio::test]
async fn protocol_negotiation_counter_offers_a_reachable_revision() {
    let store = corpus();
    for (asked, expected) in [
        (Some("2025-06-18"), "2025-06-18"),
        // The modern revision is not reachable over an initialize handshake, so
        // agreeing to it here would be a promise this transport cannot keep.
        (Some("2026-07-28"), "2025-11-25"),
        (Some("not-a-version"), "2025-11-25"),
        (None, "2025-11-25"),
    ] {
        let params = match asked {
            Some(version) => json!({"protocolVersion": version}),
            None => json!({}),
        };
        let frame = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":params});
        let response = handle_line(&store, &frame.to_string())
            .await
            .expect("response");
        assert_eq!(
            response["result"]["protocolVersion"],
            json!(expected),
            "negotiating against {asked:?}"
        );
    }
}

/// The tool name must decide the command.
///
/// A client that could smuggle `cmd` through `arguments` would run one command
/// under another's name — and therefore under another's annotations, which is
/// what a host uses to decide whether to ask permission.
#[tokio::test]
async fn a_client_cannot_steer_a_tool_at_another_command() {
    let store = corpus();
    let response = call(
        &store,
        "devmap_search",
        json!({"query": "x", "cmd": "dead"}),
    )
    .await;
    assert_eq!(
        response["result"]["isError"],
        json!(true),
        "a smuggled cmd must be refused, not silently honoured"
    );
}

/// THE Class A test at the protocol edge.
///
/// With no index, every tool must report that fact. The failure this guards is
/// specific and has happened in this repository before: a query against an
/// absent or empty index returning `{"items": []}` with `isError: false`, which
/// an agent reads as "nothing calls this function" and acts on.
#[tokio::test]
async fn a_missing_index_is_an_error_not_an_empty_success() {
    let store = absent_index();
    for (tool, arguments) in [
        ("devmap_status", json!({})),
        ("devmap_search", json!({"query": "helper"})),
        ("devmap_impact", json!({"target": "core.py"})),
        ("devmap_dead_symbols", json!({})),
        ("devmap_neighbors", json!({"targets": ["app.py::helper"]})),
    ] {
        let response = call(&store, tool, arguments).await;
        let result = &response["result"];
        assert_eq!(
            result["isError"],
            json!(true),
            "{tool} reported success with no index behind it"
        );
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("devmap build") || text.contains("dev map"),
            "{tool}'s error must name the command that fixes it, got: {text}"
        );
        assert!(
            result.get("structuredContent").is_none(),
            "{tool} attached a payload to a failure, which reads as a partial answer"
        );
    }
}

/// The socket path's bounds apply here too, because it is the same validator.
///
/// If MCP had its own validation these would drift, and the drift would show up
/// as one transport accepting work the other refuses.
#[tokio::test]
async fn the_shared_validator_bounds_apply_to_tool_calls() {
    let store = corpus();

    let too_many: Vec<String> = (0..devmap_query::MAX_NEIGHBOR_TARGETS + 1)
        .map(|i| format!("sym{i}"))
        .collect();
    let response = call(&store, "devmap_neighbors", json!({"targets": too_many})).await;
    assert_eq!(
        response["result"]["isError"],
        json!(true),
        "over-many targets must be refused, not trimmed to a short list that reads as complete"
    );

    // NaN reached the store as a filter that could not be evaluated and admitted
    // everything; it is refused at the boundary now, and must stay refused here.
    let response = call(
        &store,
        "devmap_dependencies",
        json!({"target": "core.py", "min_confidence": 2.0}),
    )
    .await;
    assert_eq!(
        response["result"]["isError"],
        json!(true),
        "an out-of-range confidence must be refused rather than clamped"
    );

    let response = call(
        &store,
        "devmap_impact",
        json!({"target": "core.py", "depth": 9_999}),
    )
    .await;
    assert_eq!(
        response["result"]["isError"],
        json!(true),
        "a depth past the traversal cap must be refused"
    );

    // doc_drift refuses over-many prefixes the same way, in either list.
    let too_many: Vec<String> = (0..devmap_serve::protocol::MAX_DOC_DRIFT_PREFIXES + 1)
        .map(|i| format!("docs/{i}"))
        .collect();
    for field in ["paths", "exclude"] {
        let response = call(&store, "devmap_doc_drift", json!({ field: too_many })).await;
        assert_eq!(
            response["result"]["isError"],
            json!(true),
            "{field}: over-many prefixes must be refused, not trimmed"
        );
    }
}

/// A bad argument is the agent's mistake to fix, so it must reach the agent.
///
/// Reported as a JSON-RPC error it reaches only the client runtime; the model
/// sees a tool that failed for no stated reason and retries the same call.
#[tokio::test]
async fn argument_faults_are_tool_errors_not_protocol_errors() {
    let store = corpus();
    for arguments in [
        json!({}),                              // missing required field
        json!({"query": 42}),                   // wrong type
        json!({"query": "x", "nonsuch": true}), // unknown field
    ] {
        let response = call(&store, "devmap_search", arguments.clone()).await;
        assert!(
            response.get("error").is_none(),
            "argument fault surfaced as a protocol error for {arguments}"
        );
        assert_eq!(
            response["result"]["isError"],
            json!(true),
            "argument fault must be a tool error for {arguments}"
        );
    }
}

/// A name that is nearly a real tool is refused, never guessed at.
///
/// This test asserted `isError: true`, which was wrong: the specification puts
/// "any errors in *finding* the tool" on the protocol-error side, and
/// `an_unknown_tool_is_a_protocol_error_not_a_tool_error` below is the case
/// pinned against the spec text. What is left here is the property that case
/// does not cover — that a near-miss is refused rather than resolved to the
/// closest match. `devmap_serch` is one edit from `devmap_search`, and a server
/// that helpfully ran the neighbour would answer a question nobody asked, under
/// a name the caller believes it chose.
#[tokio::test]
async fn an_unknown_tool_name_is_reported_to_the_agent() {
    let store = corpus();
    for name in ["devmap_not_a_tool", "devmap_serch", "devmap_search "] {
        let response = call(&store, name, json!({"query": "helper"})).await;
        assert!(
            response.get("result").is_none(),
            "{name} was answered instead of refused: {response}"
        );
        let text = response["error"]["message"].as_str().unwrap_or_default();
        assert!(
            text.contains(name),
            "the error must name the tool that does not exist, got: {text}"
        );
    }
}

/// A successful answer must carry both encodings.
///
/// `structuredContent` is what a client parses; the text block is what a client
/// that only forwards `content` shows the model. Sending one without the other
/// makes the answer invisible to some clients.
#[tokio::test]
async fn a_successful_call_carries_both_structured_and_text_content() {
    let store = corpus();
    let response = call(&store, "devmap_status", json!({})).await;
    let result = &response["result"];
    assert_eq!(result["isError"], json!(false));
    let structured = &result["structuredContent"];
    assert!(
        structured["node_count"].as_u64().unwrap_or(0) > 0,
        "the fixture store has nodes; status must report them"
    );
    let text = result["content"][0]["text"].as_str().expect("text block");
    let reparsed: Value = serde_json::from_str(text).expect("text block must be the same JSON");
    assert_eq!(
        &reparsed, structured,
        "the two encodings must carry the same answer"
    );
    // Build-time resolution_rate rides on status so agents can read coverage
    // without re-running build. Absence would be null; a corpus with a
    // generation must carry by_language.
    let rate = &structured["resolution_rate"];
    assert!(
        rate.is_object(),
        "MCP status must carry the persisted resolution_rate: {structured}"
    );
    assert!(
        rate["by_language"]["python"].is_object(),
        "by_language must name the fixture language: {structured}"
    );
}

/// End-to-end over the real transport loop.
///
/// This is the test that fails against a `Commands::Mcp` that builds its own
/// tokio runtime inside `#[tokio::main]` — that panics with "Cannot start a
/// runtime from within a runtime" and writes no frames at all.
#[tokio::test]
async fn the_transport_loop_answers_a_whole_session() {
    let store = corpus();
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"devmap_impact","arguments":{"target":"helper"}}}"#,
    ]
    .join("\n");

    let (client, server) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let task = tokio::spawn(serve_streams(
        store,
        tokio::io::BufReader::new(server_read),
        server_write,
    ));

    let (client_read, mut client_write) = tokio::io::split(client);
    {
        use tokio::io::AsyncWriteExt;
        client_write.write_all(session.as_bytes()).await.unwrap();
        client_write.write_all(b"\n").await.unwrap();
        client_write.shutdown().await.unwrap();
    }

    let mut frames = Vec::new();
    {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(client_read).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            frames.push(serde_json::from_str::<Value>(&line).expect("every frame is JSON"));
        }
    }
    task.await
        .unwrap()
        .expect("transport loop must exit cleanly");

    let responses: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame.get("id").is_some() && !frame["id"].is_null())
        .collect();
    assert_eq!(
        responses.len(),
        3,
        "three requests must produce three response frames (ids 1, 2, 3); extra frames must be server notifications: {frames:?}"
    );
    assert_eq!(responses[0]["id"], json!(1));
    assert_eq!(responses[1]["id"], json!(2));
    assert_eq!(responses[2]["id"], json!(3));
    assert_eq!(
        responses[2]["result"]["isError"],
        json!(false),
        "impact on an indexed symbol must succeed"
    );
    let notifications: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame.get("method").and_then(Value::as_str).is_some())
        .collect();
    assert_eq!(
        notifications.len(),
        1,
        "initialized must emit exactly one tools/list_changed notification: {frames:?}"
    );
    assert_eq!(
        notifications[0]["method"],
        json!("notifications/tools/list_changed")
    );
    assert!(
        notifications[0].get("id").is_none() || notifications[0]["id"].is_null(),
        "list_changed is a notification: {}",
        notifications[0]
    );
}

// ---------------------------------------------------------------------------
// MCP 2026-07-28 conformance.
//
// This server answers `server/discover` with `supportedVersions:
// ["2026-07-28"]` on BOTH transports — the stdio binding's own backward
// compatibility section tells a modern client to probe with `server/discover`
// before anything else and to continue on the version it advertises. So the
// revision's result requirements are this dispatcher's requirements, not just
// the HTTP module's.
// ---------------------------------------------------------------------------

/// Every result must carry `resultType`.
///
/// Schema `Result.resultType`: "Servers implementing this protocol version MUST
/// include this field." It is what tells a client whether the result is the
/// final answer (`complete`) or a request for more input (`input_required`);
/// absent, a client that supports MRTR has to guess, and the guess it is told to
/// make is the one that ends the exchange.
///
/// Stamped on the handshake-era results too. `Result` has always been
/// `{[key: string]: unknown}`, so an older client ignores it, and the spec tells
/// clients to read an absent field as `"complete"` — so the field can never mean
/// less than its absence. One stamping point, no per-method exceptions to get
/// wrong.
#[tokio::test]
async fn every_result_carries_the_required_result_type() {
    let store = corpus();
    let frames = [
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"devmap_status","arguments":{}}}"#,
        // The failure path is a result too, and the one a client is most likely
        // to mis-parse: `isError: true` is still `resultType: "complete"`.
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"devmap_search","arguments":{"query":"x","nonsuch":1}}}"#,
        // A notification method reaching this dispatcher with an id still owes
        // the client a result frame, and that frame is a result like any other.
        r#"{"jsonrpc":"2.0","id":1,"method":"notifications/initialized"}"#,
    ];
    for frame in frames {
        let response = handle_line(&store, frame)
            .await
            .unwrap_or_else(|| panic!("a request must be answered: {frame}"));
        assert_eq!(
            response["result"]["resultType"],
            json!("complete"),
            "result carries no resultType for: {frame}\n{response}"
        );
    }
}

/// An unknown tool is a protocol error, not a tool error.
///
/// The two mechanisms are not interchangeable and the spec draws the line at
/// exactly this case: "any errors in _finding_ the tool ... should be reported
/// as an MCP error response", and the tools page lists "Unknown tool" as its
/// first example of a protocol error, with `-32602`.
///
/// The distinction has teeth. A tool error is fed back to the model to
/// self-correct; a model told "unknown tool 'devmap_serch'" *inside a tool
/// result* will retry the same non-existent tool, because from its side a tool
/// result means the tool ran. A protocol error reaches the client runtime, which
/// is the layer that owns the tool list and can re-read it.
#[tokio::test]
async fn an_unknown_tool_is_a_protocol_error_not_a_tool_error() {
    let store = corpus();
    let response = call(&store, "devmap_not_a_tool", json!({})).await;
    assert!(
        response.get("result").is_none(),
        "an unknown tool must not be answered with a tool result: {response}"
    );
    assert_eq!(
        response["error"]["code"],
        json!(-32602),
        "unknown tool is INVALID_PARAMS per the tools spec: {response}"
    );
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("devmap_not_a_tool"),
        "the error must name the tool that does not exist, got: {message}"
    );
    assert_eq!(response["id"], json!(1), "the id must survive: {response}");
}

/// `arguments` that is not an object fails the CallToolRequest schema.
///
/// `CallToolRequestParams.arguments` is typed `{ [key: string]: unknown }`, so a
/// string or an array there is a malformed request — the spec's second listed
/// protocol-error case — not a value the model chose badly. Reporting it as a
/// tool error tells the model its *arguments* were rejected when what was
/// rejected was the shape of the call its runtime built.
#[tokio::test]
async fn tool_arguments_that_are_not_an_object_are_a_protocol_error() {
    let store = corpus();
    for arguments in [json!("query=helper"), json!(["helper"]), json!(7)] {
        let response = call(&store, "devmap_search", arguments.clone()).await;
        assert!(
            response.get("result").is_none(),
            "arguments {arguments} is a malformed CallToolRequest, not a bad value: {response}"
        );
        assert_eq!(response["error"]["code"], json!(-32602), "{response}");
    }
}

/// A cursor this server never issued must be refused, not ignored.
///
/// `tools/list` is a paginated operation. This server returns its whole list in
/// one page and never sets `nextCursor`, so *every* cursor is one it did not
/// issue. Ignoring it re-serves page one: a client paging through would receive
/// the same nine tools again under the belief they were the next nine, and
/// stop only because `nextCursor` was absent — having double-counted the list
/// and never been told. "Invalid cursors SHOULD result in an error with code
/// -32602 (Invalid params)."
#[tokio::test]
async fn a_tools_list_cursor_this_server_never_issued_is_refused() {
    let store = corpus();
    for cursor in [json!("eyJwYWdlIjogMn0="), json!(""), json!(3), json!(null)] {
        let frame = json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/list",
            "params": {"cursor": cursor}
        });
        let response = handle_line(&store, &frame.to_string())
            .await
            .expect("a request must be answered");
        assert!(
            response.get("result").is_none(),
            "cursor {cursor} was silently ignored and page one was re-served: {response}"
        );
        assert_eq!(
            response["error"]["code"],
            json!(-32602),
            "an invalid cursor is INVALID_PARAMS: {response}"
        );
    }
}

/// The complete list says it is complete.
///
/// Counts never lie: `tools/list` returns every tool this server has, so it must
/// carry no `nextCursor` — a cursor here would promise a page that does not
/// exist, and its absence is the only signal a client has that it has seen
/// everything.
#[tokio::test]
async fn an_uncursored_tools_list_is_the_whole_list_and_says_so() {
    let store = corpus();
    let response = handle_line(&store, r#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#)
        .await
        .expect("answered");
    let result = &response["result"];
    assert!(
        result.get("nextCursor").is_none(),
        "this server pages nothing; a nextCursor would name a page that does not exist: {result}"
    );
    assert_eq!(
        result["tools"].as_array().map(Vec::len),
        Some(tool_specs().len()),
        "the listed tools must be all of them, not a capped sample: {result}"
    );
}

/// Every result identifies the server that produced it.
///
/// "Servers SHOULD include the following `io.modelcontextprotocol/*` field in
/// every result's `_meta` ... to identify themselves without relying on any
/// prior connection state." On the modern transport that is not a nicety: there
/// is no `initialize`, and `DiscoverResult` has no `serverInfo` field of its
/// own, so `_meta` is the *only* place a client can learn what it is talking to.
/// Without it, "which devmap version answered this?" is unanswerable for every
/// caller that did not go through the handshake.
#[tokio::test]
async fn every_result_identifies_the_server_that_produced_it() {
    let store = corpus();
    for frame in [
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"devmap_status","arguments":{}}}"#,
    ] {
        let response = handle_line(&store, frame).await.expect("answered");
        let info = &response["result"]["_meta"]["io.modelcontextprotocol/serverInfo"];
        assert_eq!(info["name"], json!("devmap"), "for {frame}: {response}");
        assert!(
            info["version"].as_str().is_some_and(|v| !v.is_empty()),
            "Implementation requires a version for {frame}: {response}"
        );
    }
}

/// `tools/list` carries its cache hint on every transport that serves it.
///
/// `ListToolsResult` extends `CacheableResult`, so `ttlMs` and `cacheScope` are
/// required fields of it — and this server advertises `2026-07-28` through
/// `server/discover` on stdio as well as over HTTP, which is the probe the stdio
/// binding tells a modern client to send first. `server/discover` already
/// carried them here; `tools/list` did not, so the same connection answered one
/// cacheable method with a hint and the other without.
#[tokio::test]
async fn tools_list_carries_its_cache_hint_on_the_shared_dispatcher() {
    let store = corpus();
    let response = handle_line(&store, r#"{"jsonrpc":"2.0","id":6,"method":"tools/list"}"#)
        .await
        .expect("answered");
    assert_eq!(response["result"]["ttlMs"], json!(300_000), "{response}");
    assert_eq!(
        response["result"]["cacheScope"],
        json!("private"),
        "{response}"
    );

    // And nothing else claims to be cacheable: an un-annotated result is
    // uncacheable, and saying otherwise would let a client serve a stale answer
    // about an index that has since moved.
    let pinged = handle_line(&store, r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
        .await
        .expect("answered");
    assert!(
        pinged["result"].get("ttlMs").is_none(),
        "ping is not cacheable and must not be advertised as such: {pinged}"
    );
}

/// `devmap_ask_evidence` answers the same hits as `devmap_ask`, grouped by
/// file, with the call edge between them joined in.
#[tokio::test]
async fn ask_evidence_groups_the_ask_hits_by_file_with_their_call_edges() {
    let store = corpus();
    // The pack holds a quarter of its budget for related tests.
    let ask = call(
        &store,
        "devmap_ask",
        json!({"query": "helper run rows", "budget": 1500}),
    )
    .await;
    let pack = call(
        &store,
        "devmap_ask_evidence",
        json!({"query": "helper run rows", "budget": 2000}),
    )
    .await;
    assert_eq!(pack["result"]["isError"], json!(false), "{pack}");
    let ask = &ask["result"]["structuredContent"];
    let pack = &pack["result"]["structuredContent"];
    for field in ["shown", "hidden", "total", "truncated"] {
        assert_eq!(pack[field], ask[field], "{field} must be ask's");
    }

    let files = pack["files"].as_array().expect("files");
    let units: Vec<&Value> = files
        .iter()
        .flat_map(|file| file["units"].as_array().expect("units"))
        .collect();
    assert_eq!(units.len(), ask["items"].as_array().expect("items").len());
    assert!(files.iter().all(|file| file["role"] == "implementation"));

    let run = units
        .iter()
        .find(|unit| unit["symbol_name"] == "run")
        .unwrap_or_else(|| panic!("run is a hit: {pack}"));
    let helper = units
        .iter()
        .find(|unit| unit["symbol_name"] == "helper")
        .unwrap_or_else(|| panic!("helper is a hit: {pack}"));
    assert_eq!(run["calls"], json!([helper["qualified_name"]]), "{pack}");
    assert_eq!(
        helper["called_by"],
        json!([run["qualified_name"]]),
        "{pack}"
    );
}

/// `devmap_impact` takes `layers`, so an agent can tell the direct callers
/// (band 1) from the rest of a depth-3 walk — the flat `items` list mixes every
/// hop, and read as one list it made a direct caller look like routing code.
#[test]
fn impact_accepts_layers_and_forwards_it() {
    match to_ipc_command(
        "devmap_impact",
        Some(&json!({"target": "yolo.go::YoloJob.recordReplayEvent", "layers": true})),
    ) {
        Ok(devmap_serve::protocol::IpcCommand::Impact { layers, .. }) => assert!(layers),
        other => panic!("layers must reach the impact command: {other:?}"),
    }
    let refused = to_ipc_command(
        "devmap_impact",
        Some(&json!({"target": "x", "layer": true})),
    );
    assert!(
        refused.is_err(),
        "a misspelling is still refused, not defaulted"
    );
}

/// A corpus whose call graph holds both rungs: `helper` calls `shared`, which
/// two files define and nothing imports, so the resolver records the call on
/// the ledger as ambiguous (no edge, S2) and a language server's dispatch set
/// puts the speculative fan-out to both in the graph; `main` calls `helper` in
/// its own file, which is deterministic.
fn mixed_rung_corpus() -> Arc<StoreSlot> {
    let extractions = vec![
        devmap_extract::extract_file("lib_a.py", "def shared():\n    return 1\n"),
        devmap_extract::extract_file("lib_b.py", "def shared():\n    return 2\n"),
        devmap_extract::extract_file(
            "app.py",
            "def helper():\n    return shared()\n\n\ndef main():\n    return helper()\n",
        ),
    ];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).unwrap();
    common::dispatch_ambiguous_sites(&mut resolution);
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("generation");
    Arc::new(StoreSlot::ready("in-memory", Arc::new(store)))
}

/// How many speculative (`LanguageServerDispatch`) edges an answer carries, wherever they sit in it.
fn ambiguous_edges(answer: &Value) -> usize {
    answer
        .to_string()
        .matches(r#""kind":"LanguageServerDispatch""#)
        .count()
}

/// docs/archive/DEVMAP_REVIEW.md R9 / W2.3: `min_rung` reaches the four graph walks over MCP.
///
/// The socket protocol and the CLI took a rung floor; the MCP port carried none
/// of it over, so an agent could not keep `AmbiguousGlobal` guesses out of a
/// refactor's dependency or blast-radius answer. Each tool is asked twice over
/// the same corpus: without a floor the ambiguous fan-out must be present —
/// otherwise the filtered half proves nothing — and with `deterministic` it
/// must be gone, with the cut counted in `rungs.filtered_out`.
#[tokio::test]
async fn min_rung_keeps_ambiguous_edges_out_of_every_graph_walk() {
    let store = mixed_rung_corpus();
    for (tool, arguments) in [
        ("devmap_dependencies", json!({"target": "app.py"})),
        ("devmap_impact", json!({"target": "lib_a.py::shared"})),
        ("devmap_trace", json!({"from": "app.py::helper"})),
        ("devmap_neighbors", json!({"targets": ["app.py::helper"]})),
    ] {
        let unfloored = call(&store, tool, arguments.clone()).await;
        assert_eq!(
            unfloored["result"]["isError"],
            json!(false),
            "{tool}: {unfloored}"
        );
        let unfloored = &unfloored["result"]["structuredContent"];
        assert!(
            ambiguous_edges(unfloored) > 0,
            "{tool}: the fixture must put an AmbiguousGlobal edge in the unfloored answer, or \
             the floored half of this test passes vacuously: {unfloored}"
        );

        let mut floored_args = arguments.clone();
        floored_args["min_rung"] = json!("deterministic");
        let floored = call(&store, tool, floored_args).await;
        assert_eq!(
            floored["result"]["isError"],
            json!(false),
            "{tool}: {floored}"
        );
        let floored = &floored["result"]["structuredContent"];
        assert_eq!(
            ambiguous_edges(floored),
            0,
            "{tool}: min_rung=deterministic must drop every AmbiguousGlobal edge: {floored}"
        );
        let filtered_out: u64 = floored
            .to_string()
            .match_indices(r#""filtered_out":"#)
            .map(|(at, matched)| {
                floored.to_string()[at + matched.len()..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .sum();
        assert!(
            filtered_out > 0,
            "{tool}: the cut must be counted, or a narrowed answer reads as a sparse graph: \
             {floored}"
        );
    }
}

/// A rung that is not one is refused as a tool error, never answered unfloored.
///
/// A typo answered at full breadth is a filtered answer the agent believes is
/// narrow — the AmbiguousGlobal guesses it asked to exclude are in it.
#[tokio::test]
async fn an_unknown_min_rung_is_refused_not_ignored() {
    let store = mixed_rung_corpus();
    for (tool, arguments) in [
        (
            "devmap_dependencies",
            json!({"target": "helper", "min_rung": "determinstic"}),
        ),
        (
            "devmap_impact",
            json!({"target": "shared", "min_rung": "HIGH"}),
        ),
        ("devmap_trace", json!({"from": "helper", "min_rung": ""})),
        (
            "devmap_neighbors",
            json!({"targets": ["helper"], "min_rung": 1}),
        ),
    ] {
        let response = call(&store, tool, arguments.clone()).await;
        assert_eq!(
            response["result"]["isError"],
            json!(true),
            "{tool} {arguments}: an invalid rung must be refused: {response}"
        );
        assert!(
            response.to_string().contains("min_rung"),
            "{tool}: the refusal names the argument the agent must correct: {response}"
        );
    }

    // And the impact exclusion holds at this layer too: a rung floor beside the
    // distance bands would describe two different graphs in one answer.
    let response = call(
        &store,
        "devmap_impact",
        json!({"target": "shared", "layers": true, "min_rung": "high"}),
    )
    .await;
    assert_eq!(response["result"]["isError"], json!(true), "{response}");
}

/// A scoped ranking over the whole `tools/call` path: arguments accepted by
/// the schema, applied by the engine, and the answer — `scope` included —
/// passing the output check the server runs against its own `outputSchema`.
#[tokio::test]
async fn a_scoped_ranking_call_answers_from_the_scope_and_reports_it() {
    let store = corpus();
    for (tool, arguments) in [
        (
            "devmap_ask",
            json!({"query": "helper rows", "paths": ["core.py"]}),
        ),
        (
            "devmap_ask_evidence",
            json!({"query": "helper rows", "paths": ["core.py"]}),
        ),
        (
            "devmap_search",
            json!({"query": "helper", "semantic": true, "languages": ["python"]}),
        ),
    ] {
        let response = call(&store, tool, arguments.clone()).await;
        let result = &response["result"];
        assert_eq!(
            result["isError"],
            json!(false),
            "{tool} {arguments}: {response}"
        );
        let structured = &result["structuredContent"];
        assert!(
            structured["scope"]["files"].as_u64().unwrap_or(0) >= 1,
            "{tool}: {structured}"
        );
        assert!(
            structured["scope"]["corpus_files"].as_u64().unwrap_or(0) >= 2,
            "{tool}: the whole corpus size rides beside the scoped one: {structured}"
        );
    }
}

/// Refused, never answered empty: a prefix naming no indexed file, and a
/// scope on keyword search, which cannot honour one.
#[tokio::test]
async fn a_scope_that_cannot_be_honoured_is_a_tool_error() {
    let store = corpus();
    for (tool, arguments, names) in [
        (
            "devmap_ask",
            json!({"query": "helper", "paths": ["frontend/"]}),
            "matches no indexed file",
        ),
        (
            "devmap_ask_evidence",
            json!({"query": "helper", "languages": ["tsx"]}),
            "labels no indexed file",
        ),
        (
            "devmap_search",
            json!({"query": "helper", "paths": ["frontend/"]}),
            "matches no indexed file",
        ),
        (
            "devmap_search",
            json!({"query": "helper", "semantic": true, "paths": []}),
            "paths",
        ),
    ] {
        let response = call(&store, tool, arguments.clone()).await;
        assert_eq!(
            response["result"]["isError"],
            json!(true),
            "{tool} {arguments}: {response}"
        );
        assert!(response.to_string().contains(names), "{tool}: {response}");
    }
}

#[tokio::test]
async fn initialize_and_discover_return_grouped_routing_guide_without_gap_directive() {
    let all_slot = Arc::new(StoreSlot::new(std::path::PathBuf::from(
        "/tmp/nonexistent-all.sqlite",
    )));
    let core_slot = Arc::new(
        StoreSlot::new(std::path::PathBuf::from("/tmp/nonexistent-core.sqlite"))
            .with_tool_set(ToolSet::Core),
    );

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}
        }
    })
    .to_string();
    let discover_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "server/discover",
        "params": {}
    })
    .to_string();

    for (label, slot, is_core) in [("all", &all_slot, false), ("core", &core_slot, true)] {
        let init = handle_line(slot, &init_req).await.expect("init reply");
        let discover = handle_line(slot, &discover_req)
            .await
            .expect("discover reply");
        let init_instr = init["result"]["instructions"]
            .as_str()
            .expect("initialize instructions");
        let discover_instr = discover["result"]["instructions"]
            .as_str()
            .expect("discover instructions");
        assert_eq!(
            init_instr, discover_instr,
            "{label}: initialize and server/discover must emit the same instructions"
        );
        assert!(
            !init_instr.contains("record a gap rather than switching tools"),
            "{label}: evaluation-only gap directive must be removed: {init_instr}"
        );
        assert!(
            init_instr.contains("devmap_status") && init_instr.contains("source files"),
            "{label}: instructions must include production fallback guidance: {init_instr}"
        );
        assert!(
            init_instr.contains("repo_path") && init_instr.contains("repository.root"),
            "{label}: instructions must include repo_path and repository.root: {init_instr}"
        );
        if is_core {
            assert!(
                !init_instr.contains("devmap_workspace_search")
                    && !init_instr.contains("devmap_routes"),
                "core instructions must not advertise non-core tools: {init_instr}"
            );
        } else {
            for group in [
                "Navigation:",
                "Impact:",
                "Diff/audit:",
                "Routes:",
                "Workspace:",
            ] {
                assert!(
                    init_instr.contains(group),
                    "full instructions must include grouped routing section {group}: {init_instr}"
                );
            }
        }
    }

    let all_init = handle_line(&all_slot, &init_req).await.unwrap();
    let core_init = handle_line(&core_slot, &init_req).await.unwrap();
    let all_len = all_init["result"]["instructions"].as_str().unwrap().len();
    let core_len = core_init["result"]["instructions"].as_str().unwrap().len();
    assert!(
        core_len < all_len,
        "core instructions ({core_len} bytes) must be shorter than full instructions ({all_len} bytes)"
    );
}

#[test]
fn overlapping_tool_descriptions_explicitly_cross_route() {
    let specs = tool_specs();
    let desc = |name: &str| -> String {
        specs
            .iter()
            .find(|spec| spec["name"] == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))["description"]
            .as_str()
            .expect("description string")
            .to_string()
    };

    assert!(desc("devmap_ask").contains("devmap_ask_evidence"));
    assert!(desc("devmap_ask_evidence").contains("devmap_ask"));

    let impact = desc("devmap_impact");
    assert!(impact.contains("devmap_blast"));
    assert!(impact.contains("devmap_neighbors"));
    assert!(impact.contains("devmap_explore"));

    let blast = desc("devmap_blast");
    assert!(blast.contains("devmap_impact"));
    assert!(blast.contains("devmap_neighbors"));
    assert!(blast.contains("devmap_explore"));

    let neighbors = desc("devmap_neighbors");
    assert!(neighbors.contains("devmap_impact"));
    assert!(neighbors.contains("devmap_blast"));
    assert!(neighbors.contains("devmap_explore"));

    let explore = desc("devmap_explore");
    assert!(explore.contains("devmap_impact"));
    assert!(explore.contains("devmap_neighbors"));
    assert!(explore.contains("devmap_blast"));

    assert!(desc("devmap_trace").contains("devmap_dependencies"));
    assert!(desc("devmap_dependencies").contains("devmap_trace"));
}

#[tokio::test]
async fn blank_search_explore_and_trace_return_tool_error_with_recovery_hint() {
    let store = corpus();
    let cases = [
        ("devmap_search", json!({"query": ""})),
        ("devmap_search", json!({"query": "   \t "})),
        ("devmap_search", json!({"query": "   ", "semantic": true})),
        ("devmap_explore", json!({"query": ""})),
        ("devmap_explore", json!({"query": "  \n "})),
        ("devmap_trace", json!({"from": ""})),
        ("devmap_trace", json!({"from": "   "})),
        ("devmap_trace", json!({"from": "alpha", "to": ""})),
        ("devmap_trace", json!({"from": "alpha", "to": "   "})),
    ];

    for (tool, args) in cases {
        let reply = call(&store, tool, args.clone()).await;
        assert!(
            reply.get("error").is_none(),
            "{tool}({args}) should return in-band tool error, not protocol error: {reply}"
        );
        assert_eq!(
            reply["result"]["isError"],
            json!(true),
            "{tool}({args}) must return isError: true: {reply}"
        );
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("error text");
        assert!(
            !text.trim().is_empty(),
            "{tool}({args}) error text must not be empty"
        );
    }
}

#[test]
fn every_optional_property_is_nullable_in_schema_constraints_and_serde_and_required_rejects_null() {
    let specs = tool_specs();
    let required_sample = |tool: &str, key: &str, rules: &Value| -> Value {
        if key == "repo_path" {
            return json!("/tmp/sample-repo");
        }
        if key == "check" && tool == "devmap_diagnostics" {
            return json!("dead_symbols");
        }
        if let Some(allowed) = rules.get("enum").and_then(Value::as_array) {
            if let Some(first) = allowed.iter().find(|v| !v.is_null()) {
                return first.clone();
            }
        }
        match rules.get("type").and_then(Value::as_str) {
            Some("array") => json!(["helper"]),
            Some("integer") => json!(1),
            Some("number") => json!(0.5),
            Some("boolean") => json!(false),
            _ => json!("helper"),
        }
    };

    for spec in &specs {
        let tool = spec["name"].as_str().expect("tool name");
        let schema = &spec["inputSchema"];
        assert_eq!(
            schema["additionalProperties"],
            json!(false),
            "{tool} must preserve additionalProperties: false"
        );
        let required: std::collections::HashSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let properties = schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{tool} missing properties"));

        let mut base = serde_json::Map::new();
        for (key, rules) in properties {
            if required.contains(key.as_str()) {
                base.insert(key.clone(), required_sample(tool, key, rules));
            }
        }

        // Verify every required field is non-nullable in schema and rejects null at runtime.
        for req_key in &required {
            let rules = &properties[*req_key];
            let allows_null = match rules.get("type") {
                Some(Value::String(t)) => t == "null",
                Some(Value::Array(ts)) => ts.iter().any(|t| t.as_str() == Some("null")),
                _ => false,
            };
            assert!(
                !allows_null,
                "{tool}.{req_key} is required and must not declare null in type: {rules}"
            );
            let mut with_null = base.clone();
            with_null.insert((*req_key).to_string(), Value::Null);
            let err = to_ipc_command(tool, Some(&Value::Object(with_null))).expect_err(&format!(
                "{tool}.{req_key}=null must be rejected for required field"
            ));
            assert!(
                err.is_tool_input_fault(),
                "{tool}.{req_key}=null must be a tool input fault: {err:?}"
            );
        }

        // Verify every optional field declares nullable support in schema and is accepted by
        // check_constraints + alias folding + serde deserialization.
        let mut all_optional_null = base.clone();
        for (key, rules) in properties {
            if required.contains(key.as_str()) {
                continue;
            }
            let types = rules
                .get("type")
                .and_then(Value::as_array)
                .unwrap_or_else(|| {
                    panic!("{tool}.{key} is optional and must declare a union type array: {rules}")
                });
            assert!(
                types.iter().any(|t| t.as_str() == Some("null")),
                "{tool}.{key} optional type must include \"null\": {rules}"
            );
            if let Some(allowed) = rules.get("enum").and_then(Value::as_array) {
                assert!(
                    allowed.iter().any(Value::is_null),
                    "{tool}.{key} optional enum must include null for JSON Schema parity: {rules}"
                );
            }

            let mut single_null = base.clone();
            single_null.insert(key.clone(), Value::Null);
            to_ipc_command(tool, Some(&Value::Object(single_null))).unwrap_or_else(|err| {
                panic!("{tool}.{key}=null must pass check_constraints and serde: {err:?}")
            });

            all_optional_null.insert(key.clone(), Value::Null);
        }

        to_ipc_command(tool, Some(&Value::Object(all_optional_null))).unwrap_or_else(|err| {
            panic!("{tool} with all optional fields set to null must deserialize cleanly: {err:?}")
        });
    }
}

#[tokio::test]
async fn check_constraints_enforces_item_length_bounds_and_exclusive_minimum() {
    let store = corpus();

    // 1. items.minLength violations
    for (label, args, needle) in [
        (
            "paths empty item",
            json!({"query": "helper", "paths": [""]}),
            "paths[0]",
        ),
        (
            "languages empty item",
            json!({"query": "helper", "languages": [""]}),
            "languages[0]",
        ),
        (
            "kinds empty item",
            json!({"query": "helper", "kinds": [""]}),
            "kinds[0]",
        ),
    ] {
        let reply = call(&store, "devmap_search", args).await;
        assert_eq!(reply["result"]["isError"], json!(true), "{label}: {reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains(needle) && text.contains("at least 1 characters"),
            "{label}: expected {needle} minLength error, got: {text}"
        );
    }

    // 2. items.maxLength violations
    let over_lang = "a".repeat(65);
    let over_path = "a".repeat(4097);
    for (label, args, needle, limit) in [
        (
            "languages item over maxLength",
            json!({"query": "helper", "languages": [over_lang]}),
            "languages[0]",
            "64-byte",
        ),
        (
            "paths item over maxLength",
            json!({"query": "helper", "paths": [over_path]}),
            "paths[0]",
            "4096-byte",
        ),
    ] {
        let reply = call(&store, "devmap_search", args).await;
        assert_eq!(reply["result"]["isError"], json!(true), "{label}: {reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains(needle) && text.contains(limit),
            "{label}: expected {needle} {limit} error, got: {text}"
        );
    }

    // 3. exclusiveMinimum violations on devmap_clones.min_similarity
    for bad in [0.0, -0.25] {
        let reply = call(&store, "devmap_clones", json!({"min_similarity": bad})).await;
        assert_eq!(
            reply["result"]["isError"],
            json!(true),
            "min_similarity={bad} must fail exclusiveMinimum: {reply}"
        );
        let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains("min_similarity") && text.contains("greater than 0"),
            "min_similarity={bad}: expected exclusiveMinimum error, got: {text}"
        );
    }

    // Positive value and null are both accepted on min_similarity.
    for valid in [json!(0.5), Value::Null] {
        let reply = call(&store, "devmap_clones", json!({"min_similarity": valid})).await;
        assert_eq!(
            reply["result"]["isError"],
            json!(false),
            "min_similarity={valid} must be accepted: {reply}"
        );
    }
}

#[tokio::test]
async fn devmap_diagnostics_supports_full_dead_and_clone_filters_and_rejects_cross_mode_params() {
    let store = corpus();

    // Dead-symbols filters work over devmap_diagnostics.
    let dead_ok = call(
        &store,
        "devmap_diagnostics",
        json!({
            "check": "dead_symbols",
            "paths": ["core.py"],
            "languages": ["python"],
            "kinds": ["function"],
            "min_confidence": 0.5
        }),
    )
    .await;
    assert_ne!(
        dead_ok["result"]["isError"],
        json!(true),
        "dead_symbols diagnostics with full filters must succeed: {dead_ok}"
    );
    assert_eq!(
        dead_ok["result"]["structuredContent"]["check"],
        json!("dead_symbols")
    );

    // Clones filters work over devmap_diagnostics (including near, multi-path, granularity).
    let clones_ok = call(
        &store,
        "devmap_diagnostics",
        json!({
            "check": "clones",
            "kind": "near",
            "paths": ["core.py"],
            "include_tests": true,
            "cross_file_only": false,
            "min_similarity": 0.7,
            "granularity": "all"
        }),
    )
    .await;
    assert_ne!(
        clones_ok["result"]["isError"],
        json!(true),
        "clones diagnostics with full filters must succeed: {clones_ok}"
    );
    assert_eq!(
        clones_ok["result"]["structuredContent"]["check"],
        json!("clones")
    );

    // Cross-mode parameter mismatches are rejected cleanly.
    for bad_args in [
        json!({"check": "dead_symbols", "include_tests": true}),
        json!({"check": "dead_symbols", "granularity": "blocks"}),
        json!({"check": "clones", "languages": ["python"]}),
        json!({"check": "clones", "kinds": ["function"]}),
        json!({"check": "clones", "min_confidence": 0.9}),
        json!({"check": "graph_health", "since": "HEAD"}),
        json!({"check": "dead_symbols", "delta": true}),
        json!({"check": "clones", "delta": true}),
    ] {
        let reply = call(&store, "devmap_diagnostics", bad_args.clone()).await;
        assert_eq!(
            reply["result"]["isError"],
            json!(true),
            "expected cross-mode / invalid diagnostics args to be rejected for {bad_args}: {reply}"
        );
    }
}
