//! `devmap-mq`: Local-first Semantic Merge Queue orchestrator for `devmap`.
//!
//! Combines in-process semantic merge-queue planning (`devmap-query`),
//! quarantined speculative merge commits, affected-test selection
//! (`StoreQueryEngine::affected_tests_with_cursor`), `forge-sched` bundle
//! submission with automatic local fallback (`dc-proc`), binary-search batch
//! bisection, atomic local state persistence (`.devmap/mq/`), secret redaction
//! (`dc-redact`), and GitHub REST API landing with single Commit Status
//! reporting.

pub mod affected;
pub mod bisect;
pub mod github;
pub mod planner;
pub mod redact;
pub mod runner;
pub mod state;
pub mod worktree;

use crate::bisect::{verify_and_bisect, IsolatedFailure};
use crate::github::{CommitStatusState, GitHubClient, LandResult, MergeMethod};
use crate::planner::{plan_batches, PlannedQueue};
use crate::redact::redact;
use crate::runner::{BatchRunner, ForgeOrLocalRunner, RunnerConfig};
use crate::state::{QueueItem, QueueItemStatus, QueueState};
use crate::worktree::resolve_commit_sha;
use anyhow::{bail, Result};
use devmap_query::MergeQueuePlanOptions;
use devmap_store::Store;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Default GitHub Commit Status context posted by `devmap mq`.
pub const DEFAULT_STATUS_CONTEXT: &str = "devmap/mq";

/// Configuration for a single `devmap mq run` execution pass.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub repo_root: PathBuf,
    /// Optional `owner/repo` slug (required for GitHub intake/landing when not `--dry-run`).
    pub repo_slug: Option<String>,
    /// Base branch or ref (default: `"main"`).
    pub base_ref: String,
    /// Optional local branch/ref/worktree targets for offline/dry-run intake.
    pub local_targets: Vec<String>,
    /// Optional GitHub PR label filter.
    pub required_label: Option<String>,
    /// Shell command executed to verify each speculative batch.
    pub test_cmd: String,
    /// Merge strategy when landing verified PRs via GitHub API.
    pub merge_method: MergeMethod,
    /// Single consolidated GitHub Commit Status context per evaluated head SHA.
    pub status_context: String,
    /// When `true`, plan and verify locally without landing or posting to GitHub.
    pub dry_run: bool,
    /// Optional custom path for queue state (defaults to `<repo_root>/.devmap/mq/state.json`).
    pub state_path: Option<PathBuf>,
    /// Runner configuration (Forge binary/account/class or forced local).
    pub runner_config: RunnerConfig,
    /// Options passed to `devmap_query::plan_merge_queue`.
    pub plan_options: MergeQueuePlanOptions,
}

/// Summary report emitted by [`run_merge_queue`] (and serialized for `devmap --json mq run`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeQueueRunReport {
    pub dry_run: bool,
    pub base_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub plan: PlannedQueue,
    pub verified_ids: Vec<String>,
    pub landed: Vec<LandResult>,
    pub failed: Vec<IsolatedFailure>,
    pub statuses_posted: BTreeMap<String, String>,
    pub state_path: String,
}

/// Execute one deterministic Semantic Merge Queue pass using the default
/// [`ForgeOrLocalRunner`] and (when not `--dry-run` and `--repo` is set) [`GitHubClient::from_env`].
pub fn run_merge_queue(cfg: &RunConfig, store: Option<&Store>) -> Result<MergeQueueRunReport> {
    let runner = ForgeOrLocalRunner::new(cfg.runner_config.clone());
    let gh = if !cfg.dry_run && cfg.repo_slug.is_some() {
        Some(GitHubClient::from_env())
    } else {
        None
    };
    run_merge_queue_with(cfg, store, &runner, gh.as_ref())
}

/// Execute one deterministic Semantic Merge Queue pass with injected runner and
/// optional GitHub client (enabling deterministic end-to-end tests).
pub fn run_merge_queue_with(
    cfg: &RunConfig,
    store: Option<&Store>,
    runner: &dyn BatchRunner,
    github: Option<&GitHubClient>,
) -> Result<MergeQueueRunReport> {
    let state_path = cfg
        .state_path
        .clone()
        .unwrap_or_else(|| QueueState::default_path(&cfg.repo_root));

    let mut state = QueueState::load_if_exists(&state_path)?
        .unwrap_or_else(|| QueueState::new(cfg.repo_slug.clone(), &cfg.base_ref));

    // 1. Intake: local targets take precedence if explicitly supplied; otherwise poll GitHub.
    let incoming_items = if !cfg.local_targets.is_empty() {
        intake_local_targets(&cfg.repo_root, &cfg.local_targets)
    } else if let (Some(slug), Some(gh)) = (cfg.repo_slug.as_deref(), github) {
        let (owner, repo) = parse_repo_slug(slug)?;
        let prs = gh.list_ready_prs(owner, repo, &cfg.base_ref, cfg.required_label.as_deref())?;
        prs.into_iter()
            .map(|pr| QueueItem {
                id: format!("pr-{}", pr.number),
                git_ref: pr.head_sha.clone(),
                head_sha: Some(pr.head_sha),
                pr_number: Some(pr.number),
                title: Some(pr.title),
                status: QueueItemStatus::Pending,
                message: None,
            })
            .collect()
    } else {
        Vec::new()
    };

    for item in incoming_items {
        state.upsert_item(item);
    }
    state.save_atomic(&state_path)?;

    // Filter out already-landed items so interrupted runs resume cleanly.
    let pending_items: Vec<QueueItem> = state
        .items
        .iter()
        .filter(|i| i.status != QueueItemStatus::Landed)
        .cloned()
        .collect();

    let item_by_ref: BTreeMap<String, QueueItem> = pending_items
        .iter()
        .map(|i| (i.git_ref.clone(), i.clone()))
        .collect();
    let plan_targets: Vec<String> = pending_items.iter().map(|i| i.git_ref.clone()).collect();

    // 2. Plan compatible batches (semantic CSR or fail-closed merge-tree + FIFO fallback).
    let plan = plan_batches(
        &cfg.repo_root,
        store,
        Some(&cfg.base_ref),
        &plan_targets,
        &cfg.plan_options,
    )?;

    let repo_name = cfg
        .repo_slug
        .as_deref()
        .and_then(|s| s.split('/').next_back())
        .or_else(|| cfg.repo_root.file_name().and_then(|n| n.to_str()))
        .unwrap_or("repo");

    let mut verified_ids = Vec::new();
    let mut landed = Vec::new();
    let mut failed = Vec::new();
    let mut statuses_posted = BTreeMap::new();
    let mut batch_counter = state.batches.len();

    // 3. Verify & bisect each planned batch.
    for batch in &plan.batches {
        let batch_items: Vec<QueueItem> = batch
            .targets
            .iter()
            .filter_map(|t| item_by_ref.get(t).cloned())
            .collect();
        if batch_items.is_empty() {
            continue;
        }

        let outcome = verify_and_bisect(
            &cfg.repo_root,
            store,
            repo_name,
            &cfg.base_ref,
            &batch_items,
            &cfg.test_cmd,
            runner,
            &mut batch_counter,
        )?;

        state.batches.extend(outcome.records);

        for passed_item in &outcome.passed {
            verified_ids.push(passed_item.id.clone());
            state.set_item_status(&passed_item.id, QueueItemStatus::Verified, None);

            // Land & post single green Commit Status when not dry-run and GitHub client is configured.
            if !cfg.dry_run {
                if let (Some(slug), Some(gh), Some(pr_num), Some(head_sha)) = (
                    cfg.repo_slug.as_deref(),
                    github,
                    passed_item.pr_number,
                    passed_item.head_sha.as_deref(),
                ) {
                    let (owner, repo) = parse_repo_slug(slug)?;
                    let land_res = gh.land_pr(
                        owner,
                        repo,
                        &cfg.base_ref,
                        pr_num,
                        head_sha,
                        cfg.merge_method,
                    )?;
                    state.set_item_status(&passed_item.id, QueueItemStatus::Landed, None);
                    landed.push(land_res);

                    if !state.has_posted_status(head_sha) {
                        gh.post_commit_status(
                            owner,
                            repo,
                            head_sha,
                            &cfg.status_context,
                            CommitStatusState::Success,
                            "Semantic merge queue verification passed and PR landed",
                            None,
                        )?;
                        state.record_posted_status(head_sha, CommitStatusState::Success.as_str());
                        statuses_posted.insert(
                            head_sha.to_string(),
                            CommitStatusState::Success.as_str().to_string(),
                        );
                    }
                }
            }
        }

        for failure in outcome.failed {
            let redacted_reason = redact(&failure.reason);
            state.set_item_status(
                &failure.item.id,
                QueueItemStatus::Failed,
                Some(redacted_reason.clone()),
            );

            if !cfg.dry_run {
                if let (Some(slug), Some(gh), Some(head_sha)) = (
                    cfg.repo_slug.as_deref(),
                    github,
                    failure.item.head_sha.as_deref(),
                ) {
                    if !state.has_posted_status(head_sha) {
                        let (owner, repo) = parse_repo_slug(slug)?;
                        let desc = if failure.logs.is_empty() {
                            redacted_reason.clone()
                        } else {
                            format!("{redacted_reason}: {}", failure.logs)
                        };
                        gh.post_commit_status(
                            owner,
                            repo,
                            head_sha,
                            &cfg.status_context,
                            CommitStatusState::Failure,
                            &desc,
                            None,
                        )?;
                        state.record_posted_status(head_sha, CommitStatusState::Failure.as_str());
                        statuses_posted.insert(
                            head_sha.to_string(),
                            CommitStatusState::Failure.as_str().to_string(),
                        );
                    }
                }
            }

            failed.push(failure);
        }

        state.save_atomic(&state_path)?;
    }

    Ok(MergeQueueRunReport {
        dry_run: cfg.dry_run,
        base_ref: cfg.base_ref.clone(),
        repo: cfg.repo_slug.clone(),
        plan,
        verified_ids,
        landed,
        failed,
        statuses_posted,
        state_path: state_path.to_string_lossy().into_owned(),
    })
}

fn intake_local_targets(repo_root: &Path, targets: &[String]) -> Vec<QueueItem> {
    targets
        .iter()
        .map(|target| {
            let head_sha = resolve_commit_sha(repo_root, target).ok();
            QueueItem {
                id: target.clone(),
                git_ref: target.clone(),
                head_sha,
                pr_number: None,
                title: Some(target.clone()),
                status: QueueItemStatus::Pending,
                message: None,
            }
        })
        .collect()
}

/// Split `"owner/repo"` into `("owner", "repo")`.
pub fn parse_repo_slug(slug: &str) -> Result<(&str, &str)> {
    let trimmed = slug.trim();
    let Some((owner, repo)) = trimmed.split_once('/') else {
        bail!("invalid --repo '{slug}': expected 'owner/repo'");
    };
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        bail!("invalid --repo '{slug}': expected 'owner/repo'");
    }
    Ok((owner, repo))
}
