//! `dcgrep` accepts `--help`, `-h`, and `help` and exits 0 without waiting on stdin.

use std::process::{Command, Stdio};

#[test]
fn help_flags_exit_zero_and_list_supported_commands() {
    let required_tokens = [
        "search",
        "files",
        "index",
        "rank",
        "health",
        "--version",
        "--help",
    ];
    for flag in ["--help", "-h", "help"] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcgrep"))
            .arg(flag)
            .stdin(Stdio::null())
            .output()
            .expect("dcgrep must run");

        assert!(
            output.status.success(),
            "{flag} must exit 0, got {:?}; stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8(output.stdout).expect("stdout must be UTF-8");
        assert!(
            !stdout.contains("no request on stdin"),
            "{flag} fell through to stdin search path: {stdout}"
        );
        for token in required_tokens {
            assert!(
                stdout.contains(token),
                "{flag} help output must list {token:?}; got:\n{stdout}"
            );
        }
    }
}

#[test]
fn unknown_command_still_exits_two_with_json_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_dcgrep"))
        .arg("no-such-command")
        .stdin(Stdio::null())
        .output()
        .expect("dcgrep must run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "unknown command must exit 2, got {:?}",
        output.status.code()
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be UTF-8");
    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("unknown command error must be valid JSON");
    assert_eq!(parsed["ok"], serde_json::Value::Bool(false));
    let error = parsed["error"].as_str().unwrap_or("");
    assert!(
        error.contains("--help"),
        "unknown command error should list --help: {error}"
    );
}
