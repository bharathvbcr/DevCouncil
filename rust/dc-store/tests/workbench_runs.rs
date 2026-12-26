use dc_store::Store;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

mod support;

fn fixture() -> (Store, Arc<AtomicI64>) {
    let mut store = Store::open_in_memory().unwrap();
    let clock = Arc::new(AtomicI64::new(1000));
    let time = clock.clone();
    store.set_clock(move || time.load(Ordering::SeqCst));
    call(
        &store,
        "repositories.put",
        r#"{"id":"r","request_id":"r","expected_revision":0,"name":"Manvi","identity_key":"local:/checkout/.git"}"#,
    );
    call(
        &store,
        "items.put",
        r#"{"id":"t","request_id":"t","expected_revision":0,"title":"Keep E42","description":"Preserve exact evidence","repository_ids":["r"],"primary_repository_id":"r"}"#,
    );
    (store, clock)
}
fn call(store: &Store, method: &str, input: &str) -> String {
    request(store, method, input).unwrap_or_else(|e| panic!("{method}: {e}"))
}
fn request(store: &Store, method: &str, input: &str) -> Result<String, dc_store::workbench::Error> {
    store.workbench_request(method, &fixture_input(input))
}

/// The fixtures name POSIX checkouts (`/checkout`, `/worktrees/…`,
/// `local:/moved/.git`). `runs.prepare` resolves checkout paths and refuses one
/// that is not a directory, so each is rewritten to a real directory under the
/// temp dir; on Windows the same rewrite also makes them absolute.
fn fixture_input(input: &str) -> String {
    support::real_checkouts(input)
}

/// A path already under the checkout root is left as it is. On Linux the root
/// is `/tmp/dc-store-fixture-checkouts`, which starts with the `/tmp` fixture
/// prefix, and a second rewrite named a directory that was never created.
#[test]
fn a_path_already_under_the_checkout_root_is_not_rewritten_again() {
    let root = support::checkout_root();
    let raw = format!(r#"{{"git_dir":"{root}/checkout/again/.git","cwd":"/tmp/again"}}"#);
    let got = fixture_input(&raw);
    assert!(
        got.contains(&format!(r#""git_dir":"{root}/checkout/again/.git""#)),
        "{got}"
    );
    assert!(
        got.contains(&format!(r#""cwd":"{root}/tmp/again""#)),
        "{got}"
    );
    assert!(
        std::path::Path::new(&format!("{root}/checkout/again/.git")).is_dir(),
        "{got}"
    );
}

#[test]
fn a_fixture_checkout_is_rewritten_to_a_real_directory() {
    let raw = r#"{"cwd":"/worktrees/a","git_dir":"/checkout/.git","identity_key":"local:/moved/.git","effective_configuration":"{\"cwd\":\"/checkout\"}"}"#;
    let got = fixture_input(raw);
    let root = support::checkout_root();
    assert!(
        got.contains(&format!(r#""cwd":"{root}/worktrees/a""#)),
        "{got}"
    );
    assert!(
        got.contains(&format!(r#""git_dir":"{root}/checkout/.git""#)),
        "{got}"
    );
    assert!(got.contains(&format!("local:{root}/moved/.git")), "{got}");
    assert!(
        got.contains(&format!(r#"{{\"cwd\":\"{root}/checkout\"}}"#)),
        "{got}"
    );
    for dir in ["worktrees/a", "checkout", "moved"] {
        assert!(
            std::path::Path::new(&format!("{root}/{dir}")).is_dir(),
            "{dir}"
        );
    }
    assert_eq!(
        fixture_input(r#"{"cwd":"relative"}"#),
        r#"{"cwd":"relative"}"#
    );
}
fn text(store: &Store, raw: &str, path: &str) -> String {
    store
        .connection()
        .query_row("SELECT json_extract(?1,?2)", [raw, path], |r| r.get(0))
        .unwrap()
}
fn number(store: &Store, raw: &str, path: &str) -> i64 {
    store
        .connection()
        .query_row("SELECT json_extract(?1,?2)", [raw, path], |r| r.get(0))
        .unwrap()
}
const PREPARE: &str = r#"{"id":"run","request_id":"prepare","expected_revision":0,"task_id":"t","source_revision":1,"repository_id":"r","repository_revision":1,"provider":"codex","permission_mode":"ask","cwd":"/checkout","git_dir":"/checkout/.git","git_common_dir":"/checkout/.git","head_oid":null}"#;
const CLAIM: &str = r#"{"id":"run","request_id":"claim","expected_revision":1,"owner_id":"host-one","session_id":"terminal-one"}"#;
/// The profile-wide bound in `runs.rs`. Transcribed on purpose: the refusal
/// message is asserted to name it, so a change there fails here.
const CAPACITY: usize = 8;

/// A preparation for the same repository in a linked worktree `name`.
fn in_worktree(name: &str) -> String {
    PREPARE
        .replace("\"run\"", &format!("\"run-{name}\""))
        .replace("\"prepare\"", &format!("\"prepare-{name}\""))
        .replace(
            "\"cwd\":\"/checkout\"",
            &format!("\"cwd\":\"/worktrees/{name}\""),
        )
        .replace(
            "\"git_dir\":\"/checkout/.git\"",
            &format!("\"git_dir\":\"/checkout/.git/worktrees/{name}\""),
        )
}
fn reconcile(id: &str, revision: i64, reconciler: &str, prior: &str, reason: &str) -> String {
    format!(
        r#"{{"id":"{id}","request_id":"reconcile-{id}-{reconciler}-{revision}","expected_revision":{revision},"owner_id":"{reconciler}","prior_owner_id":"{prior}","reason":"{reason}"}}"#
    )
}

#[test]
fn a_relink_waits_for_live_runs_and_then_moves_new_runs_to_the_new_checkout() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    let relink = r#"{"id":"r","request_id":"relink","expected_revision":1,"identity_key":"local:/moved/.git"}"#;
    // A prepared attempt holds `/checkout`; moving the identity under it would
    // leave a run whose checkout no longer belongs to its repository.
    assert_eq!(
        request(&store, "repositories.relink", relink)
            .unwrap_err()
            .code,
        "repository_busy"
    );
    call(
        &store,
        "runs.cancel",
        r#"{"id":"run","request_id":"cancel","expected_revision":1}"#,
    );
    call(&store, "repositories.relink", relink);
    // The finished attempt keeps its repository and the checkout it ran in.
    let old = call(&store, "runs.get", r#"{"id":"run"}"#);
    assert_eq!(text(&store, &old, "$.item.repository_id"), "r");
    // Resolved by the store, so Windows spells it with backslashes.
    assert!(
        text(&store, &old, "$.item.git_dir")
            .replace('\\', "/")
            .ends_with("/checkout/.git")
    );
    // A new attempt is admitted only from the checkout the repository now names.
    let stale = PREPARE
        .replace("\"run\"", "\"run-stale\"")
        .replace("\"prepare\"", "\"prepare-stale\"")
        .replace("\"repository_revision\":1", "\"repository_revision\":2");
    assert_eq!(
        request(&store, "runs.prepare", &stale).unwrap_err().code,
        "repository_mismatch"
    );
    let moved = stale
        .replace("\"run-stale\"", "\"run-moved\"")
        .replace("\"prepare-stale\"", "\"prepare-moved\"")
        .replace("/checkout", "/moved");
    call(&store, "runs.prepare", &moved);
}

#[test]
fn a_record_that_has_run_anything_is_never_absorbed_by_a_relink() {
    let (store, _) = fixture();
    call(
        &store,
        "repositories.put",
        r#"{"id":"other","request_id":"other","expected_revision":0,"name":"Clone","identity_key":"local:/clone/.git"}"#,
    );
    let prepare = PREPARE
        .replace("\"run\"", "\"run-clone\"")
        .replace("\"prepare\"", "\"prepare-clone\"")
        .replace("\"repository_id\":\"r\"", "\"repository_id\":\"other\"")
        .replace("/checkout", "/clone");
    // The run is cancelled, so only its history remains — and history is
    // still something a record holds.
    call(
        &store,
        "items.put",
        r#"{"id":"t","request_id":"link-other","expected_revision":1,"title":"Keep E42","description":"Preserve exact evidence","repository_ids":["r","other"],"primary_repository_id":"r"}"#,
    );
    call(
        &store,
        "runs.prepare",
        &prepare.replace("\"source_revision\":1", "\"source_revision\":2"),
    );
    call(
        &store,
        "runs.cancel",
        r#"{"id":"run-clone","request_id":"cancel-clone","expected_revision":1}"#,
    );
    call(
        &store,
        "items.put",
        r#"{"id":"t","request_id":"unlink-other","expected_revision":2,"title":"Keep E42","description":"Preserve exact evidence","repository_ids":["r"],"primary_repository_id":"r"}"#,
    );
    let refused = request(
        &store,
        "repositories.relink",
        r#"{"id":"r","request_id":"relink","expected_revision":1,"identity_key":"local:/clone/.git","absorb_id":"other"}"#,
    )
    .unwrap_err();
    assert_eq!(refused.code, "repository_not_empty");
    assert!(refused.message.contains("1 run(s)"), "{}", refused.message);
    assert!(
        refused.message.contains("0 task link(s)"),
        "{}",
        refused.message
    );
}

#[test]
fn worktrees_of_one_repository_run_concurrently_but_one_checkout_holds_one_run() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    // Same repository, its own working tree: admitted. This is the case the
    // per-repository slot refused, and the reason only one task could run.
    call(&store, "runs.prepare", &in_worktree("a"));
    call(&store, "runs.prepare", &in_worktree("b"));
    let again = in_worktree("a")
        .replace("\"run-a\"", "\"run-a2\"")
        .replace("\"prepare-a\"", "\"prepare-a2\"");
    let refused = request(&store, "runs.prepare", &again).unwrap_err();
    assert_eq!(refused.code, "checkout_busy");
    assert!(refused.message.contains("another worktree"));
    let main_again = PREPARE
        .replace("\"run\"", "\"run-main2\"")
        .replace("\"prepare\"", "\"prepare-main2\"");
    assert_eq!(
        request(&store, "runs.prepare", &main_again)
            .unwrap_err()
            .code,
        "checkout_busy"
    );
    assert_eq!(
        number(&store, &call(&store, "runs.list", "{}"), "$.total"),
        3
    );
    // Releasing one checkout frees exactly that checkout.
    call(
        &store,
        "runs.cancel",
        r#"{"id":"run-a","request_id":"cancel-a","expected_revision":1}"#,
    );
    call(&store, "runs.prepare", &again);
    assert_eq!(
        request(&store, "runs.prepare", &main_again)
            .unwrap_err()
            .code,
        "checkout_busy"
    );
}

#[test]
fn a_reconciled_attempt_releases_its_checkout_as_an_uncertain_exit_with_a_notice() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    call(&store, "runs.claim", CLAIM);
    call(
        &store,
        "runs.started",
        r#"{"id":"run","request_id":"started","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","process_id":42,"process_start":"native-birth"}"#,
    );
    let second = PREPARE
        .replace("\"run\"", "\"second\"")
        .replace("\"prepare\"", "\"second-prepare\"");
    assert_eq!(
        request(&store, "runs.prepare", &second).unwrap_err().code,
        "checkout_busy"
    );
    let saved = call(
        &store,
        "runs.reconcile",
        &reconcile(
            "run",
            3,
            "host-two",
            "host-one",
            "owner process 7 is gone; child 42 is gone",
        ),
    );
    assert_eq!(text(&store, &saved, "$.item.state"), "exited");
    assert_eq!(number(&store, &saved, "$.item.outcome_uncertain"), 1);
    let exit: Option<i64> = store
        .connection()
        .query_row(
            "SELECT json_extract(?1,'$.item.exit_code')",
            [&saved],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(exit, None, "a reconciler never observed an exit status");
    assert!(text(&store, &saved, "$.item.reason").starts_with("Reconciled: owner process 7"));
    // The original owner and session are kept as the record of who ran it.
    assert_eq!(text(&store, &saved, "$.item.owner_id"), "host-one");
    call(&store, "runs.prepare", &second);
    let inbox = call(&store, "attention.list", r#"{"filter":"all"}"#);
    assert_eq!(text(&store, &inbox, "$.items[0].kind"), "run_unresolved");
    assert_eq!(text(&store, &inbox, "$.items[0].target_id"), "run");
    // An ended attempt cannot be reconciled again, nor finished by its owner.
    assert_eq!(
        request(
            &store,
            "runs.reconcile",
            &reconcile("run", 4, "host-three", "host-one", "again")
        )
        .unwrap_err()
        .code,
        "invalid_state"
    );
}

#[test]
fn reconciliation_refuses_the_owner_a_misnamed_owner_an_unstarted_attempt_and_no_evidence() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    // Prepared: nothing was ever claimed, and `cancel` is how that ends.
    assert_eq!(
        request(
            &store,
            "runs.reconcile",
            &reconcile("run", 1, "host-two", "host-one", "gone")
        )
        .unwrap_err()
        .code,
        "invalid_state"
    );
    call(&store, "runs.claim", CLAIM);
    for (input, code) in [
        // The live owner reports its own outcome; reconcile is for the others.
        (
            reconcile("run", 2, "host-one", "host-one", "gone"),
            "invalid_state",
        ),
        // A reconciler must name the owner it actually judged.
        (
            reconcile("run", 2, "host-two", "host-zero", "gone"),
            "owner_mismatch",
        ),
        (
            reconcile("run", 2, "host-two", "host-one", "   "),
            "invalid_input",
        ),
        (
            reconcile("run", 1, "host-two", "host-one", "gone"),
            "revision_conflict",
        ),
    ] {
        assert_eq!(
            request(&store, "runs.reconcile", &input).unwrap_err().code,
            code,
            "{input}"
        );
    }
    let extra =
        reconcile("run", 2, "host-two", "host-one", "gone").replacen('{', r#"{"exit_code":0,"#, 1);
    assert_eq!(
        request(&store, "runs.reconcile", &extra).unwrap_err().code,
        "invalid_input",
        "a reconciliation cannot claim an exit status"
    );
    assert_eq!(
        text(
            &store,
            &call(&store, "runs.get", r#"{"id":"run"}"#),
            "$.item.state"
        ),
        "starting"
    );
}

#[test]
fn concurrent_preparations_admit_one_per_checkout_and_never_exceed_capacity() {
    let (store, _) = fixture();
    let dir = std::env::temp_dir().join(format!(
        "dc-run-slots-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("profile.sqlite");
    store
        .connection()
        .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    let race = |inputs: Vec<String>| -> Vec<Result<String, dc_store::workbench::Error>> {
        let barrier = Arc::new(std::sync::Barrier::new(inputs.len()));
        std::thread::scope(|scope| {
            let handles: Vec<_> = inputs
                .into_iter()
                .map(|input| {
                    let barrier = barrier.clone();
                    let path = path.clone();
                    scope.spawn(move || {
                        let mut store = Store::open(&path).unwrap();
                        store.set_clock(|| 1000);
                        barrier.wait();
                        request(&store, "runs.prepare", &input)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        })
    };
    // Twelve writers for one checkout: exactly one wins, every loser is told
    // the checkout is taken — never a store error, never two runs.
    let same: Vec<String> = (0..12)
        .map(|i| {
            PREPARE
                .replace("\"run\"", &format!("\"same-{i}\""))
                .replace("\"prepare\"", &format!("\"same-prepare-{i}\""))
        })
        .collect();
    let outcomes = race(same);
    assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
    for refusal in outcomes.iter().filter_map(|r| r.as_ref().err()) {
        assert_eq!(refusal.code, "checkout_busy", "{}", refusal.message);
    }
    // Then sixteen distinct worktrees: the remaining capacity is admitted
    // and the rest are refused for capacity, not for a busy checkout.
    let outcomes = race((0..16).map(|i| in_worktree(&format!("w{i}"))).collect());
    assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), CAPACITY - 1);
    for refusal in outcomes.iter().filter_map(|r| r.as_ref().err()) {
        assert_eq!(refusal.code, "capacity_reached", "{}", refusal.message);
    }
    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        number(&reopened, &call(&reopened, "runs.list", "{}"), "$.total"),
        CAPACITY as i64
    );
    drop(reopened);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn failed_managed_initialization_keeps_process_evidence_and_never_forges_a_thread() {
    let (store, _) = fixture();
    call(
        &store,
        "runs.prepare",
        &PREPARE.replace("\"provider\":", "\"kind\":\"managed\",\"provider\":"),
    );
    call(
        &store,
        "runs.claim",
        &CLAIM.replace("\"owner_id\":", "\"kind\":\"managed\",\"owner_id\":"),
    );
    call(
        &store,
        "runs.started",
        r#"{"id":"run","request_id":"started","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","process_id":42,"process_start":"native-birth"}"#,
    );
    let finish = r#"{"id":"run","request_id":"finish","expected_revision":3,"owner_id":"host-one","session_id":"terminal-one","outcome":"exited","exit_code":0,"reason":"Handshake rejected; process reaped","provider_state":"failed"}"#;
    for status in ["ready", "running", "completed"] {
        assert!(
            request(
                &store,
                "runs.finish",
                &finish.replace("\"failed\"", &format!("\"{status}\""))
            )
            .is_err()
        );
    }
    let result = call(&store, "runs.finish", finish);
    assert_eq!(text(&store, &result, "$.item.provider_state"), "failed");
    assert_eq!(
        text(&store, &result, "$.item.process_start"),
        "native-birth"
    );
    assert!(!result.contains("provider_thread_id"));
    let notices = call(&store, "attention.list", r#"{"task_id":"t"}"#);
    assert_eq!(text(&store, &notices, "$.items[0].kind"), "run_exit_failed");
    let task = call(&store, "items.get", r#"{"id":"t"}"#);
    assert_eq!(number(&store, &task, "$.item.revision"), 1);
    call(
        &store,
        "runs.prepare",
        &PREPARE
            .replace("\"run\"", "\"retry\"")
            .replace("\"prepare\"", "\"prepare-retry\""),
    );
}

#[test]
fn terminal_finish_cannot_introduce_managed_provider_evidence() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    call(&store, "runs.claim", CLAIM);
    assert!(request(&store, "runs.finish", r#"{"id":"run","request_id":"finish","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","outcome":"failed","reason":"Not started","provider_state":"failed"}"#).is_err());
}

#[test]
fn managed_kind_cannot_be_claimed_as_a_terminal_and_protocol_receipts_are_owned() {
    let (store, _) = fixture();
    let prepared = call(
        &store,
        "runs.prepare",
        &PREPARE.replace("\"provider\":", "\"kind\":\"managed\",\"provider\":"),
    );
    assert_eq!(text(&store, &prepared, "$.item.kind"), "managed");
    assert_eq!(
        request(&store, "runs.claim", CLAIM).unwrap_err().code,
        "run_kind_mismatch"
    );
    call(
        &store,
        "runs.claim",
        &CLAIM.replace("\"owner_id\":", "\"kind\":\"managed\",\"owner_id\":"),
    );
    let protocol = r#"{"id":"run","request_id":"protocol","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","provider_thread_id":"thread","provider_turn_id":null,"provider_state":"ready","effective_configuration":"{\"cwd\":\"/checkout\",\"sandbox\":{\"type\":\"readOnly\",\"networkAccess\":false}}","output":"","output_truncated":false}"#;
    assert!(
        request(
            &store,
            "runs.protocol",
            &protocol.replace("host-one", "other")
        )
        .is_err()
    );
    assert_eq!(
        request(&store, "runs.protocol", protocol).unwrap_err().code,
        "invalid_state"
    );
    call(
        &store,
        "runs.started",
        r#"{"id":"run","request_id":"started","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","process_id":42,"process_start":"native-birth"}"#,
    );
    let protocol = protocol.replace("\"expected_revision\":2", "\"expected_revision\":3");
    call(&store, "runs.protocol", &protocol);
    let page = call(&store, "runs.list", "{}");
    assert!(
        !page.contains("effective_configuration"),
        "history transferred full provider settings"
    );
    assert!(
        !page.contains("\"output\":"),
        "history transferred full provider output"
    );
    assert!(call(&store, "runs.get", r#"{"id":"run"}"#).contains("effective_configuration"));
    assert_eq!(
        number(
            &store,
            &call(&store, "items.get", r#"{"id":"t"}"#),
            "$.item.revision"
        ),
        1
    );
    let changed = protocol
        .replace("\"protocol\"", "\"different\"")
        .replace("\"expected_revision\":3", "\"expected_revision\":4")
        .replace("\"thread\"", "\"other-thread\"");
    assert!(request(&store, "runs.protocol", &changed).is_err());
}

#[test]
fn newest_run_pages_keep_equal_timestamp_ties_and_exact_totals() {
    let (store, _) = fixture();
    for name in ["a", "b", "c"] {
        call(
            &store,
            "runs.prepare",
            &PREPARE
                .replace("\"run\"", &format!("\"{name}\""))
                .replace("\"prepare\"", &format!("\"prepare-{name}\"")),
        );
        call(
            &store,
            "runs.cancel",
            &format!(r#"{{"id":"{name}","request_id":"cancel-{name}","expected_revision":1}}"#),
        );
    }
    let first = call(
        &store,
        "runs.list",
        r#"{"task_id":"t","newest":true,"limit":1}"#,
    );
    assert_eq!(text(&store, &first, "$.items[0].id"), "c");
    assert_eq!(number(&store, &first, "$.total"), 3);
    let cursor = text(&store, &first, "$.next_cursor");
    let next = call(
        &store,
        "runs.list",
        &format!(r#"{{"task_id":"t","newest":true,"limit":2,"cursor":"{cursor}"}}"#),
    );
    assert_eq!(text(&store, &next, "$.items[0].id"), "b");
    assert_eq!(text(&store, &next, "$.items[1].id"), "a");
    assert_eq!(number(&store, &next, "$.total"), 3);
    assert_eq!(number(&store, &next, "$.has_more"), 0);
    assert_eq!(
        text(
            &store,
            &call(&store, "runs.list", r#"{"limit":1}"#),
            "$.items[0].id"
        ),
        "a"
    );
}

#[test]
fn run_snapshots_preserve_branch_identity_and_refuse_malformed_refs() {
    let (store, _) = fixture();
    let input = PREPARE.replace(
        "\"head_oid\":null",
        "\"head_oid\":null,\"head_ref\":\"refs/heads/main\"",
    );
    let prepared = call(&store, "runs.prepare", &input);
    assert_eq!(
        text(&store, &prepared, "$.item.head_ref"),
        "refs/heads/main"
    );
    assert_eq!(call(&store, "runs.prepare", &input), prepared);
    for branch in [
        "main",
        "refs/tags/main",
        "refs/heads/",
        "refs/heads/a..b",
        "refs/heads/with space",
    ] {
        let (store, _) = fixture();
        assert_eq!(
            request(
                &store,
                "runs.prepare",
                &input.replace("refs/heads/main", branch)
            )
            .unwrap_err()
            .code,
            "invalid_input"
        );
        assert_eq!(
            number(&store, &call(&store, "runs.list", "{}"), "$.total"),
            0
        );
    }
}

#[test]
fn a_launch_snapshot_is_durable_and_claim_receipts_never_authorize_a_second_spawn() {
    let (store, _) = fixture();
    let prepared = call(&store, "runs.prepare", PREPARE);
    assert_eq!(text(&store, &prepared, "$.item.state"), "prepared");
    assert_eq!(call(&store, "runs.prepare", PREPARE), prepared);
    let captured = call(&store, "runs.get", r#"{"id":"run"}"#);
    assert_eq!(
        text(&store, &captured, "$.item.brief.task.description"),
        "Preserve exact evidence"
    );
    // The attempt records the guidance it was given, so what an agent was told
    // does not depend on which host or harness binary launched it.
    assert!(
        text(&store, &captured, "$.item.brief.markdown").starts_with(&format!(
            "# Task brief v1\n\n{}\n{}\n\n## Title\n",
            dc_store::workbench::AGENT_GUIDANCE_HEADING,
            dc_store::workbench::AGENT_GUIDANCE.trim()
        ))
    );
    let claimed = call(&store, "runs.claim", CLAIM);
    assert_eq!(text(&store, &claimed, "$.item.state"), "starting");
    assert_eq!(
        request(&store, "runs.claim", CLAIM).unwrap_err().code,
        "claim_consumed"
    );
    assert_eq!(
        text(
            &store,
            &call(&store, "runs.get", r#"{"id":"run"}"#),
            "$.item.session_id"
        ),
        "terminal-one"
    );
    assert_eq!(
        number(
            &store,
            &call(&store, "items.get", r#"{"id":"t"}"#),
            "$.item.revision"
        ),
        1
    );
}

#[test]
fn launch_claims_refuse_changed_task_or_repository_and_expired_preparation() {
    for change in [0, 1, 2] {
        let (store, time) = fixture();
        call(&store, "runs.prepare", PREPARE);
        match change {
            0 => {
                call(
                    &store,
                    "items.put",
                    r#"{"id":"t","request_id":"edit","expected_revision":1,"title":"Changed task","repository_ids":["r"],"primary_repository_id":"r"}"#,
                );
            }
            1 => {
                call(
                    &store,
                    "repositories.put",
                    r#"{"id":"r","request_id":"rename","expected_revision":1,"name":"Renamed repo","identity_key":"local:/checkout/.git"}"#,
                );
            }
            _ => time.store(1300, Ordering::SeqCst),
        }
        let error = request(&store, "runs.claim", CLAIM).unwrap_err();
        assert_eq!(
            error.code,
            if change == 2 {
                "expired"
            } else {
                "revision_conflict"
            }
        );
        let stored = call(&store, "runs.get", r#"{"id":"run"}"#);
        assert_eq!(text(&store, &stored, "$.item.state"), "prepared");
        assert_eq!(text(&store, &stored, "$.item.brief.task.title"), "Keep E42");
    }
}

#[test]
fn only_the_claim_owner_can_report_process_lifecycle_and_exit_never_accepts_a_task() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    call(&store, "runs.claim", CLAIM);
    let start = r#"{"id":"run","request_id":"started","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","process_id":42,"process_start":"boot-one:birth-two"}"#;
    assert_eq!(
        request(
            &store,
            "runs.started",
            &start.replace("host-one", "host-two")
        )
        .unwrap_err()
        .code,
        "owner_mismatch"
    );
    let started = call(&store, "runs.started", start);
    let events = call(&store, "events.list", "{}");
    assert_eq!(call(&store, "runs.started", start), started);
    assert_eq!(call(&store, "events.list", "{}"), events);
    call(
        &store,
        "runs.finish",
        r#"{"id":"run","request_id":"exited","expected_revision":3,"owner_id":"host-one","session_id":"terminal-one","outcome":"exited","exit_code":0,"reason":"Process exited normally"}"#,
    );
    let result = call(&store, "runs.get", r#"{"id":"run"}"#);
    assert_eq!(text(&store, &result, "$.item.state"), "exited");
    assert_eq!(number(&store, &result, "$.item.exit_code"), 0);
    let task = call(&store, "items.get", r#"{"id":"t"}"#);
    assert_eq!(text(&store, &task, "$.item.status"), "backlog");
    assert_eq!(number(&store, &task, "$.item.revision"), 1);
}

#[test]
fn deleting_a_task_keeps_its_run_history_and_snapshots_available() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    call(
        &store,
        "items.delete",
        r#"{"id":"t","request_id":"delete","expected_revision":1,"even_if_running":true}"#,
    );
    let history = call(&store, "runs.list", r#"{"task_id":"t","limit":1}"#);
    assert_eq!(number(&store, &history, "$.total"), 1);
    assert_eq!(text(&store, &history, "$.items[0].task_title"), "Keep E42");
    assert!(
        !history.contains("Preserve exact evidence"),
        "run listing fetched the full source brief"
    );
    let saved = call(&store, "runs.get", r#"{"id":"run"}"#);
    assert_eq!(
        text(&store, &saved, "$.item.brief.task.description"),
        "Preserve exact evidence"
    );
    assert_eq!(
        request(&store, "runs.claim", CLAIM).unwrap_err().code,
        "not_found"
    );
}

#[test]
fn claim_event_failure_rolls_back_the_execution_claim_and_its_receipt() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    store.connection().execute_batch("CREATE TRIGGER fail_claim BEFORE INSERT ON work_events WHEN new.kind='runs.claim' BEGIN SELECT RAISE(ABORT,'fixture claim event failure'); END").unwrap();
    assert_eq!(
        request(&store, "runs.claim", CLAIM).unwrap_err().code,
        "store_error"
    );
    assert_eq!(
        text(
            &store,
            &call(&store, "runs.get", r#"{"id":"run"}"#),
            "$.item.state"
        ),
        "prepared"
    );
    store
        .connection()
        .execute_batch("DROP TRIGGER fail_claim")
        .unwrap();
    call(&store, "runs.claim", CLAIM);
    assert_eq!(
        request(&store, "runs.claim", CLAIM).unwrap_err().code,
        "claim_consumed"
    );
}

#[test]
fn uncertain_processes_keep_the_repository_reserved_and_cannot_turn_into_success() {
    let (store, clock) = fixture();
    call(&store, "runs.prepare", PREPARE);
    call(&store, "runs.claim", CLAIM);
    call(
        &store,
        "runs.finish",
        r#"{"id":"run","request_id":"uncertain","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","outcome":"unresolved","reason":"Host connection lost before spawn confirmation"}"#,
    );
    clock.store(100_000, Ordering::SeqCst);
    let other = PREPARE
        .replace("\"run\"", "\"second\"")
        .replace("\"prepare\"", "\"second-prepare\"");
    assert_eq!(
        request(&store, "runs.prepare", &other).unwrap_err().code,
        "checkout_busy"
    );
    let false_success = r#"{"id":"run","request_id":"false-success","expected_revision":3,"owner_id":"host-one","session_id":"terminal-one","outcome":"exited","exit_code":0,"reason":"Time passed"}"#;
    assert_eq!(
        request(&store, "runs.finish", false_success)
            .unwrap_err()
            .code,
        "invalid_state"
    );
    assert_eq!(
        number(
            &store,
            &call(&store, "runs.get", r#"{"id":"run"}"#),
            "$.item.outcome_uncertain"
        ),
        1
    );
}

#[test]
fn schema_four_upgrade_rolls_back_on_conflict_and_preserves_existing_tasks() {
    let (store, _) = fixture();
    let task = call(&store, "items.get", r#"{"id":"t"}"#);
    // Retain an empty conflicting input table. The migration must roll back
    // the run table and indexes created before discovering that conflict.
    store
        .connection()
        .execute_batch("DROP TABLE work_item_links; DROP INDEX work_items_archive; DROP INDEX work_items_completed; ALTER TABLE work_items DROP COLUMN archived; ALTER TABLE work_items DROP COLUMN completed_at; DROP TABLE work_decisions; DROP TABLE work_notification_deliveries; DROP TABLE work_notification_settings; DROP TABLE work_attention; DROP TABLE work_runs; UPDATE work_meta SET version=4 WHERE id=1")
        .unwrap();
    assert_eq!(
        store.upgrade_workbench_profile().unwrap_err().code,
        "store_error"
    );
    let state: (i64,i64) = store.connection().query_row("SELECT version,(SELECT count(*) FROM sqlite_master WHERE name='work_runs') FROM work_meta WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(state, (4, 0));
    store
        .connection()
        .execute_batch("DROP TABLE work_run_inputs")
        .unwrap();
    store.upgrade_workbench_profile().unwrap();
    assert_eq!(call(&store, "items.get", r#"{"id":"t"}"#), task);
    assert_eq!(
        number(&store, &call(&store, "runs.list", "{}"), "$.total"),
        0
    );
    assert_eq!(
        store
            .connection()
            .query_row("SELECT version FROM work_meta WHERE id=1", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        20
    );
}

#[test]
fn independent_connections_share_one_consumable_claim_and_reopening_cannot_reissue_it() {
    let (store, _) = fixture();
    call(&store, "runs.prepare", PREPARE);
    let dir = std::env::temp_dir().join(format!(
        "manvi-run-claim-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("profile.sqlite");
    store
        .connection()
        .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    let a = Store::open(&path).unwrap();
    let b = Store::open(&path).unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let outcomes = std::thread::scope(|scope| {
        let first = barrier.clone();
        let a = scope.spawn(move || {
            let mut a = a;
            a.set_clock(|| 1000);
            first.wait();
            request(&a, "runs.claim", CLAIM)
        });
        let b = scope.spawn(move || {
            let mut b = b;
            b.set_clock(|| 1000);
            barrier.wait();
            request(&b, "runs.claim", CLAIM)
        });
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter_map(|r| r.as_ref().err())
            .next()
            .unwrap()
            .code,
        "claim_consumed"
    );
    {
        let reopened = Store::open(&path).unwrap();
        assert_eq!(
            request(&reopened, "runs.claim", CLAIM).unwrap_err().code,
            "claim_consumed"
        );
        assert_eq!(
            text(
                &reopened,
                &call(&reopened, "runs.get", r#"{"id":"run"}"#),
                "$.item.state"
            ),
            "starting"
        );
        assert_eq!(
            reopened
                .connection()
                .query_row(
                    "SELECT count(*) FROM work_events WHERE kind='runs.claim'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn preparation_limits_and_pagination_preserve_counts_without_copying_source_bodies() {
    let (store, _) = fixture();
    for i in 0..=CAPACITY {
        call(
            &store,
            "repositories.put",
            &format!(
                r#"{{"id":"r{i}","request_id":"repo-{i}","expected_revision":0,"name":"Repository {i}","identity_key":"local:/checkout/{i}/.git"}}"#
            ),
        );
        call(
            &store,
            "items.put",
            &format!(
                r#"{{"id":"t{i}","request_id":"task-{i}","expected_revision":0,"title":"Task {i}","description":"Large source text must stay outside lifecycle events","repository_ids":["r{i}"],"primary_repository_id":"r{i}"}}"#
            ),
        );
    }
    let prepare = |i: usize| {
        PREPARE
            .replace("\"run\"", &format!("\"run-{i}\""))
            .replace("\"prepare\"", &format!("\"prepare-{i}\""))
            .replace("\"t\"", &format!("\"t{i}\""))
            .replace("\"r\"", &format!("\"r{i}\""))
            .replace("/checkout", &format!("/checkout/{i}"))
    };
    for i in 0..CAPACITY {
        call(&store, "runs.prepare", &prepare(i));
    }
    let full = request(&store, "runs.prepare", &prepare(CAPACITY)).unwrap_err();
    assert_eq!(full.code, "capacity_reached");
    assert!(
        full.message
            .starts_with(&format!("{CAPACITY} runs are already")),
        "the refusal must state the bound it enforces: {}",
        full.message
    );
    let first = call(&store, "runs.list", r#"{"limit":1}"#);
    assert_eq!(number(&store, &first, "$.total"), CAPACITY as i64);
    assert_eq!(number(&store, &first, "$.shown"), 1);
    assert!(!first.contains("Large source text"));
    let cursor = text(&store, &first, "$.next_cursor");
    let second = call(
        &store,
        "runs.list",
        &format!(r#"{{"limit":1,"cursor":"{cursor}"}}"#),
    );
    assert_eq!(number(&store, &second, "$.total"), CAPACITY as i64);
    assert_eq!(text(&store, &second, "$.items[0].id"), "run-1");
    assert_eq!(number(&store, &second, "$.has_more"), 1);
    call(
        &store,
        "runs.cancel",
        r#"{"id":"run-0","request_id":"cancel-zero","expected_revision":1}"#,
    );
    call(&store, "runs.prepare", &prepare(CAPACITY));
    assert_eq!(
        number(
            &store,
            &call(&store, "runs.list", r#"{"state":"cancelled"}"#),
            "$.total"
        ),
        1
    );
    assert_eq!(store.connection().query_row("SELECT count(*) FROM work_events WHERE kind LIKE 'runs.%' AND instr(payload,'Large source text')>0",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    assert_eq!(
        store
            .connection()
            .query_row("SELECT count(*) FROM work_run_inputs", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        CAPACITY as i64 + 1
    );
    assert!(
        store
            .connection()
            .execute(
                "UPDATE work_run_inputs SET brief='{}' WHERE run_id='run-0'",
                []
            )
            .is_err()
    );
}

#[test]
fn grok_antigravity_and_manvi_are_supported_providers() {
    let (store, _) = fixture();
    for provider in ["grok", "agy", "manvi"] {
        let input = PREPARE
            .replace(r#""id":"run""#, &format!(r#""id":"run-{provider}""#))
            .replace(
                r#""request_id":"prepare""#,
                &format!(r#""request_id":"prepare-{provider}""#),
            )
            .replace(
                r#""provider":"codex""#,
                &format!(r#""provider":"{provider}""#),
            );
        let raw = call(&store, "runs.prepare", &input);
        assert_eq!(text(&store, &raw, "$.item.provider"), provider);
        assert_eq!(text(&store, &raw, "$.item.kind"), "external_terminal");
        call(
            &store,
            "runs.cancel",
            &format!(
                r#"{{"id":"run-{provider}","request_id":"cancel-{provider}","expected_revision":1}}"#
            ),
        );
    }
}

#[test]
fn malformed_or_unrelated_launch_inputs_never_reserve_a_slot() {
    let (store, _) = fixture();
    for input in [
        PREPARE.replace("\"ask\"", "\"unknown\""),
        PREPARE.replace("\"codex\"", "\"other\""),
        PREPARE.replace("\"repository_revision\":1", "\"repository_revision\":2"),
        PREPARE.replace("\"cwd\":\"/checkout\"", "\"cwd\":\"relative\""),
        PREPARE.replace("\"head_oid\":null", "\"head_oid\":\"short\""),
        PREPARE.replace(
            "\"git_common_dir\":\"/checkout/.git\"",
            "\"git_common_dir\":\"/other/.git\"",
        ),
        PREPARE.trim_end_matches('}').to_owned() + ",\"acknowledge_bypass\":true}",
        PREPARE.trim_end_matches('}').to_owned() + ",\"skip_permissions\":true}",
    ] {
        assert!(
            request(&store, "runs.prepare", &input).is_err(),
            "accepted {input}"
        );
        assert_eq!(
            number(&store, &call(&store, "runs.list", "{}"), "$.total"),
            0
        );
    }
}

#[test]
fn bypass_is_explicit_for_each_new_attempt_and_claimed_runs_cannot_be_cancelled_as_unstarted() {
    let (store, _) = fixture();
    let bypass = PREPARE.replace("\"ask\"", "\"bypass\"");
    assert_eq!(
        request(&store, "runs.prepare", &bypass).unwrap_err().code,
        "invalid_input"
    );
    let acknowledged = bypass.trim_end_matches('}').to_owned() + ",\"acknowledge_bypass\":true}";
    call(&store, "runs.prepare", &acknowledged);
    call(&store, "runs.claim", CLAIM);
    assert_eq!(
        request(
            &store,
            "runs.cancel",
            r#"{"id":"run","request_id":"cancel","expected_revision":2}"#
        )
        .unwrap_err()
        .code,
        "invalid_state"
    );
    assert_eq!(
        request(
            &store,
            "runs.prepare",
            &bypass
                .replace("\"run\"", "\"retry\"")
                .replace("\"prepare\"", "\"retry-prepare\"")
        )
        .unwrap_err()
        .code,
        "invalid_input"
    );
}

/// The host names how many attempts may be live at once; the store enforces
/// exactly that number, refuses a malformed one as input, and never lets a
/// host raise it past the shared ceiling.
#[test]
fn a_host_named_run_limit_is_enforced_exactly_and_bounded() {
    use dc_store::workbench::{DEFAULT_ACTIVE_RUNS, MAX_ACTIVE_RUNS_CEILING};
    assert_eq!(DEFAULT_ACTIVE_RUNS, CAPACITY as i64);
    let with_limit = |name: &str, limit: &str| {
        in_worktree(name).replacen('{', &format!(r#"{{"max_active_runs":{limit},"#), 1)
    };
    let (store, _) = fixture();
    for bad in [
        "0",
        "-1",
        "65",
        "1.5",
        "\"8\"",
        "true",
        "[8]",
        "9007199254740991",
    ] {
        let refused = request(&store, "runs.prepare", &with_limit("bad", bad)).unwrap_err();
        assert_eq!(
            refused.code, "invalid_input",
            "max_active_runs={bad}: {}",
            refused.message
        );
    }
    assert_eq!(
        number(&store, &call(&store, "runs.list", "{}"), "$.total"),
        0,
        "a refused limit must not leave a run behind"
    );
    // A limit of one admits one, and the refusal names the limit in force.
    call(&store, "runs.prepare", &with_limit("one", "1"));
    let full = request(&store, "runs.prepare", &with_limit("two", "1")).unwrap_err();
    assert_eq!(full.code, "capacity_reached");
    assert!(
        full.message.starts_with("1 runs are already"),
        "{}",
        full.message
    );
    // Raising it admits more at once; lowering it below what is live refuses
    // new work without touching the attempts already admitted.
    for i in 0..11 {
        call(
            &store,
            "runs.prepare",
            &with_limit(&format!("raised-{i}"), "12"),
        );
    }
    let full = request(&store, "runs.prepare", &with_limit("raised-12", "12")).unwrap_err();
    assert_eq!(full.code, "capacity_reached");
    let lowered = request(&store, "runs.prepare", &with_limit("lowered", "2")).unwrap_err();
    assert_eq!(lowered.code, "capacity_reached");
    assert!(
        lowered.message.starts_with("2 runs are already"),
        "{}",
        lowered.message
    );
    assert_eq!(
        number(&store, &call(&store, "runs.list", "{}"), "$.total"),
        12
    );
    // Omitted means the default, so a client that never names a limit keeps
    // the bound it always had.
    let (store, _) = fixture();
    for i in 0..CAPACITY {
        call(
            &store,
            "runs.prepare",
            &in_worktree(&format!("default-{i}")),
        );
    }
    assert_eq!(
        request(&store, "runs.prepare", &in_worktree("default-over"))
            .unwrap_err()
            .code,
        "capacity_reached"
    );
    // And the ceiling itself is reachable, and is the last admission.
    let (store, _) = fixture();
    let ceiling = MAX_ACTIVE_RUNS_CEILING.to_string();
    for i in 0..MAX_ACTIVE_RUNS_CEILING {
        call(
            &store,
            "runs.prepare",
            &with_limit(&format!("c{i}"), &ceiling),
        );
    }
    assert_eq!(
        request(&store, "runs.prepare", &with_limit("c-over", &ceiling))
            .unwrap_err()
            .code,
        "capacity_reached"
    );
}

/// Eighty writers race a limit of sixty-four, each in its own worktree: the
/// admission count is exactly the limit — the check and the insert are one
/// transaction, so concurrency can never overshoot a raised limit.
#[test]
fn racing_preparations_never_exceed_a_raised_limit() {
    use dc_store::workbench::MAX_ACTIVE_RUNS_CEILING;
    let (store, _) = fixture();
    let dir = std::env::temp_dir().join(format!(
        "dc-run-limit-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("profile.sqlite");
    store
        .connection()
        .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    let inputs: Vec<String> = (0..80)
        .map(|i| {
            in_worktree(&format!("race-{i}")).replacen(
                '{',
                &format!(r#"{{"max_active_runs":{MAX_ACTIVE_RUNS_CEILING},"#),
                1,
            )
        })
        .collect();
    let barrier = Arc::new(std::sync::Barrier::new(inputs.len()));
    let outcomes: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = inputs
            .into_iter()
            .map(|input| {
                let barrier = barrier.clone();
                let path = path.clone();
                scope.spawn(move || {
                    let mut store = Store::open(&path).unwrap();
                    store.set_clock(|| 1000);
                    barrier.wait();
                    request(&store, "runs.prepare", &input)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(
        outcomes.iter().filter(|r| r.is_ok()).count() as i64,
        MAX_ACTIVE_RUNS_CEILING
    );
    for refusal in outcomes.iter().filter_map(|r| r.as_ref().err()) {
        assert_eq!(refusal.code, "capacity_reached", "{}", refusal.message);
    }
    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        number(&reopened, &call(&reopened, "runs.list", "{}"), "$.total"),
        MAX_ACTIVE_RUNS_CEILING
    );
    drop(reopened);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_run_keeps_the_model_it_was_launched_with_and_refuses_malformed_choices() {
    let (store, _) = fixture();
    let chosen = PREPARE.replace(
        r#""head_oid":null"#,
        r#""head_oid":null,"model_choice":{"model":"opus","effort":"high"}"#,
    );
    call(&store, "runs.prepare", &chosen);
    let run = call(&store, "runs.get", r#"{"id":"run"}"#);
    assert_eq!(text(&store, &run, "$.item.model_choice.model"), "opus");
    assert_eq!(text(&store, &run, "$.item.model_choice.effort"), "high");
    // The listing carries it too, so a history row can say what each attempt ran on.
    let listed = call(&store, "runs.list", r#"{"task_id":"t"}"#);
    assert_eq!(
        text(&store, &listed, "$.items[0].model_choice.model"),
        "opus"
    );

    // No choice is recorded as null, not as the host's current default.
    call(&store, "runs.prepare", &in_worktree("plain"));
    let run = call(&store, "runs.get", r#"{"id":"run-plain"}"#);
    let kind: String = store
        .connection()
        .query_row("SELECT json_type(?1,'$.item.model_choice')", [&run], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(kind, "null");

    for (n, bad) in [
        r#""model_choice":"opus""#,
        r#""model_choice":{"model":""}"#,
        r#""model_choice":{"model":7}"#,
        r#""model_choice":{"Model":"opus"}"#,
        r#""model_choice":{"model":"opus\u0007"}"#,
        r#""model_choice":{"a":"1","b":"1","c":"1","d":"1","e":"1","f":"1","g":"1","h":"1","i":"1"}"#,
    ]
    .iter()
    .enumerate()
    {
        let input = in_worktree(&format!("bad{n}"))
            .replace(r#""head_oid":null"#, &format!(r#""head_oid":null,{bad}"#));
        assert_eq!(
            request(&store, "runs.prepare", &input).unwrap_err().code,
            "invalid_input",
            "{bad}"
        );
    }
}

#[test]
fn deleting_a_task_is_refused_while_a_run_may_still_be_working_on_it() {
    let (store, clock) = fixture();
    call(&store, "runs.prepare", PREPARE);
    let delete = r#"{"id":"t","request_id":"del","expected_revision":1}"#;
    let refused = request(&store, "items.delete", delete).unwrap_err();
    assert_eq!(refused.code, "task_in_use", "{refused}");
    // The task is untouched, and the refusal left no receipt behind.
    assert_eq!(
        number(
            &store,
            &call(&store, "items.get", r#"{"id":"t"}"#),
            "$.item.revision"
        ),
        1
    );
    // The explicit override is the only way past it.
    let forced =
        r#"{"id":"t","request_id":"del-forced","expected_revision":1,"even_if_running":true}"#;
    call(&store, "items.delete", forced);
    // A prepared run that expired no longer holds the task.
    let (store, clock2) = fixture();
    let _ = clock;
    call(&store, "runs.prepare", PREPARE);
    clock2.store(1000 + 10_000_000, Ordering::SeqCst);
    call(
        &store,
        "items.delete",
        r#"{"id":"t","request_id":"del-late","expected_revision":1}"#,
    );
}

#[test]
fn a_task_creation_decided_from_a_stale_scan_is_refused() {
    let (store, _) = fixture();
    let latest = |s: &Store| number(s, &call(s, "events.list", "{}"), "$.latest_sequence");
    let new_task = |id: &str, scan: i64| {
        format!(
            r#"{{"id":"{id}","request_id":"{id}","expected_revision":0,"title":"{id}","repository_ids":["r"],"primary_repository_id":"r","scan_sequence":{scan}}}"#
        )
    };
    let scanned = latest(&store);
    assert!(scanned > 0);
    call(&store, "items.put", &new_task("fresh", scanned));
    // Another writer's change since the scan: the same scan no longer stands.
    let refused = request(&store, "items.put", &new_task("late", scanned)).unwrap_err();
    assert_eq!(refused.code, "board_changed", "{refused}");
    call(&store, "items.put", &new_task("late", latest(&store)));
    // The guard applies to creation only; editing with a stale scan is not a
    // related-task decision.
    call(
        &store,
        "items.put",
        &format!(
            r#"{{"id":"late","request_id":"edit","expected_revision":1,"title":"late edited","repository_ids":["r"],"primary_repository_id":"r","scan_sequence":{scanned}}}"#
        ),
    );
}

#[test]
fn external_terminal_thread_binding_is_owned_immutable_and_preserved_across_finish() {
    let (store, _) = fixture();
    let agy_prepare = PREPARE.replace(r#""provider":"codex""#, r#""provider":"agy""#);
    call(&store, "runs.prepare", &agy_prepare);
    // Cannot bind before launch claim (`prepared` has no owner/session).
    assert_eq!(
        request(
            &store,
            "runs.bind_thread",
            r#"{"id":"run","request_id":"bind-early","expected_revision":1,"owner_id":"host-one","session_id":"terminal-one","provider_thread_id":"conv-123"}"#
        )
        .unwrap_err()
        .code,
        "invalid_state"
    );
    call(&store, "runs.claim", CLAIM);
    // Reject wrong owner, wrong session, blank, control chars, or path traversal.
    assert_eq!(
        request(
            &store,
            "runs.bind_thread",
            r#"{"id":"run","request_id":"bind-wrong-owner","expected_revision":2,"owner_id":"host-two","session_id":"terminal-one","provider_thread_id":"conv-123"}"#
        )
        .unwrap_err()
        .code,
        "owner_mismatch"
    );
    for (idx, bad) in [
        r#""""#,
        r#""   ""#,
        r#""../escape""#,
        r#""sub/dir""#,
        r#""back\\slash""#,
        r#""bad\u0007id""#,
    ]
    .iter()
    .enumerate()
    {
        let raw = format!(
            r#"{{"id":"run","request_id":"bind-bad-{idx}","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","provider_thread_id":{bad}}}"#
        );
        assert_eq!(
            request(&store, "runs.bind_thread", &raw).unwrap_err().code,
            "invalid_input",
            "accepted invalid thread id {bad}"
        );
    }
    // Bind while `starting` (e.g. SessionStart hook arriving concurrently with process receipt).
    let bound = call(
        &store,
        "runs.bind_thread",
        r#"{"id":"run","request_id":"bind-1","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","provider_thread_id":"a8e5196c-6065-4303-8ab8-792084f40fe2"}"#,
    );
    assert_eq!(
        text(&store, &bound, "$.item.provider_thread_id"),
        "a8e5196c-6065-4303-8ab8-792084f40fe2"
    );
    // Exact request replay returns identical receipt.
    assert_eq!(
        call(
            &store,
            "runs.bind_thread",
            r#"{"id":"run","request_id":"bind-1","expected_revision":2,"owner_id":"host-one","session_id":"terminal-one","provider_thread_id":"a8e5196c-6065-4303-8ab8-792084f40fe2"}"#,
        ),
        bound
    );
    call(
        &store,
        "runs.started",
        r#"{"id":"run","request_id":"started","expected_revision":3,"owner_id":"host-one","session_id":"terminal-one","process_id":42,"process_start":"boot:birth"}"#,
    );
    // Re-binding the exact same thread ID in `running` succeeds; a different ID is refused.
    call(
        &store,
        "runs.bind_thread",
        r#"{"id":"run","request_id":"bind-same","expected_revision":4,"owner_id":"host-one","session_id":"terminal-one","provider_thread_id":"a8e5196c-6065-4303-8ab8-792084f40fe2"}"#,
    );
    assert_eq!(
        request(
            &store,
            "runs.bind_thread",
            r#"{"id":"run","request_id":"bind-other","expected_revision":5,"owner_id":"host-one","session_id":"terminal-one","provider_thread_id":"different-thread-id"}"#
        )
        .unwrap_err()
        .code,
        "revision_conflict"
    );
    // Finish preserves `provider_thread_id` in both `runs.get` and `runs.list`, and cannot be mutated post-exit.
    let finished = call(
        &store,
        "runs.finish",
        r#"{"id":"run","request_id":"finish","expected_revision":5,"owner_id":"host-one","session_id":"terminal-one","outcome":"exited","exit_code":0,"reason":"Process exited normally"}"#,
    );
    assert_eq!(
        text(&store, &finished, "$.item.provider_thread_id"),
        "a8e5196c-6065-4303-8ab8-792084f40fe2"
    );
    let listed = call(&store, "runs.list", r#"{"task_id":"t"}"#);
    assert_eq!(
        text(&store, &listed, "$.items[0].provider_thread_id"),
        "a8e5196c-6065-4303-8ab8-792084f40fe2"
    );
    assert_eq!(
        request(
            &store,
            "runs.bind_thread",
            r#"{"id":"run","request_id":"bind-after-exit","expected_revision":6,"owner_id":"host-one","session_id":"terminal-one","provider_thread_id":"a8e5196c-6065-4303-8ab8-792084f40fe2"}"#
        )
        .unwrap_err()
        .code,
        "invalid_state"
    );

    // Managed runs must use `runs.protocol` and are refused by `runs.bind_thread`.
    let managed_prep = PREPARE
        .replace(r#""id":"run""#, r#""id":"run-managed""#)
        .replace(
            r#""request_id":"prepare""#,
            r#""request_id":"prep-managed""#,
        )
        .replace(
            r#""provider":"codex""#,
            r#""kind":"managed","provider":"agy""#,
        );
    call(&store, "runs.prepare", &managed_prep);
    call(
        &store,
        "runs.claim",
        r#"{"id":"run-managed","request_id":"claim-managed","expected_revision":1,"kind":"managed","owner_id":"host-one","session_id":"terminal-two"}"#,
    );
    assert_eq!(
        request(
            &store,
            "runs.bind_thread",
            r#"{"id":"run-managed","request_id":"bind-managed","expected_revision":2,"owner_id":"host-one","session_id":"terminal-two","provider_thread_id":"conv-managed"}"#
        )
        .unwrap_err()
        .code,
        "run_kind_mismatch"
    );
}

#[test]
fn skip_checkout_occupancy_allows_concurrent_remote_and_local_runs_without_blocking_each_other() {
    let (store, _) = fixture();
    let with_skip = |id: &str, req: &str, skip: Option<bool>| {
        let base = PREPARE
            .replace("\"run\"", &format!("\"{id}\""))
            .replace("\"prepare\"", &format!("\"{req}\""));
        match skip {
            None => base,
            Some(v) => {
                base.trim_end_matches('}').to_owned()
                    + &format!(",\"skip_checkout_occupancy\":{v}}}")
            }
        }
    };

    // Omitted `skip_checkout_occupancy` keeps normalized `work_requests` JSON unchanged
    // and enforces `checkout_busy` against subsequent local runs (omitted or `false`).
    let local_1 = call(
        &store,
        "runs.prepare",
        &with_skip("local-1", "prep-local-1", None),
    );
    assert_eq!(
        number(&store, &local_1, "$.item.skip_checkout_occupancy"),
        0
    );
    let stored_req: String = store
        .connection()
        .query_row(
            "SELECT input FROM work_requests WHERE id='prep-local-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !stored_req.contains("skip_checkout_occupancy"),
        "normalized work_requests JSON must remain unchanged when omitted: {stored_req}"
    );
    assert_eq!(
        request(
            &store,
            "runs.prepare",
            &with_skip("local-dup", "prep-local-dup", None)
        )
        .unwrap_err()
        .code,
        "checkout_busy"
    );
    assert_eq!(
        request(
            &store,
            "runs.prepare",
            &with_skip("local-false", "prep-local-false", Some(false))
        )
        .unwrap_err()
        .code,
        "checkout_busy"
    );

    // A `skip_checkout_occupancy: true` run is admitted while a local run holds the checkout,
    // and multiple `skip_checkout_occupancy: true` runs are admitted concurrently on that checkout.
    let remote_1 = call(
        &store,
        "runs.prepare",
        &with_skip("remote-1", "prep-remote-1", Some(true)),
    );
    assert_eq!(
        number(&store, &remote_1, "$.item.skip_checkout_occupancy"),
        1
    );
    let remote_1_got = call(&store, "runs.get", r#"{"id":"remote-1"}"#);
    assert_eq!(
        number(&store, &remote_1_got, "$.item.skip_checkout_occupancy"),
        1
    );
    let remote_2 = call(
        &store,
        "runs.prepare",
        &with_skip("remote-2", "prep-remote-2", Some(true)),
    );
    assert_eq!(
        number(&store, &remote_2, "$.item.skip_checkout_occupancy"),
        1
    );

    // Cancel the local run; `remote-1` and `remote-2` remain active, yet local runs
    // (both omitted and explicit `false`) are admitted across `prepared`, `starting`,
    // `running`, and `unresolved` states.
    call(
        &store,
        "runs.cancel",
        r#"{"id":"local-1","request_id":"cancel-local-1","expected_revision":1}"#,
    );

    // State 1: `prepared` (both `remote-1` and `remote-2` are prepared).
    call(
        &store,
        "runs.prepare",
        &with_skip("local-while-prep", "prep-local-while-prep", None),
    );
    // Two local runs still collide with each other even while remote runs exist.
    assert_eq!(
        request(
            &store,
            "runs.prepare",
            &with_skip("local-collide", "prep-local-collide", Some(false))
        )
        .unwrap_err()
        .code,
        "checkout_busy"
    );
    call(
        &store,
        "runs.cancel",
        r#"{"id":"local-while-prep","request_id":"cancel-lwp","expected_revision":1}"#,
    );

    // State 2: `starting` (`remote-1` claimed; `remote-2` still `prepared`).
    call(
        &store,
        "runs.claim",
        r#"{"id":"remote-1","request_id":"claim-r1","expected_revision":1,"owner_id":"host-one","session_id":"sess-r1"}"#,
    );
    call(
        &store,
        "runs.prepare",
        &with_skip("local-while-start", "prep-local-while-start", Some(false)),
    );
    call(
        &store,
        "runs.cancel",
        r#"{"id":"local-while-start","request_id":"cancel-lws","expected_revision":1}"#,
    );

    // State 3: `running` (`remote-1` started).
    call(
        &store,
        "runs.started",
        r#"{"id":"remote-1","request_id":"start-r1","expected_revision":2,"owner_id":"host-one","session_id":"sess-r1","process_id":101,"process_start":"boot:r1"}"#,
    );
    call(
        &store,
        "runs.prepare",
        &with_skip("local-while-run", "prep-local-while-run", None),
    );
    call(
        &store,
        "runs.cancel",
        r#"{"id":"local-while-run","request_id":"cancel-lwr","expected_revision":1}"#,
    );

    // State 4: `unresolved` (`remote-1` finished as unresolved).
    call(
        &store,
        "runs.finish",
        r#"{"id":"remote-1","request_id":"unres-r1","expected_revision":3,"owner_id":"host-one","session_id":"sess-r1","outcome":"unresolved","reason":"ssh dropped"}"#,
    );
    call(
        &store,
        "runs.prepare",
        &with_skip("local-while-unres", "prep-local-while-unres", Some(false)),
    );

    // Legacy `work_runs` row without `$.skip_checkout_occupancy` still occupies checkout.
    store
        .connection()
        .execute(
            "UPDATE work_runs SET body=json_remove(body,'$.skip_checkout_occupancy') WHERE id='local-while-unres'",
            [],
        )
        .unwrap();
    assert_eq!(
        request(
            &store,
            "runs.prepare",
            &with_skip("local-after-legacy", "prep-local-after-legacy", None)
        )
        .unwrap_err()
        .code,
        "checkout_busy"
    );
    call(
        &store,
        "runs.prepare",
        &with_skip(
            "remote-after-legacy",
            "prep-remote-after-legacy",
            Some(true),
        ),
    );
}

#[test]
fn skip_checkout_occupancy_validates_input_and_preserves_run_invariants() {
    let (store, clock) = fixture();

    // Non-boolean values are refused with `invalid_input` and leave no run behind.
    for (idx, bad) in ["\"yes\"", "1", "0", "[]", "{}"].iter().enumerate() {
        let input = PREPARE
            .replace("\"run\"", &format!("\"bad-{idx}\""))
            .replace("\"prepare\"", &format!("\"prep-bad-{idx}\""))
            .trim_end_matches('}')
            .to_owned()
            + &format!(",\"skip_checkout_occupancy\":{bad}}}");
        assert_eq!(
            request(&store, "runs.prepare", &input).unwrap_err().code,
            "invalid_input",
            "accepted non-boolean skip_checkout_occupancy={bad}"
        );
    }
    assert_eq!(
        number(&store, &call(&store, "runs.list", "{}"), "$.total"),
        0
    );

    // `null` follows `Input::boolean` default (`false`), keeping checkout occupancy enforced.
    let null_input = PREPARE
        .replace("\"run\"", "\"run-null\"")
        .replace("\"prepare\"", "\"prep-null\"")
        .trim_end_matches('}')
        .to_owned()
        + ",\"skip_checkout_occupancy\":null}";
    let null_prepared = call(&store, "runs.prepare", &null_input);
    assert_eq!(
        number(&store, &null_prepared, "$.item.skip_checkout_occupancy"),
        0
    );
    assert_eq!(
        request(
            &store,
            "runs.prepare",
            &PREPARE
                .replace("\"run\"", "\"run-after-null\"")
                .replace("\"prepare\"", "\"prep-after-null\"")
        )
        .unwrap_err()
        .code,
        "checkout_busy"
    );
    call(
        &store,
        "runs.cancel",
        r#"{"id":"run-null","request_id":"cancel-null","expected_revision":1}"#,
    );

    // `max_active_runs` capacity still bounds `skip_checkout_occupancy: true` runs.
    let remote = |id: &str, req: &str, max_runs: Option<i64>| {
        let mut s = PREPARE
            .replace("\"run\"", &format!("\"{id}\""))
            .replace("\"prepare\"", &format!("\"{req}\""))
            .trim_end_matches('}')
            .to_owned()
            + ",\"skip_checkout_occupancy\":true";
        if let Some(m) = max_runs {
            s.push_str(&format!(",\"max_active_runs\":{m}"));
        }
        s.push('}');
        s
    };
    call(&store, "runs.prepare", &remote("cap-1", "p-cap-1", Some(2)));
    call(&store, "runs.prepare", &remote("cap-2", "p-cap-2", Some(2)));
    assert_eq!(
        request(&store, "runs.prepare", &remote("cap-3", "p-cap-3", Some(2)))
            .unwrap_err()
            .code,
        "capacity_reached"
    );

    // `items.delete` and `repositories.relink` still refuse while a `skip_checkout_occupancy` run is active.
    assert_eq!(
        request(
            &store,
            "items.delete",
            r#"{"id":"t","request_id":"del-t","expected_revision":1}"#
        )
        .unwrap_err()
        .code,
        "task_in_use"
    );
    assert_eq!(
        request(
            &store,
            "repositories.relink",
            r#"{"id":"r","request_id":"relink-r","expected_revision":1,"identity_key":"local:/moved/.git"}"#
        )
        .unwrap_err()
        .code,
        "repository_busy"
    );

    // `runs.claim` still checks snapshot revision and expiry, and `runs.reconcile` works identically.
    call(
        &store,
        "runs.claim",
        r#"{"id":"cap-1","request_id":"claim-cap-1","expected_revision":1,"owner_id":"host-one","session_id":"sess-cap-1"}"#,
    );
    call(
        &store,
        "runs.started",
        r#"{"id":"cap-1","request_id":"start-cap-1","expected_revision":2,"owner_id":"host-one","session_id":"sess-cap-1","process_id":77,"process_start":"boot:cap1"}"#,
    );
    let reconciled = call(
        &store,
        "runs.reconcile",
        &reconcile(
            "cap-1",
            3,
            "host-two",
            "host-one",
            "remote runner host vanished",
        ),
    );
    assert_eq!(text(&store, &reconciled, "$.item.state"), "exited");
    assert_eq!(number(&store, &reconciled, "$.item.outcome_uncertain"), 1);
    assert_eq!(
        number(&store, &reconciled, "$.item.skip_checkout_occupancy"),
        1
    );

    // Snapshot change refuses `runs.claim` on `cap-2`.
    call(
        &store,
        "items.put",
        r#"{"id":"t","request_id":"edit-t","expected_revision":1,"title":"Updated title","repository_ids":["r"],"primary_repository_id":"r"}"#,
    );
    assert_eq!(
        request(
            &store,
            "runs.claim",
            r#"{"id":"cap-2","request_id":"claim-cap-2-stale","expected_revision":1,"owner_id":"host-one","session_id":"sess-cap-2"}"#
        )
        .unwrap_err()
        .code,
        "revision_conflict"
    );

    // Expiry refuses `runs.claim` on a freshly prepared `skip_checkout_occupancy: true` run.
    call(
        &store,
        "runs.prepare",
        &remote("exp-1", "p-exp-1", None).replace("\"source_revision\":1", "\"source_revision\":2"),
    );
    clock.store(1300, Ordering::SeqCst);
    assert_eq!(
        request(
            &store,
            "runs.claim",
            r#"{"id":"exp-1","request_id":"claim-exp-1","expected_revision":1,"owner_id":"host-one","session_id":"sess-exp-1"}"#
        )
        .unwrap_err()
        .code,
        "expired"
    );
}

#[test]
fn mavi_run_prepares_with_worktree_fields_and_binds_thread_key() {
    assert!(dc_store::workbench::RUN_KINDS.contains(&"mavi"));
    let (store, _) = fixture();
    let input = PREPARE.replace(
        "\"provider\":",
        "\"kind\":\"mavi\",\"start_point\":\"release/2.4\",\"branch_name\":\"mavi/custom-fix\",\"worktree_path\":\"/checkout-wt\",\"provider\":",
    );
    let prepared = call(&store, "runs.prepare", &input);
    assert_eq!(text(&store, &prepared, "$.item.kind"), "mavi");
    assert_eq!(text(&store, &prepared, "$.item.state"), "prepared");
    assert_eq!(text(&store, &prepared, "$.item.start_point"), "release/2.4");
    assert_eq!(
        text(&store, &prepared, "$.item.branch_name"),
        "mavi/custom-fix"
    );
    assert!(text(&store, &prepared, "$.item.worktree_path").ends_with("/checkout-wt"));

    // Reject empty thread key
    assert_eq!(
        request(
            &store,
            "runs.bind_thread",
            r#"{"id":"run","request_id":"bind-empty","expected_revision":1,"mavi_thread_key":"   "}"#
        )
        .unwrap_err()
        .code,
        "invalid_input"
    );

    // Bind thread key transitions prepared -> running
    let bind_input = r#"{"id":"run","request_id":"bind-1","expected_revision":1,"mavi_thread_key":"local:thread-abc"}"#;
    let bound = call(&store, "runs.bind_thread", bind_input);
    assert_eq!(text(&store, &bound, "$.item.state"), "running");
    assert_eq!(
        text(&store, &bound, "$.item.mavi_thread_key"),
        "local:thread-abc"
    );
    assert_eq!(number(&store, &bound, "$.item.revision"), 2);

    // Idempotent replay with same request_id
    assert_eq!(call(&store, "runs.bind_thread", bind_input), bound);

    // Rebinding to a different key is rejected
    assert_eq!(
        request(
            &store,
            "runs.bind_thread",
            r#"{"id":"run","request_id":"bind-2","expected_revision":2,"mavi_thread_key":"local:thread-other"}"#
        )
        .unwrap_err()
        .code,
        "revision_conflict"
    );

    // Listed summary preserves mavi fields and thread key
    let listed = call(&store, "runs.list", r#"{"task_id":"t","limit":5}"#);
    assert_eq!(text(&store, &listed, "$.items[0].kind"), "mavi");
    assert_eq!(
        text(&store, &listed, "$.items[0].mavi_thread_key"),
        "local:thread-abc"
    );
    assert_eq!(
        text(&store, &listed, "$.items[0].branch_name"),
        "mavi/custom-fix"
    );
}

#[test]
fn mavi_run_shares_checkout_occupancy_and_preserves_backward_compat() {
    let (store, _) = fixture();
    let mavi_prepare = PREPARE.replace("\"provider\":", "\"kind\":\"mavi\",\"provider\":");
    call(&store, "runs.prepare", &mavi_prepare);

    // Concurrent external_terminal on the same checkout is blocked
    let second = PREPARE
        .replace("\"id\":\"run\"", "\"id\":\"run-2\"")
        .replace("\"request_id\":\"prepare\"", "\"request_id\":\"prepare-2\"");
    assert_eq!(
        request(&store, "runs.prepare", &second).unwrap_err().code,
        "checkout_busy"
    );

    // Cancelling the mavi run frees the checkout for external_terminal
    call(
        &store,
        "runs.cancel",
        r#"{"id":"run","request_id":"cancel-mavi","expected_revision":1}"#,
    );
    let term = call(&store, "runs.prepare", &second);
    assert_eq!(text(&store, &term, "$.item.kind"), "external_terminal");
    assert!(!term.contains("mavi_thread_key"));
    assert!(!term.contains("start_point"));

    // runs.bind_thread rejects mavi_thread_key on a prepared external_terminal run
    assert_eq!(
        request(
            &store,
            "runs.bind_thread",
            r#"{"id":"run-2","request_id":"bind-term","expected_revision":1,"mavi_thread_key":"local:thread-1"}"#
        )
        .unwrap_err()
        .code,
        "invalid_state"
    );
}

#[test]
fn prepare_persists_optional_runner_id_and_preserves_backwards_compatibility() {
    let (store, _) = fixture();
    // Local run without runner_id loads with null runner_id.
    let local = call(&store, "runs.prepare", PREPARE);
    let local_runner: Option<String> = store
        .connection()
        .query_row(
            "SELECT json_extract(?1,'$.item.runner_id')",
            [&local],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(local_runner, None);

    // Remote run with runner_id persists runner_id across reads and claim.
    let remote = PREPARE
        .replace(r#""id":"run""#, r#""id":"run-remote""#)
        .replace(
            r#""request_id":"prepare""#,
            r#""request_id":"prepare-remote""#,
        )
        .replacen(
            '{',
            r#"{"runner_id":"r-0123456789ab","skip_checkout_occupancy":true,"#,
            1,
        );
    let prepared = call(&store, "runs.prepare", &remote);
    assert_eq!(
        text(&store, &prepared, "$.item.runner_id"),
        "r-0123456789ab"
    );
    let fetched = call(&store, "runs.get", r#"{"id":"run-remote"}"#);
    assert_eq!(text(&store, &fetched, "$.item.runner_id"), "r-0123456789ab");

    // Invalid runner_id (blank or bad characters) is rejected.
    let bad = PREPARE
        .replace(r#""id":"run""#, r#""id":"run-bad""#)
        .replace(r#""request_id":"prepare""#, r#""request_id":"prepare-bad""#)
        .replacen(
            '{',
            r#"{"runner_id":"bad runner id!","skip_checkout_occupancy":true,"#,
            1,
        );
    assert_eq!(
        request(&store, "runs.prepare", &bad).unwrap_err().code,
        "invalid_input"
    );
}
