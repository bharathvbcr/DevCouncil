#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use devmap_query::contract::{
    MergeTrainBatch, MergeTrainBatchStage, MergeTrainBisection, MergeTrainBisectionStatus,
    MergeTrainCollision, MergeTrainRpcNotification, MERGE_TRAIN_CONTRACT_VERSION,
    MERGE_TRAIN_ERROR_RESYNC_REQUIRED, MERGE_TRAIN_METHOD_ERROR, MERGE_TRAIN_METHOD_EVENT,
    MERGE_TRAIN_METHOD_SNAPSHOT,
};
use devmap_serve::merge_train::{MergeTrainHub, MAX_MERGE_TRAIN_SUBSCRIBERS};
use devmap_serve::protocol::{ServeState, UnixIpcServer, PROTOCOL_VERSION};
use devmap_serve::Daemon;
use devmap_store::Store;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

fn scratch_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-mt-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn init_git_repo_with_repo_id(root: &Path, repo_id: &str) {
    let git_dir = root.join(".git");
    std::fs::create_dir_all(&git_dir).expect("create .git");
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
    std::fs::write(git_dir.join("waylode-repo-id"), format!("{repo_id}\n"))
        .expect("write waylode-repo-id");
}

async fn send_rpc(sock: &Path, payload: Value) -> Value {
    let mut stream = UnixStream::connect(sock).await.expect("connect unix sock");
    let mut bytes = serde_json::to_vec(&payload).expect("serialize request");
    bytes.push(b'\n');
    stream.write_all(&bytes).await.expect("write request");
    stream.flush().await.expect("flush request");

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
        .await
        .expect("read rpc response timeout")
        .expect("read rpc response");
    serde_json::from_str(line.trim()).expect("parse rpc response json")
}

async fn read_notification(reader: &mut BufReader<UnixStream>) -> MergeTrainRpcNotification {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
        .await
        .expect("read notification timeout")
        .expect("read notification");
    assert!(n > 0, "unexpected EOF waiting for notification");
    serde_json::from_str(line.trim()).expect("parse notification json")
}

async fn open_subscription(sock: &Path, req: Value) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(sock).await.expect("connect subscribe");
    let mut bytes = serde_json::to_vec(&req).expect("serialize subscribe");
    bytes.push(b'\n');
    stream.write_all(&bytes).await.expect("write subscribe");
    stream.flush().await.expect("flush subscribe");
    BufReader::new(stream)
}

#[tokio::test]
async fn merge_train_subscribe_delivers_snapshot_and_sub_100ms_batch_collision_bisection_deltas() {
    let dir = scratch_dir("sub-deltas");
    let sock = dir.join("devmap.sock");
    let store = Arc::new(Store::open_in_memory().expect("open store"));

    let mut state = ServeState::default();
    state.owner_root = Some(dir.clone());
    let state = Arc::new(state);
    let server = UnixIpcServer::bind(&sock).expect("bind unix server");
    let server_task = tokio::spawn(server.run(Arc::clone(&store), Arc::clone(&state)));

    let mut reader = open_subscription(
        &sock,
        json!({
            "version": PROTOCOL_VERSION,
            "cmd": "merge_train_subscribe"
        }),
    )
    .await;

    let initial = read_notification(&mut reader).await;
    assert_eq!(initial.jsonrpc, "2.0");
    assert_eq!(initial.method, MERGE_TRAIN_METHOD_SNAPSHOT);
    assert_eq!(
        initial.params["contract_version"].as_u64(),
        Some(u64::from(MERGE_TRAIN_CONTRACT_VERSION))
    );
    assert_eq!(initial.params["sequence"].as_u64(), Some(0));

    // Publish batch, collision, and bisection updates and assert <100ms delivery.
    let batch = MergeTrainBatch {
        batch_id: "batch-1".to_owned(),
        stage: MergeTrainBatchStage::SpeculativeMerge,
        targets: vec!["pr-10".to_owned(), "pr-11".to_owned()],
        attempt: 1,
        base_ref: Some("main".to_owned()),
        head_sha: Some("abc1234".to_owned()),
        started_at_unix_ms: 1000,
        updated_at_unix_ms: 1000,
        summary: Some("speculative merge started".to_owned()),
    };
    let t0 = Instant::now();
    state.merge_train.publish_batch(batch);
    let ev1 = read_notification(&mut reader).await;
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "batch update took {:?}",
        t0.elapsed()
    );
    assert_eq!(ev1.method, MERGE_TRAIN_METHOD_EVENT);
    assert_eq!(ev1.params["sequence"].as_u64(), Some(1));
    assert_eq!(ev1.params["kind"].as_str(), Some("batch_updated"));
    assert_eq!(
        ev1.params["batch"]["stage"].as_str(),
        Some("speculative_merge")
    );

    let collision = MergeTrainCollision {
        collision_id: "col-1".to_owned(),
        target_a: "pr-10".to_owned(),
        target_b: "pr-11".to_owned(),
        source: "semantic".to_owned(),
        paths: vec!["src/engine.rs".to_owned()],
        blocking: true,
        detected_at_unix_ms: 1010,
    };
    let t1 = Instant::now();
    state.merge_train.publish_collision(collision);
    let ev2 = read_notification(&mut reader).await;
    assert!(
        t1.elapsed() < Duration::from_millis(100),
        "collision update took {:?}",
        t1.elapsed()
    );
    assert_eq!(ev2.params["sequence"].as_u64(), Some(2));
    assert_eq!(ev2.params["kind"].as_str(), Some("collision_detected"));

    let bisection = MergeTrainBisection {
        bisection_id: "bis-1".to_owned(),
        batch_id: "batch-1".to_owned(),
        status: MergeTrainBisectionStatus::Isolated,
        suspect_targets: vec!["pr-10".to_owned(), "pr-11".to_owned()],
        culprit_target: Some("pr-11".to_owned()),
        step: 2,
        updated_at_unix_ms: 1020,
    };
    let t2 = Instant::now();
    state.merge_train.publish_bisection(bisection);
    let ev3 = read_notification(&mut reader).await;
    assert!(
        t2.elapsed() < Duration::from_millis(100),
        "bisection update took {:?}",
        t2.elapsed()
    );
    assert_eq!(ev3.params["sequence"].as_u64(), Some(3));
    assert_eq!(ev3.params["kind"].as_str(), Some("bisection_updated"));
    assert_eq!(
        ev3.params["bisection"]["culprit_target"].as_str(),
        Some("pr-11")
    );

    // Stay open past FIRST_BYTE_TIMEOUT (1s) and verify the stream stays alive.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    state.merge_train.resolve_collision("col-1");
    let ev4 = read_notification(&mut reader).await;
    assert_eq!(ev4.params["sequence"].as_u64(), Some(4));
    assert_eq!(ev4.params["kind"].as_str(), Some("collision_resolved"));

    drop(reader);
    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn merge_train_action_executes_all_actions_and_validates_repo_scope_fail_closed() {
    let dir = scratch_dir("actions");
    let repo_dir = dir.join("repo");
    let other_dir = dir.join("other-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    let repo_id = "repo:0123456789abcdef";
    init_git_repo_with_repo_id(&repo_dir, repo_id);

    let sock = dir.join("devmap.sock");
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let mut state = ServeState::default();
    state.owner_root = Some(repo_dir.clone());
    let state = Arc::new(state);
    let server = UnixIpcServer::bind(&sock).expect("bind unix server");
    let server_task = tokio::spawn(server.run(Arc::clone(&store), Arc::clone(&state)));

    // 1. Wrong waylode_repo_id is rejected fail-closed.
    let wrong_id = send_rpc(
        &sock,
        json!({
            "version": PROTOCOL_VERSION,
            "cmd": "merge_train_action",
            "waylode_repo_id": "repo:fedcba9876543210",
            "action": "enqueue",
            "target": "pr-42"
        }),
    )
    .await;
    assert_eq!(wrong_id["ok"], false, "{wrong_id}");
    assert_eq!(
        wrong_id["error"]["code"].as_str(),
        Some("repo_scope_mismatch"),
        "{wrong_id}"
    );

    // 2. Mismatched repo_root is rejected fail-closed even with valid waylode_repo_id.
    let wrong_root = send_rpc(
        &sock,
        json!({
            "version": PROTOCOL_VERSION,
            "cmd": "merge_train_action",
            "waylode_repo_id": repo_id,
            "repo_root": other_dir.to_string_lossy(),
            "action": "enqueue",
            "target": "pr-42"
        }),
    )
    .await;
    assert_eq!(wrong_root["ok"], false, "{wrong_root}");
    assert_eq!(
        wrong_root["error"]["code"].as_str(),
        Some("repo_scope_mismatch"),
        "{wrong_root}"
    );

    // Subscribe to observe action events live.
    let mut reader = open_subscription(
        &sock,
        json!({
            "version": PROTOCOL_VERSION,
            "cmd": "merge_train_subscribe",
            "waylode_repo_id": repo_id
        }),
    )
    .await;
    let _snap = read_notification(&mut reader).await;

    // 3. Valid enqueue -> land -> retry -> dequeue all succeed and stream deltas.
    for (action, expected_batch_id) in [
        ("enqueue", None),
        ("land", Some("batch-pr-42")),
        ("retry", Some("batch-pr-42")),
        ("dequeue", None),
    ] {
        let resp = send_rpc(
            &sock,
            json!({
                "version": PROTOCOL_VERSION,
                "cmd": "merge_train_action",
                "waylode_repo_id": repo_id,
                "repo_root": repo_dir.to_string_lossy(),
                "action": action,
                "target": "pr-42",
                "batch_id": expected_batch_id
            }),
        )
        .await;
        assert_eq!(resp["ok"], true, "action={action} resp={resp}");
        assert_eq!(resp["result"]["accepted"], true, "{resp}");
        assert_eq!(resp["result"]["action"].as_str(), Some(action), "{resp}");
        assert_eq!(resp["result"]["repo_id"].as_str(), Some(repo_id), "{resp}");

        // Each action emits at least one delta event to live subscribers.
        let notif = read_notification(&mut reader).await;
        assert_eq!(notif.method, MERGE_TRAIN_METHOD_EVENT);
    }

    drop(reader);
    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn subscriber_budget_is_isolated_from_request_response_pool() {
    assert_eq!(MAX_MERGE_TRAIN_SUBSCRIBERS, 32);

    let dir = scratch_dir("budget");
    let sock = dir.join("devmap.sock");
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let mut state = ServeState::default();
    state.owner_root = Some(dir.clone());
    state.merge_train = Arc::new(MergeTrainHub::with_limits(3, 16));
    let state = Arc::new(state);
    let server = UnixIpcServer::bind(&sock).expect("bind unix server");
    let server_task = tokio::spawn(server.run(Arc::clone(&store), Arc::clone(&state)));

    // Saturate the dedicated subscriber pool (3 slots).
    let mut subs = Vec::new();
    for _ in 0..3 {
        let mut r = open_subscription(
            &sock,
            json!({ "version": PROTOCOL_VERSION, "cmd": "merge_train_subscribe" }),
        )
        .await;
        let snap = read_notification(&mut r).await;
        assert_eq!(snap.method, MERGE_TRAIN_METHOD_SNAPSHOT);
        subs.push(r);
    }

    // 4th subscriber must fail closed immediately with subscriber_limit_reached.
    let overflow = send_rpc(
        &sock,
        json!({ "version": PROTOCOL_VERSION, "cmd": "merge_train_subscribe" }),
    )
    .await;
    assert_eq!(overflow["ok"], false, "{overflow}");
    assert_eq!(
        overflow["error"]["code"].as_str(),
        Some("subscriber_limit_reached"),
        "{overflow}"
    );

    // Concurrent ordinary `status` queries must still succeed immediately.
    let status = send_rpc(
        &sock,
        json!({ "version": PROTOCOL_VERSION, "cmd": "status" }),
    )
    .await;
    assert_eq!(status["ok"], true, "{status}");

    // Dropping one subscriber releases its permit cleanly so a new subscriber is admitted.
    subs.pop();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut replacement = open_subscription(
        &sock,
        json!({ "version": PROTOCOL_VERSION, "cmd": "merge_train_subscribe" }),
    )
    .await;
    let snap = read_notification(&mut replacement).await;
    assert_eq!(snap.method, MERGE_TRAIN_METHOD_SNAPSHOT);

    drop(replacement);
    drop(subs);
    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn slow_consumer_evicted_with_explicit_resync_error_without_blocking_fast_subscribers() {
    let dir = scratch_dir("slow-consumer");
    let sock = dir.join("devmap.sock");
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let mut state = ServeState::default();
    state.owner_root = Some(dir.clone());
    // Tiny bounded queue of 4 events per subscriber.
    state.merge_train = Arc::new(MergeTrainHub::with_limits(8, 4));
    let state = Arc::new(state);
    let server = UnixIpcServer::bind(&sock).expect("bind unix server");
    let server_task = tokio::spawn(server.run(Arc::clone(&store), Arc::clone(&state)));

    let mut fast = open_subscription(
        &sock,
        json!({ "version": PROTOCOL_VERSION, "cmd": "merge_train_subscribe" }),
    )
    .await;
    assert_eq!(
        read_notification(&mut fast).await.method,
        MERGE_TRAIN_METHOD_SNAPSHOT
    );

    // Slow consumer on a small-buffer duplex stream so pausing reads exerts
    // deterministic backpressure on its per-subscriber bounded queue (4).
    let (mut slow_client, slow_server) = tokio::io::duplex(256);
    let slow_store = Arc::clone(&store);
    let slow_state = Arc::clone(&state);
    let slow_task = tokio::spawn(async move {
        devmap_serve::protocol::handle_stream_with_state(slow_server, slow_store, &slow_state).await
    });
    slow_client
        .write_all(
            format!("{{\"version\":{PROTOCOL_VERSION},\"cmd\":\"merge_train_subscribe\"}}\n")
                .as_bytes(),
        )
        .await
        .expect("write slow subscribe");
    slow_client.flush().await.expect("flush slow subscribe");
    let mut slow = BufReader::new(slow_client);
    let mut snap_line = String::new();
    tokio::time::timeout(Duration::from_secs(2), slow.read_line(&mut snap_line))
        .await
        .expect("slow snapshot timeout")
        .expect("slow snapshot io");
    let slow_snap: MergeTrainRpcNotification =
        serde_json::from_str(snap_line.trim()).expect("parse slow snapshot");
    assert_eq!(slow_snap.method, MERGE_TRAIN_METHOD_SNAPSHOT);

    // Publish 20 events paced for the fast consumer while the slow consumer is paused.
    let hub = Arc::clone(&state.merge_train);
    let publisher = tokio::spawn(async move {
        for i in 1..=20u64 {
            hub.publish_batch(MergeTrainBatch {
                batch_id: format!("batch-{i}"),
                stage: MergeTrainBatchStage::Testing,
                targets: vec![format!("pr-{i}")],
                attempt: 1,
                base_ref: Some("main".to_owned()),
                head_sha: None,
                started_at_unix_ms: i,
                updated_at_unix_ms: i,
                summary: Some("x".repeat(160)),
            });
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    // Fast subscriber receives every event up to sequence 20 cleanly.
    let mut fast_seen = 0u64;
    while fast_seen < 20 {
        let notif = read_notification(&mut fast).await;
        assert_eq!(notif.method, MERGE_TRAIN_METHOD_EVENT);
        fast_seen = notif.params["sequence"].as_u64().unwrap();
    }
    publisher.await.unwrap();

    // Now drain the slow subscriber: it must receive an explicit resync_required error and EOF.
    let mut saw_resync_error = false;
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(2), slow.read_line(&mut line))
            .await
            .expect("slow reader timeout")
            .expect("slow reader io");
        if n == 0 {
            break;
        }
        let notif: MergeTrainRpcNotification =
            serde_json::from_str(line.trim()).expect("parse slow notification");
        if notif.method == MERGE_TRAIN_METHOD_ERROR {
            assert_eq!(
                notif.params["code"].as_str(),
                Some(MERGE_TRAIN_ERROR_RESYNC_REQUIRED)
            );
            assert!(notif.params["missed_events"].as_u64().unwrap_or(0) >= 1);
            assert!(notif.params["latest_sequence"].as_u64().unwrap_or(0) >= 5);
            saw_resync_error = true;
        }
    }
    assert!(
        saw_resync_error,
        "slow consumer must receive explicit resync_required error before disconnect"
    );
    slow_task
        .await
        .expect("slow task join")
        .expect("slow task ok");

    // Slow consumer permit must have been released cleanly (only `fast` remains active).
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(state.activity.active_subscribers(), 1);
    assert_eq!(state.merge_train.active_subscribers(), 1);

    drop(fast);
    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn active_subscriber_keeps_daemon_alive_and_dead_peer_cleanup_allows_idle_retirement() {
    let dir = scratch_dir("daemon-liveness");
    let sock = dir.join("devmap.sock");
    let store = Store::open_in_memory().expect("open store");

    let daemon = Daemon::new(store, dir.clone())
        .with_ipc_path(sock.clone())
        .with_idle_poll(Duration::from_millis(40))
        .with_max_idle(Some(Duration::from_millis(250)));

    let daemon_handle = daemon.clone();
    let run_task = tokio::spawn(async move { daemon_handle.run_loop().await });
    daemon.wait_until_serving().await;

    // Connect a subscriber and verify it keeps the daemon alive past max_idle (250ms).
    let mut reader = open_subscription(
        &sock,
        json!({ "version": PROTOCOL_VERSION, "cmd": "merge_train_subscribe" }),
    )
    .await;
    let snap = read_notification(&mut reader).await;
    assert_eq!(snap.method, MERGE_TRAIN_METHOD_SNAPSHOT);

    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
        !run_task.is_finished(),
        "daemon must stay alive while an active merge-train subscriber is connected"
    );

    // Publish a delta via daemon.merge_train() to verify live wiring through Daemon::run_loop.
    daemon.merge_train().publish_batch(MergeTrainBatch {
        batch_id: "daemon-batch-1".to_owned(),
        stage: MergeTrainBatchStage::Landing,
        targets: vec!["pr-99".to_owned()],
        attempt: 1,
        base_ref: Some("main".to_owned()),
        head_sha: None,
        started_at_unix_ms: 2000,
        updated_at_unix_ms: 2000,
        summary: None,
    });
    let ev = read_notification(&mut reader).await;
    assert_eq!(ev.method, MERGE_TRAIN_METHOD_EVENT);
    assert_eq!(
        ev.params["batch"]["batch_id"].as_str(),
        Some("daemon-batch-1")
    );

    // Simulate dead peer by dropping the socket.
    drop(reader);

    // Once the peer is gone, the daemon should clean up and retire after max_idle (250ms).
    let retired = tokio::time::timeout(Duration::from_secs(3), run_task)
        .await
        .expect("daemon should retire after subscriber disconnects and max_idle elapses")
        .expect("daemon task join");
    assert!(retired.is_ok(), "daemon retired with error: {retired:?}");

    let _ = std::fs::remove_dir_all(&dir);
}
