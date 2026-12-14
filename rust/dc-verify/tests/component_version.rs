//! `dcverify` can be asked which build it is.
//!
//! It could not before: `--version` was rejected as an unknown flag, so a
//! deployed verifier's version was not observable at all. The package version
//! said 0.2.3 the whole time — the program simply could not be asked, which is
//! the same failure mode this binary's own contract exists to prevent: a check
//! that could not run must not be indistinguishable from one that ran.
//!
//! The expected string is built from `CARGO_PKG_VERSION` rather than spelled
//! out, so a release does not have to edit this file. That the crate takes its
//! version from the workspace rather than declaring its own is a separate
//! property, checked once for every crate by the release identity gate
//! (`backend/go_orchestrator/devcouncil/release`).

use std::process::Command;

#[test]
fn version_flag_reports_this_build() {
    let want = format!(
        "{{\"ok\":true,\"id\":\"dcverify\",\"component\":\"dc-verify\",\"version\":\"{}\",\"build_id\":\"{}\",\"schema_version\":{}}}",
        env!("CARGO_PKG_VERSION"),
        dc_proc::cli::BUILD_ID,
        dc_verify::SCHEMA_VERSION
    );
    for flag in ["--version", "-V", "-v", "version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcverify"))
            .arg(flag)
            .output()
            .expect("dcverify must run");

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

/// Asking for the version must not be mistaken for an empty verification.
///
/// This binary reads a diff on stdin and, given none, legitimately answers
/// `{"ok":true,"files":0,...,"findings":[]}`. A `--version` that fell through
/// to that path would exit 0 with a plausible-looking verdict, so the two
/// answers are asserted to be different documents rather than merely both
/// successful.
#[test]
fn version_flag_is_not_an_empty_verdict() {
    for flag in ["--version", "-V", "-v", "version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcverify"))
            .arg(flag)
            .output()
            .expect("dcverify must run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("\"findings\""),
            "{flag} answered with a verification result: {stdout}"
        );
        assert!(
            stdout.contains("\"id\":\"dcverify\""),
            "{flag} must answer with component id: {stdout}"
        );
        assert!(
            stdout.contains("\"version\""),
            "{flag} must answer with the build identity: {stdout}"
        );
    }
}

#[test]
fn health_reports_version_and_id() {
    let output = Command::new(env!("CARGO_BIN_EXE_dcverify"))
        .arg("health")
        .output()
        .expect("dcverify must run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"id\":\"dcverify\""),
        "health missing id: {stdout}"
    );
    assert!(
        stdout.contains("\"component\":\"dc-verify\""),
        "health missing component: {stdout}"
    );
    assert!(
        stdout.contains(&format!("\"version\":\"{}\"", env!("CARGO_PKG_VERSION"))),
        "health missing version: {stdout}"
    );
    assert!(
        stdout.contains("\"verifier\":\"dc-verify\""),
        "health missing verifier: {stdout}"
    );
    assert!(
        stdout.contains(&format!("\"schema_version\":{}", dc_verify::SCHEMA_VERSION)),
        "health missing schema_version: {stdout}"
    );
}

#[test]
fn dcjsoncheck_version_flag_reports_this_build_without_reading_stdin() {
    let want = format!(
        "{{\"ok\":true,\"id\":\"dcjsoncheck\",\"component\":\"dc-verify\",\"version\":\"{}\",\"build_id\":\"{}\"}}",
        env!("CARGO_PKG_VERSION"),
        dc_proc::cli::BUILD_ID
    );
    for flag in ["--version", "-V", "-v", "version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcjsoncheck"))
            .arg(flag)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("dcjsoncheck must run");

        assert!(
            output.status.success(),
            "dcjsoncheck {flag} must exit 0, got {:?}; stderr: {}",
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

/// A version word is a version request only as the whole command line.
///
/// `--cwd version` and `--deadline-secs -v` hand the word to an option as its
/// value. Answering them with the version object exits 0 with `"ok":true` and
/// runs no check, so a ratchet invoked with a stray word would pass having
/// examined nothing. They must be refused like any other bad invocation.
#[test]
fn dcjsoncheck_version_word_in_a_value_position_is_not_a_version_request() {
    for args in [
        vec!["--cwd", "version"],
        vec!["--deadline-secs", "-v"],
        vec!["-v", "--cwd", "."],
        vec!["--cwd", ".", "--version"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcjsoncheck"))
            .args(&args)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("dcjsoncheck must run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("\"component\":\"dc-verify\"") && !output.status.success(),
            "dcjsoncheck {args:?} must not answer as a version request or succeed, got {:?}: {stdout}",
            output.status.code()
        );
    }
}

/// The same class on the verifier: a planned path named `version` is a path.
#[test]
fn dcverify_version_word_beside_other_arguments_is_not_a_version_request() {
    let output = Command::new(env!("CARGO_BIN_EXE_dcverify"))
        .args(["health", "version"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("dcverify must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The version object has no `verifier` key; the health reply does. A
    // `version` word beside `health` must reach the command, not short-circuit.
    assert!(
        stdout.contains("\"verifier\":\"dc-verify\""),
        "dcverify health version must run health, not answer a version request: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn dcjsoncheck_refuses_non_utf8_arg_as_json_not_panic() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let bad = OsStr::from_bytes(b"bad-\xff-arg");
    let output = Command::new(env!("CARGO_BIN_EXE_dcjsoncheck"))
        .arg(bad)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("dcjsoncheck must run");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout must be UTF-8");
    assert!(
        stdout.contains("\"ok\":false") && stdout.contains("not valid UTF-8"),
        "unexpected stdout: {stdout}"
    );
}
