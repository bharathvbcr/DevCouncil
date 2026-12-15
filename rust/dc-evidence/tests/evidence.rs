use dc_evidence::{
    ArtifactInputs, Error, ExpectedRun, Report, SUBSYSTEM_MANIFEST_SCHEMA_VERSION,
    SubsystemManifest, SubsystemManifestEntry, Verdict, parse_bundle, parse_contract, sha256,
    verify as verify_with_manifest,
};
use serde_json::{Value, json};

fn verify(
    contract_bytes: &[u8],
    bundle_bytes: &[u8],
    expected: &ExpectedRun,
    artifacts: &ArtifactInputs<'_>,
) -> Result<Report, Error> {
    verify_with_manifest(contract_bytes, bundle_bytes, expected, artifacts, None)
}

const CONTRACT: &[u8] = include_bytes!("../fixtures/v1/contract.json");
const BUNDLE: &[u8] = include_bytes!("../fixtures/v1/bundle.json");
const NOTE: &[u8] = include_bytes!("../fixtures/v1/note.txt");

fn expected() -> ExpectedRun {
    serde_json::from_slice(include_bytes!("../fixtures/v1/expected.json")).unwrap()
}

fn inputs() -> ArtifactInputs<'static> {
    ArtifactInputs::from([("note", Ok(NOTE))])
}

fn edit_bundle(edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut bundle: Value = serde_json::from_slice(BUNDLE).unwrap();
    edit(&mut bundle);
    serde_json::to_vec(&bundle).unwrap()
}

/// The precondition every verdict below rests on: the fixtures reached this
/// binary as committed.
///
/// The contracts are bound to the bundles by a digest over their exact bytes,
/// so a checkout that rewrites line endings changes that digest without
/// changing anything a reader would notice — the JSON still parses and still
/// means the same thing. Eleven tests in this file then fail with nothing but
/// `left: Failed`, which is how `components (windows-latest)` stayed red for
/// ten runs. The root `.gitattributes` (`* -text`) is what prevents it; this
/// test is what says so when it stops working.
///
/// The directory is walked rather than the consts above because `dc-verify`
/// embeds these same files and has no equivalent guard of its own.
#[test]
fn fixtures_reach_the_test_binary_byte_for_byte() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/v1");
    let mut checked = 0usize;
    for entry in std::fs::read_dir(dir).expect("fixtures/v1 is unreadable") {
        let path = entry.unwrap().path();
        assert!(
            !std::fs::read(&path).unwrap().contains(&b'\r'),
            "{} holds CR bytes, so this checkout rewrote its line endings. The \
             contract digests recorded in bundle*.json are taken over exact \
             bytes and no longer match. Check that the root .gitattributes \
             (`* -text`) is still present and still covers this path.",
            path.display()
        );
        checked += 1;
    }
    // A directory that failed to enumerate would make this pass by checking
    // nothing.
    assert!(checked >= 8, "only {checked} fixtures were read from {dir}");
    // Catches byte drift that inserts no CR — a BOM, a stray edit — against the
    // digest the evidence actually binds.
    assert_eq!(
        sha256(CONTRACT),
        expected().contract_sha256,
        "fixtures/v1/contract.json no longer hashes to the digest recorded in \
         expected.json"
    );
}

#[test]
fn immutable_fixture_passes_and_report_binds_exact_input_bytes() {
    let report = verify(CONTRACT, BUNDLE, &expected(), &inputs()).unwrap();
    assert_eq!(report.verdict, Verdict::Passed);
    assert_eq!(report.bundle_sha256, sha256(BUNDLE));
    assert_eq!(report.contract_sha256, sha256(CONTRACT));
    assert_eq!(report.criteria[0].verdict, Verdict::Passed);
    assert!(report.issues.is_empty());
    assert!(report.ok);
}

#[test]
fn refused_input_attempt_does_not_replace_successful_outcome_evidence() {
    let retried = edit_bundle(|b| {
        b["actions"][0]["sequence"] = json!(2);
        b["observations"][0]["sequence"] = json!(3);
        b["actions"].as_array_mut().unwrap().insert(
            0,
            json!({"id":"refused-attempt","sequence":1,"disposition":"not_dispatched"}),
        );
    });
    assert_eq!(
        verify(CONTRACT, &retried, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Passed
    );
    for disposition in ["unknown", "failed", "cancelled", "denied"] {
        let mut changed: Value = serde_json::from_slice(&retried).unwrap();
        changed["actions"][0]["disposition"] = json!(disposition);
        assert_ne!(
            verify(
                CONTRACT,
                &serde_json::to_vec(&changed).unwrap(),
                &expected(),
                &inputs()
            )
            .unwrap()
            .verdict,
            Verdict::Passed
        );
    }
    let forged = edit_bundle(|b| b["actions"][0]["disposition"] = json!("not_dispatched"));
    assert_ne!(
        verify(CONTRACT, &forged, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Passed
    );
}

#[test]
fn independent_admission_values_cannot_be_replaced_by_bundle_assertions() {
    for field in [
        "run_id",
        "session_id",
        "contract_sha256",
        "capability_sha256",
    ] {
        let bundle = edit_bundle(|b| {
            b[field] = json!(if field.ends_with("sha256") {
                "0".repeat(64)
            } else {
                "other".into()
            })
        });
        assert_eq!(
            verify(CONTRACT, &bundle, &expected(), &inputs())
                .unwrap()
                .verdict,
            Verdict::Failed,
            "{field}"
        );
    }
    let mut admission = expected();
    admission.contract_sha256 = "0".repeat(64);
    assert_eq!(
        verify(CONTRACT, BUNDLE, &admission, &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
}

#[test]
fn whitespace_changes_contract_identity_without_changing_parsed_semantics() {
    let mut changed = CONTRACT.to_vec();
    changed.push(b' ');
    assert_eq!(
        verify(&changed, BUNDLE, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
}

#[test]
fn runner_pass_field_is_not_an_accepted_oracle() {
    let bundle = edit_bundle(|b| b["passed"] = json!(true));
    assert!(parse_bundle(&bundle).is_err());
}

#[test]
fn missing_empty_or_degraded_journals_never_pass() {
    let edits: Vec<(&str, Value)> = vec![
        ("actions", json!([])),
        ("observations", json!([])),
        ("journal_complete", json!(false)),
        ("degraded", json!(["capture unavailable"])),
    ];
    for (field, value) in edits {
        let bundle = edit_bundle(|b| b[field] = value);
        assert_eq!(
            verify(CONTRACT, &bundle, &expected(), &inputs())
                .unwrap()
                .verdict,
            Verdict::Incomplete,
            "{field}"
        );
    }
}

#[test]
fn missing_fact_does_not_mean_unequal_or_exists() {
    let bundle = edit_bundle(|b| b["observations"][0]["facts"] = json!({}));
    assert_eq!(
        verify(CONTRACT, &bundle, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Incomplete
    );
}

#[test]
fn action_failure_dominates_incomplete_capture() {
    let bundle = edit_bundle(|b| {
        b["actions"][0]["disposition"] = json!("failed");
        b["journal_complete"] = json!(false);
    });
    assert_eq!(
        verify(CONTRACT, &bundle, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
    let without_observation = edit_bundle(|b| {
        b["actions"][0]["disposition"] = json!("failed");
        b["observations"] = json!([]);
    });
    assert_eq!(
        verify(CONTRACT, &without_observation, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
}

#[test]
fn uncertain_cancelled_or_denied_action_dispositions_are_not_completion() {
    for disposition in ["unknown", "cancelled", "denied"] {
        let bundle = edit_bundle(|b| b["actions"][0]["disposition"] = json!(disposition));
        assert_eq!(
            verify(CONTRACT, &bundle, &expected(), &inputs())
                .unwrap()
                .verdict,
            Verdict::Incomplete
        );
    }
}

#[test]
fn wrong_run_session_or_epoch_observation_is_not_replayable_evidence() {
    for field in ["run_id", "session_id", "epoch"] {
        let bundle = edit_bundle(|b| {
            b["observations"][0][field] = if field == "epoch" {
                json!(2)
            } else {
                json!("other")
            }
        });
        assert_eq!(
            verify(CONTRACT, &bundle, &expected(), &inputs())
                .unwrap()
                .verdict,
            Verdict::Failed
        );
    }
}

fn resumed_bundle(edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    edit_bundle(|b| {
        b["epoch_transitions"] = json!([
            {"sequence":3,"from_epoch":1,"to_epoch":2,"reason":"pause"},
            {"sequence":4,"from_epoch":2,"to_epoch":3,"reason":"resume"}
        ]);
        let mut resumed = b["observations"][0].clone();
        resumed["sequence"] = json!(5);
        resumed["epoch"] = json!(3);
        b["observations"].as_array_mut().unwrap().push(resumed);
        edit(b);
    })
}

#[test]
fn admitted_epoch_and_acknowledged_transitions_allow_fresh_recovery() {
    let fixture = include_bytes!("../fixtures/v1/bundle-resumed.json");
    assert_eq!(
        verify(CONTRACT, fixture, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Passed
    );
    let bundle = resumed_bundle(|_| {});
    assert_eq!(
        verify(CONTRACT, &bundle, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Passed
    );
    let mut wrong_admission = expected();
    wrong_admission.epoch = 3;
    assert_eq!(
        verify(CONTRACT, &bundle, &wrong_admission, &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
}

#[test]
fn transitions_cannot_reuse_old_epoch_observation_or_old_final_state() {
    let stale_epoch = resumed_bundle(|b| b["observations"][1]["epoch"] = json!(1));
    assert_eq!(
        verify(CONTRACT, &stale_epoch, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
    let stale_state = resumed_bundle(|b| {
        b["observations"].as_array_mut().unwrap().pop();
    });
    assert_eq!(
        verify(CONTRACT, &stale_state, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Incomplete
    );
    let unknown = resumed_bundle(|b| b["actions"][0]["disposition"] = json!("unknown"));
    assert_eq!(
        verify(CONTRACT, &unknown, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Incomplete
    );
}

#[test]
fn invalid_transition_chains_and_global_sequence_collisions_are_refused() {
    for (field, value) in [
        ("sequence", json!(2)),
        ("sequence", json!(0)),
        ("from_epoch", json!(9)),
        ("to_epoch", json!(1)),
        ("reason", json!("")),
    ] {
        let bundle = resumed_bundle(|b| b["epoch_transitions"][0][field] = value);
        assert!(
            verify(CONTRACT, &bundle, &expected(), &inputs()).is_err(),
            "{field}"
        );
    }
    let reversed = resumed_bundle(|b| b["epoch_transitions"].as_array_mut().unwrap().reverse());
    assert!(verify(CONTRACT, &reversed, &expected(), &inputs()).is_err());
    let too_many = edit_bundle(|b| {
        b["epoch_transitions"] = json!(vec![
            json!({"sequence":3,"from_epoch":1,"to_epoch":2,"reason":"pause"});
            dc_evidence::MAX_EVENTS
        ])
    });
    assert!(parse_bundle(&too_many).is_err());
}

#[test]
fn later_action_requires_new_observation_and_cannot_reuse_earlier_success() {
    let bundle = edit_bundle(|b| {
        b["actions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"action-2","sequence":3,"disposition":"succeeded"}))
    });
    assert_eq!(
        verify(CONTRACT, &bundle, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Incomplete
    );
}

#[test]
fn final_observation_can_revoke_earlier_satisfaction() {
    let bundle = edit_bundle(|b| {
        let mut later = b["observations"][0].clone();
        later["sequence"] = json!(3);
        later["facts"]["document.text"] = json!("Wrong content");
        b["observations"].as_array_mut().unwrap().push(later);
    });
    assert_eq!(
        verify(CONTRACT, &bundle, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
}

#[test]
fn sequence_order_duplicates_and_unknown_links_are_invalid() {
    for field in ["duplicate_action", "duplicate_sequence", "unknown_action"] {
        let bundle = edit_bundle(|b| match field {
            "duplicate_action" => {
                let action = b["actions"][0].clone();
                b["actions"].as_array_mut().unwrap().push(action);
            }
            "duplicate_sequence" => b["observations"][0]["sequence"] = json!(1),
            _ => b["observations"][0]["after_action_id"] = json!("missing"),
        });
        assert!(
            verify(CONTRACT, &bundle, &expected(), &inputs()).is_err(),
            "{field}"
        );
    }
}

#[test]
fn observation_cannot_reference_action_preceding_the_most_recent_action() {
    let bundle = edit_bundle(|b| {
        b["actions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"action-2","sequence":2,"disposition":"succeeded"}));
        b["observations"][0]["sequence"] = json!(3);
    });
    assert_eq!(
        verify(CONTRACT, &bundle, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
}

#[test]
fn unavailable_and_corrupt_artifacts_are_distinct() {
    assert_eq!(
        verify(CONTRACT, BUNDLE, &expected(), &ArtifactInputs::new())
            .unwrap()
            .verdict,
        Verdict::Incomplete
    );
    let bad = ArtifactInputs::from([("note", Ok(b"changed".as_slice()))]);
    assert_eq!(
        verify(CONTRACT, BUNDLE, &expected(), &bad).unwrap().verdict,
        Verdict::Failed
    );
    let missing = ArtifactInputs::from([("note", Err("read refused"))]);
    assert_eq!(
        verify(CONTRACT, BUNDLE, &expected(), &missing)
            .unwrap()
            .verdict,
        Verdict::Incomplete
    );
}

#[test]
fn undeclared_and_duplicate_artifact_references_are_invalid() {
    let extra = ArtifactInputs::from([("other", Ok(NOTE))]);
    assert!(verify(CONTRACT, BUNDLE, &expected(), &extra).is_err());
    for ids in [json!(["missing"]), json!(["note", "note"])] {
        let bundle = edit_bundle(|b| b["observations"][0]["artifact_ids"] = ids);
        assert!(verify(CONTRACT, &bundle, &expected(), &inputs()).is_err());
    }
}

#[test]
fn artifact_paths_are_portable_relative_and_bounded() {
    for path in [
        "../secret",
        "/secret",
        "C:/secret",
        "a\\b",
        "a/../b",
        "a//b",
        "./a",
        "CON",
        "x ",
        "x.",
    ] {
        let bundle = edit_bundle(|b| b["artifacts"][0]["path"] = json!(path));
        assert!(parse_bundle(&bundle).is_err(), "{path}");
    }
    let oversized = edit_bundle(|b| {
        b["artifacts"][0]["size_bytes"] = json!(dc_evidence::MAX_ARTIFACT_BYTES + 1)
    });
    assert!(parse_bundle(&oversized).is_err());
}

#[test]
fn schemas_duplicates_defaults_and_depth_fail_closed() {
    let contract: Value = serde_json::from_slice(CONTRACT).unwrap();
    let mut bad = contract.clone();
    bad["schema_version"] = json!(2);
    assert!(parse_contract(&serde_json::to_vec(&bad).unwrap()).is_err());
    bad = contract.clone();
    bad["criteria"][0]
        .as_object_mut()
        .unwrap()
        .remove("required");
    assert!(parse_contract(&serde_json::to_vec(&bad).unwrap()).is_err());
    bad = contract.clone();
    bad["criteria"][0]["predicate"]["op"] = json!("runner_passed");
    assert!(parse_contract(&serde_json::to_vec(&bad).unwrap()).is_err());
    let repeated = String::from_utf8(BUNDLE.to_vec()).unwrap().replace(
        "\"document.text\": \"Hello Jarvis\"",
        "\"document.text\":false,\"document.text\":\"Hello Jarvis\"",
    );
    assert!(parse_bundle(repeated.as_bytes()).is_err());
    assert!(parse_bundle(format!("{}0{}", "[".repeat(256), "]".repeat(256)).as_bytes()).is_err());
    assert!(parse_bundle(&vec![b' '; dc_evidence::MAX_BUNDLE_BYTES + 1]).is_err());
}

fn compare(op: &str, desired: Value, actual: Value) -> Verdict {
    let mut contract: Value = serde_json::from_slice(CONTRACT).unwrap();
    contract["criteria"][0]["predicate"] = if op == "exists" {
        json!({"op":op})
    } else {
        json!({"op":op,"value":desired})
    };
    let contract = serde_json::to_vec(&contract).unwrap();
    let mut expected = expected();
    expected.contract_sha256 = sha256(&contract);
    let bundle = edit_bundle(|b| {
        b["contract_sha256"] = json!(expected.contract_sha256);
        b["observations"][0]["facts"]["document.text"] = actual;
    });
    verify(&contract, &bundle, &expected, &inputs())
        .unwrap()
        .verdict
}

#[test]
fn typed_predicates_compare_values_without_string_coercion() {
    assert_eq!(
        compare("exists", Value::Null, json!(false)),
        Verdict::Passed
    );
    assert_eq!(compare("exists", Value::Null, Value::Null), Verdict::Failed);
    assert_eq!(
        compare("equals", json!(false), json!("false")),
        Verdict::Failed
    );
    assert_eq!(
        compare("equals", json!({"x":[1,true]}), json!({"x":[1,true]})),
        Verdict::Passed
    );
    assert_eq!(compare("not_equals", json!(1), json!(2)), Verdict::Passed);
    assert_eq!(
        compare("contains", json!("Jarvis"), json!("Hello Jarvis")),
        Verdict::Passed
    );
    assert_eq!(
        compare("contains", json!([false, 2]), json!([1, 2, false])),
        Verdict::Passed
    );
    assert_eq!(
        compare("contains", json!("1"), json!([1])),
        Verdict::Incomplete
    );
    assert_eq!(compare("minimum", json!(2), json!(3)), Verdict::Passed);
    assert_eq!(compare("minimum", json!(2), json!(1)), Verdict::Failed);
    assert_eq!(
        compare("minimum", json!(2), json!("3")),
        Verdict::Incomplete
    );
    assert_eq!(
        compare("minimum", json!(2), json!(9_007_199_254_740_992_u64)),
        Verdict::Incomplete
    );
}

#[test]
fn empty_or_optional_only_contract_cannot_pass_vacuously() {
    for criteria in [
        json!([]),
        json!([{"id":"x","fact":"x","required":false,"predicate":{"op":"exists"}}]),
    ] {
        assert!(
            parse_contract(
                &serde_json::to_vec(&json!({"schema_version":1,"id":"x","criteria":criteria}))
                    .unwrap()
            )
            .is_err()
        );
    }
}

#[test]
fn same_inputs_replay_to_exactly_the_same_report() {
    let one =
        serde_json::to_vec(&verify(CONTRACT, BUNDLE, &expected(), &inputs()).unwrap()).unwrap();
    let two =
        serde_json::to_vec(&verify(CONTRACT, BUNDLE, &expected(), &inputs()).unwrap()).unwrap();
    assert_eq!(one, two);
}

const NOT_FOUND_CONTRACT: &[u8] = include_bytes!("../fixtures/v1/contract-not-found.json");
const NOT_FOUND_BUNDLE: &[u8] = include_bytes!("../fixtures/v1/bundle-not-found.json");

fn not_found_expected() -> ExpectedRun {
    ExpectedRun {
        run_id: "run-1".into(),
        session_id: "desktop-1".into(),
        epoch: 1,
        contract_sha256: sha256(NOT_FOUND_CONTRACT),
        capability_sha256: "1a4bf7dac3b78318718a5047937473da4898acfb53cbbc9afdbe0c7fa9f3eec2"
            .into(),
        subsystem_manifest_sha256: None,
    }
}

#[test]
fn expected_not_found_business_outcome_passes() {
    let report = verify(
        NOT_FOUND_CONTRACT,
        NOT_FOUND_BUNDLE,
        &not_found_expected(),
        &ArtifactInputs::new(),
    )
    .unwrap();
    assert_eq!(report.verdict, Verdict::Passed);
    assert!(report.issues.is_empty());
    assert_eq!(report.criteria[0].id, "outcome-id");
    assert_eq!(report.criteria[0].verdict, Verdict::Passed);
    assert_eq!(report.criteria[1].verdict, Verdict::Passed);
}

#[test]
fn expected_success_against_not_found_outcome_fails() {
    let mut contract: Value = serde_json::from_slice(NOT_FOUND_CONTRACT).unwrap();
    contract["criteria"] = json!([
        {
            "id": "want-success",
            "fact": "outcome.kind",
            "required": true,
            "predicate": {"op": "equals", "value": "success"}
        }
    ]);
    let contract = serde_json::to_vec(&contract).unwrap();
    let mut expected = not_found_expected();
    expected.contract_sha256 = sha256(&contract);
    let bundle = {
        let mut b: Value = serde_json::from_slice(NOT_FOUND_BUNDLE).unwrap();
        b["contract_sha256"] = json!(expected.contract_sha256);
        serde_json::to_vec(&b).unwrap()
    };
    assert_eq!(
        verify(&contract, &bundle, &expected, &ArtifactInputs::new())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
}

#[test]
fn human_control_returned_tracks_intervention_status() {
    let mut contract: Value = serde_json::from_slice(CONTRACT).unwrap();
    contract["criteria"] = json!([{
        "id": "handoff",
        "fact": "human_control_returned",
        "required": true,
        "predicate": {"op": "equals", "value": true}
    }]);
    let contract = serde_json::to_vec(&contract).unwrap();
    let mut expected = expected();
    expected.contract_sha256 = sha256(&contract);
    let resumed = include_bytes!("../fixtures/v1/bundle-resumed.json");
    let mut bundle: Value = serde_json::from_slice(resumed).unwrap();
    bundle["contract_sha256"] = json!(expected.contract_sha256);
    let bundle = serde_json::to_vec(&bundle).unwrap();
    assert_eq!(
        verify(&contract, &bundle, &expected, &inputs())
            .unwrap()
            .verdict,
        Verdict::Passed
    );
    let without_return = edit_bundle(|b| {
        b["contract_sha256"] = json!(expected.contract_sha256);
        b["interventions"] = json!([]);
        b["human_actions"] = json!([]);
    });
    assert_eq!(
        verify(&contract, &without_return, &expected, &inputs())
            .unwrap()
            .verdict,
        Verdict::Failed
    );
}

#[test]
fn human_control_returned_follows_the_latest_intervention() {
    let mut contract: Value = serde_json::from_slice(CONTRACT).unwrap();
    contract["criteria"] = json!([{
        "id": "handoff",
        "fact": "human_control_returned",
        "required": true,
        "predicate": {"op": "equals", "value": true}
    }]);
    let contract = serde_json::to_vec(&contract).unwrap();
    let mut expected = expected();
    expected.contract_sha256 = sha256(&contract);
    let verdict_with = |interventions: Value| {
        let bundle = edit_bundle(|b| {
            b["contract_sha256"] = json!(expected.contract_sha256);
            b["interventions"] = interventions.clone();
            b["human_actions"] = json!([]);
        });
        verify(&contract, &bundle, &expected, &inputs())
            .unwrap()
            .verdict
    };
    let step = |id: &str, sequence: u64, status: &str| json!({"id": id, "sequence": sequence, "reason_code": "approval_pending", "status": status});
    // A returned intervention must not mask a later one that is still open.
    assert_eq!(
        verdict_with(json!([
            step("i1", 1, "returned"),
            step("i2", 2, "requested")
        ])),
        Verdict::Failed
    );
    assert_eq!(
        verdict_with(json!([
            step("i1", 1, "returned"),
            step("i2", 2, "abandoned")
        ])),
        Verdict::Failed
    );
    assert_eq!(
        verdict_with(json!([
            step("i1", 1, "requested"),
            step("i2", 2, "returned")
        ])),
        Verdict::Passed
    );
}

#[test]
fn outcome_and_side_record_shape_is_validated() {
    let missing_outcome_id = edit_bundle(|b| b["outcome"] = json!({"kind": "success"}));
    assert!(parse_bundle(&missing_outcome_id).is_err());
    let bad_kind = edit_bundle(|b| b["outcome"]["kind"] = json!("failed"));
    assert!(parse_bundle(&bad_kind).is_err());
    let bad_policy = edit_bundle(|b| b["policy_sha256"] = json!("not-a-digest"));
    assert!(parse_bundle(&bad_policy).is_err());
    let orphan_human = edit_bundle(|b| {
        b["human_actions"] = json!([{
            "id":"h1","sequence":1,"kind":"press","intervention_id":"missing"
        }]);
    });
    assert!(parse_bundle(&orphan_human).is_err());
    let unknown_side = edit_bundle(|b| b["interventions"] = json!([{"extra": true}]));
    assert!(parse_bundle(&unknown_side).is_err());
}

#[test]
fn additive_side_fields_default_when_absent() {
    let mut bundle: Value = serde_json::from_slice(BUNDLE).unwrap();
    for field in [
        "outcome",
        "policy_sha256",
        "interventions",
        "human_actions",
        "recoveries",
        "locator_hits",
    ] {
        bundle.as_object_mut().unwrap().remove(field);
    }
    let bytes = serde_json::to_vec(&bundle).unwrap();
    let parsed = parse_bundle(&bytes).unwrap();
    assert!(parsed.outcome.is_none());
    assert!(parsed.policy_sha256.is_none());
    assert!(parsed.interventions.is_empty());
    assert!(parsed.subsystem_ids.is_empty());
    assert_eq!(
        verify(CONTRACT, &bytes, &expected(), &inputs())
            .unwrap()
            .verdict,
        Verdict::Passed
    );
}

#[test]
fn subsystem_ids_are_optional_validated_and_preserve_deny_unknown_fields() {
    // Legacy v1 contract without subsystem_ids parses cleanly with empty default.
    let legacy_contract = parse_contract(CONTRACT).expect("legacy v1 contract must parse");
    assert!(legacy_contract.subsystem_ids.is_empty());
    assert!(
        legacy_contract
            .criteria
            .iter()
            .all(|c| c.subsystem_ids.is_empty())
    );

    // Contract and Criterion with subsystem_ids parse and round-trip cleanly.
    let mut contract_val: serde_json::Value = serde_json::from_slice(CONTRACT).unwrap();
    contract_val["subsystem_ids"] = serde_json::json!([
        "backend/go_orchestrator/devcouncil/verify",
        "backend/go_orchestrator/repomap"
    ]);
    contract_val["criteria"][0]["subsystem_ids"] =
        serde_json::json!(["backend/go_orchestrator/devcouncil/prgate"]);
    let contract_bytes = serde_json::to_vec(&contract_val).unwrap();
    let parsed_contract = parse_contract(&contract_bytes).expect("contract with subsystem_ids");
    assert_eq!(
        parsed_contract.subsystem_ids,
        vec![
            "backend/go_orchestrator/devcouncil/verify",
            "backend/go_orchestrator/repomap"
        ]
    );
    assert_eq!(
        parsed_contract.criteria[0].subsystem_ids,
        vec!["backend/go_orchestrator/devcouncil/prgate"]
    );

    // Bundle with subsystem_ids (a subset of contract.subsystem_ids) parses and
    // verifies cleanly when accompanied by a digest-pinned DevMap manifest.
    let mut bundle_val: serde_json::Value = serde_json::from_slice(BUNDLE).unwrap();
    bundle_val["contract_sha256"] = serde_json::json!(sha256(&contract_bytes));
    bundle_val["subsystem_ids"] = serde_json::json!(["backend/go_orchestrator/devcouncil/verify"]);
    let bundle_bytes = serde_json::to_vec(&bundle_val).unwrap();
    let parsed_bundle = parse_bundle(&bundle_bytes).expect("bundle with subsystem_ids");
    assert_eq!(
        parsed_bundle.subsystem_ids,
        vec!["backend/go_orchestrator/devcouncil/verify"]
    );

    let manifest = SubsystemManifest {
        schema_version: SUBSYSTEM_MANIFEST_SCHEMA_VERSION,
        generation_id: 7,
        subsystems: vec![
            SubsystemManifestEntry {
                subsystem_id: "backend/go_orchestrator/devcouncil/prgate".into(),
                layer: "service".into(),
                parent_id: Some("backend/go_orchestrator/devcouncil".into()),
            },
            SubsystemManifestEntry {
                subsystem_id: "backend/go_orchestrator/devcouncil/verify".into(),
                layer: "service".into(),
                parent_id: Some("backend/go_orchestrator/devcouncil".into()),
            },
            SubsystemManifestEntry {
                subsystem_id: "backend/go_orchestrator/repomap".into(),
                layer: "core".into(),
                parent_id: Some("backend/go_orchestrator".into()),
            },
        ],
    };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let mut exp = expected();
    exp.contract_sha256 = sha256(&contract_bytes);
    exp.subsystem_manifest_sha256 = Some(sha256(&manifest_bytes));
    let report = verify_with_manifest(
        &contract_bytes,
        &bundle_bytes,
        &exp,
        &inputs(),
        Some(&manifest_bytes),
    )
    .unwrap();
    assert_eq!(report.verdict, Verdict::Passed);

    // Unknown fields outside the schema are still rejected.
    let mut bad_bundle = bundle_val.clone();
    bad_bundle["unexpected_subsystem_field"] = serde_json::json!(true);
    assert!(parse_bundle(&serde_json::to_vec(&bad_bundle).unwrap()).is_err());

    let mut bad_contract = contract_val.clone();
    bad_contract["unexpected_contract_field"] = serde_json::json!(true);
    assert!(parse_contract(&serde_json::to_vec(&bad_contract).unwrap()).is_err());

    // Invalid subsystem_ids (empty string or control chars) are rejected.
    let mut empty_id_bundle = bundle_val;
    empty_id_bundle["subsystem_ids"] = serde_json::json!([""]);
    assert!(parse_bundle(&serde_json::to_vec(&empty_id_bundle).unwrap()).is_err());
}

#[test]
fn subsystem_manifest_digest_membership_and_subset_enforcement() {
    let manifest = SubsystemManifest {
        schema_version: SUBSYSTEM_MANIFEST_SCHEMA_VERSION,
        generation_id: 12,
        subsystems: vec![
            SubsystemManifestEntry {
                subsystem_id: "rust/dc-evidence".into(),
                layer: "core".into(),
                parent_id: Some("rust".into()),
            },
            SubsystemManifestEntry {
                subsystem_id: "rust/devmap-query".into(),
                layer: "service".into(),
                parent_id: Some("rust".into()),
            },
        ],
    };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let manifest_sha = sha256(&manifest_bytes);

    let make_pair = |contract_subs: &[&str], bundle_subs: &[&str]| {
        let mut contract_val: Value = serde_json::from_slice(CONTRACT).unwrap();
        contract_val["subsystem_ids"] = json!(contract_subs);
        let contract_bytes = serde_json::to_vec(&contract_val).unwrap();

        let mut bundle_val: Value = serde_json::from_slice(BUNDLE).unwrap();
        bundle_val["contract_sha256"] = json!(sha256(&contract_bytes));
        bundle_val["subsystem_ids"] = json!(bundle_subs);
        let bundle_bytes = serde_json::to_vec(&bundle_val).unwrap();

        let mut exp = expected();
        exp.contract_sha256 = sha256(&contract_bytes);
        exp.subsystem_manifest_sha256 = Some(manifest_sha.clone());
        (contract_bytes, bundle_bytes, exp)
    };

    // 1. Valid manifest digest + authoritative IDs + bundle subset -> Passed.
    let (c, b, exp) = make_pair(
        &["rust/dc-evidence", "rust/devmap-query"],
        &["rust/dc-evidence"],
    );
    let ok_rep = verify_with_manifest(&c, &b, &exp, &inputs(), Some(&manifest_bytes)).unwrap();
    assert_eq!(ok_rep.verdict, Verdict::Passed);
    assert!(ok_rep.issues.is_empty());

    // 2. Manifest digest mismatch -> Failed (subsystem_manifest_digest_mismatch).
    let mut bad_sha_exp = exp.clone();
    bad_sha_exp.subsystem_manifest_sha256 = Some("0".repeat(64));
    let digest_rep =
        verify_with_manifest(&c, &b, &bad_sha_exp, &inputs(), Some(&manifest_bytes)).unwrap();
    assert_eq!(digest_rep.verdict, Verdict::Failed);
    assert!(
        digest_rep
            .issues
            .iter()
            .any(|i| i.code == "subsystem_manifest_digest_mismatch")
    );

    // 3. Fabricated contract subsystem_id not in DevMap manifest -> Failed.
    let (c_fab, b_fab, exp_fab) = make_pair(&["rust/fabricated-subsystem"], &[]);
    let fab_contract_rep =
        verify_with_manifest(&c_fab, &b_fab, &exp_fab, &inputs(), Some(&manifest_bytes)).unwrap();
    assert_eq!(fab_contract_rep.verdict, Verdict::Failed);
    assert!(
        fab_contract_rep
            .issues
            .iter()
            .any(|i| i.code == "unknown_contract_subsystem_id")
    );

    // 4. Fabricated bundle subsystem_id not in DevMap manifest -> Failed.
    let (c_bfab, b_bfab, exp_bfab) =
        make_pair(&["rust/dc-evidence"], &["rust/fabricated-bundle-sub"]);
    let fab_bundle_rep = verify_with_manifest(
        &c_bfab,
        &b_bfab,
        &exp_bfab,
        &inputs(),
        Some(&manifest_bytes),
    )
    .unwrap();
    assert_eq!(fab_bundle_rep.verdict, Verdict::Failed);
    assert!(
        fab_bundle_rep
            .issues
            .iter()
            .any(|i| i.code == "unknown_bundle_subsystem_id")
    );
    assert!(
        fab_bundle_rep
            .issues
            .iter()
            .any(|i| i.code == "bundle_subsystem_out_of_scope")
    );

    // 5. Real DevMap subsystem in bundle but outside contract.subsystem_ids -> Failed.
    let (c_sub, b_sub, exp_sub) = make_pair(&["rust/dc-evidence"], &["rust/devmap-query"]);
    let subset_rep =
        verify_with_manifest(&c_sub, &b_sub, &exp_sub, &inputs(), Some(&manifest_bytes)).unwrap();
    assert_eq!(subset_rep.verdict, Verdict::Failed);
    assert!(
        subset_rep
            .issues
            .iter()
            .any(|i| i.code == "bundle_subsystem_out_of_scope")
    );

    // 6. Subsystem scope active without manifest -> Incomplete (fail closed).
    let mut no_manifest_exp = exp.clone();
    no_manifest_exp.subsystem_manifest_sha256 = None;
    let missing_rep = verify_with_manifest(&c, &b, &no_manifest_exp, &inputs(), None).unwrap();
    assert_eq!(missing_rep.verdict, Verdict::Incomplete);
    assert!(
        missing_rep
            .issues
            .iter()
            .any(|i| i.code == "subsystem_manifest_unavailable")
    );

    // 7. Unpinned manifest bytes without expected digest -> protocol Error.
    assert!(
        verify_with_manifest(&c, &b, &no_manifest_exp, &inputs(), Some(&manifest_bytes)).is_err()
    );
}
