//! Contract tests for `dc-compat` covering all 7 companion binaries,
//! stale/mixed-schema rejections, neutral temp dir isolation, bounded timeouts,
//! and embedded manifest parity with compiled crate constants and `v1.json`.

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;

use dc_compat::{manifest_digest, ManifestSchemas, EMBEDDED_MANIFEST_JSON, PROTOCOL_VERSION};
#[cfg(unix)]
use dc_compat::{BinaryTarget, CheckRequest, CheckResponse, CompatStatus};
use serde_json::{json, Value};

fn dc_compat_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dc-compat"))
}

/// A companion binary stood in for by a shell script.
#[cfg(unix)]
fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    // A child writes the file. Were it open for writing here, a process another
    // test starts at that moment would inherit the descriptor, and running the
    // stub would fail with "text file busy" until that process execs.
    let written = Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
            "sh",
        ])
        .arg(format!("#!/bin/sh\n{body}\n"))
        .arg(&path)
        .status()
        .expect("start the stub's writer");
    assert!(written.success(), "the stub was not written");
    path
}

#[cfg(unix)]
fn run_cli_check(req: &CheckRequest) -> CheckResponse {
    let mut child = Command::new(dc_compat_bin())
        .arg("check")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dc-compat");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        let payload = serde_json::to_string(req).expect("serialize request");
        stdin.write_all(payload.as_bytes()).expect("write stdin");
    }
    let output = child.wait_with_output().expect("wait dc-compat");
    assert!(
        output.status.success(),
        "dc-compat check exited {:?}, stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse CheckResponse")
}

#[test]
fn embedded_manifest_matches_v1_json_and_compiled_crate_constants() {
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("protocols")
        .join("schema-versions")
        .join("v1.json");
    let on_disk = std::fs::read_to_string(&manifest_path).expect("read v1.json");
    assert_eq!(EMBEDDED_MANIFEST_JSON, on_disk);

    let schemas = ManifestSchemas::embedded().expect("parse embedded manifest");
    assert_eq!(
        schemas.devmap_store_current,
        i64::from(devmap_store::schema::CURRENT_SCHEMA_VERSION)
    );
    assert_eq!(
        schemas.devmap_store_min_reader,
        i64::from(devmap_store::schema::MIN_READER_SCHEMA_VERSION)
    );
    assert_eq!(
        schemas.devmap_code_graph,
        i64::from(devmap_query::code_graph::CODE_GRAPH_SCHEMA_VERSION)
    );
    assert_eq!(
        schemas.devmap_csr_graph,
        i64::from(devmap_store::csr::DC_GRAPH_VERSION)
    );
    assert_eq!(
        schemas.devmap_extraction,
        devmap_extract::cache::EXTRACTION_SCHEMA_VERSION
    );
    assert_eq!(
        schemas.devmap_resolution_reuse_epoch,
        devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH
    );
    assert_eq!(
        schemas.devmap_stack_lease_format,
        i64::from(devmap_query::stacked::STACK_FORMAT_VERSION)
    );
    assert_eq!(
        schemas.devmap_host_contract,
        i64::from(devmap_query::contract::HOST_CONTRACT_VERSION)
    );
    assert_eq!(schemas.dc_store_schema, i64::from(dc_store::SCHEMA_VERSION));
    assert_eq!(
        schemas.dc_store_workbench,
        dc_store::workbench::WORKBENCH_SCHEMA
    );
    assert_eq!(
        schemas.dc_verify_schema,
        i64::from(dc_verify::SCHEMA_VERSION)
    );
    assert_eq!(
        schemas.dc_verify_evidence_schema,
        i64::from(dc_evidence::SCHEMA_VERSION)
    );
    assert_eq!(schemas.dc_grep_schema, i64::from(dc_grep::SCHEMA_VERSION));
}

#[test]
fn version_flag_emits_protocol_version_and_manifest_digest() {
    for flag in ["--version", "-V", "-v", "version"] {
        let out = Command::new(dc_compat_bin())
            .arg(flag)
            .output()
            .expect("run dc-compat --version");
        assert!(out.status.success());
        let doc: Value = serde_json::from_slice(&out.stdout).expect("json");
        assert_eq!(doc["ok"], json!(true));
        assert_eq!(doc["id"], json!("dc-compat"));
        assert_eq!(doc["protocol_version"], json!(PROTOCOL_VERSION));
        assert_eq!(doc["manifest_digest"], json!(manifest_digest()));
    }
}

#[cfg(unix)]
#[test]
fn accepts_all_seven_compatible_companion_binaries() {
    let dir = std::env::temp_dir().join(format!("dc-compat-ok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let m = ManifestSchemas::embedded().unwrap();

    let devmap = write_stub(
        &dir,
        "devmap",
        &format!(
            "printf '%s\\n' '{{\"version\":\"0.2.5\",\"expected_schema_version\":{},\"code_graph_schema_version\":{},\"csr_graph_version\":{},\"extraction_schema_version\":\"{}\",\"resolution_reuse_epoch\":\"{}\",\"host_contract_version\":{}}}'",
            m.devmap_store_current,
            m.devmap_code_graph,
            m.devmap_csr_graph,
            m.devmap_extraction,
            m.devmap_resolution_reuse_epoch,
            m.devmap_host_contract,
        ),
    );
    let dcstore = write_stub(
        &dir,
        "dcstore",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"dcstore\",\"component\":\"dc-store\",\"version\":\"0.2.5\",\"schema_version\":{},\"workbench_schema\":{}}}'",
            m.dc_store_schema, m.dc_store_workbench,
        ),
    );
    let dcverify = write_stub(
        &dir,
        "dcverify",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"dcverify\",\"component\":\"dc-verify\",\"version\":\"0.2.5\",\"verifier\":\"dc-verify\",\"schema_version\":{},\"evidence_schema_versions\":[{}]}}'",
            m.dc_verify_schema, m.dc_verify_evidence_schema,
        ),
    );
    let dcgrep = write_stub(
        &dir,
        "dcgrep",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"dcgrep\",\"component\":\"dc-grep\",\"version\":\"0.2.5\",\"searcher\":\"dc-grep\",\"schema_version\":{},\"capabilities\":{{\"fixed_strings\":true,\"include_hidden\":true,\"preserve_whitespace\":true,\"include_oversized\":true,\"include_symlinks\":true,\"precompose_unicode\":true,\"include_devcouncil\":true,\"ignore_dot_ignore\":true,\"include_git_tracked\":true}}}}'",
            m.dc_grep_schema,
        ),
    );
    let devcouncil = write_stub(
        &dir,
        "devcouncil",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"host\",\"component\":\"devcouncil\",\"version\":\"0.2.5\",\"protocol_version\":{}}}'",
            m.devcouncil_protocol,
        ),
    );
    let broker = write_stub(
        &dir,
        "manvi-desktop",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"manvi-desktop\",\"component\":\"manvi-desktop\",\"version\":\"0.1.0\",\"protocol_version\":{}}}'",
            m.manvi_desktop_protocol,
        ),
    );
    let bank = write_stub(
        &dir,
        "bank",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"bank\",\"component\":\"jarvis-bank\",\"version\":\"0.1.0\",\"schema_version\":{}}}'",
            m.jarvis_bank_schema,
        ),
    );

    let req = CheckRequest {
        protocol_version: PROTOCOL_VERSION,
        timeout_ms: Some(5000),
        binaries: vec![
            BinaryTarget {
                name: "devmap".into(),
                path: devmap.display().to_string(),
            },
            BinaryTarget {
                name: "dcstore".into(),
                path: dcstore.display().to_string(),
            },
            BinaryTarget {
                name: "dcverify".into(),
                path: dcverify.display().to_string(),
            },
            BinaryTarget {
                name: "dcgrep".into(),
                path: dcgrep.display().to_string(),
            },
            BinaryTarget {
                name: "devcouncil".into(),
                path: devcouncil.display().to_string(),
            },
            BinaryTarget {
                name: "manvi-desktop".into(),
                path: broker.display().to_string(),
            },
            BinaryTarget {
                name: "bank".into(),
                path: bank.display().to_string(),
            },
        ],
    };

    let resp = run_cli_check(&req);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(resp.ok, "expected all 7 compatible: {resp:?}");
    assert_eq!(resp.manifest_digest, manifest_digest());
    assert_eq!(resp.results.len(), 7);
    for r in &resp.results {
        assert!(r.ok, "binary {} failed: {r:?}", r.name);
        assert_eq!(r.status, CompatStatus::Compatible);
    }
}

#[cfg(unix)]
#[test]
fn rejects_stale_and_mixed_schema_binaries_across_all_seven_companions() {
    let dir = std::env::temp_dir().join(format!("dc-compat-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let m = ManifestSchemas::embedded().unwrap();

    // Mixed-schema devmap: store matches (45), but csr_graph_version is stale (1) and resolution_reuse_epoch is missing.
    let devmap = write_stub(
        &dir,
        "devmap",
        &format!(
            "printf '%s\\n' '{{\"version\":\"0.2.4\",\"expected_schema_version\":{},\"code_graph_schema_version\":{},\"csr_graph_version\":1,\"extraction_schema_version\":\"{}\",\"host_contract_version\":{}}}'",
            m.devmap_store_current,
            m.devmap_code_graph,
            m.devmap_extraction,
            m.devmap_host_contract,
        ),
    );
    // Mixed-schema dcstore: workbench_schema matches (20), but schema_version is stale (10).
    let dcstore = write_stub(
        &dir,
        "dcstore",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"dcstore\",\"component\":\"dc-store\",\"version\":\"0.2.4\",\"schema_version\":10,\"workbench_schema\":{}}}'",
            m.dc_store_workbench,
        ),
    );
    // Mixed-schema dcverify: schema_version matches (2), but evidence_schema_versions is stale ([0]).
    let dcverify = write_stub(
        &dir,
        "dcverify",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"dcverify\",\"component\":\"dc-verify\",\"version\":\"0.2.4\",\"verifier\":\"dc-verify\",\"schema_version\":{},\"evidence_schema_versions\":[0]}}'",
            m.dc_verify_schema,
        ),
    );
    // Mixed-schema dcgrep: schema_version matches (1), but include_git_tracked capability is false.
    let dcgrep = write_stub(
        &dir,
        "dcgrep",
        &format!(
            "printf '%s\\n' '{{\"ok\":true,\"id\":\"dcgrep\",\"component\":\"dc-grep\",\"version\":\"0.2.4\",\"searcher\":\"dc-grep\",\"schema_version\":{},\"capabilities\":{{\"fixed_strings\":true,\"include_hidden\":true,\"preserve_whitespace\":true,\"include_oversized\":true,\"include_symlinks\":true,\"precompose_unicode\":true,\"include_devcouncil\":true,\"ignore_dot_ignore\":true,\"include_git_tracked\":false}}}}'",
            m.dc_grep_schema,
        ),
    );
    // Stale devcouncil: protocol_version missing.
    let devcouncil = write_stub(
        &dir,
        "devcouncil",
        "printf '%s\\n' '{\"ok\":true,\"id\":\"host\",\"component\":\"devcouncil\",\"version\":\"0.2.4\"}'",
    );
    // Stale manvi-desktop: protocol_version 0.
    let broker = write_stub(
        &dir,
        "manvi-desktop",
        "printf '%s\\n' '{\"ok\":true,\"id\":\"manvi-desktop\",\"component\":\"manvi-desktop\",\"version\":\"0.0.9\",\"protocol_version\":0}'",
    );
    // Stale bank: schema_version 0.
    let bank = write_stub(
        &dir,
        "bank",
        "printf '%s\\n' '{\"ok\":true,\"id\":\"bank\",\"component\":\"jarvis-bank\",\"version\":\"0.0.9\",\"schema_version\":0}'",
    );

    let req = CheckRequest {
        protocol_version: PROTOCOL_VERSION,
        timeout_ms: Some(5000),
        binaries: vec![
            BinaryTarget {
                name: "devmap".into(),
                path: devmap.display().to_string(),
            },
            BinaryTarget {
                name: "dcstore".into(),
                path: dcstore.display().to_string(),
            },
            BinaryTarget {
                name: "dcverify".into(),
                path: dcverify.display().to_string(),
            },
            BinaryTarget {
                name: "dcgrep".into(),
                path: dcgrep.display().to_string(),
            },
            BinaryTarget {
                name: "devcouncil".into(),
                path: devcouncil.display().to_string(),
            },
            BinaryTarget {
                name: "manvi-desktop".into(),
                path: broker.display().to_string(),
            },
            BinaryTarget {
                name: "bank".into(),
                path: bank.display().to_string(),
            },
        ],
    };

    let resp = run_cli_check(&req);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!resp.ok);
    for r in &resp.results {
        assert!(!r.ok, "expected {} to be rejected: {r:?}", r.name);
        assert!(
            !r.remediation.is_empty(),
            "expected remediation for {}",
            r.name
        );
    }
    assert_eq!(resp.results[0].status, CompatStatus::MixedSchema);
    assert!(resp.results[0]
        .missing_fields
        .iter()
        .any(|f| f == "resolution_reuse_epoch"));
    assert_eq!(resp.results[1].status, CompatStatus::MixedSchema);
    assert_eq!(resp.results[2].status, CompatStatus::MixedSchema);
    assert_eq!(resp.results[3].status, CompatStatus::MixedSchema);
    assert_eq!(resp.results[4].status, CompatStatus::MissingFields);
    assert_eq!(resp.results[5].status, CompatStatus::Stale);
    assert_eq!(resp.results[6].status, CompatStatus::Stale);
}

#[cfg(unix)]
#[test]
fn probes_run_in_neutral_temp_dir_and_enforce_bounded_timeout() {
    let dir = std::env::temp_dir().join(format!("dc-compat-iso-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let marker = dir.join("pwd.txt");

    let cwd_probe = write_stub(
        &dir,
        "bank-cwd",
        &format!(
            "pwd > '{}'\nprintf '%s\\n' '{{\"ok\":true,\"id\":\"bank\",\"component\":\"jarvis-bank\",\"version\":\"0.1.0\",\"schema_version\":1}}'",
            marker.display()
        ),
    );
    let sleeper = write_stub(&dir, "bank-hang", "sleep 30");

    // Long enough for a loaded machine to start the first stub.
    let req = CheckRequest {
        protocol_version: PROTOCOL_VERSION,
        timeout_ms: Some(3_000),
        binaries: vec![
            BinaryTarget {
                name: "bank".into(),
                path: cwd_probe.display().to_string(),
            },
            BinaryTarget {
                name: "bank".into(),
                path: sleeper.display().to_string(),
            },
        ],
    };

    let resp = run_cli_check(&req);
    let probed_cwd = std::fs::read_to_string(&marker).expect("read cwd marker");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(resp.results[0].ok);
    assert!(
        probed_cwd.contains("dc-compat-probe-"),
        "expected neutral temp dir, got: {probed_cwd}"
    );
    assert!(!resp.results[1].ok);
    assert_eq!(resp.results[1].status, CompatStatus::Unavailable);
    assert!(
        resp.results[1].detail.contains("timed out"),
        "expected timeout detail, got: {}",
        resp.results[1].detail
    );
}

#[cfg(unix)]
#[test]
fn golden_vectors_match_canonical_dc_compat_verdicts() {
    #[derive(serde::Deserialize)]
    struct GoldenFile {
        vectors: Vec<GoldenVector>,
    }
    #[derive(serde::Deserialize)]
    struct GoldenVector {
        id: String,
        binary: String,
        exit_code: i32,
        stdout: String,
        stderr: String,
        expect_ok: bool,
        expect_status: String,
        expect_mismatch_fields: Vec<String>,
        expect_missing_fields: Vec<String>,
    }

    let vectors_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("protocols")
        .join("schema-versions")
        .join("compat-golden-vectors.json");
    let raw = std::fs::read_to_string(&vectors_path).expect("read compat-golden-vectors.json");
    let golden: GoldenFile = serde_json::from_str(&raw).expect("parse compat-golden-vectors.json");
    assert!(
        !golden.vectors.is_empty(),
        "golden vectors must not be empty"
    );

    let dir = std::env::temp_dir().join(format!("dc-compat-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    for v in &golden.vectors {
        let out_file = dir.join(format!("{}.stdout", v.id));
        let err_file = dir.join(format!("{}.stderr", v.id));
        std::fs::write(&out_file, &v.stdout).expect("write stdout fixture");
        std::fs::write(&err_file, &v.stderr).expect("write stderr fixture");
        let stub = write_stub(
            &dir,
            &v.id,
            &format!(
                "cat '{}'\ncat '{}' >&2\nexit {}",
                out_file.display(),
                err_file.display(),
                v.exit_code
            ),
        );
        let req = CheckRequest {
            protocol_version: PROTOCOL_VERSION,
            timeout_ms: Some(5000),
            binaries: vec![BinaryTarget {
                name: v.binary.clone(),
                path: stub.display().to_string(),
            }],
        };
        let resp = dc_compat::run_check(&req).expect("run_check");
        assert_eq!(resp.results.len(), 1);
        let res = &resp.results[0];
        assert_eq!(res.ok, v.expect_ok, "vector {}: {res:?}", v.id);
        let status_str = serde_json::to_value(res.status)
            .expect("serialize status")
            .as_str()
            .expect("status str")
            .to_string();
        assert_eq!(status_str, v.expect_status, "vector {}: {res:?}", v.id);

        let mut got_mismatches: Vec<String> =
            res.mismatches.iter().map(|m| m.field.clone()).collect();
        got_mismatches.sort();
        let mut want_mismatches = v.expect_mismatch_fields.clone();
        want_mismatches.sort();
        assert_eq!(got_mismatches, want_mismatches, "vector {}: {res:?}", v.id);

        let mut got_missing = res.missing_fields.clone();
        got_missing.sort();
        let mut want_missing = v.expect_missing_fields.clone();
        want_missing.sort();
        assert_eq!(got_missing, want_missing, "vector {}: {res:?}", v.id);
    }

    let _ = std::fs::remove_dir_all(&dir);
}
