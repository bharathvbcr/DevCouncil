//! Integration tests for `dc-parity`: manifest verification, live binary probes,
//! fake binaries, vendor-check mismatches on store/extract/lease, and absent
//! checkout handling.

use std::path::PathBuf;
use std::process::Command;

use dc_parity::owner::{OwnerSchemas, verify_manifest};
#[cfg(unix)]
use dc_parity::probes::devmap_row;
use dc_parity::probes::parse_version_token;
use dc_parity::{Options, Verdict, run_parity, vendored_crates_row};
#[cfg(unix)]
use dc_parity::{run_vendor_check, summarize};

fn devcouncil_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn compiled_owner_matches_protocols_manifest() {
    let owner = OwnerSchemas::compiled();
    let row = verify_manifest(Some(&devcouncil_root()), &owner);
    assert_eq!(
        row.verdict,
        Verdict::Match,
        "manifest must match compiled crate constants: {}",
        row.detail
    );
    assert!(row.detail.contains("all 16 constants match"));
}

#[test]
fn manifest_absent_when_root_missing() {
    let owner = OwnerSchemas::compiled();
    let row = verify_manifest(None, &owner);
    assert_eq!(row.verdict, Verdict::Absent);
    let missing = PathBuf::from("/nonexistent/devcouncil-root-parity-test");
    let row2 = verify_manifest(Some(&missing), &owner);
    assert_eq!(row2.verdict, Verdict::Absent);
}

#[test]
fn version_token_parser_matches_and_rejects_edge_cases() {
    let line = "devmap 0.2.5 (store schema 30, code graph schema 2, extract schema 109, stack lease format 2, resolution reuse epoch 9, build abc)";
    assert_eq!(parse_version_token(line, "store schema"), Some(30));
    assert_eq!(parse_version_token(line, "extract schema"), Some(109));
    assert_eq!(parse_version_token(line, "stack lease format"), Some(2));
    assert_eq!(
        parse_version_token("/tmp/extract schema 102/bin", "extract schema"),
        None
    );
    assert_eq!(
        parse_version_token("stack lease format 2a", "stack lease format"),
        None
    );
    assert_eq!(
        parse_version_token("extract schema 100, extract schema 102", "extract schema"),
        None
    );
    assert_eq!(
        parse_version_token("extract schema 102, extract schema 102", "extract schema"),
        Some(102)
    );
}

#[test]
fn cli_json_output_and_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_dc-parity");
    let out = Command::new(bin)
        .args(["--json", "--devcouncil"])
        .arg(devcouncil_root())
        .args([
            "--waylode",
            "/nonexistent/waylode",
            "--manvi",
            "/nonexistent/manvi",
            "--jarvis",
            "/nonexistent/jarvis",
            "--app",
            "/nonexistent/Waylode.app",
        ])
        .env("PATH", "")
        .output()
        .expect("dc-parity must run");
    assert!(
        out.status.success(),
        "expected exit 0, got {:?}; stdout: {}; stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["ok"], true);
    let rows = parsed["rows"].as_array().expect("rows must be an array");
    let manifest_row = rows
        .iter()
        .find(|r| r["reader"] == "DevCouncil protocols/schema-versions/v1.json")
        .expect("manifest row must exist");
    assert_eq!(manifest_row["verdict"], "match");
    // Missing binaries and sibling checkouts must report absent, never match
    let devmap_row = rows
        .iter()
        .find(|r| r["reader"] == "devmap (PATH)")
        .expect("devmap row must exist");
    assert_eq!(devmap_row["verdict"], "absent");

    // Unknown flag exits 2
    let bad = Command::new(bin).arg("--unknown-flag").output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
}

#[cfg(unix)]
#[test]
fn live_probes_with_fake_binaries_and_vendor_check_mismatches() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = std::env::temp_dir().join(format!("dc-parity-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let owner = OwnerSchemas::compiled();

    let make_script = |name: &str, body: &str| -> PathBuf {
        let p = tmp.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };

    let fake_devmap = make_script(
        "devmap",
        &format!(
            "if [ \"$1\" = \"doctor\" ]; then\n  echo '{{\"expected_schema_version\":{},\"code_graph_schema_version\":{},\"host_contract_version\":{},\"csr_graph_version\":{},\"resolution_reuse_epoch\":\"{}\",\"version\":\"0.2.5\"}}'\n  exit 0\nfi\nif [ \"$1\" = \"--version\" ]; then\n  echo 'devmap 0.2.5 (store schema {}, extract schema {}, stack lease format {}, resolution reuse epoch {})'\n  exit 0\nfi\nexit 1",
            owner.store,
            owner.code_graph,
            owner.host_contract,
            owner.csr_graph,
            owner.resolution_reuse_epoch,
            owner.store,
            owner.extract,
            owner.lease,
            owner.resolution_reuse_epoch
        ),
    );
    let fake_dcstore = make_script(
        "dcstore",
        &format!(
            "echo '{{\"ok\":true,\"id\":\"dcstore\",\"component\":\"dc-store\",\"version\":\"0.2.5\",\"schema_version\":{},\"workbench_schema\":{}}}'",
            owner.dc_store, owner.workbench
        ),
    );
    let fake_dcverify = make_script(
        "dcverify",
        &format!(
            "echo '{{\"ok\":true,\"id\":\"dcverify\",\"component\":\"dc-verify\",\"version\":\"0.2.5\",\"schema_version\":{}}}'",
            owner.dc_verify
        ),
    );
    let fake_dcgrep = make_script(
        "dcgrep",
        &format!(
            "echo '{{\"ok\":true,\"id\":\"dcgrep\",\"component\":\"dc-grep\",\"version\":\"0.2.5\",\"schema_version\":{},\"cache_schema\":{}}}'",
            owner.dc_grep, owner.dc_grep_cache
        ),
    );
    let fake_mcp = make_script(
        "waylode-mcp",
        &format!(
            "while IFS= read -r line; do\n  case \"$line\" in\n    *initialize*) echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"serverInfo\":{{\"version\":\"0.2.5\"}}}}}}' ;;\n    *resources/read*) echo '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"contents\":[{{\"uri\":\"waylode://server/manifest\",\"mimeType\":\"application/json\",\"text\":\"{{\\\"storeSchemaVersion\\\":{},\\\"dcStoreSchemaVersion\\\":{},\\\"workbenchSchemaVersion\\\":{},\\\"extractionSchemaVersion\\\":{},\\\"stackLeaseFormatVersion\\\":{},\\\"csrGraphVersion\\\":{},\\\"resolutionReuseEpoch\\\":{}}}\"}}]}}}}' ;;\n  esac\ndone",
            owner.store,
            owner.dc_store,
            owner.workbench,
            owner.extract,
            owner.lease,
            owner.csr_graph,
            owner.resolution_reuse_epoch
        ),
    );

    let opts = Options {
        devcouncil: Some(devcouncil_root()),
        waylode: Some(tmp.join("absent-waylode")),
        manvi: Some(tmp.join("absent-manvi")),
        jarvis: Some(tmp.join("absent-jarvis")),
        app: tmp.join("absent.app"),
        devmap_bin: Some(fake_devmap.clone()),
        dcstore_bin: Some(fake_dcstore),
        dcverify_bin: Some(fake_dcverify),
        dcgrep_bin: Some(fake_dcgrep),
        waylode_mcp_bin: Some(fake_mcp),
        ..Default::default()
    };

    let mut report = run_parity(&opts);
    // No option names the legacy server: it is looked up on PATH, so this row
    // describes the machine running the test.
    report
        .rows
        .retain(|row| !row.reader.starts_with("gitpulse-mcp (PATH"));
    let (ok, _) = summarize(&report.rows);
    assert!(ok, "expected parity ok, got: {:?}", report.rows);
    for expected_reader in [
        "DevCouncil protocols/schema-versions/v1.json",
        "devmap (PATH)",
        "dcstore (PATH)",
        "dcverify (PATH)",
        "dcgrep (PATH)",
        "waylode-mcp (PATH)",
    ] {
        let row = report
            .rows
            .iter()
            .find(|r| r.reader == expected_reader)
            .unwrap_or_else(|| panic!("missing row for {expected_reader}"));
        assert_eq!(
            row.verdict,
            Verdict::Match,
            "{expected_reader}: {}",
            row.detail
        );
    }

    // Create a fake vendored tree to test --vendor-check on store, extract, and lease mismatches
    let fake_waylode = tmp.join("waylode");
    let vendored = fake_waylode.join("src-tauri").join("vendored");
    std::fs::create_dir_all(vendored.join("devmap-store/src")).unwrap();
    std::fs::create_dir_all(vendored.join("devmap-extract/src")).unwrap();
    std::fs::create_dir_all(vendored.join("devmap-query/src")).unwrap();
    std::fs::write(
        vendored.join("devmap-store/src/schema.rs"),
        format!("pub const CURRENT_SCHEMA_VERSION: i32 = {};\n", owner.store),
    )
    .unwrap();
    std::fs::write(
        vendored.join("devmap-extract/src/cache.rs"),
        format!(
            "pub const EXTRACTION_SCHEMA_VERSION: &str = \"{}\";\n",
            owner.extract
        ),
    )
    .unwrap();
    std::fs::write(
        vendored.join("devmap-query/src/stacked.rs"),
        format!("pub const STACK_FORMAT_VERSION: u32 = {};\n", owner.lease),
    )
    .unwrap();

    // Exact match passes
    let (v_ok, code_ok) = run_vendor_check(
        &Options {
            waylode: Some(fake_waylode.clone()),
            devmap_bin: Some(fake_devmap),
            ..Default::default()
        },
        false,
    );
    assert!(v_ok.ok);
    assert_eq!(code_ok, 0);

    // Extract mismatch fails
    let bad_extract = make_script(
        "devmap-bad-extract",
        &format!(
            "if [ \"$1\" = \"--version\" ]; then echo 'devmap 0.2.5 (store schema {}, extract schema {}, stack lease format {})'; exit 0; fi; exit 1",
            owner.store,
            owner.extract + 1,
            owner.lease
        ),
    );
    let (v_ext, code_ext) = run_vendor_check(
        &Options {
            waylode: Some(fake_waylode.clone()),
            devmap_bin: Some(bad_extract),
            ..Default::default()
        },
        false,
    );
    assert!(!v_ext.ok);
    assert_eq!(code_ext, 1);

    // Lease mismatch fails
    let bad_lease = make_script(
        "devmap-bad-lease",
        &format!(
            "if [ \"$1\" = \"--version\" ]; then echo 'devmap 0.2.5 (store schema {}, extract schema {}, stack lease format {})'; exit 0; fi; exit 1",
            owner.store,
            owner.extract,
            owner.lease + 1
        ),
    );
    let (v_lease, code_lease) = run_vendor_check(
        &Options {
            waylode: Some(fake_waylode),
            devmap_bin: Some(bad_lease),
            ..Default::default()
        },
        false,
    );
    assert!(!v_lease.ok);
    assert_eq!(code_lease, 1);

    let (ok, summary) = summarize(&report.rows);
    assert!(ok);
    assert!(summary.starts_with("OK:"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn manifest_rejects_missing_or_mismatched_host_contract_version() {
    let owner = OwnerSchemas::compiled();
    let tmp = std::env::temp_dir().join(format!(
        "dc-parity-manifest-host-contract-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let manifest_dir = tmp.join("protocols").join("schema-versions");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    let manifest_path = manifest_dir.join("v1.json");

    let real_text = std::fs::read_to_string(
        devcouncil_root()
            .join("protocols")
            .join("schema-versions")
            .join("v1.json"),
    )
    .unwrap();
    let mut doc: serde_json::Value = serde_json::from_str(&real_text).unwrap();

    // Missing host_contract_version -> Unverifiable
    doc["devmap_formats"]
        .as_object_mut()
        .unwrap()
        .remove("host_contract_version");
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    let missing_row = verify_manifest(Some(&tmp), &owner);
    assert_eq!(
        missing_row.verdict,
        Verdict::Unverifiable,
        "missing host_contract_version must be unverifiable: {}",
        missing_row.detail
    );
    assert!(
        missing_row
            .detail
            .contains("devmap_formats.host_contract_version"),
        "detail must name missing key: {}",
        missing_row.detail
    );

    // Mismatched host_contract_version -> Stale
    doc["devmap_formats"]["host_contract_version"] = serde_json::json!(owner.host_contract + 1);
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    let stale_row = verify_manifest(Some(&tmp), &owner);
    assert_eq!(
        stale_row.verdict,
        Verdict::Stale,
        "mismatched host_contract_version must be stale: {}",
        stale_row.detail
    );
    assert!(
        stale_row
            .detail
            .contains("devmap_formats.host_contract_version"),
        "detail must name mismatched key: {}",
        stale_row.detail
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn manifest_rejects_missing_or_mismatched_csr_graph_version() {
    let owner = OwnerSchemas::compiled();
    let tmp = std::env::temp_dir().join(format!(
        "dc-parity-manifest-csr-graph-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let manifest_dir = tmp.join("protocols").join("schema-versions");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    let manifest_path = manifest_dir.join("v1.json");
    let real_text = std::fs::read_to_string(
        devcouncil_root()
            .join("protocols")
            .join("schema-versions")
            .join("v1.json"),
    )
    .unwrap();
    let mut doc: serde_json::Value = serde_json::from_str(&real_text).unwrap();
    assert_eq!(
        doc["devmap_formats"]["csr_graph_version"].as_i64(),
        Some(owner.csr_graph),
        "the real manifest pins the compiled CSR graph version"
    );

    doc["devmap_formats"]
        .as_object_mut()
        .unwrap()
        .remove("csr_graph_version");
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    let missing_row = verify_manifest(Some(&tmp), &owner);
    assert_eq!(
        missing_row.verdict,
        Verdict::Unverifiable,
        "{}",
        missing_row.detail
    );
    assert!(
        missing_row
            .detail
            .contains("devmap_formats.csr_graph_version"),
        "{}",
        missing_row.detail
    );

    doc["devmap_formats"]["csr_graph_version"] = serde_json::json!(owner.csr_graph - 1);
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    let stale_row = verify_manifest(Some(&tmp), &owner);
    assert_eq!(stale_row.verdict, Verdict::Stale, "{}", stale_row.detail);
    assert!(
        stale_row
            .detail
            .contains("devmap_formats.csr_graph_version"),
        "{}",
        stale_row.detail
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn devmap_probe_rejects_missing_or_mismatched_host_contract_version() {
    use std::os::unix::fs::PermissionsExt;

    let owner = OwnerSchemas::compiled();
    let tmp = std::env::temp_dir().join(format!(
        "dc-parity-devmap-host-contract-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let make_script = |name: &str, body: &str| -> PathBuf {
        let p = tmp.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };

    // 1. doctor --json reports wrong host_contract_version -> Stale
    let stale_doctor = make_script(
        "devmap-stale-doctor",
        &format!(
            "if [ \"$1\" = \"doctor\" ]; then\n  echo '{{\"expected_schema_version\":{},\"code_graph_schema_version\":{},\"host_contract_version\":{},\"version\":\"0.2.5\"}}'\n  exit 0\nfi\nif [ \"$1\" = \"--version\" ]; then\n  echo 'devmap 0.2.5 (store schema {}, extract schema {}, stack lease format {})'\n  exit 0\nfi\nexit 1",
            owner.store,
            owner.code_graph,
            owner.host_contract + 1,
            owner.store,
            owner.extract,
            owner.lease
        ),
    );
    let row = devmap_row(Some(&stale_doctor), None, &owner);
    assert_eq!(row.verdict, Verdict::Stale, "{}", row.detail);
    assert!(row.detail.contains("host contract"), "{}", row.detail);

    // 2. doctor --json omits host_contract_version and status fails -> Unverifiable
    let missing_hc = make_script(
        "devmap-missing-hc",
        &format!(
            "if [ \"$1\" = \"doctor\" ]; then\n  echo '{{\"expected_schema_version\":{},\"code_graph_schema_version\":{},\"version\":\"0.2.5\"}}'\n  exit 0\nfi\nif [ \"$1\" = \"--version\" ]; then\n  echo 'devmap 0.2.5 (store schema {}, extract schema {}, stack lease format {})'\n  exit 0\nfi\nexit 1",
            owner.store, owner.code_graph, owner.store, owner.extract, owner.lease
        ),
    );
    let row = devmap_row(Some(&missing_hc), None, &owner);
    assert_eq!(row.verdict, Verdict::Unverifiable, "{}", row.detail);
    assert!(row.detail.contains("host contract"), "{}", row.detail);

    // 3. doctor fails; status --json fallback reports wrong host_contract_version -> Stale
    let stale_status = make_script(
        "devmap-stale-status",
        &format!(
            "if [ \"$1\" = \"--version\" ]; then\n  echo 'devmap 0.2.5 (store schema {}, extract schema {}, stack lease format {})'\n  exit 0\nfi\nif [ \"$1\" = \"status\" ]; then\n  echo '{{\"expected_schema_version\":{},\"host_contract_version\":{}}}'\n  exit 0\nfi\nexit 1",
            owner.store,
            owner.extract,
            owner.lease,
            owner.store,
            owner.host_contract + 1
        ),
    );
    let row = devmap_row(Some(&stale_status), None, &owner);
    assert_eq!(row.verdict, Verdict::Stale, "{}", row.detail);
    assert!(row.detail.contains("host contract"), "{}", row.detail);

    // 4. doctor fails; status --json fallback reports matching host_contract_version -> Match
    let ok_status = make_script(
        "devmap-ok-status",
        &format!(
            "if [ \"$1\" = \"--version\" ]; then\n  echo 'devmap 0.2.5 (store schema {}, extract schema {}, stack lease format {}, csr graph {}, resolution reuse epoch {})'\n  exit 0\nfi\nif [ \"$1\" = \"status\" ]; then\n  echo '{{\"expected_schema_version\":{},\"host_contract_version\":{}}}'\n  exit 0\nfi\nexit 1",
            owner.store,
            owner.extract,
            owner.lease,
            owner.csr_graph,
            owner.resolution_reuse_epoch,
            owner.store,
            owner.host_contract
        ),
    );
    let row = devmap_row(Some(&ok_status), None, &owner);
    assert_eq!(row.verdict, Verdict::Match, "{}", row.detail);

    let _ = std::fs::remove_dir_all(&tmp);
}

/// Linux refuses to run a file another process still has open for writing. An
/// installer finishing its copy, or a fork that inherited the handle, clears in
/// milliseconds, so the probe waits instead of calling the reader unverifiable.
#[cfg(target_os = "linux")]
#[test]
fn a_probe_waits_out_a_binary_that_is_still_open_for_writing() {
    use std::os::unix::fs::PermissionsExt;
    let owner = OwnerSchemas::compiled();
    let tmp = std::env::temp_dir().join(format!("dc-parity-busy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let bin = tmp.join("dcstore");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\necho '{{\"schema_version\":{},\"workbench_schema\":{}}}'\n",
            owner.dc_store, owner.workbench
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let writer = std::fs::OpenOptions::new().append(true).open(&bin).unwrap();
    let refused = std::process::Command::new(&bin).output();
    assert_eq!(
        refused.expect_err("the open handle must block it").kind(),
        std::io::ErrorKind::ExecutableFileBusy
    );
    let closer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(25));
        drop(writer);
    });
    let row = dc_parity::probes::dcstore_row(Some(&bin), &owner);
    closer.join().unwrap();
    assert_eq!(row.verdict, Verdict::Match, "{}", row.detail);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn pin_checks_detect_drift_across_all_newly_added_constants_and_vendored_host_contract() {
    let owner = OwnerSchemas::compiled();
    let tmp = std::env::temp_dir().join(format!("dc-parity-pin-drift-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let fake_dc = tmp.join("DevCouncil");
    let fake_manvi = tmp.join("Manvi");
    std::fs::create_dir_all(fake_dc.join("protocols/schema-versions")).unwrap();
    std::fs::create_dir_all(fake_manvi.join("scripts")).unwrap();

    // Copy real v1.json so manifest row matches.
    std::fs::copy(
        devcouncil_root().join("protocols/schema-versions/v1.json"),
        fake_dc.join("protocols/schema-versions/v1.json"),
    )
    .unwrap();

    let write_all_constants = |overrides: &[(&str, i64)]| {
        let val = |label: &str, default: i64| -> i64 {
            overrides
                .iter()
                .find(|(k, _)| *k == label)
                .map(|(_, v)| *v)
                .unwrap_or(default)
        };
        let files: Vec<(&str, String)> = vec![
            (
                "rust/devmap-store/src/schema.rs",
                format!(
                    "pub const CURRENT_SCHEMA_VERSION: i32 = {};\npub const MIN_READER_SCHEMA_VERSION: i32 = {};\n",
                    val("devmap store", owner.store),
                    val("devmap min_reader", owner.min_reader_store),
                ),
            ),
            (
                "rust/devmap-extract/src/cache.rs",
                format!(
                    "pub const EXTRACTION_SCHEMA_VERSION: &str = \"{}\";\n",
                    val("devmap-extract", owner.extract),
                ),
            ),
            (
                "rust/devmap-query/src/code_graph.rs",
                format!(
                    "pub const CODE_GRAPH_SCHEMA_VERSION: u32 = {};\n",
                    val("code_graph", owner.code_graph),
                ),
            ),
            (
                "rust/devmap-resolve/src/resolver/resolve_all.rs",
                format!(
                    "pub const RESOLUTION_REUSE_EPOCH: &str = \"{}\";\n",
                    val("resolution_reuse_epoch", owner.resolution_reuse_epoch),
                ),
            ),
            (
                "rust/devmap-query/src/stacked.rs",
                format!(
                    "pub const STACK_FORMAT_VERSION: u32 = {};\n",
                    val("stack lease", owner.lease),
                ),
            ),
            (
                "rust/devmap-query/src/contract.rs",
                format!(
                    "pub const HOST_CONTRACT_VERSION: u32 = {};\n",
                    val("host contract", owner.host_contract),
                ),
            ),
            (
                "rust/devmap-store/src/csr/graph.rs",
                format!(
                    "pub const DC_GRAPH_VERSION: u32 = {};\n",
                    val("csr graph", owner.csr_graph),
                ),
            ),
            (
                "rust/dc-store/src/lib.rs",
                format!(
                    "pub const SCHEMA_VERSION: u32 = {};\n",
                    val("dc-store", owner.dc_store),
                ),
            ),
            (
                "rust/dc-store/src/workbench/mod.rs",
                format!(
                    "pub const WORKBENCH_SCHEMA: i64 = {};\n",
                    val("workbench", owner.workbench),
                ),
            ),
            (
                "rust/dc-verify/src/wire_gen.rs",
                format!(
                    "pub const SCHEMA_VERSION: u32 = {};\n",
                    val("dc-verify", owner.dc_verify),
                ),
            ),
            (
                "rust/dc-evidence/src/lib.rs",
                format!(
                    "pub const SCHEMA_VERSION: u32 = {};\n",
                    val("dc-evidence", owner.dc_evidence),
                ),
            ),
            (
                "rust/dc-grep/src/lib.rs",
                format!(
                    "pub const SCHEMA_VERSION: u32 = {};\n",
                    val("dc-grep", owner.dc_grep),
                ),
            ),
            (
                "rust/dc-grep/src/index.rs",
                format!(
                    "pub const CACHE_SCHEMA: u32 = {};\n",
                    val("dc-grep cache", owner.dc_grep_cache),
                ),
            ),
            (
                "rust/dc-grep/src/lexical/store.rs",
                format!(
                    "pub const SCHEMA: u32 = {};\n",
                    val("dc-grep lexical_store", owner.dc_grep_lexical_store),
                ),
            ),
            (
                "rust/dc-grep/src/lexical/ingest.rs",
                format!(
                    "pub(crate) const ENCODED_SCHEMA: u32 = {};\n",
                    val("dc-grep lexical_encoded", owner.dc_grep_lexical_encoded),
                ),
            ),
        ];
        for (rel, content) in files {
            let full = fake_dc.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, content).unwrap();
        }
    };

    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&fake_dc)
            .env("GIT_AUTHOR_NAME", "dc-parity-test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "dc-parity-test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git must run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    git(&["init", "-q"]);
    write_all_constants(&[]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "baseline matching all 16 constants"]);
    let rev_ok = git(&["rev-parse", "HEAD"]);

    let run_for_rev = |rev: &str| {
        std::fs::write(
            fake_manvi.join("scripts/module-pins.txt"),
            format!("DevCouncil\thttps://example.invalid/DevCouncil.git\t{rev}\n"),
        )
        .unwrap();
        let report = run_parity(&Options {
            devcouncil: Some(fake_dc.clone()),
            waylode: Some(tmp.join("absent-waylode")),
            manvi: Some(fake_manvi.clone()),
            jarvis: Some(tmp.join("absent-jarvis")),
            app: tmp.join("absent.app"),
            devmap_bin: None,
            dcstore_bin: None,
            dcverify_bin: None,
            dcgrep_bin: None,
            waylode_mcp_bin: None,
            ..Default::default()
        });
        report
            .rows
            .into_iter()
            .find(|r| r.reader == "Manvi pin (scripts/module-pins.txt)")
            .expect("Manvi pin row must exist")
    };

    // Baseline commit matches all 16 constants
    let baseline_row = run_for_rev(&rev_ok);
    assert_eq!(
        baseline_row.verdict,
        Verdict::Match,
        "baseline pin must match: {}",
        baseline_row.detail
    );

    // Every newly added PIN_SPECS constant (host_contract + 9 previously unchecked constants)
    // must cause a Stale verdict when it drifts.
    let newly_added = [
        ("host contract", owner.host_contract + 1),
        ("csr graph", owner.csr_graph + 1),
        ("devmap min_reader", owner.min_reader_store + 1),
        ("code_graph", owner.code_graph + 1),
        ("resolution_reuse_epoch", owner.resolution_reuse_epoch + 1),
        ("dc-verify", owner.dc_verify + 1),
        ("dc-evidence", owner.dc_evidence + 1),
        ("dc-grep", owner.dc_grep + 1),
        ("dc-grep cache", owner.dc_grep_cache + 1),
        ("dc-grep lexical_store", owner.dc_grep_lexical_store + 1),
        ("dc-grep lexical_encoded", owner.dc_grep_lexical_encoded + 1),
    ];

    for (label, drifted_val) in newly_added {
        write_all_constants(&[(label, drifted_val)]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", &format!("drift {label}")]);
        let rev_drifted = git(&["rev-parse", "HEAD"]);
        let row = run_for_rev(&rev_drifted);
        assert_eq!(
            row.verdict,
            Verdict::Stale,
            "pin drift on {label} must be Stale, got {:?}: {}",
            row.verdict,
            row.detail
        );
        assert!(
            row.detail.contains(label),
            "pin drift detail for {label} must name it: {}",
            row.detail
        );
    }

    // Waylode vendored crates must also detect HOST_CONTRACT_VERSION drift.
    let fake_waylode = tmp.join("Waylode");
    let vendored = fake_waylode.join("src-tauri").join("vendored");
    let copy_vendored = |rel: &str| {
        let src = fake_dc.join("rust").join(rel);
        let dst = vendored.join(rel);
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::copy(src, dst).unwrap();
    };
    write_all_constants(&[]);
    for rel in [
        "devmap-store/src/schema.rs",
        "dc-store/src/lib.rs",
        "dc-store/src/workbench/mod.rs",
        "devmap-extract/src/cache.rs",
        "devmap-query/src/code_graph.rs",
        "devmap-resolve/src/resolver/resolve_all.rs",
        "devmap-query/src/stacked.rs",
        "devmap-query/src/contract.rs",
        "devmap-store/src/csr/graph.rs",
        "dc-evidence/src/lib.rs",
    ] {
        copy_vendored(rel);
    }
    let ok_vendored = vendored_crates_row(Some(&fake_waylode), &owner);
    assert_eq!(
        ok_vendored.verdict,
        Verdict::Match,
        "{}",
        ok_vendored.detail
    );

    std::fs::write(
        vendored.join("devmap-query/src/contract.rs"),
        format!(
            "pub const HOST_CONTRACT_VERSION: u32 = {};\n",
            owner.host_contract + 1
        ),
    )
    .unwrap();
    let stale_vendored = vendored_crates_row(Some(&fake_waylode), &owner);
    assert_eq!(
        stale_vendored.verdict,
        Verdict::Stale,
        "{}",
        stale_vendored.detail
    );
    assert!(
        stale_vendored.detail.contains("host contract"),
        "{}",
        stale_vendored.detail
    );

    // ...and a vendored CSR reader still on an older graph format.
    copy_vendored("devmap-query/src/contract.rs");
    std::fs::write(
        vendored.join("devmap-store/src/csr/graph.rs"),
        format!(
            "pub const DC_GRAPH_VERSION: u32 = {};\n",
            owner.csr_graph - 1
        ),
    )
    .unwrap();
    let stale_csr = vendored_crates_row(Some(&fake_waylode), &owner);
    assert_eq!(stale_csr.verdict, Verdict::Stale, "{}", stale_csr.detail);
    assert!(
        stale_csr.detail.contains("csr graph"),
        "{}",
        stale_csr.detail
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn manvi_pin_checks_dc_verify_schema_and_flags_stale_pin() {
    let tmp = std::env::temp_dir().join(format!("dc-parity-pin-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let owner = OwnerSchemas::compiled();
    let fake_dc = tmp.join("DevCouncil");
    std::fs::create_dir_all(&fake_dc).unwrap();

    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&fake_dc)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
            .env("GIT_CONFIG_VALUE_0", "false")
            .output()
            .expect("git must run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let write_pin_sources = |dc_verify_version: i64| {
        let files = [
            (
                "rust/devmap-store/src/schema.rs",
                format!(
                    "pub const CURRENT_SCHEMA_VERSION: i32 = {};\npub const MIN_READER_SCHEMA_VERSION: i32 = {};\n",
                    owner.store, owner.min_reader_store
                ),
            ),
            (
                "rust/devmap-query/src/code_graph.rs",
                format!(
                    "pub const CODE_GRAPH_SCHEMA_VERSION: u32 = {};\n",
                    owner.code_graph
                ),
            ),
            (
                "rust/devmap-resolve/src/resolver/resolve_all.rs",
                format!(
                    "pub const RESOLUTION_REUSE_EPOCH: &str = \"{}\";\n",
                    owner.resolution_reuse_epoch
                ),
            ),
            (
                "rust/devmap-query/src/contract.rs",
                format!(
                    "pub const HOST_CONTRACT_VERSION: u32 = {};\n",
                    owner.host_contract
                ),
            ),
            (
                "rust/devmap-store/src/csr/graph.rs",
                format!("pub const DC_GRAPH_VERSION: u32 = {};\n", owner.csr_graph),
            ),
            (
                "rust/dc-evidence/src/lib.rs",
                format!("pub const SCHEMA_VERSION: u32 = {};\n", owner.dc_evidence),
            ),
            (
                "rust/dc-grep/src/lib.rs",
                format!("pub const SCHEMA_VERSION: u32 = {};\n", owner.dc_grep),
            ),
            (
                "rust/dc-grep/src/index.rs",
                format!("pub const CACHE_SCHEMA: u32 = {};\n", owner.dc_grep_cache),
            ),
            (
                "rust/dc-grep/src/lexical/store.rs",
                format!("pub const SCHEMA: u32 = {};\n", owner.dc_grep_lexical_store),
            ),
            (
                "rust/dc-grep/src/lexical/ingest.rs",
                format!(
                    "pub(crate) const ENCODED_SCHEMA: u32 = {};\n",
                    owner.dc_grep_lexical_encoded
                ),
            ),
            (
                "rust/dc-store/src/lib.rs",
                format!("pub const SCHEMA_VERSION: u32 = {};\n", owner.dc_store),
            ),
            (
                "rust/dc-store/src/workbench/mod.rs",
                format!("pub const WORKBENCH_SCHEMA: i64 = {};\n", owner.workbench),
            ),
            (
                "rust/devmap-extract/src/cache.rs",
                format!(
                    "pub const EXTRACTION_SCHEMA_VERSION: &str = \"{}\";\n",
                    owner.extract
                ),
            ),
            (
                "rust/devmap-query/src/stacked.rs",
                format!("pub const STACK_FORMAT_VERSION: u32 = {};\n", owner.lease),
            ),
            (
                "rust/dc-verify/src/wire_gen.rs",
                format!("pub const SCHEMA_VERSION: u32 = {};\n", dc_verify_version),
            ),
        ];
        for (rel, body) in files {
            let full = fake_dc.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, body).unwrap();
        }
    };

    git(&["init", "-q"]);
    write_pin_sources(owner.dc_verify - 1);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "dc-verify v1"]);
    let stale_rev = git(&["rev-parse", "HEAD"]);

    write_pin_sources(owner.dc_verify);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "dc-verify v2"]);
    let current_rev = git(&["rev-parse", "HEAD"]);

    let fake_manvi = tmp.join("Manvi");
    std::fs::create_dir_all(fake_manvi.join("scripts")).unwrap();
    let pin_file = fake_manvi.join("scripts").join("module-pins.txt");

    // Stale pin must fail with Verdict::Stale naming dc-verify.
    std::fs::write(
        &pin_file,
        format!("DevCouncil\thttps://example.invalid/DevCouncil.git\t{stale_rev}\n"),
    )
    .unwrap();
    let stale_report = run_parity(&Options {
        devcouncil: Some(fake_dc.clone()),
        waylode: Some(tmp.join("absent-waylode")),
        manvi: Some(fake_manvi.clone()),
        jarvis: Some(tmp.join("absent-jarvis")),
        app: tmp.join("absent.app"),
        ..Default::default()
    });
    let stale_row = stale_report
        .rows
        .iter()
        .find(|r| r.reader == "Manvi pin (scripts/module-pins.txt)")
        .expect("Manvi pin row must exist");
    assert_eq!(
        stale_row.verdict,
        Verdict::Stale,
        "detail: {}",
        stale_row.detail
    );
    assert!(
        stale_row.detail.contains(&format!(
            "dc-verify {}, DevCouncil writes {}",
            owner.dc_verify - 1,
            owner.dc_verify
        )),
        "expected dc-verify mismatch in detail, got: {}",
        stale_row.detail
    );
    assert!(!stale_report.ok);

    // Current pin must match and report dc-verify.
    std::fs::write(
        &pin_file,
        format!("DevCouncil\thttps://example.invalid/DevCouncil.git\t{current_rev}\n"),
    )
    .unwrap();
    let ok_report = run_parity(&Options {
        devcouncil: Some(fake_dc),
        waylode: Some(tmp.join("absent-waylode")),
        manvi: Some(fake_manvi),
        jarvis: Some(tmp.join("absent-jarvis")),
        app: tmp.join("absent.app"),
        ..Default::default()
    });
    let ok_row = ok_report
        .rows
        .iter()
        .find(|r| r.reader == "Manvi pin (scripts/module-pins.txt)")
        .expect("Manvi pin row must exist");
    assert_eq!(ok_row.verdict, Verdict::Match, "detail: {}", ok_row.detail);
    assert!(
        ok_row
            .detail
            .contains(&format!("dc-verify {}", owner.dc_verify)),
        "expected dc-verify version in match detail, got: {}",
        ok_row.detail
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
