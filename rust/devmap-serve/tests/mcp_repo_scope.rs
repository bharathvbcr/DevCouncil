//! Repository scoping for the shared MCP process.
//!
//! Cursor runs one `devmap mcp` for every workspace tab. These tests pin the
//! class that makes that safe: per-call `repo_path`, no first-wins across
//! MCP roots, roots/list_changed re-queries without clearing, and every
//! success names the repository it answered from.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use devmap_serve::mcp::{
    handle_line, serve_streams, to_ipc_command, tool_specs, StoreSlot, ToolSet,
    ROOTS_LIST_REQUEST_ID,
};
use devmap_store::Store;
use serde_json::{json, Value};

/// Whether `text` names `path` in a spelling the platform gives it: as
/// written, or canonical. Windows canonicalises to a `\\?\` verbatim path
/// with long names where the temp dir used 8.3 short ones (`RUNNER~1`), and
/// macOS to `/private/var` for `/var`; every one is the same directory.
fn names(text: &str, path: &std::path::Path) -> bool {
    if text.contains(&path.display().to_string()) {
        return true;
    }
    let Ok(canonical) = path.canonicalize() else {
        return false;
    };
    let shown = canonical.display().to_string();
    text.contains(shown.trim_prefix(r"\\?\"))
}

/// `path` as a `file://` URI in this platform's form: `file:///C:/…` on
/// Windows. `format!("file://{}", path.display())` gives `file://C:\…` there,
/// which is not a file URI at all.
fn file_uri(path: &std::path::Path) -> String {
    let shown = path.display().to_string();
    if cfg!(windows) {
        let bare = shown.trim_prefix(r"\\?\");
        format!("file:///{}", bare.replace('\\', "/"))
    } else {
        format!("file://{shown}")
    }
}

fn scratch(name: &str) -> PathBuf {
    testdir::create(&format!("mcp-{name}"))
}

fn seed_empty_generation(store: &Store) {
    let resolution = devmap_resolve::Resolver::new().resolve_all(&[]).unwrap();
    let analysis = devmap_analyze::analyze(&[], &resolution);
    store
        .save_generation(&[], &resolution, &analysis)
        .expect("seed generation");
}

fn plant_store(root: &Path) -> PathBuf {
    let store = devmap_extract::paths::store_path(root);
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    let opened = Store::open(&store).expect("create store");
    seed_empty_generation(&opened);
    store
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

fn tool_error_text(response: &Value) -> String {
    let result = &response["result"];
    assert_eq!(result["isError"], json!(true), "{response}");
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn structured(response: &Value) -> &Value {
    &response["result"]["structuredContent"]
}

#[tokio::test]
#[cfg(unix)]
async fn raw_state_directory_aliases_are_refused_before_canonicalization() {
    let base = scratch("linked-state");
    let root = base.join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = plant_store(&root);
    let normal = Arc::new(StoreSlot::new(db.clone()));
    assert_eq!(
        call(&normal, "devmap_status", json!({})).await["result"]["isError"],
        false
    );
    drop(normal);
    let state = db.parent().unwrap().parent().unwrap();
    let outside = base.join("outside");
    std::fs::rename(state, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, state).unwrap();
    let log = outside.join("codeintel/sessions/live.jsonl");
    let before = std::fs::read(&log).ok();
    let slots = [
        StoreSlot::new(db.clone()),
        StoreSlot::resolving(Some(db), base.clone(), None),
        StoreSlot::resolving(None, base.clone(), Some(root.clone())),
        StoreSlot::resolving(None, base.clone(), None),
    ];
    for slot in slots {
        let response = call(&Arc::new(slot), "devmap_status", json!({"repo_path":root})).await;
        assert!(!tool_error_text(&response).is_empty());
        assert_eq!(std::fs::read(&log).ok(), before);
    }
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn every_tool_declares_optional_nullable_repo_path_and_omits_root() {
    for spec in tool_specs() {
        let name = spec["name"].as_str().unwrap();
        let properties = spec["inputSchema"]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{name} has no properties object"));
        let repo_path_schema = properties
            .get("repo_path")
            .unwrap_or_else(|| panic!("{name} must accept repo_path"));
        assert_eq!(
            repo_path_schema["type"],
            json!(["string", "null"]),
            "{name}: repo_path must declare type [\"string\", \"null\"]: {repo_path_schema}"
        );
        assert!(
            !properties.contains_key("root"),
            "{name} must omit root from published inputSchema for waylode-mcp parity"
        );
        let description = spec["description"].as_str().unwrap_or("");
        assert!(
            description.contains("repo_path"),
            "{name} description must mention repo_path so a host that cached an empty schema still sees the argument: {description}"
        );
        assert!(
            description.contains("repository.root"),
            "{name} description must tell callers to check repository.root: {description}"
        );
        assert!(
            description.contains("Cursor"),
            "{name} description must include the Cursor multi-tab warning: {description}"
        );
        let required = spec["inputSchema"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            !required.iter().any(|v| v.as_str() == Some("repo_path")),
            "{name}: repo_path must be optional (absent from inputSchema.required)"
        );
    }
}

#[test]
fn to_ipc_command_accepts_repo_path_and_silent_root_alias_without_forwarding_them() {
    to_ipc_command(
        "devmap_status",
        Some(&json!({"repo_path": "/tmp/some-repo"})),
    )
    .unwrap_or_else(|err| panic!("repo_path must not be an unknown argument: {err:?}"));
    to_ipc_command("devmap_status", Some(&json!({"root": "/tmp/some-repo"})))
        .unwrap_or_else(|err| panic!("legacy root alias must still be accepted: {err:?}"));
}

#[tokio::test]
async fn tools_call_with_repo_path_selects_that_store_not_the_mcp_root() {
    let via_roots = scratch("call-roots");
    let via_arg = scratch("call-arg");
    plant_store(&via_roots);
    plant_store(&via_arg);

    let slot = Arc::new(StoreSlot::resolving(None, scratch("call-cwd"), None));
    slot.set_mcp_roots(vec![via_roots.clone()]);

    let response = call(
        &slot,
        "devmap_status",
        json!({"repo_path": via_arg.display().to_string()}),
    )
    .await;
    assert_eq!(
        response["result"]["isError"],
        json!(false),
        "repo_path must open the named store: {response}"
    );
    let structured = structured(&response);
    let reported = structured["repository"]["root"]
        .as_str()
        .unwrap_or_default();
    let canonical = via_arg.canonicalize().unwrap();
    assert_eq!(
        Path::new(reported),
        canonical.as_path(),
        "answered from the repo_path store, not the MCP root: {structured}"
    );
    assert_eq!(
        structured["repository"]["resolved_from"],
        json!("repo_path"),
        "{structured}"
    );
}

#[tokio::test]
async fn invalid_repo_path_is_a_tool_error_not_a_fallback() {
    let via_roots = scratch("inv-roots");
    plant_store(&via_roots);
    let slot = Arc::new(StoreSlot::resolving(None, via_roots.clone(), None));
    slot.set_mcp_roots(vec![via_roots.clone()]);

    let missing = scratch("inv-missing");
    let _ = std::fs::remove_dir_all(&missing);
    for (label, value) in [
        ("missing directory", missing.display().to_string()),
        ("relative path", "not/absolute".to_string()),
    ] {
        let response = call(&slot, "devmap_status", json!({"repo_path": value})).await;
        let text = tool_error_text(&response);
        assert!(
            text.contains("repo_path")
                || text.to_lowercase().contains("relative")
                || text.to_lowercase().contains("invalid"),
            "{label}: must name the refused argument: {text}"
        );
        if response["result"]["isError"] != json!(true) {
            panic!("{label}: invalid repo_path must be a tool error, not a fallback: {response}");
        }
        let reported = response["result"]
            .pointer("/structuredContent/repository/root")
            .and_then(Value::as_str);
        if let Some(reported) = reported {
            let fallback = via_roots.canonicalize().unwrap();
            assert_ne!(
                Path::new(reported),
                fallback.as_path(),
                "{label}: must not answer from the MCP root: {response}"
            );
        }
    }
}

#[tokio::test]
async fn list_changed_triggers_a_new_roots_list_and_does_not_clear() {
    let first = scratch("lc-a");
    plant_store(&first);

    let slot = Arc::new(StoreSlot::resolving(None, scratch("lc-cwd"), None));
    slot.set_client_has_roots(true);
    slot.set_mcp_roots(vec![first.clone()]);
    assert!(slot.get().is_ok(), "precondition: first root opens");

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let task = tokio::spawn(serve_streams(
        Arc::clone(&slot),
        tokio::io::BufReader::new(server_read),
        server_write,
    ));

    let (client_read, mut client_write) = tokio::io::split(client);
    {
        use tokio::io::AsyncWriteExt;
        let notify = json!({
            "jsonrpc": "2.0",
            "method": "notifications/roots/list_changed"
        });
        client_write
            .write_all(format!("{notify}\n").as_bytes())
            .await
            .unwrap();
        client_write.flush().await.unwrap();
    }

    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        slot.get().is_ok(),
        "list_changed must keep the previous roots list until the new roots/list answer arrives"
    );

    {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(client_read).lines();
        let line = tokio::time::timeout(std::time::Duration::from_secs(2), lines.next_line())
            .await
            .expect("roots/list must be re-sent after list_changed")
            .unwrap()
            .expect("a frame");
        let frame: Value = serde_json::from_str(&line).expect("json");
        assert_eq!(frame["method"], json!("roots/list"), "{frame}");
        assert_ne!(frame["id"], json!(null), "roots/list is a request: {frame}");
        drop(client_write);
    }

    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task).await;
}

#[tokio::test]
async fn every_success_payload_carries_repository_root() {
    let root = scratch("attr-root");
    plant_store(&root);
    let slot = Arc::new(StoreSlot::resolving(None, root.clone(), None));
    slot.set_mcp_roots(vec![root.clone()]);

    let response = call(&slot, "devmap_status", json!({})).await;
    assert_eq!(response["result"]["isError"], json!(false), "{response}");
    let structured = structured(&response);
    let reported = structured["repository"]["root"]
        .as_str()
        .expect("repository.root is required on success");
    assert_eq!(
        Path::new(reported),
        root.canonicalize().unwrap().as_path(),
        "{structured}"
    );
    assert!(
        structured["repository"]["store"].as_str().is_some(),
        "{structured}"
    );
    let from = structured["repository"]["resolved_from"]
        .as_str()
        .unwrap_or_default();
    assert!(
        matches!(from, "repo_path" | "mcp_roots" | "cwd" | "db"),
        "resolved_from must be a known source: {from}"
    );
}

#[tokio::test]
async fn tool_success_schema_enforces_repository() {
    let root = scratch("schema-root");
    plant_store(&root);
    let slot = Arc::new(StoreSlot::resolving(None, root.clone(), None));
    let response = call(&slot, "devmap_status", json!({})).await;
    let structured = structured(&response);
    assert!(
        devmap_serve::mcp::structured_content_violation("devmap_status", structured).is_none(),
        "{:?}",
        devmap_serve::mcp::structured_content_violation("devmap_status", structured)
    );
    for spec in tool_specs() {
        let name = spec["name"].as_str().unwrap();
        let required = spec["outputSchema"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            required.iter().any(|v| v.as_str() == Some("repository")),
            "{name} outputSchema must require repository"
        );
    }
}

#[tokio::test]
async fn cwd_store_and_different_mcp_root_without_repo_path_is_refused() {
    let via_roots = scratch("cwd-roots");
    let via_cwd = scratch("cwd-named");
    plant_store(&via_roots);
    plant_store(&via_cwd);
    let slot = Arc::new(StoreSlot::resolving(None, via_cwd.clone(), None));
    slot.set_mcp_roots(vec![via_roots.clone()]);

    let response = call(&slot, "devmap_status", json!({})).await;
    let text = tool_error_text(&response);
    assert!(
        names(&text, &via_roots) && names(&text, &via_cwd),
        "must name both the MCP root and the cwd/--root repository: {text}"
    );

    let via_arg = call(
        &slot,
        "devmap_status",
        json!({"repo_path": via_cwd.display().to_string()}),
    )
    .await;
    assert_eq!(via_arg["result"]["isError"], json!(false), "{via_arg}");
    let reported = structured(&via_arg)["repository"]["root"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        Path::new(reported),
        via_cwd.canonicalize().unwrap().as_path(),
        "repo_path must still select the named store: {via_arg}"
    );
}

#[tokio::test]
async fn initialize_advertises_tools_list_changed() {
    let slot = Arc::new(StoreSlot::resolving(None, scratch("init-cwd"), None));
    let response = handle_line(
        &slot,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "scope-test", "version": "0"}
            }
        })
        .to_string(),
    )
    .await
    .expect("initialize returns a result");
    assert_eq!(
        response["result"]["capabilities"]["tools"]["listChanged"],
        json!(true),
        "hosts cache tools/list; listChanged must be true so a schema change can invalidate that cache: {response}"
    );
}

#[tokio::test]
async fn initialized_emits_tools_list_changed_so_hosts_refetch_schemas() {
    let slot = Arc::new(StoreSlot::resolving(None, scratch("notify-cwd"), None));
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let task = tokio::spawn(serve_streams(
        Arc::clone(&slot),
        tokio::io::BufReader::new(server_read),
        server_write,
    ));

    let (client_read, mut client_write) = tokio::io::split(client);
    {
        use tokio::io::AsyncWriteExt;
        let notify = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        client_write
            .write_all(format!("{notify}\n").as_bytes())
            .await
            .unwrap();
        client_write.flush().await.unwrap();
    }

    {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(client_read).lines();
        let line = tokio::time::timeout(std::time::Duration::from_secs(2), lines.next_line())
            .await
            .expect("tools/list_changed must be sent after initialized")
            .unwrap()
            .expect("a frame");
        let frame: Value = serde_json::from_str(&line).expect("json");
        assert_eq!(
            frame["method"],
            json!("notifications/tools/list_changed"),
            "stale host schema caches only invalidate on this notification: {frame}"
        );
        assert!(
            frame.get("id").is_none() || frame["id"].is_null(),
            "list_changed is a notification: {frame}"
        );
        drop(client_write);
    }

    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task).await;
}

#[tokio::test]
async fn preview_without_repo_path_and_two_candidate_roots_is_refused() {
    let a = scratch("prev-a");
    let b = scratch("prev-b");
    plant_store(&a);
    plant_store(&b);
    let slot =
        Arc::new(StoreSlot::resolving(None, scratch("prev-cwd"), None).with_tool_set(ToolSet::All));
    slot.set_mcp_roots(vec![a.clone(), b.clone()]);

    let response = call(
        &slot,
        "devmap_preview",
        json!({"file": "a.py", "content": "def x():\n    return 1\n"}),
    )
    .await;
    let text = tool_error_text(&response);
    assert!(
        names(&text, &a) && names(&text, &b),
        "preview must name both candidate roots, not judge the first: {text}"
    );
}

#[tokio::test]
async fn unresolved_slot_does_not_write_a_session_log_under_cwd() {
    let cwd = scratch("log-cwd");
    let slot = Arc::new(StoreSlot::resolving(None, cwd.clone(), None));
    let _ = call(&slot, "devmap_status", json!({})).await;
    let stray = devmap_extract::paths::store_path(&cwd)
        .parent()
        .unwrap()
        .join("sessions")
        .join("live.jsonl");
    assert!(
        !stray.exists(),
        "session log must not be created from an unresolved slot at {}",
        stray.display()
    );
}

/// MCP with no `--root` and a non-repository cwd ($HOME / temp) must refuse
/// with the `repo_path` fix named, and must not create `.devmap` state there.
#[tokio::test]
async fn unsafe_cwd_without_repo_path_refuses_and_creates_no_state() {
    let cwd = std::env::temp_dir();
    let marker = cwd.join(format!(
        ".devmap-mcp-refuse-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    // Preflight: the temp dir itself is the banned cwd; we only assert that
    // DevMap does not create its store/session tree under it for this call.
    let store_before = devmap_extract::paths::store_path(&cwd);
    let parent_before = store_before.parent().map(|p| p.exists()).unwrap_or(false);

    let slot = Arc::new(StoreSlot::resolving(None, cwd.clone(), None));
    let response = call(&slot, "devmap_status", json!({})).await;
    let text = tool_error_text(&response);
    assert!(
        text.contains("repo_path")
            || text.contains("--root")
            || text.contains("temp directory")
            || text.contains("$HOME"),
        "refusal must name the fix: {text}"
    );
    assert!(!marker.exists(), "test probe must not exist (sanity)");
    if !parent_before {
        assert!(
            !store_before.exists(),
            "must not create a store under the temp cwd: {}",
            store_before.display()
        );
        let sessions = store_before
            .parent()
            .unwrap()
            .join("sessions")
            .join("live.jsonl");
        assert!(
            !sessions.exists(),
            "must not create a session log under the temp cwd: {}",
            sessions.display()
        );
    }
}

#[test]
fn opening_an_older_schema_does_not_change_the_file_and_reports_rebuild_required() {
    let root = scratch("schema-old");
    let db = plant_store(&root);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("PRAGMA user_version = 11", []).unwrap();
    }
    let before = std::fs::read(&db).unwrap();
    let typed = match Store::open_read_only(&db) {
        Ok(_) => panic!("schema-behind must refuse"),
        Err(err) => err,
    };
    assert!(
        Store::is_unsupported_schema(&typed),
        "open_read_only must expose a typed unsupported-schema error: {typed}"
    );
    let slot = StoreSlot::new(&db);
    let err = match slot.get() {
        Ok(_) => panic!("schema-behind must not open"),
        Err(err) => err,
    };
    assert!(
        err.contains("rebuild_required"),
        "open_mcp_store must classify by typed error: {err}"
    );
    let after = std::fs::read(&db).unwrap();
    assert_eq!(
        before, after,
        "a read-only MCP open must never migrate the store"
    );
}

#[tokio::test]
async fn two_spellings_of_one_case_insensitive_path_open_one_canonical_root() {
    let root = scratch("CaseRoot");
    plant_store(&root);
    let parent = root.parent().unwrap();
    let name = root.file_name().unwrap().to_str().unwrap();
    let flipped: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect();
    let alt = parent.join(&flipped);
    if !alt.exists() {
        return;
    }
    let slot = Arc::new(StoreSlot::resolving(None, scratch("case-cwd"), None));
    let first = call(
        &slot,
        "devmap_status",
        json!({"repo_path": root.display().to_string()}),
    )
    .await;
    let second = call(
        &slot,
        "devmap_status",
        json!({"repo_path": alt.display().to_string()}),
    )
    .await;
    assert_eq!(first["result"]["isError"], json!(false), "{first}");
    assert_eq!(second["result"]["isError"], json!(false), "{second}");
    assert_eq!(
        structured(&first)["repository"]["root"],
        structured(&second)["repository"]["root"],
        "canonical repository.root must match across spellings"
    );
}

#[cfg(not(windows))]
#[tokio::test]
async fn windows_file_uri_is_rejected_not_reinterpreted() {
    let unix = scratch("uri-unix");
    plant_store(&unix);
    let slot = Arc::new(StoreSlot::resolving(None, unix.clone(), None));
    let response = json!({
        "jsonrpc": "2.0",
        "id": ROOTS_LIST_REQUEST_ID,
        "result": {
            "roots": [{"uri": "file:///C:/Users/nobody/project"}]
        }
    });
    assert!(handle_line(&slot, &response.to_string()).await.is_none());
    let err = match slot.get() {
        Ok(_) => panic!("a Windows file URI is not a unix root"),
        Err(err) => err,
    };
    assert!(
        !err.contains("/C:/Users/nobody"),
        "file:///C:/ must not become /C:/…: {err}"
    );
}

#[tokio::test]
async fn status_reports_candidate_roots_when_more_than_one_store_exists() {
    let a = scratch("cand-a");
    let b = scratch("cand-b");
    plant_store(&a);
    plant_store(&b);
    let slot = Arc::new(StoreSlot::resolving(None, scratch("cand-cwd"), None));
    slot.set_mcp_roots(vec![a.clone(), b.clone()]);
    let response = call(
        &slot,
        "devmap_status",
        json!({"repo_path": a.display().to_string()}),
    )
    .await;
    assert_eq!(response["result"]["isError"], json!(false), "{response}");
    let structured = structured(&response);
    assert_eq!(structured["ambiguous"], json!(false), "{structured}");
    assert_eq!(
        structured["repository"]["resolved_from"],
        json!("repo_path"),
        "{structured}"
    );
    let candidates = structured["candidate_roots"]
        .as_array()
        .expect("candidate_roots");
    assert!(candidates.len() >= 2, "{structured}");
}

#[tokio::test]
async fn mixed_calls_cannot_first_wins_across_cwd_and_mcp_root() {
    let via_roots = scratch("stress-roots");
    let via_cwd = scratch("stress-cwd");
    plant_store(&via_roots);
    plant_store(&via_cwd);
    let slot = Arc::new(StoreSlot::resolving(None, via_cwd.clone(), None));
    slot.set_mcp_roots(vec![via_roots.clone()]);
    let roots = via_roots.canonicalize().unwrap();
    let cwd = via_cwd.canonicalize().unwrap();

    for i in 0..64 {
        match i % 6 {
            0 => {
                let text = tool_error_text(&call(&slot, "devmap_status", json!({})).await);
                assert!(
                    names(&text, &via_roots) && names(&text, &via_cwd),
                    "iteration {i}: empty args must stay ambiguous: {text}"
                );
            }
            1 => {
                let response = call(
                    &slot,
                    "devmap_status",
                    json!({"repo_path": via_cwd.display().to_string()}),
                )
                .await;
                assert_eq!(response["result"]["isError"], json!(false), "{response}");
                assert_eq!(
                    Path::new(
                        structured(&response)["repository"]["root"]
                            .as_str()
                            .unwrap_or_default()
                    ),
                    cwd.as_path()
                );
            }
            2 => {
                let response = call(
                    &slot,
                    "devmap_status",
                    json!({"root": via_roots.display().to_string()}),
                )
                .await;
                assert_eq!(response["result"]["isError"], json!(false), "{response}");
                assert_eq!(
                    Path::new(
                        structured(&response)["repository"]["root"]
                            .as_str()
                            .unwrap_or_default()
                    ),
                    roots.as_path()
                );
            }
            3 => {
                let text = tool_error_text(
                    &call(
                        &slot,
                        "devmap_status",
                        json!({"repo_path": "relative/repo"}),
                    )
                    .await,
                );
                assert!(
                    text.to_lowercase().contains("relative") || text.contains("repo_path"),
                    "iteration {i}: {text}"
                );
            }
            4 => {
                let text = tool_error_text(
                    &call(
                        &slot,
                        "devmap_status",
                        json!({
                            "repo_path": via_cwd.display().to_string(),
                            "root": via_roots.display().to_string()
                        }),
                    )
                    .await,
                );
                assert!(
                    text.contains("differ") || text.contains("repo_path"),
                    "iteration {i}: disagreeing aliases must not pick one: {text}"
                );
            }
            _ => {
                let text =
                    tool_error_text(&call(&slot, "devmap_status", json!({"repo_path": ""})).await);
                assert!(
                    text.contains("empty") || text.contains("repo_path"),
                    "iteration {i}: {text}"
                );
            }
        }
    }
}

#[tokio::test]
async fn explicit_root_pin_resolves_despite_ambiguous_mcp_roots() {
    // Plan B: `--root A` with MCP roots `[A, B]` must resolve A as `resolved_from: "root"`,
    // not refuse as ambiguous (the current cwd-folding behaviour).
    let pinned = scratch("pin-a");
    let other = scratch("pin-b");
    plant_store(&pinned);
    plant_store(&other);

    let slot = Arc::new(StoreSlot::resolving(
        None,
        scratch("pin-cwd"),
        Some(pinned.clone()),
    ));
    slot.set_mcp_roots(vec![pinned.clone(), other.clone()]);

    let response = call(&slot, "devmap_status", json!({})).await;
    assert_eq!(
        response["result"]["isError"],
        json!(false),
        "explicit --root must pin through multi-root ambiguity: {response}"
    );
    let structured = structured(&response);
    let reported = structured["repository"]["root"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        Path::new(reported),
        pinned.canonicalize().unwrap().as_path(),
        "answered from the pin, not first-wins: {structured}"
    );
    assert_eq!(
        structured["repository"]["resolved_from"],
        json!("root"),
        "{structured}"
    );
    let candidates = structured["candidate_roots"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        candidates.len() >= 2,
        "candidate_roots must still name the other MCP roots: {structured}"
    );
}

#[tokio::test]
async fn repo_path_against_a_foreign_root_pin_is_a_tool_error_naming_both() {
    let pinned = scratch("pin-match-a");
    let foreign = scratch("pin-match-b");
    plant_store(&pinned);
    plant_store(&foreign);

    let slot = Arc::new(StoreSlot::resolving(
        None,
        scratch("pin-match-cwd"),
        Some(pinned.clone()),
    ));
    slot.set_mcp_roots(vec![pinned.clone(), foreign.clone()]);

    let response = call(
        &slot,
        "devmap_status",
        json!({"repo_path": foreign.display().to_string()}),
    )
    .await;
    let text = tool_error_text(&response);
    assert!(
        names(&text, &pinned)
            || text.contains(&pinned.canonicalize().unwrap().display().to_string()),
        "error must name the --root pin: {text}"
    );
    assert!(
        names(&text, &foreign)
            || text.contains(&foreign.canonicalize().unwrap().display().to_string()),
        "error must name the refused repo_path: {text}"
    );
}

#[tokio::test]
async fn late_devmap_roots_reply_is_ignored_after_a_newer_seq() {
    let newer = scratch("seq-newer");
    let older = scratch("seq-older");
    plant_store(&newer);
    plant_store(&older);
    let slot = Arc::new(StoreSlot::resolving(None, scratch("seq-cwd"), None));

    let apply_newer = json!({
        "jsonrpc": "2.0",
        "id": "devmap-roots-2",
        "result": {
            "roots": [{"uri": file_uri(&newer)}]
        }
    });
    assert!(
        handle_line(&slot, &apply_newer.to_string()).await.is_none(),
        "roots/list response is not a request"
    );

    let apply_older = json!({
        "jsonrpc": "2.0",
        "id": "devmap-roots-1",
        "result": {
            "roots": [{"uri": file_uri(&older)}]
        }
    });
    assert!(handle_line(&slot, &apply_older.to_string()).await.is_none());

    let candidates = slot.candidate_roots();
    let newer_canon = newer.canonicalize().unwrap();
    let older_canon = older.canonicalize().unwrap();
    assert!(
        candidates.iter().any(|root| root == &newer_canon),
        "seq-2 roots must remain: {candidates:?}"
    );
    assert!(
        !candidates.iter().any(|root| root == &older_canon),
        "late seq-1 must not overwrite seq-2: {candidates:?}"
    );
}

#[tokio::test]
async fn roots_list_error_keeps_the_previous_good_list() {
    let first = scratch("err-keep");
    plant_store(&first);
    let slot = Arc::new(StoreSlot::resolving(None, scratch("err-cwd"), None));
    slot.set_mcp_roots(vec![first.clone()]);
    assert!(slot.get().is_ok(), "precondition: good list opens");

    let err_reply = json!({
        "jsonrpc": "2.0",
        "id": "devmap-roots-3",
        "error": {"code": -32603, "message": "roots unavailable"}
    });
    assert!(handle_line(&slot, &err_reply.to_string()).await.is_none());

    assert!(
        slot.get().is_ok(),
        "an error reply must keep the last good roots list, not collapse it to empty"
    );
    let candidates = slot.candidate_roots();
    assert!(
        candidates
            .iter()
            .any(|root| root == &first.canonicalize().unwrap()),
        "previous good root must survive: {candidates:?}"
    );
}

#[test]
fn parse_roots_list_caps_at_max_and_reports_overflow() {
    let roots: Vec<Value> = (0..200)
        // In the host's own spelling: a Windows server refuses a drive-less
        // `file:///tmp/...` as a unix path, which left nothing to cap.
        .map(|i| json!({"uri": file_uri(&std::env::temp_dir().join(format!("devmap-overflow-{i}")))}))
        .collect();
    let (paths, _skipped, overflow) =
        devmap_serve::mcp::parse_roots_list_result(&json!({"roots": roots}));
    assert_eq!(
        paths.len(),
        devmap_serve::root_resolve::MAX_ROOTS,
        "parse must cap at MAX_ROOTS"
    );
    assert_eq!(overflow, 200 - devmap_serve::root_resolve::MAX_ROOTS);
}

/// The same rule from the other side: a Windows server does not resolve a
/// drive-less unix path against its current drive.
#[cfg(windows)]
#[tokio::test]
async fn unix_file_uri_is_rejected_not_reinterpreted_on_windows() {
    let native = scratch("uri-native");
    plant_store(&native);
    let slot = Arc::new(StoreSlot::resolving(None, native.clone(), None));
    let response = json!({
        "jsonrpc": "2.0",
        "id": ROOTS_LIST_REQUEST_ID,
        "result": {
            "roots": [{"uri": "file:///Users/nobody/project"}]
        }
    });
    assert!(handle_line(&slot, &response.to_string()).await.is_none());
    assert!(
        !slot
            .candidate_roots()
            .iter()
            .any(|root| root.to_string_lossy().contains("nobody")),
        "a unix URI must not become a root on Windows"
    );
}

fn wire_registered_worktree(main: &Path, name: &str, wt: &Path) {
    let wt_gitdir = main.join(".git").join("worktrees").join(name);
    std::fs::create_dir_all(&wt_gitdir).unwrap();
    std::fs::write(main.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(wt).unwrap();
    std::fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();
    std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        wt_gitdir.join("gitdir"),
        format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
}

#[tokio::test]
async fn explicit_root_pin_accepts_registered_worktrees_and_rejects_gitlink_forgery() {
    let base = scratch("pin-wt-family");
    let main = base.join("main");
    let wt = base.join("wt-lane");
    let forged = base.join("forged-lane");

    wire_registered_worktree(&main, "wt-lane", &wt);
    plant_store(&main);
    plant_store(&wt);

    std::fs::create_dir_all(&forged).unwrap();
    std::fs::write(
        forged.join(".git"),
        format!(
            "gitdir: {}\n",
            main.join(".git/worktrees/wt-lane").display()
        ),
    )
    .unwrap();
    plant_store(&forged);

    let slot = Arc::new(StoreSlot::resolving(None, main.clone(), Some(main.clone())));

    let ok = call(
        &slot,
        "devmap_status",
        json!({"repo_path": wt.display().to_string()}),
    )
    .await;
    assert_eq!(
        ok["result"]["isError"],
        json!(false),
        "a bidirectionally registered worktree of --root must be served: {ok}"
    );
    assert_eq!(
        Path::new(structured(&ok)["repository"]["root"].as_str().unwrap()),
        wt.canonicalize().unwrap().as_path()
    );

    let bad = call(
        &slot,
        "devmap_status",
        json!({"repo_path": forged.display().to_string()}),
    )
    .await;
    let err = tool_error_text(&bad);
    assert!(
        names(&err, &forged) && names(&err, &main),
        "forged gitlink must be refused against --root pin: {err}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn unindexed_worktree_in_mcp_roots_or_cwd_never_silently_leaks_anchor_store() {
    let base = scratch("f3a-leak-guard");
    let anchor = base.join("anchor");
    let sibling_wt = base.join("wt-unindexed");
    let nested_wt = anchor.join(".claude").join("worktrees").join("lane");
    let anchor_subdir = anchor.join("packages").join("ui");

    wire_registered_worktree(&anchor, "wt-unindexed", &sibling_wt);
    wire_registered_worktree(&anchor, "lane", &nested_wt);
    std::fs::create_dir_all(&anchor_subdir).unwrap();
    plant_store(&anchor);

    // 1. mcp_roots = [anchor, unindexed_wt] with the cwd at the anchor: the one
    //    indexed root is served (an extra root is not an ambiguity), and the
    //    answer names the anchor.
    let multi_slot = Arc::new(StoreSlot::resolving(None, anchor.clone(), None));
    multi_slot.set_mcp_roots(vec![anchor.clone(), sibling_wt.clone()]);
    let multi_ok = call(&multi_slot, "devmap_status", json!({})).await;
    assert_eq!(multi_ok["result"]["isError"], json!(false), "{multi_ok}");
    assert_eq!(
        Path::new(
            structured(&multi_ok)["repository"]["root"]
                .as_str()
                .unwrap()
        ),
        anchor.canonicalize().unwrap().as_path()
    );

    // 2. Critique 2b: mcp_roots = [anchor], client_cwd = sibling_wt (no store) must refuse.
    let cwd_wt_slot = Arc::new(StoreSlot::resolving(None, sibling_wt.clone(), None));
    cwd_wt_slot.set_mcp_roots(vec![anchor.clone()]);
    let cwd_err = tool_error_text(&call(&cwd_wt_slot, "devmap_status", json!({})).await);
    assert!(
        names(&cwd_err, &anchor) && names(&cwd_err, &sibling_wt),
        "must refuse leaking anchor store to unindexed sibling worktree cwd: {cwd_err}"
    );

    // 3. Critique 2b nested: mcp_roots = [anchor], client_cwd = <anchor>/.claude/worktrees/lane must refuse.
    let nested_slot = Arc::new(StoreSlot::resolving(None, nested_wt.clone(), None));
    nested_slot.set_mcp_roots(vec![anchor.clone()]);
    let nested_err = tool_error_text(&call(&nested_slot, "devmap_status", json!({})).await);
    assert!(
        names(&nested_err, &anchor) && names(&nested_err, &nested_wt),
        "must refuse leaking anchor store to nested unindexed worktree cwd: {nested_err}"
    );

    // 4. Normal subdirectory inside anchor (same worktree) must still succeed!
    let subdir_slot = Arc::new(StoreSlot::resolving(None, anchor_subdir.clone(), None));
    subdir_slot.set_mcp_roots(vec![anchor.clone(), anchor_subdir.clone()]);
    let subdir_ok = call(&subdir_slot, "devmap_status", json!({})).await;
    assert_eq!(
        subdir_ok["result"]["isError"],
        json!(false),
        "normal monorepo subdirectory of anchor must resolve cleanly: {subdir_ok}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn stacked_worktree_lease_answers_mcp_with_delta_overlay_and_fails_closed_on_corrupt_lease() {
    let base = scratch("stacked-mcp-lease");
    let anchor = base.join("anchor");
    let stacked_wt = base.join("wt-stacked");
    // A real repository: the donor must be a built, committed, clean checkout.
    std::fs::create_dir_all(&anchor).unwrap();
    std::fs::write(anchor.join("lib.rs"), "pub fn base_only() -> i32 { 1 }\n").unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&anchor, &["init", "-q", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "base"]);
    git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            stacked_wt.to_str().unwrap(),
        ],
    );
    let head = git(&anchor, &["rev-parse", "HEAD"]);

    // Build a committed generation in anchor's store so publish_base_snapshot can snapshot it.
    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        let anchor_canon = anchor.canonicalize().unwrap();
        store.bind_repo_root(&anchor_canon).unwrap();
        let exts = vec![devmap_extract::extract_file(
            "lib.rs",
            "pub fn base_only() -> i32 { 1 }\n",
        )];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
    }

    devmap_query::stacked::provision_stacked_worktree(&anchor, &stacked_wt).unwrap();
    assert!(
        !devmap_extract::paths::store_path(&stacked_wt).exists(),
        "stacked worktree must not create local devmap.sqlite"
    );

    // Edit stacked_wt/lib.rs and sync delta via real Tree-sitter!
    std::fs::write(
        stacked_wt.join("lib.rs"),
        "pub fn stacked_delta_fn() -> i32 { 42 }\n",
    )
    .unwrap();
    {
        let mut s = devmap_query::stacked::StackedStore::open(&stacked_wt).unwrap();
        s.sync_file_from_disk("lib.rs").unwrap();
    }

    let slot = Arc::new(
        StoreSlot::resolving(None, stacked_wt.clone(), Some(anchor.clone()))
            .with_tool_set(ToolSet::All),
    );
    let status = call(
        &slot,
        "devmap_status",
        json!({"repo_path": stacked_wt.display().to_string()}),
    )
    .await;
    assert_eq!(status["result"]["isError"], json!(false), "{status}");
    assert_eq!(
        Path::new(
            structured(&status)["repository"]["root"]
                .as_str()
                .unwrap_or_default()
        ),
        stacked_wt.canonicalize().unwrap().as_path()
    );
    assert_eq!(structured(&status)["stacked"]["dirty_files"], json!(1));

    let search_new = call(
        &slot,
        "devmap_search",
        json!({"repo_path": stacked_wt.display().to_string(), "query": "stacked_delta_fn"}),
    )
    .await;
    assert_eq!(
        search_new["result"]["isError"],
        json!(false),
        "{search_new}"
    );
    assert_eq!(structured(&search_new)["shown"], json!(1), "{search_new}");

    let search_tombstoned = call(
        &slot,
        "devmap_search",
        json!({"repo_path": stacked_wt.display().to_string(), "query": "base_only"}),
    )
    .await;
    assert_eq!(
        structured(&search_tombstoned)["shown"],
        json!(0),
        "base_only was removed in delta edit and must be masked: {search_tombstoned}"
    );

    // Every non-status answer on a dirty lane says it is read from the base plus a
    // delta, on the lane's own repository, not silently as if it were complete.
    let skeleton = call(
        &slot,
        "devmap_skeleton",
        json!({"repo_path": stacked_wt.display().to_string(), "file": "lib.rs"}),
    )
    .await;
    assert_eq!(skeleton["result"]["isError"], json!(false), "{skeleton}");
    assert_eq!(
        Path::new(
            structured(&skeleton)["repository"]["root"]
                .as_str()
                .unwrap_or_default()
        ),
        stacked_wt.canonicalize().unwrap().as_path()
    );
    let incomplete = structured(&skeleton)["walk_incomplete"]
        .as_str()
        .unwrap_or_default();
    assert!(
        incomplete.contains("stacked worktree delta"),
        "a skeleton answered from a stacked base must carry the delta note: {skeleton}"
    );

    // The merged search keeps the base's own total and carries the note too.
    assert!(
        structured(&search_new)["total"].as_u64().unwrap_or(0) >= 1,
        "{search_new}"
    );

    // Corrupting stack_lease.json must fail closed instead of falling back!
    let lease_path = devmap_extract::paths::stack_lease_path(&stacked_wt);
    let lease_bytes = std::fs::read(&lease_path).unwrap();
    std::fs::write(&lease_path, b"{not valid json").unwrap();
    let corrupt_err = tool_error_text(
        &call(
            &slot,
            "devmap_status",
            json!({"repo_path": stacked_wt.display().to_string()}),
        )
        .await,
    );
    assert!(
        corrupt_err.contains("corrupt") || corrupt_err.contains("stack_lease.json"),
        "corrupt stack_lease.json must fail closed: {corrupt_err}"
    );

    // A store beside a valid lease (an interrupted materialize): a read refuses
    // with the recovery command and deletes nothing.
    std::fs::write(&lease_path, &lease_bytes).unwrap();
    std::fs::copy(&anchor_db, devmap_extract::paths::store_path(&stacked_wt)).unwrap();
    let stale_err = tool_error_text(
        &call(
            &slot,
            "devmap_status",
            json!({"repo_path": stacked_wt.display().to_string()}),
        )
        .await,
    );
    assert!(
        stale_err.contains("devmap seed --sync-delta"),
        "{stale_err}"
    );
    assert!(
        lease_path.is_file(),
        "an MCP read must not delete lane state"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// A committed, indexed donor and a provisioned stacked lane, no delta.
fn provisioned_stacked_lane(tag: &str) -> (PathBuf, PathBuf) {
    let base = scratch(tag);
    let anchor = base.join("anchor");
    let lane = base.join("wt-stacked");
    std::fs::create_dir_all(&anchor).unwrap();
    std::fs::write(anchor.join("lib.rs"), "pub fn base_only() -> i32 { 1 }\n").unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&anchor, &["init", "-q", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "base"]);
    git(
        &anchor,
        &["worktree", "add", "-q", "--detach", lane.to_str().unwrap()],
    );
    let head = git(&anchor, &["rev-parse", "HEAD"]);
    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    let store = devmap_store::Store::open(&anchor_db).unwrap();
    store
        .bind_repo_root(&anchor.canonicalize().unwrap())
        .unwrap();
    let exts = vec![devmap_extract::extract_file(
        "lib.rs",
        "pub fn base_only() -> i32 { 1 }\n",
    )];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&exts);
    let res = resolver.resolve_all(&exts).unwrap();
    let analysis = devmap_analyze::analyze(&exts, &res);
    store
        .save_generation_with_metadata(
            &exts,
            &res,
            &analysis,
            devmap_store::GenerationWriteOpts::default(),
            &head,
        )
        .unwrap();
    drop(store);
    devmap_query::stacked::provision_stacked_worktree(&anchor, &lane).unwrap();
    (base, lane)
}

/// A lease whose generation, `HEAD` or donor root disagrees with the base it
/// admitted must make every MCP call over the lane an error naming the field,
/// never an answer (and never a status that reports the lease's generation).
#[tokio::test]
async fn a_lease_that_disagrees_with_its_base_is_an_mcp_error_naming_the_field() {
    let (base, lane) = provisioned_stacked_lane("stacked-mcp-lease-claims");
    let lease_path = devmap_extract::paths::stack_lease_path(&lane);
    let honest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&lease_path).unwrap()).unwrap();
    let cases = [
        (
            "generation_id",
            json!(honest["generation_id"].as_u64().unwrap() + 41),
        ),
        (
            "head_sha",
            json!("0123456789abcdef0123456789abcdef01234567"),
        ),
        ("source_repo_root", json!("/nonexistent/some/other/repo")),
        (
            "source_repo_root",
            json!(lane.canonicalize().unwrap().to_string_lossy()),
        ),
    ];
    let mut unguarded = Vec::new();
    for (field, forged) in cases {
        let mut tampered = honest.clone();
        tampered[field] = forged.clone();
        std::fs::write(&lease_path, serde_json::to_vec_pretty(&tampered).unwrap()).unwrap();
        let slot = Arc::new(StoreSlot::resolving(None, lane.clone(), None));
        for (tool, args) in [
            (
                "devmap_status",
                json!({"repo_path": lane.display().to_string()}),
            ),
            (
                "devmap_search",
                json!({"repo_path": lane.display().to_string(), "query": "base_only"}),
            ),
        ] {
            let response = call(&slot, tool, args).await;
            if response["result"]["isError"] != json!(true) {
                unguarded.push(format!(
                    "{tool} answered over a lease with {field} = {forged}"
                ));
            } else if !tool_error_text(&response).contains(&format!("lease {field}")) {
                unguarded.push(format!("{tool} did not name {field}: {response}"));
            }
        }
    }
    assert!(
        unguarded.is_empty(),
        "lease claims that were not refused: {unguarded:#?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn extra_non_git_mcp_root_does_not_block_the_indexed_root() {
    let base = scratch("extra-root");
    let indexed = base.join("indexed");
    let plain = base.join("plain-dir");
    std::fs::create_dir_all(&plain).unwrap();
    plant_store(&indexed);
    let slot = Arc::new(StoreSlot::resolving(None, indexed.clone(), None));
    slot.set_mcp_roots(vec![indexed.clone(), plain.clone()]);
    let ok = call(&slot, "devmap_status", json!({})).await;
    assert_eq!(ok["result"]["isError"], json!(false), "{ok}");
    assert_eq!(
        Path::new(structured(&ok)["repository"]["root"].as_str().unwrap()),
        indexed.canonicalize().unwrap().as_path()
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn corrupt_lease_in_another_root_does_not_block_resolution() {
    let base = scratch("corrupt-lease-other-root");
    let indexed = base.join("indexed");
    let broken = base.join("broken-lane");
    plant_store(&indexed);
    let lease = devmap_extract::paths::stack_lease_path(&broken);
    std::fs::create_dir_all(lease.parent().unwrap()).unwrap();
    std::fs::write(&lease, "{corrupt").unwrap();
    let slot = Arc::new(StoreSlot::resolving(None, indexed.clone(), None));
    slot.set_mcp_roots(vec![indexed.clone(), broken.clone()]);
    let ok = call(&slot, "devmap_status", json!({})).await;
    assert_eq!(ok["result"]["isError"], json!(false), "{ok}");
    assert_eq!(
        Path::new(structured(&ok)["repository"]["root"].as_str().unwrap()),
        indexed.canonicalize().unwrap().as_path()
    );
    // Naming the corrupt lease explicitly still fails closed.
    let explicit = call(
        &slot,
        "devmap_status",
        json!({"repo_path": broken.display().to_string()}),
    )
    .await;
    assert!(tool_error_text(&explicit).contains("corrupt"), "{explicit}");
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn nested_unregistered_repo_cwd_is_served_from_the_root() {
    let base = scratch("nested-repo-cwd");
    let indexed = base.join("indexed");
    let nested = indexed.join("vendor").join("dep");
    std::fs::create_dir_all(&nested).unwrap();
    plant_store(&indexed);
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&nested)
        .output()
        .unwrap();
    assert!(init.status.success());
    let slot = Arc::new(StoreSlot::resolving(None, nested.clone(), None));
    slot.set_mcp_roots(vec![indexed.clone()]);
    let ok = call(&slot, "devmap_status", json!({})).await;
    assert_eq!(ok["result"]["isError"], json!(false), "{ok}");
    assert_eq!(
        Path::new(structured(&ok)["repository"]["root"].as_str().unwrap()),
        indexed.canonicalize().unwrap().as_path()
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[tokio::test]
async fn the_same_repo_cwd_refusal_holds_via_symlink_dotdot_and_case() {
    let base = scratch("cwd-refusal-spellings");
    let anchor = base.join("anchor");
    let sibling = base.join("wt-unindexed");
    wire_registered_worktree(&anchor, "wt-unindexed", &sibling);
    plant_store(&anchor);

    let link = base.join("link-to-sibling");
    std::os::unix::fs::symlink(&sibling, &link).unwrap();
    let dotdot = base.join("anchor").join("..").join("wt-unindexed");
    let mut spellings = vec![("symlink", link), ("dotdot", dotdot)];
    // On a case-insensitive filesystem (APFS default) another case names the
    // same directory; on a case-sensitive one it does not exist and is skipped.
    let upper = base.join("WT-UNINDEXED");
    if upper.is_dir() {
        spellings.push(("case", upper));
    }
    for (label, cwd) in spellings {
        let slot = Arc::new(StoreSlot::resolving(None, cwd.clone(), None));
        slot.set_mcp_roots(vec![anchor.clone()]);
        let response = call(&slot, "devmap_status", json!({})).await;
        assert_eq!(
            response["result"]["isError"],
            json!(true),
            "{label}: a cwd in another registered worktree of the same repo must be refused: {response}"
        );
        let text = tool_error_text(&response);
        assert!(names(&text, &anchor), "{label}: {text}");
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// The slot caches a `Store` per path and re-checks only the file's identity,
/// so an in-place `devmap build` (same inode) never evicts it. The cached
/// connection must therefore follow the writer: an `?immutable=1` open of a
/// quiescent WAL store answers from the generation it first read.
#[cfg(unix)]
#[test]
fn a_cached_store_follows_a_build_that_writes_in_place() {
    use std::os::unix::fs::MetadataExt;
    let root = scratch("in-place-rebuild");
    let db = plant_store(&root);
    let inode = std::fs::metadata(&db).unwrap().ino();
    let slot = StoreSlot::new(&db);
    let first = slot.get().expect("open through the MCP slot");
    assert!(first.get_pending_paths().unwrap().is_empty());

    let writer = Store::open(&db).expect("writer attaches in place");
    writer
        .enqueue_pending_paths(&["src/written_after_the_slot_opened.rs".into()])
        .unwrap();
    drop(writer);
    assert_eq!(std::fs::metadata(&db).unwrap().ino(), inode);

    let again = slot.get().expect("cache hit on an unchanged inode");
    assert!(
        Arc::ptr_eq(&first, &again),
        "precondition: the same inode is a cache hit, not a reopen"
    );
    assert_eq!(
        again.get_pending_paths().unwrap(),
        vec!["src/written_after_the_slot_opened.rs".to_string()],
        "the cached store must see what an in-place build committed"
    );
}

/// Every regular file under `dir`: relative path, length, mtime and bytes.
fn state_snapshot(
    dir: &Path,
) -> std::collections::BTreeMap<PathBuf, (u64, std::time::SystemTime, Vec<u8>)> {
    let mut out = std::collections::BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                pending.push(path);
            } else {
                let rel = path.strip_prefix(dir).unwrap().to_path_buf();
                out.insert(
                    rel,
                    (
                        meta.len(),
                        meta.modified().unwrap(),
                        std::fs::read(&path).unwrap(),
                    ),
                );
            }
        }
    }
    out
}

#[tokio::test]
async fn mcp_stacked_graph_tools_merge_delta_with_zero_writes_and_refuse_legacy_pointer() {
    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    let base = scratch("mcp-stacked-zero-write");
    let anchor = base.join("anchor");
    let stacked_wt = base.join("stacked-wt");
    let legacy_wt = base.join("legacy-wt");
    std::fs::create_dir_all(&anchor).unwrap();
    git(&anchor, &["init", "-q", "-b", "main"]);
    std::fs::write(
        anchor.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn base_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    git(&anchor, &["add", "lib.rs"]);
    git(&anchor, &["commit", "-qm", "init"]);
    for wt in [&stacked_wt, &legacy_wt] {
        git(
            &anchor,
            &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
        );
    }
    let head = git(&anchor, &["rev-parse", "HEAD"]);

    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let src = std::fs::read_to_string(anchor.join("lib.rs")).unwrap();
        let exts = vec![devmap_extract::extract_file("lib.rs", &src)];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
        let _ = store.write_latest_csr_sidecar().unwrap();
    }

    devmap_query::stacked::provision_stacked_worktree(&anchor, &stacked_wt).unwrap();
    let lease_path = devmap_extract::paths::stack_lease_path(&stacked_wt);
    let state = lease_path.parent().unwrap().to_path_buf();

    // The delta drops `base_caller` and adds `delta_caller() -> shared_target()`.
    std::fs::write(
        stacked_wt.join("lib.rs"),
        "pub fn shared_target() -> i32 { 1 }\npub fn delta_caller() -> i32 { shared_target() }\n",
    )
    .unwrap();
    {
        let mut s = devmap_query::stacked::StackedStore::open(&stacked_wt).unwrap();
        s.sync_file_from_disk("lib.rs").unwrap();
    }
    // A second edit that is on disk only: a read must not ingest it.
    std::fs::write(
        stacked_wt.join("unsynced.rs"),
        "pub fn unsynced_fn() -> i32 { shared_target() }\n",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let before = state_snapshot(&state);
    assert!(
        before.contains_key(Path::new("delta.sqlite"))
            && before.contains_key(Path::new("stack_lease.json")),
        "the fixture must hold a delta and a lease: {:?}",
        before.keys().collect::<Vec<_>>()
    );
    // The base every lane shares is outside the state dir.
    let shared_base = devmap_query::stacked::StackLease::read_from(&state.join("stack_lease.json"))
        .unwrap()
        .base_dir();
    let base_before = state_snapshot(&shared_base);
    assert!(
        base_before.contains_key(Path::new("base.sqlite")),
        "{}",
        shared_base.display()
    );

    let slot = Arc::new(
        StoreSlot::resolving(None, stacked_wt.clone(), Some(anchor.clone()))
            .with_tool_set(ToolSet::All),
    );
    let repo = stacked_wt.display().to_string();

    let impact = call(
        &slot,
        "devmap_impact",
        json!({"repo_path": repo, "target": "shared_target"}),
    )
    .await;
    assert_eq!(impact["result"]["isError"], json!(false), "{impact}");
    let callers: Vec<&str> = structured(&impact)["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["source_symbol"].as_str())
        .collect();
    assert!(
        callers.iter().any(|c| c.contains("delta_caller")),
        "impact of a base callee must list the delta caller: {impact}"
    );
    assert!(
        !callers.iter().any(|c| c.contains("base_caller")),
        "impact must mask the caller the delta removed: {impact}"
    );

    // The lane's incompleteness warning has one owner (`StackedStore::attach_incompleteness`),
    // so MCP says what the CLI says: the same sentence, naming the unsynced edit.
    let walk = structured(&impact)["walk_incomplete"]
        .as_str()
        .unwrap_or_default();
    assert!(
        walk.contains("edited file(s) are not in the stacked delta yet")
            && walk.contains("unsynced.rs"),
        "impact over a lagging lane must name the edit it does not cover: {impact}"
    );

    let search = call(
        &slot,
        "devmap_search",
        json!({"repo_path": repo, "query": "delta_caller"}),
    )
    .await;
    assert_eq!(search["result"]["isError"], json!(false), "{search}");
    assert_eq!(structured(&search)["shown"], json!(1), "{search}");
    // The delta hit is ranked by the engine like any other hit, not stamped with a
    // fixed 1.0 by the transport.
    let score = structured(&search)["items"][0]["score"].as_f64().unwrap();
    eprintln!("delta-only search hit score: {score}");
    assert!(score.is_finite() && score > 0.0, "{search}");
    let unsynced = call(
        &slot,
        "devmap_search",
        json!({"repo_path": repo, "query": "unsynced_fn"}),
    )
    .await;
    assert_eq!(structured(&unsynced)["shown"], json!(0), "{unsynced}");

    let skeleton = call(
        &slot,
        "devmap_skeleton",
        json!({"repo_path": repo, "file": "lib.rs"}),
    )
    .await;
    assert_eq!(skeleton["result"]["isError"], json!(false), "{skeleton}");
    let skeleton_text = structured(&skeleton).to_string();
    assert!(
        skeleton_text.contains("delta_caller") && !skeleton_text.contains("base_caller"),
        "skeleton must show the edit, not the base: {skeleton}"
    );

    let explore = call(
        &slot,
        "devmap_explore",
        json!({"repo_path": repo, "query": "delta_caller"}),
    )
    .await;
    assert_eq!(explore["result"]["isError"], json!(false), "{explore}");
    assert_eq!(
        structured(&explore)["definitions"]["shown"],
        json!(1),
        "{explore}"
    );

    assert_eq!(
        base_before,
        state_snapshot(&shared_base),
        "an MCP read changed the shared base"
    );
    let after = state_snapshot(&state);
    assert!(
        after.contains_key(Path::new("sessions/live.jsonl")),
        "the lane's queries must be logged beside its lease: {:?}",
        after.keys().collect::<Vec<_>>()
    );
    // `sessions/` is the MCP query log (`session_log`), which every
    // `tools/call` appends to beside the lane's lease. It is documented, best-effort
    // telemetry and holds neither the base, the lease nor the delta, so it is the
    // one thing a read may write.
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| !path.starts_with("sessions"))
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(
        changed.is_empty(),
        "an MCP read changed a byte or an mtime under the lane's state dir (store, lease, delta, stack/): {changed:?}"
    );

    // A retired pointer on a lane with no store and no lease fails closed, by name.
    let legacy_ref = legacy_wt.join(".devmap/codeintel/base_store_ref.json");
    std::fs::create_dir_all(legacy_ref.parent().unwrap()).unwrap();
    std::fs::write(
        &legacy_ref,
        json!({"anchor_repo_root": anchor, "base_sqlite_path": anchor_db}).to_string(),
    )
    .unwrap();
    let legacy_resp = call(
        &slot,
        "devmap_search",
        json!({"repo_path": legacy_wt.display().to_string(), "query": "shared_target"}),
    )
    .await;
    assert_eq!(
        legacy_resp["result"]["isError"],
        json!(true),
        "{legacy_resp}"
    );
    let legacy_err = tool_error_text(&legacy_resp);
    assert!(
        legacy_err.contains("seed --stacked --from"),
        "the refusal must name the upgrade command: {legacy_err}"
    );
    assert!(!devmap_extract::paths::stack_lease_path(&legacy_wt).exists());
    assert!(!devmap_extract::paths::stack_delta_path(&legacy_wt).exists());

    let _ = std::fs::remove_dir_all(&base);
}

/// MCP `dead` over a lane recomputes abandoned cycles over the merged graph
/// when the delta has changes: deleting a base cycle's file removes it from
/// `dead_clusters` without dropping the cluster scan.
#[tokio::test]
async fn mcp_dead_over_a_lane_recomputes_the_cluster_scan_when_the_delta_deletes_the_cycle() {
    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
    let base = scratch("mcp-dead-cycle");
    let anchor = base.join("anchor");
    let lane = base.join("lane");
    std::fs::create_dir_all(&anchor).unwrap();
    git(&anchor, &["init", "-q", "-b", "main"]);
    let cycle = "def cyc_one():\n    return cyc_two()\n\n\ndef cyc_two():\n    return cyc_three()\n\n\ndef cyc_three():\n    return cyc_one()\n";
    std::fs::write(anchor.join("cyc.py"), cycle).unwrap();
    git(&anchor, &["add", "cyc.py"]);
    git(&anchor, &["commit", "-qm", "init"]);
    git(
        &anchor,
        &["worktree", "add", "-q", "--detach", lane.to_str().unwrap()],
    );
    let head = git(&anchor, &["rev-parse", "HEAD"]);
    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let exts = vec![devmap_extract::extract_file("cyc.py", cycle)];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
        let _ = store.write_latest_csr_sidecar().unwrap();
    }
    devmap_query::stacked::provision_stacked_worktree(&anchor, &lane).unwrap();
    let slot = Arc::new(StoreSlot::resolving(
        None,
        lane.clone(),
        Some(anchor.clone()),
    ));
    let repo = lane.display().to_string();

    let before = call(&slot, "devmap_dead_symbols", json!({"repo_path": repo})).await;
    assert_eq!(before["result"]["isError"], json!(false), "{before}");
    assert!(
        structured(&before)["dead_clusters"]
            .to_string()
            .contains("cyc_one"),
        "premise: the base lists the cycle: {before}"
    );

    std::fs::remove_file(lane.join("cyc.py")).unwrap();
    {
        let mut s = devmap_query::stacked::StackedStore::open(&lane).unwrap();
        s.sync_worktree().unwrap();
    }
    let after = call(&slot, "devmap_dead_symbols", json!({"repo_path": repo})).await;
    assert_eq!(after["result"]["isError"], json!(false), "{after}");
    assert!(
        !structured(&after).to_string().contains("cyc_one"),
        "the deleted cycle is still listed: {after}"
    );
    assert_eq!(
        structured(&after)["dead_clusters"],
        json!([]),
        "the recomputed cluster scan must be empty after deleting the cycle: {after}"
    );
    assert!(
        structured(&after).get("dead_clusters_incomplete").is_none(),
        "the cluster scan was recomputed over the merged graph, not dropped: {after}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn mcp_stacked_lane_answers_blast_suspects_routes_and_api_impact_from_worktree() {
    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
    let base = scratch("mcp-stacked-impact-routes");
    let anchor = base.join("anchor");
    let lane = base.join("lane");
    std::fs::create_dir_all(&anchor).unwrap();
    git(&anchor, &["init", "-q", "-b", "main"]);

    std::fs::write(anchor.join("core.py"), "def shared_core():\n    return 1\n").unwrap();
    std::fs::write(
        anchor.join("caller.py"),
        "from core import shared_core\n\ndef base_entry():\n    return shared_core()\n",
    )
    .unwrap();
    std::fs::write(
        anchor.join("api.py"),
        "from flask import Flask\napp = Flask(__name__)\n\n@app.get('/base-route')\ndef base_handler():\n    return {'ok': True}\n",
    )
    .unwrap();
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "initial"]);
    let base_head = git(&anchor, &["rev-parse", "HEAD"]);

    git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane",
            lane.to_str().unwrap(),
        ],
    );

    // Index anchor.
    {
        let mut exts = Vec::new();
        for name in ["core.py", "caller.py", "api.py"] {
            let src = std::fs::read_to_string(anchor.join(name)).unwrap();
            exts.push(devmap_extract::extract_file(name, &src));
        }
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        let db = devmap_extract::paths::store_path(&anchor);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = Store::open(&db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &base_head,
            )
            .unwrap();
        let _ = store.write_latest_csr_sidecar().unwrap();
    }

    devmap_query::stacked::provision_stacked_worktree(&anchor, &lane).unwrap();

    // Edit core.py, add a new route + consumer, delete api.py, and commit on the lane branch.
    std::fs::write(lane.join("core.py"), "def shared_core():\n    return 99\n").unwrap();
    std::fs::write(
        lane.join("lane_api.py"),
        "from flask import Flask\napp = Flask(__name__)\n\n@app.post('/lane-route')\ndef lane_handler():\n    return {'lane': True}\n",
    )
    .unwrap();
    std::fs::write(
        lane.join("lane_client.ts"),
        "export async function callLane() {\n  await fetch('/lane-route', { method: 'POST' });\n}\n",
    )
    .unwrap();
    std::fs::remove_file(lane.join("api.py")).unwrap();
    git(&lane, &["add", "."]);
    git(&lane, &["commit", "-qm", "lane changes"]);
    let lane_head = git(&lane, &["rev-parse", "HEAD"]);

    {
        let mut s = devmap_query::stacked::StackedStore::open(&lane).unwrap();
        s.sync_worktree().unwrap();
    }

    let slot = Arc::new(
        StoreSlot::resolving(None, lane.clone(), Some(anchor.clone())).with_tool_set(ToolSet::All),
    );
    let repo = lane.display().to_string();

    // 1. devmap_blast attributes the lane commit to core.py::shared_core and impacts caller.py::base_entry.
    let blast = call(
        &slot,
        "devmap_blast",
        json!({"repo_path": repo, "since": base_head}),
    )
    .await;
    assert_eq!(blast["result"]["isError"], json!(false), "{blast}");
    assert!(
        structured(&blast)["seeds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["qualified_name"] == "core.py::shared_core"),
        "MCP blast must attribute stacked branch commit: {blast}"
    );
    assert!(
        structured(&blast)["impacted"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["qualified_name"] == "caller.py::base_entry"),
        "MCP blast must include impacted caller: {blast}"
    );

    // 2. devmap_suspects blames the lane commit.
    let suspects = call(
        &slot,
        "devmap_suspects",
        json!({"repo_path": repo, "symptom": "base_entry", "since": base_head}),
    )
    .await;
    assert_eq!(suspects["result"]["isError"], json!(false), "{suspects}");
    assert!(
        structured(&suspects)["suspects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["commit"] == lane_head),
        "MCP suspects must blame lane commit {lane_head}: {suspects}"
    );

    // 3. devmap_routes reflects added /lane-route and deleted /base-route.
    let routes = call(&slot, "devmap_routes", json!({"repo_path": repo})).await;
    assert_eq!(routes["result"]["isError"], json!(false), "{routes}");
    let route_paths: Vec<&str> = structured(&routes)["routes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["path"].as_str())
        .collect();
    assert!(
        route_paths.contains(&"/lane-route") && !route_paths.contains(&"/base-route"),
        "MCP routes must reflect lane additions and deletions: {routes}"
    );

    // 4. devmap_api_impact finds /lane-route and its worktree consumer.
    let api_impact = call(
        &slot,
        "devmap_api_impact",
        json!({"repo_path": repo, "route": "/lane-route"}),
    )
    .await;
    assert_eq!(
        api_impact["result"]["isError"],
        json!(false),
        "{api_impact}"
    );
    assert_eq!(
        structured(&api_impact)["found"],
        json!(true),
        "{api_impact}"
    );
    assert_eq!(
        structured(&api_impact)["consumers"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "{api_impact}"
    );

    // Unsynced edit must propagate walk_incomplete in MCP responses.
    std::fs::write(
        lane.join("unsynced_mcp.py"),
        "def pending():\n    return 1\n",
    )
    .unwrap();
    let lagging = call(&slot, "devmap_routes", json!({"repo_path": repo})).await;
    assert_eq!(lagging["result"]["isError"], json!(false), "{lagging}");
    assert!(
        structured(&lagging)["walk_incomplete"]
            .as_str()
            .is_some_and(|w| w.contains("unsynced_mcp.py")),
        "MCP routes over lagging lane must emit walk_incomplete: {lagging}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn stacked_worktree_mcp_blast_suspects_use_delta_and_routes_answer_from_lane() {
    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
    let base = scratch("stacked-mcp-blast-routes");
    let anchor = base.join("anchor");
    let lane = base.join("lane");
    std::fs::create_dir_all(anchor.join("src")).unwrap();

    git(&anchor, &["init", "-q", "-b", "main"]);
    let lib_v1 = "pub fn target_fn(x: i32) -> i32 {\n    x + 1\n}\n";
    let routes_src = "from fastapi import FastAPI\napp = FastAPI()\n\n@app.get('/api/items')\ndef list_items():\n    return []\n";
    std::fs::write(anchor.join("src/lib.rs"), lib_v1).unwrap();
    std::fs::write(anchor.join("src/routes.py"), routes_src).unwrap();
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "c1"]);
    let c1 = git(&anchor, &["rev-parse", "HEAD"]);

    let lib_v2 = "pub fn target_fn(x: i32) -> i32 {\n    x + 42\n}\n";
    std::fs::write(anchor.join("src/lib.rs"), lib_v2).unwrap();
    git(&anchor, &["add", "src/lib.rs"]);
    git(&anchor, &["commit", "-qm", "c2"]);
    let c2 = git(&anchor, &["rev-parse", "HEAD"]);

    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let exts = vec![
            devmap_extract::extract_file("src/lib.rs", lib_v2),
            devmap_extract::extract_file("src/routes.py", routes_src),
        ];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &c2,
            )
            .unwrap();
    }

    git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane-mcp",
            lane.to_str().unwrap(),
        ],
    );
    devmap_query::stacked::provision_stacked_worktree(&anchor, &lane).unwrap();

    // Add a new caller in the stacked worktree, commit it (advancing HEAD past c2), and sync delta.
    std::fs::write(
        lane.join("src/delta_caller.rs"),
        "use crate::lib::target_fn;\npub fn delta_symptom() -> i32 {\n    target_fn(7)\n}\n",
    )
    .unwrap();
    git(&lane, &["add", "src/delta_caller.rs"]);
    git(&lane, &["commit", "-qm", "c3 lane caller"]);
    {
        let mut s = devmap_query::stacked::StackedStore::open(&lane).unwrap();
        s.sync_worktree().unwrap();
    }

    let slot = Arc::new(
        StoreSlot::resolving(None, lane.clone(), Some(anchor.clone())).with_tool_set(ToolSet::All),
    );
    let repo = lane.display().to_string();

    // MCP devmap_blast uses StoreGraph::from_stacked and places delta_symptom.
    // Its commit is inside `--since c1` and its synced delta bytes match the
    // blob at the lane's HEAD, so it is a seed; seeds are reported in `seeds`
    // and left out of `impacted` (see 23f89b4ce).
    let blast = call(
        &slot,
        "devmap_blast",
        json!({"repo_path": repo, "since": c1}),
    )
    .await;
    assert_eq!(blast["result"]["isError"], json!(false), "{blast}");
    assert!(
        structured(&blast)["seeds"]
            .to_string()
            .contains("src/delta_caller.rs::delta_symptom"),
        "stacked MCP devmap_blast must seed delta_symptom: {blast}"
    );

    // MCP devmap_suspects uses StoreGraph::from_stacked and blames c2 for delta_symptom.
    let suspects = call(
        &slot,
        "devmap_suspects",
        json!({"repo_path": repo, "symptom": "delta_symptom", "since": c1}),
    )
    .await;
    assert_eq!(suspects["result"]["isError"], json!(false), "{suspects}");
    assert!(
        structured(&suspects)["suspects"].to_string().contains(&c2),
        "stacked MCP devmap_suspects must blame c2 via delta edge: {suspects}"
    );

    // An unsynced worktree edit propagates walk_incomplete on stacked MCP blast/suspects.
    std::fs::write(
        lane.join("src/unsynced.rs"),
        "pub fn unsynced() -> i32 { 0 }\n",
    )
    .unwrap();
    let blast_unsynced = call(
        &slot,
        "devmap_blast",
        json!({"repo_path": repo, "since": c1}),
    )
    .await;
    assert_eq!(
        blast_unsynced["result"]["isError"],
        json!(false),
        "{blast_unsynced}"
    );
    assert!(
        structured(&blast_unsynced).get("walk_incomplete").is_some(),
        "unsynced stacked MCP devmap_blast must propagate walk_incomplete: {blast_unsynced}"
    );

    // MCP devmap_routes and devmap_api_impact answer from the stacked lane
    // (base merged with the synced delta) now that stacked graph_core
    // construction exists. The lane never touched src/routes.py, so its
    // /api/items route is the lane's own route, not a donor leak.
    let routes = call(&slot, "devmap_routes", json!({"repo_path": repo})).await;
    assert_eq!(routes["result"]["isError"], json!(false), "{routes}");
    assert!(
        structured(&routes)["routes"]
            .to_string()
            .contains("/api/items"),
        "stacked MCP devmap_routes must list the lane's /api/items route: {routes}"
    );
    let api_impact = call(
        &slot,
        "devmap_api_impact",
        json!({"repo_path": repo, "route": "/api/items"}),
    )
    .await;
    assert_eq!(
        api_impact["result"]["isError"],
        json!(false),
        "{api_impact}"
    );
    assert_eq!(
        structured(&api_impact)["found"],
        json!(true),
        "{api_impact}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn stacked_worktree_subdirectory_mcp_call_without_repo_path_and_pinned_db_serve_delta_overlay(
) {
    let base = scratch("stacked-subdir-mcp");
    let anchor = base.join("anchor");
    let stacked_wt = base.join("wt-stacked");
    let subdir = stacked_wt.join("src");
    std::fs::create_dir_all(anchor.join("src")).unwrap();
    std::fs::write(
        anchor.join("src/lib.rs"),
        "pub fn base_only() -> i32 { 1 }\n",
    )
    .unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&anchor, &["init", "-q", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "base"]);
    git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            stacked_wt.to_str().unwrap(),
        ],
    );
    let head = git(&anchor, &["rev-parse", "HEAD"]);

    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let exts = vec![devmap_extract::extract_file(
            "src/lib.rs",
            "pub fn base_only() -> i32 { 1 }\n",
        )];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
    }

    devmap_query::stacked::provision_stacked_worktree(&anchor, &stacked_wt).unwrap();
    std::fs::write(
        stacked_wt.join("src/lib.rs"),
        "pub fn subdir_delta_symbol() -> i32 { 99 }\n",
    )
    .unwrap();
    {
        let mut s = devmap_query::stacked::StackedStore::open(&stacked_wt).unwrap();
        s.sync_file_from_disk("src/lib.rs").unwrap();
    }

    let canon_wt = stacked_wt.canonicalize().unwrap();

    // 1. Subdirectory cwd (<wt>/src) with no repo_path must report <wt> and return delta edits.
    let subdir_slot = Arc::new(StoreSlot::resolving(None, subdir.clone(), None));
    let status = call(&subdir_slot, "devmap_status", json!({})).await;
    assert_eq!(status["result"]["isError"], json!(false), "{status}");
    assert_eq!(
        Path::new(
            structured(&status)["repository"]["root"]
                .as_str()
                .unwrap_or_default()
        ),
        canon_wt.as_path(),
        "subdirectory stacked call must report <wt>, not <wt>/.devmap: {status}"
    );
    assert_eq!(
        structured(&status)["repository"]["resolved_from"],
        json!("cwd"),
        "{status}"
    );
    assert_eq!(structured(&status)["stacked"]["dirty_files"], json!(1));

    let search = call(
        &subdir_slot,
        "devmap_search",
        json!({"query": "subdir_delta_symbol"}),
    )
    .await;
    assert_eq!(search["result"]["isError"], json!(false), "{search}");
    assert_eq!(
        structured(&search)["shown"],
        json!(1),
        "subdirectory stacked call must serve uncommitted delta edits: {search}"
    );
    assert_eq!(
        Path::new(
            structured(&search)["repository"]["root"]
                .as_str()
                .unwrap_or_default()
        ),
        canon_wt.as_path()
    );

    // 2. A --db pinned to the base every lane shares names no lane: it is refused,
    //    never served without the edits of whichever lane was meant.
    let base_sqlite = devmap_query::stacked::StackedStore::open(&stacked_wt)
        .unwrap()
        .lease()
        .base_sqlite_path();
    let shared_slot = Arc::new(StoreSlot::new(&base_sqlite));
    let shared = call(
        &shared_slot,
        "devmap_search",
        json!({"query": "subdir_delta_symbol"}),
    )
    .await;
    assert_eq!(shared["result"]["isError"], json!(true), "{shared}");
    assert!(
        shared
            .to_string()
            .contains("without the worktree delta overlay"),
        "{shared}"
    );

    // 3. The same server answers for the lane once the call names it.
    let named = call(
        &shared_slot,
        "devmap_search",
        json!({"query": "subdir_delta_symbol", "repo_path": canon_wt}),
    )
    .await;
    assert_eq!(named["result"]["isError"], json!(false), "{named}");
    assert_eq!(
        Path::new(
            structured(&named)["repository"]["root"]
                .as_str()
                .unwrap_or_default()
        ),
        canon_wt.as_path(),
        "{named}"
    );
    assert_eq!(
        structured(&named)["shown"],
        json!(1),
        "a call naming the lane must serve merged delta edits: {named}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn stacked_semantic_conflicts_scans_worktree_root_not_donor_root() {
    let base = scratch("stacked-sem-conflicts");
    let anchor = base.join("anchor");
    let stacked_wt = base.join("wt-stacked");
    std::fs::create_dir_all(anchor.join("src")).unwrap();
    let callee_src = "pub fn helper() -> i32 {\n    1\n}\n";
    let caller_src = "use crate::callee::helper;\npub fn entry() -> i32 {\n    helper() + 1\n}\n";
    std::fs::write(anchor.join("src/callee.rs"), callee_src).unwrap();
    std::fs::write(anchor.join("src/caller.rs"), caller_src).unwrap();

    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            // Git for Windows checks files out with CRLF under its default
            // autocrlf=true, which would change the donor after it was indexed.
            .args(["-c", "core.autocrlf=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&anchor, &["init", "-q", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "base"]);
    let head = git(&anchor, &["rev-parse", "HEAD"]);

    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let exts = vec![
            devmap_extract::extract_file("src/callee.rs", callee_src),
            devmap_extract::extract_file("src/caller.rs", caller_src),
        ];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
        let _ = store.write_latest_csr_sidecar().unwrap();
    }

    // Create branch-a modifying src/callee.rs, then return anchor to main (clean).
    git(&anchor, &["checkout", "-qb", "branch-a"]);
    std::fs::write(
        anchor.join("src/callee.rs"),
        callee_src.replace("1\n}", "10\n}"),
    )
    .unwrap();
    git(&anchor, &["commit", "-qam", "edit helper on branch-a"]);
    git(&anchor, &["checkout", "-q", "main"]);

    // Create stacked worktree on its own branch modifying src/caller.rs.
    // Anchor's HEAD stays on main (equal to base_ref), while stacked_wt's HEAD has the caller edit.
    git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            stacked_wt.to_str().unwrap(),
            "main",
        ],
    );
    devmap_query::stacked::provision_stacked_worktree(&anchor, &stacked_wt).unwrap();
    std::fs::write(
        stacked_wt.join("src/caller.rs"),
        caller_src.replace("helper() + 1", "helper() + 2"),
    )
    .unwrap();
    git(
        &stacked_wt,
        &["commit", "-qam", "edit entry in stacked worktree"],
    );

    let slot =
        Arc::new(StoreSlot::resolving(None, stacked_wt.clone(), None).with_tool_set(ToolSet::All));
    let reply = call(
        &slot,
        "devmap_semantic_conflicts",
        json!({"target_a": "branch-a", "target_b": "HEAD"}),
    )
    .await;
    assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
    let value = structured(&reply);
    assert_eq!(value["csr_graph_available"], json!(true), "{value}");
    assert!(
        value["caller_callee_linked_nodes"].as_u64().unwrap_or(0) >= 1,
        "SemanticConflicts must scan stacked.worktree_root() where HEAD edits caller.rs, not donor root: {value}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn stacked_worktree_mcp_access_and_writers_handle_clean_writes_and_dirty_incompleteness() {
    let base = scratch("stacked-access-writers");
    let anchor = base.join("anchor");
    let stacked_wt = base.join("wt-stacked");
    std::fs::create_dir_all(&anchor).unwrap();

    // Anchor defines `class Counter` and a read-only `inspect_counter` in `state.py`.
    // Python emits `EdgeKind::References` for `Counter`, and `inspect_counter`
    // has no mutator prefix, so write classification MUST inspect the source file.
    let state_py = "class Counter:\n    pass\n\ndef inspect_counter(c: Counter):\n    if Counter == 1:\n        return c\n    return None\n";
    std::fs::write(anchor.join("state.py"), state_py).unwrap();

    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&anchor, &["init", "-q", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "anchor"]);
    let head = git(&anchor, &["rev-parse", "HEAD"]);

    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let exts = vec![devmap_extract::extract_file("state.py", state_py)];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
        let _ = store.write_latest_csr_sidecar().unwrap();
    }

    git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-access",
            stacked_wt.to_str().unwrap(),
            "main",
        ],
    );
    devmap_query::stacked::provision_stacked_worktree(&anchor, &stacked_wt).unwrap();

    // 0) Plain anchor store: walk_incomplete is null and `state.py` is read-only.
    let anchor_slot =
        Arc::new(StoreSlot::resolving(None, anchor.clone(), None).with_tool_set(ToolSet::All));
    let anchor_repo = anchor.display().to_string();
    for tool in ["devmap_access", "devmap_writers"] {
        let reply = call(
            &anchor_slot,
            tool,
            json!({"repo_path": anchor_repo, "target": "Counter"}),
        )
        .await;
        assert_eq!(
            reply["result"]["isError"],
            json!(false),
            "{tool} plain: {reply}"
        );
        let body = structured(&reply);
        assert!(
            devmap_serve::mcp::structured_content_violation(tool, body).is_none(),
            "{tool} plain violated its own schema: {body}"
        );
        assert!(
            body.get("items").is_none(),
            "{tool} must omit items: {body}"
        );
        assert!(
            body["walk_incomplete"].is_null(),
            "{tool} on clean plain store must emit null walk_incomplete: {body}"
        );
        assert_eq!(
            body["writer_count"],
            json!(0),
            "{tool} must classify anchor state.py as read-only: {body}"
        );
    }

    let slot = Arc::new(
        StoreSlot::resolving(None, stacked_wt.clone(), Some(anchor.clone()))
            .with_tool_set(ToolSet::All),
    );
    let repo = stacked_wt.display().to_string();

    // 1) Stacked worktree before any delta edits: `state.py` is read-only and
    //    `walk_incomplete` is a valid string (no delta.sqlite yet) passing schema validation.
    for tool in ["devmap_access", "devmap_writers"] {
        let reply = call(&slot, tool, json!({"repo_path": repo, "target": "Counter"})).await;
        assert_eq!(
            reply["result"]["isError"],
            json!(false),
            "{tool} clean: {reply}"
        );
        let body = structured(&reply);
        assert!(
            devmap_serve::mcp::structured_content_violation(tool, body).is_none(),
            "{tool} clean violated its own schema: {body}"
        );
        assert!(
            body.get("items").is_none(),
            "{tool} must omit items: {body}"
        );
        assert!(
            body["walk_incomplete"].is_string() || body["walk_incomplete"].is_null(),
            "{tool} walk_incomplete must be string or null: {body}"
        );
        assert_eq!(
            body["writer_count"],
            json!(0),
            "{tool} must classify anchor state.py as read-only: {body}"
        );
    }

    // 2) Stacked worktree edits synced into the delta: edit `state.py` to mutate
    //    `Counter` without a mutator function prefix, then sync it into the delta.
    //    Base checkout still has the read-only `state.py`, so reading from the base
    //    root would misclassify this as a read.
    let edited_state_py = "class Counter:\n    pass\n\ndef inspect_counter(c: Counter):\n    global Counter\n    Counter = 2\n    return c\n";
    std::fs::write(stacked_wt.join("state.py"), edited_state_py).unwrap();
    {
        let mut s = devmap_query::stacked::StackedStore::open(&stacked_wt).unwrap();
        s.sync_file_from_disk("state.py").unwrap();
    }

    for tool in ["devmap_access", "devmap_writers"] {
        let reply = call(&slot, tool, json!({"repo_path": repo, "target": "Counter"})).await;
        assert_eq!(
            reply["result"]["isError"],
            json!(false),
            "{tool} synced: {reply}"
        );
        let body = structured(&reply);
        assert!(
            devmap_serve::mcp::structured_content_violation(tool, body).is_none(),
            "{tool} synced violated its own schema: {body}"
        );
        assert!(
            body.get("items").is_none(),
            "{tool} must omit items: {body}"
        );
        assert!(
            body["walk_incomplete"].is_string(),
            "{tool} on delta-modified stacked worktree must emit string walk_incomplete: {body}"
        );
        let writer_files: Vec<&str> = body["writers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["file_path"].as_str())
            .collect();
        assert!(
            writer_files.contains(&"state.py"),
            "{tool} must classify stacked worktree edit as a write (got {writer_files:?}): {body}"
        );
    }

    // 3) Dirty stacked worktree: add an unsynced file on disk so `StackedStore::attach_incompleteness`
    //    writes a string naming `unsynced.py` to `walk_incomplete` without duplicating it.
    std::fs::write(
        stacked_wt.join("unsynced.py"),
        "from state import Counter\n\ndef late_touch(c: Counter):\n    return c\n",
    )
    .unwrap();

    for tool in ["devmap_access", "devmap_writers"] {
        let reply = call(&slot, tool, json!({"repo_path": repo, "target": "Counter"})).await;
        assert_eq!(
            reply["result"]["isError"],
            json!(false),
            "{tool} dirty: {reply}"
        );
        let body = structured(&reply);
        assert!(
            devmap_serve::mcp::structured_content_violation(tool, body).is_none(),
            "{tool} dirty violated its own schema: {body}"
        );
        let walk = body["walk_incomplete"]
            .as_str()
            .expect("dirty stacked worktree must emit string walk_incomplete");
        assert!(
            walk.contains("unsynced.py"),
            "{tool} walk_incomplete must name unsynced.py: {walk}"
        );
        assert_eq!(
            walk.matches("unsynced.py").count(),
            1,
            "{tool} walk_incomplete must not duplicate stacked reason: {walk}"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn omitted_and_null_repo_path_succeed_while_invalid_types_are_rejected() {
    let root = scratch("opt-null-repo-path");
    let db = plant_store(&root);
    let slot = Arc::new(StoreSlot::new(&db));

    // Omitted repo_path succeeds and answers from the pinned store.
    let omitted = call(&slot, "devmap_status", json!({})).await;
    assert_eq!(
        omitted["result"]["isError"],
        json!(false),
        "omitted repo_path must succeed: {omitted}"
    );
    let expected_root = root.canonicalize().unwrap();
    assert_eq!(
        Path::new(
            structured(&omitted)["repository"]["root"]
                .as_str()
                .unwrap_or_default()
        ),
        expected_root.as_path()
    );

    // Explicit null repo_path is stripped and succeeds identically.
    let nulled = call(&slot, "devmap_status", json!({"repo_path": null})).await;
    assert_eq!(
        nulled["result"]["isError"],
        json!(false),
        "null repo_path must succeed: {nulled}"
    );
    assert_eq!(
        Path::new(
            structured(&nulled)["repository"]["root"]
                .as_str()
                .unwrap_or_default()
        ),
        expected_root.as_path()
    );
    to_ipc_command("devmap_status", Some(&json!({"repo_path": null})))
        .expect("to_ipc_command must accept null repo_path");

    // Non-string, non-null repo_path values must still be rejected.
    for bad in [json!(123), json!(true), json!([]), json!({})] {
        let reply = call(&slot, "devmap_status", json!({"repo_path": bad})).await;
        let text = tool_error_text(&reply);
        assert!(
            text.contains("repo_path") && text.contains("string"),
            "invalid repo_path {bad} must be rejected as non-string: {text}"
        );
        assert!(
            to_ipc_command("devmap_status", Some(&json!({"repo_path": bad}))).is_err(),
            "to_ipc_command must reject invalid repo_path {bad}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn pinned_and_db_slots_reject_cross_repository_repo_path() {
    let repo_a = scratch("pin-enforce-a");
    let repo_b = scratch("pin-enforce-b");
    let db_a = plant_store(&repo_a);
    let _db_b = plant_store(&repo_b);
    let repo_a_str = repo_a.display().to_string();
    let repo_b_str = repo_b.display().to_string();

    let in_memory_store = Store::open_in_memory().expect("in-memory store");
    seed_empty_generation(&in_memory_store);
    let in_memory_store = Arc::new(in_memory_store);
    let ready_disk_store = Arc::new(Store::open(&db_a).expect("open store A"));

    let pinned_cases: Vec<(&str, Arc<StoreSlot>, bool)> = vec![
        (
            "StoreSlot::new",
            Arc::new(StoreSlot::new(&db_a).with_tool_set(ToolSet::All)),
            true,
        ),
        (
            "StoreSlot::ready(disk)",
            Arc::new(StoreSlot::ready(&db_a, ready_disk_store).with_tool_set(ToolSet::All)),
            true,
        ),
        (
            "StoreSlot::ready(in-memory)",
            Arc::new(StoreSlot::ready("in-memory", in_memory_store).with_tool_set(ToolSet::All)),
            false,
        ),
        (
            "StoreSlot::resolving(--db)",
            Arc::new(
                StoreSlot::resolving(Some(db_a.clone()), scratch("pin-enforce-cwd"), None)
                    .with_tool_set(ToolSet::All),
            ),
            true,
        ),
    ];

    for (label, slot, same_repo_matches) in pinned_cases {
        // Omitted and null repo_path continue to answer from the pinned store.
        let omitted = call(&slot, "devmap_status", json!({})).await;
        assert_eq!(
            omitted["result"]["isError"],
            json!(false),
            "{label}: omitted repo_path must succeed: {omitted}"
        );
        let nulled = call(&slot, "devmap_status", json!({"repo_path": null})).await;
        assert_eq!(
            nulled["result"]["isError"],
            json!(false),
            "{label}: null repo_path must succeed: {nulled}"
        );

        // Passing a foreign repository in repo_path must be rejected by both
        // checkout_for_call (via handle_line) and open_for_call.
        let foreign_reply = call(&slot, "devmap_status", json!({"repo_path": repo_b_str})).await;
        let text = tool_error_text(&foreign_reply);
        assert!(
            text.contains("does not match this server's")
                && text.contains("the five workspace tools")
                && !text.contains("three workspace tools")
                && names(&text, &repo_b),
            "{label}: foreign repo_path must be rejected by pin: {text}"
        );
        let open_err = slot
            .open_for_call(Some(&repo_b_str))
            .map(|_| ())
            .expect_err(&format!(
                "{label}: open_for_call must reject foreign repo_path"
            ));
        assert!(
            open_err.contains("does not match this server's") && names(&open_err, &repo_b),
            "{label}: open_for_call error must name pin mismatch: {open_err}"
        );

        // Workspace tools must be refused by pin unless --workspace-tools was enabled.
        let ws_reply = call(&slot, "devmap_workspace_links", json!({})).await;
        let ws_text = tool_error_text(&ws_reply);
        assert!(
            ws_text.contains("refused_by_pin") && ws_text.contains("--workspace-tools"),
            "{label}: workspace tools must be refused by pin: {ws_text}"
        );

        // When the slot is pinned to repo_a on disk, passing repo_a explicitly still succeeds.
        if same_repo_matches {
            let own = call(&slot, "devmap_status", json!({"repo_path": repo_a_str})).await;
            assert_eq!(
                own["result"]["isError"],
                json!(false),
                "{label}: own repo_path must succeed: {own}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&repo_a);
    let _ = std::fs::remove_dir_all(&repo_b);
}

#[tokio::test]
async fn mcp_stacked_status_reports_stale_with_recovery_on_unsynced_edit_and_respects_no_freshness_walk(
) {
    let dir = scratch("mcp-stacked-status-unsynced");
    let anchor = dir.join("anchor");
    let stacked_wt = dir.join("stacked-wt");
    std::fs::create_dir_all(&anchor).unwrap();
    std::fs::write(anchor.join("lib.rs"), "pub fn base_only() -> i32 { 1 }\n").unwrap();
    std::fs::write(anchor.join("other.rs"), "pub fn other_fn() -> i32 { 2 }\n").unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&anchor, &["init", "-q", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-qm", "base"]);
    git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            stacked_wt.to_str().unwrap(),
        ],
    );
    let head = git(&anchor, &["rev-parse", "HEAD"]);

    let anchor_db = devmap_extract::paths::store_path(&anchor);
    std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
    {
        let store = devmap_store::Store::open(&anchor_db).unwrap();
        let anchor_canon = anchor.canonicalize().unwrap();
        store.bind_repo_root(&anchor_canon).unwrap();
        let exts = vec![
            devmap_extract::extract_file("lib.rs", "pub fn base_only() -> i32 { 1 }\n"),
            devmap_extract::extract_file("other.rs", "pub fn other_fn() -> i32 { 2 }\n"),
        ];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
    }

    devmap_query::stacked::provision_stacked_worktree(&anchor, &stacked_wt).unwrap();

    // Unsynced local edit in stacked worktree (do NOT sync delta).
    std::fs::write(
        stacked_wt.join("lib.rs"),
        "pub fn unsynced_local_edit() -> i32 { 99 }\n",
    )
    .unwrap();

    let slot = Arc::new(
        StoreSlot::resolving(None, stacked_wt.clone(), Some(anchor.clone()))
            .with_tool_set(ToolSet::All),
    );
    let status = call(
        &slot,
        "devmap_status",
        json!({"repo_path": stacked_wt.display().to_string()}),
    )
    .await;
    assert_eq!(status["result"]["isError"], json!(false), "{status}");
    let body = structured(&status);
    assert_eq!(
        body["index_state"],
        json!("stale"),
        "unsynced edit in stacked worktree must report index_state=stale: {body}"
    );
    assert_eq!(
        body["is_fresh"],
        json!(false),
        "unsynced edit in stacked worktree must report is_fresh=false: {body}"
    );
    assert!(
        body["pending_count"].as_u64().unwrap_or(0) >= 1,
        "unsynced edit must contribute to pending_count: {body}"
    );
    assert_eq!(
        body["source_freshness"]["fresh"],
        json!(false),
        "unsynced edit must report source_freshness.fresh=false: {body}"
    );
    assert!(
        body["recovery_action"]["command"]
            .as_str()
            .is_some_and(
                |c| c.contains("devmap seed --sync-delta") || c.contains("devmap build --manifest")
            ),
        "unsynced edit must attach stacked recovery_action: {body}"
    );

    // With no_freshness_walk=true, status must skip git walk and never report is_fresh=true.
    let no_walk = call(
        &slot,
        "devmap_status",
        json!({
            "repo_path": stacked_wt.display().to_string(),
            "no_freshness_walk": true
        }),
    )
    .await;
    assert_eq!(no_walk["result"]["isError"], json!(false), "{no_walk}");
    let no_walk_body = structured(&no_walk);
    assert_eq!(
        no_walk_body["is_fresh"],
        json!(false),
        "no_freshness_walk must not report is_fresh=true: {no_walk_body}"
    );
    assert!(
        no_walk_body["source_freshness"]["fresh"].is_null(),
        "no_freshness_walk must report unverified source_freshness.fresh=null: {no_walk_body}"
    );
    assert_eq!(
        no_walk_body["index_state"],
        json!("degraded"),
        "no_freshness_walk on stacked worktree must degrade status: {no_walk_body}"
    );
}

include!("../../testsupport/scratch.rs");
