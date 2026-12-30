//! `protocols/schema-versions/v1.json` is the machine-readable manifest of every
//! schema and format version DevCouncil owns. Every DevMap constant must stay
//! pinned to this manifest so cross-repo parity checks (such as Waylode's
//! `scripts/check-schema-parity.mjs`) never drift from the Rust kernel.

use std::path::Path;

use devmap_extract::cache::EXTRACTION_SCHEMA_VERSION;
use devmap_query::code_graph::CODE_GRAPH_SCHEMA_VERSION;
use devmap_query::contract::{HOST_CONTRACT_VERSION, MERGE_TRAIN_CONTRACT_VERSION};
use devmap_query::stacked::STACK_FORMAT_VERSION;
use devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH;
use devmap_store::csr::DC_GRAPH_VERSION;
use devmap_store::schema::{CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use serde_json::Value;
use std::process::Command;

fn manifest() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocols/schema-versions/v1.json"
    );
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

#[test]
fn manifest_pins_every_devmap_schema_and_format_constant() {
    let m = manifest();
    let description = m["description"].as_str().unwrap_or("");
    assert!(
        !description.contains("No consumer reads this file yet"),
        "manifest description still claims no consumer reads v1.json: {description}"
    );

    assert_eq!(
        m["devmap_store"]["current_schema_version"].as_i64(),
        Some(i64::from(CURRENT_SCHEMA_VERSION)),
        "devmap_store.current_schema_version disagrees with CURRENT_SCHEMA_VERSION"
    );
    assert_eq!(
        m["devmap_store"]["min_reader_schema_version"].as_i64(),
        Some(i64::from(MIN_READER_SCHEMA_VERSION)),
        "devmap_store.min_reader_schema_version disagrees with MIN_READER_SCHEMA_VERSION"
    );
    assert_eq!(
        m["devmap_formats"]["extraction_schema_version"].as_str(),
        Some(EXTRACTION_SCHEMA_VERSION),
        "devmap_formats.extraction_schema_version disagrees with EXTRACTION_SCHEMA_VERSION"
    );
    assert_eq!(
        m["devmap_formats"]["code_graph_schema_version"].as_u64(),
        Some(u64::from(CODE_GRAPH_SCHEMA_VERSION)),
        "devmap_formats.code_graph_schema_version disagrees with CODE_GRAPH_SCHEMA_VERSION"
    );
    assert_eq!(
        m["devmap_formats"]["csr_graph_version"].as_u64(),
        Some(u64::from(DC_GRAPH_VERSION)),
        "devmap_formats.csr_graph_version disagrees with DC_GRAPH_VERSION"
    );
    assert_eq!(
        m["devmap_formats"]["resolution_reuse_epoch"].as_str(),
        Some(RESOLUTION_REUSE_EPOCH),
        "devmap_formats.resolution_reuse_epoch disagrees with RESOLUTION_REUSE_EPOCH"
    );
    assert_eq!(
        m["devmap_formats"]["stack_lease_format"].as_u64(),
        Some(u64::from(STACK_FORMAT_VERSION)),
        "devmap_formats.stack_lease_format disagrees with STACK_FORMAT_VERSION"
    );
    assert_eq!(
        m["devmap_formats"]["host_contract_version"].as_u64(),
        Some(u64::from(HOST_CONTRACT_VERSION)),
        "devmap_formats.host_contract_version disagrees with HOST_CONTRACT_VERSION"
    );
    assert_eq!(
        m["devmap_formats"]["merge_train_contract_version"].as_u64(),
        Some(u64::from(MERGE_TRAIN_CONTRACT_VERSION)),
        "devmap_formats.merge_train_contract_version disagrees with MERGE_TRAIN_CONTRACT_VERSION"
    );
}

#[test]
fn merge_train_rpc_v1_schema_pins_contract_version_and_methods() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocols/devmap/merge-train-rpc.v1.json"
    );
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let doc: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"));
    assert_eq!(
        doc["contract"].as_str(),
        Some("devmap-merge-train-rpc/v1"),
        "merge-train-rpc.v1.json must declare contract id"
    );
    assert_eq!(
        doc["merge_train_contract_version"].as_u64(),
        Some(u64::from(MERGE_TRAIN_CONTRACT_VERSION)),
        "merge-train-rpc.v1.json must pin MERGE_TRAIN_CONTRACT_VERSION"
    );
    assert_eq!(
        doc["protocol_version"].as_u64(),
        Some(1),
        "merge-train-rpc.v1.json must pin IPC protocol_version 1"
    );
    for cmd in ["merge_train_subscribe", "merge_train_action"] {
        assert!(
            doc["commands"][cmd].is_object(),
            "merge-train-rpc.v1.json missing commands.{cmd}"
        );
    }
    for method in [
        "merge_train/snapshot",
        "merge_train/event",
        "merge_train/heartbeat",
        "merge_train/error",
    ] {
        assert!(
            doc["notifications"][method].is_object(),
            "merge-train-rpc.v1.json missing notifications.{method}"
        );
    }
    for code in [
        "resync_required",
        "repo_scope_mismatch",
        "subscriber_limit_reached",
        "action_rejected",
    ] {
        assert!(
            doc["error_codes"][code].is_string(),
            "merge-train-rpc.v1.json missing error_codes.{code}"
        );
    }
}

#[test]
fn devmap_doctor_json_emits_all_canonical_manifest_schema_fields_without_creating_state() {
    let m = manifest();
    let dir = std::env::temp_dir().join(format!(
        "devmap-doctor-manifest-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["doctor", "--json"])
        .current_dir(&dir)
        .output()
        .expect("devmap doctor --json must execute");
    let created_state = dir.join(".devcouncil").exists() || dir.join(".devmap").exists();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "devmap doctor --json failed: status={:?}, stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value =
        serde_json::from_slice(&output.stdout).expect("devmap doctor --json must emit valid JSON");

    assert_eq!(
        report["expected_schema_version"].as_i64(),
        m["devmap_store"]["current_schema_version"].as_i64(),
        "devmap doctor expected_schema_version must match v1.json"
    );
    assert_eq!(
        report["code_graph_schema_version"].as_u64(),
        m["devmap_formats"]["code_graph_schema_version"].as_u64(),
        "devmap doctor code_graph_schema_version must match v1.json"
    );
    assert_eq!(
        report["csr_graph_version"].as_u64(),
        m["devmap_formats"]["csr_graph_version"].as_u64(),
        "devmap doctor csr_graph_version must match v1.json"
    );
    assert_eq!(
        report["extraction_schema_version"].as_str(),
        m["devmap_formats"]["extraction_schema_version"].as_str(),
        "devmap doctor extraction_schema_version must match v1.json"
    );
    assert_eq!(
        report["resolution_reuse_epoch"].as_str(),
        m["devmap_formats"]["resolution_reuse_epoch"].as_str(),
        "devmap doctor resolution_reuse_epoch must match v1.json"
    );
    assert!(
        !created_state,
        "devmap doctor --json must not create workspace state directories"
    );
}

#[test]
fn manifest_sources_cover_every_devmap_and_store_key_and_resolve_on_disk() {
    let m = manifest();
    let sources = m["sources"]
        .as_object()
        .expect("v1.json must define a top-level `sources` object");
    let rust_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");

    // Every numeric/version key in devmap_store, devmap_formats, and dc_store
    // must have source-location metadata so manifest-driven consumers (such as
    // Waylode's scripts/check-schema-parity.mjs) discover it with zero hardcoded keys.
    for group in ["devmap_store", "devmap_formats", "dc_store"] {
        let obj = m[group]
            .as_object()
            .unwrap_or_else(|| panic!("v1.json missing group `{group}`"));
        assert!(!obj.is_empty(), "v1.json group `{group}` must not be empty");
        for (key, value) in obj {
            let full_key = format!("{group}.{key}");
            let meta = sources
                .get(&full_key)
                .and_then(Value::as_object)
                .unwrap_or_else(|| {
                    panic!("v1.json `sources` missing metadata entry for `{full_key}`")
                });
            let file = meta
                .get("file")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| panic!("sources.{full_key}.file missing or empty"));
            let constant = meta
                .get("constant")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| panic!("sources.{full_key}.constant missing or empty"));
            let label = meta
                .get("label")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| panic!("sources.{full_key}.label missing or empty"));
            let _ = label;

            let full_path = rust_root.join(file);
            let text = std::fs::read_to_string(&full_path).unwrap_or_else(|e| {
                panic!(
                    "sources.{full_key}.file ({}) unreadable: {e}",
                    full_path.display()
                )
            });
            let decl_prefix = format!("pub const {constant}:");
            assert!(
                text.contains(&decl_prefix),
                "sources.{full_key} points to {file} which does not declare `{decl_prefix}`"
            );

            // Verify value is a positive integer or decimal integer string.
            let num = value.as_i64().or_else(|| {
                value
                    .as_str()
                    .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|s| s.parse::<i64>().ok())
            });
            assert!(
                num.is_some_and(|n| n > 0),
                "{full_key} must be a positive integer or decimal string, got {value}"
            );
        }
    }
}
