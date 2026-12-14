//! Conformance against the published MCP specification, read rather than recalled.
//!
//! Every assertion here quotes the revision it comes from. The revisions this
//! server declares span two eras and the rules differ between them, so a test
//! that asserts "the spec says X" without naming which spec is a test that will
//! be wrong the next time either era moves.
//!
//! * Handshake era — `2024-11-05` … `2025-11-25`. An `initialize` exchange
//!   negotiates one version for the connection.
//! * Modern era — `2026-07-28`. No handshake: every request carries its own
//!   version, client identity and capabilities in `_meta`, and the server
//!   accepts or rejects each request on its own.
//!
//! What decides which era a request is served under is the presence of
//! `_meta["io.modelcontextprotocol/protocolVersion"]`, and that is the rule the
//! specification gives a dual-era server: "A request carrying modern
//! per-request `_meta` is served statelessly according to this revision. An
//! `initialize` request selects legacy semantics."

use std::sync::Arc;

use devmap_serve::mcp::{
    codes, handle_line, oversized_result_refusal, serve_streams, structured_content_violation,
    tool_specs, StoreSlot, MAX_IN_FLIGHT_REQUESTS, MODERN_PROTOCOL_VERSIONS, TOOL_NAMES,
};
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

/// An Express route with middleware, unchanged across the two revisions, so the
/// route views answer about real content and the change `blast` measures is
/// still only `core.py`'s.
const API_JS: (&str, &str) = (
    "api.js",
    "app.use(requireAuth);\n\
     app.get('/api/items', listItems);\n\
     function requireAuth(req, res, next) { next(); }\n\
     function listItems(req, res) { res.json({ items: [] }); }\n",
);

/// The same corpus, behind a real git checkout.
///
/// `devmap_suspects` and `devmap_blast` join the graph to git, so an in-memory
/// store with no repository cannot exercise them at all. Exempting them from
/// the conformance gate below was the alternative, and it is the worse one:
/// the gate's entire claim is that every *declared* tool's result was checked
/// against its declared schema, and a gate that skips two tools while
/// reporting a pass is the "capped sample presented as complete coverage"
/// this repository refuses everywhere else.
///
/// Returns the store and the base revision, so a caller can ask what the
/// second commit changed. The generation is built from the **post-image**
/// sources and stamped with that commit, which is what makes the spans and the
/// blobs describe the same bytes.
///
/// `None` when git is unavailable or refuses — reported by the caller as a
/// skipped check rather than folded into a pass.
fn git_corpus() -> Option<(Arc<StoreSlot>, String, tempdir::Dir)> {
    let dir = tempdir::Dir::new("mcp-git-corpus")?;
    let root = dir.path().to_path_buf();
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Ada")
            .env("GIT_AUTHOR_EMAIL", "ada@example.com")
            .env("GIT_COMMITTER_NAME", "Ada")
            .env("GIT_COMMITTER_EMAIL", "ada@example.com")
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    git(&["init", "--initial-branch=main"])?;
    git(&["config", "user.name", "Ada"])?;
    git(&["config", "user.email", "ada@example.com"])?;

    // Two revisions of the same two files, so there is a change to ask about.
    let before = [
        ("core.py", "def helper(rows):\n    return sum(rows)\n"),
        (
            "caller.py",
            "from core import helper\n\n\ndef run(rows):\n    return helper(rows)\n",
        ),
        API_JS,
    ];
    let after = [
        ("core.py", "def helper(rows):\n    return sum(rows) + 1\n"),
        (
            "caller.py",
            "from core import helper\n\n\ndef run(rows):\n    return helper(rows)\n",
        ),
        API_JS,
    ];
    for (path, source) in before {
        std::fs::write(root.join(path), source).ok()?;
    }
    git(&["add", "-A"])?;
    git(&["commit", "-m", "base", "--no-gpg-sign"])?;
    let base = git(&["rev-parse", "HEAD"])?;

    for (path, source) in after {
        std::fs::write(root.join(path), source).ok()?;
    }
    git(&["add", "-A"])?;
    git(&["commit", "-m", "change", "--no-gpg-sign"])?;
    let head = git(&["rev-parse", "HEAD"])?;

    let extractions: Vec<_> = after
        .iter()
        .map(|(path, source)| devmap_extract::extract_file(path, source))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).ok()?;
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().ok()?;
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
        .ok()?;
    // The commit the spans describe. Without it every basis is `Unknown` and
    // every file refuses — loudly, but still without answering.
    store.restamp_latest_head(&head).ok()?;
    Some((
        Arc::new(StoreSlot::ready("git-corpus", Arc::new(store))),
        base,
        dir,
    ))
}

/// A temp directory that removes itself.
mod tempdir {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQUENCE: AtomicU32 = AtomicU32::new(0);

    pub struct Dir(PathBuf);

    impl Dir {
        pub fn new(label: &str) -> Option<Self> {
            // Pid *and* a counter: `cargo test` runs these on several threads
            // of one process, and a pid-only name collides between them.
            let seq = SEQUENCE.fetch_add(1, Ordering::SeqCst);
            let path =
                std::env::temp_dir().join(format!("devmap-{label}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).ok()?;
            Some(Self(path))
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// A request body carrying the modern era's required `_meta`.
fn modern(method: &str, params: Value) -> String {
    let mut params = params;
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_PROTOCOL_VERSIONS[0],
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string()
}

// ---------------------------------------------------------------------------
// Request ids
// ---------------------------------------------------------------------------

/// DEFECT: the `id` member is never type-checked.
///
/// Every revision this server declares says the same thing, in the same words:
/// "Requests **MUST** include a string or integer ID. Unlike base JSON-RPC, the
/// ID **MUST NOT** be `null`." (`2025-11-25` and `2026-07-28`, Base Protocol →
/// Requests.)
///
/// WRONG ANSWER A CALLER GETS: a request with `id: null` is answered with a
/// *successful result* carrying `id: null` — a response the client's own
/// conformance check must reject, for a call the server has already run. An
/// `id` that is an object or an array is worse: it is accepted, used as the key
/// of the in-flight cancellation map, and echoed back, so a peer chooses how
/// much of this server's memory one pending request costs.
#[tokio::test]
async fn an_id_that_is_not_a_string_or_integer_is_refused() {
    let store = corpus();
    let illegal = [
        (json!(null), "null"),
        (json!(1.5), "fractional"),
        (json!(true), "boolean"),
        (json!([]), "array"),
        (json!({"a": 1}), "object"),
    ];
    for (id, what) in illegal {
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": "ping"}).to_string();
        let response = handle_line(&store, &frame)
            .await
            .unwrap_or_else(|| panic!("a frame carrying an id member must be answered: {frame}"));
        assert!(
            response.get("result").is_none(),
            "an id of type {what} is not a legal MCP request id and must not be answered with a \
             result the client is then obliged to reject: {response}"
        );
        assert_eq!(
            response["error"]["code"],
            json!(-32600),
            "a malformed id is an Invalid Request, not a parse error or a method fault: \
             {response}"
        );
        assert_eq!(
            response["id"], id,
            "the offending id comes back verbatim so the client can still resolve the call it \
             made: {response}"
        );
    }
}

/// The other half of the bound: what the specification *does* allow still works.
///
/// A bound that refuses more than it was asked to is the same defect wearing the
/// opposite sign. An empty string and a negative integer are both legal ids.
#[tokio::test]
async fn a_legal_id_is_still_served() {
    let store = corpus();
    for id in [
        json!(0),
        json!(-1),
        json!(9_007_199_254_740_993_i64),
        json!(""),
    ] {
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": "ping"}).to_string();
        let response = handle_line(&store, &frame).await.expect("answered");
        assert!(
            response.get("result").is_some(),
            "{id} is a legal MCP request id and must be served: {response}"
        );
        assert_eq!(response["id"], id, "{response}");
    }
}

// ---------------------------------------------------------------------------
// Per-request protocol version — the modern era, on stdio
// ---------------------------------------------------------------------------

/// DEFECT: stdio never reads the protocol version a modern request declares.
///
/// `2026-07-28` → Versioning: "If the server does not implement the requested
/// version (whether the version is unknown to the server, or is a known version
/// the server has chosen not to support), it **MUST** respond with an
/// `UnsupportedProtocolVersionError` listing the versions it does support."
///
/// This server answers `server/discover` on stdio — deliberately, because the
/// stdio binding tells a dual-era client to probe with it before anything else.
/// So a modern client reaches stdio, is told this server is modern, and then
/// every version it declares is ignored: a request stating `1900-01-01` is
/// served exactly like one stating `2026-07-28`.
///
/// WRONG ANSWER A CALLER GETS: an answer computed under a revision the server
/// never agreed to, with no way for the client to discover the disagreement. The
/// HTTP transport gets this right; stdio, which is the transport agent hosts
/// actually launch, does not.
#[tokio::test]
async fn a_modern_request_naming_an_unserved_version_is_refused_with_recovery_data() {
    let store = corpus();
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "1900-01-01",
            "io.modelcontextprotocol/clientCapabilities": {},
        }},
    })
    .to_string();
    let response = handle_line(&store, &frame).await.expect("answered");
    assert_eq!(
        response["error"]["code"],
        json!(-32022),
        "UnsupportedProtocolVersion, not a generic invalid-request and not silence: {response}"
    );
    assert_eq!(
        response["error"]["data"]["supported"],
        json!(MODERN_PROTOCOL_VERSIONS),
        "the refusal must carry the list the client is told to retry from; without it the \
         documented recovery path does not exist: {response}"
    );
    assert_eq!(
        response["error"]["data"]["requested"],
        json!("1900-01-01"),
        "and echo what was asked for: {response}"
    );
}

/// A handshake revision named through the *modern* mechanism is still refused,
/// and the refusal says where that revision does live.
///
/// `supportedVersions` is the set of versions a client may put in
/// `_meta["io.modelcontextprotocol/protocolVersion"]`, not the set of versions
/// this process can speak at all. Listing `2025-11-25` there would tell a client
/// it may state that version per-request, which is a negotiation the handshake
/// era does not have.
#[tokio::test]
async fn a_handshake_revision_named_through_modern_meta_is_refused_and_says_where_it_lives() {
    let store = corpus();
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2025-11-25",
            "io.modelcontextprotocol/clientCapabilities": {},
        }},
    })
    .to_string();
    let response = handle_line(&store, &frame).await.expect("answered");
    assert_eq!(response["error"]["code"], json!(-32022), "{response}");
    let message = response["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        message.contains("initialize"),
        "a client that named a handshake revision has somewhere to go, and the refusal is the \
         only place it will be told: {message}"
    );
}

/// DEFECT: `clientCapabilities` is required by the revision and unread on stdio.
///
/// `2026-07-28` → `_meta`: `io.modelcontextprotocol/clientCapabilities` is
/// marked **Required** on every client request, and "A request missing any
/// required field is malformed; the server **MUST** reject it with JSON-RPC
/// error code `-32602` (Invalid params)."
#[tokio::test]
async fn a_modern_request_must_declare_its_client_capabilities() {
    let store = corpus();
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": MODERN_PROTOCOL_VERSIONS[0],
        }},
    })
    .to_string();
    let response = handle_line(&store, &frame).await.expect("answered");
    assert_eq!(
        response["error"]["code"],
        json!(-32602),
        "a missing required `_meta` field is Invalid params: {response}"
    );
}

/// DEFECT: `initialize` is answered under an envelope that has no `initialize`.
///
/// The handshake was removed in `2026-07-28`; `server/discover` replaces it. A
/// request that declares `2026-07-28` in `_meta` and calls `initialize` is
/// currently answered with `protocolVersion: "2025-11-25"` — this server telling
/// a client that just stated one revision that the connection is now running
/// under a different one, over a mechanism that has no connection state to run
/// under.
#[tokio::test]
async fn initialize_is_not_a_method_of_the_modern_era() {
    let store = corpus();
    let frame = modern("initialize", json!({"protocolVersion": "2025-11-25"}));
    let response = handle_line(&store, &frame).await.expect("answered");
    assert_eq!(
        response["error"]["code"],
        json!(-32601),
        "the modern era has no `initialize`; answering it invents a negotiation: {response}"
    );
}

/// The regression the era rule must not cause: a handshake client is untouched.
///
/// A request with no `io.modelcontextprotocol/protocolVersion` in `_meta` is a
/// handshake-era request and is served as one — including `initialize` itself,
/// and including `server/discover`, which the stdio binding tells a dual-era
/// client to send as its very first frame, before it knows what to declare.
#[tokio::test]
async fn a_request_without_modern_meta_is_served_under_the_handshake_era() {
    let store = corpus();

    let response = handle_line(
        &store,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
    )
    .await
    .expect("answered");
    assert_eq!(
        response["result"]["protocolVersion"],
        json!("2025-06-18"),
        "a handshake request still negotiates a handshake revision: {response}"
    );

    let response = handle_line(
        &store,
        r#"{"jsonrpc":"2.0","id":2,"method":"server/discover"}"#,
    )
    .await
    .expect("answered");
    assert_eq!(
        response["result"]["supportedVersions"],
        json!(MODERN_PROTOCOL_VERSIONS),
        "the probe must answer even when the prober does not yet know what to declare: \
         {response}"
    );

    // An empty `_meta`, and a `_meta` carrying only keys this server does not
    // own, are both handshake-era requests: neither states a version.
    for meta in [
        json!({}),
        json!({"progressToken": 7, "com.example/tag": "x"}),
    ] {
        let frame = json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta": meta}})
            .to_string();
        let response = handle_line(&store, &frame).await.expect("answered");
        assert!(
            response["result"]["tools"].is_array(),
            "a `_meta` that states no version states no era: {response}"
        );
    }
}

/// A modern request that *is* well-formed is served, not refused.
#[tokio::test]
async fn a_well_formed_modern_request_is_served() {
    let store = corpus();
    let response = handle_line(&store, &modern("tools/list", json!({})))
        .await
        .expect("answered");
    assert!(
        response["result"]["tools"].is_array(),
        "a conforming modern request must be answered: {response}"
    );
    assert_eq!(
        response["result"]["resultType"],
        json!("complete"),
        "{response}"
    );
}

/// A version stated as something other than a string is malformed, and saying so
/// is not the same as saying it is unsupported.
///
/// `-32602` (the field is the wrong shape) and `-32022` (the field is a version
/// we do not serve) send a client down different recovery paths: one is "fix the
/// request", the other is "retry with one of these". Collapsing them would tell a
/// client to retry a version it never successfully stated.
#[tokio::test]
async fn a_protocol_version_that_is_not_a_string_is_malformed_not_unsupported() {
    let store = corpus();
    for stated in [json!(20_260_728), json!(null), json!(["2026-07-28"])] {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": stated}},
        })
        .to_string();
        let response = handle_line(&store, &frame).await.expect("answered");
        assert_eq!(
            response["error"]["code"],
            json!(-32602),
            "a version field of the wrong type is Invalid params, not an unsupported version: \
             {stated} -> {response}"
        );
    }
}

// ---------------------------------------------------------------------------
// Output schemas
// ---------------------------------------------------------------------------

/// DEFECT: every tool returns `structuredContent` and none declares what shape it
/// is.
///
/// `2026-07-28` → Tools → Structured Content: structured content is "a JSON
/// value ... that conforms to the tool's `outputSchema` if one is defined", and
/// where one is defined "Clients **SHOULD** validate structured results against
/// this schema".
///
/// Undeclared, the field is unvalidatable: a client cannot check it, and the
/// incompleteness markers this server's whole honesty contract rests on —
/// `truncated`, `walk_incomplete`, `shown`/`hidden`/`total` — are invisible to
/// anything that reads the tool list to decide what a result will contain.
#[test]
fn every_tool_declares_the_output_schema_its_results_are_validated_against() {
    let specs = tool_specs();
    assert_eq!(
        specs.len(),
        TOOL_NAMES.len(),
        "the published list and the declared list must be the same list"
    );
    for spec in &specs {
        let name = spec["name"].as_str().unwrap_or("<unnamed>");
        let schema = &spec["outputSchema"];
        assert!(
            schema.is_object(),
            "{name} returns structuredContent and declares no outputSchema, so nothing can \
             check it: {spec}"
        );
        assert_eq!(
            schema["type"],
            json!("object"),
            "{name}: every tool here answers with a JSON object"
        );
        assert!(
            schema["properties"].is_object(),
            "{name}: a schema with no properties describes nothing"
        );
    }
}

/// The declaration is only worth having if the server is held to it.
///
/// "Servers **MUST** provide structured results that conform to this schema."
/// This runs every declared tool against a real index and checks the answer
/// against the schema that tool published — the same check the server applies
/// before it emits, reached through the same function, so the promise and the
/// enforcement cannot drift apart.
///
/// Both numbers are carried: a run that checked fewer tools than are declared is
/// reported as a gap rather than as a pass.
#[tokio::test]
async fn every_tool_result_conforms_to_the_output_schema_it_declared() {
    let store = corpus();
    // The workspace tools read a registry on disk, selected by `repo_path`.
    let workspace = workspace_fixture::Fixture::new("conformance")
        .expect("git is required for the workspace tools' fixture");
    let app = workspace.app.display().to_string();
    let arguments: &[(&str, Value)] = &[
        ("devmap_status", json!({})),
        ("devmap_search", json!({"query": "helper"})),
        ("devmap_ask", json!({"query": "helper"})),
        ("devmap_ask_evidence", json!({"query": "helper"})),
        ("devmap_dependencies", json!({"target": "run"})),
        ("devmap_impact", json!({"target": "helper"})),
        ("devmap_trace", json!({"from": "run"})),
        ("devmap_neighbors", json!({"targets": ["helper"]})),
        ("devmap_dead_symbols", json!({})),
        ("devmap_skeleton", json!({"file": "core.py"})),
        ("devmap_clones", json!({})),
        ("devmap_bloat", json!({})),
        ("devmap_intel", json!({})),
        ("devmap_diagnostics", json!({"check": "dead_symbols"})),
        ("devmap_architecture", json!({})),
        (
            "devmap_preview",
            json!({"file": "core.py", "content": "def helper(rows):\n    return 0\n"}),
        ),
        ("devmap_explore", json!({"query": "helper"})),
        ("devmap_literals", json!({"query": "session."})),
        ("devmap_doc_drift", json!({})),
        ("devmap_arch_check", json!({})),
        ("devmap_affected_tests", json!({"targets": ["helper"]})),
        (
            "devmap_cypher",
            json!({"query": "MATCH (a)-[r:calls]->(b) RETURN a, b"}),
        ),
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

    // The two git-joined tools need a checkout, and the two route views need
    // the indexed tree on disk to scan for callers, so all four run against
    // the git corpus and are listed separately. Both lists are summed against
    // `TOOL_NAMES` below: splitting the fixture must not become a way to drop
    // a tool from the count.
    let git = git_corpus();
    let git_arguments: Vec<(&str, Value)> = match &git {
        Some((_, base, _)) => vec![
            ("devmap_suspects", json!({"symptom": "run", "since": base})),
            ("devmap_blast", json!({"since": base})),
            ("devmap_routes", json!({})),
            ("devmap_api_impact", json!({"route": "/api/items"})),
            (
                "devmap_semantic_conflicts",
                json!({"target_a": base, "target_b": "HEAD"}),
            ),
        ],
        None => Vec::new(),
    };
    assert!(
        git.is_some(),
        "the git-joined tools cannot be validated without a checkout, and a gate \
         that reports a pass having skipped two of its tools is not a coverage claim"
    );

    assert_eq!(
        arguments.len() + git_arguments.len(),
        TOOL_NAMES.len(),
        "this test must exercise every declared tool; {} declared, {} exercised",
        TOOL_NAMES.len(),
        arguments.len() + git_arguments.len()
    );

    let git_store = git.as_ref().map(|(store, _, _)| store);
    let mut checked = 0usize;
    for (tool, args) in arguments.iter().chain(git_arguments.iter()) {
        let target = match git_store {
            Some(git_store)
                if matches!(
                    *tool,
                    "devmap_suspects"
                        | "devmap_blast"
                        | "devmap_routes"
                        | "devmap_api_impact"
                        | "devmap_semantic_conflicts"
                ) =>
            {
                git_store
            }
            _ => &store,
        };
        let frame = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": args},
        })
        .to_string();
        let response = handle_line(target, &frame).await.expect("answered");
        let result = &response["result"];
        assert_eq!(
            result["isError"],
            json!(false),
            "{tool} could not run against the corpus, so this test proved nothing about its \
             schema: {response}"
        );
        let structured = &result["structuredContent"];
        assert!(
            !structured.is_null(),
            "{tool} answered without structuredContent: {response}"
        );
        if let Some(violation) = structured_content_violation(tool, structured) {
            panic!("{tool} answered outside its declared outputSchema: {violation}\n{response}");
        }
        checked += 1;
    }
    assert_eq!(
        checked,
        TOOL_NAMES.len(),
        "{checked} of {} tools were actually validated",
        TOOL_NAMES.len()
    );
}

async fn tool(store: &Arc<StoreSlot>, name: &str, arguments: Value) -> Value {
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    })
    .to_string();
    handle_line(store, &frame).await.expect("answered")["result"].clone()
}

/// GAP-P7-DEVMAP-MCP-CLI: the route views and cypher answer over MCP from
/// the same graph the CLI reads, with content — not merely a conforming shape.
///
/// And the two ways they cannot answer arrive as errors, never as an empty
/// success: a store that recorded no tree has nothing to scan for callers,
/// and a query outside the cypher subset was not run.
#[tokio::test]
async fn the_route_views_and_cypher_answer_over_mcp() {
    let (store, _, _dir) = git_corpus().expect("a git checkout for the route views");

    let routes = tool(&store, "devmap_routes", json!({})).await;
    assert_eq!(routes["isError"], json!(false), "{routes}");
    let mapped = &routes["structuredContent"];
    let items = &mapped["routes"][0];
    assert_eq!(items["path"], "/api/items", "{mapped}");
    assert_eq!(items["handlers"][0]["name"], "listItems", "{mapped}");
    assert_eq!(items["middleware"][0]["name"], "requireAuth", "{mapped}");
    assert_eq!(
        items["middleware"][0]["symbol"]["resolution"], "id",
        "bound through its registers edge: {mapped}"
    );
    assert_eq!(mapped["capabilities"]["middleware_available"], true);

    let filtered = tool(&store, "devmap_routes", json!({"filter": "/nothing"})).await;
    let filtered = &filtered["structuredContent"];
    assert_eq!(
        filtered["count"], 1,
        "count is the whole surface: {filtered}"
    );
    assert_eq!(
        filtered["total"], 0,
        "total is what the filter kept: {filtered}"
    );

    let starved = tool(&store, "devmap_routes", json!({"budget": 1})).await;
    let starved = &starved["structuredContent"];
    assert_eq!(starved["shown"], 0, "{starved}");
    assert_eq!(
        starved["truncated"], true,
        "a budget cut says so: {starved}"
    );

    let impact = tool(&store, "devmap_api_impact", json!({"route": "/api/items"})).await;
    assert_eq!(impact["isError"], json!(false), "{impact}");
    assert_eq!(impact["structuredContent"]["found"], true, "{impact}");
    assert_eq!(
        impact["structuredContent"]["middleware"], items["middleware"],
        "{impact}"
    );

    let edges = tool(
        &store,
        "devmap_cypher",
        json!({"query": "MATCH (a)-[r:registers]->(b) RETURN a, b"}),
    )
    .await;
    assert_eq!(edges["isError"], json!(false), "{edges}");
    assert_eq!(edges["structuredContent"]["total"], 1, "{edges}");
    assert_eq!(
        edges["structuredContent"]["index_state"], "ready",
        "{edges}"
    );
    assert!(
        edges["structuredContent"]["source_freshness"].is_object(),
        "{edges}"
    );
    let edge_row = &edges["structuredContent"]["rows"][0];
    assert!(
        edge_row["confidence"].is_string(),
        "cypher relationship row must carry confidence: {edge_row}"
    );
    assert!(
        edge_row["resolution_kind"].is_string(),
        "cypher relationship row must carry resolution_kind: {edge_row}"
    );
    assert!(
        edge_row["resolution_source"].is_string(),
        "cypher relationship row must carry resolution_source: {edge_row}"
    );
    assert_eq!(mapped["index_state"], "ready", "{mapped}");
    assert_eq!(
        impact["structuredContent"]["index_state"], "ready",
        "{impact}"
    );

    let refused = tool(
        &store,
        "devmap_cypher",
        json!({"query": "MATCH (a)-[r:no_such_kind]->(b) RETURN a, b"}),
    )
    .await;
    assert_eq!(
        refused["isError"],
        json!(true),
        "a query that was not run must not read as one that matched nothing: {refused}"
    );

    let no_tree = tool(&corpus(), "devmap_routes", json!({})).await;
    assert_eq!(no_tree["isError"], json!(true), "{no_tree}");
    assert!(
        no_tree.to_string().contains("repository root"),
        "the refusal names what is missing: {no_tree}"
    );
}

#[tokio::test]
async fn route_views_and_cypher_disclose_partial_and_stale_health_over_mcp() {
    let dir = std::env::temp_dir().join(format!(
        "devmap-mcp-partial-routes-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let server_src = "import express from 'express';\n\
const app = express();\n\
function helper() { return { ok: true }; }\n\
function listItems(req, res) { return res.json(helper()); }\n\
app.get('/api/items', listItems);\n";
    std::fs::write(dir.join("server.js"), server_src).unwrap();

    let extractions = vec![devmap_extract::extract_file("server.js", server_src)];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let mut partial_analysis = devmap_analyze::analyze(&extractions, &resolution);
    partial_analysis.status = devmap_analyze::model::AnalysisStatus::Partial {
        reason: "1 file failed to parse".to_string(),
    };

    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &partial_analysis,
            devmap_store::GenerationWriteOpts {
                repo_root: Some(dir.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .expect("generation");
    let slot = Arc::new(StoreSlot::ready("in-memory", Arc::new(store)));

    let routes = tool(&slot, "devmap_routes", json!({})).await;
    assert_eq!(routes["isError"], json!(false), "{routes}");
    assert_eq!(routes["structuredContent"]["index_state"], "degraded");
    assert!(routes["structuredContent"]["recovery_action"].is_object());
    assert!(routes["structuredContent"]["walk_incomplete"]
        .as_str()
        .is_some_and(|s| s.contains("1 file failed to parse")));

    let impact = tool(&slot, "devmap_api_impact", json!({"route": "/api/items"})).await;
    assert_eq!(impact["isError"], json!(false), "{impact}");
    assert_eq!(impact["structuredContent"]["index_state"], "degraded");
    assert!(impact["structuredContent"]["recovery_action"].is_object());
    assert!(impact["structuredContent"]["walk_incomplete"].is_string());
    assert_eq!(
        impact["structuredContent"]["risk"], "unknown",
        "zero-consumer api_impact on partial store must report unknown risk: {impact}"
    );

    let cypher = tool(
        &slot,
        "devmap_cypher",
        json!({"query": "MATCH (a)-[r:calls]->(b) RETURN a, b"}),
    )
    .await;
    assert_eq!(cypher["isError"], json!(false), "{cypher}");
    assert_eq!(cypher["structuredContent"]["index_state"], "degraded");
    assert!(cypher["structuredContent"]["recovery_action"].is_object());
    assert!(cypher["structuredContent"]["walk_incomplete"].is_string());
    assert!(cypher["structuredContent"]["rows"][0]["confidence"].is_string());

    let _ = std::fs::remove_dir_all(&dir);
}

/// A store whose analysis is the given one, over a corpus holding a pair that
/// call only each other — a component nothing outside reaches, which a one-hop
/// inbound join cannot see because each member has an inbound edge. The names
/// carry no `_` prefix: since #300 the shared liveness guards skip
/// `_`-prefixed symbols, so a `_ping`/`_pong` pair is never a candidate.
fn dead_cluster_corpus(shape: impl FnOnce(&mut devmap_analyze::AnalysisSummary)) -> Arc<StoreSlot> {
    let files = [
        ("core.py", "def helper(rows):\n    return sum(rows)\n"),
        (
            "orphans.py",
            "def ping(n):\n    return pong(n - 1)\n\n\ndef pong(n):\n    return ping(n - 1)\n",
        ),
    ];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| devmap_extract::extract_file(path, source))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let mut analysis = devmap_analyze::analyze(&extractions, &resolution);
    shape(&mut analysis);
    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("generation");
    Arc::new(StoreSlot::ready("in-memory", Arc::new(store)))
}

async fn dead_answer(store: &Arc<StoreSlot>) -> Value {
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "devmap_dead_symbols", "arguments": {}},
    })
    .to_string();
    let response = handle_line(store, &frame).await.expect("answered");
    assert_eq!(response["result"]["isError"], json!(false), "{response}");
    response["result"]["structuredContent"].clone()
}

/// docs/archive/DEVMAP_REVIEW.md R8: the component pass reaches an agent over MCP, declared.
///
/// `dead_clusters` reached the CLI and the IPC envelope, but the MCP tool never
/// named it: no description told an agent the field existed, and the output
/// schema did not declare it, so a client validating against the schema could
/// not know a dead subsystem was in the answer at all. Both halves are pinned:
/// the payload carries the cluster, and the schema declares the field with the
/// type the payload has — checked by making the validator reject a wrong one.
#[tokio::test]
async fn the_dead_tool_carries_and_declares_dead_clusters() {
    let structured = dead_answer(&dead_cluster_corpus(|_| {})).await;
    let clusters = structured["dead_clusters"].as_array().unwrap_or_else(|| {
        panic!("the component pass ran, so its list must be present: {structured}")
    });
    let members: Vec<&str> = clusters
        .iter()
        .flat_map(|cluster| cluster["members"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    assert!(
        members.iter().any(|m| m.ends_with("::ping"))
            && members.iter().any(|m| m.ends_with("::pong")),
        "the mutually-recursive pair is one dead cluster: {structured}"
    );
    assert!(
        structured.get("dead_clusters_incomplete").is_none(),
        "a pass that ran carries no refusal: {structured}"
    );
    assert_eq!(
        structured_content_violation("devmap_dead_symbols", &structured),
        None
    );

    let spec = tool_specs()
        .into_iter()
        .find(|spec| spec["name"] == "devmap_dead_symbols")
        .expect("dead tool declared");
    let declared = &spec["outputSchema"]["properties"];
    assert_eq!(declared["dead_clusters"]["type"], json!("array"), "{spec}");
    assert_eq!(
        declared["dead_clusters_incomplete"]["type"],
        json!("string"),
        "{spec}"
    );
    assert_eq!(
        declared["dead_clusters_truncated"]["type"],
        json!("integer"),
        "{spec}"
    );
    assert!(
        spec["description"]
            .as_str()
            .unwrap_or("")
            .contains("dead_clusters"),
        "an agent reads the description, not the schema: {spec}"
    );

    // The declaration is enforced, not decorative: a payload whose field has
    // the wrong type is refused by the same check `tool_success` runs.
    let mut wrong = structured.clone();
    wrong["dead_clusters"] = json!("none");
    assert!(structured_content_violation("devmap_dead_symbols", &wrong).is_some());
    let mut wrong = structured;
    wrong["dead_clusters_incomplete"] = json!(true);
    assert!(structured_content_violation("devmap_dead_symbols", &wrong).is_some());
}

/// A pass that refused is said to have refused, over MCP, rather than arriving
/// as an empty list — the strongest reading of the weakest evidence.
#[tokio::test]
async fn a_refused_component_pass_arrives_as_dead_clusters_incomplete() {
    let structured = dead_answer(&dead_cluster_corpus(|analysis| {
        analysis.dead_clusters.clusters.clear();
        analysis.dead_clusters.refused_oversized_graph = true;
    }))
    .await;
    assert!(
        structured.get("dead_clusters").is_none(),
        "a refused pass must not be reported as one that found nothing: {structured}"
    );
    assert!(
        structured["dead_clusters_incomplete"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "the refusal names its reason: {structured}"
    );
    assert_eq!(
        structured_content_violation("devmap_dead_symbols", &structured),
        None
    );
}

#[tokio::test]
async fn the_dead_tool_supports_filters_and_declares_unreachable_and_unwired_fields() {
    let extractions = vec![
        devmap_extract::extract_file(
            "src/billing/unused.py",
            "def _ping():\n    return _pong()\n\ndef _pong():\n    return _ping()\n\ndef _lonely_fn():\n    return 1\n\nclass Box:\n    def _lonely_method(self):\n        return 2\n",
        ),
        devmap_extract::extract_file(
            "pkg/legacy/old.go",
            "package legacy\n\nfunc oldHelper() int { return 1 }\n",
        ),
    ];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolution");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("store");
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("generation");
    let slot = Arc::new(StoreSlot::ready("in-memory", Arc::new(store)));

    // Unfiltered call returns unreachable_files, unwired_candidates, unwired_excluded
    let unfiltered = dead_answer(&slot).await;
    assert_eq!(
        structured_content_violation("devmap_dead_symbols", &unfiltered),
        None
    );
    assert!(
        unfiltered["unreachable_files"].is_array(),
        "unreachable_files must be present: {unfiltered}"
    );
    assert!(
        unfiltered["unwired_candidates"].is_array(),
        "unwired_candidates must be present: {unfiltered}"
    );
    assert!(
        unfiltered["unwired_excluded"].is_object(),
        "unwired_excluded must be present: {unfiltered}"
    );
    assert!(
        unfiltered.get("unwired_incomplete").is_none(),
        "clean scan must not set unwired_incomplete: {unfiltered}"
    );

    // Filtered call using path, language, kind, min_confidence
    let frame = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {
            "name": "devmap_dead_symbols",
            "arguments": {
                "path": "src/billing/",
                "language": "python",
                "kind": "class",
                "min_confidence": 0.3
            }
        }
    })
    .to_string();
    let response = handle_line(&slot, &frame).await.expect("answered");
    assert_eq!(response["result"]["isError"], json!(false), "{response}");
    let filtered = &response["result"]["structuredContent"];
    assert_eq!(
        structured_content_violation("devmap_dead_symbols", filtered),
        None
    );
    let items = filtered["items"].as_array().expect("items array");
    assert_eq!(items.len(), 1, "only Box matches: {filtered}");
    assert_eq!(items[0]["symbol_name"], json!("Box"));
    assert_eq!(filtered["shown"], json!(1));
    assert_eq!(filtered["hidden"], json!(0));
    assert_eq!(filtered["total"], json!(1));
    let unwired: Vec<&str> = filtered["unwired_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        unwired.iter().all(|p| p.starts_with("src/billing/")),
        "unwired_candidates must be filtered by path/language: {unwired:?}"
    );

    // Schema declares the new input and output fields
    let spec = tool_specs()
        .into_iter()
        .find(|spec| spec["name"] == "devmap_dead_symbols")
        .expect("dead tool declared");
    let input_props = &spec["inputSchema"]["properties"];
    for key in [
        "path",
        "paths",
        "language",
        "languages",
        "kind",
        "kinds",
        "min_confidence",
    ] {
        assert!(
            input_props.get(key).is_some(),
            "inputSchema must declare {key}: {spec}"
        );
    }
    let output_props = &spec["outputSchema"]["properties"];
    for key in [
        "unreachable_files",
        "unwired_candidates",
        "unwired_excluded",
        "unwired_incomplete",
    ] {
        assert!(
            output_props.get(key).is_some(),
            "outputSchema must declare {key}: {spec}"
        );
    }
}

/// The validator has to be able to fail, or the test above is a tautology.
#[test]
fn the_output_schema_check_rejects_a_result_that_does_not_conform() {
    assert!(
        structured_content_violation("devmap_search", &json!({"items": []})).is_some(),
        "a `Response` envelope missing every count but `items` must be caught"
    );
    assert!(
        structured_content_violation("devmap_search", &json!([])).is_some(),
        "an array where the schema says object must be caught"
    );
    assert!(
        structured_content_violation("devmap_status", &json!({"node_count": "many"})).is_some(),
        "a count that is not a number must be caught"
    );
    assert!(
        structured_content_violation("no_such_tool", &json!({})).is_some(),
        "a tool with no declared schema cannot be reported as conforming to one"
    );
}

// ---------------------------------------------------------------------------
// Bounds
// ---------------------------------------------------------------------------

/// A pipeline deeper than the bound is slowed, never shed.
///
/// STRUCTURAL GUARD, not a reproduction: the defect it covers — `serve_streams`
/// spawning one unbounded task per frame, with nothing reaping them until they
/// finished on their own — is memory growth *inside* the server, and the wire
/// cannot show it. What this asserts is the part that is observable and that the
/// bound must not break: a pipeline four times the ceiling comes back complete,
/// every id exactly once and every one a result.
///
/// That last clause was decided by an existing test, not by taste. The first
/// version of this bound *shed* requests over the ceiling and named the ceiling
/// in the refusal, which read as honest; `concurrent_requests_never_interleave_or_lose_an_id`
/// then failed, because it pipelines 200 requests and requires 200 results. A
/// bound that discards a well-formed request from a client doing nothing wrong
/// is data loss wearing a good error message, so the bound became backpressure:
/// past the ceiling the read loop waits for the oldest task instead of reading
/// another frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_deeper_than_the_in_flight_bound_answers_every_id_exactly_once() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let store = corpus();
    let depth = MAX_IN_FLIGHT_REQUESTS * 4;
    let mut sent = String::new();
    for id in 0..depth {
        sent.push_str(
            &json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "devmap_search", "arguments": {"query": "helper"}},
            })
            .to_string(),
        );
        sent.push('\n');
    }

    let (client, server) = tokio::io::duplex(16 * 1024 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let task = tokio::spawn(serve_streams(
        store,
        tokio::io::BufReader::new(server_read),
        server_write,
    ));
    let (client_read, mut client_write) = tokio::io::split(client);
    client_write
        .write_all(sent.as_bytes())
        .await
        .expect("write");
    client_write.shutdown().await.expect("shutdown");

    let mut frames = Vec::new();
    let mut lines = tokio::io::BufReader::new(client_read).lines();
    while let Ok(Some(line)) =
        tokio::time::timeout(std::time::Duration::from_secs(60), lines.next_line())
            .await
            .expect("the server must not stop answering")
    {
        if line.trim().is_empty() {
            continue;
        }
        frames.push(serde_json::from_str::<Value>(&line).expect("every frame is JSON"));
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(30), task).await;

    let mut seen: Vec<u64> = frames
        .iter()
        .map(|frame| frame["id"].as_u64().expect("every frame carries its id"))
        .collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(
        seen.len(),
        depth,
        "{} of {depth} pipelined requests were answered exactly once",
        seen.len()
    );

    let refused: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame.get("error").is_some())
        .collect();
    assert!(
        refused.is_empty(),
        "{} of {depth} pipelined requests came back as errors; backpressure delays a request, \
         it does not discard one: {:?}",
        refused.len(),
        refused.first()
    );
    eprintln!("pipeline depth {depth} (bound {MAX_IN_FLIGHT_REQUESTS}): all answered, none shed");
}

/// DEFECT: `devmap_neighbors` declares a budget it multiplies by up to 32.
///
/// `budget_prop` describes the field as "Token budget for the answer", and for
/// every other tool that is what it is. `neighbors` hands the same number to
/// `traverse_over` once per target and once per direction, so a caller that asks
/// for 2000 tokens across 16 targets can be handed 64,000 — the same shape as
/// the depth default this tool already got wrong once
/// (`defect_neighbors_declares_a_depth_default_it_does_not_use`).
///
/// WRONG ANSWER A CALLER GETS: a budget is the one control an agent has over how
/// much of its context a tool call will consume, and this one is off by up to
/// 32x in the direction that overruns it. The engine's behaviour is not the
/// defect here — a per-target budget is the right semantics for a fan-out — the
/// declaration is, because it is the only thing the caller can read.
#[test]
fn the_neighbors_budget_declaration_states_the_fan_out_it_multiplies_by() {
    let specs = tool_specs();
    let neighbors = specs
        .iter()
        .find(|spec| spec["name"] == json!("devmap_neighbors"))
        .expect("devmap_neighbors is declared");
    let described = neighbors["inputSchema"]["properties"]["budget"]["description"]
        .as_str()
        .unwrap_or_default();
    let lowered = described.to_ascii_lowercase();
    assert!(
        lowered.contains("per target"),
        "the budget is spent once per target and the description does not say so: {described}"
    );
    assert!(
        lowered.contains("per direction") || lowered.contains("each direction"),
        "it is also spent once per direction, doubling again: {described}"
    );
    assert!(
        described.contains("32"),
        "a caller sizing its context needs the worst-case multiplier, not just the shape of \
         the fan-out: {described}"
    );

    // And the other tools must not have grown the disclosure by accident: for
    // them the budget really is the budget, and saying otherwise would be the
    // same defect pointing the other way.
    for spec in &specs {
        if spec["name"] == json!("devmap_neighbors") {
            continue;
        }
        let Some(description) = spec["inputSchema"]["properties"]["budget"]["description"].as_str()
        else {
            continue;
        };
        assert!(
            !description.to_ascii_lowercase().contains("per target"),
            "{} does not fan out, so its budget must not claim to: {description}",
            spec["name"]
        );
    }
}

/// The write side is bounded by the same rule the read side is.
///
/// STRUCTURAL GUARD, not a reproduction. The condition it covers is real and
/// measured — `devmap_neighbors` spends its budget once per target and once per
/// direction, so 16 targets at the declared maximum budget of 100,000 tokens is
/// 16 x 2 x 100,000 x 4 bytes = 12.8 MB of payload and roughly 26 MB of result,
/// against a 1 MB limit on anything this server will *read* — but producing it
/// needs an index with tens of thousands of edges, which is not something a test
/// can build cheaply. So the bound is asserted through the same function the
/// server calls before it emits, on a result built to be over it.
///
/// What must hold, and is checked here: the refusal is a refusal, it carries the
/// measured size and the limit, and it names the parameter to change. Never a
/// truncation — a cut answer reads exactly like a complete one.
#[test]
fn a_result_too_large_to_send_is_refused_with_its_measurements() {
    let small = json!({"content": [], "structuredContent": {"items": []}, "isError": false});
    assert!(
        oversized_result_refusal("devmap_search", &small).is_none(),
        "an ordinary answer must not be refused"
    );

    // Nine megabytes of payload, over the eight-megabyte ceiling.
    let filler = "x".repeat(9 * 1024 * 1024);
    let large = json!({
        "content": [{"type": "text", "text": ""}],
        "structuredContent": {"items": [filler]},
        "isError": false,
    });
    let refusal = oversized_result_refusal("devmap_neighbors", &large)
        .expect("a result over the ceiling must be refused, not sent");
    assert!(
        refusal.contains(&(8 * 1024 * 1024).to_string()),
        "the refusal must name the limit that was hit: {refusal}"
    );
    assert!(
        refusal.contains("budget"),
        "and the parameter the caller can change: {refusal}"
    );
    assert!(
        refusal.contains("per target"),
        "for the fan-out tool it must also name the multiplication, or the caller lowers the \
         budget by the wrong factor: {refusal}"
    );
    assert!(
        !refusal.to_ascii_lowercase().contains("truncat")
            || refusal.contains("truncated answer is worse"),
        "the answer is withheld, not cut: {refusal}"
    );
}

/// Every code this server can emit sits where the specification allows it.
///
/// `2026-07-28` partitions the JSON-RPC implementation-defined band:
/// `-32000`..`-32019` is retired ("new implementations **SHOULD NOT** use codes
/// from this sub-range at all"), and `-32020`..`-32099` belongs to the
/// specification ("Implementations **MUST NOT** emit any code from this
/// sub-range that is not defined by this specification"). Anything an
/// implementation invents for itself **SHOULD** be "allocated outside the
/// JSON-RPC reserved range (`-32768` to `-32000`)".
///
/// This server invents nothing: every refusal it produces is a standard
/// JSON-RPC code or one of the two the specification defines. The guard is here
/// for the next refusal someone adds, because reaching for a spare-looking
/// `-32000` would be silently non-conforming — nothing would fail, and a client
/// would read a number the specification says carries no agreed meaning.
#[test]
fn the_codes_this_server_emits_stay_out_of_the_reserved_bands() {
    // The two the specification does define, used only with their meanings.
    assert_eq!(codes::HEADER_MISMATCH, -32020);
    assert_eq!(codes::UNSUPPORTED_PROTOCOL_VERSION, -32022);

    // And the guard that keeps a future refusal out of the specification's band.
    for retired in [-32000_i64, -32002, -32019] {
        assert!(
            codes::is_reserved_and_undefined(retired),
            "{retired} is in the retired sub-range and must be rejected"
        );
    }
    for undefined in [-32021_i64, -32023, -32099] {
        assert!(
            codes::is_reserved_and_undefined(undefined),
            "{undefined} is in the range the specification keeps for itself and does not define \
             for us"
        );
    }
    for allowed in [
        codes::HEADER_MISMATCH,
        codes::UNSUPPORTED_PROTOCOL_VERSION,
        codes::PARSE_ERROR,
        codes::INVALID_REQUEST,
        codes::METHOD_NOT_FOUND,
        codes::INVALID_PARAMS,
        codes::INTERNAL_ERROR,
    ] {
        assert!(
            !codes::is_reserved_and_undefined(allowed),
            "{allowed} is a code this server legitimately emits"
        );
    }
}

/// A reused in-flight id is refused, and refused as the client's own violation.
///
/// STRUCTURAL GUARD with an observed-count disclosure, not a deterministic
/// reproduction. The condition needs two requests carrying one id to be running
/// at the same instant, and nothing on the wire can force that interleaving — so
/// this drives a same-id pipeline and asserts the *classification* of whatever
/// refusals occur, then reports how many it actually saw. A run that observed
/// none has checked nothing about the refusal, and says so rather than passing
/// quietly as if it had.
///
/// What is asserted unconditionally: every frame comes back under the id it was
/// sent with, and no frame is a duplicate-id refusal wearing the overload code
/// (which would tell a client to wait when what it must do is renumber).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reused_in_flight_id_is_the_clients_fault_and_says_so() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let store = corpus();
    let depth = 128;
    let mut sent = String::new();
    for _ in 0..depth {
        sent.push_str(
            &json!({
                "jsonrpc": "2.0", "id": "same", "method": "tools/call",
                "params": {"name": "devmap_search", "arguments": {"query": "helper"}},
            })
            .to_string(),
        );
        sent.push('\n');
    }

    let (client, server) = tokio::io::duplex(16 * 1024 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let task = tokio::spawn(serve_streams(
        store,
        tokio::io::BufReader::new(server_read),
        server_write,
    ));
    let (client_read, mut client_write) = tokio::io::split(client);
    client_write
        .write_all(sent.as_bytes())
        .await
        .expect("write");
    client_write.shutdown().await.expect("shutdown");

    let mut frames = Vec::new();
    let mut lines = tokio::io::BufReader::new(client_read).lines();
    while let Ok(Some(line)) =
        tokio::time::timeout(std::time::Duration::from_secs(60), lines.next_line())
            .await
            .expect("the server must not stop answering")
    {
        if line.trim().is_empty() {
            continue;
        }
        frames.push(serde_json::from_str::<Value>(&line).expect("every frame is JSON"));
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(30), task).await;

    assert_eq!(
        frames.len(),
        depth,
        "{} of {depth} frames came back; every request is owed exactly one",
        frames.len()
    );
    let mut duplicates = 0usize;
    for frame in &frames {
        assert_eq!(frame["id"], json!("same"), "the id must be echoed: {frame}");
        let Some(code) = frame["error"]["code"].as_i64() else {
            continue;
        };
        if code == codes::INVALID_REQUEST {
            let message = frame["error"]["message"].as_str().unwrap_or_default();
            if message.contains("already names a request") {
                duplicates += 1;
                assert!(
                    message.contains("unique"),
                    "the refusal must say what rule was broken: {frame}"
                );
            }
        }
        assert_eq!(
            code,
            codes::INVALID_REQUEST,
            "the only refusal a distinct-method pipeline can produce here is the reused id, and \
             it is the client's own violation to fix — not a condition to wait out: {frame}"
        );
    }
    eprintln!(
        "same-id pipeline of {depth}: {duplicates} collisions observed and classified; 0 would \
         mean this run exercised the refusal not at all"
    );
}

/// DEFECT: a cancellation carrying an id is acted on and never answered.
///
/// "Notifications **MUST NOT** include an ID", so a frame that has one is not a
/// notification however its method is spelled — and this module states the rule
/// itself, in `handle_method_cancellable`: "a `notifications/initialized` that
/// arrives carrying an id is a request, and a request is owed a response frame
/// whatever its method name suggests."
///
/// `notifications/cancelled` was the one method that did not obey it. It is
/// intercepted before the id is ever consulted, so a frame carrying both an id
/// and that method cancels whatever it names *and* returns nothing.
///
/// WRONG ANSWER A CALLER GETS: none, forever. The client holds an id it will
/// never see resolved, on a connection that is otherwise healthy — the exact
/// hang this file's sibling `every_request_gets_exactly_one_frame` exists to
/// prevent, reachable through the one method that skipped the check.
#[tokio::test]
async fn a_cancellation_that_carries_an_id_is_a_request_and_is_answered() {
    let store = corpus();
    let response = handle_line(
        &store,
        r#"{"jsonrpc":"2.0","id":42,"method":"notifications/cancelled","params":{"requestId":1}}"#,
    )
    .await
    .expect("a frame carrying an id must be answered, whatever its method is called");
    assert_eq!(response["id"], json!(42), "{response}");

    // And a real cancellation — which has no id — is still silent and still
    // acted on, or this fix would have traded a hang for a broken cancellation.
    assert!(
        handle_line(
            &store,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        )
        .await
        .is_none(),
        "a well-formed cancellation is a notification and must not be answered"
    );
}

/// A checkout on disk with one indexed Markdown document: a valid symbol, a
/// symbol that was renamed, a link to a file that is gone, and a valid link.
fn doc_drift_corpus() -> (Arc<StoreSlot>, tempdir::Dir) {
    let dir = tempdir::Dir::new("mcp-doc-drift").expect("a temp dir");
    let root = dir.path().to_path_buf();
    let files = [
        ("core.py", "def helper(rows):\n    return sum(rows)\n"),
        (
            "NOTES.md",
            "# Notes\n\nCall `helper()` and not `renamedHelper()`.\nSee [core](core.py) and [gone](gone.md).\n",
        ),
    ];
    for (path, source) in files {
        std::fs::write(root.join(path), source).expect("write fixture");
    }
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| devmap_extract::extract_file(path, source))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolves");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("store");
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
        .expect("save");
    (
        Arc::new(StoreSlot::ready("doc-drift-corpus", Arc::new(store))),
        dir,
    )
}

/// `devmap_doc_drift` answers over MCP with content, not merely a conforming
/// shape: it names the renamed symbol and the missing file, leaves the valid
/// references alone, refuses a path that escapes the repository, and with no
/// generation says it is unavailable instead of returning a clean empty list.
#[tokio::test]
async fn the_doc_drift_tool_reports_drift_over_mcp() {
    let (store, _dir) = doc_drift_corpus();

    let answer = tool(&store, "devmap_doc_drift", json!({})).await;
    assert_eq!(answer["isError"], json!(false), "{answer}");
    let report = &answer["structuredContent"];
    assert_eq!(report["available"], true, "{report}");
    assert_eq!(report["docs_scanned"], 1, "{report}");
    let findings: Vec<(String, u64, String)> = report["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .map(|f| {
            (
                f["kind"].as_str().unwrap().to_string(),
                f["line"].as_u64().unwrap(),
                f["reference"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        findings,
        vec![
            (
                "missing_symbol".to_string(),
                3,
                "renamedHelper()".to_string()
            ),
            ("missing_file".to_string(), 4, "gone.md".to_string()),
        ],
        "{report}"
    );
    assert_eq!(report["total"], 2, "{report}");
    assert!(report.get("walk_incomplete").is_none(), "{report}");

    let narrowed = tool(
        &store,
        "devmap_doc_drift",
        json!({"paths": ["NOTES.md"], "exclude": ["docs"]}),
    )
    .await;
    assert_eq!(narrowed["structuredContent"]["total"], 2, "{narrowed}");

    let excluded = tool(&store, "devmap_doc_drift", json!({"exclude": ["NOTES.md"]})).await;
    assert_eq!(
        excluded["structuredContent"]["docs_scanned"], 0,
        "{excluded}"
    );

    let escaping = tool(&store, "devmap_doc_drift", json!({"paths": ["../x.md"]})).await;
    assert_eq!(escaping["isError"], json!(true), "{escaping}");
    // Each refusal names its own problem rather than one catch-all.
    for (path, word) in [
        ("/etc", "absolute"),
        ("docs\\x", "backslash"),
        ("../x", ".."),
    ] {
        let refused = tool(&store, "devmap_doc_drift", json!({"paths": [path]})).await;
        assert_eq!(refused["isError"], json!(true), "{refused}");
        let text = refused["content"][0]["text"].as_str().unwrap_or_default();
        assert!(text.contains(word), "{path}: {text}");
        assert!(!text.contains("without `..`"), "{path}: {text}");
    }
    // The archive default is a published argument and is reported.
    let defaults = tool(
        &store,
        "devmap_doc_drift",
        json!({"default_excludes": false}),
    )
    .await;
    assert_eq!(defaults["isError"], json!(false), "{defaults}");
    assert_eq!(
        defaults["structuredContent"]["docs_excluded_by_default"], 0,
        "{defaults}"
    );

    let empty = Arc::new(StoreSlot::ready(
        "empty",
        Arc::new(Store::open_in_memory().expect("store")),
    ));
    let unavailable = tool(&empty, "devmap_doc_drift", json!({})).await;
    let report = &unavailable["structuredContent"];
    assert_eq!(report["available"], false, "{unavailable}");
    assert!(
        report["walk_incomplete"]
            .as_str()
            .is_some_and(|reason| reason.contains("no persisted generation")),
        "{unavailable}"
    );
}

mod workspace_fixture;
