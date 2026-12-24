// SPDX-FileCopyrightText: 2026 Bharath Chandra Vaddaram
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Contract tests for `dc-lappi`, embedding the canonical fixtures under
//! `DevCouncil/protocols/lappi/` directly.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dc_lappi::{
    build_pr_triage_context, commit_type_request, commit_type_slots, defect_class_request,
    parse_pr_triage_result, parse_reply, parse_reply_for_slots, pr_triage_request, pr_triage_slots,
    NotAskedReason, Outcome, PrTriageInput, SlotSpec, SlotType, Store, ADMISSION_NOT_ADMITTED,
    COMMIT_TYPE_OPTIONS, COMMIT_TYPE_QUESTION, COMMIT_TYPE_SLOT, COMMIT_TYPE_TASK,
    DEFECT_CLASS_CLEAN, DEFECT_CLASS_OPTIONS, DEFECT_CLASS_QUESTION, DEFECT_CLASS_SLOT,
    DEFECT_CLASS_TASK, DEFECT_SPAN_SLOT, HELD_OUT_MARKERS, MAX_DAY_FILE_BYTES, MAX_PAYLOAD_BYTES,
    MAX_RECORD_BYTES, MAX_STORE_BYTES, PR_TRIAGE_DECISION_ESCALATE, PR_TRIAGE_DECISION_OPTIONS,
    PR_TRIAGE_DECISION_PASS, PR_TRIAGE_DECISION_SLOT, PR_TRIAGE_QUESTION, PR_TRIAGE_SCHEMA_VERSION,
    PR_TRIAGE_TASK, RECORD, RECORD_VERSION, SCHEMA_VERSION, SOCKET_ENV, SOCKET_RELATIVE_TO_HOME,
    STORE_FILE_EXTENSION, STORE_RELATIVE_TO_HOME,
};
use serde_json::Value;

const WIRE_SCHEMA_JSON: &str = include_str!("../../../protocols/lappi/wire.schema.json");
const TASKS_SCHEMA_JSON: &str = include_str!("../../../protocols/lappi/tasks.schema.json");
const CALLER_RECORD_SCHEMA_JSON: &str =
    include_str!("../../../protocols/lappi/caller-record.schema.json");
const PR_TRIAGE_SCHEMA_JSON: &str =
    include_str!("../../../protocols/lappi/pr-triage.v1.schema.json");
const GOLDEN_V1_JSON: &str = include_str!("../../../protocols/lappi/golden.v1.json");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("dc-lappi-test-{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_json(raw: &str) -> Value {
    serde_json::from_str(raw).expect("valid canonical JSON fixture")
}

#[test]
fn canonical_wire_and_caller_record_constants_match_schemas_and_golden() {
    let wire = parse_json(WIRE_SCHEMA_JSON);
    let caller = parse_json(CALLER_RECORD_SCHEMA_JSON);
    let pr_triage = parse_json(PR_TRIAGE_SCHEMA_JSON);
    let golden = parse_json(GOLDEN_V1_JSON);

    let x_wire = &wire["x-lappi-wire"];
    let g_wire = &golden["wire_constants"];
    assert_eq!(x_wire["schema_version"].as_u64(), Some(SCHEMA_VERSION));
    assert_eq!(g_wire["schema_version"].as_u64(), Some(SCHEMA_VERSION));
    assert_eq!(
        x_wire["max_payload_bytes"].as_u64(),
        Some(MAX_PAYLOAD_BYTES as u64)
    );
    assert_eq!(
        g_wire["max_payload_bytes"].as_u64(),
        Some(MAX_PAYLOAD_BYTES as u64)
    );
    assert_eq!(x_wire["socket_env"].as_str(), Some(SOCKET_ENV));
    assert_eq!(g_wire["socket_env"].as_str(), Some(SOCKET_ENV));
    assert_eq!(
        x_wire["default_socket_relative_to_home"].as_str(),
        Some(SOCKET_RELATIVE_TO_HOME)
    );
    assert_eq!(
        g_wire["default_socket_relative_to_home"].as_str(),
        Some(SOCKET_RELATIVE_TO_HOME)
    );

    let x_rec = &caller["x-lappi-caller-record"];
    let g_rec = &golden["caller_record_constants"];
    assert_eq!(x_rec["record"].as_str(), Some(RECORD));
    assert_eq!(g_rec["record"].as_str(), Some(RECORD));
    assert_eq!(x_rec["record_version"].as_u64(), Some(RECORD_VERSION));
    assert_eq!(g_rec["record_version"].as_u64(), Some(RECORD_VERSION));
    assert_eq!(x_rec["admission"].as_str(), Some(ADMISSION_NOT_ADMITTED));
    assert_eq!(g_rec["admission"].as_str(), Some(ADMISSION_NOT_ADMITTED));
    assert_eq!(
        x_rec["store_relative_to_home"].as_str(),
        Some(STORE_RELATIVE_TO_HOME)
    );
    assert_eq!(
        g_rec["store_relative_to_home"].as_str(),
        Some(STORE_RELATIVE_TO_HOME)
    );
    assert_eq!(
        x_rec["store_file_extension"].as_str(),
        Some(STORE_FILE_EXTENSION)
    );
    assert_eq!(
        g_rec["store_file_extension"].as_str(),
        Some(STORE_FILE_EXTENSION)
    );
    assert_eq!(
        x_rec["max_record_bytes"].as_u64(),
        Some(MAX_RECORD_BYTES as u64)
    );
    assert_eq!(
        g_rec["max_record_bytes"].as_u64(),
        Some(MAX_RECORD_BYTES as u64)
    );
    assert_eq!(
        x_rec["max_day_file_bytes"].as_u64(),
        Some(MAX_DAY_FILE_BYTES)
    );
    assert_eq!(
        g_rec["max_day_file_bytes"].as_u64(),
        Some(MAX_DAY_FILE_BYTES)
    );
    assert_eq!(x_rec["max_store_bytes"].as_u64(), Some(MAX_STORE_BYTES));
    assert_eq!(g_rec["max_store_bytes"].as_u64(), Some(MAX_STORE_BYTES));

    let markers: Vec<&str> = x_rec["held_out_markers"]
        .as_array()
        .expect("held_out_markers array")
        .iter()
        .map(|v| v.as_str().expect("string marker"))
        .collect();
    assert_eq!(markers.as_slice(), HELD_OUT_MARKERS);

    let x_pr = &pr_triage["x-lappi-pr-triage"];
    let g_pr = &golden["pr_triage_constants"];
    assert_eq!(
        x_pr["schema_version"].as_u64(),
        Some(PR_TRIAGE_SCHEMA_VERSION)
    );
    assert_eq!(
        g_pr["schema_version"].as_u64(),
        Some(PR_TRIAGE_SCHEMA_VERSION)
    );
    assert_eq!(x_pr["task"].as_str(), Some(PR_TRIAGE_TASK));
    assert_eq!(g_pr["task"].as_str(), Some(PR_TRIAGE_TASK));
    assert_eq!(x_pr["question"].as_str(), Some(PR_TRIAGE_QUESTION));
    assert_eq!(g_pr["question"].as_str(), Some(PR_TRIAGE_QUESTION));
    assert_eq!(
        x_pr["decision_slot"].as_str(),
        Some(PR_TRIAGE_DECISION_SLOT)
    );
    assert_eq!(
        g_pr["decision_slot"].as_str(),
        Some(PR_TRIAGE_DECISION_SLOT)
    );
    assert_eq!(
        x_pr["pass_decision"].as_str(),
        Some(PR_TRIAGE_DECISION_PASS)
    );
    assert_eq!(
        g_pr["pass_decision"].as_str(),
        Some(PR_TRIAGE_DECISION_PASS)
    );
    assert_eq!(
        x_pr["escalate_decision"].as_str(),
        Some(PR_TRIAGE_DECISION_ESCALATE)
    );
    assert_eq!(
        g_pr["escalate_decision"].as_str(),
        Some(PR_TRIAGE_DECISION_ESCALATE)
    );
    let opts: Vec<&str> = g_pr["decision_options"]
        .as_array()
        .expect("decision_options")
        .iter()
        .map(|v| v.as_str().expect("option"))
        .collect();
    assert_eq!(opts.as_slice(), PR_TRIAGE_DECISION_OPTIONS);
}

#[test]
fn canonical_task_registry_matches_request_builders() {
    let tasks = parse_json(TASKS_SCHEMA_JSON);
    let golden = parse_json(GOLDEN_V1_JSON);
    let reg = &tasks["x-lappi-tasks"]["tasks"];
    let g_reg = &golden["task_registry"]["tasks"];

    for source in [reg, g_reg] {
        let dc = &source[DEFECT_CLASS_TASK];
        assert_eq!(dc["task"].as_str(), Some(DEFECT_CLASS_TASK));
        assert_eq!(dc["question"].as_str(), Some(DEFECT_CLASS_QUESTION));
        assert_eq!(dc["clean_option"].as_str(), Some(DEFECT_CLASS_CLEAN));
        assert_eq!(dc["slots"][0]["name"].as_str(), Some(DEFECT_CLASS_SLOT));
        assert_eq!(dc["slots"][1]["name"].as_str(), Some(DEFECT_SPAN_SLOT));
        let dc_opts: Vec<&str> = dc["slots"][0]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(dc_opts.as_slice(), DEFECT_CLASS_OPTIONS);

        let ct = &source[COMMIT_TYPE_TASK];
        assert_eq!(ct["task"].as_str(), Some(COMMIT_TYPE_TASK));
        assert_eq!(ct["question"].as_str(), Some(COMMIT_TYPE_QUESTION));
        assert_eq!(ct["slots"][0]["name"].as_str(), Some(COMMIT_TYPE_SLOT));
        let ct_opts: Vec<&str> = ct["slots"][0]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ct_opts.as_slice(), COMMIT_TYPE_OPTIONS);
    }

    let dc_line = defect_class_request("devcouncil", b"diff", "abc").expect("defect_class request");
    let dc_val: Value = serde_json::from_slice(&dc_line).expect("json");
    assert_eq!(dc_val["task"].as_str(), Some(DEFECT_CLASS_TASK));
    assert_eq!(
        dc_val["example_id"].as_str(),
        Some("devcouncil:code.defect_class:abc")
    );

    let ct_line = commit_type_request("gitpulse", b"diff", "xyz").expect("commit_type request");
    let ct_val: Value = serde_json::from_slice(&ct_line).expect("json");
    assert_eq!(ct_val["task"].as_str(), Some(COMMIT_TYPE_TASK));
    assert_eq!(ct_val["question"].as_str(), Some(COMMIT_TYPE_QUESTION));
    assert_eq!(
        ct_val["example_id"].as_str(),
        Some("gitpulse:gitpulse.commit_type:xyz")
    );
    assert_eq!(ct_val["slots"][0]["name"].as_str(), Some(COMMIT_TYPE_SLOT));
    assert_eq!(commit_type_slots()[0].options, COMMIT_TYPE_OPTIONS);
}

#[test]
fn golden_reply_vectors_match_parse_reply_and_slot_validation() {
    let golden = parse_json(GOLDEN_V1_JSON);
    let decision_slots = [SlotSpec {
        name: "decision",
        slot_type: SlotType::Choice,
        options: &["fix", "feat", "clean"],
    }];

    for vec in golden["reply_vectors"].as_array().expect("reply_vectors") {
        let name = vec["name"].as_str().unwrap();
        let raw = vec["raw_reply"].as_str().unwrap();
        let expected_outcome = vec["expected_outcome"].as_str().unwrap();
        let expected_kind = vec["expected_kind"].as_str();
        let expected_backend = vec["expected_backend"].as_str();
        let expected_choice = vec["expected_choice"].as_str();

        for (mode, outcome) in [
            ("parse_reply", parse_reply(raw.as_bytes())),
            (
                "parse_reply_for_slots",
                parse_reply_for_slots(raw.as_bytes(), &decision_slots),
            ),
        ] {
            assert_eq!(outcome.reading(), expected_outcome, "{name} ({mode})");
            assert_eq!(outcome.kind(), expected_kind, "{name} ({mode})");
            let got_backend = outcome.answer().map(|(b, _)| b);
            assert_eq!(got_backend, expected_backend, "{name} ({mode})");
            let got_choice = match &outcome {
                Outcome::ModelAnswered { slots, .. } => slots
                    .get("decision")
                    .and_then(|s| s.get("value"))
                    .and_then(|v| v.as_str()),
                _ => None,
            };
            assert_eq!(got_choice, expected_choice, "{name} ({mode})");
        }
    }
}

#[test]
fn golden_pr_triage_request_and_reply_vectors_match() {
    let golden = parse_json(GOLDEN_V1_JSON);
    let slots = pr_triage_slots();

    for vec in golden["pr_triage_vectors"]["request_vectors"]
        .as_array()
        .expect("pr_triage_vectors.request_vectors")
    {
        let name = vec["name"].as_str().unwrap();
        let record_id = vec["record_id"].as_str().unwrap();
        let context = vec["context_utf8"].as_str().unwrap();
        let line = pr_triage_request("devcouncil", context.as_bytes(), record_id)
            .expect("build pr.triage.v1 request");
        let got: Value = serde_json::from_slice(&line).expect("json");
        assert_eq!(got, vec["expected_request"], "{name}");
    }

    for vec in golden["pr_triage_request_vectors"]
        .as_array()
        .expect("pr_triage_request_vectors")
    {
        let name = vec["name"].as_str().unwrap();
        let inp = &vec["input"];
        let ctx = build_pr_triage_context(&PrTriageInput {
            repository: inp["repository"].as_str().unwrap(),
            pull_number: inp["pull_number"].as_u64().unwrap(),
            title: inp["title"].as_str().unwrap(),
            description: inp["description"].as_str().unwrap(),
            diff: inp["diff"].as_str().unwrap().as_bytes(),
        });
        let record_id = vec["record_id"].as_str().unwrap();
        let line = pr_triage_request("devcouncil", &ctx, record_id).expect("build request");
        let got: Value = serde_json::from_slice(&line).expect("json");
        assert_eq!(got, vec["expected_request"], "{name}");
    }

    for vec in golden["pr_triage_vectors"]["reply_vectors"]
        .as_array()
        .expect("pr_triage_vectors.reply_vectors")
    {
        let name = vec["name"].as_str().unwrap();
        let raw = vec["raw_reply"].as_str().unwrap();
        let outcome = parse_reply_for_slots(raw.as_bytes(), &slots);
        let parsed = parse_pr_triage_result(&outcome);
        assert_eq!(
            parsed.reading,
            vec["expected_outcome"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.decision,
            vec["expected_decision"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.pass,
            vec["expected_pass"].as_bool().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.escalate,
            vec["expected_escalate"].as_bool().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.reason,
            vec["expected_reason"].as_str().unwrap(),
            "{name}"
        );
    }

    for vec in golden["pr_triage_reply_vectors"]
        .as_array()
        .expect("pr_triage_reply_vectors")
    {
        let name = vec["name"].as_str().unwrap();
        let raw = vec["raw_reply"].as_str().unwrap();
        let outcome = parse_reply_for_slots(raw.as_bytes(), &slots);
        let parsed = parse_pr_triage_result(&outcome);
        assert_eq!(
            parsed.reading,
            vec["expected_reading"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.decision,
            vec["expected_decision"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.pass,
            vec["expected_pass"].as_bool().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.escalate,
            vec["expected_escalate"].as_bool().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.reason,
            vec["expected_reason"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            parsed.backend,
            vec["expected_backend"].as_str().unwrap(),
            "{name}"
        );
    }
}

#[test]
fn a_store_path_that_climbs_out_of_the_held_out_folder_is_refused() {
    assert!(Store::new(PathBuf::from("/x/heldout/../elsewhere")).is_err());
    assert!(Store::new(PathBuf::from("/x/a/../heldout/records")).is_err());
    assert!(Store::new(PathBuf::from("/x/heldout/records")).is_ok());
}

#[test]
fn a_reply_that_names_a_key_twice_is_unparseable() {
    for reply in [
        r#"{"status":"error","status":"refused","schema_version":1,"refusal":{"kind":"busy"},"message":"m"}"#,
        r#"{"status":"refused","schema_version":1,"refusal":{"kind":"busy","kind":"other"},"message":"m"}"#,
    ] {
        assert_eq!(
            parse_reply(reply.as_bytes()),
            Outcome::Unavailable {
                reason: dc_lappi::UnavailableReason::ReplyUnparseable
            },
            "{reply}"
        );
    }
}

#[test]
fn golden_not_asked_and_held_out_path_vectors_match() {
    let golden = parse_json(GOLDEN_V1_JSON);

    // Payload cap -> NotAskedReason::OverPayloadCap
    let over = vec![b'a'; MAX_PAYLOAD_BYTES + 1];
    assert_eq!(
        pr_triage_request("devcouncil", &over, "id"),
        Err(NotAskedReason::OverPayloadCap)
    );

    // Held-out path cases
    let tmp = TempDir::new("heldout");
    for case in golden["cap_error_vectors"]["held_out_path_cases"]
        .as_array()
        .unwrap()
    {
        let rel = case["relative_path"].as_str().unwrap();
        let allowed = case["allowed"].as_bool().unwrap();
        let res = Store::new(tmp.path().join(rel));
        assert_eq!(res.is_ok(), allowed, "path case {rel}");
    }
}

/// Held by the test that starts a process and by the one that needs a socket
/// nobody listens on. Between its fork and its exec a child holds a copy of
/// every descriptor, so a listener dropped in that moment still accepts, and
/// the client sees a connection closed without a reply instead of a refusal.
#[cfg(unix)]
fn no_process_starts_beside_a_dropped_listener() -> std::sync::MutexGuard<'static, ()> {
    static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ALONE.lock().unwrap_or_else(|poison| poison.into_inner())
}

// The store needs Unix file modes and `/dev/urandom`; elsewhere every append
// is refused, so the cap vectors have nothing to run against.
#[cfg(unix)]
mod unix_store_tests {
    use super::*;

    use dc_lappi::{new_record_id, record::scan_store, Appended};
    use serde_json::json;

    fn sparse_file(path: &Path, bytes: u64) {
        fs::create_dir_all(path.parent().expect("parent")).unwrap();
        fs::File::create(path).unwrap().set_len(bytes).unwrap();
    }

    fn record_line() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "record": RECORD,
            "record_version": RECORD_VERSION,
            "kind": "decision",
            "record_id": new_record_id().expect("record id"),
            "admission": ADMISSION_NOT_ADMITTED,
        }))
        .expect("serialize record")
    }

    #[test]
    fn golden_store_accounting_counts_every_regular_file() {
        let golden = parse_json(GOLDEN_V1_JSON);
        let vector = &golden["cap_error_vectors"]["store_accounting"];
        let tmp = TempDir::new("accounting");
        let dir = tmp.path().join("heldout").join("caller-records");
        for file in vector["files"].as_array().unwrap() {
            sparse_file(
                &dir.join(file["path"].as_str().unwrap()),
                file["bytes"].as_u64().unwrap(),
            );
        }
        assert_eq!(
            scan_store(&dir).expect("scan"),
            vector["counted_bytes"].as_u64().unwrap()
        );
    }

    #[test]
    fn a_file_that_is_not_a_day_file_counts_toward_the_store_cap() {
        let tmp = TempDir::new("sidecar-cap");
        let dir = tmp.path().join("heldout").join("caller-records");
        sparse_file(&dir.join("pending.json"), MAX_STORE_BYTES - 10);
        let store = Store::new(dir.clone()).expect("open heldout store");
        assert_eq!(
            store.append("2026-10-06", &record_line()).expect("append"),
            Appended::Dropped("store_over_cap")
        );
        assert_eq!(store.status().stopped.as_deref(), Some("store_over_cap"));
        assert!(!dir.join("2026-10-06.jsonl").exists());
    }

    fn held_store(tmp: &TempDir) -> (PathBuf, Store) {
        let dir = tmp.path().join("heldout").join("caller-records");
        fs::create_dir_all(&dir).unwrap();
        let store = Store::new(dir.clone()).expect("open heldout store");
        (dir, store)
    }

    fn assert_stopped(store: &Store, reason: &str) {
        match store.append("2026-10-06", &record_line()).expect("append") {
            Appended::Dropped(got) => assert_eq!(got, reason),
            other => panic!("expected {reason}, got {other:?}"),
        }
        assert_eq!(store.status().stopped.as_deref(), Some(reason));
    }

    #[test]
    fn a_day_file_that_is_a_link_is_neither_written_nor_given_a_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("day-link");
        let (dir, store) = held_store(&tmp);
        let elsewhere = tmp.path().join("elsewhere");
        fs::write(&elsewhere, "kept\n").unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("2026-10-06.jsonl")).unwrap();
        assert_stopped(&store, "day_file_not_a_plain_file");
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "kept\n");
        let mode = fs::metadata(&elsewhere).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn a_day_file_that_is_a_pipe_stops_recording_without_waiting() {
        let tmp = TempDir::new("day-pipe");
        let (dir, store) = held_store(&tmp);
        let _alone = no_process_starts_beside_a_dropped_listener();
        let made = std::process::Command::new("mkfifo")
            .arg(dir.join("2026-10-06.jsonl"))
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        assert_stopped(&store, "day_file_not_a_plain_file");
    }

    #[test]
    fn a_record_starts_on_its_own_line_after_a_short_write() {
        let tmp = TempDir::new("half-line");
        let (dir, store) = held_store(&tmp);
        let day = dir.join("2026-10-06.jsonl");
        fs::write(&day, "{\"half\":").unwrap();
        let line = record_line();
        assert_eq!(
            store.append("2026-10-06", &line).expect("append"),
            Appended::Written
        );
        assert_eq!(
            store.append("2026-10-06", &line).expect("append"),
            Appended::Written
        );
        let mut expected = b"{\"half\":\n".to_vec();
        for _ in 0..2 {
            expected.extend_from_slice(&line);
            expected.push(b'\n');
        }
        assert_eq!(fs::read(&day).unwrap(), expected);
    }

    #[test]
    fn a_folder_of_too_many_files_says_so() {
        let tmp = TempDir::new("many-files");
        let (dir, store) = held_store(&tmp);
        for n in 0..=4096 {
            fs::File::create(dir.join(format!("stray-{n}"))).unwrap();
        }
        assert_stopped(&store, "store_too_many_files");
    }

    #[test]
    fn record_day_file_and_store_caps_stop_recording() {
        let tmp = TempDir::new("caps");
        let line = record_line();

        let store_dir = tmp.path().join("heldout").join("caller-records");
        let store = Store::new(store_dir.clone()).expect("open heldout store");
        assert_eq!(
            store.append("2026-10-06", &line).expect("append decision"),
            Appended::Written
        );
        assert_eq!(store.status().written, 1);
        assert_eq!(store.status().dropped, 0);

        // Record over cap
        let huge = vec![b'a'; MAX_RECORD_BYTES + 1];
        assert_eq!(
            store.append("2026-10-06", &huge).expect("record over cap"),
            Appended::Dropped("line_over_cap")
        );

        // Day file over cap
        sparse_file(&store_dir.join("2026-10-06.jsonl"), MAX_DAY_FILE_BYTES - 10);
        assert_eq!(
            store.append("2026-10-06", &line).expect("day over cap"),
            Appended::Dropped("day_file_over_cap")
        );

        // Store over cap
        let store2_dir = tmp.path().join("heldout").join("store-cap");
        sparse_file(&store2_dir.join("2026-10-05.jsonl"), MAX_STORE_BYTES - 10);
        let store2 = Store::new(store2_dir).expect("open store2");
        assert_eq!(
            store2.append("2026-10-06", &line).expect("store over cap"),
            Appended::Dropped("store_over_cap")
        );
    }
}

#[cfg(unix)]
mod unix_socket_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use dc_lappi::{ask, ask_pr_triage, UnavailableReason};

    #[test]
    fn ask_pr_triage_round_trips_over_unix_socket() {
        let tmp = TempDir::new("sock-ok");
        let sock = tmp.path().join("qd.sock");
        let listener = UnixListener::bind(&sock).expect("bind unix socket");

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request");
            let req: Value = serde_json::from_str(&line).expect("parse request");
            assert_eq!(req["task"].as_str(), Some(PR_TRIAGE_TASK));
            let reply = r#"{"status":"ok","schema_version":1,"backend":"qd-metal/lappi-pr-v1","degraded":false,"slots":{"triage_decision":{"value":"pass","conformal_set":["pass"],"score":0.95,"noul":false,"degraded":false}}}"#;
            writeln!(stream, "{reply}").expect("write reply");
        });

        let req = pr_triage_request("devcouncil", b"diff", "id1").expect("build request");
        let out = ask_pr_triage(&sock, &req, Duration::from_secs(2));
        server.join().expect("server thread");

        assert_eq!(out.reading, "model_answered");
        assert_eq!(out.decision, "pass");
        assert!(out.pass);
        assert!(!out.escalate);
        assert_eq!(out.backend, "qd-metal/lappi-pr-v1");
        assert!(out.latency.is_some());
    }

    #[test]
    fn ask_handles_missing_stale_overloaded_and_dripping_sockets() {
        let tmp = TempDir::new("sock-err");

        // Missing socket
        let missing = tmp.path().join("missing.sock");
        assert_eq!(
            ask(&missing, b"{}", Duration::from_millis(200)),
            Outcome::Unavailable {
                reason: UnavailableReason::SocketNotFound
            }
        );

        // Stale socket
        {
            let _alone = no_process_starts_beside_a_dropped_listener();
            let stale = tmp.path().join("stale.sock");
            let listener = UnixListener::bind(&stale).unwrap();
            drop(listener);
            assert_eq!(
                ask(&stale, b"{}", Duration::from_millis(200)),
                Outcome::Unavailable {
                    reason: UnavailableReason::ConnectRefused
                }
            );
        }

        // Overloaded accept-time reply without reading request
        let overloaded = tmp.path().join("overloaded.sock");
        let listener = UnixListener::bind(&overloaded).unwrap();
        let t = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = writeln!(
                stream,
                r#"{{"status":"error","schema_version":1,"error":{{"kind":"overloaded","limit":8}},"message":"busy"}}"#
            );
        });
        assert_eq!(
            ask(&overloaded, b"{}", Duration::from_secs(1)),
            Outcome::BackendFailed {
                kind: "overloaded".to_string()
            }
        );
        t.join().unwrap();

        // Single-deadline dripping agent: 1 byte every 25ms must hit 120ms total deadline
        let drip = tmp.path().join("drip.sock");
        let listener = UnixListener::bind(&drip).unwrap();
        let t = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for _ in 0..30 {
                if stream.write_all(b"{").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
        let started = Instant::now();
        let outcome = ask(&drip, b"{}", Duration::from_millis(120));
        let elapsed = started.elapsed();
        assert_eq!(
            outcome,
            Outcome::Unavailable {
                reason: UnavailableReason::Deadline
            }
        );
        assert!(
            elapsed < Duration::from_millis(600),
            "single deadline should not reset per byte; elapsed={elapsed:?}"
        );
        t.join().unwrap();
    }
}
