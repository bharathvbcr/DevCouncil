use dc_store::Store;

fn call(store: &Store, method: &str, raw: &str) -> String {
    store.workbench_request(method, raw).unwrap()
}

fn json_str(store: &Store, raw: &str, path: &str) -> Option<String> {
    store
        .connection()
        .query_row("SELECT json_extract(?1, ?2)", [raw, path], |r| r.get(0))
        .unwrap()
}

fn setup() -> Store {
    let store = Store::open_in_memory().unwrap();
    call(
        &store,
        "repositories.put",
        r#"{"id":"r1","request_id":"repo-1","expected_revision":0,"name":"App","identity_key":"git:app","remote_url":null}"#,
    );
    store
}

#[test]
fn owner_account_id_round_trips_preserves_on_omission_and_clears_on_null() {
    let store = setup();
    for (idx, acct) in [
        "gh:123456789",
        "g:110248495921238986420",
        "oidc:Auth0|User_42",
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("task-{idx}");
        let res = call(
            &store,
            "items.put",
            &format!(
                r#"{{"id":"{id}","request_id":"req-create-{idx}","expected_revision":0,"title":"Task {idx}","owner":"@alice","owner_account_id":"{acct}","repository_ids":["r1"],"primary_repository_id":"r1"}}"#
            ),
        );
        assert_eq!(
            json_str(&store, &res, "$.item.owner").as_deref(),
            Some("@alice")
        );
        assert_eq!(
            json_str(&store, &res, "$.item.owner_account_id").as_deref(),
            Some(acct)
        );

        // Omitting owner_account_id preserves the stored value.
        let preserved = call(
            &store,
            "items.put",
            &format!(
                r#"{{"id":"{id}","request_id":"req-omit-{idx}","expected_revision":1,"title":"Task {idx} updated","owner":"@alice-renamed","repository_ids":["r1"],"primary_repository_id":"r1"}}"#
            ),
        );
        assert_eq!(
            json_str(&store, &preserved, "$.item.owner").as_deref(),
            Some("@alice-renamed")
        );
        assert_eq!(
            json_str(&store, &preserved, "$.item.owner_account_id").as_deref(),
            Some(acct)
        );

        // Explicit null clears owner_account_id.
        let cleared = call(
            &store,
            "items.put",
            &format!(
                r#"{{"id":"{id}","request_id":"req-clear-{idx}","expected_revision":2,"title":"Task {idx} unassigned","owner":null,"owner_account_id":null,"repository_ids":["r1"],"primary_repository_id":"r1"}}"#
            ),
        );
        assert!(json_str(&store, &cleared, "$.item.owner").is_none());
        assert!(json_str(&store, &cleared, "$.item.owner_account_id").is_none());
    }
}

#[test]
fn owner_account_id_rejects_malformed_ids() {
    let store = setup();
    for (idx, bad) in [
        "@alice",
        "gh:notdigits",
        "gh:",
        "g:",
        "oidc:",
        "g:has space",
        "unknown:123",
    ]
    .into_iter()
    .enumerate()
    {
        let err = store
            .workbench_request(
                "items.put",
                &format!(
                    r#"{{"id":"bad-task","request_id":"req-bad-{idx}","expected_revision":0,"title":"Bad owner id","owner_account_id":"{bad}","repository_ids":["r1"],"primary_repository_id":"r1"}}"#
                ),
            )
            .expect_err("malformed owner_account_id must be rejected");
        assert_eq!(err.code, "invalid_input", "bad={bad:?}");
    }
}

#[test]
fn schema_17_tasks_with_plain_text_owner_survive_upgrade_to_18() {
    let store = setup();
    call(
        &store,
        "items.put",
        r#"{"id":"legacy-1","request_id":"req-leg-1","expected_revision":0,"title":"Legacy task","owner":"@legacy","repository_ids":["r1"],"primary_repository_id":"r1"}"#,
    );
    store
        .connection()
        .execute(
            "UPDATE work_items SET body = json_remove(body, '$.owner_account_id') WHERE id = 'legacy-1'",
            [],
        )
        .unwrap();
    store
        .connection()
        .execute("UPDATE work_meta SET version = 17 WHERE id = 1", [])
        .unwrap();

    let report = store.upgrade_workbench_profile().unwrap();
    assert_eq!(report.from, 17);
    assert_eq!(report.to, 18);

    let loaded = call(&store, "items.get", r#"{"id":"legacy-1"}"#);
    assert_eq!(
        json_str(&store, &loaded, "$.item.owner").as_deref(),
        Some("@legacy")
    );
    assert!(json_str(&store, &loaded, "$.item.owner_account_id").is_none());

    let updated = call(
        &store,
        "items.put",
        r#"{"id":"legacy-1","request_id":"req-leg-2","expected_revision":1,"title":"Legacy task edited","owner":"@legacy","owner_account_id":"oidc:sub-42","repository_ids":["r1"],"primary_repository_id":"r1"}"#,
    );
    assert_eq!(
        json_str(&store, &updated, "$.item.owner_account_id").as_deref(),
        Some("oidc:sub-42")
    );
}
