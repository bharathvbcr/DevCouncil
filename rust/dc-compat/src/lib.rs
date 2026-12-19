//! `dc-compat` — canonical binary compatibility verifier owned by DevCouncil.
//!
//! Embeds `protocols/schema-versions/v1.json` at compile time, exposes its
//! SHA-256 digest and protocol version on `--version`, and verifies companion
//! binaries (`devmap`, `dcstore`, `dcverify`, `dcgrep`, `devcouncil`,
//! `manvi-desktop`, `bank`) over a single JSON-on-stdio contract.
//!
//! Every probe executes inside a fresh neutral temporary directory with a
//! bounded timeout and output cap so probes never mutate repository state or
//! hang callers.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Embedded canonical schema-version manifest owned by DevCouncil.
pub const EMBEDDED_MANIFEST_JSON: &str = include_str!("../../../protocols/schema-versions/v1.json");

/// Wire protocol version for the `dc-compat` JSON-on-stdio request/response contract.
pub const PROTOCOL_VERSION: u32 = 1;

/// Component identifier reported in `--version`.
pub const COMPONENT_ID: &str = "dc-compat";

/// Default per-binary probe timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;

/// Minimum allowed per-binary probe timeout in milliseconds.
pub const MIN_TIMEOUT_MS: u64 = 100;

/// Maximum allowed per-binary probe timeout in milliseconds.
pub const MAX_TIMEOUT_MS: u64 = 30_000;

/// Maximum bytes accepted on stdin for a single check request.
pub const MAX_REQUEST_BYTES: u64 = 1_048_576;

/// Maximum bytes read from a probed child's stdout/stderr.
const MAX_PROBE_OUTPUT_BYTES: usize = 512 * 1024;

/// Required File Explorer capability flags for `dcgrep`.
pub const REQUIRED_DCGREP_CAPABILITIES: &[&str] = &[
    "fixed_strings",
    "include_hidden",
    "preserve_whitespace",
    "include_oversized",
    "include_symlinks",
    "precompose_unicode",
    "include_devcouncil",
    "ignore_dot_ignore",
    "include_git_tracked",
];

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the lowercase hex SHA-256 digest of the embedded `protocols/schema-versions/v1.json`.
pub fn manifest_digest() -> String {
    let mut hasher = Sha256::new();
    hasher.update(EMBEDDED_MANIFEST_JSON.as_bytes());
    let bytes = hasher.finalize();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Parsed schema expectations from `protocols/schema-versions/v1.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSchemas {
    pub devmap_store_current: i64,
    pub devmap_store_min_reader: i64,
    pub devmap_extraction: String,
    pub devmap_code_graph: i64,
    pub devmap_resolution_reuse_epoch: String,
    pub devmap_stack_lease_format: i64,
    pub devmap_host_contract: i64,
    pub devmap_csr_graph: i64,
    pub dc_store_schema: i64,
    pub dc_store_workbench: i64,
    pub dc_verify_schema: i64,
    pub dc_verify_evidence_schema: i64,
    pub dc_grep_schema: i64,
    pub devcouncil_protocol: i64,
    pub manvi_desktop_protocol: i64,
    pub jarvis_bank_schema: i64,
}

impl ManifestSchemas {
    /// Parses the embedded `protocols/schema-versions/v1.json`.
    pub fn embedded() -> Result<Self, String> {
        Self::from_json_str(EMBEDDED_MANIFEST_JSON)
    }

    /// Parses a manifest JSON string.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let doc: Value =
            serde_json::from_str(raw).map_err(|e| format!("invalid manifest JSON: {e}"))?;
        let req_i64 = |group: &str, key: &str| -> Result<i64, String> {
            doc.get(group)
                .and_then(|g| g.get(key))
                .and_then(Value::as_i64)
                .ok_or_else(|| format!("manifest missing integer {group}.{key}"))
        };
        let req_str_or_int = |group: &str, key: &str| -> Result<String, String> {
            let v = doc
                .get(group)
                .and_then(|g| g.get(key))
                .ok_or_else(|| format!("manifest missing {group}.{key}"))?;
            if let Some(s) = v.as_str() {
                return Ok(s.to_string());
            }
            if let Some(n) = v.as_i64() {
                return Ok(n.to_string());
            }
            Err(format!("manifest {group}.{key} must be string or integer"))
        };

        Ok(Self {
            devmap_store_current: req_i64("devmap_store", "current_schema_version")?,
            devmap_store_min_reader: req_i64("devmap_store", "min_reader_schema_version")?,
            devmap_extraction: req_str_or_int("devmap_formats", "extraction_schema_version")?,
            devmap_code_graph: req_i64("devmap_formats", "code_graph_schema_version")?,
            devmap_resolution_reuse_epoch: req_str_or_int(
                "devmap_formats",
                "resolution_reuse_epoch",
            )?,
            devmap_stack_lease_format: req_i64("devmap_formats", "stack_lease_format")?,
            devmap_host_contract: req_i64("devmap_formats", "host_contract_version")?,
            devmap_csr_graph: req_i64("devmap_formats", "csr_graph_version")?,
            dc_store_schema: req_i64("dc_store", "schema_version")?,
            dc_store_workbench: req_i64("dc_store", "workbench_schema")?,
            dc_verify_schema: req_i64("dc_verify", "schema_version")?,
            dc_verify_evidence_schema: req_i64("dc_verify", "evidence_schema_version")?,
            dc_grep_schema: req_i64("dc_grep", "schema_version")?,
            devcouncil_protocol: req_i64("devcouncil", "protocol_version")?,
            manvi_desktop_protocol: req_i64("manvi_desktop", "protocol_version")?,
            jarvis_bank_schema: req_i64("jarvis_bank", "schema_version")?,
        })
    }
}

/// Request payload accepted on stdin by `dc-compat check`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CheckRequest {
    pub protocol_version: u32,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    pub binaries: Vec<BinaryTarget>,
}

/// One companion binary to verify.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BinaryTarget {
    pub name: String,
    pub path: String,
}

/// Top-level JSON response emitted on stdout by `dc-compat check`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CheckResponse {
    pub ok: bool,
    pub protocol_version: u32,
    pub manifest_digest: String,
    pub verifier_version: String,
    pub results: Vec<BinaryResult>,
}

/// Structured compatibility status for a single binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatStatus {
    Compatible,
    Stale,
    MixedSchema,
    MissingFields,
    IdentityMismatch,
    Unavailable,
}

/// One field mismatch between expected manifest value and binary-reported value.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct FieldMismatch {
    pub field: String,
    pub expected: Value,
    pub reported: Value,
}

/// Structured compatibility verdict for one companion binary.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BinaryResult {
    pub name: String,
    pub path: String,
    pub ok: bool,
    pub status: CompatStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub expected: BTreeMap<String, Value>,
    pub reported: BTreeMap<String, Value>,
    pub mismatches: Vec<FieldMismatch>,
    pub missing_fields: Vec<String>,
    pub detail: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub remediation: String,
}

/// Guarded temporary directory removed automatically on drop.
struct NeutralTempDir {
    path: PathBuf,
}

impl NeutralTempDir {
    fn create() -> Result<Self, String> {
        let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("dc-compat-probe-{pid}-{seq}"));
        std::fs::create_dir_all(&path)
            .map_err(|e| format!("failed to create neutral temp dir {}: {e}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for NeutralTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Evaluates a [`CheckRequest`] against the embedded manifest schemas.
pub fn run_check(req: &CheckRequest) -> Result<CheckResponse, String> {
    if req.protocol_version != PROTOCOL_VERSION {
        return Err(format!(
            "unsupported dc-compat protocol_version {} (expected {PROTOCOL_VERSION})",
            req.protocol_version
        ));
    }
    let manifest = ManifestSchemas::embedded()?;
    let timeout_ms = req
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let timeout = Duration::from_millis(timeout_ms);
    let temp_dir = NeutralTempDir::create()?;

    let mut results = Vec::with_capacity(req.binaries.len());
    for target in &req.binaries {
        results.push(check_one_binary(
            target,
            &manifest,
            temp_dir.path(),
            timeout,
        ));
    }
    let all_ok = results.iter().all(|r| r.ok);
    Ok(CheckResponse {
        ok: all_ok,
        protocol_version: PROTOCOL_VERSION,
        manifest_digest: manifest_digest(),
        verifier_version: env!("CARGO_PKG_VERSION").to_string(),
        results,
    })
}

fn canonical_binary_kind(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "devmap" | "devmap-cli" => Some("devmap"),
        "dcstore" | "dc-store" => Some("dcstore"),
        "dcverify" | "dc-verify" | "verifier" => Some("dcverify"),
        "dcgrep" | "dc-grep" => Some("dcgrep"),
        "devcouncil" | "host" => Some("devcouncil"),
        "manvi-desktop" | "broker" => Some("manvi-desktop"),
        "bank" | "jarvis-bank" | "bank-demo" => Some("bank"),
        _ => None,
    }
}

fn check_one_binary(
    target: &BinaryTarget,
    manifest: &ManifestSchemas,
    neutral_dir: &Path,
    timeout: Duration,
) -> BinaryResult {
    let Some(kind) = canonical_binary_kind(&target.name) else {
        return BinaryResult {
            name: target.name.clone(),
            path: target.path.clone(),
            ok: false,
            status: CompatStatus::Unavailable,
            version: None,
            expected: BTreeMap::new(),
            reported: BTreeMap::new(),
            mismatches: Vec::new(),
            missing_fields: Vec::new(),
            detail: format!("unknown companion binary type {:?}", target.name),
            remediation: "Pass a supported companion binary name (devmap, dcstore, dcverify, dcgrep, devcouncil, manvi-desktop, bank).".to_string(),
        };
    };

    if target.path.trim().is_empty() {
        return unavailable_result(
            target,
            expected_map_for(kind, manifest),
            format!("no binary path supplied for {}", target.name),
            remediation_for(kind),
        );
    }

    match kind {
        "devmap" => check_devmap(target, manifest, neutral_dir, timeout),
        "dcstore" => check_dcstore(target, manifest, neutral_dir, timeout),
        "dcverify" => check_dcverify(target, manifest, neutral_dir, timeout),
        "dcgrep" => check_dcgrep(target, manifest, neutral_dir, timeout),
        "devcouncil" => check_devcouncil(target, manifest, neutral_dir, timeout),
        "manvi-desktop" => check_manvi_desktop(target, manifest, neutral_dir, timeout),
        "bank" => check_bank(target, manifest, neutral_dir, timeout),
        _ => unreachable!(),
    }
}

fn expected_map_for(kind: &str, m: &ManifestSchemas) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    match kind {
        "devmap" => {
            map.insert(
                "expected_schema_version".into(),
                json!(m.devmap_store_current),
            );
            map.insert(
                "code_graph_schema_version".into(),
                json!(m.devmap_code_graph),
            );
            map.insert("csr_graph_version".into(), json!(m.devmap_csr_graph));
            map.insert(
                "extraction_schema_version".into(),
                json!(m.devmap_extraction),
            );
            map.insert(
                "resolution_reuse_epoch".into(),
                json!(m.devmap_resolution_reuse_epoch),
            );
            map.insert(
                "host_contract_version".into(),
                json!(m.devmap_host_contract),
            );
        }
        "dcstore" => {
            map.insert("schema_version".into(), json!(m.dc_store_schema));
            map.insert("workbench_schema".into(), json!(m.dc_store_workbench));
        }
        "dcverify" => {
            map.insert("schema_version".into(), json!(m.dc_verify_schema));
            map.insert(
                "evidence_schema_versions".into(),
                json!([m.dc_verify_evidence_schema]),
            );
        }
        "dcgrep" => {
            map.insert("schema_version".into(), json!(m.dc_grep_schema));
            for cap in REQUIRED_DCGREP_CAPABILITIES {
                map.insert(format!("capabilities.{cap}"), json!(true));
            }
        }
        "devcouncil" => {
            map.insert("protocol_version".into(), json!(m.devcouncil_protocol));
        }
        "manvi-desktop" => {
            map.insert("protocol_version".into(), json!(m.manvi_desktop_protocol));
        }
        "bank" => {
            map.insert("schema_version".into(), json!(m.jarvis_bank_schema));
        }
        _ => {}
    }
    map
}

fn remediation_for(kind: &str) -> String {
    match kind {
        "devmap" | "dcstore" | "dcverify" | "dcgrep" | "devcouncil" => {
            format!("Rebuild or reinstall `{kind}` from the matching DevCouncil release.")
        }
        "manvi-desktop" => {
            "Rebuild `manvi-desktop` from the matching Manvi release (`go run ./cmd/dev build` in Jarvis or `cargo build -p manvi-desktop` in Manvi).".to_string()
        }
        "bank" => {
            "Rebuild `jarvis-bank` from the matching Jarvis release (`go run ./cmd/dev build`).".to_string()
        }
        _ => "Rebuild or reinstall the companion binary.".to_string(),
    }
}

fn unavailable_result(
    target: &BinaryTarget,
    expected: BTreeMap<String, Value>,
    detail: String,
    remediation: String,
) -> BinaryResult {
    BinaryResult {
        name: target.name.clone(),
        path: target.path.clone(),
        ok: false,
        status: CompatStatus::Unavailable,
        version: None,
        expected,
        reported: BTreeMap::new(),
        mismatches: Vec::new(),
        missing_fields: Vec::new(),
        detail,
        remediation,
    }
}

fn identity_mismatch_result(
    target: &BinaryTarget,
    expected: BTreeMap<String, Value>,
    reported_id: String,
    remediation: String,
) -> BinaryResult {
    BinaryResult {
        name: target.name.clone(),
        path: target.path.clone(),
        ok: false,
        status: CompatStatus::IdentityMismatch,
        version: None,
        expected,
        reported: BTreeMap::new(),
        mismatches: Vec::new(),
        missing_fields: Vec::new(),
        detail: format!(
            "{} reported unexpected component identity {:?}",
            target.name, reported_id
        ),
        remediation,
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_checks(
    target: &BinaryTarget,
    kind: &str,
    version: Option<String>,
    expected: BTreeMap<String, Value>,
    reported: BTreeMap<String, Value>,
    mismatches: Vec<FieldMismatch>,
    missing_fields: Vec<String>,
    matched_count: usize,
) -> BinaryResult {
    if mismatches.is_empty() && missing_fields.is_empty() {
        return BinaryResult {
            name: target.name.clone(),
            path: target.path.clone(),
            ok: true,
            status: CompatStatus::Compatible,
            version,
            expected,
            reported,
            mismatches,
            missing_fields,
            detail: format!("{kind} compatibility verified against manifest"),
            remediation: String::new(),
        };
    }

    let status = if !mismatches.is_empty() && matched_count > 0 {
        CompatStatus::MixedSchema
    } else if !mismatches.is_empty() {
        CompatStatus::Stale
    } else if matched_count > 0 {
        CompatStatus::MixedSchema
    } else {
        CompatStatus::MissingFields
    };

    let mut parts = Vec::new();
    for m in &mismatches {
        parts.push(format!(
            "{} reported {} (expected {})",
            m.field, m.reported, m.expected
        ));
    }
    if !missing_fields.is_empty() {
        parts.push(format!(
            "missing required field(s): {}",
            missing_fields.join(", ")
        ));
    }

    BinaryResult {
        name: target.name.clone(),
        path: target.path.clone(),
        ok: false,
        status,
        version,
        expected,
        reported,
        mismatches,
        missing_fields,
        detail: format!("{kind} incompatible: {}", parts.join("; ")),
        remediation: remediation_for(kind),
    }
}

fn check_identity(obj: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    let keys = ["id", "component", "store", "verifier", "searcher"];
    let mut found = Vec::new();
    for key in keys {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            found.push(s);
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let matched = found.iter().any(|reported| {
        let rep = reported.trim().to_ascii_lowercase();
        allowed.iter().any(|a| rep == *a)
    });
    if matched {
        Ok(())
    } else {
        Err(found[0].to_string())
    }
}

fn extract_string_or_int(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    val.as_i64().map(|n| n.to_string())
}

fn check_devmap(
    target: &BinaryTarget,
    manifest: &ManifestSchemas,
    neutral_dir: &Path,
    timeout: Duration,
) -> BinaryResult {
    let expected = expected_map_for("devmap", manifest);
    let doc = match run_json_probe(&target.path, &["doctor", "--json"], neutral_dir, timeout) {
        Ok(v) => v,
        Err(err) => {
            return unavailable_result(target, expected, err, remediation_for("devmap"));
        }
    };

    let version = doc
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut reported = BTreeMap::new();
    let mut mismatches = Vec::new();
    let mut missing_fields = Vec::new();
    let mut matched = 0usize;

    let int_checks: &[(&str, i64)] = &[
        ("expected_schema_version", manifest.devmap_store_current),
        ("code_graph_schema_version", manifest.devmap_code_graph),
        ("csr_graph_version", manifest.devmap_csr_graph),
        ("host_contract_version", manifest.devmap_host_contract),
    ];

    for &(field, want) in int_checks {
        match doc.get(field).and_then(Value::as_i64) {
            Some(actual) => {
                reported.insert(field.into(), json!(actual));
                if actual == want {
                    matched += 1;
                } else {
                    mismatches.push(FieldMismatch {
                        field: field.into(),
                        expected: json!(want),
                        reported: json!(actual),
                    });
                }
            }
            None => missing_fields.push(field.into()),
        }
    }

    let str_checks: &[(&str, &str)] = &[
        ("extraction_schema_version", &manifest.devmap_extraction),
        (
            "resolution_reuse_epoch",
            &manifest.devmap_resolution_reuse_epoch,
        ),
    ];

    for &(field, want) in str_checks {
        match doc.get(field).and_then(extract_string_or_int) {
            Some(actual) => {
                reported.insert(field.into(), json!(actual));
                if actual == want {
                    matched += 1;
                } else {
                    mismatches.push(FieldMismatch {
                        field: field.into(),
                        expected: json!(want),
                        reported: json!(actual),
                    });
                }
            }
            None => missing_fields.push(field.into()),
        }
    }

    finalize_checks(
        target,
        "devmap",
        version,
        expected,
        reported,
        mismatches,
        missing_fields,
        matched,
    )
}

fn check_dcstore(
    target: &BinaryTarget,
    manifest: &ManifestSchemas,
    neutral_dir: &Path,
    timeout: Duration,
) -> BinaryResult {
    let expected = expected_map_for("dcstore", manifest);
    let doc = match run_json_probe(&target.path, &["--version"], neutral_dir, timeout) {
        Ok(v) => v,
        Err(err) => {
            return unavailable_result(target, expected, err, remediation_for("dcstore"));
        }
    };
    let Some(obj) = doc.as_object() else {
        return unavailable_result(
            target,
            expected,
            "dcstore --version did not return a JSON object".into(),
            remediation_for("dcstore"),
        );
    };
    if let Err(bad_id) = check_identity(obj, &["dcstore", "dc-store"]) {
        return identity_mismatch_result(target, expected, bad_id, remediation_for("dcstore"));
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut reported = BTreeMap::new();
    let mut mismatches = Vec::new();
    let mut missing_fields = Vec::new();
    let mut matched = 0usize;

    for &(field, want) in &[
        ("schema_version", manifest.dc_store_schema),
        ("workbench_schema", manifest.dc_store_workbench),
    ] {
        match obj.get(field).and_then(Value::as_i64) {
            Some(actual) => {
                reported.insert(field.into(), json!(actual));
                if actual == want {
                    matched += 1;
                } else {
                    mismatches.push(FieldMismatch {
                        field: field.into(),
                        expected: json!(want),
                        reported: json!(actual),
                    });
                }
            }
            None => missing_fields.push(field.into()),
        }
    }

    finalize_checks(
        target,
        "dcstore",
        version,
        expected,
        reported,
        mismatches,
        missing_fields,
        matched,
    )
}

fn check_dcverify(
    target: &BinaryTarget,
    manifest: &ManifestSchemas,
    neutral_dir: &Path,
    timeout: Duration,
) -> BinaryResult {
    let expected = expected_map_for("dcverify", manifest);
    let doc = match run_json_probe(&target.path, &["health"], neutral_dir, timeout) {
        Ok(v) => v,
        Err(err) => {
            return unavailable_result(target, expected, err, remediation_for("dcverify"));
        }
    };
    let Some(obj) = doc.as_object() else {
        return unavailable_result(
            target,
            expected,
            "dcverify health did not return a JSON object".into(),
            remediation_for("dcverify"),
        );
    };
    if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        return unavailable_result(
            target,
            expected,
            "dcverify health reported ok != true".into(),
            remediation_for("dcverify"),
        );
    }
    if let Err(bad_id) = check_identity(obj, &["dcverify", "dc-verify"]) {
        return identity_mismatch_result(target, expected, bad_id, remediation_for("dcverify"));
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut reported = BTreeMap::new();
    let mut mismatches = Vec::new();
    let mut missing_fields = Vec::new();
    let mut matched = 0usize;

    match obj.get("schema_version").and_then(Value::as_i64) {
        Some(actual) => {
            reported.insert("schema_version".into(), json!(actual));
            if actual == manifest.dc_verify_schema {
                matched += 1;
            } else {
                mismatches.push(FieldMismatch {
                    field: "schema_version".into(),
                    expected: json!(manifest.dc_verify_schema),
                    reported: json!(actual),
                });
            }
        }
        None => missing_fields.push("schema_version".into()),
    }

    match obj
        .get("evidence_schema_versions")
        .and_then(Value::as_array)
    {
        Some(arr) => {
            let nums: Vec<i64> = arr.iter().filter_map(Value::as_i64).collect();
            reported.insert("evidence_schema_versions".into(), json!(nums));
            if nums.contains(&manifest.dc_verify_evidence_schema) {
                matched += 1;
            } else {
                mismatches.push(FieldMismatch {
                    field: "evidence_schema_versions".into(),
                    expected: json!([manifest.dc_verify_evidence_schema]),
                    reported: json!(nums),
                });
            }
        }
        None => missing_fields.push("evidence_schema_versions".into()),
    }

    finalize_checks(
        target,
        "dcverify",
        version,
        expected,
        reported,
        mismatches,
        missing_fields,
        matched,
    )
}

fn check_dcgrep(
    target: &BinaryTarget,
    manifest: &ManifestSchemas,
    neutral_dir: &Path,
    timeout: Duration,
) -> BinaryResult {
    let expected = expected_map_for("dcgrep", manifest);
    let doc = match run_json_probe(&target.path, &["health"], neutral_dir, timeout) {
        Ok(v) => v,
        Err(err) => {
            return unavailable_result(target, expected, err, remediation_for("dcgrep"));
        }
    };
    let Some(obj) = doc.as_object() else {
        return unavailable_result(
            target,
            expected,
            "dcgrep health did not return a JSON object".into(),
            remediation_for("dcgrep"),
        );
    };
    if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        return unavailable_result(
            target,
            expected,
            "dcgrep health reported ok != true".into(),
            remediation_for("dcgrep"),
        );
    }
    if let Err(bad_id) = check_identity(obj, &["dcgrep", "dc-grep"]) {
        return identity_mismatch_result(target, expected, bad_id, remediation_for("dcgrep"));
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut reported = BTreeMap::new();
    let mut mismatches = Vec::new();
    let mut missing_fields = Vec::new();
    let mut matched = 0usize;

    match obj.get("schema_version").and_then(Value::as_i64) {
        Some(actual) => {
            reported.insert("schema_version".into(), json!(actual));
            if actual == manifest.dc_grep_schema {
                matched += 1;
            } else {
                mismatches.push(FieldMismatch {
                    field: "schema_version".into(),
                    expected: json!(manifest.dc_grep_schema),
                    reported: json!(actual),
                });
            }
        }
        None => missing_fields.push("schema_version".into()),
    }

    match obj.get("capabilities").and_then(Value::as_object) {
        Some(caps) => {
            for &cap in REQUIRED_DCGREP_CAPABILITIES {
                let field = format!("capabilities.{cap}");
                match caps.get(cap).and_then(Value::as_bool) {
                    Some(true) => {
                        reported.insert(field, json!(true));
                        matched += 1;
                    }
                    Some(false) => {
                        reported.insert(field.clone(), json!(false));
                        mismatches.push(FieldMismatch {
                            field,
                            expected: json!(true),
                            reported: json!(false),
                        });
                    }
                    None => missing_fields.push(field),
                }
            }
        }
        None => {
            missing_fields.push("capabilities".into());
        }
    }

    finalize_checks(
        target,
        "dcgrep",
        version,
        expected,
        reported,
        mismatches,
        missing_fields,
        matched,
    )
}

fn check_devcouncil(
    target: &BinaryTarget,
    manifest: &ManifestSchemas,
    neutral_dir: &Path,
    timeout: Duration,
) -> BinaryResult {
    let expected = expected_map_for("devcouncil", manifest);
    let doc = match run_json_probe(&target.path, &["version", "--json"], neutral_dir, timeout) {
        Ok(v) => v,
        Err(err) => {
            return unavailable_result(target, expected, err, remediation_for("devcouncil"));
        }
    };
    let Some(obj) = doc.as_object() else {
        return unavailable_result(
            target,
            expected,
            "devcouncil version --json did not return a JSON object".into(),
            remediation_for("devcouncil"),
        );
    };
    if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        return unavailable_result(
            target,
            expected,
            "devcouncil version --json reported ok != true".into(),
            remediation_for("devcouncil"),
        );
    }
    if let Err(bad_id) = check_identity(obj, &["host", "devcouncil"]) {
        return identity_mismatch_result(target, expected, bad_id, remediation_for("devcouncil"));
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let mut reported = BTreeMap::new();
    let mut mismatches = Vec::new();
    let mut missing_fields = Vec::new();
    let mut matched = 0usize;

    if version.is_none() {
        missing_fields.push("version".into());
    }

    match obj.get("protocol_version").and_then(Value::as_i64) {
        Some(actual) => {
            reported.insert("protocol_version".into(), json!(actual));
            if actual == manifest.devcouncil_protocol {
                matched += 1;
            } else {
                mismatches.push(FieldMismatch {
                    field: "protocol_version".into(),
                    expected: json!(manifest.devcouncil_protocol),
                    reported: json!(actual),
                });
            }
        }
        None => missing_fields.push("protocol_version".into()),
    }

    finalize_checks(
        target,
        "devcouncil",
        version,
        expected,
        reported,
        mismatches,
        missing_fields,
        matched,
    )
}

fn check_manvi_desktop(
    target: &BinaryTarget,
    manifest: &ManifestSchemas,
    neutral_dir: &Path,
    timeout: Duration,
) -> BinaryResult {
    let expected = expected_map_for("manvi-desktop", manifest);
    let doc = match run_json_probe(&target.path, &["--version"], neutral_dir, timeout) {
        Ok(v) => v,
        Err(err) => {
            return unavailable_result(target, expected, err, remediation_for("manvi-desktop"));
        }
    };
    let Some(obj) = doc.as_object() else {
        return unavailable_result(
            target,
            expected,
            "manvi-desktop --version did not return a JSON object".into(),
            remediation_for("manvi-desktop"),
        );
    };
    if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        return unavailable_result(
            target,
            expected,
            "manvi-desktop --version reported ok != true".into(),
            remediation_for("manvi-desktop"),
        );
    }
    if let Err(bad_id) = check_identity(obj, &["manvi-desktop", "broker"]) {
        return identity_mismatch_result(
            target,
            expected,
            bad_id,
            remediation_for("manvi-desktop"),
        );
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let mut reported = BTreeMap::new();
    let mut mismatches = Vec::new();
    let mut missing_fields = Vec::new();
    let mut matched = 0usize;

    if version.is_none() {
        missing_fields.push("version".into());
    }

    match obj.get("protocol_version").and_then(Value::as_i64) {
        Some(actual) => {
            reported.insert("protocol_version".into(), json!(actual));
            if actual == manifest.manvi_desktop_protocol {
                matched += 1;
            } else {
                mismatches.push(FieldMismatch {
                    field: "protocol_version".into(),
                    expected: json!(manifest.manvi_desktop_protocol),
                    reported: json!(actual),
                });
            }
        }
        None => missing_fields.push("protocol_version".into()),
    }

    finalize_checks(
        target,
        "manvi-desktop",
        version,
        expected,
        reported,
        mismatches,
        missing_fields,
        matched,
    )
}

fn check_bank(
    target: &BinaryTarget,
    manifest: &ManifestSchemas,
    neutral_dir: &Path,
    timeout: Duration,
) -> BinaryResult {
    let expected = expected_map_for("bank", manifest);
    let doc = match run_json_probe(&target.path, &["--version"], neutral_dir, timeout) {
        Ok(v) => v,
        Err(err) => {
            return unavailable_result(target, expected, err, remediation_for("bank"));
        }
    };
    let Some(obj) = doc.as_object() else {
        return unavailable_result(
            target,
            expected,
            "bank --version did not return a JSON object".into(),
            remediation_for("bank"),
        );
    };
    if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        return unavailable_result(
            target,
            expected,
            "bank --version reported ok != true".into(),
            remediation_for("bank"),
        );
    }
    if let Err(bad_id) = check_identity(obj, &["bank", "jarvis-bank", "bank-demo"]) {
        return identity_mismatch_result(target, expected, bad_id, remediation_for("bank"));
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let mut reported = BTreeMap::new();
    let mut mismatches = Vec::new();
    let mut missing_fields = Vec::new();
    let mut matched = 0usize;

    if version.is_none() {
        missing_fields.push("version".into());
    }

    match obj.get("schema_version").and_then(Value::as_i64) {
        Some(actual) => {
            reported.insert("schema_version".into(), json!(actual));
            if actual == manifest.jarvis_bank_schema {
                matched += 1;
            } else {
                mismatches.push(FieldMismatch {
                    field: "schema_version".into(),
                    expected: json!(manifest.jarvis_bank_schema),
                    reported: json!(actual),
                });
            }
        }
        None => missing_fields.push("schema_version".into()),
    }

    finalize_checks(
        target,
        "bank",
        version,
        expected,
        reported,
        mismatches,
        missing_fields,
        matched,
    )
}

fn read_bounded_stream<R: Read>(mut reader: R, cap: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut limited = reader.by_ref().take((cap + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading probe output: {e}"))?;
    if buf.len() > cap {
        return Err(format!("probe output exceeded {cap} byte cap"));
    }
    Ok(buf)
}

fn run_json_probe(
    bin: &str,
    args: &[&str],
    neutral_dir: &Path,
    timeout: Duration,
) -> Result<Value, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(neutral_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{bin}`: {e}"))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| format!("failed to capture stdout for `{bin}`"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| format!("failed to capture stderr for `{bin}`"))?;

    let stdout_handle =
        std::thread::spawn(move || read_bounded_stream(stdout_pipe, MAX_PROBE_OUTPUT_BYTES));
    let stderr_handle =
        std::thread::spawn(move || read_bounded_stream(stderr_pipe, MAX_PROBE_OUTPUT_BYTES));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "`{bin} {}` timed out after {}ms",
                        args.join(" "),
                        timeout.as_millis()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting for `{bin}`: {e}"));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .join()
        .map_err(|_| format!("stdout reader panicked for `{bin}`"))??;
    let stderr_bytes = stderr_handle
        .join()
        .map_err(|_| format!("stderr reader panicked for `{bin}`"))??;

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let detail = stderr.trim();
        if detail.is_empty() {
            return Err(format!(
                "`{bin} {}` exited with status {:?}",
                args.join(" "),
                status.code()
            ));
        }
        return Err(format!(
            "`{bin} {}` failed: {}",
            args.join(" "),
            detail.chars().take(240).collect::<String>()
        ));
    }

    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    let trimmed = stdout_text.trim();
    if trimmed.is_empty() {
        return Err(format!("`{bin} {}` produced empty stdout", args.join(" ")));
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(v);
    }
    if let Some(last) = trimmed.lines().last() {
        if let Ok(v) = serde_json::from_str::<Value>(last.trim()) {
            return Ok(v);
        }
    }
    Err(format!(
        "`{bin} {}` did not emit valid JSON",
        args.join(" ")
    ))
}
