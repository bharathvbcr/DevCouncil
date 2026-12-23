use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn failures_identify_the_command_store_version_and_failed_stage() {
    let root = temp_root();
    let db = root.join("broken.sqlite");
    fs::write(&db, "not a sqlite database").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["build", "--json", "--progress", "never", "--db"])
        .arg(&db)
        .arg(&root)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let context = &payload["diagnostic_context"];
    assert_eq!(context["command"], "build");
    assert_eq!(context["db_path"], db.to_string_lossy().as_ref());
    assert!(context["binary_version"]
        .as_str()
        .unwrap()
        .contains("store schema"));
    assert!(context["stage"].as_str().unwrap().contains("scanning"));
    assert!(context["elapsed_ms"].is_number());
    assert!(context["pid"].as_u64().unwrap() > 0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("DevMap context:"), "{stderr}");
    assert!(!stderr.contains('\u{1b}'));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn non_build_failures_have_context_without_query_content() {
    let root = temp_root();
    let db = root.join("missing.sqlite");
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["search", "PRIVATE_QUERY_CONTENT", "--json", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["diagnostic_context"]["command"], "search");
    assert!(!payload["diagnostic_context"]
        .to_string()
        .contains("PRIVATE_QUERY_CONTENT"));
    assert!(payload["diagnostic_context"]["stage"].is_null());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn verbose_artifact_output_releases_the_writer_before_stdout_backpressure() {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    let root = temp_root();
    let (_reader, writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
    let bytes = [b'x'; 4096];
    let mut full = false;
    for _ in 0..1024 {
        if unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) } < 0 {
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock
            );
            full = true;
            break;
        }
    }
    assert!(full);
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
    let db = root.join("index.sqlite");
    let mut child = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args([
            "build",
            "--manifest",
            "--verbose",
            "--progress",
            "never",
            "--db",
        ])
        .arg(&db)
        .arg(&root)
        .arg("--output")
        .arg(root.join("map.json"))
        .arg("--graph-output")
        .arg(root.join("graph.json"))
        .stdout(writer)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Polls for the condition, not for a time: the build has to write its
    // artifacts and then block on the full pipe, which took longer than the
    // old 3 s window on a loaded host (the artifact existed, the lock had not
    // been seen free yet). If the writer were held behind stdout it would
    // never be released, so the ceiling only bounds that failure. The child
    // must still be alive (blocked on stdout) when the lock is seen free, or
    // the release proves nothing.
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut released = false;
    while Instant::now() < deadline {
        if root.join("graph.json").exists() {
            if let Ok(lock) = devmap_store::Store::lock_writer_at(&db, Duration::ZERO) {
                drop(lock);
                released = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let exited_early = child.try_wait().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(
        root.join("graph.json").exists(),
        "artifact work did not finish"
    );
    fs::remove_dir_all(root).unwrap();
    assert!(
        released,
        "verbose artifact output held the writer behind stdout"
    );
    assert_eq!(
        exited_early, None,
        "the build exited instead of blocking on stdout, so the release proves nothing"
    );
}

#[cfg(unix)]
fn open_terminal() -> (fs::File, fs::File) {
    use std::ffi::CStr;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    // ptsname uses shared storage. This test binary calls it only here, under
    // this lock. Both opens go through std, which sets CLOEXEC atomically;
    // setting it after openpty leaves a fork window in parallel tests.
    static PTY_NAMES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _names = PTY_NAMES.lock().unwrap();
    let master = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/ptmx")
        .unwrap();
    assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
    assert_eq!(unsafe { libc::unlockpt(master.as_raw_fd()) }, 0);
    let name = unsafe { libc::ptsname(master.as_raw_fd()) };
    assert!(!name.is_null());
    // SAFETY: ptsname returned a terminated string, borrowed while holding the
    // sole caller's lock and while its master is still open.
    let path = std::ffi::OsStr::from_bytes(unsafe { CStr::from_ptr(name) }.to_bytes());
    let slave = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
        .unwrap();
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(
        unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size) },
        0
    );
    (master, slave)
}

#[cfg(unix)]
#[test]
fn terminal_fixture_handles_cannot_leak_into_concurrent_child_builds() {
    use std::os::fd::AsRawFd;
    let (master, slave) = open_terminal();
    for file in [master, slave] {
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "a leaked PTY master makes a disconnected peer look connected"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_error_still_returns_json_when_the_progress_pipe_is_full() {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    for (json, command_name) in [
        (true, "build"),
        (false, "build"),
        (true, "search"),
        (false, "search"),
    ] {
        let root = temp_root();
        let (_reader, writer) = std::io::pipe().unwrap();
        let fd = writer.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let bytes = [b'x'; 4096];
        let mut full = false;
        for _ in 0..1024 {
            if unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) } < 0 {
                assert_eq!(
                    std::io::Error::last_os_error().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                full = true;
                break;
            }
        }
        assert!(full);
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
        let mut command = Command::new(env!("CARGO_BIN_EXE_devmap"));
        if json {
            command.arg("--json");
        }
        command
            .args([command_name, "--progress", "always", "--db"])
            .arg(root.join("src/main.py/impossible.sqlite"));
        if command_name == "build" {
            command.arg(&root);
        } else {
            command.arg("needle");
        }
        let mut child = command
            .stderr(writer)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let blocked = child.try_wait().unwrap().is_none();
        if blocked {
            child.kill().unwrap();
        }
        let output = child.wait_with_output().unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(
            !blocked,
            "{command_name}: a diagnostic blocked the error result"
        );
        assert!(!output.status.success());
        if !json {
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(
                text.contains("Error:") && text.contains("impossible.sqlite"),
                "plain failure disappeared: {text}"
            );
            continue;
        }
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(payload["error"].is_string());
        assert_eq!(payload["progress_output"]["incomplete"], true);
        assert_eq!(
            payload["progress_output"]["diagnostics"]["unrendered_total"],
            1
        );
        if command_name == "build" {
            assert!(payload["timings"]["stages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|stage| stage.get("open").is_none()));
        }
    }
}

#[cfg(unix)]
#[test]
fn live_rows_adapt_after_a_real_terminal_resize() {
    use std::time::Duration;
    let root = temp_root();
    let lock =
        devmap_store::Store::lock_writer_at(&root.join("index.sqlite"), Duration::ZERO).unwrap();
    let (output, terminal) = terminal_build(
        &root,
        &["--progress", "always"],
        "xterm",
        |transcript, fd, _| {
            assert!(
                transcript.wait(Duration::from_secs(5), |shown| !shown.is_empty()),
                "no first frame"
            );
            // The held writer lock parks the build in stage one, so each width
            // stays applied until a frame drawn at that width appears. That
            // wait is the whole point: the renderer reads the window size when
            // it repaints, and a machine under load starves the repaint well
            // past the fixed sleep this loop used to take.
            for (width, drawn, described) in [
                (24, narrow_frame as fn(&str) -> bool, "narrow"),
                (120, expanded_frame as fn(&str) -> bool, "expanded"),
            ] {
                let size = libc::winsize {
                    ws_row: 24,
                    ws_col: width,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                assert_eq!(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) }, 0);
                assert!(
                    transcript.wait(Duration::from_secs(5), |shown| drawn_rows(shown)
                        .into_iter()
                        .any(drawn)),
                    "no {described} frame within 5s of resizing to {width} columns"
                );
            }
            drop(lock);
        },
    );
    assert!(output.status.success(), "{terminal}");
    let rows = drawn_rows(&terminal);
    let narrow: Vec<&str> = rows
        .iter()
        .copied()
        .filter(|row| narrow_frame(row))
        .collect();
    let expanded: Vec<&str> = rows
        .iter()
        .copied()
        .filter(|row| expanded_frame(row))
        .collect();
    // Layout breakpoints, not cell counts, and *every* frame of a window rather
    // than some frame of it.
    //
    // Asking for "a row wider than 80 cells" measured the wrong thing: rows are
    // content-sized — `fit` truncates and nothing pads — so at 120 columns a row
    // is only as wide as whichever phase label was current when the resize
    // landed. Measured 2026-09-13, the expanded frame rendered perfectly at ~60
    // cells and the assertion failed anyway.
    //
    // What a resize changes is the shape, at breakpoints `progress.rs` states
    // outright: the brand and phase trail return at >= 72 columns and the label
    // becomes `title / detail` at >= 110. `expanded_frame` and `narrow_frame`
    // match those shapes; these assertions then say each window both selected
    // its own layout and stayed inside its last usable column.
    assert!(!narrow.is_empty(), "no narrow frame: {terminal}");
    assert!(
        narrow.iter().all(|row| cells(row) <= 23),
        "a 24-column frame overran the window: {terminal}"
    );
    assert!(!expanded.is_empty(), "no expanded frame: {terminal}");
    assert!(
        expanded.iter().all(|row| cells(row) <= 119),
        "a 120-column frame overran the window: {terminal}"
    );
    // Relative rather than absolute, and calibrated against what this run
    // actually drew: the extra width has to buy something, but how much depends
    // on the label that happened to be current.
    let widest_narrow = narrow.iter().map(|row| cells(row)).max().unwrap_or(0);
    assert!(
        expanded.iter().all(|row| cells(row) > widest_narrow),
        "the expanded rows are no wider than the narrow ones: {terminal}"
    );
    assert!(
        !terminal.contains("\x1b[?25l"),
        "progress must never hide the cursor"
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn interrupting_an_animated_lock_wait_preserves_terminal_and_store_recovery() {
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let root = temp_root();
        let lock = devmap_store::Store::lock_writer_at(&root.join("index.sqlite"), Duration::ZERO)
            .unwrap();
        let (output, terminal) = terminal_build(
            &root,
            &["--progress", "always"],
            "xterm",
            |transcript, _, pid| {
                assert!(
                    transcript.wait(Duration::from_secs(5), |shown| !shown.is_empty()),
                    "no first frame"
                );
                // The signal is sent while this test still holds the writer
                // lock, so the build cannot have got past its `writer:wait`
                // and installed the SIGINT watcher that comes after it
                // (`InterruptWatch::install` in commands/build.rs). Both
                // signals therefore meet their default action, and the
                // process must die of them rather than exit with a status.
                assert_eq!(
                    unsafe { libc::kill(i32::try_from(pid).unwrap(), signal) },
                    0
                );
                drop(lock);
            },
        );
        assert_eq!(
            output.status.signal(),
            Some(signal),
            "signal {signal} sent during the lock wait did not end the build \
             ({:?}): {terminal}",
            output.status
        );
        assert!(!terminal.contains("complete:"), "{terminal}");
        let rebuilt = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(["build", "--json", "--progress", "never", "--db"])
            .arg(root.join("index.sqlite"))
            .arg(&root)
            .output()
            .unwrap();
        assert!(
            rebuilt.status.success(),
            "{}",
            String::from_utf8_lossy(&rebuilt.stderr)
        );
        let connection = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        drop(connection);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn file_counters_distinguish_new_changed_removed_cached_and_skipped_work() {
    let root = temp_root();
    let build = |extra: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(["build", "--json", "--progress", "never", "--db"])
            .arg(root.join("index.sqlite"))
            .arg(&root)
            .args(extra)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let cold = build(&[]);
    assert_eq!(cold["file_progress"]["scan"]["completed"], 1);
    assert_eq!(cold["file_progress"]["extraction"]["cache_hits"], 0);
    assert_eq!(cold["file_progress"]["delta"]["added"], 1);
    let warm = build(&[]);
    assert!(warm["file_progress"]["extraction"].is_null());
    assert_eq!(warm["file_progress"]["delta"]["unchanged"], 1);
    fs::write(root.join("src/new.py"), "def added(): return 2\n").unwrap();
    let added = build(&[]);
    assert_eq!(added["file_progress"]["extraction"]["completed"], 2);
    assert_eq!(added["file_progress"]["extraction"]["cache_hits"], 1);
    assert_eq!(added["file_progress"]["delta"]["added"], 1);
    fs::remove_file(root.join("src/main.py")).unwrap();
    fs::write(root.join("src/new.py"), "def changed(): return 3\n").unwrap();
    let changed = build(&[]);
    assert_eq!(changed["file_progress"]["delta"]["changed"], 1);
    assert_eq!(changed["file_progress"]["delta"]["removed"], 1);
    assert_eq!(
        build(&["--full"])["file_progress"]["extraction"]["cache_hits"],
        0
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ordinary_build_has_one_compact_summary_and_verbose_retains_details() {
    let root = temp_root();
    for verbose in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_devmap"));
        command
            .args(["build", "--full", "--progress", "never", "--db"])
            .arg(root.join("index.sqlite"))
            .arg(&root);
        if verbose {
            command.arg("--verbose");
        }
        let output = command.output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.contains("Symbols extracted:"), verbose, "{stdout}");
        assert!(stdout.contains("generation #"), "{stdout}");
        assert!(stdout.contains("1 file ·"), "{stdout}");
        assert!(!stdout.contains("1 files"), "{stdout}");
    }
    fs::remove_dir_all(root).unwrap();
}

/// A stderr pipe whose read end is gone *everywhere*, proven rather than assumed.
///
/// `std::io::pipe` sets CLOEXEC on both ends, so no sibling test keeps the read
/// end past its own `exec`. It holds a copy for the whole fork-to-exec window
/// though, and this binary runs its tests in parallel, most of which spawn.
/// A fork landing between `pipe()` and `drop(reader)` hands that child a live
/// reader, and under load its `exec` is far enough away that every progress
/// write in the child under test *succeeds*. The receipt then reports
/// `incomplete: false` — correctly, about a pipe that really did have a reader
/// — and the assertion below reads as an indexing regression.
///
/// Measured here: with one live holder of the read end the same build reports
/// `failed_writes: 0, error: null, incomplete: false`, against
/// `failed_writes: 9, error: "progress output disconnected"` when the read end
/// is truly gone. Nine writes are attempted either way, so the flake is not a
/// build that outran the renderer; it is a premise that did not hold.
///
/// So the premise is established with the same operation the child will
/// perform: a write that must be refused as a broken pipe. A pipe that still
/// accepts bytes is discarded rather than waited on — the sibling holding it
/// execs on its own schedule, while a *fresh* pipe cannot be inherited by a
/// fork that has already happened, so one retry is normally enough. Exhausting
/// the retries fails as a fixture that could not set itself up, which is not
/// the same answer as a product that did not disclose its lost output.
fn reader_less_pipe() -> std::io::PipeWriter {
    use std::io::Write;
    for _ in 0..64 {
        let (reader, mut writer) = std::io::pipe().expect("create the fixture pipe");
        drop(reader);
        match writer.write(&[0]) {
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return writer,
            // Nothing was written in the refusing case; this pipe is dropped.
            Ok(_) => continue,
            Err(error) => panic!("probing the fixture pipe failed unexpectedly: {error}"),
        }
    }
    panic!("no pipe stayed reader-less long enough to hand to the child");
}

/// The probe [`reader_less_pipe`] retries on has to tell the two states apart.
///
/// This is the whole load-bearing claim of that helper: if a pipe that still
/// has a reader could not be distinguished from one that does not, it would
/// hand the child a writable stderr and the closed-pipe test below would be
/// back to asserting against whatever the rest of this binary happened to be
/// doing. Measured directly rather than argued, in both directions.
#[test]
fn the_fixture_probe_tells_a_live_reader_from_a_closed_one() {
    use std::io::Write;
    let (reader, mut writer) = std::io::pipe().expect("create the probe pipe");
    assert!(
        writer.write(&[0]).is_ok(),
        "a pipe someone still holds the read end of must accept the probe, or \
         the retry in reader_less_pipe never fires"
    );
    drop(reader);
    assert_eq!(
        writer
            .write(&[0])
            .expect_err("a reader-less pipe must refuse the probe")
            .kind(),
        std::io::ErrorKind::BrokenPipe,
        "the hangup the closed-pipe test depends on must be visible here"
    );
    // And what the helper actually returns is only ever the second state.
    assert_eq!(
        reader_less_pipe()
            .write(&[0])
            .expect_err("the helper must only return a pipe with no reader")
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
}

#[test]
fn a_closed_progress_pipe_does_not_signal_the_indexing_process() {
    let root = temp_root();
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["build", "--json", "--progress", "always", "--db"])
        .arg(root.join("index.sqlite"))
        .arg(&root)
        .stderr(reader_less_pipe())
        .output()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        output.status.success(),
        "progress failure terminated the index: {:?}",
        output.status
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["files_indexed"], 1);
    let receipt = &payload["progress_output"];
    assert_eq!(receipt["incomplete"], true, "{payload}");
    // The disclosure has to come from the hangup this test creates, not from
    // some other term of `incomplete`. Without this, a fixture that stopped
    // producing a broken pipe could still pass on a dropped update.
    assert!(
        receipt["failed_writes"].as_u64().unwrap() > 0,
        "the loss must be the refused writes, not another cause: {payload}"
    );
}

#[cfg(unix)]
#[test]
fn a_paused_terminal_cannot_hold_the_build_or_change_parent_descriptor_flags() {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    let root = temp_root();
    let (master, slave) = open_terminal();
    let flags = unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0);
    assert_eq!(unsafe { libc::tcflow(slave.as_raw_fd(), libc::TCOOFF) }, 0);
    // A pause does not imply a full kernel queue. Saturate it so the fixture
    // proves actual backpressure, rather than successful deferred delivery.
    assert_eq!(
        unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
    let block = [b'x'; 4096];
    let mut full = false;
    for _ in 0..256 {
        let result = unsafe { libc::write(slave.as_raw_fd(), block.as_ptr().cast(), block.len()) };
        if result < 0 {
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock
            );
            full = true;
            break;
        }
    }
    assert!(full, "fixture did not saturate the terminal output queue");
    assert_eq!(
        unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_SETFL, flags) },
        0
    );
    // macOS adds an internal F_GETFL bit when the queue saturates. The
    // invariant is what the child inherits after fixture setup, not before it.
    let inherited_flags = unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_GETFL) };
    assert_eq!(inherited_flags & libc::O_NONBLOCK, flags & libc::O_NONBLOCK);
    let mut child = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["build", "--json", "--progress", "always", "--db"])
        .arg(root.join("index.sqlite"))
        .arg(&root)
        .env("TERM", "xterm-256color")
        .stderr(slave.try_clone().unwrap())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // A build held behind paused terminal output never exits, so a long
    // deadline costs nothing when the invariant is broken and keeps a loaded
    // runner from reading a slow, unblocked build as a hang.
    let deadline = Instant::now() + coverage_relaxed(Duration::from_secs(10));
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let blocked = child.try_wait().unwrap().is_none();
    if blocked {
        child.kill().unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let after_flags = unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_GETFL) };
    assert_eq!(unsafe { libc::tcflow(slave.as_raw_fd(), libc::TCOON) }, 0);
    drop(slave);
    drop(master);
    fs::remove_dir_all(root).unwrap();
    assert!(
        !blocked,
        "progress held the build behind paused terminal output past its deadline"
    );
    assert!(output.status.success());
    assert_eq!(
        inherited_flags, after_flags,
        "progress modified the parent's open-file description"
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["files_indexed"], 1);
    assert!(
        payload["progress_output"]["incomplete"].as_bool().unwrap(),
        "unrendered output must be disclosed: {payload}"
    );
}

/// A terminal whose master is gone *everywhere*, proven rather than assumed.
///
/// The same hazard as [`reader_less_pipe`], one layer up. `open_terminal` takes
/// both handles through std, so CLOEXEC is set atomically and no sibling keeps
/// the master past its own `exec` — the comment there says as much. A fork
/// landing between that open and `drop(master)` still holds a copy for the
/// whole fork-to-exec window, and while any copy is open the slave is *not*
/// hung up: every progress write succeeds and the receipt reports
/// `incomplete: false`, correctly, about a terminal that was never
/// disconnected. Measured here: `failed_writes: 0, error: null` with one live
/// holder of the master, against `failed_writes: 1, dropped_updates: 40,
/// error: "progress output disconnected"` when it is truly gone.
///
/// The hangup is therefore polled for, with the same question the renderer
/// asks, and a terminal that has not hung up is discarded rather than waited
/// on — the sibling holding it execs on its own schedule, while a fresh pair
/// cannot be inherited by a fork that has already happened.
#[cfg(unix)]
fn hung_up_terminal() -> fs::File {
    use std::os::fd::AsRawFd;
    for _ in 0..64 {
        let (master, slave) = open_terminal();
        drop(master);
        let mut poll = libc::pollfd {
            fd: slave.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one valid, live, owned descriptor; the timeout is zero.
        assert!(
            unsafe { libc::poll(&mut poll, 1, 0) } >= 0,
            "polling the fixture terminal failed: {}",
            std::io::Error::last_os_error()
        );
        if poll.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return slave;
        }
    }
    panic!("no terminal stayed master-less long enough to hand to the child");
}

#[cfg(unix)]
#[test]
fn a_disconnected_terminal_does_not_panic_or_destroy_the_json_result() {
    let root = temp_root();
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["build", "--json", "--progress", "always", "--db"])
        .arg(root.join("index.sqlite"))
        .arg(&root)
        .env("TERM", "xterm-256color")
        .stderr(hung_up_terminal())
        .output()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        output.status.success(),
        "a failed display is not a failed index: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["files_indexed"], 1);
    let receipt = &payload["progress_output"];
    assert_eq!(receipt["incomplete"], true, "{payload}");
    // As above: the disclosure has to come from the hangup this test creates.
    assert!(
        receipt["failed_writes"].as_u64().unwrap() > 0,
        "the loss must be the refused writes, not another cause: {payload}"
    );
}

/// What the terminal has been shown so far, appended to by the drain thread
/// while the child runs.
///
/// A test that changes something the renderer observes — the window size, say —
/// has to wait for the frame that change produced. It cannot wait for a number
/// of animation ticks: the renderer redraws on a timer it owns, and a loaded
/// machine starves that timer past any sleep a test could pick. So the wait is
/// on the frame itself, bounded by a deadline.
#[cfg(unix)]
#[derive(Clone, Default)]
struct Transcript(std::sync::Arc<(std::sync::Mutex<Vec<u8>>, std::sync::Condvar)>);

#[cfg(unix)]
impl Transcript {
    fn append(&self, bytes: &[u8]) {
        self.0
             .0
            .lock()
            .expect("transcript lock")
            .extend_from_slice(bytes);
        self.0 .1.notify_all();
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0 .0.lock().expect("transcript lock"))
    }

    /// Block until `ready` accepts the transcript, or `within` elapses. Returns
    /// whether the condition was met. Decoding is lossy only here; the value
    /// the helper finally returns is still decoded strictly, so a child that
    /// emits invalid UTF-8 still fails the test.
    fn wait(&self, within: std::time::Duration, ready: impl Fn(&str) -> bool) -> bool {
        let deadline = std::time::Instant::now() + within;
        let mut buffer = self.0 .0.lock().expect("transcript lock");
        loop {
            if ready(&String::from_utf8_lossy(&buffer)) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            buffer = self
                .0
                 .1
                .wait_timeout(buffer, remaining)
                .expect("transcript lock")
                .0;
        }
    }
}

/// The live rows the renderer has finished drawing.
///
/// Each redraw is one clear sequence followed by the row, so the text after the
/// *last* clear is still being written and is not a row yet — counting it would
/// let a half-flushed wide frame pass for a narrow one.
#[cfg(unix)]
fn drawn_rows(terminal: &str) -> Vec<&str> {
    let pieces: Vec<&str> = terminal.split("\x1b[2K").collect();
    pieces
        .get(1..pieces.len().saturating_sub(1))
        .unwrap_or_default()
        .iter()
        .map(|piece| piece.split(['\r', '\n', '\x1b']).next().unwrap_or(""))
        .collect()
}

/// Terminal cells, counting the renderer's box-drawing and braille glyphs as
/// the two columns they occupy. Mirrors `progress::cells`.
#[cfg(unix)]
fn cells(row: &str) -> usize {
    row.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

/// A live stage-one frame in the layout tier below 48 columns, whose prefix is
/// the spinner and the stage number alone.
///
/// Matched by the shape the renderer builds, not by the absence of the product
/// name: the fixture's own scan path is `devmap-progress-…`, so an absence test
/// would misread any row wide enough to show that path.
#[cfg(unix)]
fn narrow_frame(row: &str) -> bool {
    row.char_indices()
        .nth(2)
        .is_some_and(|(after_spinner, _)| row[after_spinner..].starts_with("1/5 "))
}

/// A live stage-one frame in the widest tier: the brand and phase trail return
/// at 72 columns and the label becomes `title / detail` at 110, so neither the
/// 80-column window the pty opens with nor the 24-column step can build one.
///
/// Matched by `devmap` plus TWO spaces — the >= 72 prefix, where 48..72 gives
/// one space and below 48 no brand at all — and by the ` / ` the >= 110 label
/// introduces. Deliberately not the trail glyphs: `progress::ascii_output`
/// picks ascii from the *locale*, so `─·─·─·─·` is absent on a machine whose
/// `LANG` is not UTF-8 and a test keyed to it would fail there for a reason
/// that has nothing to do with resizing.
#[cfg(unix)]
fn expanded_frame(row: &str) -> bool {
    row.contains("devmap  ") && row.contains(" / ")
}

/// Exercise the binary with a real terminal on stderr and a separate JSON
/// pipe on stdout. Both the child and terminal drain have bounded waits.
#[cfg(unix)]
fn terminal_build(
    root: &std::path::Path,
    args: &[&str],
    term: &str,
    after_spawn: impl FnOnce(&Transcript, i32, u32),
) -> (std::process::Output, String) {
    terminal_build_output(root, args, term, true, after_spawn)
}

#[cfg(unix)]
fn terminal_build_output(
    root: &std::path::Path,
    args: &[&str],
    term: &str,
    json: bool,
    after_spawn: impl FnOnce(&Transcript, i32, u32),
) -> (std::process::Output, String) {
    terminal_output(
        json,
        |command| {
            command
                .args(["build", "--db"])
                .arg(root.join("index.sqlite"))
                .arg(root)
                .args(args)
                .env("TERM", term)
                .env("NO_COLOR", "1")
                .env("LC_ALL", "en_US.UTF-8");
        },
        after_spawn,
    )
}

/// Run one devmap invocation on a fresh pseudo-terminal: stderr always on the
/// terminal, stdout on it too unless `json` pipes it. `configure` supplies the
/// arguments and environment; the terminal transcript is returned beside the
/// process output.
#[cfg(unix)]
fn terminal_output(
    json: bool,
    configure: impl FnOnce(&mut Command),
    after_spawn: impl FnOnce(&Transcript, i32, u32),
) -> (std::process::Output, String) {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let (mut master, slave) = open_terminal();
    let control = slave.try_clone().unwrap();
    let termios = || {
        let mut value = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(
            unsafe { libc::tcgetattr(control.as_raw_fd(), value.as_mut_ptr()) },
            0
        );
        let value = unsafe { value.assume_init() };
        (
            value.c_iflag,
            value.c_oflag,
            value.c_cflag,
            value.c_lflag,
            value.c_cc,
        )
    };
    let before = termios();
    let mut command = Command::new(env!("CARGO_BIN_EXE_devmap"));
    // The child stands in for a foreground job on an interactive terminal, and
    // such a job takes SIGINT and SIGQUIT at their default actions. A
    // disposition inherited from the harness is not that: a non-interactive
    // shell starts its background jobs with both ignored (POSIX), exec keeps
    // an ignored disposition, and the cargo-slot-gate wrapper runs cargo as
    // exactly such a job, so under it every devmap these tests spawned ignored
    // the SIGINT they sent and kept running.
    //
    // SAFETY: the closure runs in the forked child before exec and calls only
    // `signal(2)`, which is async-signal-safe.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            for signal in [libc::SIGINT, libc::SIGQUIT] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    if json {
        command.arg("--json").stdout(std::process::Stdio::piped());
    } else {
        command.stdout(slave.try_clone().unwrap());
    }
    configure(&mut command);
    command.stderr(slave);
    let mut child = command.spawn().unwrap();
    drop(command); // Drop the parent's slave before waiting for terminal EOF.
    let transcript = Transcript::default();
    let drain = transcript.clone();
    // The drain must outlast the longest bounded wait a callback can take, or
    // it would close the transcript out from under a test that is still
    // waiting for a frame and report the wrong failure.
    let reader = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut buffer = [0u8; 4096];
        loop {
            assert!(Instant::now() < deadline, "terminal output did not close");
            let mut ready = libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll receives one valid pollfd for the owned master.
            let result = unsafe { libc::poll(&mut ready, 1, 100) };
            if result == 0 {
                continue;
            }
            if result < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("terminal poll failed: {error}");
            }
            match master.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => drain.append(&buffer[..n]),
                // Linux reports EIO rather than EOF when the slave closes.
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("terminal read failed: {e}"),
            }
        }
        String::from_utf8(drain.take()).unwrap()
    });
    after_spawn(&transcript, control.as_raw_fd(), child.id());
    assert_eq!(termios(), before, "progress changed terminal modes");
    drop(control);
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("terminal command exceeded 15 seconds");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (child.wait_with_output().unwrap(), reader.join().unwrap())
}

#[cfg(unix)]
#[test]
fn human_terminal_gets_a_card_and_plain_modes_keep_the_compact_report() {
    let root = temp_root();
    for (mode, term, decorated) in [
        ("auto", "xterm-256color", true),
        ("always", "xterm-256color", true),
        ("never", "xterm-256color", false),
        ("always", "dumb", false),
    ] {
        let (output, terminal) = terminal_build_output(
            &root,
            &["--progress", mode, "--full"],
            term,
            false,
            |_, _, _| {},
        );
        assert!(output.status.success(), "{terminal}");
        assert!(
            output.stdout.is_empty(),
            "human result should be on the terminal"
        );
        assert_eq!(
            terminal.contains("devmap / Map ready"),
            decorated,
            "{terminal}"
        );
        assert!(terminal.contains("1 file"), "{terminal}");
        assert!(terminal.contains("generation #"), "{terminal}");
        assert_eq!(
            terminal.matches("Built generation").count(),
            1,
            "{terminal}"
        );
        assert!(!terminal.contains("\x1b[36m"), "NO_COLOR: {terminal}");
        if !decorated {
            assert!(!terminal.contains('\x1b'), "{terminal}");
        }
    }
    let (output, terminal) =
        terminal_build_output(&root, &[], "xterm-256color", false, |_, _, _| {});
    assert!(output.status.success(), "{terminal}");
    assert!(terminal.contains("devmap / Already mapped"), "{terminal}");
    assert_eq!(terminal.matches("still current").count(), 1, "{terminal}");
    assert!(!terminal.contains("Map ready"), "{terminal}");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn even_a_fast_build_draws_the_devmap_loader() {
    let root = temp_root();
    let (output, terminal) = terminal_build(
        &root,
        &["--progress", "always"],
        "xterm-256color",
        |_, _, _| {},
    );
    assert!(output.status.success(), "{terminal}");
    assert!(
        terminal.contains("\r\x1b[2K"),
        "fast build had no loader: {terminal}"
    );
    assert!(
        terminal.contains("devmap"),
        "loader has no identity: {terminal}"
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["progress_output"]["incomplete"], false);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_real_terminal_animates_during_work_and_stops_before_the_result() {
    use std::time::Duration;
    let root = temp_root();
    let lock =
        devmap_store::Store::lock_writer_at(&root.join("index.sqlite"), Duration::ZERO).unwrap();
    let (output, terminal) = terminal_build(
        &root,
        &["--progress", "always"],
        "xterm-256color",
        |transcript, _, _| {
            // A held writer lock makes a slow stage deterministic without a large
            // repository, a mocked reporter or performance assumptions.
            assert!(
                transcript.wait(Duration::from_secs(5), |shown| !shown.is_empty()),
                "first live frame"
            );
            std::thread::sleep(Duration::from_millis(350));
            drop(lock);
        },
    );
    assert!(output.status.success(), "{terminal}");
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["files_indexed"], 1);
    assert!(terminal.contains("\r\x1b[2K"), "no live redraw: {terminal}");
    assert!(terminal.contains("─·─·─·─·"), "no node trail: {terminal}");
    let frames: std::collections::BTreeSet<_> = terminal
        .chars()
        .filter(|c| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(*c))
        .collect();
    assert!(frames.len() >= 2, "no heartbeat while waiting: {terminal}");
    assert!(
        !terminal.contains("\x1b[36m"),
        "NO_COLOR must suppress styling"
    );
    let (_, after_completion) = terminal.split_once("complete:").expect("completion");
    assert!(
        !after_completion.contains('\x1b'),
        "redraw after completion: {terminal}"
    );

    let (output, terminal) = terminal_build(
        &root,
        &["--progress", "always"],
        "xterm-256color",
        |_, _, _| {},
    );
    assert!(output.status.success());
    assert!(terminal.contains("up to date"));
    assert!(!terminal.contains("build stopped"));
    for (args, term) in [
        (&["--progress", "always"][..], "dumb"),
        (&["--progress", "never"][..], "xterm"),
        (&[][..], "xterm"),
    ] {
        let (output, terminal) = terminal_build(&root, args, term, |_, _, _| {});
        assert!(output.status.success());
        assert!(!terminal.contains('\x1b'), "{term}: {terminal}");
        if term != "dumb" {
            assert!(terminal.is_empty(), "JSON auto/never: {terminal}");
        }
    }
    let (output, terminal) = terminal_build(
        &root,
        &["--progress", "always", "--affected", "../outside.py"],
        "xterm-256color",
        |_, _, _| {},
    );
    assert!(!output.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(payload["error"].is_string());
    assert!(terminal.contains("build stopped"), "{terminal}");
    assert!(!terminal.contains("complete:"), "{terminal}");
    let (_, after_error) = terminal.split_once("Error:").expect("failure diagnostic");
    assert!(
        !after_error.contains('\x1b'),
        "redraw after error: {terminal}"
    );
    let lock =
        devmap_store::Store::lock_writer_at(&root.join("index.sqlite"), Duration::ZERO).unwrap();
    let invalid_output = root.join("src/main.py/map.json");
    let (output, terminal) = terminal_build(
        &root,
        &[
            "--progress",
            "always",
            "--full",
            "--manifest",
            "--force",
            "--output",
            invalid_output.to_str().unwrap(),
        ],
        "xterm-256color",
        |transcript, _, _| {
            assert!(
                transcript.wait(Duration::from_secs(5), |shown| !shown.is_empty()),
                "no first frame"
            );
            drop(lock);
        },
    );
    assert!(!output.status.success(), "{terminal}");
    assert!(
        !terminal.contains("✓ [5/5]"),
        "a failed stage received a success marker: {terminal}"
    );
    assert!(
        terminal.contains("writing consumer artifacts failed"),
        "{terminal}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unchanged_progress_finishes_and_reclaim_is_printed_once() {
    let root = temp_root();
    let mut command = Command::new(env!("CARGO_BIN_EXE_devmap"));
    command
        .args(["build", "--verbose", "--progress", "always", "--db"])
        .arg(root.join("index.sqlite"))
        .arg(&root);
    assert!(command.output().unwrap().status.success());
    let output = command.output().unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    let combined = format!("{stderr}{}", String::from_utf8_lossy(&output.stdout));
    assert!(combined.contains("still current"), "{combined}");
    assert_eq!(combined.matches("generation #").count(), 1, "{combined}");
    assert_eq!(
        combined.to_lowercase().matches("reclaim:").count(),
        1,
        "{combined}"
    );

    let output = command.arg("--json").output().unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["unchanged"], true);
    assert!(
        payload["timings"]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|stage| stage.get("open").is_none()),
        "{payload}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn auto_progress_and_forced_log_output_are_terminal_escape_free() {
    let root = temp_root();
    for mode in ["auto", "always", "never"] {
        let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(["build", "--json", "--full", "--progress", mode, "--db"])
            .arg(root.join("index.sqlite"))
            .arg(&root)
            .output()
            .unwrap();
        assert!(output.status.success());
        let _: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(!output.stderr.contains(&b'\x1b'));
        assert!(!output.stderr.contains(&b'\r'));
        if mode != "always" {
            assert!(output.stderr.is_empty());
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_build_does_not_announce_completion() {
    let root = temp_root();
    // A database whose parent is a file fails after the reporter starts.
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["build", "--json", "--progress", "always", "--db"])
        .arg(root.join("src/main.py/index.sqlite"))
        .arg(&root)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(payload["error"].is_string());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("complete:"), "{stderr}");
    assert!(stderr.contains("build stopped"), "{stderr}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn completion_waits_for_requested_artifacts_on_cold_and_unchanged_builds() {
    let root = temp_root();
    for unchanged in [false, true] {
        let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args([
                "build",
                "--json",
                "--progress",
                "always",
                "--manifest",
                "--force",
                "--db",
            ])
            .arg(root.join("index.sqlite"))
            .arg(&root)
            .arg("--output")
            .arg(root.join("src/main.py/map.json"))
            .output()
            .unwrap();
        assert!(!output.status.success());
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(payload["error"].is_string(), "{payload}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            !stderr.contains("complete:") && !stderr.contains("up to date:"),
            "{stderr}"
        );
        assert!(stderr.contains("build stopped"), "{stderr}");
        assert_eq!(stderr.contains("file unchanged"), unchanged, "{stderr}");
        // Persistence succeeded; this is a later failure, not an argument refusal.
        let store = devmap_store::Store::open(root.join("index.sqlite")).unwrap();
        assert_eq!(store.latest_generation_id().unwrap(), Some(1));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_empty_tree_completes_without_inventing_file_progress() {
    let root = temp_root();
    fs::remove_file(root.join("src/main.py")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["build", "--json", "--progress", "always", "--db"])
        .arg(root.join("index.sqlite"))
        .arg(&root)
        .output()
        .unwrap();
    assert!(output.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["files_indexed"], 0);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("complete:"), "{stderr}");
    assert!(
        !stderr.contains("NaN") && !stderr.contains("inf%"),
        "{stderr}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
include!("../../testsupport/timing.rs");

/// Temp roots must be unique per call, not merely per instant. `SystemTime`
/// resolution on macOS is 1 us, so two tests entering this function in the same
/// microsecond used to receive the *same* directory; whichever finished first
/// deleted the tree out from under its sibling. The pid and the monotonic
/// counter make the name unique within and across processes.
fn temp_root() -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock must be after epoch")
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "devmap-progress-{}-{stamp}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).expect("create fixture tree");
    fs::write(root.join("src/main.py"), "def main():\n    return 0\n").expect("write fixture");
    root
}

#[test]
fn build_progress_is_bounded_complete_and_keeps_json_stdout_clean() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["--json", "--progress", "always", "--db"])
        .arg(&db)
        .arg("build")
        .arg(&root)
        .output()
        .expect("run build with forced progress");

    assert!(
        output.status.success(),
        "build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout remains one JSON value");
    assert_eq!(payload["files_indexed"], 1);

    let progress = String::from_utf8(output.stderr).expect("progress is UTF-8");
    for expected in ["[1/5]", "[2/5]", "[3/5]", "[4/5]", "[5/5]"] {
        assert!(
            progress.contains(expected),
            "missing {expected}: {progress}"
        );
    }
    assert!(
        progress.contains("complete"),
        "missing completion: {progress}"
    );

    fs::remove_dir_all(root).expect("remove fixture tree");
}

/// `persist:write` carries the split of what it wrote, by relation.
///
/// One number cannot be acted on. On this repository `persist:write` is 0.30 s
/// of a 1.10 s one-file incremental build, and the relations beneath it have
/// nothing in common as fixes: v18 put the edges and the unresolved ledger on
/// validity ranges and left the nodes, the full-text map, the file rows, the
/// dead symbols and the coverage gaps as full per-generation copies. Which of
/// those the 0.30 s is decides whether the next schema rung is worth its
/// migration, and no profiler outside the store can answer it — the node and
/// full-text inserts are one interleaved loop.
///
/// The split is asserted here, on the CLI's own `--json` output, because that
/// is where a reader meets it. Two properties, both about honesty:
/// every relation is named even when it wrote nothing, and the parts never
/// outlast the phase that contains them.
#[test]
fn the_persist_write_phase_reports_what_each_relation_cost() {
    let root = temp_root();
    // A write of an empty tree takes about 0.6 ms and the stage clock sits
    // ~15 us outside the span the split closes against, so a 5% bound on it is
    // a bound on scheduler noise. Enough files make the write a measurable
    // phase, and the bound a statement about attribution.
    fs::create_dir_all(root.join("src")).expect("create fixture source dir");
    for i in 0..300 {
        fs::write(
            root.join("src").join(format!("m{i}.py")),
            format!("def f{i}(x):\n    return x + {i}\n"),
        )
        .expect("write fixture file");
    }
    let db = root.join("index.sqlite");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["--json", "--progress", "never", "--db"])
        .arg(&db)
        .arg("build")
        .arg(&root)
        .output()
        .expect("run build");
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout is one JSON value");

    /// The sub-phase named `wanted`, at any nesting depth.
    fn find<'a>(stages: &'a [serde_json::Value], wanted: &str) -> Option<&'a serde_json::Value> {
        for stage in stages {
            if stage["stage"] == wanted {
                return Some(stage);
            }
            if let Some(nested) = stage["sub"].as_array() {
                if let Some(hit) = find(nested, wanted) {
                    return Some(hit);
                }
            }
        }
        None
    }

    let stages = payload["timings"]["stages"]
        .as_array()
        .unwrap_or_else(|| panic!("a build carries timings: {payload}"));
    let write = find(stages, "persist:write")
        .unwrap_or_else(|| panic!("the write is a timed phase: {payload}"));
    let parts = write["sub"]
        .as_array()
        .unwrap_or_else(|| panic!("persist:write reports no per-relation split: {write}"));

    let named: Vec<&str> = parts
        .iter()
        .map(|part| part["stage"].as_str().unwrap_or("<unnamed>"))
        .collect();
    // Every relation, always — a relation that wrote nothing this build reports
    // zero rather than vanishing, because a missing name and a name worth
    // nothing are the same silence to a reader deciding what to fix.
    assert_eq!(
        named,
        vec![
            "serialize",
            "payloads",
            "file_rows",
            "nodes",
            "fts",
            "literals",
            "edges",
            "unresolved",
            "digests",
            "gaps",
            "architecture",
            "dead",
            "history",
            "commit",
            // The residual: `persist:write` minus the fourteen spans above.
            // Reported alongside them rather than left implicit, because the
            // ten covered 84% of a cold write and the missing 16% — the
            // `AnalysisSummary` serialization, third-largest thing the write
            // does — reached this JSON as nothing at all.
            "other",
        ],
        "the split names every relation the write touches: {write}"
    );

    let whole = write["seconds"].as_f64().expect("the write has a duration");
    let charged: f64 = parts
        .iter()
        .map(|part| part["seconds"].as_f64().expect("a part has a duration"))
        .sum();
    assert!(
        charged <= whole + 1e-6,
        "the parts of a phase cannot outlast it: {charged}s charged of {whole}s: {write}"
    );
    // And it accounts for it. This direction is the one the residual exists to
    // make assertable: without `other` the parts could cover any fraction of
    // the phase and this test would still pass, which is how a sixth of the
    // write went unattributed in the `--json` timings a reader profiles from.
    assert!(
        charged >= whole * 0.95,
        "the split must account for the phase, not part of it: \
         {charged}s charged of {whole}s: {write}"
    );

    // The same rule one level up. The stage that holds `persist:write` named
    // the write, the prunes and the vacuum, but not the resolution-reuse cache
    // then written between them, which reached `--json` only as a second
    // "persisting" took beyond its parts. That cache is now written by `--lsp`
    // builds alone; this one keeps its reuse state inside `persist:write`.
    let holder = stages
        .iter()
        .find(|stage| {
            stage["sub"]
                .as_array()
                .is_some_and(|subs| subs.iter().any(|sub| sub["stage"] == "persist:write"))
        })
        .unwrap_or_else(|| panic!("some stage holds persist:write: {payload}"));
    let persist_parts: Vec<&str> = holder["sub"]
        .as_array()
        .expect("the holder has sub-phases")
        .iter()
        .map(|part| part["stage"].as_str().unwrap_or("<unnamed>"))
        .collect();
    assert_eq!(
        persist_parts,
        vec![
            "persist:write",
            "persist:prune_generations",
            "persist:prune_extractions",
            "persist:vacuum",
        ],
        "every part of persisting is timed by name: {holder}"
    );

    fs::remove_dir_all(root).expect("remove fixture tree");
}

/// Fixture roots must never be shared between concurrently running tests.
/// Against a purely timestamp-keyed root this fails: `SystemTime` advances in
/// 1 us steps here, so threads entering together receive one identical path and
/// the first teardown destroys a live sibling's tree.
#[test]
fn fixture_roots_are_unique_under_concurrent_construction() {
    let roots: Vec<std::path::PathBuf> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..16)
            .map(|_| scope.spawn(|| Vec::from_fn(16, |_| temp_root())))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("fixture thread must not panic"))
            .collect()
    });

    let distinct: std::collections::BTreeSet<_> = roots.iter().collect();
    assert_eq!(
        distinct.len(),
        roots.len(),
        "temp_root() handed the same directory to two callers"
    );
    for root in roots {
        fs::remove_dir_all(root).expect("remove fixture tree");
    }
}

#[test]
fn progress_never_suppresses_all_progress_output() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["--progress", "never", "--db"])
        .arg(&db)
        .arg("build")
        .arg(&root)
        .output()
        .expect("run build without progress");

    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    fs::remove_dir_all(root).expect("remove fixture tree");
}

#[test]
fn history_reports_measured_builds_and_deltas_as_json() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    for body in [
        "def main():\n    return 0\n",
        "def main():\n    return 1\n\ndef helper():\n    return 2\n",
    ] {
        fs::write(root.join("src/main.py"), body).expect("update fixture");
        let build = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(["--json", "--progress", "never", "--db"])
            .arg(&db)
            .arg("build")
            .arg(&root)
            .output()
            .expect("run history fixture build");
        assert!(
            build.status.success(),
            "build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
    }

    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["--json", "--db"])
        .arg(&db)
        .args(["history", "--last", "2"])
        .output()
        .expect("query build history");
    assert!(
        output.status.success(),
        "history failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("history stdout is JSON");
    assert_eq!(payload["shown"], 2);
    let history = payload["history"].as_array().expect("history is an array");
    assert_eq!(history.len(), 2);
    assert!(history[0]["build_ms"].is_number());
    assert!(history[0]["delta"]["symbols"].is_number());
    assert!(history[1]["delta"].is_null());

    fs::remove_dir_all(root).expect("remove fixture tree");
}

/// The most frequent build in the system had no phase profile at all.
///
/// A no-source-change build is what a watcher-driven repository does on almost
/// every tick, and `--json` answered it with
/// `{"unchanged":true,"files":…,"generation":…,"reclaim":…}` — no `timings` key
/// of any kind. So the one build shape a profiler most wants to look at was the
/// one it could not see, and "the warm path is fast" was an assertion nobody
/// could check from the tool's own output.
///
/// It is not a free-standing key either: the branch already spends measurable
/// time — it hashes every file in the tree to *prove* nothing changed, and it
/// runs `persist:vacuum` — so the absence was a reporting gap, not an empty
/// truth.
#[test]
fn an_unchanged_build_reports_its_own_timings() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let build = || {
        Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(["--json", "--db"])
            .arg(&db)
            .arg("build")
            .arg(&root)
            .output()
            .expect("run build")
    };

    let first = build();
    assert!(first.status.success(), "first build must succeed");

    let second = build();
    assert!(second.status.success(), "second build must succeed");
    let payload: serde_json::Value =
        serde_json::from_slice(&second.stdout).expect("--json must emit JSON");
    assert_eq!(
        payload["unchanged"],
        serde_json::Value::Bool(true),
        "the second build must take the unchanged path: {payload}"
    );

    let timings = payload
        .get("timings")
        .unwrap_or_else(|| panic!("an unchanged build must report timings: {payload}"));
    let total = timings["total_seconds"]
        .as_f64()
        .unwrap_or_else(|| panic!("total_seconds must be a number: {timings}"));
    assert!(
        total > 0.0,
        "a build that hashed every file cannot have taken zero time: {timings}"
    );
    let stages = timings["stages"]
        .as_array()
        .unwrap_or_else(|| panic!("stages must be an array: {timings}"));
    assert!(
        !stages.is_empty(),
        "the unchanged path runs discovery and a vacuum decision; both are stages: {timings}"
    );
    // The reclaim decision is the one stage a warm-path profiler is looking
    // for — K5 was a reclaim that reported success without doing anything.
    //
    // Searched through `sub` as well as the top level, because that is where it
    // legitimately lands: `persist:vacuum` is nested under the stage that ran
    // it, exactly as the full build nests its own `persist:*` entries.
    let names_vacuum = |stage: &serde_json::Value| {
        stage["stage"].as_str() == Some("persist:vacuum")
            || stage["sub"].as_array().is_some_and(|subs| {
                subs.iter()
                    .any(|entry| entry["stage"].as_str() == Some("persist:vacuum"))
            })
    };
    assert!(
        stages.iter().any(names_vacuum),
        "the vacuum decision must be a timed stage: {timings}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn repair_combinations_and_fts_each_emit_one_complete_json_receipt() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let built = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["build", "--progress", "never", "--db"])
        .arg(&db)
        .arg(&root)
        .output()
        .unwrap();
    assert!(built.status.success());
    for flags in [
        vec!["--fts"],
        vec!["--schema"],
        vec!["--fts", "--pending", "--page-size"],
    ] {
        // Repair proves the store belongs to this invocation's repository
        // before it writes, including when `--db` names the file. The build
        // above bound the store to `root`, so the repair has to name that
        // same tree. The process cwd is this checkout, which is a different
        // live worktree.
        let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(["--root"])
            .arg(&root)
            .args(["repair", "--json", "--db"])
            .arg(&db)
            .args(&flags)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                panic!(
                    "{flags:?}: {error}: {}",
                    String::from_utf8_lossy(&output.stdout)
                )
            });
        if flags.contains(&"--fts") {
            assert_eq!(payload["fts_repaired"], true);
        }
        if flags.contains(&"--schema") {
            assert!(payload["schema_version"].is_number());
        }
        if flags.len() > 1 {
            assert!(payload["page_size_after"].is_number());
            assert!(payload["structural_pass_ran"].is_boolean());
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn export_cannot_mix_raw_graphml_with_a_json_receipt() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let built = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["build", "--progress", "never", "--db"])
        .arg(&db)
        .arg(&root)
        .output()
        .unwrap();
    assert!(built.status.success());
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["export", "--out", "-", "--json", "--db"])
        .arg(&db)
        .arg(&root)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "incompatible output formats were accepted"
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(payload["error"].as_str().unwrap().contains("--json"));
    let raw = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["export", "--out", "-", "--progress", "always", "--db"])
        .arg(&db)
        .arg(&root)
        .output()
        .unwrap();
    assert!(raw.status.success());
    let xml = String::from_utf8(raw.stdout).unwrap();
    assert!(xml.starts_with("<?xml"));
    assert!(xml.trim_end().ends_with("</graphml>"));
    assert!(!xml.contains("devmap /"));
    fs::remove_dir_all(root).unwrap();
}

/// The coarse scan/extract stage also holds writer contention, store setup,
/// cache reads, affected-set computation and resolver indexing. Timing only
/// the Go-module walk cannot identify which of these explains an edit delay.
#[test]
fn update_profiles_separate_work_and_do_not_invent_skipped_phases() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let build = |full: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_devmap"));
        command
            .args(["--json", "--progress", "never", "--db"])
            .arg(&db)
            .arg("build")
            .arg(&root);
        if full {
            command.arg("--full");
        }
        let output = command.output().expect("run profiled build");
        assert!(
            output.status.success(),
            "build failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("JSON build receipt")
    };
    let validate = |payload: &serde_json::Value, extracts: bool, full: bool| {
        let stage = &payload["timings"]["stages"][0];
        let parts = stage["sub"].as_array().expect("scan/extract sub-phases");
        let names: Vec<_> = parts
            .iter()
            .map(|part| part["stage"].as_str().expect("phase name"))
            .collect();
        for expected in [
            "writer:wait",
            "store:open",
            "pending:reconcile",
            "scan:read",
            "scan:previous_hashes",
        ] {
            assert!(names.contains(&expected), "missing {expected}: {stage}");
        }
        for expected in ["extract:files", "resolver:index"] {
            assert_eq!(
                names.contains(&expected),
                extracts,
                "{expected} must exist exactly when it ran: {stage}"
            );
        }
        // `affected:changes` since PR #114: the per-file reuse check replaced
        // the closure with the changed-file state, which is still computed
        // only by a narrowing build.
        assert_eq!(
            names.contains(&"affected:changes"),
            extracts && !full,
            "a full build bypasses the changed-file state; an unchanged build skips it: {stage}"
        );
        let mut sum = 0.0;
        for part in parts {
            let seconds = part["seconds"].as_f64().expect("numeric duration");
            assert!(seconds.is_finite() && seconds >= 0.0, "{part}");
            sum += seconds;
        }
        assert!(
            sum <= stage["seconds"].as_f64().expect("stage duration") + 1e-6,
            "nested work must not exceed its enclosing phase: {stage}"
        );
    };
    let cold = build(false);
    validate(&cold, true, false);
    let unchanged = build(false);
    assert_eq!(unchanged["unchanged"], true);
    validate(&unchanged, false, false);
    fs::write(
        root.join("src/main.py"),
        "def helper():\n    return 1\ndef main():\n    return helper()\n",
    )
    .expect("edit one source");
    let edit = build(false);
    assert_eq!(edit["file_progress"]["delta"]["changed"], 1);
    validate(&edit, true, false);
    let full = build(true);
    validate(&full, true, true);
    assert_eq!(full["edges"], edit["edges"]);
    assert_eq!(full["symbols"], edit["symbols"]);
    fs::remove_dir_all(root).expect("remove owned fixture");
}

#[test]
fn a_failed_store_open_is_timed_without_claiming_extraction_ran() {
    let root = temp_root();
    let db = root.join("broken.sqlite");
    fs::write(&db, "not a sqlite database").expect("write damaged store fixture");
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(["--json", "--progress", "never", "--db"])
        .arg(&db)
        .arg("build")
        .arg(&root)
        .output()
        .expect("run failed build");
    assert!(!output.status.success());
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("failure receipt");
    let stage = &payload["timings"]["stages"][0];
    let parts = stage["sub"].as_array().expect("failed work has timings");
    let names: Vec<_> = parts
        .iter()
        .map(|part| part["stage"].as_str().expect("phase name"))
        .collect();
    assert_eq!(names, ["writer:wait", "store:open"]);
    assert!(payload["error"].is_string());
    fs::remove_dir_all(root).expect("remove owned fixture");
}

/// `gap-record` and `session-report` print their human line through the
/// checked stdout writer. `println!` answers `EPIPE` with a panic ("failed
/// printing to stdout"); the writer ends quietly with exit 0. The reader is
/// gone before the child starts, so every write meets a closed pipe rather than
/// racing a reader that may drain it.
///
/// On Unix a one-shot command restores the default `SIGPIPE`, which would kill
/// the child before either writer saw `EPIPE` and make this test unable to tell
/// them apart. The child therefore starts with `SIGPIPE` blocked: a blocked
/// signal stays pending and the write returns `EPIPE`, which is what every
/// write meets on Windows, where there is no `SIGPIPE` at all.
#[test]
fn session_ledger_commands_end_quietly_on_a_closed_stdout() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let gap: &[&str] = &[
        "gap-record",
        "--tool",
        "t",
        "--gap-id",
        "g",
        "--reason",
        "r",
    ];
    let report: &[&str] = &["session-report"];
    let last: &[&str] = &["session-report", "--last"];
    for args in [gap, report, last] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_devmap"));
        command
            .arg("--db")
            .arg(&db)
            .args(args)
            .stdout(reader_less_pipe());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: sigemptyset, sigaddset and sigprocmask are
            // async-signal-safe, which is all pre_exec may call.
            unsafe {
                command.pre_exec(|| {
                    let mut signals = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
                    if libc::sigemptyset(signals.as_mut_ptr()) != 0
                        || libc::sigaddset(signals.as_mut_ptr(), libc::SIGPIPE) != 0
                        || libc::sigprocmask(
                            libc::SIG_BLOCK,
                            signals.as_ptr(),
                            std::ptr::null_mut(),
                        ) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked") && !stderr.contains("failed printing"),
            "devmap {args:?} panicked on a closed stdout: {stderr}"
        );
        assert!(
            output.status.success(),
            "devmap {args:?} must end quietly on a closed stdout: {:?} {stderr}",
            output.status
        );
    }
    fs::remove_dir_all(root).expect("remove owned fixture");
}

/// On a terminal, caller-supplied text in the `gap-record` line is escaped:
/// a `--tool` carrying an escape sequence must not reach the terminal as one.
#[cfg(unix)]
#[test]
fn gap_record_escapes_control_characters_on_a_terminal() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let (output, terminal) = terminal_output(
        false,
        |command| {
            command
                .args(["--progress", "always", "--db"])
                .arg(&db)
                .args(["gap-record", "--tool", "x\u{1b}[31mred", "--gap-id", "g"])
                .args(["--reason", "r"])
                .env("TERM", "xterm-256color")
                .env("NO_COLOR", "1")
                .env("LC_ALL", "en_US.UTF-8");
        },
        |_, _, _| {},
    );
    fs::remove_dir_all(root).expect("remove owned fixture");
    assert!(output.status.success(), "{terminal}");
    assert!(
        terminal.contains("recorded gap g for x"),
        "the result line must reach the terminal: {terminal:?}"
    );
    assert!(
        !terminal.contains("\u{1b}[31m"),
        "a caller's escape sequence reached the terminal unescaped: {terminal:?}"
    );
    assert!(
        terminal.contains("\\u{1b}[31mred"),
        "the escape must be shown, not dropped: {terminal:?}"
    );
}

/// `session-report`'s line holds only counts, so no caller text can carry a
/// control character into it. What shows it reaches the terminal through the
/// checked writer is that writer's own rendering: with color on, digit runs
/// are accented, which a raw `println!` never does. One recorded gap puts the
/// counted form of the line on screen; with nothing logged it has no digits.
#[cfg(unix)]
#[test]
fn session_report_reaches_a_terminal_through_the_checked_writer() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    let gap = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--db")
        .arg(&db)
        .args([
            "gap-record",
            "--tool",
            "t",
            "--gap-id",
            "g",
            "--reason",
            "r",
        ])
        .output()
        .unwrap();
    assert!(gap.status.success(), "{gap:?}");
    for args in [&["session-report"][..], &["session-report", "--last"][..]] {
        let (output, terminal) = terminal_output(
            false,
            |command| {
                command
                    .args(["--progress", "always", "--db"])
                    .arg(&db)
                    .args(args)
                    .env("TERM", "xterm-256color")
                    .env_remove("NO_COLOR")
                    .env("LC_ALL", "en_US.UTF-8");
            },
            |_, _, _| {},
        );
        assert!(output.status.success(), "{args:?}: {terminal}");
        assert!(
            terminal.contains("DevMap session: \u{1b}[1;36m0\u{1b}[0m queries"),
            "devmap {args:?} bypassed the checked writer: {terminal:?}"
        );
    }
    fs::remove_dir_all(root).expect("remove owned fixture");
}
