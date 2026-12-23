//! Live binary probes for `devmap`, `dcstore`, `dcverify`, `dcgrep`, and
//! `waylode-mcp` (plus legacy `gitpulse-mcp`).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::owner::OwnerSchemas;
use crate::{Row, Verdict};

const MAX_RESPONSE_BYTES: usize = 1_048_576;
/// Bounds on one command-line probe. `doctor` and `status` read a real index,
/// so the deadline is generous; it exists so a hung binary cannot hang the check.
const PROBE_BOUNDS: dc_proc::Bounds = dc_proc::Bounds {
    deadline: Duration::from_secs(60),
    stdout_cap: 8 * MAX_RESPONSE_BYTES,
    stderr_cap: MAX_RESPONSE_BYTES,
};
const MANIFEST_URI: &str = "waylode://server/manifest";
const LEGACY_MANIFEST_URI: &str = "gitpulse://server/manifest";

/// Runs one probe to completion. A cut-off answer is an error, not an answer.
fn run_probe(command: &mut Command) -> Result<dc_proc::Captured, String> {
    let out = dc_proc::run_bounded(command, PROBE_BOUNDS).map_err(|e| e.to_string())?;
    if out.stdout_truncated {
        return Err(format!(
            "the answer was cut off (limit {} bytes)",
            PROBE_BOUNDS.stdout_cap
        ));
    }
    Ok(out)
}

/// Parsed schema numbers reported by `devmap`.
#[derive(Debug, Clone, Default)]
pub struct DevmapProbe {
    pub available: bool,
    pub store: Option<i64>,
    pub extract: Option<i64>,
    pub lease: Option<i64>,
    pub code_graph: Option<i64>,
    pub host_contract: Option<i64>,
    pub csr_graph: Option<i64>,
    pub resolution_reuse_epoch: Option<i64>,
    pub version_line: String,
    pub source: &'static str,
    pub reason: Option<String>,
}

/// Extracts a standalone `<label> <digits>` token from a `devmap --version` line.
/// Rejects glued tokens (like `/tmp/extract schema 102/bin` or `format 2a`) and
/// conflicting duplicate occurrences.
pub fn parse_version_token(line: &str, label: &str) -> Option<i64> {
    let lower_line = line.to_ascii_lowercase();
    let lower_label = label.to_ascii_lowercase();
    let needle = format!("{lower_label} ");
    let bytes = lower_line.as_bytes();
    let mut found: Vec<i64> = Vec::new();
    let mut pos = 0;

    while let Some(rel) = lower_line[pos..].find(&needle) {
        let abs = pos + rel;
        pos = abs + needle.len();

        // Check left boundary: not glued to word/path chars
        if abs > 0 {
            let prev = bytes[abs - 1];
            if prev.is_ascii_alphanumeric()
                || matches!(prev, b'_' | b'.' | b'/' | b'\\' | b'~' | b'-')
            {
                continue;
            }
        }

        let rest = &lower_line[abs + needle.len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            continue;
        }
        let next = rest.as_bytes().get(digits.len()).copied();
        let valid_right = match next {
            None => true,
            Some(b) => b.is_ascii_whitespace() || matches!(b, b',' | b';' | b')'),
        };
        if !valid_right {
            continue;
        }
        if let Ok(n) = digits.parse::<i64>() {
            found.push(n);
        }
    }

    let first = *found.first()?;
    if found.iter().all(|&v| v == first) {
        Some(first)
    } else {
        None
    }
}

/// Probes `devmap status --json --progress never` for `host_contract_version`.
fn probe_status_host_contract(bin: &Path, cwd: Option<&Path>) -> Option<i64> {
    let mut status_cmd = Command::new(bin);
    status_cmd.args(["status", "--json", "--progress", "never"]);
    if let Some(dir) = cwd
        && dir.is_dir()
    {
        status_cmd.current_dir(dir);
    }
    let st_out = run_probe(&mut status_cmd).ok()?;
    if !st_out.status.success() {
        return None;
    }
    let parsed = serde_json::from_slice::<Value>(&st_out.stdout).ok()?;
    parsed["host_contract_version"].as_i64()
}

/// Probes a `devmap` executable for `store`, `extract`, `lease`, and `host_contract` schemas.
pub fn probe_devmap(bin: &Path, cwd: Option<&Path>) -> DevmapProbe {
    let mut doctor_cmd = Command::new(bin);
    doctor_cmd.args(["doctor", "--json"]);
    if let Some(dir) = cwd
        && dir.is_dir()
    {
        doctor_cmd.current_dir(dir);
    }
    if let Ok(out) = run_probe(&mut doctor_cmd)
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(last_line) = stdout.trim().lines().last()
            && let Ok(parsed) = serde_json::from_str::<Value>(last_line)
            && let Some(expected) = parsed["expected_schema_version"].as_i64()
        {
            let ver_out = run_probe(Command::new(bin).arg("--version")).ok();
            let ver_text = ver_out
                .as_ref()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let extract = parse_version_token(&ver_text, "extract schema");
            let lease = parse_version_token(&ver_text, "stack lease format");
            let code_graph = parsed["code_graph_schema_version"].as_i64();
            let host_contract = parsed["host_contract_version"]
                .as_i64()
                .or_else(|| probe_status_host_contract(bin, cwd));
            let csr_graph = parsed["csr_graph_version"].as_i64();
            let resolution_reuse_epoch = parsed["resolution_reuse_epoch"]
                .as_i64()
                .or_else(|| {
                    parsed["resolution_reuse_epoch"]
                        .as_str()
                        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|s| s.parse::<i64>().ok())
                })
                .or_else(|| parse_version_token(&ver_text, "resolution reuse epoch"));
            let version = parsed["version"].as_str().unwrap_or("?");
            return DevmapProbe {
                available: true,
                store: Some(expected),
                extract,
                lease,
                code_graph,
                host_contract,
                csr_graph,
                resolution_reuse_epoch,
                version_line: format!(
                    "doctor expected_schema_version {expected} (code_graph {}, host_contract {}, csr_graph {}, resolution_reuse_epoch {}, version {version})",
                    code_graph
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                    host_contract
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                    csr_graph
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                    resolution_reuse_epoch
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".to_string())
                ),
                source: "doctor",
                reason: None,
            };
        }
    }

    let ver_out = match run_probe(Command::new(bin).arg("--version")) {
        Ok(o) => o,
        Err(err) => {
            return DevmapProbe {
                available: false,
                reason: Some(err),
                ..Default::default()
            };
        }
    };
    if !ver_out.status.success() {
        let stderr = String::from_utf8_lossy(&ver_out.stderr).trim().to_string();
        return DevmapProbe {
            available: false,
            reason: Some(if stderr.is_empty() {
                "devmap --version failed".to_string()
            } else {
                stderr
            }),
            ..Default::default()
        };
    }

    let version_line = String::from_utf8_lossy(&ver_out.stdout).trim().to_string();
    let mut store = parse_version_token(&version_line, "store schema");
    let extract = parse_version_token(&version_line, "extract schema");
    let lease = parse_version_token(&version_line, "stack lease format");
    let code_graph = parse_version_token(&version_line, "code graph schema");
    let mut host_contract = parse_version_token(&version_line, "host contract");
    let csr_graph = parse_version_token(&version_line, "csr graph");
    let resolution_reuse_epoch = parse_version_token(&version_line, "resolution reuse epoch");

    // Fallback to `devmap status --json --progress never` for store schema and host_contract_version
    let mut status_cmd = Command::new(bin);
    status_cmd.args(["status", "--json", "--progress", "never"]);
    if let Some(dir) = cwd
        && dir.is_dir()
    {
        status_cmd.current_dir(dir);
    }
    if let Ok(st_out) = run_probe(&mut status_cmd)
        && st_out.status.success()
        && let Ok(parsed) = serde_json::from_slice::<Value>(&st_out.stdout)
    {
        if let Some(v) = parsed["expected_schema_version"].as_i64() {
            store = Some(v);
        } else if store.is_none()
            && let Some(v) = parsed["schema_version"].as_i64()
        {
            store = Some(v);
        }
        if let Some(v) = parsed["host_contract_version"].as_i64() {
            host_contract = Some(v);
        }
    }

    if store.is_none() {
        return DevmapProbe {
            available: false,
            reason: Some(format!("could not parse schema from: {version_line}")),
            ..Default::default()
        };
    }

    DevmapProbe {
        available: true,
        store,
        extract,
        lease,
        code_graph,
        host_contract,
        csr_graph,
        resolution_reuse_epoch,
        version_line,
        source: "version",
        reason: None,
    }
}

/// Evaluates a `devmap` binary against compiled-in `OwnerSchemas`.
pub fn devmap_row(bin: Option<&Path>, cwd: Option<&Path>, owner: &OwnerSchemas) -> Row {
    let reader = "devmap (PATH)".to_string();
    let Some(path) = bin else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "not on PATH".to_string(),
        };
    };
    let probe = probe_devmap(path, cwd);
    if !probe.available {
        return Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: probe
                .reason
                .unwrap_or_else(|| "devmap unavailable".to_string()),
        };
    }

    let pairs = [
        ("devmap store", probe.store, owner.store),
        ("devmap-extract", probe.extract, owner.extract),
        ("stack lease", probe.lease, owner.lease),
        ("host contract", probe.host_contract, owner.host_contract),
        ("csr graph", probe.csr_graph, owner.csr_graph),
        (
            "resolution reuse epoch",
            probe.resolution_reuse_epoch,
            owner.resolution_reuse_epoch,
        ),
    ];
    judge_pairs(reader, &pairs, None)
}

/// Probes a JSON `--version` binary (`dcstore`, `dcverify`, `dcgrep`).
fn probe_json_version(bin: &Path) -> Result<Value, String> {
    let out = run_probe(Command::new(bin).arg("--version"))
        .map_err(|e| format!("{} --version failed: {e}", bin.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("{} --version failed: {stderr}", bin.display()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout.trim().lines().last().unwrap_or("");
    serde_json::from_str::<Value>(last)
        .map_err(|_| format!("{} --version is not JSON", bin.display()))
}

pub fn dcstore_row(bin: Option<&Path>, owner: &OwnerSchemas) -> Row {
    let reader = "dcstore (PATH)".to_string();
    let Some(path) = bin else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "not on PATH".to_string(),
        };
    };
    let parsed = match probe_json_version(path) {
        Ok(v) => v,
        Err(err) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: err,
            };
        }
    };
    let pairs = [
        (
            "dc-store",
            parsed["schema_version"].as_i64(),
            owner.dc_store,
        ),
        (
            "workbench",
            parsed["workbench_schema"].as_i64(),
            owner.workbench,
        ),
    ];
    judge_pairs(reader, &pairs, None)
}

pub fn dcverify_row(bin: Option<&Path>, owner: &OwnerSchemas) -> Row {
    let reader = "dcverify (PATH)".to_string();
    let Some(path) = bin else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "not on PATH".to_string(),
        };
    };
    let parsed = match probe_json_version(path) {
        Ok(v) => v,
        Err(err) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: err,
            };
        }
    };
    let pairs = [(
        "dc-verify",
        parsed["schema_version"].as_i64(),
        owner.dc_verify,
    )];
    judge_pairs(reader, &pairs, None)
}

pub fn dcgrep_row(bin: Option<&Path>, owner: &OwnerSchemas) -> Row {
    let reader = "dcgrep (PATH)".to_string();
    let Some(path) = bin else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "not on PATH".to_string(),
        };
    };
    let parsed = match probe_json_version(path) {
        Ok(v) => v,
        Err(err) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: err,
            };
        }
    };
    let pairs = [
        ("dc-grep", parsed["schema_version"].as_i64(), owner.dc_grep),
        (
            "dc-grep cache",
            parsed["cache_schema"].as_i64(),
            owner.dc_grep_cache,
        ),
    ];
    judge_pairs(reader, &pairs, None)
}

/// Manifest identity returned by a `waylode-mcp` / `gitpulse-mcp` server.
#[derive(Debug, Clone, Default)]
pub struct McpManifest {
    pub store: Option<i64>,
    pub dc_store: Option<i64>,
    pub workbench: Option<i64>,
    pub extract: Option<i64>,
    pub lease: Option<i64>,
    pub csr_graph: Option<i64>,
    pub resolution_reuse_epoch: Option<i64>,
    pub error: Option<String>,
}

fn parse_mcp_manifest_message(msg: &Value, accept_legacy_uri: bool) -> McpManifest {
    let Some(contents) = msg["result"]["contents"].as_array() else {
        return McpManifest {
            error: Some("server did not return its manifest resource".to_string()),
            ..Default::default()
        };
    };
    if contents.len() != 1 {
        return McpManifest {
            error: Some("server did not return its manifest resource".to_string()),
            ..Default::default()
        };
    }
    let content = &contents[0];
    let uri = content["uri"].as_str().unwrap_or("");
    let valid_uri = uri == MANIFEST_URI || (accept_legacy_uri && uri == LEGACY_MANIFEST_URI);
    let mime = content["mimeType"].as_str().unwrap_or("");
    let Some(text) = content["text"].as_str() else {
        return McpManifest {
            error: Some("server manifest is missing or truncated".to_string()),
            ..Default::default()
        };
    };
    if !valid_uri || mime != "application/json" {
        return McpManifest {
            error: Some("server manifest is missing or truncated".to_string()),
            ..Default::default()
        };
    }
    let manifest: Value = match serde_json::from_str::<Value>(text) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            return McpManifest {
                error: Some("server manifest is not an object".to_string()),
                ..Default::default()
            };
        }
        Err(_) => {
            return McpManifest {
                error: Some("server manifest is invalid JSON".to_string()),
                ..Default::default()
            };
        }
    };
    let pos_int = |key: &str| manifest[key].as_i64().filter(|&n| n > 0);
    let store = pos_int("storeSchemaVersion");
    if store.is_none() {
        return McpManifest {
            error: Some("server manifest has no valid storeSchemaVersion".to_string()),
            ..Default::default()
        };
    }
    McpManifest {
        store,
        dc_store: pos_int("dcStoreSchemaVersion"),
        workbench: pos_int("workbenchSchemaVersion"),
        extract: pos_int("extractionSchemaVersion"),
        lease: pos_int("stackLeaseFormatVersion"),
        csr_graph: pos_int("csrGraphVersion"),
        resolution_reuse_epoch: pos_int("resolutionReuseEpoch"),
        error: None,
    }
}

/// Probes an installed `waylode-mcp` (or legacy `gitpulse-mcp`) server over
/// stdio JSON-RPC with a bounded timeout and response cap.
pub fn probe_mcp_server(bin: &Path, timeout: Duration, accept_legacy_uri: bool) -> McpManifest {
    let mut command = Command::new(bin);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match dc_proc::spawn_bounded(&mut command, timeout) {
        Ok(c) => c,
        Err(err) => {
            return McpManifest {
                error: Some(err.to_string()),
                ..Default::default()
            };
        }
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return McpManifest {
            error: Some("could not open server stdin".to_string()),
            ..Default::default()
        };
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return McpManifest {
            error: Some("could not open server stdout".to_string()),
            ..Default::default()
        };
    };

    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut total_bytes = 0usize;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(n) => {
                    total_bytes += n;
                    if total_bytes > MAX_RESPONSE_BYTES {
                        let _ = tx.send(Err(format!(
                            "identity response exceeded {MAX_RESPONSE_BYTES} bytes"
                        )));
                        break;
                    }
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err.to_string()));
                    break;
                }
            }
        }
    });

    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "dc-parity", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let _ = writeln!(stdin, "{init_req}");
    let _ = stdin.flush();

    let deadline = Instant::now() + timeout;
    let mut got_version = false;
    let mut requested_manifest = false;
    let mut requested_legacy = false;

    let result = loop {
        let now = Instant::now();
        if now >= deadline {
            break McpManifest {
                error: Some(format!(
                    "no complete identity response within {}ms",
                    timeout.as_millis()
                )),
                ..Default::default()
            };
        }
        let remaining = deadline - now;
        match rx.recv_timeout(remaining) {
            Ok(Ok(line)) => {
                let trimmed = line.trim();
                if !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if !got_version && msg["id"] == 1 {
                    if msg["result"]["serverInfo"]["version"].is_string() {
                        got_version = true;
                        if !requested_manifest {
                            requested_manifest = true;
                            let notif = serde_json::json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/initialized"
                            });
                            let read_req = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": 2,
                                "method": "resources/read",
                                "params": { "uri": MANIFEST_URI }
                            });
                            let _ = writeln!(stdin, "{notif}");
                            let _ = writeln!(stdin, "{read_req}");
                            let _ = stdin.flush();
                        }
                    }
                    continue;
                }
                if requested_manifest && !requested_legacy && msg["id"] == 2 {
                    let parsed = parse_mcp_manifest_message(&msg, accept_legacy_uri);
                    if parsed.error.is_some() && accept_legacy_uri {
                        requested_legacy = true;
                        let legacy_req = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 3,
                            "method": "resources/read",
                            "params": { "uri": LEGACY_MANIFEST_URI }
                        });
                        let _ = writeln!(stdin, "{legacy_req}");
                        let _ = stdin.flush();
                        continue;
                    }
                    break parsed;
                }
                if requested_legacy && msg["id"] == 3 {
                    break parse_mcp_manifest_message(&msg, true);
                }
            }
            Ok(Err(err)) => {
                break McpManifest {
                    error: Some(err),
                    ..Default::default()
                };
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                break McpManifest {
                    error: Some(format!(
                        "no complete identity response within {}ms",
                        timeout.as_millis()
                    )),
                    ..Default::default()
                };
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break McpManifest {
                    error: Some(if got_version {
                        "server exited without its manifest schema identity".to_string()
                    } else {
                        "server exited without a usable initialize response".to_string()
                    }),
                    ..Default::default()
                };
            }
        }
    };

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    result
}

pub fn mcp_server_row(
    reader: String,
    bin: Option<&Path>,
    absent_msg: &str,
    timeout: Duration,
    accept_legacy_uri: bool,
    owner: &OwnerSchemas,
) -> Row {
    let Some(path) = bin else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: absent_msg.to_string(),
        };
    };
    if !path.exists() {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: absent_msg.to_string(),
        };
    }
    let probe = probe_mcp_server(path, timeout, accept_legacy_uri);
    if let Some(err) = probe.error
        && probe.store.is_none()
    {
        return Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: format!("{}: {err}", path.display()),
        };
    }
    let pairs = [
        ("devmap store", probe.store, owner.store),
        ("dc-store", probe.dc_store, owner.dc_store),
        ("workbench", probe.workbench, owner.workbench),
        ("devmap-extract", probe.extract, owner.extract),
        ("stack lease", probe.lease, owner.lease),
        ("csr graph", probe.csr_graph, owner.csr_graph),
        (
            "resolution reuse epoch",
            probe.resolution_reuse_epoch,
            owner.resolution_reuse_epoch,
        ),
    ];
    let note = if probe.lease.is_none() {
        Some("the MCP server manifest does not name its stack lease format")
    } else {
        None
    };
    judge_pairs(reader, &pairs, note)
}

/// Shared verdict judge for a set of `(label, actual, expected)` schema pairs.
/// Known mismatches (`Stale`) always outrank missing fields (`Unverifiable`).
pub fn judge_pairs(reader: String, pairs: &[(&str, Option<i64>, i64)], note: Option<&str>) -> Row {
    let mut differs = Vec::new();
    let mut missing = Vec::new();
    let mut matched = Vec::new();

    for &(label, actual, expected) in pairs {
        match actual {
            Some(v) if v == expected => matched.push(format!("{label} {v}")),
            Some(v) => differs.push(format!("{label} {v}, DevCouncil writes {expected}")),
            None => missing.push(label),
        }
    }

    let with_note = |base: String| match note {
        Some(n) => format!("{base} ({n})"),
        None => base,
    };

    if !differs.is_empty() {
        let mut parts = differs;
        if !missing.is_empty() {
            parts.push(format!("does not report {}", missing.join(", ")));
        }
        return Row {
            reader,
            verdict: Verdict::Stale,
            detail: with_note(parts.join("; ")),
        };
    }
    if !missing.is_empty() {
        return Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: with_note(format!("does not report {}", missing.join(", "))),
        };
    }
    Row {
        reader,
        verdict: Verdict::Match,
        detail: with_note(matched.join(", ")),
    }
}

/// Resolves an executable name on `PATH` without shelling out to `which`.
pub fn resolve_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let candidates: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), name.to_string()]
    } else {
        vec![name.to_string()]
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for candidate in &candidates {
            let full = dir.join(candidate);
            if is_executable(&full) {
                return Some(full);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}
