//! Atomic local queue state persistence under `.devmap/mq/state.json`.
//!
//! Writes serialize to a sibling temporary file, flush and `sync_all`, then
//! atomically `rename` over `state.json` so interrupted runs can safely resume
//! without corrupting state or duplicating already-landed PRs / Commit Statuses.

use crate::redact::redact;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current on-disk schema version for `.devmap/mq/state.json`.
pub const STATE_SCHEMA_VERSION: u32 = 1;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Execution status of a single queued target / PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueItemStatus {
    Pending,
    Verified,
    Landed,
    Failed,
    Skipped,
}

/// One queued pull request or local branch/worktree target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    /// Stable identifier: PR number formatted as `"pr-123"` or local ref/branch name.
    pub id: String,
    /// Git ref, commit SHA, or branch name to merge.
    pub git_ref: String,
    /// Head commit SHA if known (used for GitHub Commit Status and squash merge guard).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// GitHub pull request number when sourced from GitHub intake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    /// Human-readable title (PR title or branch name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Current lifecycle status.
    pub status: QueueItemStatus,
    /// Redacted diagnostic or failure summary if failed/skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Recorded result of verifying a speculative batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchRecord {
    pub batch_index: usize,
    pub item_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculative_sha: Option<String>,
    pub affected_tests: Vec<String>,
    pub runner: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_excerpt: Option<String>,
}

/// Persistent merge-queue state stored at `.devmap/mq/state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueState {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub base_ref: String,
    pub updated_unix_ms: u64,
    #[serde(default)]
    pub items: Vec<QueueItem>,
    #[serde(default)]
    pub batches: Vec<BatchRecord>,
    /// Map of `head_sha -> status_state` already posted to GitHub, enforcing
    /// at most one consolidated Commit Status per PR head SHA.
    #[serde(default)]
    pub posted_statuses: BTreeMap<String, String>,
}

impl QueueState {
    /// Construct a fresh queue state for `base_ref`.
    pub fn new(repo: Option<String>, base_ref: impl Into<String>) -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            repo,
            base_ref: base_ref.into(),
            updated_unix_ms: now_unix_ms(),
            items: Vec::new(),
            batches: Vec::new(),
            posted_statuses: BTreeMap::new(),
        }
    }

    /// Return the default state file path `<repo_root>/.devmap/mq/state.json`.
    pub fn default_path(repo_root: &Path) -> PathBuf {
        repo_root.join(".devmap").join("mq").join("state.json")
    }

    /// Load an existing state file if present, or return `Ok(None)` if it does not exist.
    pub fn load_if_exists(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read queue state from {}", path.display()))?;
        let state: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse queue state JSON at {}", path.display()))?;
        Ok(Some(state))
    }

    /// Persist queue state atomically (write sibling temp file -> flush -> sync -> rename).
    /// All diagnostic strings are redacted before writing to disk.
    pub fn save_atomic(&mut self, path: &Path) -> Result<()> {
        self.updated_unix_ms = now_unix_ms();
        self.redact_in_place();

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create merge-queue state directory {}",
                    parent.display()
                )
            })?;
        }

        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state.json");
        let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
        let tmp_path = path.with_file_name(tmp_name);

        let payload = serde_json::to_vec_pretty(self).context("failed to serialize queue state")?;

        let write_result = (|| -> Result<()> {
            let mut file = File::create(&tmp_path).with_context(|| {
                format!("failed to create temp state file {}", tmp_path.display())
            })?;
            file.write_all(&payload)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, path).with_context(|| {
                format!(
                    "failed to atomically replace {} with {}",
                    path.display(),
                    tmp_path.display()
                )
            })?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result
    }

    /// Upsert an item into the queue without overwriting an already-landed status.
    pub fn upsert_item(&mut self, incoming: QueueItem) {
        if let Some(existing) = self.items.iter_mut().find(|i| i.id == incoming.id) {
            if existing.status == QueueItemStatus::Landed {
                return;
            }
            *existing = incoming;
        } else {
            self.items.push(incoming);
        }
    }

    /// Mark an item's status and optional redacted message.
    pub fn set_item_status(&mut self, id: &str, status: QueueItemStatus, message: Option<String>) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.status = status;
            item.message = message.map(|m| redact(&m));
        }
    }

    /// Whether an item has already been landed in a previous or current run.
    pub fn is_landed(&self, id: &str) -> bool {
        self.items
            .iter()
            .any(|i| i.id == id && i.status == QueueItemStatus::Landed)
    }

    /// Whether a Commit Status has already been posted for `head_sha`.
    pub fn has_posted_status(&self, head_sha: &str) -> bool {
        self.posted_statuses.contains_key(head_sha)
    }

    /// Record that a Commit Status was posted for `head_sha`.
    pub fn record_posted_status(&mut self, head_sha: impl Into<String>, state: impl Into<String>) {
        self.posted_statuses.insert(head_sha.into(), state.into());
    }

    fn redact_in_place(&mut self) {
        for item in &mut self.items {
            if let Some(msg) = &mut item.message {
                *msg = redact(msg);
            }
        }
        for batch in &mut self.batches {
            if let Some(excerpt) = &mut batch.log_excerpt {
                *excerpt = redact(excerpt);
            }
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devmap-mq-state-{}-{name}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        dir.join(".devmap").join("mq").join("state.json")
    }

    #[test]
    fn save_atomic_and_resume_preserves_landed_and_redacts_secrets() {
        let path = temp_state_path("atomic");
        let mut state = QueueState::new(Some("owner/repo".into()), "main");
        state.upsert_item(QueueItem {
            id: "pr-1".into(),
            git_ref: "refs/pull/1/head".into(),
            head_sha: Some("aaa111".into()),
            pr_number: Some(1),
            title: Some("feat: one".into()),
            status: QueueItemStatus::Landed,
            message: Some("token=ghp_1234567890abcdef1234567890abcdef1234".into()),
        });
        state.record_posted_status("aaa111", "success");
        state.save_atomic(&path).expect("save_atomic");

        let raw = fs::read_to_string(&path).expect("read state");
        assert!(
            !raw.contains("ghp_1234567890abcdef1234567890abcdef1234"),
            "persisted state must redact secrets"
        );

        let mut loaded = QueueState::load_if_exists(&path)
            .expect("load state")
            .expect("state exists");
        assert!(loaded.is_landed("pr-1"));
        assert!(loaded.has_posted_status("aaa111"));

        // Resumed intake must not downgrade an already-landed item back to Pending.
        loaded.upsert_item(QueueItem {
            id: "pr-1".into(),
            git_ref: "refs/pull/1/head".into(),
            head_sha: Some("aaa111".into()),
            pr_number: Some(1),
            title: Some("feat: one".into()),
            status: QueueItemStatus::Pending,
            message: None,
        });
        assert!(loaded.is_landed("pr-1"));

        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap().parent().unwrap());
    }
}
