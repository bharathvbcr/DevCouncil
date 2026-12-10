//! Integration tests for:
//! - Linux symlink-flip upgrade retirement (`devmap serve` exits, `devmap mcp` refuses calls)
//! - Shared live-server lease creation & cleanup on exit
//! - Cross-platform stale lease reporting in `devmap doctor` and `devmap paths`
//! - `devmap doctor` read-only invariant (repo tree & lease dir untouched)
//! - Plain-text `devmap paths` printing `stale_server_warning` and `missing_binary_warning`

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-lease-it-{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn devmap_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.is_file() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    path.is_file()
}

#[cfg(unix)]
#[test]
fn linux_symlink_flip_retires_serve_and_refuses_mcp_tool_calls() {
    let base = scratch_dir("symlink-flip");
    let repo = base.join("repo");
    let bin_v1_dir = base.join("v1");
    let bin_v2_dir = base.join("v2");
    let link_dir = base.join("bin");
    let lease_dir = base.join("leases");
    let home_dir = base.join("home");
    for d in [
        &repo,
        &bin_v1_dir,
        &bin_v2_dir,
        &link_dir,
        &lease_dir,
        &home_dir,
    ] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(repo.join("app.py"), "def hello():\n    return 1\n").unwrap();

    // Build the index first so both `serve` and `mcp` have a valid store.
    let build = Command::new(devmap_bin())
        .args(["--root"])
        .arg(&repo)
        .arg("build")
        .env("HOME", &home_dir)
        .output()
        .expect("devmap build");
    assert!(
        build.status.success(),
        "devmap build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Copy devmap into v1 and v2, and point link_dir/devmap -> v1/devmap.
    let v1_bin = bin_v1_dir.join("devmap");
    let v2_bin = bin_v2_dir.join("devmap");
    let link_bin = link_dir.join("devmap");
    fs::copy(devmap_bin(), &v1_bin).unwrap();
    fs::copy(devmap_bin(), &v2_bin).unwrap();
    std::os::unix::fs::symlink(&v1_bin, &link_bin).unwrap();

    // 1. Start `devmap serve` through the symlink.
    let sock = base.join("ipc.sock");
    let mut serve_child = Command::new(&link_bin)
        .args(["--root"])
        .arg(&repo)
        .args(["serve", "--socket"])
        .arg(&sock)
        .env("DEVCOUNCIL_LEASE_DIR", &lease_dir)
        .env("HOME", &home_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devmap serve");
    let serve_lease = lease_dir.join(format!("devmap-serve-{}.json", serve_child.id()));
    assert!(
        wait_for_file(&serve_lease, Duration::from_secs(10)),
        "devmap serve must publish a lease file at {}",
        serve_lease.display()
    );

    // 2. Start `devmap mcp` through the symlink.
    let mut mcp_child = Command::new(&link_bin)
        .args(["--root"])
        .arg(&repo)
        .arg("mcp")
        .env("DEVCOUNCIL_LEASE_DIR", &lease_dir)
        .env("HOME", &home_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devmap mcp");
    let mcp_lease = lease_dir.join(format!("devmap-mcp-{}.json", mcp_child.id()));
    assert!(
        wait_for_file(&mcp_lease, Duration::from_secs(10)),
        "devmap mcp must publish a lease file at {}",
        mcp_lease.display()
    );

    let mut mcp_in = mcp_child.stdin.take().unwrap();
    let mut mcp_out = BufReader::new(mcp_child.stdout.take().unwrap());

    let mut ask_mcp = |frame: Value| -> Value {
        writeln!(mcp_in, "{frame}").unwrap();
        mcp_in.flush().unwrap();
        let mut line = String::new();
        mcp_out.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("valid JSON-RPC reply")
    };

    // Precondition: devmap mcp answers initialize (with buildId) and tools/call.
    let init = ask_mcp(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}}
    }));
    assert!(
        init["result"]["serverInfo"]["buildId"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "initialize must include serverInfo.buildId: {init}"
    );
    let before = ask_mcp(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": "devmap_status", "arguments": {}}
    }));
    assert_eq!(
        before["result"]["isError"],
        serde_json::json!(false),
        "precondition: devmap mcp answers before symlink flip: {before}"
    );

    // 3. Flip the symlink to v2 while leaving v1 completely untouched on disk.
    let tmp_link = link_dir.join("devmap.tmp");
    std::os::unix::fs::symlink(&v2_bin, &tmp_link).unwrap();
    fs::rename(&tmp_link, &link_bin).unwrap();

    // 4. Confirm `devmap mcp` refuses tool calls immediately with restart guidance.
    let after = ask_mcp(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "devmap_status", "arguments": {}}
    }));
    assert_eq!(
        after["result"]["isError"],
        serde_json::json!(true),
        "devmap mcp must refuse tool calls after symlink flip: {after}"
    );
    let reason = after["result"]["content"][0]["text"]
        .as_str()
        .expect("refusal text");
    assert!(
        reason.starts_with("binary_replaced:") && reason.contains("Restart the MCP host"),
        "refusal must include binary_replaced and restart guidance: {reason}"
    );

    // 5. Confirm `devmap doctor` reports the stale running devmap mcp lease.
    let doctor_out = Command::new(&v2_bin)
        .args(["--root"])
        .arg(&repo)
        .arg("doctor")
        .env("DEVCOUNCIL_LEASE_DIR", &lease_dir)
        .env("HOME", &home_dir)
        .output()
        .expect("devmap doctor");
    assert!(doctor_out.status.success());
    let doctor_json: Value = serde_json::from_slice(&doctor_out.stdout).unwrap();
    let stale_warn = doctor_json["stale_server_warning"]
        .as_str()
        .expect("expected stale_server_warning after symlink flip");
    assert!(
        stale_warn.contains("devmap mcp") && stale_warn.contains(&mcp_child.id().to_string()),
        "stale_server_warning must report stale devmap mcp PID: {stale_warn}"
    );

    // 6. Confirm `devmap serve` retires automatically within ~10 seconds.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut serve_status = None;
    while Instant::now() < deadline {
        if let Some(status) = serve_child.try_wait().unwrap() {
            serve_status = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let status = match serve_status {
        Some(status) => status,
        None => {
            let _ = serve_child.kill();
            let _ = serve_child.wait();
            panic!("devmap serve did not retire after Linux symlink flip");
        }
    };
    assert!(
        status.success(),
        "devmap serve should retire cleanly, got {status}"
    );
    assert!(
        !serve_lease.exists(),
        "devmap serve must remove its lease file on clean retirement"
    );

    // Cleanly close devmap mcp stdin and verify its lease file is removed on exit.
    drop(mcp_in);
    let mcp_status = mcp_child.wait().unwrap();
    assert!(mcp_status.success(), "devmap mcp exit: {mcp_status}");
    assert!(
        !mcp_lease.exists(),
        "devmap mcp must remove its lease file on clean exit"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn plain_text_paths_prints_stale_and_missing_warnings_and_doctor_is_read_only() {
    let base = scratch_dir("paths-text-and-readonly");
    let repo = base.join("repo");
    let home = base.join("home");
    let lease_dir = base.join("leases");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&lease_dir).unwrap();

    // Configure a missing devmap binary in ~/.claude.json so missing_binary_warning fires.
    let missing_bin = base.join("deleted-devmap-bin");
    fs::write(
        home.join(".claude.json"),
        serde_json::json!({
            "projects": {
                repo.display().to_string(): {
                    "mcpServers": {
                        "devmap": {
                            "command": missing_bin.display().to_string(),
                            "args": ["mcp"]
                        }
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Write a live stale lease (using our own PID, which is guaranteed alive!)
    // and a dead lease (using a high unused PID) to verify doctor leaves the
    // lease directory untouched.
    let live_pid = std::process::id();
    let stale_lease_path = lease_dir.join(format!("devmap-mcp-{live_pid}.json"));
    fs::write(
        &stale_lease_path,
        serde_json::json!({
            "schema_version": 1,
            "role": "devmap-mcp",
            "pid": live_pid,
            "version": "0.2.5",
            "build_id": "oldbuild9999",
            "launch_path": missing_bin.display().to_string(),
            "resolved_executable_path": missing_bin.display().to_string(),
            "started_at": "2026-12-09T20:00:00Z"
        })
        .to_string(),
    )
    .unwrap();
    let dead_lease_path = lease_dir.join("devcouncil-mcp-99999999.json");
    fs::write(
        &dead_lease_path,
        serde_json::json!({
            "schema_version": 1,
            "role": "devcouncil-mcp",
            "pid": 99999999u32,
            "version": "0.2.5",
            "build_id": "deadbuild",
            "launch_path": missing_bin.display().to_string(),
            "resolved_executable_path": missing_bin.display().to_string(),
            "started_at": "2026-12-09T19:00:00Z"
        })
        .to_string(),
    )
    .unwrap();

    // Snapshot repo and lease directory contents before running `devmap doctor`.
    let repo_before: Vec<_> = fs::read_dir(&repo).unwrap().collect();
    let leases_before: Vec<String> = {
        let mut names: Vec<String> = fs::read_dir(&lease_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };

    let doctor = Command::new(devmap_bin())
        .args(["--root"])
        .arg(&repo)
        .arg("doctor")
        .env("HOME", &home)
        .env("DEVCOUNCIL_LEASE_DIR", &lease_dir)
        .output()
        .expect("devmap doctor");
    assert!(
        doctor.status.success(),
        "devmap doctor failed: {}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doctor_json: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(
        doctor_json["stale_server_warning"]
            .as_str()
            .is_some_and(|w| w.contains(&live_pid.to_string()) && w.contains("oldbuild9999")),
        "doctor must report stale lease: {doctor_json}"
    );
    assert!(
        doctor_json["missing_binary_warning"]
            .as_str()
            .is_some_and(|w| w.contains(&missing_bin.display().to_string())),
        "doctor must report missing binary from projects.<repo>.mcpServers: {doctor_json}"
    );

    // Verify `devmap doctor` left both repo tree and lease directory completely unmodified.
    let repo_after: Vec<_> = fs::read_dir(&repo).unwrap().collect();
    assert_eq!(
        repo_before.len(),
        repo_after.len(),
        "devmap doctor must not create files in repo tree"
    );
    let leases_after: Vec<String> = {
        let mut names: Vec<String> = fs::read_dir(&lease_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        leases_before, leases_after,
        "devmap doctor must not delete or modify lease files"
    );

    // Verify plain-text `devmap paths` prints BOTH `missing_binary_warning` and `stale_server_warning`.
    let paths_out = Command::new(devmap_bin())
        .args(["--root"])
        .arg(&repo)
        .arg("paths")
        .env("HOME", &home)
        .env("DEVCOUNCIL_LEASE_DIR", &lease_dir)
        .output()
        .expect("devmap paths");
    assert!(
        paths_out.status.success(),
        "devmap paths failed: {}",
        String::from_utf8_lossy(&paths_out.stderr)
    );
    let text = String::from_utf8_lossy(&paths_out.stdout);
    assert!(
        text.contains("warning:") && text.contains(&missing_bin.display().to_string()),
        "plain-text `devmap paths` must print missing_binary_warning:\n{text}"
    );
    assert!(
        text.contains("stale running server(s) detected") && text.contains("oldbuild9999"),
        "plain-text `devmap paths` must print stale_server_warning:\n{text}"
    );

    let _ = fs::remove_dir_all(&base);
}
