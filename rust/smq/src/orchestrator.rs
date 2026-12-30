//! End-to-end semantic merge queue orchestration (`plan` and `run`).

use crate::bisect::{evaluate_or_bisect, EvalVerdict};
use crate::devmap::{AffectedOutcome, CompatibleBatch, DevmapClient, PlanOutcome};
use crate::git::{
    create_speculative_merge, fallback_merge_tree_plan, QuarantinedWorktree, SpeculativeMergeError,
};
use crate::github::{
    CommitStatusState, GitHubClient, MergeMethod, PullRequest, DEFAULT_STATUS_CONTEXT,
};
use crate::redact::redact_text;
use crate::runner::{TestRequest, TestRunner};
use crate::state::{
    now_unix_secs, BatchRecord, PlanSource, QueueState, RunPhase, StateStore, TargetOutcome,
    TargetRecord,
};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// One candidate entry in the merge queue (either a polled GitHub PR or a local git ref).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueTarget {
    /// Git revision/branch name passed to `devmap` and `git merge`.
    pub git_ref: String,
    /// Optional GitHub PR metadata when operating against GitHub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl QueueTarget {
    pub fn local(git_ref: impl Into<String>) -> Self {
        Self {
            git_ref: git_ref.into(),
            pr_number: None,
            head_sha: None,
            title: None,
        }
    }

    pub fn from_pr(pr: PullRequest, git_ref: String) -> Self {
        Self {
            git_ref,
            pr_number: Some(pr.number),
            head_sha: Some(pr.head_sha),
            title: Some(pr.title),
        }
    }
}

/// Output of `plan_queue`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueuePlan {
    pub base_ref: String,
    pub plan_source: PlanSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub targets: Vec<QueueTarget>,
    pub compatible_batches: Vec<CompatibleBatch>,
}

/// Configuration for `plan_queue` and `run_queue`.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub repo_root: PathBuf,
    pub repo_slug: Option<String>,
    pub base_ref: String,
    pub dry_run: bool,
    pub merge_method: MergeMethod,
    pub status_context: String,
    pub test_cmd: String,
    pub required_label: Option<String>,
    pub state_dir: PathBuf,
}

impl RunConfig {
    pub fn repo_short_name(&self) -> String {
        if let Some(slug) = &self.repo_slug {
            if let Some((_, name)) = slug.split_once('/') {
                return name.to_string();
            }
            return slug.clone();
        }
        self.repo_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "repo".to_string())
    }
}

/// Resolves queue targets (from explicit local refs or GitHub polling) and plans compatible batches.
///
/// Uses `devmap --json merge-queue-plan`, and falls back fail-closed to `git merge-tree` + FIFO
/// when `devmap` returns exit code 2 (`degraded`), schema mismatch, or cannot be spawned.
pub fn plan_queue(
    cfg: &RunConfig,
    explicit_targets: &[String],
    devmap: &DevmapClient,
    github: Option<&GitHubClient>,
) -> Result<QueuePlan> {
    let targets = resolve_targets(cfg, explicit_targets, github)?;
    if targets.is_empty() {
        return Ok(QueuePlan {
            base_ref: cfg.base_ref.clone(),
            plan_source: PlanSource::Devmap,
            fallback_reason: None,
            targets: Vec::new(),
            compatible_batches: Vec::new(),
        });
    }

    let refs: Vec<String> = targets.iter().map(|t| t.git_ref.clone()).collect();
    match devmap.merge_queue_plan(&cfg.repo_root, Some(&cfg.base_ref), &refs) {
        Ok(PlanOutcome::Clean(report)) | Ok(PlanOutcome::Conflicts(report)) => Ok(QueuePlan {
            base_ref: cfg.base_ref.clone(),
            plan_source: PlanSource::Devmap,
            fallback_reason: None,
            targets,
            compatible_batches: report.compatible_batches,
        }),
        Ok(PlanOutcome::Degraded { reason, .. }) => {
            let batches = fallback_merge_tree_plan(&cfg.repo_root, &cfg.base_ref, &refs)?;
            Ok(QueuePlan {
                base_ref: cfg.base_ref.clone(),
                plan_source: PlanSource::GitMergeTreeFallback,
                fallback_reason: Some(format!("devmap degraded: {reason}")),
                targets,
                compatible_batches: batches,
            })
        }
        Err(err) => {
            let batches = fallback_merge_tree_plan(&cfg.repo_root, &cfg.base_ref, &refs)?;
            Ok(QueuePlan {
                base_ref: cfg.base_ref.clone(),
                plan_source: PlanSource::GitMergeTreeFallback,
                fallback_reason: Some(format!("devmap fallback ({err})")),
                targets,
                compatible_batches: batches,
            })
        }
    }
}

/// Runs the full semantic merge queue workflow:
/// plan -> quarantined speculative merge -> `devmap affected` -> Forge/local tests ->
/// binary-search bisection -> GitHub landing + single Commit Status per PR head SHA ->
/// atomic state persistence.
pub fn run_queue<R: TestRunner>(
    cfg: &RunConfig,
    explicit_targets: &[String],
    devmap: &DevmapClient,
    runner: &R,
    github: Option<&GitHubClient>,
) -> Result<QueueState> {
    let secrets: Vec<&str> = github
        .map(|g| vec![g.token_for_redaction()])
        .unwrap_or_default();

    let plan = plan_queue(cfg, explicit_targets, devmap, github)?;
    let store = StateStore::new(&cfg.state_dir);

    let run_id = format!("smq-{}", now_unix_secs());
    let mut state = QueueState::new(
        run_id,
        cfg.repo_slug.clone(),
        &cfg.base_ref,
        cfg.dry_run,
        plan.plan_source.clone(),
        plan.fallback_reason.clone(),
    );
    state.phase = RunPhase::Running;

    let mut target_map: HashMap<String, QueueTarget> = HashMap::new();
    for t in &plan.targets {
        target_map.insert(t.git_ref.clone(), t.clone());
        state.targets.push(TargetRecord {
            target: t.git_ref.clone(),
            pr_number: t.pr_number,
            head_sha: t.head_sha.clone(),
            outcome: TargetOutcome::Pending,
            detail: None,
            status_posted: false,
        });
    }
    store.save_atomic(&state, &secrets)?;

    if plan.compatible_batches.is_empty() {
        state.phase = RunPhase::Completed;
        store.save_atomic(&state, &secrets)?;
        return Ok(state);
    }

    let worktree = QuarantinedWorktree::create(&cfg.repo_root, &cfg.base_ref)?;
    let repo_short = cfg.repo_short_name();
    let status_context = if cfg.status_context.trim().is_empty() {
        DEFAULT_STATUS_CONTEXT
    } else {
        cfg.status_context.as_str()
    };

    // Enforce strictly at most ONE Commit Status per PR head SHA per run.
    let mut posted_shas: HashSet<String> = HashSet::new();

    for batch in &plan.compatible_batches {
        let bisect_res = evaluate_or_bisect(&batch.targets, |subset| {
            let merged = match create_speculative_merge(&worktree, &cfg.base_ref, subset) {
                Ok(m) => m,
                Err(SpeculativeMergeError::Conflict { target, details }) => {
                    return Ok(EvalVerdict::Fail {
                        reason: format!("merge conflict on {target}: {details}"),
                    });
                }
                Err(SpeculativeMergeError::GitError(msg)) => {
                    return Ok(EvalVerdict::Fail { reason: msg });
                }
            };

            let affected = match devmap.affected_tests(&cfg.repo_root, &merged.changed_files) {
                Ok(AffectedOutcome::Selected(tests)) => tests,
                Ok(AffectedOutcome::FallbackAll { .. }) | Err(_) => Vec::new(),
            };

            let req = TestRequest {
                repo_name: &repo_short,
                head_sha: &merged.head_sha,
                affected_tests: &affected,
                test_cmd: &cfg.test_cmd,
                secrets: &secrets,
            };

            let outcome = runner.run_tests(&worktree, &req)?;
            if outcome.passed {
                Ok(EvalVerdict::Pass)
            } else {
                Ok(EvalVerdict::Fail {
                    reason: format!(
                        "tests failed ({:?}, exit {:?}): {}",
                        outcome.backend, outcome.exit_code, outcome.output_summary
                    ),
                })
            }
        })?;

        // Process passing targets.
        for passed_ref in &bisect_res.passing {
            let qtarget = target_map.get(passed_ref);
            let (outcome, detail, posted) = if cfg.dry_run {
                (
                    TargetOutcome::PassedDryRun,
                    Some("verified in dry-run (GitHub not mutated)".to_string()),
                    false,
                )
            } else if let (Some(gh), Some(repo_slug), Some(qt)) =
                (github, cfg.repo_slug.as_deref(), qtarget)
            {
                if let (Some(pr_num), Some(head_sha)) = (qt.pr_number, qt.head_sha.as_deref()) {
                    let land_res = match cfg.merge_method {
                        MergeMethod::Squash => {
                            gh.merge_pr_squash(repo_slug, pr_num, head_sha, qt.title.as_deref())
                        }
                        MergeMethod::FastForward => {
                            gh.fast_forward_base(repo_slug, &cfg.base_ref, head_sha)
                        }
                    };

                    match land_res {
                        Ok(res) if res.merged => {
                            let posted = post_single_status(
                                gh,
                                repo_slug,
                                head_sha,
                                CommitStatusState::Success,
                                status_context,
                                &format!(
                                    "smq: batch {} passed and landed PR #{pr_num}",
                                    batch.batch_index
                                ),
                                &mut posted_shas,
                            )?;
                            (TargetOutcome::Landed, Some(res.message), posted)
                        }
                        Ok(res) => {
                            let posted = post_single_status(
                                gh,
                                repo_slug,
                                head_sha,
                                CommitStatusState::Error,
                                status_context,
                                &format!("smq: merge refused for PR #{pr_num}: {}", res.message),
                                &mut posted_shas,
                            )?;
                            (TargetOutcome::Failed, Some(res.message), posted)
                        }
                        Err(err) => {
                            let clean_err = redact_text(&err.to_string(), &secrets);
                            let posted = post_single_status(
                                gh,
                                repo_slug,
                                head_sha,
                                CommitStatusState::Error,
                                status_context,
                                &format!("smq: landing failed for PR #{pr_num}: {clean_err}"),
                                &mut posted_shas,
                            )?;
                            (TargetOutcome::Failed, Some(clean_err), posted)
                        }
                    }
                } else {
                    (
                        TargetOutcome::PassedDryRun,
                        Some("local target verified".to_string()),
                        false,
                    )
                }
            } else {
                (
                    TargetOutcome::PassedDryRun,
                    Some("local target verified".to_string()),
                    false,
                )
            };

            update_target_record(&mut state, passed_ref, outcome, detail, posted);
        }

        // Process isolated culprit targets (never close PR, never delete branch).
        for culprit in &bisect_res.culprits {
            let clean_reason = redact_text(&culprit.reason, &secrets);
            let posted = if !cfg.dry_run {
                if let (Some(gh), Some(repo_slug), Some(qt)) = (
                    github,
                    cfg.repo_slug.as_deref(),
                    target_map.get(&culprit.target),
                ) {
                    if let Some(head_sha) = qt.head_sha.as_deref() {
                        post_single_status(
                            gh,
                            repo_slug,
                            head_sha,
                            CommitStatusState::Failure,
                            status_context,
                            &format!("smq: verification failed: {clean_reason}"),
                            &mut posted_shas,
                        )?
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };

            update_target_record(
                &mut state,
                &culprit.target,
                TargetOutcome::Failed,
                Some(clean_reason),
                posted,
            );
        }

        // Process deferred interaction targets (re-queued for next cycle).
        for deferred_ref in &bisect_res.deferred {
            let posted = if !cfg.dry_run {
                if let (Some(gh), Some(repo_slug), Some(qt)) = (
                    github,
                    cfg.repo_slug.as_deref(),
                    target_map.get(deferred_ref),
                ) {
                    if let Some(head_sha) = qt.head_sha.as_deref() {
                        post_single_status(
                            gh,
                            repo_slug,
                            head_sha,
                            CommitStatusState::Pending,
                            status_context,
                            "smq: deferred due to batch interaction; re-queued",
                            &mut posted_shas,
                        )?
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };

            update_target_record(
                &mut state,
                deferred_ref,
                TargetOutcome::Deferred,
                Some("deferred due to batch interaction; re-queued".to_string()),
                posted,
            );
        }

        state.batches.push(BatchRecord {
            batch_index: batch.batch_index,
            targets: batch.targets.clone(),
            bisected: bisect_res.bisected,
            passed_targets: bisect_res.passing,
            culprit_targets: bisect_res.culprits.into_iter().map(|c| c.target).collect(),
            deferred_targets: bisect_res.deferred,
        });

        store.save_atomic(&state, &secrets)?;
    }

    state.phase = RunPhase::Completed;
    store.save_atomic(&state, &secrets)?;
    Ok(state)
}

fn resolve_targets(
    cfg: &RunConfig,
    explicit_targets: &[String],
    github: Option<&GitHubClient>,
) -> Result<Vec<QueueTarget>> {
    if !explicit_targets.is_empty() {
        return Ok(explicit_targets.iter().map(QueueTarget::local).collect());
    }

    let (Some(gh), Some(repo_slug)) = (github, cfg.repo_slug.as_deref()) else {
        bail!("no targets provided: pass --targets <branch>... or configure --repo owner/repo with a GitHub token");
    };

    let prs = gh.list_ready_prs(repo_slug, &cfg.base_ref, cfg.required_label.as_deref())?;
    let mut resolved = Vec::with_capacity(prs.len());
    for pr in prs {
        // Prefer local ref if it resolves; otherwise use head_sha (works with fetched PR commits).
        let git_ref = if crate::git::rev_parse(&cfg.repo_root, &pr.head_ref).is_ok() {
            pr.head_ref.clone()
        } else {
            pr.head_sha.clone()
        };
        resolved.push(QueueTarget::from_pr(pr, git_ref));
    }
    Ok(resolved)
}

fn post_single_status(
    gh: &GitHubClient,
    repo_slug: &str,
    head_sha: &str,
    state: CommitStatusState,
    context: &str,
    description: &str,
    posted_shas: &mut HashSet<String>,
) -> Result<bool> {
    if !posted_shas.insert(head_sha.to_string()) {
        return Ok(false);
    }
    gh.post_commit_status(repo_slug, head_sha, state, context, description, None)?;
    Ok(true)
}

fn update_target_record(
    state: &mut QueueState,
    target: &str,
    outcome: TargetOutcome,
    detail: Option<String>,
    status_posted: bool,
) {
    if let Some(rec) = state.targets.iter_mut().find(|r| r.target == target) {
        rec.outcome = outcome;
        rec.detail = detail;
        rec.status_posted = status_posted;
    }
}
