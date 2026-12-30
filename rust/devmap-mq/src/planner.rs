//! Merge-queue batch planning with fail-closed `git merge-tree` + FIFO fallback.
//!
//! Calls [`devmap_query::plan_merge_queue`] in-process when a DevMap store is
//! available. Whenever the planner returns `status == "degraded"` (e.g. missing
//! CSR sidecar, stale base revision, or truncated analysis) or no store is
//! present, this module falls back fail-closed to pairwise `git merge-tree
//! --write-tree --name-only --no-messages` conflict detection and deterministic
//! FIFO batching.

use crate::redact::redact;
use crate::worktree::resolve_commit_sha;
use anyhow::{Context, Result};
use dc_proc::{run_bounded, Bounds};
use devmap_query::{CompatibleBatch, MergeQueuePlanOptions, MergeQueuePlanReport};
use devmap_store::Store;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

const MERGE_TREE_BOUNDS: Bounds = Bounds {
    deadline: Duration::from_secs(30),
    stdout_cap: 2 * 1024 * 1024,
    stderr_cap: 512 * 1024,
};

/// Whether batches were computed by semantic CSR planning or fail-closed FIFO fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    SemanticCsr,
    FallbackMergeTreeFifo,
}

/// Output of [`plan_batches`], carrying either semantic batches or fail-closed
/// `git merge-tree` + FIFO batches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedQueue {
    pub source: PlanSource,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
    pub batches: Vec<CompatibleBatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_conflicts: Vec<FallbackConflict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_report: Option<MergeQueuePlanReport>,
}

/// Pairwise textual conflict detected by `git merge-tree` during degraded fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackConflict {
    pub target_a: String,
    pub target_b: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// Plan compatible merge batches for `targets`.
///
/// Calls `devmap_query::plan_merge_queue` in-process when `store` is `Some`.
/// If `store` is `None` or the returned report has `status == "degraded"`,
/// falls back fail-closed to pairwise `git merge-tree` + FIFO batch ordering.
pub fn plan_batches(
    repo_root: &Path,
    store: Option<&Store>,
    base_ref: Option<&str>,
    targets: &[String],
    opts: &MergeQueuePlanOptions,
) -> Result<PlannedQueue> {
    if targets.is_empty() {
        return Ok(PlannedQueue {
            source: PlanSource::SemanticCsr,
            status: "clean".to_string(),
            degraded_reason: None,
            batches: Vec::new(),
            fallback_conflicts: Vec::new(),
            semantic_report: None,
        });
    }

    if let Some(store) = store {
        let mut effective_opts = opts.clone();
        if effective_opts.base_ref.is_none() {
            effective_opts.base_ref = base_ref.map(str::to_string);
        }
        let report = devmap_query::plan_merge_queue(repo_root, store, targets, &effective_opts)?;
        if report.status != "degraded" && !report.compatible_batches.is_empty() {
            return Ok(PlannedQueue {
                source: PlanSource::SemanticCsr,
                status: report.status.clone(),
                degraded_reason: None,
                batches: report.compatible_batches.clone(),
                fallback_conflicts: Vec::new(),
                semantic_report: Some(report),
            });
        }
        let reason = report.degraded_reason.clone().unwrap_or_else(|| {
            "devmap_query::plan_merge_queue returned degraded status".to_string()
        });
        let mut fallback = fallback_merge_tree_fifo(repo_root, base_ref, targets, &reason)?;
        fallback.semantic_report = Some(report);
        return Ok(fallback);
    }

    fallback_merge_tree_fifo(
        repo_root,
        base_ref,
        targets,
        "no devmap store available; using fail-closed git merge-tree + FIFO fallback",
    )
}

/// Fail-closed fallback: run pairwise `git merge-tree --write-tree --name-only --no-messages`
/// over all targets and greedily partition them into non-conflicting batches in strict FIFO order.
pub fn fallback_merge_tree_fifo(
    repo_root: &Path,
    base_ref: Option<&str>,
    targets: &[String],
    degraded_reason: &str,
) -> Result<PlannedQueue> {
    let base = base_ref.unwrap_or("HEAD");
    let resolved_base = resolve_commit_sha(repo_root, base).ok();
    let mut conflicts: Vec<FallbackConflict> = Vec::new();
    let mut conflict_adj: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();

    for i in 0..targets.len() {
        for j in (i + 1)..targets.len() {
            match check_merge_tree_pair(
                repo_root,
                resolved_base.as_deref(),
                &targets[i],
                &targets[j],
            ) {
                Ok(Some(paths)) => {
                    conflict_adj.entry(i).or_default().insert(j);
                    conflict_adj.entry(j).or_default().insert(i);
                    conflicts.push(FallbackConflict {
                        target_a: targets[i].clone(),
                        target_b: targets[j].clone(),
                        paths,
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    // Fail-closed: if merge-tree itself cannot prove compatibility,
                    // treat the pair as conflicting so they are serialized in FIFO order.
                    tracing::warn!(
                        target_a = %targets[i],
                        target_b = %targets[j],
                        error = %redact(&err.to_string()),
                        "git merge-tree check failed; treating pair as conflicting (fail-closed)"
                    );
                    conflict_adj.entry(i).or_default().insert(j);
                    conflict_adj.entry(j).or_default().insert(i);
                    conflicts.push(FallbackConflict {
                        target_a: targets[i].clone(),
                        target_b: targets[j].clone(),
                        paths: Vec::new(),
                    });
                }
            }
        }
    }

    // Partition in strict FIFO order: each target joins the earliest batch with
    // which it has zero pairwise conflicts, preserving original arrival order.
    let mut batch_indices: Vec<Vec<usize>> = Vec::new();
    for idx in 0..targets.len() {
        let mut placed = false;
        let neighbors = conflict_adj.get(&idx);
        for batch in &mut batch_indices {
            let compatible = match neighbors {
                Some(adj) => batch.iter().all(|member| !adj.contains(member)),
                None => true,
            };
            if compatible {
                batch.push(idx);
                placed = true;
                break;
            }
        }
        if !placed {
            batch_indices.push(vec![idx]);
        }
    }

    let batches: Vec<CompatibleBatch> = batch_indices
        .into_iter()
        .enumerate()
        .map(|(batch_index, idxs)| CompatibleBatch {
            batch_index,
            targets: idxs.into_iter().map(|i| targets[i].clone()).collect(),
            max_risk_score: 0,
            total_risk_score: 0,
        })
        .collect();

    Ok(PlannedQueue {
        source: PlanSource::FallbackMergeTreeFifo,
        status: "degraded".to_string(),
        degraded_reason: Some(redact(degraded_reason)),
        batches,
        fallback_conflicts: conflicts,
        semantic_report: None,
    })
}

/// Returns `Ok(Some(conflicted_paths))` if `target_a` and `target_b` conflict
/// under `git merge-tree --write-tree --name-only --no-messages`, or `Ok(None)`
/// if they merge cleanly.
fn check_merge_tree_pair(
    repo_root: &Path,
    base_sha: Option<&str>,
    target_a: &str,
    target_b: &str,
) -> Result<Option<Vec<String>>> {
    let mut args: Vec<String> = vec![
        "merge-tree".into(),
        "--write-tree".into(),
        "--name-only".into(),
        "--no-messages".into(),
    ];
    if let Some(base) = base_sha {
        args.push(format!("--merge-base={base}"));
    }
    args.push(target_a.to_string());
    args.push(target_b.to_string());

    let mut cmd = dc_proc::git(repo_root, &args).context("failed to prepare git merge-tree")?;
    let out = run_bounded(&mut cmd, MERGE_TREE_BOUNDS).context("failed to run git merge-tree")?;

    if out.status.success() {
        return Ok(None);
    }
    // Exit code 1 from `git merge-tree --write-tree` means textual conflict.
    if out.status.code() == Some(1) {
        let stdout = out.stdout_lossy();
        // First line is the tree OID; subsequent non-empty lines are conflicted paths.
        let paths: Vec<String> = stdout
            .lines()
            .skip(1)
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        return Ok(Some(paths));
    }

    anyhow::bail!(
        "git merge-tree exited with {:?}: {}",
        out.status.code(),
        redact(&out.stderr_trimmed())
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::run_git_checked;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn init_repo(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devmap-mq-plan-{}-{name}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        run_git_checked(&dir, &["init", "-b", "main"]).unwrap();
        run_git_checked(&dir, &["config", "user.name", "tester"]).unwrap();
        run_git_checked(&dir, &["config", "user.email", "tester@example.com"]).unwrap();
        fs::write(dir.join("shared.txt"), "initial\n").unwrap();
        run_git_checked(&dir, &["add", "."]).unwrap();
        run_git_checked(&dir, &["commit", "-m", "init"]).unwrap();
        dir
    }

    #[test]
    fn degraded_fallback_uses_merge_tree_and_preserves_fifo_order() {
        let repo = init_repo("fifo");

        // pr-1 modifies shared.txt -> conflicts with pr-2
        run_git_checked(&repo, &["checkout", "-b", "pr-1"]).unwrap();
        fs::write(repo.join("shared.txt"), "from pr-1\n").unwrap();
        run_git_checked(&repo, &["add", "."]).unwrap();
        run_git_checked(&repo, &["commit", "-m", "pr-1"]).unwrap();

        // pr-2 modifies shared.txt -> conflicts with pr-1
        run_git_checked(&repo, &["checkout", "main"]).unwrap();
        run_git_checked(&repo, &["checkout", "-b", "pr-2"]).unwrap();
        fs::write(repo.join("shared.txt"), "from pr-2\n").unwrap();
        run_git_checked(&repo, &["add", "."]).unwrap();
        run_git_checked(&repo, &["commit", "-m", "pr-2"]).unwrap();

        // pr-3 modifies independent.txt -> compatible with pr-1
        run_git_checked(&repo, &["checkout", "main"]).unwrap();
        run_git_checked(&repo, &["checkout", "-b", "pr-3"]).unwrap();
        fs::write(repo.join("independent.txt"), "from pr-3\n").unwrap();
        run_git_checked(&repo, &["add", "."]).unwrap();
        run_git_checked(&repo, &["commit", "-m", "pr-3"]).unwrap();

        run_git_checked(&repo, &["checkout", "main"]).unwrap();

        let targets = vec!["pr-1".into(), "pr-2".into(), "pr-3".into()];
        let plan = plan_batches(
            &repo,
            None,
            Some("main"),
            &targets,
            &MergeQueuePlanOptions::default(),
        )
        .expect("fallback plan succeeds");

        assert_eq!(plan.source, PlanSource::FallbackMergeTreeFifo);
        assert_eq!(plan.status, "degraded");
        assert_eq!(plan.fallback_conflicts.len(), 1);
        assert_eq!(plan.fallback_conflicts[0].target_a, "pr-1");
        assert_eq!(plan.fallback_conflicts[0].target_b, "pr-2");

        // Batch 0: pr-1 + pr-3 (FIFO non-conflicting); Batch 1: pr-2
        assert_eq!(plan.batches.len(), 2);
        assert_eq!(plan.batches[0].targets, vec!["pr-1", "pr-3"]);
        assert_eq!(plan.batches[1].targets, vec!["pr-2"]);

        let _ = fs::remove_dir_all(&repo);
    }
}
