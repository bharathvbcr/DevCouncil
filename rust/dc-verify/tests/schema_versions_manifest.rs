//! `protocols/schema-versions/v1.json` is the machine-readable copy of the schema numbers
//! this crate owns; consumers read it. It must equal the crate's own constants and what
//! `dcverify health` advertises on the wire.

use std::process::Command;

#[test]
fn manifest_matches_dc_verify_and_dc_evidence_constants() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocols/schema-versions/v1.json"
    );
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let manifest: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"));

    let dc_verify = manifest
        .get("dc_verify")
        .expect("protocols/schema-versions/v1.json: object dc_verify is missing");

    let wire_version = dc_verify
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .expect("protocols/schema-versions/v1.json: dc_verify.schema_version must be an integer");
    assert_eq!(
        wire_version,
        u64::from(dc_verify::SCHEMA_VERSION),
        "protocols/schema-versions/v1.json dc_verify.schema_version disagrees with dc_verify::SCHEMA_VERSION"
    );

    let evidence_version = dc_verify
        .get("evidence_schema_version")
        .and_then(serde_json::Value::as_u64)
        .expect(
            "protocols/schema-versions/v1.json: dc_verify.evidence_schema_version must be an integer",
        );
    assert_eq!(
        evidence_version,
        u64::from(dc_evidence::SCHEMA_VERSION),
        "protocols/schema-versions/v1.json dc_verify.evidence_schema_version disagrees with dc_evidence::SCHEMA_VERSION"
    );
}

#[test]
fn health_reply_matches_crate_constants() {
    let output = Command::new(env!("CARGO_BIN_EXE_dcverify"))
        .arg("health")
        .output()
        .expect("run dcverify health");
    assert!(
        output.status.success(),
        "dcverify health failed: {output:?}"
    );
    let reply: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse dcverify health JSON");
    assert_eq!(
        reply["schema_version"].as_u64(),
        Some(u64::from(dc_verify::SCHEMA_VERSION)),
        "health.schema_version disagrees with dc_verify::SCHEMA_VERSION: {reply}"
    );
    let versions = reply["evidence_schema_versions"]
        .as_array()
        .expect("health.evidence_schema_versions must be an array");
    assert!(
        versions
            .iter()
            .any(|v| v.as_u64() == Some(u64::from(dc_evidence::SCHEMA_VERSION))),
        "health.evidence_schema_versions does not contain dc_evidence::SCHEMA_VERSION: {reply}"
    );
}
