use dc_store::Store;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_temp() -> (TempDir, PathBuf, Store) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("dc-store-caps-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("work.db");
    let store = Store::open(&path).expect("open store");
    store
        .workbench_request(
            "repositories.put",
            r#"{"request_id":"repo-1","id":"repo-a","expected_revision":0,"name":"Repo A","identity_key":"local:/repo-a"}"#,
        )
        .expect("register repo");
    (TempDir(dir), path, store)
}

fn put_proposed(
    store: &Store,
    id: &str,
    status: &str,
    labels: &str,
    caps: Option<&str>,
) -> Result<String, dc_store::workbench::Error> {
    let caps_part = match caps {
        Some(c) => format!(r#","caps":{c}"#),
        None => String::new(),
    };
    let req = format!(
        r#"{{"request_id":"req-{id}","id":"{id}","expected_revision":0,"title":"Task {id}","status":"{status}","labels":{labels},"repository_ids":["repo-a"],"primary_repository_id":"repo-a"{caps_part}}}"#
    );
    store.workbench_request("items.put", &req)
}

#[test]
fn open_proposed_cap_enforced_with_typed_error_and_over_600_backlog_items() {
    let (_dir, _path, store) = open_temp();

    // Seed 650 plain (non-agent-proposed) backlog items to exceed the old 600-item client scan cliff.
    for i in 0..650 {
        put_proposed(&store, &format!("plain-{i}"), "backlog", "[]", None)
            .expect("seed plain backlog item");
    }

    // Seed an agent-proposed item already in Ready (must not count toward open backlog proposals).
    put_proposed(&store, "ready-prop", "ready", r#"["agent-proposed"]"#, None)
        .expect("seed ready proposed");

    let caps = r#"{"label":"agent-proposed","open_proposed_per_repository":2,"created_per_repository_per_hour":100}"#;

    // Two proposals succeed even with >600 plain backlog items.
    put_proposed(
        &store,
        "prop-1",
        "backlog",
        r#"["agent-proposed"]"#,
        Some(caps),
    )
    .expect("first proposal should succeed");
    put_proposed(
        &store,
        "prop-2",
        "backlog",
        r#"["agent-proposed"]"#,
        Some(caps),
    )
    .expect("second proposal should succeed");

    // Third proposal hits open_proposed_per_repository with exact limit and current count.
    let err = put_proposed(
        &store,
        "prop-3",
        "backlog",
        r#"["agent-proposed"]"#,
        Some(caps),
    )
    .expect_err("third proposal must be refused");
    assert_eq!(err.code, "cap_exceeded");
    let cap = err
        .cap
        .expect("cap_exceeded must include CapExceeded metadata");
    assert_eq!(cap.cap, "open_proposed_per_repository");
    assert_eq!(cap.limit, 2);
    assert_eq!(cap.current, 2);
    assert!(
        err.message.contains("backlog tasks"),
        "unexpected message: {}",
        err.message
    );

    // Moving prop-1 out of backlog frees a slot.
    store
        .workbench_request(
            "items.put",
            r#"{"request_id":"move-prop-1","id":"prop-1","expected_revision":1,"title":"Task prop-1","status":"ready","labels":["agent-proposed"],"repository_ids":["repo-a"],"primary_repository_id":"repo-a"}"#,
        )
        .expect("move prop-1 to ready");
    put_proposed(
        &store,
        "prop-3",
        "backlog",
        r#"["agent-proposed"]"#,
        Some(caps),
    )
    .expect("proposal should succeed after slot freed");
}

#[test]
fn hourly_cap_counts_across_statuses_and_returns_typed_error() {
    let (_dir, _path, store) = open_temp();
    let caps = r#"{"label":"agent-proposed","open_proposed_per_repository":50,"created_per_repository_per_hour":2}"#;

    put_proposed(
        &store,
        "h-1",
        "backlog",
        r#"["agent-proposed"]"#,
        Some(caps),
    )
    .expect("first hourly proposal");
    put_proposed(
        &store,
        "h-2",
        "backlog",
        r#"["agent-proposed"]"#,
        Some(caps),
    )
    .expect("second hourly proposal");

    // Moving both out of backlog does not hide them from the hourly cap.
    for id in ["h-1", "h-2"] {
        store
            .workbench_request(
                "items.put",
                &format!(
                    r#"{{"request_id":"move-{id}","id":"{id}","expected_revision":1,"title":"Task {id}","status":"ready","labels":["agent-proposed"],"repository_ids":["repo-a"],"primary_repository_id":"repo-a"}}"#
                ),
            )
            .expect("move to ready");
    }

    let err = put_proposed(
        &store,
        "h-3",
        "backlog",
        r#"["agent-proposed"]"#,
        Some(caps),
    )
    .expect_err("third hourly proposal must be refused");
    assert_eq!(err.code, "cap_exceeded");
    let cap = err.cap.expect("cap_exceeded metadata");
    assert_eq!(cap.cap, "created_per_repository_per_hour");
    assert_eq!(cap.limit, 2);
    assert_eq!(cap.current, 2);
}

#[test]
fn concurrent_connections_cannot_exceed_caps() {
    let (_dir, path, _store) = open_temp();
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);

    for i in 0..threads {
        let path = path.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let conn = Store::open(&path).expect("open thread store");
            barrier.wait();
            let caps = r#"{"label":"agent-proposed","open_proposed_per_repository":3,"created_per_repository_per_hour":3}"#;
            put_proposed(&conn, &format!("race-{i}"), "backlog", r#"["agent-proposed"]"#, Some(caps))
        }));
    }

    let mut ok = 0;
    let mut capped = 0;
    for h in handles {
        match h.join().expect("thread join") {
            Ok(_) => ok += 1,
            Err(err) => {
                assert_eq!(err.code, "cap_exceeded", "unexpected error: {err}");
                let cap = err.cap.expect("cap details");
                assert_eq!(cap.limit, 3);
                assert_eq!(cap.current, 3);
                capped += 1;
            }
        }
    }
    assert_eq!(ok, 3, "expected exactly 3 creates to succeed");
    assert_eq!(
        capped,
        threads - 3,
        "expected remaining creates to be capped"
    );
}

#[test]
fn caps_rejects_malformed_inputs() {
    let (_dir, _path, store) = open_temp();

    let err = put_proposed(&store, "bad-1", "backlog", "[]", Some(r#""not-an-object""#))
        .expect_err("string caps must fail");
    assert_eq!(err.code, "invalid_input");

    let err = put_proposed(
        &store,
        "bad-2",
        "backlog",
        "[]",
        Some(r#"{"unknown_field":1}"#),
    )
    .expect_err("unknown field in caps must fail");
    assert_eq!(err.code, "invalid_input");

    let err = put_proposed(&store, "bad-3", "backlog", "[]", Some(r#"{"label":"   "}"#))
        .expect_err("blank label in caps must fail");
    assert_eq!(err.code, "invalid_input");

    let err = put_proposed(
        &store,
        "bad-4",
        "backlog",
        "[]",
        Some(r#"{"open_proposed_per_repository":-1}"#),
    )
    .expect_err("negative cap must fail");
    assert_eq!(err.code, "invalid_input");
}
