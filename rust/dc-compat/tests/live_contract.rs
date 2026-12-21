//! Live unstubbed contract tests for `dc-compat` against real DevCouncil
//! companion binaries (`devmap`, `dcstore`) and the canonical
//! `@bharathvbcr/shared-contracts` manifest.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use dc_compat::{
    manifest_digest, BinaryTarget, CheckRequest, CheckResponse, CompatStatus, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

fn dc_compat_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dc-compat"))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn read_shared_contracts_manifest() -> Value {
    let manifest_path = repo_root()
        .join("packages")
        .join("shared-contracts")
        .join("manifest.json");
    let raw = std::fs::read_to_string(&manifest_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", manifest_path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", manifest_path.display()))
}

fn sibling_target_binary(name: &str, env_var: &str) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(env_var) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let compat = dc_compat_bin();
    // CARGO_BIN_EXE_dc-compat lives in target/<profile>/dc-compat (or deps/..).
    for ancestor in compat.ancestors().skip(1).take(3) {
        let candidate = ancestor.join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn run_real_dc_compat_check(targets: Vec<BinaryTarget>) -> CheckResponse {
    let req = CheckRequest {
        protocol_version: PROTOCOL_VERSION,
        timeout_ms: Some(10_000),
        binaries: targets,
    };
    let mut child = Command::new(dc_compat_bin())
        .arg("check")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn real dc-compat");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        let payload = serde_json::to_string(&req).expect("serialize CheckRequest");
        stdin.write_all(payload.as_bytes()).expect("write stdin");
    }
    let output = child.wait_with_output().expect("wait real dc-compat");
    assert!(
        output.status.success(),
        "real dc-compat check failed with {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse CheckResponse")
}

#[test]
fn real_dc_compat_version_matches_shared_contracts_manifest() {
    let manifest = read_shared_contracts_manifest();
    let expected_v1_sha = manifest["files"]["schema-versions/v1.json"]
        .as_str()
        .expect("manifest.json missing files[\"schema-versions/v1.json\"]");

    let out = Command::new(dc_compat_bin())
        .arg("--version")
        .output()
        .expect("run real dc-compat --version");
    assert!(
        out.status.success(),
        "dc-compat --version failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("parse --version JSON");
    assert_eq!(doc["ok"], json!(true));
    assert_eq!(doc["id"], json!("dc-compat"));
    assert_eq!(doc["protocol_version"], json!(PROTOCOL_VERSION));
    assert_eq!(doc["manifest_digest"], json!(expected_v1_sha));
    assert_eq!(manifest_digest(), expected_v1_sha);
}

#[test]
fn real_dc_compat_verifies_real_companion_binaries_without_stubs() {
    let manifest = read_shared_contracts_manifest();
    let expected_version = manifest["version"]
        .as_str()
        .expect("manifest.json missing version");
    let expected_digest = manifest["digest"]
        .as_str()
        .expect("manifest.json missing digest");
    let require_all = std::env::var("DC_LIVE_REQUIRE_BINARIES").as_deref() == Ok("1");

    let mut targets = Vec::new();
    let devmap = sibling_target_binary("devmap", "DC_LIVE_DEVMAP_BIN");
    let dcstore = sibling_target_binary("dcstore", "DC_LIVE_DCSTORE_BIN");

    if require_all {
        assert!(
            devmap.is_some(),
            "DC_LIVE_REQUIRE_BINARIES=1 but devmap binary not found"
        );
        assert!(
            dcstore.is_some(),
            "DC_LIVE_REQUIRE_BINARIES=1 but dcstore binary not found"
        );
    }

    if let Some(ref p) = devmap {
        targets.push(BinaryTarget {
            name: "devmap".to_string(),
            path: p.display().to_string(),
        });
    }
    if let Some(ref p) = dcstore {
        targets.push(BinaryTarget {
            name: "dcstore".to_string(),
            path: p.display().to_string(),
        });
    }

    if targets.is_empty() {
        return;
    }

    let resp = run_real_dc_compat_check(targets);
    assert!(
        resp.ok,
        "real dc-compat rejected real DevCouncil binaries: {:#?}",
        resp.results
    );
    assert_eq!(resp.manifest_digest, manifest_digest());
    for res in &resp.results {
        assert!(res.ok, "{} failed dc-compat check: {:?}", res.name, res);
        assert_eq!(res.status, CompatStatus::Compatible);
        assert!(
            res.mismatches.is_empty(),
            "{} mismatches: {:?}",
            res.name,
            res.mismatches
        );
        assert!(
            res.missing_fields.is_empty(),
            "{} missing fields: {:?}",
            res.name,
            res.missing_fields
        );
    }

    // Verify real `devmap doctor --json` embeds the synced @bharathvbcr/shared-contracts metadata.
    if let Some(devmap_path) = devmap {
        verify_real_devmap_contract_metadata(&devmap_path, expected_version, expected_digest);
    }
}

fn verify_real_devmap_contract_metadata(
    devmap_path: &Path,
    expected_version: &str,
    expected_digest: &str,
) {
    let out = Command::new(devmap_path)
        .args(["doctor", "--json"])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("run real devmap doctor --json");
    assert!(
        out.status.success(),
        "devmap doctor --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("parse devmap doctor --json");
    assert_eq!(
        doc["contract_package_version"].as_str(),
        Some(expected_version),
        "devmap contract_package_version diverged from packages/shared-contracts/manifest.json"
    );
    assert_eq!(
        doc["contract_manifest_digest"].as_str(),
        Some(expected_digest),
        "devmap contract_manifest_digest diverged from packages/shared-contracts/manifest.json"
    );
}
