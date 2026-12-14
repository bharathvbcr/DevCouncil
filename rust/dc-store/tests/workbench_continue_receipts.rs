//! Schema 20 (numbered 18 on its branch, 19 in PR #381): durable continuation receipts keyed by `(run_id, request_id)`.

use dc_store::Store;
use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(1);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "dc-store-continue-receipts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn call(store: &Store, method: &str, raw: &str) -> String {
    store
        .workbench_request(method, raw)
        .unwrap_or_else(|e| panic!("{method} failed: {e}"))
}

fn field(store: &Store, raw: &str, path: &str) -> String {
    store
        .connection()
        .query_row(
            "SELECT cast(json_extract(?1,?2) AS TEXT)",
            [raw, path],
            |r| r.get(0),
        )
        .unwrap()
}

fn setup_store_with_run(path: &std::path::Path) -> (Scratch, Store) {
    let checkout = Scratch::new();
    let repo_dir = std::fs::canonicalize(&checkout.0).unwrap();
    let repo_str = repo_dir.to_str().unwrap();
    let store = Store::open(path).unwrap();
    call(
        &store,
        "repositories.put",
        &format!(
            r#"{{"id":"repo","request_id":"r1","expected_revision":0,"name":"Repo","identity_key":"local:{repo_str}"}}"#
        ),
    );
    call(
        &store,
        "items.put",
        r#"{"id":"task","request_id":"t1","expected_revision":0,"title":"Task","repository_ids":["repo"],"primary_repository_id":"repo","status":"ready","position":1}"#,
    );
    call(
        &store,
        "runs.prepare",
        &format!(
            r#"{{"id":"run","request_id":"p1","expected_revision":0,"kind":"managed","task_id":"task","source_revision":1,"repository_id":"repo","repository_revision":1,"provider":"codex","permission_mode":"ask","cwd":"{repo_str}","git_dir":"{repo_str}","git_common_dir":"{repo_str}","head_oid":"0123456789abcdef0123456789abcdef01234567","head_ref":"refs/heads/main"}}"#
        ),
    );
    (checkout, store)
}

#[test]
fn schema_17_to_20_migration_preserves_runs_and_creates_continue_receipts_table() {
    let dir = Scratch::new();
    let path = dir.0.join("profile.sqlite");
    let (_checkout, store) = setup_store_with_run(&path);
    drop(store);

    // Simulate a schema-17 profile before the continue_receipts table existed.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TABLE work_run_continue_receipts; UPDATE work_meta SET version = 17 WHERE id = 1;",
        )
        .unwrap();
    }

    let store = Store::open(&path).unwrap();
    let err = store
        .workbench_request("runs.get", r#"{"id":"run"}"#)
        .unwrap_err();
    assert_eq!(err.code, "schema_upgrade_required");

    let upgrade = call(&store, "store.upgrade", "{}");
    assert_eq!(field(&store, &upgrade, "$.item.from"), "17");
    assert_eq!(field(&store, &upgrade, "$.item.to"), "20");
    assert_eq!(field(&store, &upgrade, "$.item.upgraded"), "1");

    // Existing run is intact.
    let run = call(&store, "runs.get", r#"{"id":"run"}"#);
    assert_eq!(field(&store, &run, "$.item.id"), "run");

    // New table accepts and reads continuation receipts.
    let digest = "a".repeat(64);
    let put = call(
        &store,
        "runs.continue_receipt.put",
        &format!(
            r#"{{"run_id":"run","request_id":"req-1","digest":"{digest}","turn":2,"max_turns":4,"state":"delivered"}}"#
        ),
    );
    assert_eq!(field(&store, &put, "$.item.state"), "delivered");
    assert_eq!(field(&store, &put, "$.item.turn"), "2");
}

#[test]
fn continue_receipts_round_trip_delivered_unresolved_idempotent_and_conflict() {
    let dir = Scratch::new();
    let path = dir.0.join("profile.sqlite");
    let (_checkout, store) = setup_store_with_run(&path);

    // Missing receipt returns not_found.
    let missing = store
        .workbench_request(
            "runs.continue_receipt.get",
            r#"{"run_id":"run","request_id":"missing"}"#,
        )
        .unwrap_err();
    assert_eq!(missing.code, "not_found");

    // Store a delivered receipt and read it back.
    let digest1 = "1".repeat(64);
    let put1 = call(
        &store,
        "runs.continue_receipt.put",
        &format!(
            r#"{{"run_id":"run","request_id":"req-delivered","digest":"{digest1}","turn":2,"max_turns":5,"state":"delivered"}}"#
        ),
    );
    let get1 = call(
        &store,
        "runs.continue_receipt.get",
        r#"{"run_id":"run","request_id":"req-delivered"}"#,
    );
    assert_eq!(put1, get1);
    assert_eq!(field(&store, &get1, "$.item.digest"), digest1);
    assert_eq!(field(&store, &get1, "$.item.turn"), "2");
    assert_eq!(field(&store, &get1, "$.item.max_turns"), "5");
    assert_eq!(field(&store, &get1, "$.item.state"), "delivered");

    // Idempotent duplicate put returns the same receipt.
    let dup = call(
        &store,
        "runs.continue_receipt.put",
        &format!(
            r#"{{"run_id":"run","request_id":"req-delivered","digest":"{digest1}","turn":2,"max_turns":5,"state":"delivered"}}"#
        ),
    );
    assert_eq!(dup, get1);

    // Conflicting digest for the same (run_id, request_id) is refused.
    let digest2 = "2".repeat(64);
    let conflict = store
        .workbench_request(
            "runs.continue_receipt.put",
            &format!(
                r#"{{"run_id":"run","request_id":"req-delivered","digest":"{digest2}","turn":2,"max_turns":5,"state":"delivered"}}"#
            ),
        )
        .unwrap_err();
    assert_eq!(conflict.code, "idempotency_conflict");

    // Store an unresolved receipt with error_code and error_message.
    let put_unresolved = call(
        &store,
        "runs.continue_receipt.put",
        &format!(
            r#"{{"run_id":"run","request_id":"req-unresolved","digest":"{digest2}","turn":3,"max_turns":5,"state":"unresolved","error_code":"E_CONTINUE_UNRESOLVED","error_message":"follow-up may or may not have been delivered"}}"#
        ),
    );
    assert_eq!(field(&store, &put_unresolved, "$.item.state"), "unresolved");
    assert_eq!(
        field(&store, &put_unresolved, "$.item.error_code"),
        "E_CONTINUE_UNRESOLVED"
    );

    // Reopen the store from disk (simulating daemon restart) and verify persistence.
    drop(store);
    let reopened = Store::open(&path).unwrap();
    let get_unresolved = call(
        &reopened,
        "runs.continue_receipt.get",
        r#"{"run_id":"run","request_id":"req-unresolved"}"#,
    );
    assert_eq!(
        field(&reopened, &get_unresolved, "$.item.error_code"),
        "E_CONTINUE_UNRESOLVED"
    );
    assert_eq!(
        field(&reopened, &get_unresolved, "$.item.error_message"),
        "follow-up may or may not have been delivered"
    );
    assert_eq!(field(&reopened, &get_unresolved, "$.item.turn"), "3");
}
