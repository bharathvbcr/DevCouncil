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

    struct RecordingRunner {
        pulls: AtomicUsize,
        pushes: AtomicUsize,
        pull_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        last_scope: Mutex<Option<String>>,
    }

    impl RecordingRunner {
        fn new() -> Self {
            Self {
                pulls: AtomicUsize::new(0),
                pushes: AtomicUsize::new(0),
                pull_gate: Mutex::new(None),
                last_scope: Mutex::new(None),
            }
        }

        fn with_pull_gate(rx: std::sync::mpsc::Receiver<()>) -> Self {
            Self {
                pulls: AtomicUsize::new(0),
                pushes: AtomicUsize::new(0),
                pull_gate: Mutex::new(Some(rx)),
                last_scope: Mutex::new(None),
            }
        }
    }

    impl CacheSyncRunner for RecordingRunner {
        fn run_pull(&self, _root: &Path, creds: &CacheSyncCredentials) -> anyhow::Result<()> {
            *self.last_scope.lock().unwrap() = Some(creds.scope.clone());
            if let Some(rx) = self.pull_gate.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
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
        let runner = Arc::new(RecordingRunner::with_pull_gate(gate_rx));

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

        // Poll status until active pulling phase is observed.
        let mut saw_pulling = false;
        for _ in 0..40 {
            let status = send_ipc(&sock, json!({"version": 1, "cmd": "status"})).await;
            if status["result"]["cache_sync"]["active"] == true
                && status["result"]["cache_sync"]["phase"] == "pulling"
            {
                saw_pulling = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saw_pulling,
            "expected status to report active pulling phase"
        );

        // Release pull gate and verify completion.
        let _ = gate_tx.send(());
        let mut saw_pull_done = false;
        for _ in 0..40 {
            let status = send_ipc(&sock, json!({"version": 1, "cmd": "status"})).await;
            if status["result"]["cache_sync"]["active"] == false
                && status["result"]["cache_sync"]["last_pull_ok"] == true
            {
                saw_pull_done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_pull_done, "expected pull to complete cleanly");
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

        // The store lives where the daemon puts it, under the state directory
        // the source walk never indexes. Since #345 a settled drain refreshes
        // `<db>.artifacts.json` beside the store, and that stamp relies on this
        // placement to stay out of the inventory (see `artifact_stamp_path`).
        // A store at the source root got its own stamp indexed as a JSON
        // source, so every refresh made the tree stale again, freshness never
        // settled and the push this test waits for never armed.
        let db = devmap_extract::paths::store_path(&dir);
        std::fs::create_dir_all(db.parent().expect("store parent")).expect("mkdir state dir");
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
        let mut pushed = false;
        for _ in 0..80 {
            let status = send_ipc(&sock, json!({"version": 1, "cmd": "status"})).await;
            if status["result"]["cache_sync"]["last_push_ok"] == true
                && status["result"]["cache_sync"]["last_synced_generation"].is_number()
            {
                pushed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(pushed, "expected debounced cache push after settled drain");
        assert!(runner.pushes.load(Ordering::SeqCst) >= 1);

        daemon.request_shutdown();
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
