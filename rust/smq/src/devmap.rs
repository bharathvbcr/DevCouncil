//! Bounded subprocess IPC adapter for `devmap --json merge-queue-plan` and `devmap --json affected`.
//!
//! Enforces strict, version-checked, fail-closed JSON schema validation so schema drift
//! in `devmap` never causes silent unverified merges.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Maximum stdout or stderr bytes captured from a `devmap` subprocess (16 MiB).
pub const MAX_DEVMAP_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// Default wall-clock timeout for a `devmap` subprocess call.
pub const DEFAULT_DEVMAP_TIMEOUT: Duration = Duration::from_secs(30);
/// Supported explicit `schema_version` values if `devmap` emits one.
pub const SUPPORTED_SCHEMA_VERSION: u64 = 1;

/// Errors returned by the `devmap` IPC adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevmapError {
    /// Failed to spawn `devmap` (e.g. binary not found on PATH).
    SpawnFailed(String),
    /// Subprocess exceeded wall-clock timeout.
    TimedOut { timeout_secs: u64 },
    /// Output exceeded bounded byte limit.
    OutputTooLarge { max_bytes: usize },
    /// Subprocess exited with an unexpected exit code or emitted a JSON error envelope.
    UnexpectedExit { code: Option<i32>, message: String },
    /// JSON failed to parse or violated the expected contract (fail-closed).
    SchemaMismatch(String),
}

impl fmt::Display for DevmapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed(msg) => write!(f, "failed to spawn devmap: {msg}"),
            Self::TimedOut { timeout_secs } => {
                write!(f, "devmap timed out after {timeout_secs}s")
            }
            Self::OutputTooLarge { max_bytes } => {
                write!(f, "devmap output exceeded {max_bytes} bytes")
            }
            Self::UnexpectedExit { code, message } => {
                write!(f, "devmap exited unexpectedly ({code:?}): {message}")
            }
            Self::SchemaMismatch(msg) => {
                write!(f, "devmap JSON schema mismatch (fail-closed): {msg}")
            }
        }
    }
}

impl std::error::Error for DevmapError {}

/// One zero-conflict compatible batch returned by `devmap --json merge-queue-plan`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompatibleBatch {
    pub batch_index: usize,
    pub targets: Vec<String>,
    pub max_risk_score: u64,
    pub total_risk_score: u64,
}

/// Validated subset of `devmap --json merge-queue-plan` output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeQueuePlanReport {
    pub status: String,
    pub verified: bool,
    pub csr_graph_available: bool,
    pub base_head_sha: Option<String>,
    pub degraded_reason: Option<String>,
    pub has_conflicts: Option<bool>,
    pub targets_requested: usize,
    pub targets_analyzed: usize,
    pub recommended_order: Vec<String>,
    pub compatible_batches: Vec<CompatibleBatch>,
}

/// Structured result of `devmap --json merge-queue-plan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanOutcome {
    /// Exit code `0`, `status == "clean"`, `verified == true`.
    Clean(MergeQueuePlanReport),
    /// Exit code `1`, `status == "conflicts"`, `verified == true`.
    Conflicts(MergeQueuePlanReport),
    /// Exit code `2`, `status == "degraded"`.
    Degraded {
        reason: String,
        report: MergeQueuePlanReport,
    },
}

/// Validated result of `devmap --json affected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AffectedOutcome {
    /// Resolved list of affected test file paths.
    Selected(Vec<String>),
    /// Resolution unavailable, incomplete, or schema mismatch: caller must run default/all tests.
    FallbackAll { reason: String },
}

/// Client for invoking `devmap` over bounded subprocess IPC.
#[derive(Debug, Clone)]
pub struct DevmapClient {
    bin: PathBuf,
    timeout: Duration,
    max_output_bytes: usize,
}

impl DevmapClient {
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            timeout: DEFAULT_DEVMAP_TIMEOUT,
            max_output_bytes: MAX_DEVMAP_OUTPUT_BYTES,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Invokes `devmap --json merge-queue-plan [--base-ref <base>] <targets...>`.
    pub fn merge_queue_plan(
        &self,
        repo_root: &Path,
        base_ref: Option<&str>,
        targets: &[String],
    ) -> Result<PlanOutcome, DevmapError> {
        if targets.is_empty() {
            return Err(DevmapError::SchemaMismatch(
                "merge-queue-plan requires at least one target".to_string(),
            ));
        }

        let mut args: Vec<String> = vec![
            "--root".to_string(),
            repo_root.to_string_lossy().into_owned(),
            "--json".to_string(),
            "merge-queue-plan".to_string(),
        ];
        if let Some(base) = base_ref {
            args.push("--base-ref".to_string());
            args.push(base.to_string());
        }
        args.extend(targets.iter().cloned());

        let out = self.run_bounded(repo_root, &args)?;
        parse_merge_queue_plan_output(out.exit_code, &out.stdout, &out.stderr)
    }

    /// Invokes `devmap --json affected <files...>`.
    pub fn affected_tests(
        &self,
        repo_root: &Path,
        changed_files: &[String],
    ) -> Result<AffectedOutcome, DevmapError> {
        if changed_files.is_empty() {
            return Ok(AffectedOutcome::Selected(Vec::new()));
        }

        let mut args: Vec<String> = vec![
            "--root".to_string(),
            repo_root.to_string_lossy().into_owned(),
            "--json".to_string(),
            "affected".to_string(),
        ];
        args.extend(changed_files.iter().cloned());

        let out = self.run_bounded(repo_root, &args)?;
        parse_affected_output(out.exit_code, &out.stdout, &out.stderr)
    }

    fn run_bounded(&self, cwd: &Path, args: &[String]) -> Result<SubprocessOutput, DevmapError> {
        let mut child = Command::new(&self.bin)
            .args(args)
            .current_dir(cwd)
            .env("DEVMAP_FILE_LOG", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| DevmapError::SpawnFailed(e.to_string()))?;

        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| DevmapError::SpawnFailed("failed to capture stdout".to_string()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| DevmapError::SpawnFailed("failed to capture stderr".to_string()))?;

        let limit = self.max_output_bytes;
        let stdout_handle = thread::spawn(move || read_bounded(stdout_pipe, limit));
        let stderr_handle = thread::spawn(move || read_bounded(stderr_pipe, limit));

        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if start.elapsed() >= self.timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err(DevmapError::TimedOut {
                            timeout_secs: self.timeout.as_secs(),
                        });
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(DevmapError::SpawnFailed(format!("wait failed: {e}")));
                }
            }
        };

        let stdout = stdout_handle
            .join()
            .map_err(|_| DevmapError::SpawnFailed("stdout reader thread panicked".to_string()))??;
        let stderr = stderr_handle
            .join()
            .map_err(|_| DevmapError::SpawnFailed("stderr reader thread panicked".to_string()))??;

        Ok(SubprocessOutput {
            exit_code: status.code(),
            stdout,
            stderr,
        })
    }
}

struct SubprocessOutput {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> Result<Vec<u8>, DevmapError> {
    let mut buf = Vec::new();
    reader
        .take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| DevmapError::SpawnFailed(format!("read pipe failed: {e}")))?;
    if buf.len() > max_bytes {
        return Err(DevmapError::OutputTooLarge { max_bytes });
    }
    Ok(buf)
}

/// Parses and validates `devmap --json merge-queue-plan` output fail-closed.
pub fn parse_merge_queue_plan_output(
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<PlanOutcome, DevmapError> {
    let stdout_str = std::str::from_utf8(stdout)
        .map_err(|e| DevmapError::SchemaMismatch(format!("non-UTF-8 stdout: {e}")))?
        .trim();

    if stdout_str.is_empty() {
        let stderr_str = String::from_utf8_lossy(stderr).trim().to_string();
        return Err(DevmapError::UnexpectedExit {
            code: exit_code,
            message: if stderr_str.is_empty() {
                "empty stdout from devmap merge-queue-plan".to_string()
            } else {
                stderr_str
            },
        });
    }

    // `devmap --json` guarantees a single JSON line on stdout.
    let first_line = stdout_str.lines().next().unwrap_or("");
    let val: Value = serde_json::from_str(first_line)
        .map_err(|e| DevmapError::SchemaMismatch(format!("invalid JSON on stdout: {e}")))?;

    let obj = val
        .as_object()
        .ok_or_else(|| DevmapError::SchemaMismatch("expected top-level JSON object".to_string()))?;

    // Check for devmap's `--json` error envelope (`{"error": "..."}`).
    if let Some(err_msg) = obj.get("error").and_then(Value::as_str) {
        return Err(DevmapError::UnexpectedExit {
            code: exit_code,
            message: err_msg.to_string(),
        });
    }

    // Version check if `schema_version` is present.
    if let Some(sv) = obj.get("schema_version") {
        match sv.as_u64() {
            Some(v) if v == SUPPORTED_SCHEMA_VERSION => {}
            other => {
                return Err(DevmapError::SchemaMismatch(format!(
                    "unsupported schema_version {other:?} (expected {SUPPORTED_SCHEMA_VERSION})"
                )));
            }
        }
    }

    // Required strict fields.
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| DevmapError::SchemaMismatch("missing string field 'status'".to_string()))?
        .to_string();

    if !matches!(status.as_str(), "clean" | "conflicts" | "degraded") {
        return Err(DevmapError::SchemaMismatch(format!(
            "unknown status value '{status}'"
        )));
    }

    let verified = obj
        .get("verified")
        .and_then(Value::as_bool)
        .ok_or_else(|| DevmapError::SchemaMismatch("missing bool field 'verified'".to_string()))?;

    let csr_graph_available = obj
        .get("csr_graph_available")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            DevmapError::SchemaMismatch("missing bool field 'csr_graph_available'".to_string())
        })?;

    let targets_requested = obj
        .get("targets_requested")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            DevmapError::SchemaMismatch("missing integer field 'targets_requested'".to_string())
        })? as usize;

    let targets_analyzed = obj
        .get("targets_analyzed")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            DevmapError::SchemaMismatch("missing integer field 'targets_analyzed'".to_string())
        })? as usize;

    let has_conflicts = match obj.get("has_conflicts") {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::Null) => None,
        other => {
            return Err(DevmapError::SchemaMismatch(format!(
                "invalid 'has_conflicts' field: {other:?}"
            )));
        }
    };

    let base_head_sha = match obj.get("base_head_sha") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        other => {
            return Err(DevmapError::SchemaMismatch(format!(
                "invalid 'base_head_sha' field: {other:?}"
            )));
        }
    };

    let degraded_reason = match obj.get("degraded_reason") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        other => {
            return Err(DevmapError::SchemaMismatch(format!(
                "invalid 'degraded_reason' field: {other:?}"
            )));
        }
    };

    let recommended_order = match obj.get("recommended_order") {
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| {
                v.as_str().map(str::to_string).ok_or_else(|| {
                    DevmapError::SchemaMismatch(
                        "non-string element in 'recommended_order'".to_string(),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(DevmapError::SchemaMismatch(
                "missing array field 'recommended_order'".to_string(),
            ));
        }
    };

    let batches_val = obj.get("compatible_batches").ok_or_else(|| {
        DevmapError::SchemaMismatch("missing array field 'compatible_batches'".to_string())
    })?;
    let compatible_batches: Vec<CompatibleBatch> = serde_json::from_value(batches_val.clone())
        .map_err(|e| DevmapError::SchemaMismatch(format!("invalid 'compatible_batches': {e}")))?;

    let report = MergeQueuePlanReport {
        status: status.clone(),
        verified,
        csr_graph_available,
        base_head_sha,
        degraded_reason: degraded_reason.clone(),
        has_conflicts,
        targets_requested,
        targets_analyzed,
        recommended_order,
        compatible_batches,
    };

    // Cross-check exit code against reported status (fail-closed on contradictions).
    match (exit_code, status.as_str()) {
        (Some(0), "clean") => {
            if !report.verified || report.has_conflicts == Some(true) {
                return Err(DevmapError::SchemaMismatch(
                    "clean plan must have verified=true and has_conflicts!=true".to_string(),
                ));
            }
            Ok(PlanOutcome::Clean(report))
        }
        (Some(1), "conflicts") => {
            if !report.verified || report.has_conflicts != Some(true) {
                return Err(DevmapError::SchemaMismatch(
                    "conflicts plan must have verified=true and has_conflicts=true".to_string(),
                ));
            }
            Ok(PlanOutcome::Conflicts(report))
        }
        (Some(2), "degraded") | (Some(0), "degraded") => {
            let reason = degraded_reason.unwrap_or_else(|| "devmap reported degraded".to_string());
            Ok(PlanOutcome::Degraded { reason, report })
        }
        (code, st) => Err(DevmapError::SchemaMismatch(format!(
            "exit code {code:?} contradicts report status '{st}'"
        ))),
    }
}

/// Parses and validates `devmap --json affected` output fail-closed.
pub fn parse_affected_output(
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<AffectedOutcome, DevmapError> {
    if exit_code != Some(0) {
        let stderr_str = String::from_utf8_lossy(stderr).trim().to_string();
        return Err(DevmapError::UnexpectedExit {
            code: exit_code,
            message: if stderr_str.is_empty() {
                "devmap affected failed".to_string()
            } else {
                stderr_str
            },
        });
    }

    let stdout_str = std::str::from_utf8(stdout)
        .map_err(|e| DevmapError::SchemaMismatch(format!("non-UTF-8 stdout: {e}")))?
        .trim();

    if stdout_str.is_empty() {
        return Err(DevmapError::SchemaMismatch(
            "empty stdout from devmap affected".to_string(),
        ));
    }

    let first_line = stdout_str.lines().next().unwrap_or("");
    let val: Value = serde_json::from_str(first_line)
        .map_err(|e| DevmapError::SchemaMismatch(format!("invalid JSON on stdout: {e}")))?;

    let obj = val
        .as_object()
        .ok_or_else(|| DevmapError::SchemaMismatch("expected top-level JSON object".to_string()))?;

    if let Some(err_msg) = obj.get("error").and_then(Value::as_str) {
        return Err(DevmapError::UnexpectedExit {
            code: exit_code,
            message: err_msg.to_string(),
        });
    }

    if let Some(sv) = obj.get("schema_version") {
        match sv.as_u64() {
            Some(v) if v == SUPPORTED_SCHEMA_VERSION => {}
            other => {
                return Err(DevmapError::SchemaMismatch(format!(
                    "unsupported schema_version {other:?}"
                )));
            }
        }
    }

    let tests_obj = obj
        .get("tests")
        .and_then(Value::as_object)
        .ok_or_else(|| DevmapError::SchemaMismatch("missing object field 'tests'".to_string()))?;

    // Check `resolution` availability: if unavailable, fail closed to FallbackAll.
    if let Some(resolution) = tests_obj.get("resolution") {
        if let Some(res_obj) = resolution.as_object() {
            if let Some(unavailable) = res_obj
                .get("unavailable")
                .or_else(|| res_obj.get("Unavailable"))
            {
                let reason = unavailable
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("resolution unavailable")
                    .to_string();
                return Ok(AffectedOutcome::FallbackAll { reason });
            }
        } else if let Some(res_str) = resolution.as_str() {
            if res_str.eq_ignore_ascii_case("unavailable") {
                return Ok(AffectedOutcome::FallbackAll {
                    reason: "resolution unavailable".to_string(),
                });
            }
        }
    }

    // If the graph walk was incomplete or truncated, fall back to full tests so nothing is skipped.
    if let Some(reason) = tests_obj.get("walk_incomplete").and_then(Value::as_str) {
        return Ok(AffectedOutcome::FallbackAll {
            reason: format!("walk_incomplete: {reason}"),
        });
    }
    if tests_obj.get("truncated").and_then(Value::as_bool) == Some(true) {
        return Ok(AffectedOutcome::FallbackAll {
            reason: "affected test list was truncated".to_string(),
        });
    }

    let items = tests_obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            DevmapError::SchemaMismatch("missing array field 'tests.items'".to_string())
        })?;

    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        let path = item.get("path").and_then(Value::as_str).ok_or_else(|| {
            DevmapError::SchemaMismatch("missing string field 'tests.items[].path'".to_string())
        })?;
        paths.push(path.to_string());
    }

    Ok(AffectedOutcome::Selected(paths))
}
