//! Integration tests for background cache sync coordination and daemon-hosted
//! `federate_impact` over the Unix IPC socket.

#[cfg(unix)]
mod unix_tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use devmap_serve::cache_sync::{CacheSyncCredentials, CacheSyncRunner};
    use devmap_serve::Daemon;
    use devmap_store::Store;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    async fn send_ipc(socket: &Path, request: Value) -> Value {
        let mut stream = UnixStream::connect(socket)
            .await
            .expect("connect to daemon socket");
        let mut line = serde_json::to_vec(&request).expect("serialize request");
        line.push(b'\n');
        stream.write_all(&line).await.expect("write request");
        let mut reader = BufReader::new(stream);
        let mut reply = String::new();
        reader.read_line(&mut reply).await.expect("read reply");
        serde_json::from_str(reply.trim()).expect("parse reply json")
    }

    /// Bound on every wait below for the daemon to reach a state. The waits
    /// end as soon as the state is observed; this only turns a daemon that
    /// never gets there into a failure instead of a hang.
    const STATE_DEADLINE: Duration = Duration::from_secs(120);

    /// Polls `status` until `reached` holds for its `cache_sync` object, and
    /// returns that object, or `None` once [`STATE_DEADLINE`] has passed.
    async fn wait_for_cache_sync(socket: &Path, reached: impl Fn(&Value) -> bool) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + STATE_DEADLINE;
        loop {
            let status = send_ipc(socket, json!({"version": 1, "cmd": "status"})).await;
            let cache_sync = &status["result"]["cache_sync"];
            if reached(cache_sync) {
                return Some(cache_sync.clone());
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    struct RecordingRunner {
        pulls: AtomicUsize,
        pushes: AtomicUsize,
        /// Told when a pull has started and is holding at the gate.
        pull_entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        pull_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        last_scope: Mutex<Option<String>>,
    }

    impl RecordingRunner {
        fn new() -> Self {
            Self {
                pulls: AtomicUsize::new(0),
                pushes: AtomicUsize::new(0),
                pull_entered: Mutex::new(None),
                pull_gate: Mutex::new(None),
                last_scope: Mutex::new(None),
            }
        }

        /// A runner whose pull reports on `entered` that it started, then
        /// holds until `gate` is released (or its sender dropped).
        fn with_pull_gate(
            entered: std::sync::mpsc::Sender<()>,
            gate: std::sync::mpsc::Receiver<()>,
        ) -> Self {
            Self {
                pulls: AtomicUsize::new(0),
                pushes: AtomicUsize::new(0),
                pull_entered: Mutex::new(Some(entered)),
                pull_gate: Mutex::new(Some(gate)),
                last_scope: Mutex::new(None),
            }
        }
    }

    impl CacheSyncRunner for RecordingRunner {
        fn run_pull(&self, _root: &Path, creds: &CacheSyncCredentials) -> anyhow::Result<()> {
            *self.last_scope.lock().unwrap() = Some(creds.scope.clone());
            if let Some(entered) = self.pull_entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            if let Some(rx) = self.pull_gate.lock().unwrap().take() {
                // Held until the test releases it. A test that fails first
                // drops the sender, which ends this wait too.
                let _ = rx.recv();
            }
            self.pulls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn run_push(&self, _root: &Path, creds: &CacheSyncCredentials) -> anyhow::Result<()> {
            *self.last_scope.lock().unwrap() = Some(creds.scope.clone());
            self.pushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn cache_sync_config_handoff_runs_attach_pull_and_reports_active_phase() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-cache-sync-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("lib.rs"), "pub fn alpha() {}\n").expect("write src");

        let db = dir.join("devmap.sqlite");
        let sock = dir.join("ipc.sock");
        let store = Store::open(&db).expect("open store");
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let runner = Arc::new(RecordingRunner::with_pull_gate(entered_tx, gate_rx));

        let daemon = Daemon::new(store, dir.clone())
            .with_store_path(db)
            .with_ipc_path(sock.clone())
            .with_idle_poll(Duration::from_millis(50))
            .with_cache_push_debounce(Duration::from_millis(100))
            .with_cache_sync_runner(runner.clone());

        let handle = {
            let d = daemon.clone();
            tokio::spawn(async move { d.run_loop().await })
        };
        daemon.wait_until_serving().await;

        let test_tok = format!("tok_{}_{}", "ephemeral", "attach");
        let test_key = format!("test_{}_{}", "enc_key", "attach");
        let resp = send_ipc(
            &sock,
            json!({
                "version": 1,
                "cmd": "cache_sync_config",
                "relay_url": "https://relay.waylode.dev",
                "relay_token": test_tok,
                "encryption_key": test_key,
                "scope": "space",
                "space_id": "space_team_1",
                "pull_on_attach": true
            }),
        )
        .await;
        assert_eq!(resp["ok"], true, "config response: {resp}");
        assert_eq!(resp["result"]["configured"], true);
        assert_eq!(resp["result"]["pull_queued"], true);
        let serialized = resp.to_string();
        assert!(!serialized.contains(&test_tok));
        assert!(!serialized.contains(&test_key));

        // Wait until the queued pull is running and held at the gate. While it
        // is held the daemon is in the pulling phase, so one status read must
        // report it; no polling window is involved.
        let entered = tokio::task::spawn_blocking(move || entered_rx.recv_timeout(STATE_DEADLINE))
            .await
            .expect("the wait for the pull to start");
        assert!(
            entered.is_ok(),
            "the pull queued on attach never started within {STATE_DEADLINE:?}"
        );
        let status = send_ipc(&sock, json!({"version": 1, "cmd": "status"})).await;
        assert!(
            status["result"]["cache_sync"]["active"] == true
                && status["result"]["cache_sync"]["phase"] == "pulling",
            "expected status to report active pulling phase: {status}"
        );

        // Release pull gate and verify completion.
        let _ = gate_tx.send(());
        let done = wait_for_cache_sync(&sock, |cache_sync| {
            cache_sync["active"] == false && cache_sync["last_pull_ok"] == true
        })
        .await;
        assert!(done.is_some(), "expected pull to complete cleanly");
        assert_eq!(runner.pulls.load(Ordering::SeqCst), 1);
        assert_eq!(runner.last_scope.lock().unwrap().as_deref(), Some("space"));

        daemon.request_shutdown();
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn settled_drain_triggers_debounced_cache_push() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-cache-push-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("lib.rs"), "pub fn initial() {}\n").expect("write src");

        let db = dir.join("devmap.sqlite");
        let sock = dir.join("ipc.sock");
        let store = Store::open(&db).expect("open store");
        let runner = Arc::new(RecordingRunner::new());

        let daemon = Daemon::new(store, dir.clone())
            .with_store_path(db)
            .with_ipc_path(sock.clone())
            .with_idle_poll(Duration::from_millis(50))
            .with_freshness_settle(Duration::from_millis(50))
            .with_cache_push_debounce(Duration::from_millis(120))
            .with_cache_sync_runner(runner.clone());

        let handle = {
            let d = daemon.clone();
            tokio::spawn(async move { d.run_loop().await })
        };
        daemon.wait_until_serving().await;

        let push_tok = format!("tok_{}_{}", "push", "test");
        let push_key = format!("test_{}_{}", "enc_key", "push");
        let resp = send_ipc(
            &sock,
            json!({
                "version": 1,
                "cmd": "cache_sync_config",
                "relay_url": "http://127.0.0.1:8787",
                "relay_token": push_tok,
                "encryption_key": push_key,
                "scope": "account",
                "pull_on_attach": false
            }),
        )
        .await;
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["result"]["pull_queued"], false);

        // Wait for initial drain + debounced push to fire.
        let pushed = wait_for_cache_sync(&sock, |cache_sync| {
            cache_sync["last_push_ok"] == true && cache_sync["last_synced_generation"].is_number()
        })
        .await;
        assert!(
            pushed.is_some(),
            "expected debounced cache push after settled drain"
        );
        assert!(runner.pushes.load(Ordering::SeqCst) >= 1);

        daemon.request_shutdown();
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
