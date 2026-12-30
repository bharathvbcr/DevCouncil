//! Atomic on-disk queue state persistence for crash recovery and `smq status`.

use crate::redact::redact_text;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current on-disk state schema version.
pub const STATE_SCHEMA_VERSION: u32 = 1;

/// High-level run outcome persisted for `smq status`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Planned,
    Running,
    Completed,
    Failed,
}

/// Source used to produce compatible batches.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    Devmap,
    GitMergeTreeFallback,
}

/// Outcome of a single PR/target within a run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetOutcome {
    Pending,
    PassedDryRun,
    Landed,
    Failed,
    Deferred,
}

/// Per-target status entry stored in the queue state file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetRecord {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub outcome: TargetOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub status_posted: bool,
}

/// Summary of one planned or executed batch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BatchRecord {
    pub batch_index: usize,
    pub targets: Vec<String>,
    pub bisected: bool,
    pub passed_targets: Vec<String>,
    pub culprit_targets: Vec<String>,
    pub deferred_targets: Vec<String>,
}

/// Durable queue state snapshot persisted atomically to disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueState {
    pub schema_version: u32,
    pub run_id: String,
    pub repo: Option<String>,
    pub base_ref: String,
    pub dry_run: bool,
    pub phase: RunPhase,
    pub plan_source: PlanSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub started_at_unix: u64,
    pub updated_at_unix: u64,
    pub batches: Vec<BatchRecord>,
    pub targets: Vec<TargetRecord>,
}

impl QueueState {
    pub fn new(
        run_id: impl Into<String>,
        repo: Option<String>,
        base_ref: impl Into<String>,
        dry_run: bool,
        plan_source: PlanSource,
        fallback_reason: Option<String>,
    ) -> Self {
        let now = now_unix_secs();
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            run_id: run_id.into(),
            repo,
            base_ref: base_ref.into(),
            dry_run,
            phase: RunPhase::Planned,
            plan_source,
            fallback_reason,
            started_at_unix: now,
            updated_at_unix: now,
            batches: Vec::new(),
            targets: Vec::new(),
        }
    }

    /// Returns a copy with all free-form string fields redacted.
    pub fn redacted(&self, secrets: &[&str]) -> Self {
        let mut copy = self.clone();
        copy.fallback_reason = copy
            .fallback_reason
            .as_deref()
            .map(|s| redact_text(s, secrets));
        for t in &mut copy.targets {
            t.detail = t.detail.as_deref().map(|s| redact_text(s, secrets));
        }
        copy
    }
}

/// Handles atomic load/save of `smq-state.json` inside a state directory.
#[derive(Debug, Clone)]
pub struct StateStore {
    state_file: PathBuf,
}

impl StateStore {
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            state_file: state_dir.as_ref().join("smq-state.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.state_file
    }

    /// Atomically persists `state` using a sibling temp file, `sync_all`, and `rename`.
    pub fn save_atomic(&self, state: &QueueState, secrets: &[&str]) -> Result<()> {
        if let Some(parent) = self.state_file.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create state directory '{}'", parent.display())
            })?;
        }

        let mut to_write = state.redacted(secrets);
        to_write.updated_at_unix = now_unix_secs();

        let payload =
            serde_json::to_vec_pretty(&to_write).context("failed to serialize queue state")?;

        let pid = std::process::id();
        let nonce = now_unix_nanos();
        let tmp_path = self
            .state_file
            .with_extension(format!("json.tmp.{pid}.{nonce}"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let write_result = (|| -> Result<()> {
            let mut file = opts.open(&tmp_path).with_context(|| {
                format!("failed to create temp state file '{}'", tmp_path.display())
            })?;
            file.write_all(&payload)?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        fs::rename(&tmp_path, &self.state_file).with_context(|| {
            let _ = fs::remove_file(&tmp_path);
            format!(
                "failed to atomically rename '{}' to '{}'",
                tmp_path.display(),
                self.state_file.display()
            )
        })?;

        Ok(())
    }

    /// Loads the persisted queue state, returning `Ok(None)` if no state file exists yet.
    pub fn load(&self) -> Result<Option<QueueState>> {
        if !self.state_file.exists() {
            return Ok(None);
        }
        let raw = fs::read(&self.state_file).with_context(|| {
            format!("failed to read state file '{}'", self.state_file.display())
        })?;
        let state: QueueState = serde_json::from_slice(&raw).with_context(|| {
            format!(
                "failed to parse state file '{}' as QueueState",
                self.state_file.display()
            )
        })?;
        if state.schema_version != STATE_SCHEMA_VERSION {
            anyhow::bail!(
                "unsupported smq state schema_version {} (expected {})",
                state.schema_version,
                STATE_SCHEMA_VERSION
            );
        }
        Ok(Some(state))
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}
