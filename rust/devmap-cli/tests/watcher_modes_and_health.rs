//! End-to-end CLI tests for `devmap serve` watcher modes, watch-descriptor
//! budgets, environment overrides, and `devmap status` watcher health reporting.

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
            "devmap-watcher-modes-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp repo dir");
        Self {
            path: path.canonicalize().unwrap_or(path),
        }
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

struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
        .env_remove("DEVMAP_WATCH_MODE")
        .env_remove("DEVMAP_MAX_WATCH_DIRS");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run devmap cli")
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

fn build_repo(label: &str, extra_dirs: usize) -> TempDir {
    let dir = TempDir::new(label);
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/core.py"), "def alpha():\n    return 1\n").unwrap();
    for i in 0..extra_dirs {
        std::fs::create_dir_all(root.join(format!("pkg_{i}"))).unwrap();
    }
    let out = run_cli(root, &["build"], &[("DEVMAP_NO_DAEMON", "1")]);
    assert!(
        out.status.success(),
        "devmap build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir
}

#[test]
fn serve_rejects_invalid_watch_mode_and_zero_max_watch_dirs_at_startup() {
    let repo = build_repo("invalid-flags", 0);
    let root = repo.path();

    let bad_mode = run_cli(
        root,
        &["serve", "--watch-mode", "bogus", "--print-socket-path"],
        &[],
    );
    assert!(
        !bad_mode.status.success(),
        "invalid --watch-mode must fail fast"
    );

    let zero_budget = run_cli(
        root,
        &["serve", "--max-watch-dirs", "0", "--print-socket-path"],
        &[],
    );
    assert!(
        !zero_budget.status.success(),
        "--max-watch-dirs 0 must fail fast"
    );
}

#[test]
fn serve_watch_mode_poll_reports_poll_health_and_detects_edits() {
    let repo = build_repo("poll-cli", 0);
    let root = repo.path();
    let sock = devmap_serve::default_ipc_path_for(root);

    let child = Command::new(bin())
        .args([
            "--root",
            &root.to_string_lossy(),
            "serve",
            "--watch-mode",
            "poll",
        ])
        .env("DEVMAP_MAX_IDLE_SECS", "120")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devmap serve --watch-mode poll");
    let _guard = DaemonGuard { child };
    wait_for_socket(&sock, Duration::from_secs(10));

    // JSON status from live daemon reports watcher health in poll mode.
    let status_json_out = run_cli(root, &["status", "--json"], &[]);
    assert!(status_json_out.status.success());
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_json_out.stdout).expect("parse status json");
    let watcher = &status_json["watcher"];
    assert_eq!(watcher["mode"], serde_json::json!("poll"));
    assert_eq!(watcher["watched_dirs"], serde_json::json!(0));
    assert!(
        watcher["degraded_reason"]
            .as_str()
            .is_some_and(|r| !r.is_empty()),
        "expected degraded_reason in poll mode: {watcher}"
    );

    // Human text status displays watcher mode and degraded reason.
    let status_text_out = run_cli(root, &["status"], &[]);
    assert!(status_text_out.status.success());
    let status_text = String::from_utf8_lossy(&status_text_out.stdout);
    assert!(
        status_text.contains("watcher: poll (watched_dirs=0"),
        "expected watcher poll line in text output: {status_text}"
    );

    // `--no-daemon` omits daemon-only watcher fields.
    let no_daemon_out = run_cli(root, &["--no-daemon", "status", "--json"], &[]);
    assert!(no_daemon_out.status.success());
    let no_daemon_json: serde_json::Value =
        serde_json::from_slice(&no_daemon_out.stdout).expect("parse --no-daemon status json");
    assert!(
        no_daemon_json.get("watcher").is_none(),
        "--no-daemon must omit watcher field"
    );

    // Edit a file and verify the poll-mode daemon indexes the new symbol.
    std::fs::write(
        root.join("src/core.py"),
        "def alpha():\n    return 1\n\ndef poll_detected_symbol():\n    return 42\n",
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut found = false;
    while Instant::now() < deadline {
        let search = run_cli(root, &["search", "poll_detected_symbol", "--json"], &[]);
        if search.status.success()
            && String::from_utf8_lossy(&search.stdout).contains("poll_detected_symbol")
        {
            found = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    assert!(
        found,
        "poll-mode daemon did not detect and index poll_detected_symbol"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn serve_max_watch_dirs_exceeded_switches_to_poll_and_reports_degraded_status() {
    let repo = build_repo("budget-cli", 5);
    let root = repo.path();
    let sock = devmap_serve::default_ipc_path_for(root);

    let child = Command::new(bin())
        .args([
            "--root",
            &root.to_string_lossy(),
            "serve",
            "--max-watch-dirs",
            "2",
        ])
        .env("DEVMAP_MAX_IDLE_SECS", "120")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devmap serve --max-watch-dirs 2");
    let _guard = DaemonGuard { child };
    wait_for_socket(&sock, Duration::from_secs(10));

    let status_json_out = run_cli(root, &["status", "--json"], &[]);
    assert!(status_json_out.status.success());
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_json_out.stdout).expect("parse status json");
    let watcher = &status_json["watcher"];
    assert_eq!(watcher["mode"], serde_json::json!("poll"));
    assert_eq!(watcher["watched_dirs"], serde_json::json!(0));
    assert_eq!(watcher["max_watch_dirs"], serde_json::json!(2));
    assert!(
        watcher["degraded_reason"]
            .as_str()
            .is_some_and(|r| r.contains("budget exceeded")),
        "expected budget exceeded degraded_reason: {watcher}"
    );

    let status_text_out = run_cli(root, &["status"], &[]);
    assert!(status_text_out.status.success());
    let status_text = String::from_utf8_lossy(&status_text_out.stdout);
    assert!(
        status_text.contains("watcher: poll (watched_dirs=0/2)")
            && status_text.contains("budget exceeded"),
        "expected watcher poll + budget reason in text output: {status_text}"
    );
}

#[test]
fn serve_env_overrides_watch_mode_and_max_watch_dirs() {
    let repo = build_repo("env-overrides", 0);
    let root = repo.path();
    let sock = devmap_serve::default_ipc_path_for(root);

    let child = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "serve"])
        .env("DEVMAP_MAX_IDLE_SECS", "120")
        .env("DEVMAP_WATCH_MODE", "poll")
        .env("DEVMAP_MAX_WATCH_DIRS", "77")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devmap serve with env overrides");
    let _guard = DaemonGuard { child };
    wait_for_socket(&sock, Duration::from_secs(10));

    let status_json_out = run_cli(root, &["status", "--json"], &[]);
    assert!(status_json_out.status.success());
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_json_out.stdout).expect("parse status json");
    let watcher = &status_json["watcher"];
    assert_eq!(watcher["mode"], serde_json::json!("poll"));
    assert_eq!(watcher["max_watch_dirs"], serde_json::json!(77));
}
