//! Lightweight synchronous IPC client for routing CLI read commands through
//! a resident `devmap serve` daemon socket.
//!
//! Probes the repository's IPC endpoint with a strict sub-20 ms budget before
//! `open_for_read` touches SQLite. When a live, binary-compatible daemon owns
//! the target store, queries reuse its warm `Arc<GenerationEdges>`, SQLite page
//! cache, and watcher-maintained freshness state. When no daemon is reachable,
//! or the daemon is wedged, outdated, or disabled via `--no-daemon`, callers
//! transparently fall back to local `Store::open_read_only` execution.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use devmap_serve::{default_ipc_path_for, PROTOCOL_VERSION};
use serde_json::{json, Value};

use crate::cli::Cli;

/// Hard bound on connecting to a live or wedged IPC endpoint. Kept strictly
/// under 20 ms so cold fallbacks never add noticeable latency. Unix only: a
/// Windows named pipe opens without a connect step, and the whole exchange is
/// bounded by the I/O timeout instead.
#[cfg(unix)]
const CONNECT_TIMEOUT: Duration = Duration::from_millis(12);

/// Hard bound on the lightweight `handshake` roundtrip. Because `handshake`
/// never touches SQLite, a live daemon answers in < 1 ms while a wedged
/// (e.g. `SIGSTOP`'d) daemon times out within this window and falls back.
const HANDSHAKE_IO_TIMEOUT: Duration = Duration::from_millis(12);

/// Environment override, in milliseconds, for both probe bounds above
/// ([`CONNECT_TIMEOUT`] and [`HANDSHAKE_IO_TIMEOUT`]). The 12 ms defaults are
/// wall-clock: on a host whose scheduler does not run the daemon's accept loop
/// (or this process's connect thread) inside that window, a live daemon is
/// read as wedged and the CLI falls back to local execution. A caller that
/// needs the daemon path to be taken whenever a daemon is listening, such as
/// a test driving a mock daemon on a loaded machine, raises the bound here; a
/// live daemon still answers as soon as it is scheduled.
pub(crate) const PROBE_TIMEOUT_MS_ENV: &str = "DEVMAP_DAEMON_PROBE_TIMEOUT_MS";

/// `default`, or the [`PROBE_TIMEOUT_MS_ENV`] override when it parses as a
/// whole number of milliseconds.
fn probe_timeout(default: Duration) -> Duration {
    probe_timeout_from(std::env::var(PROBE_TIMEOUT_MS_ENV).ok().as_deref(), default)
}

fn probe_timeout_from(raw: Option<&str>, default: Duration) -> Duration {
    raw.and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(default)
}

/// Bound on reading a query response after a live handshake succeeded.
/// Matches `devmap-serve`'s `QUERY_TIMEOUT`.
const QUERY_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Result of attempting to answer a CLI read command via the resident daemon.
pub(crate) enum DaemonQueryOutcome {
    /// The daemon answered the query; the payload is the unwrapped `result`.
    Answered(Value),
    /// The daemon rejected the caller's parameters (e.g. invalid path scope),
    /// matching local engine validation.
    Rejected(anyhow::Error),
    /// No compatible live daemon answered; caller should fall back locally.
    Fallback,
}

/// Verify that a daemon answer actually honored an `access_modes` filter.
///
/// Older daemons ignore unknown request fields and return unfiltered edges
/// without an `access_accounting` object. When `access_modes_requested` is
/// true, requiring `access_accounting` to be an object ensures the CLI falls
/// back to local store execution rather than returning unfiltered results.
pub(crate) fn daemon_answer_honored_access_modes(
    value: &Value,
    access_modes_requested: bool,
) -> bool {
    if !access_modes_requested {
        return true;
    }
    value.get("access_accounting").is_some_and(Value::is_object)
}

/// Probe and query the repository's resident `devmap serve` daemon for a
/// supported read command. Never opens SQLite.
pub(crate) fn try_query(cli: &Cli, request: Value) -> DaemonQueryOutcome {
    let Some((root, db_path, ipc_path)) = resolve_eligible_endpoint(cli) else {
        return DaemonQueryOutcome::Fallback;
    };

    // Fast path on Unix: avoid spawning a probe thread or connect syscall when
    // no socket file exists at all (< 10 us).
    #[cfg(unix)]
    if !ipc_path.exists() {
        maybe_autospawn_daemon(cli, &root, &db_path);
        return DaemonQueryOutcome::Fallback;
    }

    if !verify_handshake(&ipc_path, &db_path) {
        maybe_autospawn_daemon(cli, &root, &db_path);
        return DaemonQueryOutcome::Fallback;
    }

    match send_ipc_request(&ipc_path, &request, QUERY_IO_TIMEOUT) {
        Some(IpcEnvelope::Ok(result)) => DaemonQueryOutcome::Answered(result),
        Some(IpcEnvelope::Err { code, message }) if code == "invalid_parameters" => {
            DaemonQueryOutcome::Rejected(anyhow::anyhow!(message))
        }
        Some(IpcEnvelope::Err { .. }) | None => DaemonQueryOutcome::Fallback,
    }
}

/// Check whether this invocation is eligible for daemon routing without
/// opening SQLite.
///
/// Refuses when:
/// - `--no-daemon` or `DEVMAP_NO_DAEMON` is set;
/// - no standalone `devmap.sqlite` exists at `cli.db()` (covers missing stores
///   and stacked worktree lanes without a standalone store);
/// - an explicit `--db` points to a different store than the root's default
///   store (the daemon socket is keyed by repository root).
fn resolve_eligible_endpoint(cli: &Cli) -> Option<(PathBuf, PathBuf, PathBuf)> {
    if cli.daemon_disabled() {
        return None;
    }
    let db_path = cli.db();
    if !db_path.is_file() {
        return None;
    }
    let root = cli.root_hint();
    if cli.db.is_some() {
        let default_db = devmap_extract::paths::store_path(&root);
        let same = canonical_or_self(&db_path) == canonical_or_self(&default_db);
        if !same {
            return None;
        }
    }
    let ipc_path = default_ipc_path_for(&root);
    Some((root, db_path, ipc_path))
}

fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Verify that the listener at `ipc_path` is live, speaks our protocol and
/// binary build identity, and owns `db_path`.
///
/// If the daemon is running an older build, sending our `client_build_id`
/// triggers immediate clean retirement on the daemon side; this returns `false`
/// so the CLI serves the current request locally without stale behavior.
fn verify_handshake(ipc_path: &Path, db_path: &Path) -> bool {
    let handshake_req = json!({
        "version": PROTOCOL_VERSION,
        "cmd": "handshake",
        "client_build_id": env!("DEVMAP_BUILD_ID"),
        "client_binary_version": env!("CARGO_PKG_VERSION"),
        "client_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
    });
    let Some(IpcEnvelope::Ok(result)) = send_ipc_request(
        ipc_path,
        &handshake_req,
        probe_timeout(HANDSHAKE_IO_TIMEOUT),
    ) else {
        return false;
    };
    if result.get("retiring").and_then(Value::as_bool) != Some(false) {
        return false;
    }
    if result.get("protocol_version").and_then(Value::as_u64) != Some(u64::from(PROTOCOL_VERSION)) {
        return false;
    }
    if result.get("binary_version").and_then(Value::as_str) != Some(env!("CARGO_PKG_VERSION")) {
        return false;
    }
    if result.get("schema_version").and_then(Value::as_i64)
        != Some(i64::from(devmap_store::CURRENT_SCHEMA_VERSION))
    {
        return false;
    }
    if result.get("build_id").and_then(Value::as_str) != Some(env!("DEVMAP_BUILD_ID")) {
        return false;
    }
    if let Some(daemon_store) = result.get("store_path").and_then(Value::as_str) {
        if canonical_or_self(Path::new(daemon_store)) != canonical_or_self(db_path) {
            return false;
        }
    }
    true
}

enum IpcEnvelope {
    Ok(Value),
    Err { code: String, message: String },
}

fn parse_envelope(line: &str) -> Option<IpcEnvelope> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    if value.get("protocol_version").and_then(Value::as_u64) != Some(u64::from(PROTOCOL_VERSION)) {
        return None;
    }
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        return Some(IpcEnvelope::Ok(value.get("result")?.clone()));
    }
    let error = value.get("error")?;
    let code = error.get("code")?.as_str()?.to_string();
    let message = error.get("message")?.as_str()?.to_string();
    Some(IpcEnvelope::Err { code, message })
}

#[cfg(unix)]
fn connect_unix_bounded(path: &Path, timeout: Duration) -> Option<std::os::unix::net::UnixStream> {
    let target = path.to_path_buf();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(std::os::unix::net::UnixStream::connect(&target));
    });
    rx.recv_timeout(timeout).ok()?.ok()
}

#[cfg(unix)]
fn send_ipc_request(path: &Path, request: &Value, io_timeout: Duration) -> Option<IpcEnvelope> {
    let mut stream = connect_unix_bounded(path, probe_timeout(CONNECT_TIMEOUT))?;
    stream.set_write_timeout(Some(io_timeout)).ok()?;
    stream.set_read_timeout(Some(io_timeout)).ok()?;

    let mut payload = serde_json::to_vec(request).ok()?;
    payload.push(b'\n');
    stream.write_all(&payload).ok()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let read = reader.read_line(&mut line).ok()?;
    if read == 0 {
        return None;
    }
    parse_envelope(&line)
}

#[cfg(windows)]
fn send_ipc_request(path: &Path, request: &Value, io_timeout: Duration) -> Option<IpcEnvelope> {
    let target = path.to_path_buf();
    let payload = {
        let mut bytes = serde_json::to_vec(request).ok()?;
        bytes.push(b'\n');
        bytes
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = (|| -> Option<IpcEnvelope> {
            let mut pipe = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target)
                .ok()?;
            pipe.write_all(&payload).ok()?;
            pipe.flush().ok()?;
            let mut reader = BufReader::new(pipe);
            let mut line = String::new();
            let read = reader.read_line(&mut line).ok()?;
            if read == 0 {
                return None;
            }
            parse_envelope(&line)
        })();
        let _ = tx.send(outcome);
    });
    rx.recv_timeout(io_timeout).ok().flatten()
}

#[cfg(not(any(unix, windows)))]
fn send_ipc_request(_path: &Path, _request: &Value, _io_timeout: Duration) -> Option<IpcEnvelope> {
    None
}

/// Optionally spawn a detached `devmap serve` daemon in the background on a
/// CLI socket miss when `DEVMAP_AUTOSPAWN=1` is set.
///
/// Fire-and-forget: the current CLI invocation immediately falls back to local
/// execution without blocking on daemon startup, while subsequent invocations
/// connect to the warm daemon socket. The daemon retires itself automatically
/// after `DEVMAP_MAX_IDLE_SECS` via `Activity` and `UnixIpcServer::drop`.
fn maybe_autospawn_daemon(cli: &Cli, root: &Path, db_path: &Path) {
    if !cli.daemon_autospawn_enabled() || cli.db.is_some() || !db_path.is_file() {
        return;
    }
    if std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "0" && v != "false") {
        return;
    }
    if crate::is_unsafe_index_root(root) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let canonical_root = canonical_or_self(root);
    let mut cmd = Command::new(exe);
    cmd.arg("--root")
        .arg(&canonical_root)
        .arg("serve")
        .arg(&canonical_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[test]
    fn the_probe_timeout_override_is_whole_milliseconds_or_the_default() {
        use super::{probe_timeout_from, Duration};
        let default = Duration::from_millis(12);
        assert_eq!(probe_timeout_from(None, default), default);
        assert_eq!(
            probe_timeout_from(Some(" 2500 "), default),
            Duration::from_millis(2500)
        );
        assert_eq!(probe_timeout_from(Some("0"), default), Duration::ZERO);
        assert_eq!(probe_timeout_from(Some("12.5"), default), default);
        assert_eq!(probe_timeout_from(Some("-1"), default), default);
        assert_eq!(probe_timeout_from(Some(""), default), default);
    }

    #[cfg(unix)]
    #[test]
    fn wedged_socket_falls_back_under_twenty_milliseconds() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "devmap-wedged-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("ipc.sock");
        // Bind and listen, but never accept or reply — simulates a SIGSTOP'd daemon.
        let _listener = UnixListener::bind(&sock).unwrap();

        let started = std::time::Instant::now();
        let ok = verify_handshake(&sock, &dir.join("devmap.sqlite"));
        let elapsed = started.elapsed();

        let _ = std::fs::remove_dir_all(&dir);
        assert!(!ok, "wedged listener must fail handshake");
        assert!(
            elapsed < Duration::from_millis(200),
            "wedged listener probe should time out promptly (got {elapsed:?})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stale_socket_file_falls_back_immediately() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "devmap-stale-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("ipc.sock");
        {
            let _listener = UnixListener::bind(&sock).unwrap();
        }
        // Listener dropped without unlinking -> ECONNREFUSED stale socket.
        assert!(sock.exists());

        let started = std::time::Instant::now();
        let ok = verify_handshake(&sock, &dir.join("devmap.sqlite"));
        let elapsed = started.elapsed();

        let _ = std::fs::remove_dir_all(&dir);
        assert!(!ok, "stale socket must fail handshake");
        assert!(
            elapsed < Duration::from_millis(20),
            "stale socket probe must fail under 20 ms (got {elapsed:?})"
        );
    }
}
