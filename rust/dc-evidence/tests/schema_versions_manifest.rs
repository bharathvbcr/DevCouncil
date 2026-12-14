//! `protocols/schema-versions/v1.json` is the machine-readable copy of the schema numbers
//! this crate owns; consumers read it. It must equal the crate's own constants.

use dc_evidence::SCHEMA_VERSION;
use serde_json::Value;

fn manifest() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocols/schema-versions/v1.json"
    );
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

#[test]
fn manifest_matches_dc_evidence_constants() {
    let m = manifest();
    assert_eq!(
        m["dc_evidence"]["schema_version"].as_u64(),
        Some(u64::from(SCHEMA_VERSION)),
        "protocols/schema-versions/v1.json dc_evidence.schema_version disagrees with SCHEMA_VERSION"
    );
}
