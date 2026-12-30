//! Integration tests for opt-in daemon LSP enrichment (`devmap serve --lsp`).
//!
//! Verifies that:
//! 1. Default `Daemon` (without `with_lsp_config`) stays strictly syntax-only
//!    and adds no `LanguageServer` edges.
//! 2. `Daemon::with_lsp_config(Some(...))` enriches changed files during live
//!    drains, commits `LanguageServer` edges in a single generation, and reuses
//!    cached LSP blobs for unchanged files on subsequent drains.
//! 3. Timeout and memory caps are respected without failing the drain or
//!    falling back to `UniqueGlobal`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use devmap_resolve::lsp::LspEnrichmentConfig;
use devmap_serve::Daemon;
use devmap_store::Store;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-daemon-lsp-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn write_fake_pyright(bin_dir: &Path, target_file: &Path, log_file: &Path, delay_secs: u64) {
    let target_uri = format!("file://{}", target_file.display());
    let delay_cmd = if delay_secs > 0 {
        format!("sleep {delay_secs}")
    } else {
        String::new()
    };
    let script = format!(
        r#"#!/bin/sh
LOG="{log}"
TARGET="{target_uri}"
while IFS= read -r line; do
  line=$(printf '%s' "$line" | tr -d '\r')
  case "$line" in
    Content-Length:*) len=$(printf '%s' "$line" | sed 's/Content-Length:[[:space:]]*//') ;;
    "") break ;;
  esac
done
while true; do
  [ -z "$len" ] && exit 0
  body=$(dd bs=1 count="$len" 2>/dev/null)
  case "$body" in
    *'"method":"exit"'*) exit 0 ;;
  esac
  id=$(printf '%s' "$body" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  if [ -n "$id" ]; then
    case "$body" in
      *'"method":"initialize"'*)
        resp='{{"jsonrpc":"2.0","id":'"$id"',"result":{{"capabilities":{{}},"serverInfo":{{"name":"fake-pyright","version":"1.0.0"}}}}}}' ;;
      *'"method":"textDocument/definition"'*)
        {delay_cmd}
        printf '%s\n' "$body" >> "$LOG"
        resp='{{"jsonrpc":"2.0","id":'"$id"',"result":[{{"uri":"'"$TARGET"'","range":{{"start":{{"line":1,"character":8}},"end":{{"line":1,"character":11}}}}}}]}}' ;;
      *)
        resp='{{"jsonrpc":"2.0","id":'"$id"',"result":null}}' ;;
    esac
    printf 'Content-Length: %s\r\n\r\n%s' "$(printf '%s' "$resp" | wc -c | tr -d ' ')" "$resp"
  fi
  len=""
  while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    case "$line" in
      Content-Length:*) len=$(printf '%s' "$line" | sed 's/Content-Length:[[:space:]]*//') ;;
      "") break ;;
    esac
  done
done
"#,
        log = log_file.display(),
        target_uri = target_uri,
        delay_cmd = delay_cmd,
    );
    let path = bin_dir.join("pyright");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn daemon_default_stays_syntax_only_while_opt_in_lsp_enriches_and_reuses() {
    let dir = tmp_dir("enrich-and-reuse");
    let root = dir.join("repo");
    let bin = dir.join("bin");
    let log = dir.join("queries.log");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&bin).unwrap();

    fs::write(
        root.join("engine.py"),
        "class Engine:\n    def run(self):\n        return 1\n",
    )
    .unwrap();
    fs::write(
        root.join("caller_a.py"),
        "def invoke_a(e):\n    return e.run()\n",
    )
    .unwrap();
    fs::write(
        root.join("caller_b.py"),
        "def invoke_b(e):\n    return e.run()\n",
    )
    .unwrap();
    write_fake_pyright(&bin, &root.join("engine.py"), &log, 0);

    // 1. Default daemon (lsp_config = None) adds no LanguageServer edges.
    let db_default = dir.join("default.sqlite");
    let store_default = Store::open(&db_default).unwrap();
    for file in ["engine.py", "caller_a.py", "caller_b.py"] {
        store_default
            .enqueue_pending_paths(&[root.join(file).to_string_lossy().into_owned()])
            .unwrap();
    }
    let daemon_default = Daemon::new(Store::open(&db_default).unwrap(), root.clone());
    assert_eq!(daemon_default.drain_pending_batch().unwrap(), 3);
    let default_edges = Store::open(&db_default).unwrap().latest_edges(0.0).unwrap();
    assert!(
        !default_edges
            .iter()
            .any(|e| e.resolution.as_deref() == Some("LanguageServer")),
        "default daemon must remain syntax-only: {default_edges:#?}"
    );
    assert!(
        !log.exists(),
        "default daemon must not spawn any language server"
    );

    // 2. Opt-in LSP daemon enriches both callers in a single committed generation.
    let db_lsp = dir.join("lsp.sqlite");
    let store_lsp = Store::open(&db_lsp).unwrap();
    for file in ["engine.py", "caller_a.py", "caller_b.py"] {
        store_lsp
            .enqueue_pending_paths(&[root.join(file).to_string_lossy().into_owned()])
            .unwrap();
    }
    let lsp_config = LspEnrichmentConfig {
        path_override: Some(bin.clone().into_os_string()),
        ..LspEnrichmentConfig::default()
    };
    let daemon_lsp = Daemon::new(Store::open(&db_lsp).unwrap(), root.clone())
        .with_lsp_config(Some(lsp_config.clone()));
    assert_eq!(daemon_lsp.drain_pending_batch().unwrap(), 3);

    let edges_gen1 = Store::open(&db_lsp).unwrap().latest_edges(0.0).unwrap();
    let lsp_edge_count_1 = edges_gen1
        .iter()
        .filter(|e| e.resolution.as_deref() == Some("LanguageServer"))
        .count();
    assert_eq!(
        lsp_edge_count_1, 2,
        "expected LanguageServer edges for caller_a and caller_b: {edges_gen1:#?}"
    );

    // 3. Edit only caller_b.py and drain again: caller_a.py must be reused
    // from the LSP sidecar cache without re-querying the fake server.
    fs::write(&log, "").unwrap();
    fs::write(
        root.join("caller_b.py"),
        "def invoke_b(e):\n    # edited\n    return e.run()\n",
    )
    .unwrap();
    Store::open(&db_lsp)
        .unwrap()
        .enqueue_pending_paths(&[root.join("caller_b.py").to_string_lossy().into_owned()])
        .unwrap();
    let daemon_lsp_2 =
        Daemon::new(Store::open(&db_lsp).unwrap(), root.clone()).with_lsp_config(Some(lsp_config));
    assert_eq!(daemon_lsp_2.drain_pending_batch().unwrap(), 1);

    let second_log = fs::read_to_string(&log).unwrap();
    assert!(
        !second_log.contains("caller_a.py"),
        "unchanged caller_a.py must reuse cached LSP edges:\n{second_log}"
    );
    assert!(
        second_log.contains("caller_b.py"),
        "changed caller_b.py must be enriched live:\n{second_log}"
    );

    let edges_gen2 = Store::open(&db_lsp).unwrap().latest_edges(0.0).unwrap();
    let lsp_edge_count_2 = edges_gen2
        .iter()
        .filter(|e| e.resolution.as_deref() == Some("LanguageServer"))
        .count();
    assert_eq!(
        lsp_edge_count_2, 2,
        "both reused caller_a and live caller_b LanguageServer edges must be committed: {edges_gen2:#?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// `devmap build` through the daemon asks no language server. A warm entry left by
/// a drain that did must not lend it that drain's edges: the unedited file would
/// keep one and the edited file would not.
#[test]
fn a_build_does_not_mix_in_the_edges_a_drain_asked_a_language_server_for() {
    let dir = tmp_dir("build-after-drain");
    let root = dir.join("repo");
    let bin = dir.join("bin");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&bin).unwrap();
    let files = ["engine.py", "caller_a.py", "caller_b.py"];
    for (file, text) in files.iter().zip([
        "class Engine:\n    def run(self):\n        return 1\n",
        "def invoke_a(e):\n    return e.run()\n",
        "def invoke_b(e):\n    return e.run()\n",
    ]) {
        fs::write(root.join(file), text).unwrap();
    }
    write_fake_pyright(&bin, &root.join("engine.py"), &dir.join("queries.log"), 0);
    let lsp_config = LspEnrichmentConfig {
        path_override: Some(bin.into_os_string()),
        ..LspEnrichmentConfig::default()
    };
    let edges = |db: &Path| -> Vec<String> {
        let mut rows = Store::open(db).unwrap().latest_edges_for_test().unwrap();
        rows.sort();
        rows
    };
    let asked = |db: &Path| {
        Store::open(db)
            .unwrap()
            .latest_edges(0.0)
            .unwrap()
            .iter()
            .filter(|e| e.resolution.as_deref() == Some("LanguageServer"))
            .count()
    };

    let warm_db = dir.join("warm.sqlite");
    let daemon = Daemon::new(Store::open(&warm_db).unwrap(), root.clone())
        .with_lsp_config(Some(lsp_config.clone()));
    Store::open(&warm_db)
        .unwrap()
        .enqueue_pending_paths(&files.map(|file| root.join(file).to_string_lossy().into_owned()))
        .unwrap();
    assert_eq!(daemon.drain_pending_batch().unwrap(), 3);
    assert_eq!(asked(&warm_db), 2, "premise: the drain asked");

    fs::write(
        root.join("caller_b.py"),
        "def invoke_b(e):\n    # edited\n    return e.run()\n",
    )
    .unwrap();
    let built = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(built["warm_cache_hit"], serde_json::json!(true), "{built}");

    let cold_db = dir.join("cold.sqlite");
    Daemon::new(Store::open(&cold_db).unwrap(), root.clone())
        .with_lsp_config(Some(lsp_config))
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(asked(&warm_db), asked(&cold_db));
    assert_eq!(edges(&warm_db), edges(&cold_db));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn daemon_lsp_respects_timeout_and_memory_caps_without_failing_drain() {
    let dir = tmp_dir("caps");
    let root = dir.join("repo");
    let bin = dir.join("bin");
    let log = dir.join("queries.log");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&bin).unwrap();

    fs::write(
        root.join("engine.py"),
        "class Engine:\n    def run(self):\n        return 1\n",
    )
    .unwrap();
    fs::write(
        root.join("caller.py"),
        "def invoke(e):\n    return e.run()\n",
    )
    .unwrap();
    // Server sleeps 3s on definition requests.
    write_fake_pyright(&bin, &root.join("engine.py"), &log, 3);

    // Tight timeout (200ms) aborts LSP pass cleanly and still commits the generation.
    let db_timeout = dir.join("timeout.sqlite");
    let store = Store::open(&db_timeout).unwrap();
    for file in ["engine.py", "caller.py"] {
        store
            .enqueue_pending_paths(&[root.join(file).to_string_lossy().into_owned()])
            .unwrap();
    }
    let timeout_cfg = LspEnrichmentConfig {
        pass_budget: Duration::from_millis(200),
        load_budget: Duration::from_millis(200),
        request_budget: Duration::from_millis(200),
        path_override: Some(bin.clone().into_os_string()),
        ..LspEnrichmentConfig::default()
    };
    let daemon = Daemon::new(Store::open(&db_timeout).unwrap(), root.clone())
        .with_lsp_config(Some(timeout_cfg));
    assert_eq!(daemon.drain_pending_batch().unwrap(), 2);
    let edges = Store::open(&db_timeout).unwrap().latest_edges(0.0).unwrap();
    assert!(
        !edges
            .iter()
            .any(|e| e.resolution.as_deref() == Some("LanguageServer")),
        "timed-out LSP pass must not fabricate edges: {edges:#?}"
    );

    // 1-byte memory cap: the drain still commits on every Unix. The cap reads
    // the server's RSS from /proc, so it is enforced (and the pass aborted
    // without LanguageServer edges) on Linux only, as the matching
    // devmap-resolve unit test is gated.
    let db_mem = dir.join("mem.sqlite");
    let store_mem = Store::open(&db_mem).unwrap();
    for file in ["engine.py", "caller.py"] {
        store_mem
            .enqueue_pending_paths(&[root.join(file).to_string_lossy().into_owned()])
            .unwrap();
    }
    write_fake_pyright(&bin, &root.join("engine.py"), &log, 0);
    let mem_cfg = LspEnrichmentConfig {
        memory_cap_bytes: Some(1),
        path_override: Some(bin.into_os_string()),
        ..LspEnrichmentConfig::default()
    };
    let daemon_mem =
        Daemon::new(Store::open(&db_mem).unwrap(), root.clone()).with_lsp_config(Some(mem_cfg));
    assert_eq!(daemon_mem.drain_pending_batch().unwrap(), 2);
    #[cfg(target_os = "linux")]
    {
        let mem_edges = Store::open(&db_mem).unwrap().latest_edges(0.0).unwrap();
        assert!(
            !mem_edges
                .iter()
                .any(|e| e.resolution.as_deref() == Some("LanguageServer")),
            "memory-capped LSP pass must abort cleanly without adding edges: {mem_edges:#?}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
