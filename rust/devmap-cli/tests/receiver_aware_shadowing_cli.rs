//! End-to-end CLI verification that shadowed member reads and writes resolve
//! across indexed languages without leaving fields falsely reported as dead or
//! missing from `writers`/`access`.

use std::path::Path;
use std::process::Command;

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn run_devmap(root: &Path, args: &[&str]) -> String {
    let out = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .expect("devmap command");
    assert!(
        out.status.success(),
        "devmap {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn scratch(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("devmap-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn shadowed_member_writes_and_reads_resolve_in_cli_across_languages() {
    let root = scratch("receiver-aware-shadowing-cli");

    std::fs::write(
        root.join("App.kt"),
        concat!(
            "class KtVm {\n",
            "    var state: Int = 0\n",
            "}\n",
            "fun render(vm: KtVm, state: Int): Int {\n",
            "    vm.state = state\n",
            "    return vm.state\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        root.join("counter.rs"),
        concat!(
            "pub struct RsCounter {\n",
            "    pub count: i32,\n",
            "}\n",
            "impl RsCounter {\n",
            "    pub fn update(&mut self, count: i32) -> i32 {\n",
            "        self.count = count;\n",
            "        self.count\n",
            "    }\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        root.join("counter.go"),
        concat!(
            "package main\n",
            "type GoCounter struct {\n",
            "    count int\n",
            "}\n",
            "func (c *GoCounter) Update(count int) int {\n",
            "    c.count = count\n",
            "    return c.count\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        root.join("counter.ts"),
        concat!(
            "export class TsCounter {\n",
            "    count: number = 0;\n",
            "    update(count: number): number {\n",
            "        this.count = count;\n",
            "        return this.count;\n",
            "    }\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        root.join("counter.py"),
        concat!(
            "class PyCounter:\n",
            "    count: int = 0\n",
            "    def update(self, count: int) -> int:\n",
            "        self.count = count\n",
            "        return self.count\n",
        ),
    )
    .unwrap();

    run_devmap(&root, &["build"]);

    let check_field_access = |target: &str, expected_source: &str| {
        let writers_out = run_devmap(&root, &["writers", target, "--json"]);
        assert!(
            writers_out.contains(expected_source),
            "devmap writers {target} should include {expected_source}; got:\n{writers_out}"
        );
        let access_out = run_devmap(&root, &["access", target, "--json"]);
        assert!(
            access_out.contains(expected_source),
            "devmap access {target} should include {expected_source}; got:\n{access_out}"
        );
    };

    check_field_access("App.kt::KtVm.state", "render");
    check_field_access("counter.rs::RsCounter.count", "RsCounter.update");
    check_field_access("counter.go::GoCounter.count", "GoCounter.Update");
    check_field_access("counter.ts::TsCounter.count", "TsCounter.update");
    check_field_access("counter.py::PyCounter.count", "PyCounter.update");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cli_and_mcp_access_and_writers_return_matching_hydrated_classifications_and_honesty() {
    use std::sync::Arc;

    use devmap_serve::mcp::{handle_line, StoreSlot};
    use devmap_store::Store;
    use serde_json::{json, Value};

    let root = scratch("cli-mcp-hydrated-access-parity");
    std::fs::write(
        root.join("metrics.rs"),
        concat!(
            "pub struct Metrics {\n",
            "    pub count: i32,\n",
            "}\n",
            "pub fn inspect_metrics(m: &Metrics) -> i32 {\n",
            "    m.count\n",
            "}\n",
            "pub fn bump_metrics(m: &mut Metrics) {\n",
            "    m.count = 42;\n",
            "}\n",
            "pub fn render_metrics(m: &mut Metrics, next: i32) -> i32 {\n",
            "    m.count = next;\n",
            "    m.count\n",
            "}\n",
        ),
    )
    .unwrap();

    run_devmap(&root, &["build"]);

    let cli_access: Value =
        serde_json::from_str(&run_devmap(&root, &["--json", "access", "Metrics.count"]))
            .expect("cli access JSON");
    let cli_writers: Value =
        serde_json::from_str(&run_devmap(&root, &["--json", "writers", "Metrics.count"]))
            .expect("cli writers JSON");

    let db = devmap_extract::paths::store_path(&root);
    let store = Store::open_read_only(&db).unwrap();
    let slot = Arc::new(StoreSlot::ready(db, Arc::new(store)));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let call_mcp = |tool: &str| -> Value {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": { "target": "Metrics.count" }
            }
        })
        .to_string();
        let reply = runtime
            .block_on(handle_line(&slot, &frame))
            .expect("mcp reply");
        assert_eq!(reply["result"]["isError"], json!(false), "{tool}: {reply}");
        reply["result"]["structuredContent"].clone()
    };

    let mcp_access = call_mcp("devmap_access");
    let mcp_writers = call_mcp("devmap_writers");

    // Verify AST-hydrated classifications (including non-mutator-prefixed writers
    // and read_write) and honesty/freshness envelopes on both CLI and MCP.
    for (label, doc) in [("cli_access", &cli_access), ("mcp_access", &mcp_access)] {
        assert_eq!(doc["read_count"], json!(1), "{label}: {doc}");
        assert_eq!(doc["write_count"], json!(2), "{label}: {doc}");
        assert_eq!(doc["writer_count"], json!(2), "{label}: {doc}");
        assert_eq!(doc["unrecorded_sites"], json!(0), "{label}: {doc}");
        assert!(doc["source_freshness"].is_object(), "{label}: {doc}");
        assert!(doc["unresolved_namesakes"].is_object(), "{label}: {doc}");

        let writes = doc["writes"].as_array().expect("writes array");
        assert!(
            writes.iter().any(|w| {
                w["symbol"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("bump_metrics"))
                    && w["access_kind"] == json!("write")
            }),
            "{label} must classify bump_metrics as write: {doc}"
        );
        assert!(
            writes.iter().any(|w| {
                w["symbol"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("render_metrics"))
                    && w["access_kind"] == json!("read_write")
            }),
            "{label} must classify render_metrics as read_write: {doc}"
        );
    }

    for (label, doc) in [("cli_writers", &cli_writers), ("mcp_writers", &mcp_writers)] {
        assert_eq!(doc["writer_count"], json!(2), "{label}: {doc}");
        assert_eq!(doc["shown"], json!(2), "{label}: {doc}");
        assert_eq!(doc["total"], json!(2), "{label}: {doc}");
        assert_eq!(doc["hidden"], json!(0), "{label}: {doc}");
        assert_eq!(doc["unrecorded_sites"], json!(0), "{label}: {doc}");
        assert!(doc["source_freshness"].is_object(), "{label}: {doc}");
        assert!(doc["unresolved_namesakes"].is_object(), "{label}: {doc}");
    }

    // CLI and MCP envelopes must match on every hydrated & honesty field.
    for key in [
        "index_state",
        "target",
        "resolution",
        "reads",
        "writes",
        "writers",
        "unrecorded",
        "read_count",
        "write_count",
        "writer_count",
        "shown",
        "total",
        "hidden",
        "truncated",
        "walk_incomplete",
        "honesty",
        "unresolved_namesakes",
        "unrecorded_sites",
        "tokens_used",
    ] {
        assert_eq!(
            cli_access.get(key),
            mcp_access.get(key),
            "access mismatch on key `{key}`:\ncli={cli_access}\nmcp={mcp_access}"
        );
    }

    for key in [
        "index_state",
        "target",
        "resolution",
        "writers",
        "writer_count",
        "shown",
        "total",
        "hidden",
        "truncated",
        "walk_incomplete",
        "honesty",
        "unresolved_namesakes",
        "unrecorded_sites",
        "tokens_used",
    ] {
        assert_eq!(
            cli_writers.get(key),
            mcp_writers.get(key),
            "writers mismatch on key `{key}`:\ncli={cli_writers}\nmcp={mcp_writers}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
