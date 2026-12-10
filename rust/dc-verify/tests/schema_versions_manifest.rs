//! `protocols/schema-versions/v1.json` is the machine-readable copy of the
//! schema numbers and v1 capabilities this crate owns; consumers read it.
//! It must equal the crate's own constants.

use serde_json::Value;

#[test]
fn manifest_matches_dc_verify_constants() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocols/schema-versions/v1.json"
    );
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let doc: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"));
    let entry = doc
        .get("dc_verify")
        .expect("protocols/schema-versions/v1.json: object dc_verify is missing");

    assert_eq!(
        entry.get("schema_version").and_then(Value::as_u64),
        Some(u64::from(dc_verify::SCHEMA_VERSION)),
        "protocols/schema-versions/v1.json dc_verify.schema_version disagrees with dc_verify::SCHEMA_VERSION"
    );
    assert_eq!(
        entry.get("evidence_schema_version").and_then(Value::as_u64),
        Some(u64::from(dc_evidence::SCHEMA_VERSION)),
        "protocols/schema-versions/v1.json dc_verify.evidence_schema_version disagrees with dc_evidence::SCHEMA_VERSION"
    );

    let caps: Vec<&str> = entry
        .get("capabilities")
        .and_then(Value::as_array)
        .expect("protocols/schema-versions/v1.json dc_verify.capabilities must be an array")
        .iter()
        .map(|v| {
            v.as_str().expect(
                "protocols/schema-versions/v1.json dc_verify.capabilities entries must be strings",
            )
        })
        .collect();
    assert_eq!(
        caps.as_slice(),
        dc_verify::CAPABILITIES,
        "protocols/schema-versions/v1.json dc_verify.capabilities disagrees with dc_verify::CAPABILITIES"
    );
}
