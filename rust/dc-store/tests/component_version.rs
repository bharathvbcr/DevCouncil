//! `dcstore` can be asked which build it is.
//!
//! It could not before: `--version` was an unknown flag, so the one question
//! an operator asks a deployed helper had no answer, and a `dcstore` three
//! releases old was indistinguishable from the current one at the boundary the
//! Go host actually talks to. The package version said 0.2.3 the whole time —
//! the program simply could not be asked.
//!
//! The expected string is built from `CARGO_PKG_VERSION` rather than spelled
//! out, so a release does not have to edit this file; a literal here would be
//! one more place to forget, which is the defect this test exists to prevent.
//! That the crate takes its version from the workspace rather than declaring
//! its own is a separate property, checked once for every crate by the
//! release identity gate (`backend/go_orchestrator/devcouncil/release`).

use std::process::Command;

#[test]
fn version_flag_reports_this_build() {
    let want = format!(
        "{{\"ok\":true,\"id\":\"dcstore\",\"component\":\"dc-store\",\"version\":\"{}\",\"build_id\":\"{}\",\"schema_version\":{},\"workbench_schema\":{}}}",
        env!("CARGO_PKG_VERSION"),
        dc_proc::cli::BUILD_ID,
        dc_store::SCHEMA_VERSION,
        dc_store::workbench::WORKBENCH_SCHEMA
    );
    for flag in ["--version", "-V", "-v", "version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcstore"))
            .arg(flag)
            .output()
            .expect("dcstore must run");

        assert!(
            output.status.success(),
            "{flag} must exit 0, got {:?}; stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8(output.stdout).expect("stdout must be UTF-8");
        assert_eq!(
            stdout.trim(),
            want,
            "every outcome on this boundary is one JSON object, {flag} included"
        );
    }
}

/// Asking for the version must not need a database.
///
/// `run` requires `--db` before it will do anything, and a version check that
/// only worked once a store had been opened would be useless to the caller
/// that needs it most: an installer confirming what it just placed on disk,
/// with no repository in hand.
#[test]
fn version_flag_needs_no_database() {
    for flag in ["--version", "-V", "-v", "version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcstore"))
            .arg(flag)
            .current_dir(std::env::temp_dir())
            .output()
            .expect("dcstore must run");
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("--db is required"),
            "version is build identity, not a store query: {stdout}"
        );
    }
}

/// A version word beside other arguments is an argument, not a version request:
/// `acquire --task version` must not exit 0 having taken no lease.
#[test]
fn version_word_beside_other_arguments_is_not_a_version_request() {
    let dir = std::env::temp_dir().join(format!("dcstore-vword-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let db = dir.join("state.sqlite");
    let output = Command::new(env!("CARGO_BIN_EXE_dcstore"))
        .args(["--db", db.to_str().unwrap(), "acquire", "--task", "version"])
        .output()
        .expect("dcstore must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("\"component\":\"dc-store\",\"version\""),
        "a version word in a value position must not be answered as a version request: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn health_reports_version_and_id() {
    let dir = std::env::temp_dir().join(format!("dcstore-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let db = dir.join("state.sqlite");

    let init = Command::new(env!("CARGO_BIN_EXE_dcstore"))
        .args(["--db", db.to_str().unwrap(), "local-repository"])
        .output()
        .expect("local-repository must run");
    assert!(init.status.success());

    let output = Command::new(env!("CARGO_BIN_EXE_dcstore"))
        .args(["--db", db.to_str().unwrap(), "health"])
        .output()
        .expect("health must run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"id\":\"dcstore\""),
        "health missing id: {stdout}"
    );
    assert!(
        stdout.contains("\"component\":\"dc-store\""),
        "health missing component: {stdout}"
    );
    assert!(
        stdout.contains(&format!("\"version\":\"{}\"", env!("CARGO_PKG_VERSION"))),
        "health missing version: {stdout}"
    );
    assert!(
        stdout.contains("\"store\":\"dc-store\""),
        "health missing store: {stdout}"
    );
    assert!(
        stdout.contains("\"exclusion_index\":\"verified\""),
        "health missing exclusion_index: {stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
