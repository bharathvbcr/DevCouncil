use dc_evidence::{
    ArtifactInputs, ExpectedRun, Verdict, parse_bundle, parse_contract, sha256, verify,
};
use serde_json::{Value, json};

const GEN_DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CAP_DIGEST: &str = "1a4bf7dac3b78318718a5047937473da4898acfb53cbbc9afdbe0c7fa9f3eec2";

fn v2_contract_and_bundle(
    contract_scope: Option<Value>,
    criterion_scope: Option<Value>,
    bundle_scope: Option<Value>,
) -> (Vec<u8>, Vec<u8>, ExpectedRun) {
    let mut criterion = json!({
        "id": "arch-boundary",
        "fact": "architecture.cone_verdict",
        "required": true,
        "predicate": { "op": "equals", "value": "clean" }
    });
    if let Some(scope) = criterion_scope {
        criterion["architectural_scope"] = scope;
    }
    let mut contract = json!({
        "schema_version": 2,
        "id": "contract-arch-v2",
        "criteria": [criterion]
    });
    if let Some(scope) = contract_scope {
        contract["architectural_scope"] = scope;
    }
    let contract_bytes = serde_json::to_vec(&contract).unwrap();
    let contract_sha = sha256(&contract_bytes);

    let mut bundle = json!({
        "schema_version": 2,
        "run_id": "run-arch-1",
        "session_id": "sess-1",
        "epoch": 1,
        "contract_sha256": contract_sha,
        "capability_sha256": CAP_DIGEST,
        "journal_complete": true,
        "degraded": [],
        "actions": [
            { "id": "act-1", "sequence": 1, "disposition": "succeeded" }
        ],
        "observations": [
            {
                "sequence": 2,
                "run_id": "run-arch-1",
                "session_id": "sess-1",
                "epoch": 1,
                "after_action_id": "act-1",
                "facts": {},
                "artifact_ids": []
            }
        ],
        "artifacts": []
    });
    if let Some(scope) = bundle_scope {
        bundle["architectural_scope"] = scope;
    }
    let bundle_bytes = serde_json::to_vec(&bundle).unwrap();
    let expected = ExpectedRun {
        run_id: "run-arch-1".into(),
        session_id: "sess-1".into(),
        epoch: 1,
        contract_sha256: contract_sha,
        capability_sha256: CAP_DIGEST.into(),
    };
    (contract_bytes, bundle_bytes, expected)
}

#[test]
fn schema_v2_passes_when_architectural_provenance_satisfies_declared_scope() {
    let scope = json!({
        "allowed_subsystems": ["api", "service"],
        "allowed_dependency_cone": true,
        "protected_layers": ["core/auth"]
    });
    let prov = json!({
        "devmap_generation_digest": GEN_DIGEST,
        "touched_subsystems": ["api", "service"],
        "cone_verdict": "clean"
    });
    let (contract, bundle, expected) =
        v2_contract_and_bundle(Some(scope.clone()), Some(scope), Some(prov));
    let report = verify(&contract, &bundle, &expected, &ArtifactInputs::new()).unwrap();
    assert_eq!(report.evidence_schema_version, 2);
    assert_eq!(report.verdict, Verdict::Passed);
    assert!(report.issues.is_empty());
    assert_eq!(report.criteria[0].verdict, Verdict::Passed);
}

#[test]
fn schema_v2_fails_closed_when_bundle_lacks_architectural_provenance() {
    let scope = json!({
        "allowed_subsystems": ["api"],
        "protected_layers": ["core/auth"]
    });
    let (contract, bundle, expected) = v2_contract_and_bundle(Some(scope), None, None);
    let report = verify(&contract, &bundle, &expected, &ArtifactInputs::new()).unwrap();
    assert_eq!(report.verdict, Verdict::Incomplete);
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.code == "architectural_provenance_missing")
    );
}

#[test]
fn schema_v2_rejects_undeclared_subsystem_and_protected_layer_touches() {
    let scope = json!({
        "allowed_subsystems": ["api"],
        "protected_layers": ["core/auth"]
    });
    let prov = json!({
        "devmap_generation_digest": GEN_DIGEST,
        "touched_subsystems": ["api", "core/auth", "storage"],
        "cone_verdict": "clean"
    });
    let (contract, bundle, expected) = v2_contract_and_bundle(Some(scope), None, Some(prov));
    let report = verify(&contract, &bundle, &expected, &ArtifactInputs::new()).unwrap();
    assert_eq!(report.verdict, Verdict::Failed);
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.code == "protected_layer_violation")
    );
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.code == "undeclared_subsystem_touch")
    );
}

#[test]
fn schema_v2_blocks_incomplete_or_degraded_devmap_cone() {
    let scope = json!({ "allowed_subsystems": ["api"] });
    for prov in [
        json!({
            "devmap_generation_digest": GEN_DIGEST,
            "touched_subsystems": ["api"],
            "cone_verdict": "clean",
            "walk_incomplete": true
        }),
        json!({
            "devmap_generation_digest": GEN_DIGEST,
            "touched_subsystems": ["api"],
            "cone_verdict": "clean",
            "truncated": true
        }),
        json!({
            "devmap_generation_digest": GEN_DIGEST,
            "touched_subsystems": ["api"],
            "cone_verdict": "clean",
            "partial_parse_files": ["api/handler.go"]
        }),
    ] {
        let (contract, bundle, expected) =
            v2_contract_and_bundle(Some(scope.clone()), Some(scope.clone()), Some(prov));
        let report = verify(&contract, &bundle, &expected, &ArtifactInputs::new()).unwrap();
        assert_eq!(report.verdict, Verdict::Incomplete);
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.code == "architectural_cone_degraded")
        );
    }
}

#[test]
fn schema_v2_enforces_deny_unknown_fields_and_v1_rejects_architectural_scope() {
    let bad_unknown = json!({
        "schema_version": 2,
        "id": "c-1",
        "criteria": [{
            "id": "a",
            "fact": "ok",
            "required": true,
            "predicate": { "op": "exists" }
        }],
        "architectural_scope": {
            "allowed_subsystems": ["api"],
            "extra_bogus": true
        }
    });
    assert!(parse_contract(&serde_json::to_vec(&bad_unknown).unwrap()).is_err());

    let v1_with_scope = json!({
        "schema_version": 1,
        "id": "c-1",
        "criteria": [{
            "id": "a",
            "fact": "ok",
            "required": true,
            "predicate": { "op": "exists" }
        }],
        "architectural_scope": {
            "allowed_subsystems": ["api"]
        }
    });
    assert!(parse_contract(&serde_json::to_vec(&v1_with_scope).unwrap()).is_err());

    let bad_digest_bundle = json!({
        "schema_version": 2,
        "run_id": "run-1",
        "session_id": "sess-1",
        "epoch": 1,
        "contract_sha256": GEN_DIGEST,
        "capability_sha256": CAP_DIGEST,
        "architectural_scope": {
            "devmap_generation_digest": "not-a-sha256",
            "touched_subsystems": ["api"],
            "cone_verdict": "clean"
        },
        "journal_complete": true,
        "degraded": [],
        "actions": [],
        "observations": [],
        "artifacts": []
    });
    assert!(parse_bundle(&serde_json::to_vec(&bad_digest_bundle).unwrap()).is_err());
}
