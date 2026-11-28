//! `devmap mcp`, `serve` and `hook` run where the host discards stderr, so each
//! also appends to a per-user log kept for seven days, and `devmap logs` reads
//! it back. These drive the real binary, with the log directory pointed at a
//! scratch directory so no test writes into the user's own.
//!
//! What each test here would fail on, by construction:
//!
//! * the file and its session markers: remove the file layer and `devmap mcp`
//!   at EOF leaves no `devmap.log`;
//! * a one-shot command writing nothing, and `DEVMAP_FILE_LOG=0` creating
//!   nothing: a layer installed for every command, or ignoring the switch,
//!   creates the directory;
//! * a hook that never prunes while the server does: prune moved onto the
//!   hook path removes the planted archive;
//! * the guard: the test environment (`.cargo/config.toml` `[env]`) must keep
//!   a test-spawned `devmap` away from the default directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

fn scratch(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-durable-log-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The binary with file logging on and pointed at `log_dir`; `HOME` is a
/// scratch directory too, so nothing can fall through to the real one.
fn devmap(log_dir: &Path, home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_devmap"));
    command
        .env_remove("DEVMAP_FILE_LOG")
        .env_remove("DEVMAP_LOG")
        .env("DEVMAP_LOG_DIR", log_dir)
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .current_dir(home);
    command
}

/// Run to completion with stdin at EOF, bounded: a server that does not end
/// on EOF fails the test instead of hanging it.
fn run_to_eof(mut command: Command) -> (std::process::Output, u32) {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devmap");
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if child.try_wait().unwrap().is_some() {
            return (child.wait_with_output().unwrap(), pid);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "devmap did not end on EOF; stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn archives(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with("devmap") && name.matches('Z').count() == 1)
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_mcp_server_leaves_its_session_in_a_private_log() {
    let root = scratch("mcp");
    let log_dir = root.join("logs");
    let (output, pid) = run_to_eof(devmap(&log_dir, &root).tap(|c| {
        c.arg("mcp");
    }));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "JSON-RPC stdout stays untouched: {:?}",
        output.stdout
    );

    let text = std::fs::read_to_string(log_dir.join("devmap.log")).expect("devmap.log exists");
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines
            .first()
            .is_some_and(|l| l.starts_with(&format!("--- devmap mcp start pid {pid} at "))),
        "{text}"
    );
    assert!(
        lines.last().is_some_and(
            |l| l.starts_with(&format!("--- devmap mcp end pid {pid} at "))
                && l.ends_with("(exit 0) ---")
        ),
        "{text}"
    );
    assert!(!text.contains('\u{1b}'), "no ANSI in the file");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&log_dir), 0o700);
        assert_eq!(mode(&log_dir.join("devmap.log")), 0o600);
    }
}

#[test]
fn logs_json_names_the_directory_the_files_and_a_tail() {
    let root = scratch("logsjson");
    let log_dir = root.join("logs");
    let (output, _) = run_to_eof(devmap(&log_dir, &root).tap(|c| {
        c.arg("mcp");
    }));
    assert!(output.status.success());

    let output = devmap(&log_dir, &root)
        .args(["logs", "--json", "--tail", "20"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.trim().lines().count(), 1, "one JSON line: {text}");
    let json: Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(json["log_dir"], log_dir.to_str().unwrap());
    assert_eq!(json["log_dir_exists"], true);
    assert_eq!(json["file_log"]["enabled"], true);
    assert_eq!(json["retention"]["days"], 7);
    assert_eq!(json["retention"]["rotate_bytes"], 2 * 1024 * 1024);
    let files = json["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{json}");
    assert_eq!(files[0]["name"], "devmap.log");
    assert_eq!(files[0]["kind"], "live");
    assert!(files[0]["size_bytes"].as_u64().unwrap() > 0);
    assert!(files[0]["modified"].as_str().unwrap().ends_with('Z'));
    let tail = json["tail"]["lines"].as_array().unwrap();
    assert!(tail[0]
        .as_str()
        .unwrap()
        .starts_with("--- devmap mcp start"));
    assert!(tail.last().unwrap().as_str().unwrap().contains("end pid"));

    let path = devmap(&log_dir, &root)
        .args(["logs", "--path"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(path.stdout).unwrap().trim(),
        log_dir.to_str().unwrap()
    );

    let human = devmap(&log_dir, &root).arg("logs").output().unwrap();
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(
        human.contains("devmap.log") && human.contains("7 days"),
        "{human}"
    );
}

#[test]
fn logs_reads_a_directory_that_does_not_exist_yet() {
    let root = scratch("nologs");
    let log_dir = root.join("never-made");
    let output = devmap(&log_dir, &root)
        .args(["logs", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["log_dir_exists"], false);
    assert_eq!(json["files"].as_array().unwrap().len(), 0);
    assert!(!log_dir.exists(), "reading the log creates nothing");
}

#[test]
fn a_one_shot_command_and_the_off_switch_write_nothing() {
    let root = scratch("quiet");
    let log_dir = root.join("logs");
    let output = devmap(&log_dir, &root).arg("version").output().unwrap();
    assert!(output.status.success());
    assert!(
        !log_dir.exists(),
        "`devmap version` is not a background mode"
    );

    let (output, _) = run_to_eof(devmap(&log_dir, &root).tap(|c| {
        c.arg("mcp").env("DEVMAP_FILE_LOG", "0");
    }));
    assert!(output.status.success());
    assert!(!log_dir.exists(), "DEVMAP_FILE_LOG=0 creates nothing");

    let output = devmap(&log_dir, &root)
        .env("DEVMAP_FILE_LOG", "0")
        .args(["logs", "--json"])
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["file_log"]["enabled"], false);
}

#[test]
fn a_hook_with_something_to_say_writes_its_own_file_and_never_prunes() {
    let root = scratch("hook");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let old = log_dir.join("devmap.2026-01-01T100000Z.log");
    std::fs::write(&old, "old\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(30 * 86_400))
        .unwrap();

    let (output, _) = run_to_eof(devmap(&log_dir, &root).tap(|c| {
        c.args(["hook", "not-an-event"]);
    }));
    assert_eq!(output.status.code(), Some(1));
    let text = std::fs::read_to_string(log_dir.join("devmap-hook.log")).expect("hook log");
    assert!(text.contains("--- devmap hook start pid "), "{text}");
    assert!(
        text.contains("unknown hook event \"not-an-event\""),
        "{text}"
    );
    assert!(
        text.contains("(exit 1) ---"),
        "the end marker survives `exit`: {text}"
    );
    assert!(
        !log_dir.join("devmap.log").exists(),
        "the hook does not use the server's file"
    );
    assert!(
        old.exists(),
        "a hook never prunes: {:?}",
        archives(&log_dir)
    );

    // The long-running mode prunes at startup, off the request path.
    let (output, _) = run_to_eof(devmap(&log_dir, &root).tap(|c| {
        c.arg("mcp");
    }));
    assert!(output.status.success());
    assert!(!old.exists(), "the server pruned the week-old archive");
}

#[test]
fn a_secret_in_a_hook_event_name_is_redacted_in_the_file() {
    let root = scratch("redact");
    let log_dir = root.join("logs");
    let token = format!("ghp_{}", "Qw3Er4Ty5U".repeat(4));
    let (_, _) = run_to_eof(devmap(&log_dir, &root).tap(|c| {
        c.args(["hook", &token]);
    }));
    let text = std::fs::read_to_string(log_dir.join("devmap-hook.log")).unwrap();
    assert!(text.contains("unknown hook event"), "{text}");
    assert!(!text.contains(&token), "{text}");
}

/// The suite must never write into the real log directory. `.cargo/config.toml`
/// sets `DEVMAP_FILE_LOG=0` for every cargo-run test process, so a `devmap`
/// spawned with the inherited environment has file logging off; if that line
/// goes, the binary resolves the per-user default and this fails.
#[test]
fn a_test_spawned_binary_is_kept_off_the_default_log_directory() {
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["logs", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let enabled = json["file_log"]["enabled"].as_bool().unwrap();
    let dir = PathBuf::from(json["log_dir"].as_str().unwrap());
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let in_temp = dir
        .canonicalize()
        .map(|d| d.starts_with(&tmp))
        .unwrap_or_else(|_| dir.starts_with(&tmp));
    assert!(
        !enabled || in_temp,
        "a test-run `devmap` would write file logs to {}; set DEVMAP_FILE_LOG=0 or DEVMAP_LOG_DIR \
         in the test environment",
        dir.display()
    );
}

trait Tap: Sized {
    fn tap(self, f: impl FnOnce(&mut Self)) -> Self;
}

impl Tap for Command {
    fn tap(mut self, f: impl FnOnce(&mut Self)) -> Self {
        f(&mut self);
        self
    }
}
