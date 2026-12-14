//! `protocols/schema-versions/v1.json` is the machine-readable manifest of every
//! schema and format version DevCouncil owns; consumers read it. `dc-verify` and
//! `dc-evidence` wire schema constants must stay pinned to this manifest and to
//! `protocols/dcverify/v2.schema.json`.

use dc_verify::wire_gen::{EVIDENCE_SCHEMA_VERSION, SCHEMA_VERSION};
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
fn manifest_matches_dc_verify_constants() {
    let m = manifest();
    assert_eq!(
        m["dc_verify"]["schema_version"].as_u64(),
        Some(u64::from(dc_verify::SCHEMA_VERSION)),
        "protocols/schema-versions/v1.json dc_verify.schema_version disagrees with SCHEMA_VERSION"
    );
}

#[test]
fn manifest_pins_dc_verify_and_evidence_schema_versions() {
    let m = manifest();
    assert_eq!(
        m["dc_verify"]["schema_version"].as_u64(),
        Some(u64::from(SCHEMA_VERSION)),
        "dc_verify.schema_version disagrees with wire_gen::SCHEMA_VERSION"
    );
    assert_eq!(
        m["dc_verify"]["evidence_schema_version"].as_u64(),
        Some(u64::from(dc_evidence::SCHEMA_VERSION)),
        "dc_verify.evidence_schema_version disagrees with dc_evidence::SCHEMA_VERSION"
    );
    assert_eq!(
        EVIDENCE_SCHEMA_VERSION,
        dc_evidence::SCHEMA_VERSION,
        "wire_gen::EVIDENCE_SCHEMA_VERSION disagrees with dc_evidence::SCHEMA_VERSION"
    );
    let schema_rel = m["dc_verify"]["schema_path"]
        .as_str()
        .expect("dc_verify.schema_path missing from manifest");
    let schema_abs = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(schema_rel);
    assert!(
        schema_abs.is_file(),
        "dc_verify.schema_path does not exist at {schema_abs:?}"
    );
}
