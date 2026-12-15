//! End-to-end integration tests for CLI daemon socket routing:
//! - Byte-for-byte JSON and text parity across all 7 read commands (`impact`,
//!   `affected`, `trace`, `deps`, `explore`, `search`, `status`).
//! - Proof that routed CLI invocations do not open SQLite.
//! - Transparent local fallback on stale sockets, wedged listeners, and
//!   `--no-daemon` / `DEVMAP_NO_DAEMON=1`.
//! - Outdated daemon handshake detection + clean self-retirement.
//! - Opt-in `DEVMAP_AUTOSPAWN=1` lifecycle governed by `DEVMAP_MAX_IDLE_SECS`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "devmap-cli-routing-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp repo dir");
        Self { path }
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

fn build_fixture_repo(label: &str) -> TempDir {
    let dir = TempDir::new(label);
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/core.py"),
        "def compute_total(items):\n    return sum(items)\n\ndef helper_scale(x):\n    return compute_total([x, x])\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/service.py"),
        "from src.core import compute_total, helper_scale\n\ndef run_pipeline(values):\n    base = compute_total(values)\n    return helper_scale(base)\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/test_service.py"),
        "from src.service import run_pipeline\n\ndef test_pipeline():\n    assert run_pipeline([1, 2]) == 6\n",
    )
    .unwrap();

    let out = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "build"])
        .env("DEVMAP_NO_DAEMON", "1")
        .output()
        .expect("run devmap build");
    assert!(
        out.status.success(),
        "devmap build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    dir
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
    // Wait for the daemon's initial reconciliation sweep to settle so
    // `source_freshness` is deterministic between routed and direct runs.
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

fn run_cli(root: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(bin());
    cmd.args(["--root", &root.to_string_lossy()])
        .args(args)
        .env_remove("DEVMAP_NO_DAEMON")
        .env_remove("DEVMAP_AUTOSPAWN");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run devmap cli")
}

/// Normalize strictly time-varying wall-clock fields (`verified_age_ms`) so
/// daemon-routed and direct local runs can be compared deterministically.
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

#[test]
fn daemon_routed_commands_match_no_daemon_output_for_all_seven_read_commands() {
    let repo = build_fixture_repo("parity");
    let root = repo.path();
    let (_daemon, _sock) = spawn_daemon(root);

    let cases: &[&[&str]] = &[
        &["impact", "compute_total", "--json"],
        &["impact", "compute_total"],
        &["impact", "compute_total", "--layers", "--json"],
        &[
            "impact",
            "compute_total",
            "--min-rung",
            "deterministic",
            "--json",
        ],
        &["affected", "src/core.py", "--json"],
        &["affected", "src/core.py"],
        &["trace", "run_pipeline", "--json"],
        &["trace", "run_pipeline"],
        &["trace", "run_pipeline", "compute_total", "--json"],
        &["deps", "src/service.py", "--json"],
        &["deps", "src/service.py"],
        &["explore", "run_pipeline", "--json"],
        &["explore", "run_pipeline"],
        &["search", "compute", "--json"],
        &["search", "compute"],
        &["search", "compute_total", "--semantic", "--json"],
        &["status", "--json"],
        &["status"],
    ];

    for args in cases {
        let routed = run_cli(root, args, &[]);
        let direct = run_cli(root, args, &[("DEVMAP_NO_DAEMON", "1")]);
        assert!(
            routed.status.success(),
            "routed {:?} failed: stderr={}",
            args,
            String::from_utf8_lossy(&routed.stderr)
        );
        assert!(
            direct.status.success(),
            "direct {:?} failed: stderr={}",
            args,
            String::from_utf8_lossy(&direct.stderr)
        );

        let is_json = args.contains(&"--json");
        if is_json {
            let routed_json: serde_json::Value =
                serde_json::from_slice(&routed.stdout).expect("routed stdout json");
            let direct_json: serde_json::Value =
                serde_json::from_slice(&direct.stdout).expect("direct stdout json");
            assert_eq!(
                normalize_volatile_json(routed_json),
                normalize_volatile_json(direct_json),
                "JSON parity mismatch for {:?}",
                args
            );
        } else {
            assert_eq!(
                String::from_utf8_lossy(&routed.stdout),
                String::from_utf8_lossy(&direct.stdout),
                "text parity mismatch for {:?}",
                args
            );
        }
    }
}

#[test]
fn impact_access_mode_routed_matches_no_daemon_json_and_text() {
    let repo = build_fixture_repo("impact-access-mode");
    let root = repo.path();
    let (_daemon, _sock) = spawn_daemon(root);

    // JSON parity: routed `impact --access-mode write` must match DEVMAP_NO_DAEMON=1,
    // carry `access_accounting`, and exclude non-write callers.
    let json_args = &[
        "impact",
        "compute_total",
        "--access-mode",
        "write",
        "--json",
    ];
    let routed_json_out = run_cli(root, json_args, &[]);
    let direct_json_out = run_cli(root, json_args, &[("DEVMAP_NO_DAEMON", "1")]);
    assert!(
        routed_json_out.status.success(),
        "routed {:?} failed: stderr={}",
        json_args,
        String::from_utf8_lossy(&routed_json_out.stderr)
    );
    assert!(
        direct_json_out.status.success(),
        "direct {:?} failed: stderr={}",
        json_args,
        String::from_utf8_lossy(&direct_json_out.stderr)
    );

    let routed_json: serde_json::Value =
        serde_json::from_slice(&routed_json_out.stdout).expect("routed stdout json");
    let direct_json: serde_json::Value =
        serde_json::from_slice(&direct_json_out.stdout).expect("direct stdout json");
    assert_eq!(
        normalize_volatile_json(routed_json.clone()),
        normalize_volatile_json(direct_json),
        "JSON parity mismatch for {:?}",
        json_args
    );
    let accounting = routed_json
        .get("access_accounting")
        .and_then(serde_json::Value::as_object)
        .expect("routed impact --access-mode must include access_accounting");
    assert!(
        accounting
            .get("filtered_out")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            > 0,
        "expected non-write callers to be filtered out, got accounting={accounting:?}"
    );
    let items = routed_json
        .get("items")
        .and_then(serde_json::Value::as_array)
        .expect("items array");
    assert!(
        items.is_empty(),
        "expected non-write callers to be excluded from items, got {items:?}"
    );

    // Text parity: byte-for-byte match with DEVMAP_NO_DAEMON=1, showing
    // access-mode accounting and excluding non-write callers.
    let text_args = &["impact", "compute_total", "--access-mode", "write"];
    let routed_text_out = run_cli(root, text_args, &[]);
    let direct_text_out = run_cli(root, text_args, &[("DEVMAP_NO_DAEMON", "1")]);
    assert!(
        routed_text_out.status.success(),
        "routed {:?} failed: stderr={}",
        text_args,
        String::from_utf8_lossy(&routed_text_out.stderr)
    );
    assert!(
        direct_text_out.status.success(),
        "direct {:?} failed: stderr={}",
        text_args,
        String::from_utf8_lossy(&direct_text_out.stderr)
    );
    let routed_text = String::from_utf8_lossy(&routed_text_out.stdout);
    let direct_text = String::from_utf8_lossy(&direct_text_out.stdout);
    assert_eq!(
        routed_text, direct_text,
        "text parity mismatch for {:?}",
        text_args
    );
    assert!(
        routed_text.contains("--access-mode accounting"),
        "expected access-mode accounting note in text output, got:\n{routed_text}"
    );
    assert!(
        !routed_text.contains("helper_scale") && !routed_text.contains("run_pipeline"),
        "expected non-write callers to be excluded from text output, got:\n{routed_text}"
    );
}

#[cfg(unix)]
#[test]
fn routed_cli_does_not_open_sqlite_when_daemon_serves_the_query() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses chmod 000 permissions on Unix; skip the permission-based
    // check only if running as uid 0.
    let uid_out = Command::new("id").arg("-u").output().expect("id -u");
    if String::from_utf8_lossy(&uid_out.stdout).trim() == "0" {
        return;
    }

    let repo = build_fixture_repo("no-sqlite");
    let root = repo.path();
    let (_daemon, _sock) = spawn_daemon(root);

    // Warm one query so the daemon holds an open SQLite handle.
    let warm = run_cli(root, &["status", "--json"], &[]);
    assert!(warm.status.success());

    let db_path = root.join(".devmap").join("codeintel").join("devmap.sqlite");
    let wal_path = root
        .join(".devmap")
        .join("codeintel")
        .join("devmap.sqlite-wal");
    let shm_path = root
        .join(".devmap")
        .join("codeintel")
        .join("devmap.sqlite-shm");
    assert!(db_path.exists(), "expected store at {}", db_path.display());
    let locked_paths: Vec<&Path> = [&db_path, &wal_path, &shm_path]
        .into_iter()
        .map(PathBuf::as_path)
        .filter(|p| p.exists())
        .collect();

    for p in &locked_paths {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
    }

    let routed_impact = run_cli(root, &["impact", "compute_total", "--json"], &[]);
    let routed_affected = run_cli(root, &["affected", "src/core.py", "--json"], &[]);
    let routed_status = run_cli(root, &["status", "--json"], &[]);
    let direct_impact = run_cli(
        root,
        &["--no-daemon", "impact", "compute_total", "--json"],
        &[],
    );

    // Restore permissions before asserting so tempdir cleanup always succeeds.
    for p in &locked_paths {
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644));
    }

    assert!(
        routed_impact.status.success(),
        "routed impact must succeed without opening SQLite: {}",
        String::from_utf8_lossy(&routed_impact.stderr)
    );
    assert!(
        routed_affected.status.success(),
        "routed affected must succeed without opening SQLite: {}",
        String::from_utf8_lossy(&routed_affected.stderr)
    );
    assert!(
        routed_status.status.success(),
        "routed status must succeed without opening SQLite: {}",
        String::from_utf8_lossy(&routed_status.stderr)
    );
    assert!(
        !direct_impact.status.success(),
        "--no-daemon must attempt to open SQLite and fail under chmod 000"
    );
}

#[cfg(unix)]
#[test]
fn stale_and_wedged_sockets_fall_back_cleanly_to_local_sqlite() {
    let repo = build_fixture_repo("fallback");
    let root = repo.path();
    let sock = devmap_serve::default_ipc_path_for(root);

    // 1. Stale socket file left behind after a killed daemon.
    if let Some(parent) = sock.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    {
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        // Dropping the listener without removing the file leaves a stale socket.
    }
    assert!(sock.exists(), "stale socket file should exist");
    let stale_out = run_cli(root, &["impact", "compute_total", "--json"], &[]);
    assert!(
        stale_out.status.success(),
        "stale socket must fall back cleanly: {}",
        String::from_utf8_lossy(&stale_out.stderr)
    );
    let _ = std::fs::remove_file(&sock);

    // 2. Wedged listener that accepts connections and never writes a response.
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let _accept_thread = std::thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            std::thread::sleep(Duration::from_secs(5));
        }
    });
    let started = Instant::now();
    let wedged_out = run_cli(root, &["impact", "compute_total", "--json"], &[]);
    let elapsed = started.elapsed();
    assert!(
        wedged_out.status.success(),
        "wedged socket must fall back cleanly: {}",
        String::from_utf8_lossy(&wedged_out.stderr)
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "wedged socket fallback should not hang (took {:?})",
        elapsed
    );
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn outdated_daemon_build_id_triggers_clean_retirement_and_local_fallback() {
    let repo = build_fixture_repo("outdated");
    let root = repo.path();
    let sock = devmap_serve::default_ipc_path_for(root);

    // Run an in-process daemon advertising a deliberately stale build ID.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let daemon_root = root.canonicalize().expect("canonical root");
    let db_path = daemon_root
        .join(".devmap")
        .join("codeintel")
        .join("devmap.sqlite");
    assert!(db_path.exists(), "expected store at {}", db_path.display());
    let daemon_sock = sock.clone();
    let handle = rt.spawn(async move {
        let store = devmap_store::Store::open(&db_path)?;
        let daemon = devmap_serve::Daemon::new(store, daemon_root)
            .with_build_id("stale-outdated-build-id-0000")
            .with_store_path(db_path)
            .with_ipc_path(daemon_sock);
        daemon.run_loop().await
    });

    wait_for_socket(&sock, Duration::from_secs(10));

    // CLI has the real compiled DEVMAP_BUILD_ID -> handshake reports mismatch,
    // daemon retires, and CLI falls back locally and succeeds.
    let out = run_cli(root, &["status", "--json"], &[]);
    assert!(
        out.status.success(),
        "CLI must succeed via fallback on outdated daemon: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Wait for the daemon task to finish cleanly.
    let daemon_result = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(5), handle).await })
        .expect("outdated daemon must retire promptly")
        .expect("daemon task must not panic");
    assert!(
        daemon_result.is_ok(),
        "outdated daemon must exit cleanly: {:?}",
        daemon_result
    );
    assert!(
        !sock.exists(),
        "retired daemon must unlink its socket file {}",
        sock.display()
    );
}

#[test]
fn autospawn_starts_daemon_on_first_miss_and_retires_after_idle_timeout() {
    let repo = build_fixture_repo("autospawn");
    let root = repo.path();
    let sock = devmap_serve::default_ipc_path_for(root);
    assert!(!sock.exists(), "socket must not exist before autospawn");

    // First CLI miss with DEVMAP_AUTOSPAWN=1 triggers background daemon start
    // while answering the query immediately.
    let first = run_cli(
        root,
        &["status", "--json"],
        // `CI` is emptied for this child: autospawn is switched off wherever
        // `CI` is set, so under a CI runner the daemon this test waits for was
        // never started and the test could only time out.
        &[
            ("DEVMAP_AUTOSPAWN", "1"),
            ("DEVMAP_MAX_IDLE_SECS", "2"),
            ("CI", ""),
        ],
    );
    assert!(
        first.status.success(),
        "first autospawn CLI call failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    // The auto-spawned daemon should bind its socket shortly after.
    wait_for_socket(&sock, Duration::from_secs(10));

    // Second call routes over the newly spawned daemon socket.
    let second = run_cli(root, &["impact", "compute_total", "--json"], &[]);
    assert!(
        second.status.success(),
        "second call routed through auto-spawned daemon failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    // After DEVMAP_MAX_IDLE_SECS=2 elapses, the daemon exits cleanly and
    // removes its socket file.
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && sock.exists() {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !sock.exists(),
        "auto-spawned daemon did not retire after idle timeout (socket {} still exists)",
        sock.display()
    );
}
