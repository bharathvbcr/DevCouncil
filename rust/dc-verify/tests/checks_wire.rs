//! Canonical per-check status array (`checks`) wire contract tests for `dcverify`.

use std::io::Write as _;
use std::process::{Command, Stdio};

fn run_dcverify_check(diff: &str, extra_args: &[&str]) -> serde_json::Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dcverify"));
    cmd.arg("check");
    cmd.args(extra_args);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn dcverify");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(diff.as_bytes())
        .expect("write diff");
    let out = child.wait_with_output().expect("wait dcverify");
    assert!(
        out.status.success(),
        "dcverify check failed: status={:?} stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("parse dcverify json")
}

#[test]
fn dcverify_emits_sorted_canonical_checks_for_all_builtin_gates() {
    let diff = "\
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1,0 +1,2 @@
+# Hello
+World
";
    let resp = run_dcverify_check(diff, &[]);
    let checks = resp["checks"]
        .as_array()
        .expect("checks array must be present");

    let names: Vec<&str> = checks
        .iter()
        .map(|c| c["name"].as_str().expect("check name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "assert_free_test",
            "binary_scan",
            "diff_coverage",
            "lean_tcb",
            "runner_hijack",
            "secret_scan",
            "stub_detection",
        ]
    );

    let status_of = |name: &str| -> (&str, &str) {
        let entry = checks
            .iter()
            .find(|c| c["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing check {name}"));
        (
            entry["status"].as_str().expect("status"),
            entry["reason_code"].as_str().expect("reason_code"),
        )
    };

    assert_eq!(
        status_of("assert_free_test"),
        ("not_applicable", "no_supported_ast_files")
    );
    assert_eq!(
        status_of("binary_scan"),
        ("not_applicable", "no_binary_files")
    );
    assert_eq!(
        status_of("diff_coverage"),
        ("not_run", "coverage_profile_not_supplied")
    );
    assert_eq!(status_of("lean_tcb"), ("not_applicable", "no_lean_files"));
    assert_eq!(status_of("runner_hijack"), ("passed", ""));
    assert_eq!(status_of("secret_scan"), ("passed", ""));
    assert_eq!(status_of("stub_detection"), ("passed", ""));
}

#[test]
fn dcverify_marks_failed_and_not_run_checks_on_findings_and_degraded_binary() {
    let diff = "\
diff --git a/src/app.rs b/src/app.rs
--- a/src/app.rs
+++ b/src/app.rs
@@ -1,0 +1,4 @@
+pub fn run() {
+    let k = \"AKIAIOSFODNN7EXAMPLE\";
+    todo!()
+}
diff --git a/missing.bin b/missing.bin
Binary files a/missing.bin and b/missing.bin differ
";
    let resp = run_dcverify_check(diff, &[]);
    let checks = resp["checks"]
        .as_array()
        .expect("checks array must be present");
    let status_of = |name: &str| -> (&str, &str) {
        let entry = checks
            .iter()
            .find(|c| c["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing check {name}"));
        (
            entry["status"].as_str().expect("status"),
            entry["reason_code"].as_str().expect("reason_code"),
        )
    };

    assert_eq!(status_of("secret_scan"), ("failed", "findings_detected"));
    assert_eq!(status_of("stub_detection"), ("failed", "findings_detected"));
    assert_eq!(
        status_of("binary_scan"),
        ("not_run", "binary_scan_degraded")
    );
}
