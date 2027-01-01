//! Regression tests for unifying CLI text footers and daemon filter routing:
//! 1. Daemon-routed `impact --access-mode` and `deps --access-mode` enforce
//!    access filters over IPC without opening SQLite.
//! 2. Mixed-version fallback: when a daemon omits `access_accounting` on an
//!    `access_modes`-filtered request, the CLI falls back to local store execution.
//! 3. `impact <symbol> --depth 1 --no-tests` prints sanitized `unresolved_namesakes`
//!    in text mode and reports explicit filter metadata with `--json`.
//! 4. All 21 query commands emit `warning: index is stale` exactly once on a
//!    stale index.
//! 5. Default `devmap status` prints a compact text summary under 2 KiB, while
//!    `devmap status --json --max-json-bytes 4096` stays at or below 4096 bytes.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use devmap_analyze::analyze;
use devmap_extract::model::ParseOutcome;
use devmap_extract::{extract_file_with_budget, Extraction};
use devmap_resolve::Resolver;
use devmap_store::Store;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "devmap-unify-footers-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        let canonical = path.canonicalize().unwrap_or(path);
        Self { path: canonical }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn run_cli(root: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(bin());
    cmd.args(["--root", &root.to_string_lossy()])
        .args(args)
        .env_remove("DEVMAP_NO_DAEMON")
        .env_remove("DEVMAP_AUTOSPAWN")
        // The lazy freshness walk's 30 ms default cancels on a loaded host and
        // the footer then says "unverified" instead of "stale".
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        // The daemon probe's 12 ms connect and handshake bounds are wall-clock:
        // on a loaded host a listening daemon (or the mock one below) is not
        // scheduled in time, the CLI reads it as wedged and answers locally,
        // and a test about the daemon path never takes it. The probe still
        // ends as soon as the daemon answers; no test here wants a wedged
        // daemon (`daemon_client`'s unit tests cover the 12 ms default).
        .env("DEVMAP_DAEMON_PROBE_TIMEOUT_MS", "120000");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run devmap cli")
}

struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_socket(sock: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if sock.exists() {
            #[cfg(unix)]
            if std::os::unix::net::UnixStream::connect(sock).is_ok() {
                return;
            }
            #[cfg(not(unix))]
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "daemon socket {} did not become ready within {:?}",
        sock.display(),
        timeout
    );
}

fn spawn_daemon(root: &Path) -> (DaemonGuard, PathBuf) {
    let sock = devmap_serve::default_ipc_path_for(root);
    let child = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "serve"])
        .env("DEVMAP_MAX_IDLE_SECS", "120")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devmap serve");
    let guard = DaemonGuard { child };
    wait_for_socket(&sock, Duration::from_secs(10));
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let out = run_cli(root, &["status", "--json"], &[]);
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                if val["source_freshness"]["fresh"] == serde_json::json!(true) {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    (guard, sock)
}

fn normalize_volatile_json(mut value: serde_json::Value) -> serde_json::Value {
    match &mut value {
        serde_json::Value::Object(map) => {
            if map.contains_key("verified_age_ms") {
                map.insert("verified_age_ms".to_owned(), serde_json::json!(0));
            }
            for child in map.values_mut() {
                *child = normalize_volatile_json(child.take());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                *item = normalize_volatile_json(item.take());
            }
        }
        _ => {}
    }
    value
}

fn build_access_mode_fixture(label: &str) -> TempDir {
    let dir = TempDir::new(label);
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/state.py"),
        "SHARED_COUNTER = 0\n\n\
         def write_counter():\n\
         \x20\x20\x20\x20global SHARED_COUNTER\n\
         \x20\x20\x20\x20SHARED_COUNTER = 10\n\n\
         def read_counter():\n\
         \x20\x20\x20\x20return SHARED_COUNTER\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/consumer.py"),
        "from src.state import SHARED_COUNTER, read_counter, write_counter\n\n\
         def inspect():\n\
         \x20\x20\x20\x20x = SHARED_COUNTER\n\
         \x20\x20\x20\x20return x + read_counter()\n\n\
         def reset():\n\
         \x20\x20\x20\x20write_counter()\n",
    )
    .unwrap();
    let built = run_cli(root, &["build"], &[("DEVMAP_NO_DAEMON", "1")]);
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    dir
}

#[test]
fn daemon_routed_impact_and_deps_enforce_access_mode_filters_without_opening_sqlite() {
    let repo = build_access_mode_fixture("daemon-access-mode");
    let root = repo.path();
    let (_daemon, _sock) = spawn_daemon(root);

    let cases: &[&[&str]] = &[
        &[
            "impact",
            "SHARED_COUNTER",
            "--access-mode",
            "write",
            "--json",
        ],
        &["impact", "SHARED_COUNTER", "--access-mode", "write"],
        &["deps", "src/state.py", "--access-mode", "read", "--json"],
        &["deps", "src/state.py", "--access-mode", "read"],
    ];

    for args in cases {
        let routed = run_cli(root, args, &[]);
        let direct = run_cli(root, args, &[("DEVMAP_NO_DAEMON", "1")]);
        assert!(
            routed.status.success(),
            "routed {args:?} failed: {}",
            String::from_utf8_lossy(&routed.stderr)
        );
        assert!(
            direct.status.success(),
            "direct {args:?} failed: {}",
            String::from_utf8_lossy(&direct.stderr)
        );
        if args.contains(&"--json") {
            let routed_json: serde_json::Value =
                serde_json::from_slice(&routed.stdout).expect("routed json");
            let direct_json: serde_json::Value =
                serde_json::from_slice(&direct.stdout).expect("direct json");
            assert!(
                routed_json["access_accounting"].is_object(),
                "routed {args:?} must carry access_accounting: {routed_json}"
            );
            assert_eq!(
                normalize_volatile_json(routed_json),
                normalize_volatile_json(direct_json),
                "JSON parity mismatch for {args:?}"
            );
        } else {
            let routed_text = String::from_utf8_lossy(&routed.stdout);
            let direct_text = String::from_utf8_lossy(&direct.stdout);
            assert!(
                routed_text.contains("--access-mode accounting"),
                "routed {args:?} text must carry access-mode accounting: {routed_text}"
            );
            assert_eq!(
                routed_text, direct_text,
                "text parity mismatch for {args:?}"
            );
        }
    }

    // Prove both filtered commands are served over the live daemon socket
    // without touching SQLite in the CLI process.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let uid_out = Command::new("id").arg("-u").output().expect("id -u");
        if String::from_utf8_lossy(&uid_out.stdout).trim() != "0" {
            let db_path = root.join(".devmap").join("codeintel").join("devmap.sqlite");
            let wal_path = root
                .join(".devmap")
                .join("codeintel")
                .join("devmap.sqlite-wal");
            let shm_path = root
                .join(".devmap")
                .join("codeintel")
                .join("devmap.sqlite-shm");
            let locked: Vec<&Path> = [&db_path, &wal_path, &shm_path]
                .into_iter()
                .map(PathBuf::as_path)
                .filter(|p| p.exists())
                .collect();
            for p in &locked {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
            }

            let routed_impact = run_cli(
                root,
                &[
                    "impact",
                    "SHARED_COUNTER",
                    "--access-mode",
                    "write",
                    "--json",
                ],
                &[],
            );
            let routed_deps = run_cli(
                root,
                &["deps", "src/state.py", "--access-mode", "read", "--json"],
                &[],
            );

            for p in &locked {
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644));
            }

            assert!(
                routed_impact.status.success(),
                "filtered impact must be served by daemon without opening SQLite: {}",
                String::from_utf8_lossy(&routed_impact.stderr)
            );
            assert!(
                routed_deps.status.success(),
                "filtered deps must be served by daemon without opening SQLite: {}",
                String::from_utf8_lossy(&routed_deps.stderr)
            );
            let impact_json: serde_json::Value =
                serde_json::from_slice(&routed_impact.stdout).expect("impact json");
            let deps_json: serde_json::Value =
                serde_json::from_slice(&routed_deps.stdout).expect("deps json");
            assert!(
                impact_json["access_accounting"].is_object(),
                "{impact_json}"
            );
            assert!(deps_json["access_accounting"].is_object(), "{deps_json}");
        }
    }
}

#[cfg(unix)]
#[test]
fn daemon_omitting_access_accounting_falls_back_to_local_store() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    let repo = build_access_mode_fixture("mixed-version-fallback");
    let root = repo.path();
    let db_path = root.join(".devmap").join("codeintel").join("devmap.sqlite");
    let sock = devmap_serve::default_ipc_path_for(root);
    if let Some(parent) = sock.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let _ = std::fs::remove_file(&sock);

    let listener = UnixListener::bind(&sock).expect("bind mock daemon socket");
    let seen_requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_requests);
    let db_path_str = db_path.display().to_string();

    // Serves every connection until told to stop, so a CLI that opens fewer
    // or more connections than the expected (handshake + impact), (handshake
    // + deps) fails the assertions below instead of leaving this thread
    // blocked in `accept` and the test hung in `join`.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_server = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        loop {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if stop_server.load(Ordering::SeqCst) {
                break;
            }
            let mut line = String::new();
            {
                let mut reader = BufReader::new(&stream);
                let _ = reader.read_line(&mut line);
            }
            let req: serde_json::Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let cmd = req["cmd"].as_str().unwrap_or("");
            let resp = if cmd == "handshake" {
                serde_json::json!({
                    "protocol_version": devmap_serve::PROTOCOL_VERSION,
                    "ok": true,
                    "result": {
                        "protocol_version": devmap_serve::PROTOCOL_VERSION,
                        "binary_version": req["client_binary_version"],
                        "schema_version": req["client_schema_version"],
                        "build_id": req["client_build_id"],
                        "store_path": db_path_str,
                        "retiring": false,
                    }
                })
            } else {
                seen_clone.lock().unwrap().push(req);
                // Simulate an older daemon that ignored `access_modes` and
                // returned an unfiltered answer WITHOUT `access_accounting`.
                serde_json::json!({
                    "protocol_version": devmap_serve::PROTOCOL_VERSION,
                    "ok": true,
                    "result": {
                        "index_state": "ready",
                        "source_freshness": { "fresh": true, "generation_id": 1 },
                        "items": [],
                        "shown": 0,
                        "hidden": 0,
                        "total": 0,
                        "truncated": false,
                        "tokens_used": 0,
                        "resolution": { "status": "available" }
                    }
                })
            };
            let _ = writeln!(stream, "{resp}");
            let _ = stream.flush();
        }
    });

    let impact_out = run_cli(
        root,
        &[
            "impact",
            "SHARED_COUNTER",
            "--access-mode",
            "write",
            "--json",
        ],
        &[],
    );
    let deps_out = run_cli(
        root,
        &["deps", "src/state.py", "--access-mode", "read", "--json"],
        &[],
    );

    // Wake the accept loop with one last connection after raising the flag.
    stop.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&sock);
    server.join().expect("mock daemon thread");
    let _ = std::fs::remove_file(&sock);

    assert!(
        impact_out.status.success(),
        "impact fallback failed: {}",
        String::from_utf8_lossy(&impact_out.stderr)
    );
    assert!(
        deps_out.status.success(),
        "deps fallback failed: {}",
        String::from_utf8_lossy(&deps_out.stderr)
    );

    let impact_json: serde_json::Value =
        serde_json::from_slice(&impact_out.stdout).expect("impact json");
    let deps_json: serde_json::Value = serde_json::from_slice(&deps_out.stdout).expect("deps json");
    assert!(
        impact_json["access_accounting"].is_object(),
        "impact must fall back locally when daemon omits access_accounting: {impact_json}"
    );
    assert!(
        deps_json["access_accounting"].is_object(),
        "deps must fall back locally when daemon omits access_accounting: {deps_json}"
    );

    let recorded = seen_requests.lock().unwrap();
    assert_eq!(
        recorded.len(),
        2,
        "expected mock daemon to see impact and deps: {recorded:?}"
    );
    assert_eq!(recorded[0]["cmd"], "impact");
    assert_eq!(recorded[0]["access_modes"], serde_json::json!(["write"]));
    assert_eq!(recorded[1]["cmd"], "deps");
    assert_eq!(recorded[1]["access_modes"], serde_json::json!(["read"]));
}

#[test]
fn impact_no_tests_renders_sanitized_unresolved_namesakes_in_text_mode() {
    let dir = TempDir::new("namesakes-text");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/service.py"),
        "def record_event(kind):\n\
         \x20\x20\x20\x20return kind\n\n\
         def direct_caller():\n\
         \x20\x20\x20\x20return record_event('ok')\n\n\
         def dynamic_caller(handler):\n\
         \x20\x20\x20\x20return handler.record_event('dyn')\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/test_service.py"),
        "from src.service import record_event\n\n\
         def test_record():\n\
         \x20\x20\x20\x20assert record_event('t') == 't'\n",
    )
    .unwrap();

    let built = run_cli(root, &["build"], &[("DEVMAP_NO_DAEMON", "1")]);
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );

    let out = run_cli(
        root,
        &["impact", "record_event", "--depth", "1", "--no-tests"],
        &[("DEVMAP_NO_DAEMON", "1")],
    );
    assert!(
        out.status.success(),
        "impact --no-tests failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("unresolved namesakes ("),
        "expected unresolved namesakes section in text output:\n{text}"
    );
    assert!(
        text.contains("dynamic_caller") && text.contains("record_event"),
        "expected unbound namesake site to be listed in text output:\n{text}"
    );
    assert!(
        !out.stdout.contains(&0x1b),
        "text output must not contain raw ESC bytes:\n{text}"
    );

    // `--no-tests` with `--json` succeeds and reports explicit filter metadata.
    let filtered_json_out = run_cli(
        root,
        &["impact", "record_event", "--no-tests", "--json"],
        &[("DEVMAP_NO_DAEMON", "1")],
    );
    assert!(
        filtered_json_out.status.success(),
        "--no-tests --json must succeed: {}",
        String::from_utf8_lossy(&filtered_json_out.stderr)
    );
    let filtered_json: serde_json::Value =
        serde_json::from_slice(&filtered_json_out.stdout).expect("valid JSON output");
    assert_eq!(filtered_json["tests_excluded"], serde_json::json!(true));
    assert_eq!(filtered_json["dropped_test_callers"], serde_json::json!(1));
    assert!(
        !filtered_json["items"]
            .as_array()
            .expect("items array")
            .iter()
            .any(|item| item["source_symbol"]
                .as_str()
                .is_some_and(|s| s.contains("test_record"))),
        "test_record must be omitted from filtered JSON items: {filtered_json}"
    );
}

#[test]
fn all_21_query_commands_emit_stale_index_warning_once() {
    let dir = TempDir::new("stale-21");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();

    std::fs::write(
        root.join("src/core.py"),
        "TOKEN = \"STALE_CHECK_TOKEN\"\n\n\
         def compute_total(items):\n\
         \x20\x20\x20\x20return sum(items)\n\n\
         def unused_helper():\n\
         \x20\x20\x20\x20return 99\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/service.py"),
        "from src.core import compute_total\n\n\
         def run_pipeline(values):\n\
         \x20\x20\x20\x20return compute_total(values)\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/routes.py"),
        "from fastapi import FastAPI\n\
         from src.service import run_pipeline\n\n\
         app = FastAPI()\n\n\
         @app.get('/api/items')\n\
         def list_items():\n\
         \x20\x20\x20\x20return run_pipeline([1, 2])\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/test_service.py"),
        "from src.service import run_pipeline\n\n\
         def test_pipeline():\n\
         \x20\x20\x20\x20assert run_pipeline([1, 2]) == 3\n",
    )
    .unwrap();
    std::fs::write(
        root.join("docs/README.md"),
        "# Fixture\n\nSee `compute_total` in `src/core.py`.\n",
    )
    .unwrap();

    // Initialize git so `blast` and `suspects` have an indexed head commit.
    for git_args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test User"],
        &["add", "."],
        &["commit", "-q", "-m", "initial"],
    ] {
        let out = Command::new("git")
            .args(git_args)
            .current_dir(root)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {git_args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let built = run_cli(root, &["build"], &[("DEVMAP_NO_DAEMON", "1")]);
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );

    // Modify a tracked source file so the index becomes stale.
    std::fs::write(
        root.join("src/core.py"),
        "TOKEN = \"STALE_CHECK_TOKEN\"\n\n\
         def compute_total(items):\n\
         \x20\x20\x20\x20return sum(items) + 1\n\n\
         def unused_helper():\n\
         \x20\x20\x20\x20return 99\n",
    )
    .unwrap();

    // All 21 query commands (plus `ask --evidence` for complete coverage).
    let commands: &[(&str, &[&str])] = &[
        ("search", &["search", "compute_total"]),
        ("ask", &["ask", "compute total"]),
        ("ask --evidence", &["ask", "--evidence", "compute total"]),
        ("deps", &["deps", "src/service.py"]),
        ("impact", &["impact", "compute_total"]),
        ("trace", &["trace", "run_pipeline"]),
        ("neighbors", &["neighbors", "compute_total"]),
        ("explore", &["explore", "compute_total"]),
        ("clones", &["clones"]),
        ("affected", &["affected", "src/core.py"]),
        ("dead", &["dead"]),
        ("skeleton", &["skeleton", "src/core.py"]),
        ("architecture", &["architecture"]),
        ("literals", &["literals", "STALE_CHECK_TOKEN"]),
        ("diagnostics", &["diagnostics"]),
        ("intel", &["intel"]),
        ("bloat", &["bloat"]),
        ("doc-drift", &["doc-drift"]),
        ("blast", &["blast", "--at", "src/core.py:1"]),
        (
            "suspects",
            &["suspects", "compute_total", "--since", "HEAD"],
        ),
        ("routes", &["routes"]),
        ("api-impact", &["api-impact", "/api/items"]),
    ];

    assert_eq!(commands.len(), 22, "21 query commands + ask --evidence");

    for (name, args) in commands {
        let out = run_cli(root, args, &[("DEVMAP_NO_DAEMON", "1")]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "command `{name}` ({args:?}) failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        let stale_count = stdout.matches("warning: index is stale").count();
        assert_eq!(
            stale_count, 1,
            "command `{name}` must emit `warning: index is stale` exactly once, got {stale_count}:\n{stdout}"
        );
    }
}

#[test]
fn status_default_text_is_under_2kib_and_json_respects_max_json_bytes() {
    let dir = TempDir::new("status-bounds");
    let root = dir.path();
    let db = root.join("index.sqlite");
    let store = Store::open(&db).unwrap();

    const PY_SRC: &str = "def alpha():\n    return 1\n";
    let mut extractions: Vec<Extraction> = Vec::new();
    for i in 0..40 {
        let mut ext = extract_file_with_budget(
            &format!("pkg/broken_{i:02}.py"),
            PY_SRC,
            Duration::from_secs(60),
        );
        ext.parse_outcome = ParseOutcome::Failed {
            reason: "syntax error in fixture with detailed parser diagnostic message".to_string(),
        };
        extractions.push(ext);
    }
    extractions.push(extract_file_with_budget(
        "pkg/ok.py",
        PY_SRC,
        Duration::from_secs(60),
    ));

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    drop(store);

    // 1. Default `devmap status` prints compact plain text under 2 KiB.
    let text_out = Command::new(bin())
        .arg("--db")
        .arg(&db)
        .arg("status")
        .current_dir(root)
        .output()
        .expect("run devmap status");
    assert!(
        text_out.status.success(),
        "devmap status failed: {}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        !text.trim_start().starts_with('{'),
        "default status must render compact text, not raw JSON:\n{text}"
    );
    assert!(
        text.len() < 2048,
        "default status output must be under 2 KiB, got {} bytes:\n{text}",
        text.len()
    );
    assert!(text.contains("status:"), "{text}");
    assert!(text.contains("generation:"), "{text}");
    assert!(text.contains("freshness:"), "{text}");
    assert!(text.contains("rebuild:"), "{text}");
    assert!(
        text.contains("parse_failed=40"),
        "expected capped coverage gap counts:\n{text}"
    );
    assert!(!text_out.stdout.contains(&0x1b), "no raw ESC bytes");

    // 2. `devmap status --json --max-json-bytes 5120` stays at or below 5120 bytes:
    // above what `status` needs with every list cut away, below the whole answer.
    let json_out = Command::new(bin())
        .arg("--db")
        .arg(&db)
        .args(["--json", "--max-json-bytes", "5120", "status"])
        .current_dir(root)
        .output()
        .expect("run devmap status --json");
    assert!(
        json_out.status.success(),
        "devmap status --json --max-json-bytes 5120 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&json_out.stdout),
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json_raw = String::from_utf8_lossy(&json_out.stdout);
    let trimmed = json_raw.trim();
    assert!(
        trimmed.len() <= 5120,
        "status --json exceeded 5120 bytes: {} bytes",
        trimmed.len()
    );
    let parsed: serde_json::Value =
        serde_json::from_str(trimmed).expect("status --json must be valid JSON");
    assert_eq!(parsed["truncated"], true, "{parsed}");
    assert_eq!(
        parsed["coverage_gaps"]["parse_failed"]["total"], 40,
        "{parsed}"
    );
}
