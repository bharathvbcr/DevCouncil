//! End-to-end integration tests for cross-platform process inspection,
//! Linux symlink-flip retirement/refusal, USERPROFILE + ~/.claude.json project
//! discovery, and plain-text `devmap paths` warnings.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().expect("child present").id()
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child present")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn scratch_dir(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-hardening-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(target_os = "linux")]
#[test]
fn linux_symlink_flip_retires_serve_and_refuses_mcp() {
    let base = scratch_dir("symlink");
    let v1_dir = base.join("v1");
    let v2_dir = base.join("v2");
    let bin_dir = base.join("bin");
    let repo = base.join("repo");
    for d in [&v1_dir, &v2_dir, &bin_dir, &repo] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(repo.join("app.py"), "def checkout_cart():\n    return 1\n").unwrap();

    let devmap_exe = env!("CARGO_BIN_EXE_devmap");
    let v1_bin = v1_dir.join("devmap");
    let v2_bin = v2_dir.join("devmap");
    std::fs::copy(devmap_exe, &v1_bin).unwrap();
    std::fs::copy(devmap_exe, &v2_bin).unwrap();

    let link = bin_dir.join("devmap");
    std::os::unix::fs::symlink(&v1_bin, &link).unwrap();

    // Build store so devmap mcp answers devmap_search cleanly.
    let build_status = Command::new(&link)
        .args(["--root", repo.to_str().unwrap(), "build"])
        .status()
        .expect("devmap build");
    assert!(build_status.success(), "devmap build failed");

    // 1. Start `devmap serve` through the symlink.
    let mut serve_child = ChildGuard::new(
        Command::new(&link)
            .args(["--root", repo.to_str().unwrap(), "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn devmap serve"),
    );

    // 2. Start `devmap mcp` through the symlink.
    let mut mcp_child = ChildGuard::new(
        Command::new(&link)
            .args(["mcp", "--root", repo.to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn devmap mcp"),
    );

    let mut mcp_in = mcp_child.as_mut().stdin.take().unwrap();
    let mcp_out = mcp_child.as_mut().stdout.take().unwrap();
    let mut mcp_lines = BufReader::new(mcp_out).lines();

    let mut ask = |frame: &str| -> serde_json::Value {
        writeln!(mcp_in, "{frame}").unwrap();
        mcp_in.flush().unwrap();
        let line = mcp_lines
            .next()
            .expect("expected MCP response line")
            .expect("read MCP response");
        serde_json::from_str(&line).expect("valid JSON response")
    };

    // Precondition: devmap mcp answers before symlink flip.
    let before = ask(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"devmap_search","arguments":{"query":"checkout_cart"}}}"#,
    );
    assert_eq!(
        before["result"]["isError"],
        serde_json::json!(false),
        "precondition failed before symlink flip: {before}"
    );

    // Give `devmap serve` a moment to finish startup and enter its run_loop.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        serve_child.as_mut().try_wait().unwrap().is_none(),
        "devmap serve exited unexpectedly before symlink flip"
    );

    // Atomically repoint symlink from v1 -> v2 while v1 stays untouched on disk.
    let tmp_link = bin_dir.join("devmap.new");
    std::os::unix::fs::symlink(&v2_bin, &tmp_link).unwrap();
    std::fs::rename(&tmp_link, &link).unwrap();

    // Verify `devmap mcp` refuses tool calls with `binary_replaced:`.
    let after = ask(
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"devmap_search","arguments":{"query":"checkout_cart"}}}"#,
    );
    assert_eq!(
        after["result"]["isError"],
        serde_json::json!(true),
        "devmap mcp must refuse tool calls after symlink flip: {after}"
    );
    let text = after["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.starts_with("binary_replaced:"),
        "expected binary_replaced refusal, got: {text}"
    );

    // Verify `devmap serve` retires automatically within 15 seconds.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut retired = false;
    while Instant::now() < deadline {
        if let Some(status) = serve_child.as_mut().try_wait().unwrap() {
            assert!(
                status.success(),
                "devmap serve exited with nonzero status: {status}"
            );
            retired = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        retired,
        "devmap serve did not retire after launch symlink was repointed"
    );

    drop(mcp_in);
    drop(mcp_child);
    drop(serve_child);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(target_os = "linux")]
#[test]
fn stale_server_warning_and_plain_text_paths_detect_old_path_servers_and_missing_binary() {
    let base = scratch_dir("stale");
    let old_dir = base.join("old");
    let home_dir = base.join("userprofile");
    let repo = base.join("repo");
    let clean_repo = base.join("clean-repo");
    for d in [&old_dir, &home_dir, &repo, &clean_repo] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(repo.join("main.py"), "def run():\n    pass\n").unwrap();

    let devmap_exe = env!("CARGO_BIN_EXE_devmap");
    let old_bin = old_dir.join("devmap");
    std::fs::copy(devmap_exe, &old_bin).unwrap();

    // Configure ~/.claude.json under USERPROFILE (with HOME unset) using
    // per-project `projects.<repo>.mcpServers` pointing to a deleted binary.
    let deleted_bin = base.join("deleted-devmap-bin");
    std::fs::write(
        home_dir.join(".claude.json"),
        serde_json::json!({
            "projects": {
                repo.display().to_string(): {
                    "mcpServers": {
                        "devmap": {
                            "command": deleted_bin.display().to_string(),
                            "args": ["mcp"]
                        }
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Start BOTH `old/devmap mcp` and `old/devmap serve` freshly (newer than
    // current devmap's mtime, proving path-based inspection catches newly
    // started hosts pinned to old binaries!).
    let mcp_child = ChildGuard::new(
        Command::new(&old_bin)
            .args(["mcp", "--root", repo.to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn old devmap mcp"),
    );
    let serve_child = ChildGuard::new(
        Command::new(&old_bin)
            .args(["--root", repo.to_str().unwrap(), "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn old devmap serve"),
    );

    // Allow processes to finish execve.
    std::thread::sleep(Duration::from_millis(300));

    let mcp_pid = mcp_child.id().to_string();
    let serve_pid = serve_child.id().to_string();

    // 1. `devmap doctor --json` with HOME unset and USERPROFILE set.
    let doctor_out = Command::new(devmap_exe)
        .args(["--root", clean_repo.to_str().unwrap(), "doctor", "--json"])
        .env_remove("HOME")
        .env("USERPROFILE", &home_dir)
        .output()
        .expect("run devmap doctor");
    assert!(
        doctor_out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    // `devmap doctor` must remain strictly read-only and create no state dir.
    assert!(
        !clean_repo.join(".devmap").exists() && !clean_repo.join(".devcouncil").exists(),
        "devmap doctor must not create state directories on disk"
    );

    let report: serde_json::Value =
        serde_json::from_slice(&doctor_out.stdout).expect("valid doctor JSON");
    let stale_warning = report["stale_server_warning"]
        .as_str()
        .expect("expected stale_server_warning for newly started old-path servers");
    assert!(
        stale_warning.contains(&mcp_pid),
        "stale_server_warning missed old devmap mcp pid {mcp_pid}: {stale_warning}"
    );
    assert!(
        stale_warning.contains(&serve_pid),
        "stale_server_warning missed old devmap serve pid {serve_pid}: {stale_warning}"
    );

    let missing_warning = report["missing_binary_warning"]
        .as_str()
        .expect("expected missing_binary_warning via USERPROFILE + projects.<repo>.mcpServers");
    assert!(
        missing_warning.contains(&deleted_bin.display().to_string()),
        "missing_binary_warning did not name deleted binary: {missing_warning}"
    );

    // 2. Plain-text `devmap paths` must print BOTH stale_server_warning and
    // missing_binary_warning.
    let paths_out = Command::new(devmap_exe)
        .args(["--root", repo.to_str().unwrap(), "paths"])
        .env_remove("HOME")
        .env("USERPROFILE", &home_dir)
        .output()
        .expect("run plain-text devmap paths");
    assert!(
        paths_out.status.success(),
        "paths failed: {}",
        String::from_utf8_lossy(&paths_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&paths_out.stdout);
    assert!(
        stdout.contains("warning:") && stdout.contains(&deleted_bin.display().to_string()),
        "plain-text devmap paths must print missing_binary_warning:\n{stdout}"
    );
    assert!(
        stdout.contains(&mcp_pid) && stdout.contains(&serve_pid),
        "plain-text devmap paths must print stale_server_warning:\n{stdout}"
    );

    drop(mcp_child);
    drop(serve_child);
    let _ = std::fs::remove_dir_all(&base);
}
