//! Integration tests for default Format-3 stacked worktree seeding and
//! stacked-lane `devmap serve` daemon support:
//! - Plain `devmap seed` defaults to Format-3 stacked provisioning
//!   (`stack_lease.json` created, `devmap.sqlite` absent), `--stacked` remains
//!   accepted, and `--standalone` materializes a full `devmap.sqlite`.
//! - Exact JSON query parity between stacked and standalone worktrees on CLI
//!   (`status`, `explore`, `impact`, `ask`) — both clean and after live edits.
//! - `devmap serve` in a stacked worktree starts cleanly without creating
//!   `devmap.sqlite`, answers IPC queries (`status`, `explore`, `impact`, `ask`)
//!   with exact JSON parity against a standalone `devmap serve` daemon, and
//!   watches/drains live edits into `delta.sqlite` via `sync_worktree()`.
//! - When a stacked lane rebases to standalone during a daemon drain, `Daemon`
//!   retires cleanly without leaving a stale socket or corrupting the rebased
//!   `devmap.sqlite`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: stdout={} stderr={}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn run_devmap(root: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(["--root", &root.to_string_lossy()])
        .args(args)
        .env("DEVMAP_NO_DAEMON", "1")
        .output()
        .expect("run devmap")
}

fn run_devmap_json(root: &Path, args: &[&str]) -> Value {
    let mut full_args = vec!["--json"];
    full_args.extend_from_slice(args);
    let out = run_devmap(root, &full_args);
    assert!(
        out.status.success(),
        "devmap {full_args:?} in {} failed: stdout={} stderr={}",
        root.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!("invalid JSON from devmap {full_args:?}: {err}\nstdout={stdout}")
    })
}

struct WorktreeFixture {
    base: PathBuf,
    main: PathBuf,
}

impl WorktreeFixture {
    fn new(tag: &str) -> Self {
        let base = crate::testdir::create(&format!("stacked-parity-{tag}"))
            .canonicalize()
            .unwrap();
        let main = base.join("main");
        fs::create_dir_all(main.join("src")).unwrap();
        git(&main, &["init", "-b", "main"]);
        git(&main, &["config", "user.email", "test@devcouncil.dev"]);
        git(&main, &["config", "user.name", "Test"]);
        fs::write(main.join(".gitignore"), ".devmap/\n.devcouncil/\n").unwrap();
        fs::write(
            main.join("src/core.py"),
            "def compute_total(items):\n    return sum(items)\n\ndef helper_scale(x):\n    return compute_total([x, x])\n",
        )
        .unwrap();
        fs::write(
            main.join("src/service.py"),
            "from src.core import compute_total, helper_scale\n\ndef run_pipeline(values):\n    base = compute_total(values)\n    return helper_scale(base)\n",
        )
        .unwrap();
        fs::write(
            main.join("src/test_service.py"),
            "from src.service import run_pipeline\n\ndef test_pipeline():\n    assert run_pipeline([1, 2]) == 6\n",
        )
        .unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-m", "initial"]);

        let build = run_devmap(&main, &["--json", "build", "--repo-map"]);
        assert!(
            build.status.success(),
            "main build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        Self { base, main }
    }

    fn add_worktree(&self, name: &str, branch: &str) -> PathBuf {
        let wt = self.base.join(name);
        git(
            &self.main,
            &["worktree", "add", "-b", branch, wt.to_str().unwrap()],
        );
        wt.canonicalize().unwrap()
    }
}

impl Drop for WorktreeFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// Normalize path-specific / mode-specific metadata fields so semantic JSON
/// outputs from stacked and standalone worktrees can be compared for exact
/// equality.
fn strip_ephemeral_fields(val: &mut Value) {
    match val {
        Value::Object(map) => {
            map.remove("source_freshness");
            map.remove("freshness");
            map.remove("generation_id");
            for v in map.values_mut() {
                strip_ephemeral_fields(v);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_ephemeral_fields(v);
            }
        }
        _ => {}
    }
}

fn normalize_status(mut val: Value) -> Value {
    if let Some(obj) = val.as_object_mut() {
        obj.remove("repository");
        obj.remove("db_path");
        obj.remove("stacked");
        obj.remove("artifacts");
        obj.remove("cache_sync");
        obj.remove("generation_id");
    }
    strip_ephemeral_fields(&mut val);
    val
}

fn normalize_query(mut val: Value) -> Value {
    if let Some(obj) = val.as_object_mut() {
        obj.remove("repository");
        obj.remove("incompleteness_reason");
        obj.remove("timing_ms");
        obj.remove("elapsed_ms");
        if let Some(msg) = obj.get("walk_incomplete").and_then(Value::as_str) {
            let filtered: Vec<&str> = msg
                .split("; ")
                .filter(|part| {
                    !part.contains("no delta.sqlite yet")
                        && !part.contains("stacked worktree delta has")
                        && !part.contains("devmap build --manifest")
                })
                .collect();
            if filtered.is_empty() {
                obj.remove("walk_incomplete");
            } else {
                obj.insert(
                    "walk_incomplete".to_owned(),
                    Value::String(filtered.join("; ")),
                );
            }
        }
    }
    strip_ephemeral_fields(&mut val);
    val
}

#[test]
fn default_seed_is_stacked_and_standalone_is_opt_out() {
    let fx = WorktreeFixture::new("default-mode");
    let wt_default = fx.add_worktree("wt-default", "feat-default");
    let wt_stacked = fx.add_worktree("wt-stacked", "feat-stacked");
    let wt_standalone = fx.add_worktree("wt-standalone", "feat-standalone");

    // Plain `devmap seed` defaults to Format-3 stacked provisioning.
    let default_out = run_devmap_json(&wt_default, &["seed"]);
    assert_eq!(default_out["mode"], json!("stacked"), "{default_out}");
    assert!(
        devmap_extract::paths::stack_lease_path(&wt_default).is_file(),
        "default `devmap seed` must write stack_lease.json"
    );
    assert!(
        !devmap_extract::paths::store_path(&wt_default).exists(),
        "default `devmap seed` must not create standalone devmap.sqlite"
    );

    // Explicit `--stacked` remains accepted for compatibility.
    let stacked_out = run_devmap_json(&wt_stacked, &["seed", "--stacked"]);
    assert_eq!(stacked_out["mode"], json!("stacked"), "{stacked_out}");
    assert!(devmap_extract::paths::stack_lease_path(&wt_stacked).is_file());
    assert!(!devmap_extract::paths::store_path(&wt_stacked).exists());

    // `--standalone` opts out and materializes a standalone `devmap.sqlite`.
    let standalone_out = run_devmap_json(&wt_standalone, &["seed", "--standalone"]);
    assert_eq!(standalone_out["mode"], json!("cow"), "{standalone_out}");
    assert!(
        devmap_extract::paths::store_path(&wt_standalone).is_file(),
        "`devmap seed --standalone` must create devmap.sqlite"
    );
    assert!(
        !devmap_extract::paths::stack_lease_path(&wt_standalone).exists(),
        "`devmap seed --standalone` must not write stack_lease.json"
    );
}

#[test]
fn cli_query_parity_between_stacked_and_standalone_worktrees() {
    let fx = WorktreeFixture::new("cli-parity");
    let wt_stacked = fx.add_worktree("wt-stacked", "feat-cli-stacked");
    let wt_standalone = fx.add_worktree("wt-standalone", "feat-cli-standalone");

    let _ = run_devmap_json(&wt_stacked, &["seed"]);
    let _ = run_devmap_json(&wt_standalone, &["seed", "--standalone"]);

    // 1. Clean worktree parity on status, explore, impact, ask.
    let st_stacked = normalize_status(run_devmap_json(&wt_stacked, &["status"]));
    let st_standalone = normalize_status(run_devmap_json(&wt_standalone, &["status"]));
    assert_eq!(
        st_stacked, st_standalone,
        "CLI `status` parity mismatch between stacked and standalone"
    );

    for (label, args) in [
        ("explore", &["explore", "compute_total"][..]),
        ("impact", &["impact", "compute_total"][..]),
        ("ask", &["ask", "compute_total"][..]),
    ] {
        let a = normalize_query(run_devmap_json(&wt_stacked, args));
        let b = normalize_query(run_devmap_json(&wt_standalone, args));
        assert_eq!(
            a, b,
            "CLI `{label}` parity mismatch between stacked and standalone"
        );
    }

    // 2. Apply identical live edit to both worktrees, sync stacked & rebuild standalone.
    let edited = "from src.core import compute_total, helper_scale\n\ndef run_pipeline(values):\n    base = compute_total(values)\n    return helper_scale(base)\n\ndef extra_consumer(values):\n    return compute_total(values) + 1\n";
    fs::write(wt_stacked.join("src/service.py"), edited).unwrap();
    fs::write(wt_standalone.join("src/service.py"), edited).unwrap();

    let _ = run_devmap_json(&wt_stacked, &["seed", "--sync-delta"]);
    let _ = run_devmap_json(&wt_standalone, &["build"]);

    for (label, args) in [
        ("explore after edit", &["explore", "extra_consumer"][..]),
        ("impact after edit", &["impact", "compute_total"][..]),
        ("ask after edit", &["ask", "extra_consumer"][..]),
    ] {
        let a = normalize_query(run_devmap_json(&wt_stacked, args));
        let b = normalize_query(run_devmap_json(&wt_standalone, args));
        assert_eq!(
            a, b,
            "CLI `{label}` parity mismatch between stacked and standalone"
        );
    }
}

#[cfg(unix)]
mod unix_serve {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    struct DaemonGuard {
        child: Child,
        socket: PathBuf,
    }

    impl DaemonGuard {
        fn spawn(root: &Path, socket: PathBuf) -> Self {
            let child = Command::new(bin())
                .args([
                    "--root",
                    &root.to_string_lossy(),
                    "serve",
                    "--socket",
                    &socket.to_string_lossy(),
                ])
                .env("DEVMAP_MAX_IDLE_SECS", "120")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn devmap serve");
            let guard = Self { child, socket };
            guard.wait_ready();
            guard
        }

        fn wait_ready(&self) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if self.socket.exists() {
                    if let Ok(resp) = send_ipc(
                        &self.socket,
                        &json!({
                            "version": devmap_serve::PROTOCOL_VERSION,
                            "cmd": "handshake",
                        }),
                    ) {
                        if resp["ok"] == json!(true) {
                            return;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            panic!(
                "devmap serve did not become ready at {} within 15s",
                self.socket.display()
            );
        }

        fn stop(mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Drop for DaemonGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn send_ipc(socket: &Path, request: &Value) -> std::io::Result<Value> {
        let mut stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut line = serde_json::to_string(request).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes())?;
        stream.flush()?;
        let mut reader = BufReader::new(stream);
        let mut resp = String::new();
        reader.read_line(&mut resp)?;
        Ok(serde_json::from_str(resp.trim()).expect("valid JSON IPC response"))
    }

    fn ipc_result(socket: &Path, request: &Value) -> Value {
        let env = send_ipc(socket, request).expect("IPC roundtrip");
        assert_eq!(env["ok"], json!(true), "IPC request failed: {env}");
        env["result"].clone()
    }

    #[test]
    fn serve_in_stacked_worktree_avoids_sqlite_creation_matches_standalone_ipc_and_syncs_edits() {
        let fx = WorktreeFixture::new("serve-ipc");
        let wt_stacked = fx.add_worktree("wt-stacked", "feat-serve-stacked");
        let wt_standalone = fx.add_worktree("wt-standalone", "feat-serve-standalone");

        let _ = run_devmap_json(&wt_stacked, &["seed"]);
        let _ = run_devmap_json(&wt_standalone, &["seed", "--standalone"]);

        let sock_stacked = fx.base.join("stacked.sock");
        let sock_standalone = fx.base.join("standalone.sock");

        let daemon_stacked = DaemonGuard::spawn(&wt_stacked, sock_stacked.clone());
        let daemon_standalone = DaemonGuard::spawn(&wt_standalone, sock_standalone.clone());

        // `devmap serve` in a stacked worktree must NOT create `devmap.sqlite`.
        assert!(
            !devmap_extract::paths::store_path(&wt_stacked).exists(),
            "devmap serve must not create devmap.sqlite in a stacked worktree"
        );
        assert!(
            devmap_extract::paths::stack_lease_path(&wt_stacked).is_file(),
            "stack_lease.json must remain intact"
        );

        // Exact IPC JSON parity on status, explore, impact, ask.
        let requests = [
            (
                "status",
                json!({
                    "version": devmap_serve::PROTOCOL_VERSION,
                    "cmd": "status",
                    "summary": false,
                    "no_freshness_walk": false,
                }),
                true,
            ),
            (
                "explore",
                json!({
                    "version": devmap_serve::PROTOCOL_VERSION,
                    "cmd": "explore",
                    "query": "compute_total",
                    "depth": 2,
                    "budget": 4000,
                }),
                false,
            ),
            (
                "impact",
                json!({
                    "version": devmap_serve::PROTOCOL_VERSION,
                    "cmd": "impact",
                    "target": "compute_total",
                    "depth": 2,
                    "budget": 4000,
                }),
                false,
            ),
            (
                "ask",
                json!({
                    "version": devmap_serve::PROTOCOL_VERSION,
                    "cmd": "ask",
                    "query": "compute_total",
                    "budget": 4000,
                }),
                false,
            ),
        ];

        for (label, req, is_status) in &requests {
            let a = ipc_result(&sock_stacked, req);
            let b = ipc_result(&sock_standalone, req);
            let (a, b) = if *is_status {
                (normalize_status(a), normalize_status(b))
            } else {
                (normalize_query(a), normalize_query(b))
            };
            assert_eq!(
                a, b,
                "IPC `{label}` parity mismatch between stacked and standalone daemons"
            );
        }

        // Live file edit in the stacked worktree: watcher drains into `delta.sqlite`
        // via `StackedStore::sync_worktree()`, and IPC queries see the new symbol.
        let edited = "from src.core import compute_total, helper_scale\n\ndef run_pipeline(values):\n    base = compute_total(values)\n    return helper_scale(base)\n\ndef live_watched_helper(values):\n    return compute_total(values) * 3\n";
        fs::write(wt_stacked.join("src/service.py"), edited).unwrap();

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw_symbol = false;
        while Instant::now() < deadline {
            let res = ipc_result(
                &sock_stacked,
                &json!({
                    "version": devmap_serve::PROTOCOL_VERSION,
                    "cmd": "explore",
                    "query": "live_watched_helper",
                    "depth": 2,
                    "budget": 4000,
                }),
            );
            if res.to_string().contains("live_watched_helper")
                && devmap_extract::paths::stack_delta_path(&wt_stacked).is_file()
            {
                saw_symbol = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            saw_symbol,
            "stacked daemon watcher did not index live edit into delta.sqlite within 15s"
        );
        assert!(
            !devmap_extract::paths::store_path(&wt_stacked).exists(),
            "small stacked edit must stay in delta.sqlite, not create devmap.sqlite"
        );

        daemon_stacked.stop();
        daemon_standalone.stop();
    }

    #[test]
    fn stacked_daemon_retires_cleanly_on_rebase_without_stale_socket_or_corruption() {
        let fx = WorktreeFixture::new("serve-rebase");
        let wt_stacked = fx.add_worktree("wt-rebase", "feat-serve-rebase");

        let _ = run_devmap_json(&wt_stacked, &["seed"]);
        let sock = fx.base.join("rebase.sock");
        let mut daemon = DaemonGuard::spawn(&wt_stacked, sock.clone());

        // Create >250 dirty source files to trigger `StackedStore::sync_worktree()`
        // auto-rebase to standalone `devmap.sqlite` inside the daemon's drain loop.
        let gen_dir = wt_stacked.join("src/generated");
        fs::create_dir_all(&gen_dir).unwrap();
        for i in 0..260 {
            fs::write(
                gen_dir.join(format!("mod_{i:03}.py")),
                format!("def generated_fn_{i}():\n    return {i}\n"),
            )
            .unwrap();
        }

        // Wait for the daemon to rebase the lane and exit cleanly on its own.
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut exited_status = None;
        while Instant::now() < deadline {
            if let Some(status) = daemon.child.try_wait().expect("try_wait") {
                exited_status = Some(status);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let status = exited_status.expect("stacked daemon did not retire cleanly after rebase");
        assert!(
            status.success(),
            "stacked daemon exited with error after rebase: {status:?}"
        );
        assert!(
            !sock.exists(),
            "stacked daemon left a stale IPC socket at {} after rebase retirement",
            sock.display()
        );
        assert!(
            !devmap_extract::paths::stack_lease_path(&wt_stacked).exists(),
            "stack_lease.json must be retired after rebase"
        );
        assert!(
            devmap_extract::paths::store_path(&wt_stacked).is_file(),
            "rebased standalone devmap.sqlite must exist"
        );

        // The rebased standalone store must be intact and queryable.
        let rebased_status = run_devmap_json(&wt_stacked, &["status"]);
        assert_eq!(
            rebased_status["query_ready"],
            json!(true),
            "{rebased_status}"
        );
    }
}
