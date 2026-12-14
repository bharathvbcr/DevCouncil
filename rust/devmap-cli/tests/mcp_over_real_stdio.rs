//! The MCP server, driven as the binary an agent actually spawns.
//!
//! `mcp_spec_conformance.rs` proves the handler correct, but it calls
//! `handle_line` and `serve_streams` in-process. An agent host does not do
//! that: it spawns `devmap mcp` and speaks newline-delimited JSON-RPC over the
//! child's stdin and stdout. Everything between those two — argv parsing, which
//! stream the frames go to, line buffering, flushing, whether the process stays
//! up and whether it comes down when stdin closes — is untested by an
//! in-process suite, and every one of them is load-bearing for a client that
//! sees only the pipe.
//!
//! What this actually guards was established by mutation, not by assertion:
//!
//! * **Publishing `outputSchema`.** Replacing it with `Null` fails this file
//!   ("devmap_status published no outputSchema") while
//!   `mcp_spec_conformance.rs` stays green — the in-process suite reads the
//!   tool table, this reads what came out of the pipe.
//! * The subcommand's own contract — that the server starts *before* an index
//!   exists, so an agent sees the tools and a message naming the build command
//!   rather than no server at all. Asserted against a store path that does not
//!   exist.
//!
//! One thing it does **not** guard, checked rather than assumed: removing the
//! per-frame `writer.flush()` in `mcp.rs` leaves both this file and the
//! in-process suite green. The comment there describes a real deadlock, but
//! `tokio::io::Stdout` writes through on this platform, so the flush is
//! defence rather than load-bearing and nothing here would catch its loss.
//! Said plainly so a later reader does not credit this file with a guard it
//! has not got.
//!
//! Every read is bounded. A protocol test that can hang is a test that will one
//! day hang CI instead of failing it.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// Long enough for a debug-build cold start on a loaded machine, short enough
/// that a wedged server fails the run instead of hanging it.
const READ_TIMEOUT: Duration = Duration::from_secs(20);

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn scratch(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-mcp-e2e-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A live `devmap mcp` child, with its stdout drained on a thread so a read
/// can be given a deadline.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Server {
    fn start(db: &PathBuf) -> Self {
        Self::spawn(db, &[])
    }

    /// `start`, with `env` set on the child. `DEVMAP_MCP_TOOLS` is cleared
    /// first, so an ambient value never changes what a test sees.
    fn spawn(db: &PathBuf, env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(devmap());
        command.env_remove("DEVMAP_MCP_TOOLS");
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command
            .arg("--db")
            .arg(db)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("devmap mcp spawns; the binary is built by the test harness");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        let stdin = child.stdin.take().expect("piped stdin");
        Self {
            child,
            stdin: Some(stdin),
            lines,
        }
    }

    fn send(&mut self, frame: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        writeln!(stdin, "{frame}").expect("write request frame");
        stdin.flush().expect("flush request frame");
    }

    /// One response frame, or a failure naming what was being waited for.
    fn recv(&self, what: &str) -> Value {
        match self.lines.recv_timeout(READ_TIMEOUT) {
            Ok(line) => serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("{what}: response was not JSON ({e}): {line}")),
            Err(RecvTimeoutError::Timeout) => {
                panic!("{what}: no frame within {READ_TIMEOUT:?} — the server answered nothing")
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!("{what}: the server's stdout closed before it answered")
            }
        }
    }

    fn request(&mut self, id: Value, method: &str, params: Value, what: &str) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.recv(what)
    }

    /// Close stdin and require the child to exit on its own.
    fn shutdown(mut self) {
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + READ_TIMEOUT;
        loop {
            match self.child.try_wait().expect("try_wait") {
                Some(status) => {
                    assert!(
                        status.success(),
                        "closing stdin must end the server cleanly, not with {status}"
                    );
                    return;
                }
                None if std::time::Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    panic!(
                        "the server did not exit within {READ_TIMEOUT:?} of stdin closing — an \
                         agent host that ends a session would leak this process"
                    );
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

#[test]
fn an_agent_host_can_speak_mcp_to_the_binary_over_a_pipe() {
    let dir = scratch("handshake");
    // Deliberately absent: the subcommand's contract is that the server starts
    // before any index exists.
    let db = dir.join("devmap.sqlite");
    let mut server = Server::start(&db);

    // --- initialize -------------------------------------------------------
    let reply = server.request(
        json!(1),
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "devmap-e2e", "version": "0"}
        }),
        "initialize",
    );
    assert_eq!(
        reply["id"],
        json!(1),
        "the reply must carry the request's id"
    );
    let negotiated = reply["result"]["protocolVersion"]
        .as_str()
        .unwrap_or_else(|| panic!("initialize returned no protocolVersion: {reply}"));
    assert!(
        devmap_serve::mcp::HANDSHAKE_PROTOCOL_VERSIONS.contains(&negotiated),
        "negotiated {negotiated}, which is not a version this server declares: {:?}",
        devmap_serve::mcp::HANDSHAKE_PROTOCOL_VERSIONS
    );

    // --- tools/list -------------------------------------------------------
    let reply = server.request(json!(2), "tools/list", json!({}), "tools/list");
    let tools = reply["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list returned no tools array: {reply}"));
    // Measured against the list the server publishes, not against a number
    // typed here — otherwise "all tools were checked" is only a claim.
    assert_eq!(
        tools.len(),
        devmap_serve::mcp::TOOL_NAMES.len(),
        "the pipe delivered {} tools against {} published",
        tools.len(),
        devmap_serve::mcp::TOOL_NAMES.len()
    );
    for tool in tools {
        let name = tool["name"].as_str().expect("every tool has a name");
        assert!(
            tool["inputSchema"].is_object(),
            "{name} published no inputSchema over the pipe"
        );
        assert!(
            tool["outputSchema"].is_object(),
            "{name} published no outputSchema. Every success carries \
             `structuredContent`, and an undeclared schema leaves a client unable to \
             validate the very fields that say an answer is incomplete."
        );
    }

    // --- tools/call, with no index behind it ------------------------------
    //
    // The subcommand's contract is that this answers rather than refusing to
    // start. It is a *tool* error, not a protocol one: the call succeeded and
    // the answer is "there is nothing to read yet". `structuredContent` is
    // rightly absent, because the declared `outputSchema` describes a success.
    let reply = server.request(
        json!(3),
        "tools/call",
        json!({"name": "devmap_status", "arguments": {}}),
        "tools/call devmap_status",
    );
    assert!(
        reply.get("error").is_none(),
        "an unbuilt index is a tool-level answer, not a JSON-RPC error: {reply}"
    );
    assert_eq!(
        reply["result"]["isError"],
        json!(true),
        "an unbuilt index must be flagged as an error result, or an agent reads \
         'no index' as an answer about the code: {reply}"
    );
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("devmap build"),
        "the refusal must name the command that fixes it: {text}"
    );
    assert!(
        reply["result"]["structuredContent"].is_null(),
        "an error result must not carry structuredContent, which is what the \
         declared outputSchema describes: {reply}"
    );

    // --- a null id is refused, over the pipe ------------------------------
    server.send(&json!({"jsonrpc": "2.0", "id": null, "method": "tools/list", "params": {}}));
    let reply = server.recv("null id");
    assert!(
        reply.get("error").is_some() && reply.get("result").is_none(),
        "MCP forbids a null id in both eras; answering one with a result hands the \
         client something it is obliged to reject: {reply}"
    );

    // --- and it comes down when the host goes away ------------------------
    server.shutdown();
}

/// The Dev Map plugin starts its server with `DEVMAP_MCP_TOOLS=core`, and a host
/// puts every listed tool's name in each session's prompt. The set it lists
/// and the set it answers must be the same set: a tool left off the list but
/// still callable is one the model cannot learn of, and one listed but refused
/// is a broken promise.
#[test]
fn the_core_tool_set_lists_and_answers_only_the_core_tools() {
    let dir = scratch("core-tools");
    let db = dir.join("devmap.sqlite");
    let mut server = Server::spawn(&db, &[("DEVMAP_MCP_TOOLS", "core")]);
    server.request(
        json!(1),
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "devmap-e2e", "version": "0"}
        }),
        "initialize",
    );

    let reply = server.request(json!(2), "tools/list", json!({}), "tools/list");
    let mut listed: Vec<String> = reply["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list returned no tools array: {reply}"))
        .iter()
        .map(|tool| tool["name"].as_str().expect("named").to_string())
        .collect();
    listed.sort();
    let mut core: Vec<String> = devmap_serve::mcp::CORE_TOOL_NAMES
        .iter()
        .map(|name| name.to_string())
        .collect();
    core.sort();
    assert_eq!(listed, core, "the core server lists exactly the core tools");
    assert_eq!(listed.len(), 11, "ToolSet::Core is bounded to 11 tools");
    for required in [
        "devmap_architecture",
        "devmap_diagnostics",
        "devmap_dead_symbols",
        "devmap_clones",
    ] {
        assert!(
            listed.iter().any(|name| name == required),
            "core server must list {required}: {listed:?}"
        );
    }
    assert!(
        !listed.iter().any(|name| name == "devmap_cypher"),
        "devmap_cypher must stay outside the core set: {listed:?}"
    );

    // A tool the full server has and this one did not list returns an in-band
    // tool error naming the matching `devmap` CLI subcommand so the model can
    // recover on the next turn.
    let reply = server.request(
        json!(3),
        "tools/call",
        json!({"name": "devmap_cypher", "arguments": {"query": "MATCH (n) RETURN n"}}),
        "tools/call devmap_cypher",
    );
    assert!(
        reply.get("error").is_none(),
        "a known non-core tool returns an in-band tool error, not a protocol fault: {reply}"
    );
    assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
    let message = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("expected tool error text: {reply}"));
    assert!(message.contains("devmap cypher"), "{message}");
    assert!(message.contains("DEVMAP_MCP_TOOLS=core"), "{message}");

    // A truly unknown tool name still returns JSON-RPC -32602.
    let reply = server.request(
        json!(4),
        "tools/call",
        json!({"name": "devmap_not_a_real_tool", "arguments": {}}),
        "tools/call devmap_not_a_real_tool",
    );
    assert_eq!(reply["error"]["code"], json!(-32602), "{reply}");

    // Listed core tools — including the diagnostic tools — answer without INVALID_PARAMS.
    for (id, tool_name) in [
        (5, "devmap_status"),
        (6, "devmap_dead_symbols"),
        (7, "devmap_clones"),
    ] {
        let reply = server.request(
            json!(id),
            "tools/call",
            json!({"name": tool_name, "arguments": {}}),
            &format!("tools/call {tool_name}"),
        );
        assert!(
            reply.get("error").is_none(),
            "core tool {tool_name} must be served without RPC error: {reply}"
        );
    }

    server.shutdown();
}

/// The success path, over the same pipe, against a real index.
///
/// Separated from the handshake test because it needs a built store, and
/// because the two failures mean different things: the first says the pipe or
/// the framing is broken, this says the answer that reaches an agent does not
/// match the schema the server published for it.
#[test]
fn a_tool_answer_that_reaches_an_agent_matches_its_declared_schema() {
    let dir = scratch("built");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("lib.py"),
        "def helper(rows):\n    return rows\n\n\ndef caller(rows):\n    return helper(rows)\n",
    )
    .unwrap();
    let db = dir.join("devmap.sqlite");

    let built = Command::new(devmap())
        .arg("--db")
        .arg(&db)
        .arg("build")
        .arg(&dir)
        .output()
        .expect("devmap build runs");
    assert!(
        built.status.success(),
        "the fixture index must build, or this measures the unbuilt path again: {}",
        String::from_utf8_lossy(&built.stderr)
    );

    let mut server = Server::start(&db);
    server.request(
        json!(1),
        "initialize",
        json!({"protocolVersion": "2025-11-25", "capabilities": {},
               "clientInfo": {"name": "devmap-e2e", "version": "0"}}),
        "initialize",
    );

    let reply = server.request(
        json!(2),
        "tools/call",
        json!({"name": "devmap_status", "arguments": {}}),
        "tools/call devmap_status against a built index",
    );
    assert_eq!(
        reply["result"]["isError"],
        json!(false),
        "a built index must answer without an error flag: {reply}"
    );
    let structured = &reply["result"]["structuredContent"];
    assert!(
        structured.is_object(),
        "a success must carry structuredContent — that is what outputSchema \
         describes, and it is what a client parses: {reply}"
    );
    // The server's own checker decides conformance, so this cannot drift from
    // the schema the server published.
    assert!(
        devmap_serve::mcp::structured_content_violation("devmap_status", structured).is_none(),
        "the answer delivered over the pipe does not satisfy the outputSchema the \
         server published for it: {:?}",
        devmap_serve::mcp::structured_content_violation("devmap_status", structured)
    );

    server.shutdown();
}

#[test]
fn core_diagnostics_facade_serves_dead_symbols_filtered_clones_and_graph_health() {
    let dir = scratch("core-diagnostics");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let dup_body = "\
def compute_score(items, scale, offset):
    total = 0
    for item in items:
        if item > 0:
            total += item * scale + offset
        else:
            total -= offset
    return total
";
    std::fs::write(
        src.join("dup_a.py"),
        format!("{dup_body}\n\ndef unused_helper():\n    return 42\n"),
    )
    .unwrap();
    std::fs::write(src.join("dup_b.py"), dup_body).unwrap();
    let db = dir.join("devmap.sqlite");

    let built = Command::new(devmap())
        .arg("--db")
        .arg(&db)
        .arg("build")
        .arg("--manifest")
        .arg(&dir)
        .output()
        .expect("devmap build --manifest runs");
    assert!(
        built.status.success(),
        "devmap build --manifest must succeed: {}",
        String::from_utf8_lossy(&built.stderr)
    );

    let mut server = Server::spawn(&db, &[("DEVMAP_MCP_TOOLS", "core")]);
    server.request(
        json!(1),
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "devmap-e2e", "version": "0"}
        }),
        "initialize",
    );

    // 1. dead_symbols via devmap_diagnostics in core mode.
    let dead_reply = server.request(
        json!(2),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {"check": "dead_symbols", "budget": 2000}
        }),
        "devmap_diagnostics dead_symbols",
    );
    assert_eq!(
        dead_reply["result"]["isError"],
        json!(false),
        "{dead_reply}"
    );
    let dead_sc = &dead_reply["result"]["structuredContent"];
    assert_eq!(dead_sc["check"], json!("dead_symbols"), "{dead_sc}");
    assert!(dead_sc["items"].is_array(), "{dead_sc}");
    assert!(
        devmap_serve::mcp::structured_content_violation("devmap_diagnostics", dead_sc).is_none(),
        "{dead_sc}"
    );

    // 2. filtered clones via devmap_diagnostics in core mode.
    let clones_reply = server.request(
        json!(3),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {
                "check": "clones",
                "budget": 2000,
                "kind": "exact",
                "min_nodes": 1,
                "path": "src/dup_a.py"
            }
        }),
        "devmap_diagnostics filtered clones",
    );
    assert_eq!(
        clones_reply["result"]["isError"],
        json!(false),
        "{clones_reply}"
    );
    let clones_sc = &clones_reply["result"]["structuredContent"];
    assert_eq!(clones_sc["check"], json!("clones"), "{clones_sc}");
    assert!(clones_sc["groups"]["items"].is_array(), "{clones_sc}");
    assert!(clones_sc["signed_symbols"].is_u64(), "{clones_sc}");
    assert!(clones_sc["unsigned_symbols"].is_u64(), "{clones_sc}");
    assert!(
        devmap_serve::mcp::structured_content_violation("devmap_diagnostics", clones_sc).is_none(),
        "{clones_sc}"
    );

    // 3. graph_health via devmap_diagnostics in core mode.
    let health_reply = server.request(
        json!(4),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {"check": "graph_health"}
        }),
        "devmap_diagnostics graph_health",
    );
    assert_eq!(
        health_reply["result"]["isError"],
        json!(false),
        "{health_reply}"
    );
    let health_sc = &health_reply["result"]["structuredContent"];
    assert_eq!(health_sc["check"], json!("graph_health"), "{health_sc}");
    assert_eq!(health_sc["available"], json!(true), "{health_sc}");
    assert!(health_sc["god_nodes"].is_array(), "{health_sc}");
    assert_eq!(health_sc["god_nodes_computed"], json!(true), "{health_sc}");
    assert!(health_sc["circular_imports"].is_array(), "{health_sc}");
    assert_eq!(
        health_sc["circular_imports_computed"],
        json!(true),
        "{health_sc}"
    );
    assert!(health_sc["hotspots"].is_array(), "{health_sc}");
    assert!(health_sc["hotspots_computed"].is_boolean(), "{health_sc}");
    assert!(
        health_sc["hotspots_unavailable_reason"].is_string(),
        "{health_sc}"
    );
    assert!(health_sc["god_nodes_truncated"].is_boolean(), "{health_sc}");
    assert!(
        health_sc["circular_imports_truncated"].is_boolean(),
        "{health_sc}"
    );
    assert!(health_sc["hotspots_truncated"].is_boolean(), "{health_sc}");
    assert!(
        devmap_serve::mcp::structured_content_violation("devmap_diagnostics", health_sc).is_none(),
        "{health_sc}"
    );

    // 4. Unified snapshot: omitted check and explicit check="all" return full DiagnosticsReport.
    for (req_id, args, label) in [
        (
            5,
            json!({"budget": 2000, "no_churn": true}),
            "devmap_diagnostics omitted check",
        ),
        (
            6,
            json!({"check": "all", "budget": 2000, "paths": ["src/dup_a.py", "src/dup_b.py"], "no_churn": true}),
            "devmap_diagnostics check=all with paths",
        ),
    ] {
        let reply = server.request(
            json!(req_id),
            "tools/call",
            json!({
                "name": "devmap_diagnostics",
                "arguments": args
            }),
            label,
        );
        assert_eq!(reply["result"]["isError"], json!(false), "{label}: {reply}");
        let sc = &reply["result"]["structuredContent"];
        assert_eq!(sc["check"], json!("all"), "{label}: {sc}");
        assert!(sc["generation_id"].is_u64(), "{label}: {sc}");
        assert!(sc["source_freshness"].is_object(), "{label}: {sc}");
        assert!(sc["dead"]["items"].is_array(), "{label}: {sc}");
        assert!(sc["unwired"]["paths"].is_array(), "{label}: {sc}");
        assert!(sc["clones"]["groups"]["items"].is_array(), "{label}: {sc}");
        assert!(sc["graph_intel"]["god_nodes"].is_array(), "{label}: {sc}");
        assert!(
            sc["bloat"]["oversized_symbols"]["items"].is_array(),
            "{label}: {sc}"
        );
        assert!(
            sc["bloat"]["god_files"]["items"].is_array(),
            "{label}: {sc}"
        );
        assert!(
            devmap_serve::mcp::structured_content_violation("devmap_diagnostics", sc).is_none(),
            "{label}: {sc}"
        );
    }

    // 5. graph_health with path scoping succeeds live from SQLite even when
    // `.devmap/code_graph.json` does not exist on disk.
    let code_graph = devmap_query::paths::code_graph_path(&dir);
    if code_graph.exists() {
        std::fs::remove_file(&code_graph).expect("remove code_graph.json");
    }
    assert!(
        !code_graph.exists(),
        "code_graph.json must be absent to prove live SQLite computation"
    );
    let scoped_health = server.request(
        json!(7),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {"check": "graph_health", "path": "src/dup_a.py", "no_churn": true}
        }),
        "devmap_diagnostics live graph_health without code_graph.json",
    );
    assert_eq!(
        scoped_health["result"]["isError"],
        json!(false),
        "{scoped_health}"
    );
    let scoped_health_sc = &scoped_health["result"]["structuredContent"];
    assert_eq!(
        scoped_health_sc["check"],
        json!("graph_health"),
        "{scoped_health_sc}"
    );
    assert_eq!(
        scoped_health_sc["available"],
        json!(true),
        "{scoped_health_sc}"
    );
    assert_eq!(
        scoped_health_sc["path"],
        json!("src/dup_a.py"),
        "{scoped_health_sc}"
    );
    assert!(
        devmap_serve::mcp::structured_content_violation("devmap_diagnostics", scoped_health_sc)
            .is_none(),
        "{scoped_health_sc}"
    );

    // 6. Single-check unwired and bloat with path/paths and Wave 2 filters.
    let unwired_reply = server.request(
        json!(8),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {"check": "unwired", "paths": ["src/dup_a.py", "src/dup_b.py"]}
        }),
        "devmap_diagnostics unwired with paths",
    );
    assert_eq!(
        unwired_reply["result"]["isError"],
        json!(false),
        "{unwired_reply}"
    );
    let unwired_sc = &unwired_reply["result"]["structuredContent"];
    assert_eq!(unwired_sc["check"], json!("unwired"), "{unwired_sc}");
    assert!(unwired_sc["paths"].is_array(), "{unwired_sc}");
    assert!(
        devmap_serve::mcp::structured_content_violation("devmap_diagnostics", unwired_sc).is_none(),
        "{unwired_sc}"
    );

    let bloat_reply = server.request(
        json!(9),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {"check": "bloat", "path": "src/dup_a.py", "min_bytes": 1, "min_nodes": 1}
        }),
        "devmap_diagnostics bloat with path and thresholds",
    );
    assert_eq!(
        bloat_reply["result"]["isError"],
        json!(false),
        "{bloat_reply}"
    );
    let bloat_sc = &bloat_reply["result"]["structuredContent"];
    assert_eq!(bloat_sc["check"], json!("bloat"), "{bloat_sc}");
    assert!(
        bloat_sc["oversized_symbols"]["items"].is_array(),
        "{bloat_sc}"
    );
    assert!(bloat_sc["god_files"]["items"].is_array(), "{bloat_sc}");
    assert!(
        devmap_serve::mcp::structured_content_violation("devmap_diagnostics", bloat_sc).is_none(),
        "{bloat_sc}"
    );

    // 7. Wave 2 filters on dead_symbols and clones match dedicated tools.
    let diag_dead_filtered = server.request(
        json!(10),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {
                "check": "dead_symbols",
                "paths": ["src/dup_a.py"],
                "languages": ["python"],
                "kinds": ["function"],
                "min_confidence": 0.4
            }
        }),
        "devmap_diagnostics dead_symbols with Wave 2 filters",
    );
    assert_eq!(
        diag_dead_filtered["result"]["isError"],
        json!(false),
        "{diag_dead_filtered}"
    );
    let direct_dead_filtered = server.request(
        json!(11),
        "tools/call",
        json!({
            "name": "devmap_dead_symbols",
            "arguments": {
                "paths": ["src/dup_a.py"],
                "languages": ["python"],
                "kinds": ["function"],
                "min_confidence": 0.4
            }
        }),
        "devmap_dead_symbols parity",
    );
    assert_eq!(
        diag_dead_filtered["result"]["structuredContent"]["items"],
        direct_dead_filtered["result"]["structuredContent"]["items"],
        "devmap_diagnostics dead_symbols Wave 2 filters must match devmap_dead_symbols"
    );

    let diag_clones_wave2 = server.request(
        json!(12),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {
                "check": "clones",
                "kind": "near",
                "include_tests": true,
                "cross_file_only": true,
                "min_similarity": 0.5,
                "granularity": "all"
            }
        }),
        "devmap_diagnostics clones with Wave 2 filters",
    );
    assert_eq!(
        diag_clones_wave2["result"]["isError"],
        json!(false),
        "{diag_clones_wave2}"
    );
    let direct_clones_wave2 = server.request(
        json!(13),
        "tools/call",
        json!({
            "name": "devmap_clones",
            "arguments": {
                "kind": "near",
                "include_tests": true,
                "cross_file_only": true,
                "min_similarity": 0.5,
                "granularity": "all"
            }
        }),
        "devmap_clones parity",
    );
    assert_eq!(
        diag_clones_wave2["result"]["structuredContent"]["groups"]["items"],
        direct_clones_wave2["result"]["structuredContent"]["groups"]["items"],
        "devmap_diagnostics clones Wave 2 filters must match devmap_clones"
    );

    // 8. Strict validation: truly invalid parameter combinations rejected.
    let bad_dead = server.request(
        json!(14),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {"check": "dead_symbols", "kind": "exact"}
        }),
        "devmap_diagnostics rejects clone-only params for dead_symbols",
    );
    assert_eq!(bad_dead["result"]["isError"], json!(true), "{bad_dead}");

    let bad_bloat = server.request(
        json!(15),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {"check": "bloat", "min_similarity": 0.8}
        }),
        "devmap_diagnostics rejects min_similarity for bloat",
    );
    assert_eq!(bad_bloat["result"]["isError"], json!(true), "{bad_bloat}");

    let bad_health = server.request(
        json!(16),
        "tools/call",
        json!({
            "name": "devmap_diagnostics",
            "arguments": {"check": "graph_health", "min_bytes": 100}
        }),
        "devmap_diagnostics rejects min_bytes for graph_health",
    );
    assert_eq!(bad_health["result"]["isError"], json!(true), "{bad_health}");

    server.shutdown();
}
