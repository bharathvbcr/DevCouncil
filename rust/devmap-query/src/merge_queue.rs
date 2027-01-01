//! Shared N-by-N DevMap merge-queue planner across DevCouncil and Waylode.
//!
//! Computes each target's dirty node bitmap once per planning call via
//! [`crate::stacked::collect_target_dirty_nodes`], evaluates layered blast radius via
//! [`crate::engine::StoreQueryEngine::impact_layered_many`], builds an N-by-N semantic +
//! optional external (`git merge-tree`) conflict matrix, scores merge risk deterministically,
//! enforces hard topological prerequisite ordering (with lowest-risk-first priority among
//! independent targets), and partitions targets into zero-conflict compatible landing batches.
//!
//! Fail-closed: when the CSR sidecar is missing or the base revision cannot be resolved,
//! returns `status = "degraded"`, `verified = false`, and `has_conflicts = None` so callers
//! fall back safely to `git merge-tree` and FIFO ordering.

use crate::engine::StoreQueryEngine;
use crate::model::{IndexState, RecoveryAction, SourceFreshness};
use crate::overlay::{
    compare_dirty_bitmaps_with_csr_and_deltas, delta_target_matches_symbol, symbol_leaf_name,
    CsrDigestLookup, RoaringBitmap, SemanticSymbolLink, SemanticSymbolRef, TargetConflictDelta,
    DEFAULT_SEMANTIC_CONFLICTS_LIMIT, MAX_SEMANTIC_CONFLICTS_LIMIT,
};
use crate::stacked::{
    collect_target_dirty_nodes, name_some_files, run_git_checked, unread_next_to_a_repeat,
    unverified_reason, verify_store_matches_base_sha, BaseHistory, Unlocated,
};
use anyhow::Result;
use devmap_store::{CsrGraphReader, Store};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Default maximum targets accepted in a single merge-queue plan.
pub const DEFAULT_MERGE_QUEUE_MAX_TARGETS: usize = 32;
/// Hard ceiling on targets analyzed in a single merge-queue plan.
pub const MAX_MERGE_QUEUE_TARGETS: usize = 32;
/// Default wall-clock budget in milliseconds for a single merge-queue plan.
pub const DEFAULT_MERGE_QUEUE_BUDGET_MS: u64 = 15_000;
/// Hard ceiling on wall-clock budget in milliseconds for a single merge-queue plan
/// (5 minutes). Only the standalone CLI accepts this much; the daemon refuses a
/// budget it could not wait for (`MAX_DAEMON_MERGE_QUEUE_BUDGET_MS` in devmap-serve).
pub const MAX_MERGE_QUEUE_BUDGET_MS: u64 = 300_000;
/// Default diagnostic entries cap per conflict edge category.
pub const DEFAULT_MERGE_QUEUE_DIAGNOSTICS_LIMIT: usize = DEFAULT_SEMANTIC_CONFLICTS_LIMIT;

const BLAST_IMPACT_TOKEN_BUDGET: u32 = 4_000;
const BLAST_IMPACT_MIN_CONFIDENCE: f32 = 0.5;
const BLAST_IMPACT_MAX_DEPTH: usize = 3;
const MAX_BLAST_SEEDS_PER_TARGET: usize = 64;

/// External (non-CSR) conflict pair supplied by a caller such as `git merge-tree`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalConflictPair {
    pub target_a: String,
    pub target_b: String,
    #[serde(default = "default_external_conflict_source")]
    pub source: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// A target that fails to cleanly merge into `base_head_sha` via `git merge-tree`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BaseMergeConflict {
    pub target: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// A target whose merge could not be checked in full, such as a worktree that
/// could not be snapshotted, or a change of a symbol the index does not hold. The other targets keep their answer; the plan as a whole is
/// not verified.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnverifiedMergeTarget {
    pub target: String,
    pub reason: String,
}

fn default_external_conflict_source() -> String {
    "git_merge_tree".to_string()
}

/// Options controlling [`plan_merge_queue`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeQueuePlanOptions {
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default = "default_diagnostics_limit")]
    pub limit: usize,
    #[serde(default = "default_max_targets")]
    pub max_targets: usize,
    #[serde(default = "default_budget_ms")]
    pub budget_ms: u64,
    #[serde(default)]
    pub external_conflicts: Vec<ExternalConflictPair>,
    /// Optional base-branch merge conflicts (e.g. from quarantined `git merge-tree`
    /// against `base_sha`).
    #[serde(default)]
    pub base_conflicts: Vec<BaseMergeConflict>,
    /// Targets whose merge could not be checked. Any entry makes the plan
    /// unverified.
    #[serde(default)]
    pub unverified_targets: Vec<UnverifiedMergeTarget>,
    /// Optional explicit hot-file paths per target (keyed by target identifier).
    #[serde(default)]
    pub hot_files: BTreeMap<String, Vec<String>>,
    /// When `true` (default), execute a single quarantined
    /// `git merge-tree --write-tree --name-only --no-messages --stdin` pass over
    /// all commit-resolvable target pairs and merge textual conflicts into the
    /// N-by-N conflict matrix.
    #[serde(default = "default_include_merge_tree")]
    pub include_merge_tree: bool,
    /// When `true`, treat `caller_callee_1hop` links as hard batch-splitting
    /// conflicts in `conflict_matrix` and `conflict_adj`. When `false` (default),
    /// pure 1-hop links are recorded in `advisory_links` and used as soft
    /// ordering preferences in `recommended_order` without splitting batches.
    #[serde(default)]
    pub block_on_1hop: bool,
}

fn default_diagnostics_limit() -> usize {
    DEFAULT_MERGE_QUEUE_DIAGNOSTICS_LIMIT
}

fn default_max_targets() -> usize {
    DEFAULT_MERGE_QUEUE_MAX_TARGETS
}

fn default_budget_ms() -> u64 {
    DEFAULT_MERGE_QUEUE_BUDGET_MS
}

fn default_include_merge_tree() -> bool {
    true
}

impl Default for MergeQueuePlanOptions {
    fn default() -> Self {
        Self {
            base_ref: None,
            limit: DEFAULT_MERGE_QUEUE_DIAGNOSTICS_LIMIT,
            max_targets: DEFAULT_MERGE_QUEUE_MAX_TARGETS,
            budget_ms: DEFAULT_MERGE_QUEUE_BUDGET_MS,
            external_conflicts: Vec::new(),
            base_conflicts: Vec::new(),
            unverified_targets: Vec::new(),
            hot_files: BTreeMap::new(),
            include_merge_tree: true,
            block_on_1hop: false,
        }
    }
}

/// One conflicting pair in the N-by-N merge-queue conflict matrix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeQueueConflictEdge {
    pub target_a: String,
    pub target_b: String,
    /// Primary relation: `"same_csr_node"`, `"path_add_add_collision"` (two
    /// targets put different things at one path, submodules included),
    /// `"caller_callee_1hop"`, or `"git_merge_tree"`.
    pub relation: String,
    pub direct_symbol_overlap: usize,
    pub path_add_add_collisions: usize,
    pub caller_callee_links: usize,
    pub git_merge_tree_conflict: bool,
    #[serde(default)]
    pub direct_symbols: Vec<SemanticSymbolRef>,
    #[serde(default)]
    pub added_path_collisions: Vec<String>,
    #[serde(default)]
    pub caller_callee_edges: Vec<SemanticSymbolLink>,
    #[serde(default)]
    pub merge_tree_paths: Vec<String>,
    /// Optional 1-hop dependency direction (`"a_calls_b"`, `"b_calls_a"`, or `"bidirectional"`).
    #[serde(default)]
    pub dependency_direction: Option<String>,
    /// True when this directed dependency edge was intentionally broken during
    /// topological ordering to resolve a strongly connected component (cycle).
    #[serde(default)]
    pub cycle_break_edge: bool,
}

/// Per-target merge risk breakdown and placement in the recommended queue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeQueueTargetRisk {
    pub target: String,
    #[serde(default)]
    pub merge_base: Option<String>,
    pub risk_score: u64,
    /// `"low"`, `"medium"`, or `"high"`.
    pub risk_tier: String,
    pub blast_radius: usize,
    pub conflict_degree: usize,
    pub touched_symbols: usize,
    pub hot_file_overlap: usize,
    /// 0-based index in `compatible_batches`. When `conflicts_with_base` or
    /// `merge_unverified` is `true`, the target is excluded from
    /// `compatible_batches` and this is set to `compatible_batches.len()`,
    /// which names no batch.
    pub batch_index: usize,
    /// 1-based rank in `recommended_order` (1 = lowest risk, land first).
    pub rank: usize,
    /// `true` when this target fails to cleanly merge into `base_head_sha`.
    #[serde(default)]
    pub conflicts_with_base: bool,
    /// Conflicting paths reported by `git merge-tree` against `base_head_sha`.
    #[serde(default)]
    pub base_conflict_paths: Vec<String>,
    /// `true` when this target's merge could not be fully checked; the cause is in
    /// `unverified_targets`.
    #[serde(default)]
    pub merge_unverified: bool,
}

/// One zero-conflict compatible batch of targets that can be verified and landed together.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompatibleBatch {
    pub batch_index: usize,
    pub targets: Vec<String>,
    pub max_risk_score: u64,
    pub total_risk_score: u64,
}

/// Full N-by-N merge-queue plan returned by [`plan_merge_queue`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeQueuePlanReport {
    #[serde(default)]
    pub index_state: IndexState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_action: Option<RecoveryAction>,
    #[serde(default)]
    pub source_freshness: SourceFreshness,
    /// `"clean"`, `"conflicts"`, or `"degraded"`.
    pub status: String,
    /// `true` only when the CSR graph and base revision were verified without degradation.
    pub verified: bool,
    pub csr_graph_available: bool,
    pub csr_generation: Option<u64>,
    pub base_head_sha: Option<String>,
    pub degraded_reason: Option<String>,
    #[serde(default)]
    pub diagnostic_note: Option<String>,
    /// `Some(true)` on conflicts, `Some(false)` when clean, `None` when degraded.
    pub has_conflicts: Option<bool>,
    pub targets_requested: usize,
    pub targets_analyzed: usize,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub targets: Vec<MergeQueueTargetRisk>,
    #[serde(default)]
    pub recommended_order: Vec<String>,
    #[serde(default)]
    pub conflict_matrix: Vec<MergeQueueConflictEdge>,
    /// Targets whose merge into `base_head_sha` conflicts in `git merge-tree`.
    /// Their conflicts with other targets are in `conflict_matrix` like any pair's.
    #[serde(default)]
    pub base_conflicts: Vec<BaseMergeConflict>,
    /// Targets whose merge was not fully checked, with the cause. When there is one,
    /// the plan is `"degraded"` and not `verified`, and the lists above hold
    /// the answer for the other targets.
    #[serde(default)]
    pub unverified_targets: Vec<UnverifiedMergeTarget>,
    /// Soft 1-hop caller-callee ordering advisories when `block_on_1hop` is `false`.
    #[serde(default)]
    pub advisory_links: Vec<MergeQueueConflictEdge>,
    #[serde(default)]
    pub compatible_batches: Vec<CompatibleBatch>,
}

impl MergeQueuePlanReport {
    pub fn degraded(
        targets: &[String],
        base_head_sha: Option<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            index_state: IndexState::Ready,
            recovery_action: None,
            source_freshness: SourceFreshness::default(),
            status: "degraded".to_string(),
            verified: false,
            csr_graph_available: false,
            csr_generation: None,
            base_head_sha,
            degraded_reason: Some(reason.into()),
            diagnostic_note: None,
            has_conflicts: None,
            targets_requested: targets.len(),
            targets_analyzed: 0,
            truncated: false,
            targets: Vec::new(),
            recommended_order: Vec::new(),
            conflict_matrix: Vec::new(),
            base_conflicts: Vec::new(),
            unverified_targets: Vec::new(),
            advisory_links: Vec::new(),
            compatible_batches: Vec::new(),
        }
    }

    /// A truncated plan cannot claim verification or a conflict verdict, also
    /// when the plan is already degraded for another reason: both are reported.
    fn fail_closed_when_truncated(&mut self) {
        if !self.truncated {
            return;
        }
        let truncation = format!(
            "merge-queue plan truncated ({} of {} targets analyzed within cap/budget)",
            self.targets_analyzed, self.targets_requested
        );
        self.fail_closed(truncation);
    }

    /// A plan with a target nobody checked cannot claim verification or a
    /// conflict verdict either. What was found for the other targets stays.
    fn fail_closed_when_unverified(&mut self) {
        if self.unverified_targets.is_empty() {
            return;
        }
        let causes: Vec<String> = self
            .unverified_targets
            .iter()
            .map(|t| format!("'{}': {}", t.target, t.reason))
            .collect();
        self.fail_closed(format!(
            "the merge of {} target(s) was not fully checked: {}",
            causes.len(),
            causes.join("; ")
        ));
    }

    fn fail_closed(&mut self, cause: String) {
        self.status = "degraded".to_string();
        self.verified = false;
        self.has_conflicts = None;
        self.degraded_reason = Some(match self.degraded_reason.take() {
            Some(reason) => format!("{reason}; {cause}"),
            None => cause,
        });
    }
}

/// Pre-collected target state for pure graph-based merge-queue planning.
#[derive(Debug, Clone)]
pub struct PrecollectedMergeTarget {
    pub target: String,
    pub merge_base: Option<String>,
    pub dirty: RoaringBitmap,
    pub declaration_changed: RoaringBitmap,
    pub node_symbols: HashMap<u32, SemanticSymbolRef>,
    pub delta: TargetConflictDelta,
    pub touched_files: BTreeSet<String>,
    pub blast_radius: usize,
    pub truncated: bool,
}

/// Plans an N-by-N merge queue across `targets` (branches, commits, or worktree paths).
///
/// Computes each target's dirty node bitmap once per planning call via
/// [`collect_target_dirty_nodes`] and its layered blast radius via
/// [`StoreQueryEngine::impact_layered_many`], then builds the N-by-N conflict matrix,
/// scores risk, orders lowest-risk-first with topological tie-breaking, and partitions
/// targets into compatible zero-conflict batches.
pub fn plan_merge_queue(
    repo_root: &Path,
    store: &Store,
    targets: &[String],
    opts: &MergeQueuePlanOptions,
) -> Result<MergeQueuePlanReport> {
    StoreQueryEngine::new(store).merge_queue_plan(repo_root, targets, opts)
}

pub(crate) fn plan_merge_queue_inner(
    engine: &StoreQueryEngine<'_>,
    repo_root: &Path,
    targets: &[String],
    opts: &MergeQueuePlanOptions,
) -> Result<MergeQueuePlanReport> {
    plan_merge_queue_inner_with_git_program(engine, repo_root, targets, opts, OsStr::new("git"))
}

pub(crate) fn plan_merge_queue_inner_with_git_program(
    engine: &StoreQueryEngine<'_>,
    repo_root: &Path,
    targets: &[String],
    opts: &MergeQueuePlanOptions,
    merge_tree_git_program: &OsStr,
) -> Result<MergeQueuePlanReport> {
    plan_merge_queue_inner_with_git_program_and_quarantine_dir(
        engine,
        repo_root,
        targets,
        opts,
        merge_tree_git_program,
        None,
    )
}

pub(crate) fn plan_merge_queue_inner_with_git_program_and_quarantine_dir(
    engine: &StoreQueryEngine<'_>,
    repo_root: &Path,
    targets: &[String],
    opts: &MergeQueuePlanOptions,
    merge_tree_git_program: &OsStr,
    quarantine_temp_dir: Option<&Path>,
) -> Result<MergeQueuePlanReport> {
    let _config_scope = devmap_extract::subprocess::config_scope();
    let store = engine.store();
    let started = Instant::now();
    let budget = if opts.budget_ms == 0 {
        Duration::from_millis(DEFAULT_MERGE_QUEUE_BUDGET_MS)
    } else {
        Duration::from_millis(opts.budget_ms)
    };
    let deadline = started.checked_add(budget).unwrap_or(started);

    let explicit_base = opts
        .base_ref
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let indexed_head = store
        .latest_generation_head_sha()
        .ok()
        .flatten()
        .filter(|s| !s.is_empty());
    let current_head = run_git_checked(repo_root, &["rev-parse", "HEAD"])
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let head_drifted = explicit_base.is_none()
        && matches!(
            (indexed_head.as_deref(), current_head.as_deref()),
            (Some(indexed), Some(current)) if indexed != current
        );
    let candidate_base = explicit_base.or(indexed_head).or(current_head);
    let has_built_generation = store.latest_generation_id().ok().flatten().is_some();

    let apply_head_drift = |report: &mut MergeQueuePlanReport| {
        if head_drifted {
            report.index_state = IndexState::Stale;
            report.recovery_action = Some(engine.index_recovery_action_for(repo_root));
            report.verified = false;
        }
    };

    if targets.is_empty() {
        let mut report = MergeQueuePlanReport::degraded(
            targets,
            candidate_base,
            "merge-queue planner requires at least one target",
        );
        apply_head_drift(&mut report);
        return Ok(report);
    }

    let Some(csr_reader) = store.open_latest_csr_sidecar().ok().flatten() else {
        let mut report = MergeQueuePlanReport::degraded(
            targets,
            candidate_base,
            "CSR graph sidecar unavailable; rebuild index with `devmap build` to enable merge-queue planning",
        );
        if has_built_generation {
            report.index_state = IndexState::Degraded;
            report.recovery_action = Some(engine.index_recovery_action_for(repo_root));
        }
        return Ok(report);
    };

    let Some(raw_base) = candidate_base else {
        let mut report = MergeQueuePlanReport::degraded(
            targets,
            None,
            "base revision could not be resolved for merge-queue planning",
        );
        apply_head_drift(&mut report);
        return Ok(report);
    };

    let verify_base_spec = format!("{raw_base}^{{commit}}");
    let Ok(resolved_base_bytes) =
        run_git_checked(repo_root, &["rev-parse", "--verify", &verify_base_spec])
    else {
        let mut report = MergeQueuePlanReport::degraded(
            targets,
            None,
            format!("base revision '{raw_base}' could not be resolved for merge-queue planning"),
        );
        apply_head_drift(&mut report);
        return Ok(report);
    };
    let Some(base_sha) = String::from_utf8(resolved_base_bytes)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        let mut report = MergeQueuePlanReport::degraded(
            targets,
            None,
            format!("base revision '{raw_base}' resolved to an invalid commit SHA"),
        );
        apply_head_drift(&mut report);
        return Ok(report);
    };

    if let Err(reason) = verify_store_matches_base_sha(store, &base_sha) {
        let mut report = MergeQueuePlanReport::degraded(targets, Some(base_sha), reason);
        // A built store indexed at another commit cannot answer for this base:
        // stamp it Stale with the rebuild command, like the HEAD-drift path.
        if has_built_generation {
            report.index_state = IndexState::Stale;
            report.recovery_action = Some(engine.index_recovery_action_for(repo_root));
        }
        apply_head_drift(&mut report);
        return Ok(report);
    }

    // Deduplicate while preserving deterministic caller order, capped at max_targets.
    let cap = opts.max_targets.clamp(1, MAX_MERGE_QUEUE_TARGETS);
    let mut unique_targets: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for raw in targets {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            unique_targets.push(trimmed.to_string());
        }
    }
    if unique_targets.is_empty() {
        let mut report = MergeQueuePlanReport::degraded(
            targets,
            Some(base_sha),
            "merge-queue planner requires at least one non-empty target",
        );
        apply_head_drift(&mut report);
        return Ok(report);
    }

    let mut truncated = unique_targets.len() > cap;
    if truncated {
        unique_targets.truncate(cap);
    }

    let lookup = CsrDigestLookup::from_reader(&csr_reader);
    let mut precollected: Vec<PrecollectedMergeTarget> = Vec::with_capacity(unique_targets.len());
    let mut resolved_commits: Vec<Option<String>> = Vec::with_capacity(unique_targets.len());
    let mut has_unlocated_by_target: Vec<bool> = Vec::with_capacity(unique_targets.len());
    type Gaps = (BTreeMap<String, BTreeSet<String>>, Vec<Unlocated>);
    let mut gaps_by_target: Vec<(String, Gaps)> = Vec::new();
    let history = BaseHistory::new(
        merge_tree_git_program,
        repo_root,
        &base_sha,
        Some(deadline),
        engine.cancel(),
    );
    let mut excluded: BTreeSet<String> = BTreeSet::new();

    enum TargetCollectSlot {
        Done(Box<crate::stacked::TargetDirtyCollection>),
        TimedOut,
        Err(anyhow::Error),
    }

    let mut slots: Vec<Option<TargetCollectSlot>> =
        (0..unique_targets.len()).map(|_| None).collect();
    if unique_targets.len() == 1 {
        if Instant::now() >= deadline {
            slots[0] = Some(TargetCollectSlot::TimedOut);
        } else {
            slots[0] = Some(
                match collect_target_dirty_nodes(store, &lookup, &unique_targets[0], &history) {
                    Ok(col) => TargetCollectSlot::Done(Box::new(col)),
                    Err(err) => TargetCollectSlot::Err(err),
                },
            );
        }
    } else {
        let concurrency = merge_queue_worker_concurrency(unique_targets.len());
        let next_idx = AtomicUsize::new(0);
        let stop_early = AtomicBool::new(false);
        let target_refs = &unique_targets;
        let lookup_ref = &lookup;
        let history_ref = &history;

        let worker_results: Vec<Vec<(usize, TargetCollectSlot)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(concurrency);
            for _ in 0..concurrency {
                let next_idx = &next_idx;
                let stop_early = &stop_early;
                handles.push(scope.spawn(move || {
                    let _worker_config_scope = devmap_extract::subprocess::config_scope();
                    let mut local = Vec::new();
                    loop {
                        if stop_early.load(Ordering::Acquire) {
                            break;
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= target_refs.len() {
                            break;
                        }
                        if Instant::now() >= deadline {
                            local.push((idx, TargetCollectSlot::TimedOut));
                            break;
                        }
                        let slot = match collect_target_dirty_nodes(
                            store,
                            lookup_ref,
                            &target_refs[idx],
                            history_ref,
                        ) {
                            Ok(col) => TargetCollectSlot::Done(Box::new(col)),
                            Err(err) => {
                                stop_early.store(true, Ordering::Release);
                                TargetCollectSlot::Err(err)
                            }
                        };
                        local.push((idx, slot));
                    }
                    local
                }));
            }
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .expect("merge-queue target collection worker panicked")
                })
                .collect()
        });
        for batch in worker_results {
            for (idx, slot) in batch {
                slots[idx] = Some(slot);
            }
        }
    }

    // Propagate cancellation before any degraded error report.
    for slot in &mut slots {
        if let Some(TargetCollectSlot::Err(err)) = slot {
            if err
                .downcast_ref::<crate::cancel::QueryCancelled>()
                .is_some()
            {
                let Some(TargetCollectSlot::Err(err)) = slot.take() else {
                    unreachable!();
                };
                return Err(err);
            }
        }
    }

    // Reassemble collected targets in deterministic caller order.
    for (idx, slot) in slots.into_iter().enumerate() {
        let target = &unique_targets[idx];
        let col = match slot {
            Some(TargetCollectSlot::Done(col)) => *col,
            Some(TargetCollectSlot::TimedOut) | None => {
                truncated = true;
                continue;
            }
            Some(TargetCollectSlot::Err(err)) => {
                let mut report = MergeQueuePlanReport::degraded(
                    targets,
                    Some(base_sha),
                    format!("failed to collect dirty nodes for target '{target}': {err}"),
                );
                apply_head_drift(&mut report);
                return Ok(report);
            }
        };

        // Compute layered blast radius once per target using `impact_layered_many`.
        let seeds = collect_blast_seeds(&col.node_symbols, &col.touched_files);
        let blast_radius = if seeds.is_empty() {
            0
        } else {
            match engine.impact_layered_many(
                &seeds,
                BLAST_IMPACT_TOKEN_BUDGET,
                BLAST_IMPACT_MIN_CONFIDENCE,
                BLAST_IMPACT_MAX_DEPTH,
            ) {
                Ok(layered) => layered.blast_radius.total_impacted as usize,
                Err(_) => 0,
            }
        };

        if col.truncated {
            truncated = true;
        }
        has_unlocated_by_target.push(!col.unlocated.is_empty());
        resolved_commits.push(col.commit_sha);
        gaps_by_target.push((target.clone(), (col.unindexed, col.unlocated)));
        excluded.extend(col.excluded);
        precollected.push(PrecollectedMergeTarget {
            target: target.clone(),
            merge_base: Some(col.merge_base_sha),
            dirty: col.dirty,
            declaration_changed: col.declaration_changed,
            node_symbols: col.node_symbols,
            delta: col.delta,
            touched_files: col.touched_files,
            blast_radius,
            truncated: col.truncated,
        });
    }

    if precollected.is_empty() {
        let mut report = MergeQueuePlanReport::degraded(
            targets,
            Some(base_sha),
            "merge-queue planner wall-clock budget expired before analyzing any target",
        );
        apply_head_drift(&mut report);
        return Ok(report);
    }

    let mut notes: Vec<String> = Vec::new();
    #[cfg(not(feature = "parse"))]
    notes.push(
        "devmap-query built without `parse` feature; using base CSR graph and path-level add/add conflict detection only"
            .to_string(),
    );

    let mut merged_opts = opts.clone();
    if opts.include_merge_tree {
        match run_native_git_merge_tree_with_program(
            merge_tree_git_program,
            repo_root,
            &base_sha,
            &precollected,
            &resolved_commits,
            &has_unlocated_by_target,
            deadline,
            engine.cancel(),
            quarantine_temp_dir,
        ) {
            Ok(outcome) => {
                merged_opts.base_conflicts.extend(outcome.base_conflicts);
                merged_opts
                    .unverified_targets
                    .extend(outcome.unverified_targets);
                merged_opts
                    .external_conflicts
                    .extend(outcome.pairwise_conflicts);
            }
            Err(reason) => {
                // A caller that stopped waiting is not a degraded plan.
                engine.cancel().check()?;
                let mut report = MergeQueuePlanReport::degraded(targets, Some(base_sha), reason);
                report.csr_graph_available = true;
                report.csr_generation = Some(csr_reader.generation());
                if !notes.is_empty() {
                    report.diagnostic_note = Some(notes.join("; "));
                }
                apply_head_drift(&mut report);
                return Ok(report);
            }
        }
    } else {
        notes.push("native git merge-tree textual conflict checks disabled".to_string());
    }

    // A changed symbol without a node was compared by name only: nobody looked at
    // its callers. Where the file conflicts with the base that is the answer. A
    // file git did not find in the base can hold any such symbol.
    for (target, (mut unindexed, unlocated)) in gaps_by_target {
        for conflict in &merged_opts.base_conflicts {
            if conflict.target == target {
                unindexed.retain(|path, _| !conflict.paths.contains(path));
            }
        }
        if let Some(reason) = unverified_reason(&unindexed, &unlocated) {
            merged_opts
                .unverified_targets
                .push(UnverifiedMergeTarget { target, reason });
        }
    }

    if !excluded.is_empty() {
        notes.push(format!(
            "{} changed file(s) are left out of the index and were not compared by symbol: {}",
            excluded.len(),
            name_some_files(excluded.iter())
        ));
    }

    let diagnostic_note: Option<String> = if notes.is_empty() {
        None
    } else {
        Some(notes.join("; "))
    };

    let mut report = plan_merge_queue_from_targets(
        &precollected,
        &csr_reader,
        Some(base_sha),
        &merged_opts,
        diagnostic_note,
    );
    report.targets_requested = targets.len();
    report.truncated = report.truncated || truncated;
    report.fail_closed_when_truncated();
    apply_head_drift(&mut report);
    Ok(report)
}

const MERGE_TREE_STDOUT_CAP: usize = 8 * 1024 * 1024;
const MERGE_TREE_STDERR_CAP: usize = 64 * 1024;

fn is_valid_commit_hex(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_safe_repo_rel_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\0')
        || path.contains('\r')
        || path.contains('\n')
    {
        return false;
    }
    !path.split('/').any(|seg| seg == "..")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MergeTreePairOutcome {
    has_conflict: bool,
    paths: Vec<String>,
}

/// Parses NUL-delimited stdout from `git merge-tree --write-tree --name-only --no-messages --stdin`.
///
/// Each input pair produces one record:
/// - Clean merge:     `1\0<tree_oid>\0\0`
/// - Conflict merge:  `0\0<tree_oid>\0<path1>\0<path2>\0...\0\0`
fn parse_merge_tree_stdin_output(
    stdout: &[u8],
    expected_pairs: usize,
) -> std::result::Result<Vec<MergeTreePairOutcome>, String> {
    if expected_pairs == 0 {
        return Ok(Vec::new());
    }
    if stdout.is_empty() || *stdout.last().unwrap_or(&0) != 0 {
        return Err(
            "native git merge-tree returned truncated or non-NUL-terminated output".to_string(),
        );
    }
    // Drop the trailing NUL so `split` yields exact NUL-terminated tokens.
    let tokens: Vec<&[u8]> = stdout[..stdout.len() - 1].split(|&b| b == 0).collect();
    let mut idx = 0usize;
    let mut outcomes = Vec::with_capacity(expected_pairs);

    for pair_idx in 0..expected_pairs {
        let Some(status_bytes) = tokens.get(idx) else {
            return Err(format!(
                "native git merge-tree output ended early at pair {pair_idx} of {expected_pairs}"
            ));
        };
        idx += 1;
        let has_conflict = match *status_bytes {
            b"1" => false,
            b"0" => true,
            other => {
                return Err(format!(
                    "native git merge-tree returned unexpected status token {:?} at pair {pair_idx}",
                    String::from_utf8_lossy(other)
                ));
            }
        };

        let Some(tree_bytes) = tokens.get(idx) else {
            return Err(format!(
                "native git merge-tree missing tree OID at pair {pair_idx}"
            ));
        };
        idx += 1;
        let Ok(tree_oid) = std::str::from_utf8(tree_bytes) else {
            return Err(format!(
                "native git merge-tree returned non-UTF-8 tree OID at pair {pair_idx}"
            ));
        };
        if !is_valid_commit_hex(tree_oid) {
            return Err(format!(
                "native git merge-tree returned invalid tree OID {:?} at pair {pair_idx}",
                tree_oid
            ));
        }

        let mut paths = BTreeSet::new();
        let mut terminated = false;
        while let Some(tok) = tokens.get(idx) {
            idx += 1;
            if tok.is_empty() {
                terminated = true;
                break;
            }
            if has_conflict {
                let path = String::from_utf8_lossy(tok).into_owned();
                if is_safe_repo_rel_path(&path) {
                    paths.insert(path);
                }
            }
        }
        if !terminated {
            return Err(format!(
                "native git merge-tree missing record terminator at pair {pair_idx}"
            ));
        }
        outcomes.push(MergeTreePairOutcome {
            has_conflict,
            paths: paths.into_iter().collect(),
        });
    }

    if idx != tokens.len() {
        return Err(format!(
            "native git merge-tree returned unexpected trailing tokens ({} extra)",
            tokens.len().saturating_sub(idx)
        ));
    }
    Ok(outcomes)
}

struct NativeMergeTreeOutcome {
    base_conflicts: Vec<BaseMergeConflict>,
    pairwise_conflicts: Vec<ExternalConflictPair>,
    unverified_targets: Vec<UnverifiedMergeTarget>,
}

const SNAPSHOT_STDOUT_CAP: usize = 4 * 1024 * 1024;
const SNAPSHOT_STDERR_CAP: usize = 64 * 1024;

fn is_internal_state_path(path: &str) -> bool {
    devmap_extract::paths::STATE_DIR_NAMES
        .iter()
        .any(|dir| path == *dir || path.starts_with(&format!("{dir}/")))
        || path == ".gitpulse"
        || path.starts_with(".gitpulse/")
}

struct QuarantinedGitStep<'a> {
    quarantine: &'a devmap_extract::subprocess::ObjectQuarantine,
    program: &'a OsStr,
    root: &'a Path,
    deadline: Instant,
    cancel: &'a crate::cancel::Cancel,
}

impl<'a> QuarantinedGitStep<'a> {
    fn run(
        &self,
        extra_args: &[&str],
        index_file: Option<&Path>,
        extra_env: &[(&str, &str)],
        stdin: &[u8],
        step_label: &str,
    ) -> std::result::Result<Vec<u8>, String> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "worktree snapshot timed out: wall-clock budget exhausted before {step_label}"
            ));
        }

        const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let hooks_cfg = format!("core.hooksPath={NULL_DEVICE}");
        let mut args: Vec<&str> = Vec::with_capacity(12 + extra_args.len());
        args.extend_from_slice(&[
            "-c",
            hooks_cfg.as_str(),
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.file.allow=never",
            "-c",
            "submodule.recurse=false",
            "-c",
            "core.quotePath=false",
            // A split index is written as a second file in the worktree's git
            // directory, wherever GIT_INDEX_FILE points.
            "-c",
            "core.splitIndex=false",
        ]);
        args.extend_from_slice(extra_args);

        let mut cmd = self
            .quarantine
            .git_with_program(self.program, self.root, args)
            .map_err(|e| format!("worktree snapshot {step_label} setup failed: {e}"))?;
        if let Some(idx_path) = index_file {
            cmd.env(
                "GIT_INDEX_FILE",
                devmap_extract::subprocess::plain_path(idx_path),
            );
        }
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }

        let bounds = devmap_extract::subprocess::Bounds {
            deadline: remaining,
            stdout_cap: SNAPSHOT_STDOUT_CAP,
            stderr_cap: SNAPSHOT_STDERR_CAP,
        };
        let captured = devmap_extract::subprocess::run_bounded_with_stdin_until(
            &mut cmd,
            stdin,
            bounds,
            || self.cancel.is_cancelled(),
        )
        .map_err(|err| match err {
            devmap_extract::subprocess::Failure::Deadline { .. } => {
                format!("worktree snapshot {step_label} timed out within wall-clock budget")
            }
            other => format!("worktree snapshot {step_label} execution failed: {other}"),
        })?;

        if captured.stdout_truncated {
            return Err(format!(
                "worktree snapshot {step_label} stdout exceeded {SNAPSHOT_STDOUT_CAP} bytes; failing closed"
            ));
        }
        if !captured.status.success() {
            let stderr = String::from_utf8_lossy(&captured.stderr);
            return Err(format!(
                "worktree snapshot {step_label} exited with {} ({})",
                captured.status,
                stderr.trim()
            ));
        }
        Ok(captured.stdout)
    }
}

/// Copies the worktree's own index to `temp_index`, and answers `false` when the
/// worktree has none.
///
/// The copy carries the file times and sizes git recorded, so `git add` reads
/// only the files that changed; an index made by `read-tree` has none and has
/// every tracked file read and hashed. The copy keeps the modification time too:
/// git compares the content of a file as new as its index, and a newer copy
/// would take a just-edited file for an unchanged one.
fn copy_worktree_index(git_dir: &Path, temp_index: &Path) -> std::io::Result<bool> {
    let mut source = match std::fs::File::open(git_dir.join("index")) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let modified = source.metadata()?.modified()?;
    let mut copy = std::fs::File::create_new(temp_index)?;
    std::io::copy(&mut source, &mut copy)?;
    copy.set_modified(modified)?;
    Ok(true)
}

/// Snapshots a local worktree directory into an ephemeral commit inside `quarantine`
/// using a temporary `GIT_INDEX_FILE` outside the repository. Git itself writes
/// nothing to `.git/objects`, `.git/refs`, or the worktree's `.git/index`.
///
/// `git add` also runs the clean filters the operator configured (git-lfs is
/// one) on changed and untracked files, and what such a program writes is not
/// quarantined: `git lfs clean` stores its object under `.git/lfs/objects`, as
/// it does for the operator's own `git add`. A filter that only the
/// repository's config defines does not run (see `dc_proc::filter_overrides`),
/// so the files it covers are snapshotted unfiltered and can show a conflict
/// that a real commit would not have.
fn snapshot_worktree_in_quarantine(
    quarantine: &devmap_extract::subprocess::ObjectQuarantine,
    program: &OsStr,
    worktree_path: &Path,
    target_idx: usize,
    deadline: Instant,
    cancel: &crate::cancel::Cancel,
) -> std::result::Result<String, String> {
    let runner = QuarantinedGitStep {
        quarantine,
        program,
        root: worktree_path,
        deadline,
        cancel,
    };
    let rev_bytes = runner.run(
        &[
            "rev-parse",
            "--absolute-git-dir",
            "--verify",
            "HEAD^{commit}",
        ],
        None,
        &[],
        &[],
        "rev-parse HEAD",
    )?;
    let rev_output = String::from_utf8(rev_bytes)
        .map_err(|_| "worktree snapshot rev-parse returned non-UTF-8 output".to_string())?;
    let rev_trimmed = rev_output.trim_end_matches(['\r', '\n']);
    let Some((git_dir_raw, head_sha_raw)) = rev_trimmed.rsplit_once('\n') else {
        return Err(format!(
            "worktree snapshot rev-parse returned unexpected output {rev_output:?}"
        ));
    };
    let git_dir = git_dir_raw.trim_end_matches('\r');
    let head_sha = head_sha_raw.trim().to_string();
    if !is_valid_commit_hex(&head_sha) {
        return Err(format!(
            "worktree snapshot rev-parse HEAD returned invalid commit SHA {head_sha:?}"
        ));
    }

    let temp_index = quarantine
        .path()
        .join(format!("snapshot-{target_idx}.index"));

    let seeded = copy_worktree_index(Path::new(git_dir), &temp_index)
        .map_err(|e| format!("worktree snapshot could not copy the worktree's index: {e}"))?;
    if !seeded {
        runner.run(
            &["read-tree", &head_sha],
            Some(&temp_index),
            &[],
            &[],
            "read-tree HEAD",
        )?;
    }

    // Stage all tracked modifications and deletions into the temporary index.
    runner.run(&["add", "-u"], Some(&temp_index), &[], &[], "add -u")?;

    // Discover non-ignored untracked files relative to the temporary index, excluding
    // internal DevMap/DevCouncil/GitPulse state directories.
    let untracked_bytes = runner.run(
        &["ls-files", "--others", "--exclude-standard", "-z"],
        Some(&temp_index),
        &[],
        &[],
        "ls-files --others",
    )?;
    let mut untracked_stdin = Vec::new();
    for raw in untracked_bytes.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        if let Ok(path) = std::str::from_utf8(raw) {
            if is_internal_state_path(path) {
                continue;
            }
        }
        untracked_stdin.extend_from_slice(raw);
        untracked_stdin.push(0);
    }
    if !untracked_stdin.is_empty() {
        runner.run(
            &[
                "add",
                "--sparse",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            Some(&temp_index),
            &[],
            &untracked_stdin,
            "add untracked",
        )?;
    }

    let tree_bytes = runner.run(&["write-tree"], Some(&temp_index), &[], &[], "write-tree")?;
    let _ = std::fs::remove_file(&temp_index);
    let tree_oid = String::from_utf8(tree_bytes)
        .map_err(|_| "worktree snapshot write-tree returned non-UTF-8 output".to_string())?
        .trim()
        .to_string();
    if !is_valid_commit_hex(&tree_oid) {
        return Err(format!(
            "worktree snapshot write-tree returned invalid tree OID {tree_oid:?}"
        ));
    }

    let commit_bytes = runner.run(
        &[
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &tree_oid,
            "-p",
            &head_sha,
            "-m",
            "devmap ephemeral worktree snapshot",
        ],
        None,
        &[
            ("GIT_AUTHOR_NAME", "devmap-snapshot"),
            ("GIT_AUTHOR_EMAIL", "devmap-snapshot@local"),
            ("GIT_COMMITTER_NAME", "devmap-snapshot"),
            ("GIT_COMMITTER_EMAIL", "devmap-snapshot@local"),
            ("GIT_AUTHOR_DATE", "1970-01-01T00:00:00Z"),
            ("GIT_COMMITTER_DATE", "1970-01-01T00:00:00Z"),
        ],
        &[],
        "commit-tree",
    )?;
    let commit_sha = String::from_utf8(commit_bytes)
        .map_err(|_| "worktree snapshot commit-tree returned non-UTF-8 output".to_string())?
        .trim()
        .to_string();
    if !is_valid_commit_hex(&commit_sha) {
        return Err(format!(
            "worktree snapshot commit-tree returned invalid commit SHA {commit_sha:?}"
        ));
    }
    Ok(commit_sha)
}

fn merge_queue_worker_concurrency(item_count: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    cpus.clamp(1, 8).min(item_count.max(1))
}

struct MergeTreePairFilterProfile {
    eligible: bool,
    files_lower: HashSet<String>,
    ancestors_lower: HashSet<String>,
}

fn build_merge_tree_filter_profile(
    base_sha: &str,
    target: &PrecollectedMergeTarget,
    has_unlocated: bool,
) -> MergeTreePairFilterProfile {
    if target.truncated || has_unlocated || target.merge_base.as_deref() != Some(base_sha) {
        return MergeTreePairFilterProfile {
            eligible: false,
            files_lower: HashSet::new(),
            ancestors_lower: HashSet::new(),
        };
    }
    // Fail closed on any submodule change.
    let has_submodule =
        target.delta.path_ends.values().any(|end| {
            end.was_submodule || matches!(end.end, crate::overlay::PathEnd::Submodule(_))
        });
    if has_submodule {
        return MergeTreePairFilterProfile {
            eligible: false,
            files_lower: HashSet::new(),
            ancestors_lower: HashSet::new(),
        };
    }
    // Fail closed on any potential rename or copy target: a target with both
    // deletions and additions can trigger git merge-tree rename detection.
    let has_deletion = target
        .delta
        .path_ends
        .values()
        .any(|end| end.end == crate::overlay::PathEnd::Nothing);
    let has_addition = !target.delta.added_files.is_empty();
    if has_deletion && has_addition {
        return MergeTreePairFilterProfile {
            eligible: false,
            files_lower: HashSet::new(),
            ancestors_lower: HashSet::new(),
        };
    }

    let mut files_lower = HashSet::new();
    let mut ancestors_lower = HashSet::new();
    let all_paths = target
        .touched_files
        .iter()
        .chain(target.delta.changed_paths.iter())
        .chain(target.delta.added_files.iter())
        .chain(target.delta.path_ends.keys());
    for path in all_paths {
        if !is_safe_repo_rel_path(path) || path.contains('\\') {
            return MergeTreePairFilterProfile {
                eligible: false,
                files_lower: HashSet::new(),
                ancestors_lower: HashSet::new(),
            };
        }
        let lower = path.to_lowercase();
        let leaf = lower.rsplit('/').next().unwrap_or(lower.as_str());
        if leaf == ".gitmodules" || leaf == ".gitattributes" {
            return MergeTreePairFilterProfile {
                eligible: false,
                files_lower: HashSet::new(),
                ancestors_lower: HashSet::new(),
            };
        }
        let mut slice = lower.as_str();
        while let Some((parent, _)) = slice.rsplit_once('/') {
            if !parent.is_empty() {
                ancestors_lower.insert(parent.to_string());
            }
            slice = parent;
        }
        files_lower.insert(lower);
    }

    MergeTreePairFilterProfile {
        eligible: true,
        files_lower,
        ancestors_lower,
    }
}

/// Conservative disjoint-file-set pre-filter for pairwise `git merge-tree --stdin`
/// checks. Always fails closed (includes the pair) unless both targets have
/// `merge_base == Some(base_sha)`, `!truncated`, no unlocated/submodule/rename
/// ambiguity, and provably disjoint touched-path and directory-prefix sets
/// (case-insensitively).
fn select_merge_tree_pairwise_indices(
    base_sha: &str,
    precollected: &[PrecollectedMergeTarget],
    effective_commits: &[(usize, String)],
    has_unlocated: &[bool],
) -> Vec<(usize, usize)> {
    let n = effective_commits.len();
    let profiles: Vec<MergeTreePairFilterProfile> = effective_commits
        .iter()
        .map(|(orig_idx, _)| {
            build_merge_tree_filter_profile(
                base_sha,
                &precollected[*orig_idx],
                has_unlocated.get(*orig_idx).copied().unwrap_or(true),
            )
        })
        .collect();
    let mut pairwise_indices: Vec<(usize, usize)> = Vec::with_capacity(n.saturating_sub(1) * n / 2);
    for i in 0..n {
        for j in (i + 1)..n {
            let pa = &profiles[i];
            let pb = &profiles[j];
            let provably_disjoint = pa.eligible
                && pb.eligible
                && pa.files_lower.is_disjoint(&pb.files_lower)
                && pa.files_lower.is_disjoint(&pb.ancestors_lower)
                && pb.files_lower.is_disjoint(&pa.ancestors_lower);
            if !provably_disjoint {
                pairwise_indices.push((i, j));
            }
        }
    }
    pairwise_indices
}

#[allow(clippy::too_many_arguments)]
fn run_native_git_merge_tree_with_program(
    program: &OsStr,
    repo_root: &Path,
    base_sha: &str,
    precollected: &[PrecollectedMergeTarget],
    resolved_commits: &[Option<String>],
    has_unlocated: &[bool],
    deadline: Instant,
    cancel: &crate::cancel::Cancel,
    quarantine_temp_dir: Option<&Path>,
) -> std::result::Result<NativeMergeTreeOutcome, String> {
    if precollected.is_empty() {
        return Ok(NativeMergeTreeOutcome {
            base_conflicts: Vec::new(),
            pairwise_conflicts: Vec::new(),
            unverified_targets: Vec::new(),
        });
    }
    if !is_valid_commit_hex(base_sha) {
        return Err(format!(
            "native git merge-tree refused non-commit base SHA {base_sha:?}"
        ));
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(
            "native git merge-tree timed out: wall-clock budget exhausted before merge-tree check"
                .to_string(),
        );
    }

    // Fail closed: set up the object quarantine before spawning any git command
    // so read-only planning never has git write loose trees, blobs, or snapshot
    // commits into `.git/objects`.
    let quarantine = match quarantine_temp_dir {
        Some(base) => devmap_extract::subprocess::ObjectQuarantine::new_in(repo_root, base),
        None => devmap_extract::subprocess::ObjectQuarantine::new(repo_root),
    }
    .map_err(|e| format!("native git merge-tree object quarantine setup failed: {e}"))?;

    // Resolve every target to a commit SHA, snapshotting local dirty worktrees into
    // ephemeral commits inside the same ObjectQuarantine. Multiple independent
    // worktrees are snapshotted in parallel using distinct `snapshot-{target_idx}.index`
    // files. A worktree that cannot be snapshotted is left out and named; the others
    // are still checked.
    let mut worktree_indices: Vec<usize> = Vec::new();
    for (idx, (target, maybe_sha)) in precollected.iter().zip(resolved_commits.iter()).enumerate() {
        match maybe_sha {
            Some(sha) => {
                if !is_valid_commit_hex(sha) {
                    return Err(format!(
                        "native git merge-tree refused non-commit SHA {sha:?} for target '{}'",
                        target.target
                    ));
                }
            }
            None => worktree_indices.push(idx),
        }
    }

    let mut worktree_outcomes: HashMap<usize, std::result::Result<String, String>> =
        HashMap::with_capacity(worktree_indices.len());
    if worktree_indices.len() == 1 {
        let idx = worktree_indices[0];
        let now = Instant::now();
        let share = deadline.saturating_duration_since(now) / 2;
        let res = snapshot_worktree_in_quarantine(
            &quarantine,
            program,
            Path::new(&precollected[idx].target),
            idx,
            now + share,
            cancel,
        );
        if let Err(ref reason) = res {
            if cancel.is_cancelled() {
                return Err(reason.clone());
            }
        }
        worktree_outcomes.insert(idx, res);
    } else if worktree_indices.len() > 1 {
        let concurrency = merge_queue_worker_concurrency(worktree_indices.len());
        let next_pos = AtomicUsize::new(0);
        let wt_indices_ref = &worktree_indices;
        let quarantine_ref = &quarantine;
        let worker_results: Vec<Vec<(usize, std::result::Result<String, String>)>> =
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(concurrency);
                for _ in 0..concurrency {
                    let next_pos = &next_pos;
                    handles.push(scope.spawn(move || {
                        let _worker_config_scope = devmap_extract::subprocess::config_scope();
                        let mut local = Vec::new();
                        loop {
                            if cancel.is_cancelled() {
                                break;
                            }
                            let pos = next_pos.fetch_add(1, Ordering::Relaxed);
                            if pos >= wt_indices_ref.len() {
                                break;
                            }
                            let idx = wt_indices_ref[pos];
                            let now = Instant::now();
                            let share = deadline.saturating_duration_since(now) / 2;
                            let res = snapshot_worktree_in_quarantine(
                                quarantine_ref,
                                program,
                                Path::new(&precollected[idx].target),
                                idx,
                                now + share,
                                cancel,
                            );
                            local.push((idx, res));
                        }
                        local
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("worktree snapshot worker panicked"))
                    .collect()
            });
        for batch in worker_results {
            for (idx, res) in batch {
                worktree_outcomes.insert(idx, res);
            }
        }
    }

    let mut effective_commits: Vec<(usize, String)> = Vec::with_capacity(precollected.len());
    let mut unverified_targets: Vec<UnverifiedMergeTarget> = Vec::new();
    for (idx, (target, maybe_sha)) in precollected.iter().zip(resolved_commits.iter()).enumerate() {
        let sha = match maybe_sha {
            Some(sha) => sha.clone(),
            None => match worktree_outcomes.remove(&idx) {
                Some(Ok(sha)) => sha,
                Some(Err(reason)) if cancel.is_cancelled() => return Err(reason),
                Some(Err(reason)) => {
                    unverified_targets.push(UnverifiedMergeTarget {
                        target: target.target.clone(),
                        reason,
                    });
                    continue;
                }
                None => {
                    if cancel.is_cancelled() {
                        return Err("worktree snapshot cancelled".to_string());
                    }
                    unverified_targets.push(UnverifiedMergeTarget {
                        target: target.target.clone(),
                        reason: "worktree snapshot did not complete".to_string(),
                    });
                    continue;
                }
            },
        };
        effective_commits.push((idx, sha));
    }

    let n = effective_commits.len();
    if n == 0 {
        return Ok(NativeMergeTreeOutcome {
            base_conflicts: Vec::new(),
            pairwise_conflicts: Vec::new(),
            unverified_targets,
        });
    }
    let pairwise_indices = select_merge_tree_pairwise_indices(
        base_sha,
        precollected,
        &effective_commits,
        has_unlocated,
    );
    let total_checks = n + pairwise_indices.len();

    let mut stdin_buf = String::with_capacity(total_checks * 84);
    for (_, sha) in &effective_commits {
        stdin_buf.push_str(base_sha);
        stdin_buf.push(' ');
        stdin_buf.push_str(sha);
        stdin_buf.push('\n');
    }
    for &(i, j) in &pairwise_indices {
        stdin_buf.push_str(&effective_commits[i].1);
        stdin_buf.push(' ');
        stdin_buf.push_str(&effective_commits[j].1);
        stdin_buf.push('\n');
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(
            "native git merge-tree timed out: wall-clock budget exhausted before merge-tree check"
                .to_string(),
        );
    }

    const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let hooks_cfg = format!("core.hooksPath={NULL_DEVICE}");
    let args = [
        "-c",
        hooks_cfg.as_str(),
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.file.allow=never",
        "-c",
        "submodule.recurse=false",
        "-c",
        "core.quotePath=false",
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "--stdin",
    ];

    let mut cmd = quarantine
        .git_with_program(program, repo_root, args)
        .map_err(|e| format!("native git merge-tree setup failed: {e}"))?;
    let bounds = devmap_extract::subprocess::Bounds {
        deadline: remaining,
        stdout_cap: MERGE_TREE_STDOUT_CAP,
        stderr_cap: MERGE_TREE_STDERR_CAP,
    };
    let captured = devmap_extract::subprocess::run_bounded_with_stdin_until(
        &mut cmd,
        stdin_buf.as_bytes(),
        bounds,
        || cancel.is_cancelled(),
    )
    .map_err(|err| match err {
        devmap_extract::subprocess::Failure::Deadline { .. } => {
            "native git merge-tree timed out within wall-clock budget".to_string()
        }
        other => format!("native git merge-tree execution failed: {other}"),
    })?;

    if captured.stdout_truncated {
        return Err(format!(
            "native git merge-tree stdout exceeded {MERGE_TREE_STDOUT_CAP} bytes; failing closed"
        ));
    }
    if !captured.status.success() {
        let stderr = String::from_utf8_lossy(&captured.stderr);
        let stderr_trimmed = stderr.trim();
        let lower = stderr_trimmed.to_ascii_lowercase();
        if lower.contains("unknown option")
            || lower.contains("usage: git merge-tree")
            || lower.contains("not a git command")
        {
            return Err(format!(
                "native git merge-tree --stdin unsupported by local git ({}): {stderr_trimmed}",
                captured.status
            ));
        }
        return Err(format!(
            "native git merge-tree exited with {} ({stderr_trimmed})",
            captured.status
        ));
    }

    let outcomes = parse_merge_tree_stdin_output(&captured.stdout, total_checks)?;
    let mut outcomes_iter = outcomes.into_iter();

    let mut base_conflicts = Vec::new();
    for (idx, _) in &effective_commits {
        if let Some(outcome) = outcomes_iter.next() {
            if outcome.has_conflict {
                base_conflicts.push(BaseMergeConflict {
                    target: precollected[*idx].target.clone(),
                    paths: outcome.paths,
                });
            }
        }
    }

    let mut pairwise_conflicts = Vec::new();
    for (&(ia, ib), outcome) in pairwise_indices.iter().zip(outcomes_iter) {
        if outcome.has_conflict {
            pairwise_conflicts.push(ExternalConflictPair {
                target_a: precollected[effective_commits[ia].0].target.clone(),
                target_b: precollected[effective_commits[ib].0].target.clone(),
                source: default_external_conflict_source(),
                paths: outcome.paths,
            });
        }
    }
    Ok(NativeMergeTreeOutcome {
        base_conflicts,
        pairwise_conflicts,
        unverified_targets,
    })
}

fn collect_blast_seeds(
    node_symbols: &HashMap<u32, SemanticSymbolRef>,
    touched_files: &BTreeSet<String>,
) -> Vec<String> {
    let mut seeds: BTreeSet<String> = BTreeSet::new();
    for sym in node_symbols.values() {
        if !sym.qualified_name.is_empty() {
            seeds.insert(sym.qualified_name.clone());
        }
        if !sym.file_path.is_empty() {
            seeds.insert(sym.file_path.clone());
        }
        if seeds.len() >= MAX_BLAST_SEEDS_PER_TARGET {
            break;
        }
    }
    for path in touched_files {
        if seeds.len() >= MAX_BLAST_SEEDS_PER_TARGET {
            break;
        }
        seeds.insert(path.clone());
    }
    seeds.into_iter().take(MAX_BLAST_SEEDS_PER_TARGET).collect()
}

/// Pure N-by-N merge-queue planner over pre-collected target dirty bitmaps and a shared
/// [`CsrGraphReader`]. Deterministic across runs and platforms.
pub fn plan_merge_queue_from_targets(
    targets: &[PrecollectedMergeTarget],
    csr: &CsrGraphReader,
    base_head_sha: Option<String>,
    opts: &MergeQueuePlanOptions,
    diagnostic_note: Option<String>,
) -> MergeQueuePlanReport {
    let n = targets.len();
    let cap = opts.limit.clamp(1, MAX_SEMANTIC_CONFLICTS_LIMIT);

    // Map external conflict pairs (e.g. `git merge-tree`) by canonical unordered index pair.
    let index_by_name: HashMap<&str, usize> = targets
        .iter()
        .enumerate()
        .map(|(i, t)| (t.target.as_str(), i))
        .collect();
    let mut external_by_pair: HashMap<(usize, usize), BTreeSet<String>> = HashMap::new();
    for ext in &opts.external_conflicts {
        if let (Some(&ia), Some(&ib)) = (
            index_by_name.get(ext.target_a.as_str()),
            index_by_name.get(ext.target_b.as_str()),
        ) {
            if ia != ib {
                let key = if ia < ib { (ia, ib) } else { (ib, ia) };
                let entry = external_by_pair.entry(key).or_default();
                for p in &ext.paths {
                    entry.insert(p.clone());
                }
            }
        }
    }
    let mut base_conflicts_by_idx: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for bc in &opts.base_conflicts {
        if let Some(&idx) = index_by_name.get(bc.target.as_str()) {
            let entry = base_conflicts_by_idx.entry(idx).or_default();
            for p in &bc.paths {
                entry.insert(p.clone());
            }
        }
    }

    let mut unverified_by_idx: BTreeMap<usize, String> = BTreeMap::new();
    for unverified in &opts.unverified_targets {
        if let Some(&idx) = index_by_name.get(unverified.target.as_str()) {
            unverified_by_idx
                .entry(idx)
                .or_insert_with(|| unverified.reason.clone());
        }
    }

    // Track hot files: files explicitly marked in `opts.hot_files` OR touched by 2+ targets.
    let mut file_touch_counts: HashMap<&str, usize> = HashMap::new();
    for t in targets {
        for f in &t.touched_files {
            *file_touch_counts.entry(f.as_str()).or_insert(0) += 1;
        }
        for f in &t.delta.added_files {
            if !t.touched_files.contains(f) {
                *file_touch_counts.entry(f.as_str()).or_insert(0) += 1;
            }
        }
    }
    let mut explicit_hot: BTreeSet<&str> = BTreeSet::new();
    for files in opts.hot_files.values() {
        for f in files {
            if !f.trim().is_empty() {
                explicit_hot.insert(f.trim());
            }
        }
    }

    // Build N-by-N conflict matrix, soft 1-hop advisories, and directed 1-hop ordering hints.
    let mut conflict_matrix: Vec<MergeQueueConflictEdge> = Vec::new();
    let mut advisory_links: Vec<MergeQueueConflictEdge> = Vec::new();
    let mut conflict_adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    // Directed edges: `prereq -> dependent` (callee lands before caller).
    // `hard_topo_edges` enforces cross-batch separation for hard conflicts only;
    // `order_topo_edges` also includes soft 1-hop advisories for `recommended_order`.
    let mut hard_topo_edges: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let mut order_topo_edges: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let mut any_truncated = targets.iter().any(|t| t.truncated);

    for i in 0..n {
        for j in (i + 1)..n {
            let a = &targets[i];
            let b = &targets[j];
            let pair_report = compare_dirty_bitmaps_with_csr_and_deltas(
                &a.target,
                &b.target,
                base_head_sha.clone(),
                a.merge_base.clone(),
                b.merge_base.clone(),
                &a.dirty,
                &a.node_symbols,
                &a.delta,
                &b.dirty,
                &b.node_symbols,
                &b.delta,
                csr,
                cap,
                a.truncated || b.truncated,
                None,
            );

            let mut added_collisions = a.delta.submodule_collisions(&b.delta);
            added_collisions.extend(
                a.delta
                    .added_files
                    .intersection(&b.delta.added_files)
                    .cloned(),
            );
            let added_collisions: Vec<String> = added_collisions.into_iter().collect();
            let path_add_add_count = added_collisions.len();
            let direct_symbol_count = pair_report
                .direct_dirty_node_overlap
                .saturating_sub(path_add_add_count);
            // Every 1-hop caller-callee link between the pair. Without `block_on_1hop`
            // these are soft ordering advisories.
            let ungated_1hop_count = pair_report.caller_callee_linked_nodes;
            // The subset whose callee declaration drifted (signature change, missing or
            // deleted declaration). Those stay hard conflicts even without `block_on_1hop`.
            let gated_1hop = collect_declaration_gated_1hop_links(a, b, csr, cap);
            let drifted_1hop = gated_1hop.count > 0;
            let hard_1hop = drifted_1hop || (opts.block_on_1hop && ungated_1hop_count > 0);

            let ext_paths = external_by_pair.get(&(i, j));
            let has_merge_tree_conflict = ext_paths.is_some();

            let has_hard_conflict = direct_symbol_count > 0
                || path_add_add_count > 0
                || has_merge_tree_conflict
                || hard_1hop;

            if !has_hard_conflict {
                for (idx, ours, theirs) in [(i, a, b), (j, b, a)] {
                    let gap = unread_next_to_a_repeat(&ours.delta, &theirs.delta);
                    if let Some(reason) = unverified_reason(&BTreeMap::new(), gap.as_slice()) {
                        unverified_by_idx.entry(idx).or_insert(reason);
                    }
                }
            }

            if !has_hard_conflict && ungated_1hop_count == 0 {
                continue;
            }

            // A drift-gated pair reports the drifted links; otherwise report every link.
            let (caller_callee_count, caller_callee_edges, direction) = if drifted_1hop {
                (gated_1hop.count, gated_1hop.links, gated_1hop.direction)
            } else {
                (
                    ungated_1hop_count,
                    pair_report.caller_callee_links,
                    detect_1hop_direction(a, b, csr),
                )
            };
            match direction.as_deref() {
                Some("a_calls_b") => {
                    // b is callee, a is caller => prefer b before a in recommended_order.
                    order_topo_edges[j].insert(i);
                    if has_hard_conflict {
                        hard_topo_edges[j].insert(i);
                    }
                }
                Some("b_calls_a") => {
                    // a is callee, b is caller => prefer a before b in recommended_order.
                    order_topo_edges[i].insert(j);
                    if has_hard_conflict {
                        hard_topo_edges[i].insert(j);
                    }
                }
                _ => {}
            }

            let relation = if direct_symbol_count > 0 {
                "same_csr_node"
            } else if path_add_add_count > 0 {
                "path_add_add_collision"
            } else if has_merge_tree_conflict && !hard_1hop {
                "git_merge_tree"
            } else if caller_callee_count > 0 {
                "caller_callee_1hop"
            } else {
                "git_merge_tree"
            };

            let direct_symbols: Vec<SemanticSymbolRef> = pair_report
                .direct_symbols
                .into_iter()
                .filter(|s| !added_collisions.contains(&s.file_path))
                .take(cap)
                .collect();
            let merge_tree_paths: Vec<String> = ext_paths
                .map(|set| set.iter().take(cap).cloned().collect())
                .unwrap_or_default();

            let edge = MergeQueueConflictEdge {
                target_a: a.target.clone(),
                target_b: b.target.clone(),
                relation: relation.to_string(),
                direct_symbol_overlap: direct_symbol_count,
                path_add_add_collisions: path_add_add_count,
                caller_callee_links: caller_callee_count,
                git_merge_tree_conflict: has_merge_tree_conflict,
                direct_symbols,
                added_path_collisions: added_collisions.into_iter().take(cap).collect(),
                caller_callee_edges,
                merge_tree_paths,
                dependency_direction: direction,
                cycle_break_edge: false,
            };

            if has_hard_conflict {
                conflict_adj[i].insert(j);
                conflict_adj[j].insert(i);
                conflict_matrix.push(edge);
            } else {
                advisory_links.push(edge);
            }
            if pair_report.truncated {
                any_truncated = true;
            }
        }
    }

    // Score each target deterministically.
    struct ScoredTarget {
        idx: usize,
        risk_score: u64,
        risk_tier: String,
        blast_radius: usize,
        conflict_degree: usize,
        touched_symbols: usize,
        hot_file_overlap: usize,
    }

    let mut scored: Vec<ScoredTarget> = Vec::with_capacity(n);
    for (idx, t) in targets.iter().enumerate() {
        let conflict_degree = conflict_adj[idx].len();
        let touched_symbols = t.dirty.len() + t.delta.delta_symbols.len();
        let mut hot_overlap = 0usize;
        for f in &t.touched_files {
            if file_touch_counts.get(f.as_str()).copied().unwrap_or(0) > 1
                || explicit_hot.contains(f.as_str())
            {
                hot_overlap += 1;
            }
        }
        if let Some(target_hots) = opts.hot_files.get(&t.target) {
            for f in target_hots {
                if !t.touched_files.contains(f) && !f.trim().is_empty() {
                    hot_overlap += 1;
                }
            }
        }

        let risk_score = (t.blast_radius as u64)
            .saturating_mul(10)
            .saturating_add((conflict_degree as u64).saturating_mul(25))
            .saturating_add((touched_symbols as u64).saturating_mul(3))
            .saturating_add((hot_overlap as u64).saturating_mul(15));

        let risk_tier = if risk_score >= 80 || conflict_degree >= 2 {
            "high"
        } else if risk_score >= 20 || conflict_degree == 1 {
            "medium"
        } else {
            "low"
        }
        .to_string();

        scored.push(ScoredTarget {
            idx,
            risk_score,
            risk_tier,
            blast_radius: t.blast_radius,
            conflict_degree,
            touched_symbols,
            hot_file_overlap: hot_overlap,
        });
    }

    // Priority-queue Kahn's topological ordering for `recommended_order`:
    // - Both hard conflicts and soft 1-hop advisories prefer callee before caller.
    // - Independent ready targets sort by (risk_score, conflict_degree, lexical target name).
    // - Cycles resolve deterministically in lexical target order.
    let priorities: Vec<(u64, usize)> = scored
        .iter()
        .map(|s| (s.risk_score, s.conflict_degree))
        .collect();
    let (topo_order, broken_edges) =
        compute_priority_topological_order(n, &order_topo_edges, targets, &priorities);
    if !broken_edges.is_empty() {
        let target_to_idx: HashMap<&str, usize> = targets
            .iter()
            .enumerate()
            .map(|(idx, t)| (t.target.as_str(), idx))
            .collect();
        for edge in conflict_matrix.iter_mut().chain(advisory_links.iter_mut()) {
            let directed = match edge.dependency_direction.as_deref() {
                Some("a_calls_b") => target_to_idx
                    .get(edge.target_b.as_str())
                    .zip(target_to_idx.get(edge.target_a.as_str())),
                Some("b_calls_a") => target_to_idx
                    .get(edge.target_a.as_str())
                    .zip(target_to_idx.get(edge.target_b.as_str())),
                _ => None,
            };
            if let Some((&callee_idx, &caller_idx)) = directed {
                if broken_edges.contains(&(callee_idx, caller_idx)) {
                    edge.cycle_break_edge = true;
                }
            }
        }
    }
    let mut scored_by_idx: Vec<Option<ScoredTarget>> = scored.into_iter().map(Some).collect();
    let scored: Vec<ScoredTarget> = topo_order
        .into_iter()
        .filter_map(|idx| scored_by_idx[idx].take())
        .collect();

    // Build reverse prerequisite adjacency from hard conflicts only so compatible
    // batch assignment respects hard topological order without splitting batches
    // on soft 1-hop advisories.
    let mut prereqs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (u, outs) in hard_topo_edges.iter().enumerate() {
        for &v in outs {
            prereqs[v].push(u);
        }
    }

    // Deterministic greedy independent-set partitioning into compatible batches,
    // constrained to preserve hard topological prerequisite ordering across batches.
    // Targets that conflict with `base_head_sha`, or whose merge was not checked,
    // are excluded from `compatible_batches`.
    let is_excluded = |idx: &usize| {
        base_conflicts_by_idx.contains_key(idx) || unverified_by_idx.contains_key(idx)
    };
    let mut batch_members: Vec<Vec<usize>> = Vec::new();
    let mut assigned_batch: Vec<usize> = vec![0; n];
    let mut is_assigned: Vec<bool> = vec![false; n];
    for item in &scored {
        if is_excluded(&item.idx) {
            continue;
        }
        let min_batch = prereqs[item.idx]
            .iter()
            .filter(|&&u| is_assigned[u])
            .map(|&u| assigned_batch[u] + 1)
            .max()
            .unwrap_or(0);
        let mut placed = None;
        for (b_idx, members) in batch_members.iter_mut().enumerate().skip(min_batch) {
            let compatible = members.iter().all(|m| !conflict_adj[item.idx].contains(m));
            if compatible {
                members.push(item.idx);
                placed = Some(b_idx);
                break;
            }
        }
        let b_idx = match placed {
            Some(b) => b,
            None => {
                let next = batch_members.len();
                batch_members.push(vec![item.idx]);
                next
            }
        };
        assigned_batch[item.idx] = b_idx;
        is_assigned[item.idx] = true;
    }
    let excluded_batch_sentinel = batch_members.len();
    for (idx, batch) in assigned_batch.iter_mut().enumerate() {
        if is_excluded(&idx) {
            *batch = excluded_batch_sentinel;
        }
    }

    let risk_by_idx: HashMap<usize, u64> = scored.iter().map(|s| (s.idx, s.risk_score)).collect();
    let compatible_batches: Vec<CompatibleBatch> = batch_members
        .into_iter()
        .enumerate()
        .map(|(batch_index, members)| {
            let max_risk_score = members
                .iter()
                .filter_map(|i| risk_by_idx.get(i).copied())
                .max()
                .unwrap_or(0);
            let total_risk_score = members
                .iter()
                .filter_map(|i| risk_by_idx.get(i).copied())
                .fold(0u64, u64::saturating_add);
            let batch_targets = members
                .into_iter()
                .map(|i| targets[i].target.clone())
                .collect();
            CompatibleBatch {
                batch_index,
                targets: batch_targets,
                max_risk_score,
                total_risk_score,
            }
        })
        .collect();

    let recommended_order: Vec<String> = scored
        .iter()
        .map(|s| targets[s.idx].target.clone())
        .collect();

    let base_conflicts: Vec<BaseMergeConflict> = base_conflicts_by_idx
        .iter()
        .map(|(&idx, paths)| BaseMergeConflict {
            target: targets[idx].target.clone(),
            paths: paths.iter().take(cap).cloned().collect(),
        })
        .collect();

    let unverified_targets: Vec<UnverifiedMergeTarget> = unverified_by_idx
        .iter()
        .map(|(&idx, reason)| UnverifiedMergeTarget {
            target: targets[idx].target.clone(),
            reason: reason.clone(),
        })
        .collect();

    let target_risks: Vec<MergeQueueTargetRisk> = scored
        .into_iter()
        .enumerate()
        .map(|(pos, s)| {
            let base_paths = base_conflicts_by_idx.get(&s.idx);
            MergeQueueTargetRisk {
                target: targets[s.idx].target.clone(),
                merge_base: targets[s.idx].merge_base.clone(),
                risk_score: s.risk_score,
                risk_tier: s.risk_tier,
                blast_radius: s.blast_radius,
                conflict_degree: s.conflict_degree,
                touched_symbols: s.touched_symbols,
                hot_file_overlap: s.hot_file_overlap,
                batch_index: assigned_batch[s.idx],
                rank: pos + 1,
                conflicts_with_base: base_paths.is_some(),
                base_conflict_paths: base_paths
                    .map(|set| set.iter().take(cap).cloned().collect())
                    .unwrap_or_default(),
                merge_unverified: unverified_by_idx.contains_key(&s.idx),
            }
        })
        .collect();

    let has_conflicts = !conflict_matrix.is_empty() || !base_conflicts.is_empty();

    #[cfg(feature = "parse")]
    let (status, verified, degraded_reason) = (
        if has_conflicts { "conflicts" } else { "clean" }.to_string(),
        true,
        None,
    );
    #[cfg(not(feature = "parse"))]
    let (status, verified, degraded_reason) = (
        "degraded".to_string(),
        false,
        Some(
            "devmap-query built without `parse` feature; AST parsing is disabled so merge-queue conflict filtering cannot be verified"
                .to_string(),
        ),
    );

    let mut report = MergeQueuePlanReport {
        index_state: IndexState::Ready,
        recovery_action: None,
        source_freshness: SourceFreshness::default(),
        status,
        verified,
        csr_graph_available: true,
        csr_generation: Some(csr.generation()),
        base_head_sha,
        degraded_reason,
        diagnostic_note,
        has_conflicts: Some(has_conflicts),
        targets_requested: n,
        targets_analyzed: n,
        truncated: any_truncated,
        targets: target_risks,
        recommended_order,
        conflict_matrix,
        base_conflicts,
        unverified_targets,
        advisory_links,
        compatible_batches,
    };
    report.fail_closed_when_unverified();
    report
}

fn detect_1hop_direction(
    a: &PrecollectedMergeTarget,
    b: &PrecollectedMergeTarget,
    csr: &CsrGraphReader,
) -> Option<String> {
    let mut a_calls_b = false;
    let mut b_calls_a = false;

    if !a.dirty.is_empty() && !b.dirty.is_empty() {
        for u in a.dirty.to_vec() {
            for &target in csr.outgoing_edges(u) {
                if target != u && b.dirty.contains(target) {
                    a_calls_b = true;
                    break;
                }
            }
            if a_calls_b {
                break;
            }
        }
        for v in b.dirty.to_vec() {
            for &target in csr.outgoing_edges(v) {
                if target != v && a.dirty.contains(target) {
                    b_calls_a = true;
                    break;
                }
            }
            if b_calls_a {
                break;
            }
        }
    }

    match (a_calls_b, b_calls_a) {
        (true, true) => Some("bidirectional".to_string()),
        (true, false) => Some("a_calls_b".to_string()),
        (false, true) => Some("b_calls_a".to_string()),
        (false, false) => None,
    }
}

struct DeclarationGated1Hop {
    count: usize,
    links: Vec<SemanticSymbolLink>,
    direction: Option<String>,
}

/// Collects 1-hop caller-callee links between `a` and `b` where at least one callee CSR
/// node is in `declaration_changed` (covering signature drift, missing declaration hashes,
/// deleted callees, and fail-closed fallbacks), including newly added delta call edges
/// targeting declaration-changed or deleted callees.
fn collect_declaration_gated_1hop_links(
    a: &PrecollectedMergeTarget,
    b: &PrecollectedMergeTarget,
    csr: &CsrGraphReader,
    cap: usize,
) -> DeclarationGated1Hop {
    let resolve_sym = |nid: u32,
                       primary: &HashMap<u32, SemanticSymbolRef>,
                       secondary: &HashMap<u32, SemanticSymbolRef>| {
        primary
            .get(&nid)
            .or_else(|| secondary.get(&nid))
            .cloned()
            .unwrap_or_else(|| SemanticSymbolRef {
                file_path: String::new(),
                qualified_name: format!("node#{nid}"),
            })
    };

    let mut count = 0usize;
    let mut link_set: BTreeSet<SemanticSymbolLink> = BTreeSet::new();
    let mut a_calls_b = false;
    let mut b_calls_a = false;

    if !a.dirty.is_empty() && !b.dirty.is_empty() {
        for u in a.dirty.to_vec() {
            for &target in csr.outgoing_edges(u) {
                if target != u && b.dirty.contains(target) && b.declaration_changed.contains(target)
                {
                    a_calls_b = true;
                    count += 1;
                    let caller = resolve_sym(u, &a.node_symbols, &b.node_symbols);
                    let callee = resolve_sym(target, &b.node_symbols, &a.node_symbols);
                    link_set.insert(SemanticSymbolLink {
                        caller_file: caller.file_path,
                        caller_symbol: caller.qualified_name,
                        callee_file: callee.file_path,
                        callee_symbol: callee.qualified_name,
                    });
                }
            }
        }
        for v in b.dirty.to_vec() {
            for &target in csr.outgoing_edges(v) {
                if target != v && a.dirty.contains(target) && a.declaration_changed.contains(target)
                {
                    b_calls_a = true;
                    count += 1;
                    let caller = resolve_sym(v, &b.node_symbols, &a.node_symbols);
                    let callee = resolve_sym(target, &a.node_symbols, &b.node_symbols);
                    link_set.insert(SemanticSymbolLink {
                        caller_file: caller.file_path,
                        caller_symbol: caller.qualified_name,
                        callee_file: callee.file_path,
                        callee_symbol: callee.qualified_name,
                    });
                }
            }
        }
    }

    if !a.delta.delta_call_edges.is_empty() && !b.declaration_changed.is_empty() {
        let decl_changed_syms_b: Vec<&SemanticSymbolRef> = b
            .node_symbols
            .iter()
            .filter(|(&nid, _)| b.declaration_changed.contains(nid))
            .map(|(_, sym)| sym)
            .collect();
        for edge in &a.delta.delta_call_edges {
            for callee in &decl_changed_syms_b {
                if callee.file_path == edge.caller_file
                    && symbol_leaf_name(&callee.qualified_name)
                        == symbol_leaf_name(&edge.caller_symbol)
                {
                    continue;
                }
                if delta_target_matches_symbol(&edge.callee_target, callee) {
                    a_calls_b = true;
                    if link_set.insert(SemanticSymbolLink {
                        caller_file: edge.caller_file.clone(),
                        caller_symbol: edge.caller_symbol.clone(),
                        callee_file: callee.file_path.clone(),
                        callee_symbol: callee.qualified_name.clone(),
                    }) {
                        count += 1;
                    }
                }
            }
        }
    }

    if !b.delta.delta_call_edges.is_empty() && !a.declaration_changed.is_empty() {
        let decl_changed_syms_a: Vec<&SemanticSymbolRef> = a
            .node_symbols
            .iter()
            .filter(|(&nid, _)| a.declaration_changed.contains(nid))
            .map(|(_, sym)| sym)
            .collect();
        for edge in &b.delta.delta_call_edges {
            for callee in &decl_changed_syms_a {
                if callee.file_path == edge.caller_file
                    && symbol_leaf_name(&callee.qualified_name)
                        == symbol_leaf_name(&edge.caller_symbol)
                {
                    continue;
                }
                if delta_target_matches_symbol(&edge.callee_target, callee) {
                    b_calls_a = true;
                    if link_set.insert(SemanticSymbolLink {
                        caller_file: edge.caller_file.clone(),
                        caller_symbol: edge.caller_symbol.clone(),
                        callee_file: callee.file_path.clone(),
                        callee_symbol: callee.qualified_name.clone(),
                    }) {
                        count += 1;
                    }
                }
            }
        }
    }

    let direction = match (a_calls_b, b_calls_a) {
        (true, true) => Some("bidirectional".to_string()),
        (true, false) => Some("a_calls_b".to_string()),
        (false, true) => Some("b_calls_a".to_string()),
        (false, false) => None,
    };

    DeclarationGated1Hop {
        count,
        links: link_set.into_iter().take(cap).collect(),
        direction,
    }
}

/// Computes strongly connected components of the induced subgraph on unplaced nodes
/// using Tarjan's algorithm and returns all nodes belonging to source SCCs (SCCs with
/// no incoming edges from any other unplaced SCC).
fn source_scc_members(n: usize, edges: &[BTreeSet<usize>], placed: &[bool]) -> Vec<usize> {
    struct TarjanState<'a> {
        edges: &'a [BTreeSet<usize>],
        placed: &'a [bool],
        index_counter: usize,
        indices: Vec<Option<usize>>,
        lowlink: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        scc_id: Vec<usize>,
        sccs: Vec<Vec<usize>>,
    }

    impl<'a> TarjanState<'a> {
        fn strongconnect(&mut self, v: usize) {
            let v_idx = self.index_counter;
            self.indices[v] = Some(v_idx);
            self.lowlink[v] = v_idx;
            self.index_counter += 1;
            self.stack.push(v);
            self.on_stack[v] = true;

            for &w in &self.edges[v] {
                if self.placed[w] {
                    continue;
                }
                if self.indices[w].is_none() {
                    self.strongconnect(w);
                    self.lowlink[v] = self.lowlink[v].min(self.lowlink[w]);
                } else if self.on_stack[w] {
                    if let Some(w_idx) = self.indices[w] {
                        self.lowlink[v] = self.lowlink[v].min(w_idx);
                    }
                }
            }

            if self.lowlink[v] == v_idx {
                let cid = self.sccs.len();
                let mut component = Vec::new();
                while let Some(w) = self.stack.pop() {
                    self.on_stack[w] = false;
                    self.scc_id[w] = cid;
                    component.push(w);
                    if w == v {
                        break;
                    }
                }
                self.sccs.push(component);
            }
        }
    }

    let mut state = TarjanState {
        edges,
        placed,
        index_counter: 0,
        indices: vec![None; n],
        lowlink: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        scc_id: vec![usize::MAX; n],
        sccs: Vec::new(),
    };

    for v in 0..n {
        if !placed[v] && state.indices[v].is_none() {
            state.strongconnect(v);
        }
    }

    let mut has_external_incoming = vec![false; state.sccs.len()];
    for u in 0..n {
        if placed[u] {
            continue;
        }
        let u_scc = state.scc_id[u];
        for &v in &edges[u] {
            if placed[v] {
                continue;
            }
            let v_scc = state.scc_id[v];
            if u_scc != v_scc {
                has_external_incoming[v_scc] = true;
            }
        }
    }

    let mut members = Vec::new();
    for (cid, comp) in state.sccs.into_iter().enumerate() {
        if !has_external_incoming[cid] {
            members.extend(comp);
        }
    }
    members
}

fn compute_priority_topological_order(
    n: usize,
    edges: &[BTreeSet<usize>],
    targets: &[PrecollectedMergeTarget],
    priorities: &[(u64, usize)],
) -> (Vec<usize>, BTreeSet<(usize, usize)>) {
    let mut indegree = vec![0usize; n];
    for outs in edges {
        for &v in outs {
            indegree[v] += 1;
        }
    }

    let key = |i: usize| {
        (
            priorities[i].0,
            priorities[i].1,
            targets[i].target.as_str(),
            i,
        )
    };
    let mut ready: BTreeSet<(u64, usize, &str, usize)> = BTreeSet::new();
    for (i, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            ready.insert(key(i));
        }
    }

    let mut placed = vec![false; n];
    let mut order: Vec<usize> = Vec::with_capacity(n);
    let mut broken_edges: BTreeSet<(usize, usize)> = BTreeSet::new();

    while order.len() < n {
        let (next, broke_cycle) = if let Some((_, _, _, u)) = ready.pop_first() {
            (u, false)
        } else {
            // Remaining unplaced nodes are in or downstream of a cycle.
            // Compute SCCs of the remaining subgraph and restrict cycle
            // tie-breaking to members of source SCCs so downstream nodes with
            // outgoing edges are never selected before their cycle prerequisites.
            let mut cycle_candidates = source_scc_members(n, edges, &placed);
            if cycle_candidates.is_empty() {
                cycle_candidates = (0..n).filter(|&i| !placed[i]).collect();
            }
            cycle_candidates.sort_by(|&a, &b| targets[a].target.cmp(&targets[b].target));
            (cycle_candidates[0], true)
        };

        if placed[next] {
            continue;
        }
        if broke_cycle {
            for (u, outs) in edges.iter().enumerate() {
                if !placed[u] && outs.contains(&next) {
                    broken_edges.insert((u, next));
                }
            }
        }
        placed[next] = true;
        order.push(next);

        for &v in &edges[next] {
            if placed[v] {
                continue;
            }
            indegree[v] = indegree[v].saturating_sub(1);
            if indegree[v] == 0 {
                ready.insert(key(v));
            }
        }
    }

    (order, broken_edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_store::{CsrGraphWriter, CsrNodeRecord};
    use std::path::PathBuf;

    fn scratch_path(tag: &str) -> PathBuf {
        // Some tests put another git in PATH for a while.
        #[cfg(feature = "parse")]
        crate::stacked::tests::hold_git_path_shared();
        crate::testdir::unused_path(&format!("merge-queue-{tag}"))
    }

    fn build_csr(node_count: u32, edges: &[(u32, u32)]) -> CsrGraphReader {
        let mut builder = CsrGraphWriter::new(1);
        for i in 0..node_count {
            builder.add_node(CsrNodeRecord {
                node_id: i,
                file_path_hash: (i as u64) + 100,
                name_hash: (i as u64) + 1000,
                ..Default::default()
            });
        }
        for &(src, dst) in edges {
            builder.add_edge(src, dst, 0);
        }
        CsrGraphReader::from_bytes(builder.build().expect("build CSR"))
            .expect("open CSR from bytes")
    }

    fn make_target(
        name: &str,
        nodes: &[u32],
        files: &[&str],
        added: &[&str],
        blast_radius: usize,
    ) -> PrecollectedMergeTarget {
        let mut dirty = RoaringBitmap::new();
        let mut node_symbols = HashMap::new();
        for &n in nodes {
            dirty.insert(n);
            node_symbols.insert(
                n,
                SemanticSymbolRef {
                    file_path: format!("src/mod_{n}.rs"),
                    qualified_name: format!("mod_{n}::sym_{n}"),
                },
            );
        }
        let mut delta = TargetConflictDelta::default();
        for &a in added {
            delta.added_files.insert(a.to_string());
        }
        let touched_files = files.iter().map(|s| (*s).to_string()).collect();
        PrecollectedMergeTarget {
            target: name.to_string(),
            merge_base: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            declaration_changed: dirty.clone(),
            dirty,
            node_symbols,
            delta,
            touched_files,
            blast_radius,
            truncated: false,
        }
    }

    fn make_target_with_decl_changed(
        name: &str,
        nodes: &[u32],
        decl_changed_nodes: &[u32],
        files: &[&str],
        blast_radius: usize,
    ) -> PrecollectedMergeTarget {
        let mut t = make_target(name, nodes, files, &[], blast_radius);
        let mut dc = RoaringBitmap::new();
        for &n in decl_changed_nodes {
            dc.insert(n);
        }
        t.declaration_changed = dc;
        t
    }

    #[test]
    fn matrix_classifies_direct_add_add_1hop_and_merge_tree_and_partitions_cleanly() {
        // Node 2 calls Node 3 (1-hop edge).
        let csr = build_csr(8, &[(2, 3)]);
        let targets = vec![
            // t_direct_a & t_direct_b share node 0 (direct symbol overlap)
            make_target("t_direct_a", &[0], &["src/a.rs"], &[], 5),
            make_target("t_direct_b", &[0], &["src/a.rs"], &[], 2),
            // t_add_a & t_add_b both add src/new.rs (path add-add collision)
            make_target("t_add_a", &[1], &["src/new.rs"], &["src/new.rs"], 1),
            make_target("t_add_b", &[4], &["src/new.rs"], &["src/new.rs"], 1),
            // t_caller touches node 2, t_callee touches node 3 (1-hop caller-callee)
            make_target("t_caller", &[2], &["src/caller.rs"], &[], 1),
            make_target("t_callee", &[3], &["src/callee.rs"], &[], 1),
            // t_clean is completely disjoint
            make_target("t_clean", &[5], &["src/clean.rs"], &[], 0),
        ];

        let opts = MergeQueuePlanOptions {
            block_on_1hop: true,
            external_conflicts: vec![ExternalConflictPair {
                target_a: "t_clean".to_string(),
                target_b: "t_direct_a".to_string(),
                source: "git_merge_tree".to_string(),
                paths: vec!["Cargo.lock".to_string()],
            }],
            ..Default::default()
        };

        let report = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);

        assert_plan_verification(&report, "conflicts");
        assert_eq!(report.has_conflicts, Some(true));
        assert_eq!(report.targets_analyzed, 7);

        // Verify all 4 conflict categories are classified.
        assert!(report
            .conflict_matrix
            .iter()
            .any(|e| { e.relation == "same_csr_node" && e.direct_symbol_overlap > 0 }));
        assert!(report
            .conflict_matrix
            .iter()
            .any(|e| { e.relation == "path_add_add_collision" && e.path_add_add_collisions == 1 }));
        assert!(report.conflict_matrix.iter().any(|e| {
            e.relation == "caller_callee_1hop"
                && e.caller_callee_links > 0
                && e.dependency_direction.as_deref() == Some("a_calls_b")
        }));
        assert!(report
            .conflict_matrix
            .iter()
            .any(|e| { e.relation == "git_merge_tree" && e.git_merge_tree_conflict }));

        // Verify topological tie-breaking: t_callee and t_caller have identical risk scores,
        // so t_callee (callee) must rank ahead of t_caller (caller).
        let pos_callee = report
            .recommended_order
            .iter()
            .position(|t| t == "t_callee")
            .unwrap();
        let pos_caller = report
            .recommended_order
            .iter()
            .position(|t| t == "t_caller")
            .unwrap();
        assert!(
            pos_callee < pos_caller,
            "callee must precede caller on equal risk: {:?}",
            report.recommended_order
        );

        // Verify zero-conflict invariant within every compatible batch.
        let conflict_pairs: BTreeSet<(String, String)> = report
            .conflict_matrix
            .iter()
            .flat_map(|e| {
                [
                    (e.target_a.clone(), e.target_b.clone()),
                    (e.target_b.clone(), e.target_a.clone()),
                ]
            })
            .collect();
        for batch in &report.compatible_batches {
            for (i, a) in batch.targets.iter().enumerate() {
                for b in &batch.targets[i + 1..] {
                    assert!(
                        !conflict_pairs.contains(&(a.clone(), b.clone())),
                        "batch {} contains conflicting pair ({a}, {b})",
                        batch.batch_index
                    );
                }
            }
        }
    }

    #[test]
    fn handles_32_targets_deterministically_with_zero_conflict_batches() {
        // 32 targets where pairs (0,1), (2,3), ... (30,31) conflict directly.
        let csr = build_csr(32, &[]);
        let targets: Vec<PrecollectedMergeTarget> = (0..32u32)
            .map(|i| {
                let shared_node = i / 2;
                let file = format!("src/group_{shared_node}.rs");
                make_target(
                    &format!("lane-{i:02}"),
                    &[shared_node],
                    &[file.as_str()],
                    &[],
                    (i % 4) as usize,
                )
            })
            .collect();

        let opts = MergeQueuePlanOptions::default();
        let r1 = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);
        let r2 = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);

        assert_eq!(r1, r2, "planner must be strictly deterministic");
        assert_eq!(r1.targets_analyzed, 32);
        assert_eq!(r1.conflict_matrix.len(), 16);
        assert_eq!(r1.compatible_batches.len(), 2);
        assert_eq!(r1.compatible_batches[0].targets.len(), 16);
        assert_eq!(r1.compatible_batches[1].targets.len(), 16);
        // Risk scores must be non-decreasing across recommended_order.
        for w in r1.targets.windows(2) {
            assert!(w[0].risk_score <= w[1].risk_score);
        }
    }

    #[test]
    fn missing_csr_sidecar_returns_degraded_never_clean() {
        let db_path = scratch_path("no-csr").with_extension("sqlite");
        let store = Store::open(&db_path).expect("open store");
        let report = plan_merge_queue(
            &std::env::temp_dir(),
            &store,
            &["main".to_string(), "feature".to_string()],
            &MergeQueuePlanOptions::default(),
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_file(&db_path);

        assert_eq!(report.status, "degraded");
        assert!(!report.verified);
        assert!(!report.csr_graph_available);
        assert_eq!(report.has_conflicts, None);
        assert!(report.degraded_reason.is_some());
        assert_eq!(report.index_state, IndexState::Unbuilt);
        assert!(report.recovery_action.is_some());
    }

    #[cfg(feature = "parse")]
    #[test]
    fn merge_queue_plan_index_health_unbuilt_degraded_and_head_drift() {
        use std::process::Command;

        let root = scratch_path("mq-health-states");
        let anchor = root.join("anchor");
        std::fs::create_dir_all(anchor.join("src")).unwrap();
        std::fs::write(anchor.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&anchor)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };

        run_git(&["init", "-b", "main"]);
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "init"]);

        let head_sha = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&anchor)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let db = anchor.join(".devmap").join("devmap.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();

        // 1. Unbuilt store -> IndexState::Unbuilt, recovery_action, verified == false.
        let unbuilt_store = Store::open(&db).unwrap();
        let unbuilt = plan_merge_queue(
            &anchor,
            &unbuilt_store,
            &["main".to_string()],
            &MergeQueuePlanOptions::default(),
        )
        .unwrap();
        assert_eq!(unbuilt.index_state, IndexState::Unbuilt);
        assert!(!unbuilt.verified);
        assert!(
            unbuilt
                .recovery_action
                .as_ref()
                .is_some_and(|r| !r.command.is_empty()),
            "unbuilt store must attach recovery_action: {unbuilt:?}"
        );
        drop(unbuilt_store);

        // Build index at initial commit.
        let build_store = Store::open(&db).unwrap();
        build_store
            .bind_repo_root(&anchor.canonicalize().unwrap())
            .unwrap();
        let exts = vec![devmap_extract::extract_file(
            "src/lib.rs",
            &std::fs::read_to_string(anchor.join("src/lib.rs")).unwrap(),
        )];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        build_store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head_sha,
            )
            .unwrap();
        let _ = build_store.write_latest_csr_sidecar().unwrap();
        drop(build_store);

        // 2. HEAD advances past the indexed commit with base_ref omitted ->
        //    IndexState::Stale, verified == false, recovery_action.
        run_git(&["commit", "--allow-empty", "-m", "advance head"]);
        let stale_store = Store::open(&db).unwrap();
        let stale = plan_merge_queue(
            &anchor,
            &stale_store,
            &["main".to_string()],
            &MergeQueuePlanOptions::default(),
        )
        .unwrap();
        assert_eq!(
            stale.index_state,
            IndexState::Stale,
            "HEAD drift with omitted base_ref must stamp IndexState::Stale: {stale:?}"
        );
        assert!(!stale.verified);
        assert!(
            stale
                .recovery_action
                .as_ref()
                .is_some_and(|r| !r.command.is_empty()),
            "stale HEAD drift must attach recovery_action: {stale:?}"
        );
        drop(stale_store);

        // 3. Built store with missing/unreadable CSR sidecar ->
        //    IndexState::Degraded, verified == false, recovery_action.
        let degraded_store = Store::open_read_only(&db).unwrap();
        let _ = std::fs::remove_file(Store::csr_sidecar_path(&db));
        let raw = rusqlite::Connection::open(&db).unwrap();
        raw.execute("DELETE FROM generation_edge_snapshots", [])
            .unwrap();
        raw.execute("DROP VIEW generation_edges", []).unwrap();
        drop(raw);
        let degraded = plan_merge_queue(
            &anchor,
            &degraded_store,
            &["main".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some("main".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            degraded.index_state,
            IndexState::Degraded,
            "built store with missing CSR sidecar must stamp IndexState::Degraded: {degraded:?}"
        );
        assert!(!degraded.verified);
        assert!(
            degraded
                .recovery_action
                .as_ref()
                .is_some_and(|r| !r.command.is_empty()),
            "degraded CSR sidecar must attach recovery_action: {degraded:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_plan_omits_experimental_fields_and_preserves_heuristic_scores() {
        let csr = build_csr(4, &[(0, 1)]);
        let targets = vec![
            make_target("low", &[2], &["src/low.rs"], &[], 1),
            make_target("high", &[0], &["src/high.rs"], &[], 10),
        ];
        let opts = MergeQueuePlanOptions::default();

        let default_report = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);
        let json = serde_json::to_string(&default_report).expect("serialize default report");
        assert!(
            !json.contains("experimental_risk_status"),
            "default JSON must omit experimental_risk_status"
        );
        assert!(
            !json.contains("experimental_risk_bps"),
            "default JSON must omit experimental_risk_bps"
        );
        assert!(
            !json.contains("experimental_top_features"),
            "default JSON must omit experimental_top_features"
        );
        // Heuristic: low => 1*10 + 0*25 + 1*3 + 0*15 = 13; high => 10*10 + 0*25 + 1*3 + 0*15 = 103
        assert_eq!(default_report.targets[0].target, "low");
        assert_eq!(default_report.targets[0].risk_score, 13);
        assert_eq!(default_report.targets[1].target, "high");
        assert_eq!(default_report.targets[1].risk_score, 103);
    }

    #[cfg(feature = "parse")]
    fn run_git_ok(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "DevMap Test")
            .env("GIT_AUTHOR_EMAIL", "test@devmap.local")
            .env("GIT_COMMITTER_NAME", "DevMap Test")
            .env("GIT_COMMITTER_EMAIL", "test@devmap.local")
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_string()
    }

    #[cfg(feature = "parse")]
    fn index_git_tree_at_head(repo: &Path, rels: &[&str]) -> (PathBuf, String) {
        let db_path = repo.join(".devmap").join("devmap.sqlite");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let store = Store::open(&db_path).unwrap();
        let canon = repo.canonicalize().unwrap();
        store.bind_repo_root(&canon).unwrap();
        let exts: Vec<_> = rels
            .iter()
            .map(|rel| {
                devmap_extract::extract_file(rel, &std::fs::read_to_string(repo.join(rel)).unwrap())
            })
            .collect();
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        let head_sha = run_git_ok(repo, &["rev-parse", "HEAD"]);
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head_sha,
            )
            .unwrap();
        let _ = store.write_latest_csr_sidecar().unwrap();
        (db_path, head_sha)
    }

    #[cfg(feature = "parse")]
    #[test]
    fn mismatched_head_indexed_store_returns_degraded_unverified() {
        let repo = scratch_path("base-sha-mismatch");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let base_src = "\
pub fn alpha() -> i32 {
    let x = 1;
    x + 1
}

pub fn beta() -> i32 {
    let y = 2;
    y + 2
}
";
        std::fs::write(repo.join("src/shared.rs"), base_src).unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let base_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // PR-A prepends code shifting byte offsets and edits alpha().
        run_git_ok(&repo, &["checkout", "-b", "pr-a"]);
        let pr_a_src = format!(
            "pub fn spacer() -> i32 {{\n    let pad = 10;\n    pad * 2\n}}\n\n{}",
            base_src.replace("let x = 1;", "let x = 10;")
        );
        std::fs::write(repo.join("src/shared.rs"), pr_a_src).unwrap();
        run_git_ok(&repo, &["commit", "-am", "pr-a"]);
        let head_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // PR-B edits alpha() relative to base.
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "pr-b"]);
        std::fs::write(
            repo.join("src/shared.rs"),
            base_src.replace("let x = 1;", "let x = 99;"),
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "pr-b"]);
        let sib_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // Build DevMap store + CSR sidecar at PR-A head commit (mismatched vs base_sha).
        run_git_ok(&repo, &["checkout", &head_sha]);
        let (db_path, indexed_sha) = index_git_tree_at_head(&repo, &["src/shared.rs"]);
        assert_eq!(indexed_sha, head_sha);

        let store = Store::open(&db_path).unwrap();
        let report = plan_merge_queue(
            &repo,
            &store,
            &[head_sha.clone(), sib_sha],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha.clone()),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(
            report.status, "degraded",
            "mismatched store must degrade: {report:?}"
        );
        assert!(
            !report.verified,
            "mismatched store must never report verified"
        );
        assert_eq!(report.has_conflicts, None);
        assert_eq!(report.base_head_sha.as_deref(), Some(base_sha.as_str()));
        let reason = report
            .degraded_reason
            .as_deref()
            .expect("degraded_reason must be populated");
        assert!(
            reason.contains(&head_sha) && reason.contains(&base_sha),
            "degraded_reason must name both indexed commit ({head_sha}) and base commit ({base_sha}): {reason}"
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn base_indexed_store_returns_verified_plan_with_accurate_symbol_conflicts() {
        let repo = scratch_path("base-sha-verified");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let base_src = "\
pub fn alpha() -> i32 {
    let x = 1;
    x + 1
}

pub fn beta() -> i32 {
    let y = 2;
    y + 2
}
";
        std::fs::write(repo.join("src/shared.rs"), base_src).unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/shared.rs"]);

        // PR-A expands alpha() body (shifting beta() byte offsets on its branch) without touching beta().
        run_git_ok(&repo, &["checkout", "-b", "pr-a"]);
        let pr_a_src = base_src.replace(
            "    let x = 1;\n    x + 1",
            "    let pad_a = 100;\n    let pad_b = 200;\n    let pad_c = pad_a + pad_b;\n    let x = 10;\n    x + pad_c",
        );
        std::fs::write(repo.join("src/shared.rs"), pr_a_src).unwrap();
        run_git_ok(&repo, &["commit", "-am", "pr-a"]);
        let pr_a_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // PR-B also edits alpha() from base -> direct symbol conflict with PR-A.
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "pr-b"]);
        std::fs::write(
            repo.join("src/shared.rs"),
            base_src.replace("let x = 1;", "let x = 99;"),
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "pr-b"]);
        let pr_b_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // PR-C edits only beta() -> disjoint from PR-A and PR-B.
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "pr-c"]);
        std::fs::write(
            repo.join("src/shared.rs"),
            base_src.replace("let y = 2;", "let y = 200;"),
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "pr-c"]);
        let pr_c_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        run_git_ok(&repo, &["checkout", &base_sha]);
        let store = Store::open(&db_path).unwrap();
        let report = plan_merge_queue(
            &repo,
            &store,
            &[pr_a_sha.clone(), pr_b_sha.clone(), pr_c_sha.clone()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha.clone()),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "conflicts", "expected conflicts: {report:?}");
        assert!(report.verified, "base-indexed store must be verified");
        assert!(report.csr_graph_available);
        assert_eq!(report.has_conflicts, Some(true));
        assert_eq!(report.base_head_sha.as_deref(), Some(base_sha.as_str()));
        assert_eq!(report.targets_analyzed, 3);
        assert!(
            report.conflict_matrix.iter().any(|edge| {
                ((edge.target_a == pr_a_sha && edge.target_b == pr_b_sha)
                    || (edge.target_a == pr_b_sha && edge.target_b == pr_a_sha))
                    && edge.direct_symbol_overlap > 0
                    && edge
                        .direct_symbols
                        .iter()
                        .any(|sym| sym.qualified_name.contains("alpha"))
            }),
            "expected direct conflict on alpha between PR-A and PR-B: {:?}",
            report.conflict_matrix
        );
        assert!(
            !report
                .conflict_matrix
                .iter()
                .any(|edge| edge.target_a == pr_c_sha || edge.target_b == pr_c_sha),
            "disjoint PR-C editing beta must not conflict: {:?}",
            report.conflict_matrix
        );
    }

    #[test]
    fn parse_merge_tree_stdin_output_handles_clean_conflict_and_errors() {
        let tree_a = "1111111111111111111111111111111111111111";
        let tree_b = "2222222222222222222222222222222222222222";
        let payload = format!("1\0{tree_a}\0\00\0{tree_b}\0Cargo.toml\0README.md\0\0");
        let parsed = parse_merge_tree_stdin_output(payload.as_bytes(), 2).expect("valid parse");
        assert_eq!(parsed.len(), 2);
        assert!(!parsed[0].has_conflict);
        assert!(parsed[0].paths.is_empty());
        assert!(parsed[1].has_conflict);
        assert_eq!(parsed[1].paths, vec!["Cargo.toml", "README.md"]);

        // Truncated or mismatched pair count must error (fail-closed).
        assert!(parse_merge_tree_stdin_output(payload.as_bytes(), 3).is_err());
        assert!(parse_merge_tree_stdin_output(payload.as_bytes(), 1).is_err());
        assert!(parse_merge_tree_stdin_output(b"1\0not-a-sha\0\0", 1).is_err());
    }

    #[cfg(feature = "parse")]
    #[test]
    fn native_git_merge_tree_detects_unindexed_file_and_sibling_vs_sibling_conflicts() {
        let repo = scratch_path("native-merge-tree-unindexed");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn base_fn() -> i32 { 1 }\n").unwrap();
        std::fs::write(repo.join("README.md"), "# Demo\nversion = 1\n").unwrap();
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        // Primary PR edits src/lib.rs cleanly (no conflict with siblings).
        run_git_ok(&repo, &["checkout", "-b", "pr-primary"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn base_fn() -> i32 { 2 }\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "primary edits lib"]);
        let primary_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // Sibling 1 edits README.md and Cargo.toml (unindexed files).
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "sib-1"]);
        std::fs::write(repo.join("README.md"), "# Demo\nversion = 2\n").unwrap();
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "sib1 edits docs and manifest"]);
        let sib1_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // Sibling 2 edits the same lines in README.md and Cargo.toml -> textual conflict with sib-1,
        // even though neither conflicts with primary!
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "sib-2"]);
        std::fs::write(repo.join("README.md"), "# Demo\nversion = 3\n").unwrap();
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.3.0\"\n",
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "sib2 edits docs and manifest"]);
        let sib2_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let store = Store::open(&db_path).expect("open store");
        let targets = vec![primary_sha.clone(), sib1_sha.clone(), sib2_sha.clone()];

        // Default: include_merge_tree = true catches sibling-vs-sibling textual conflict.
        let report = plan_merge_queue(
            &repo,
            &store,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha.clone()),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert!(report.verified);
        assert_eq!(report.has_conflicts, Some(true));
        let edge = report
            .conflict_matrix
            .iter()
            .find(|e| {
                (e.target_a == sib1_sha && e.target_b == sib2_sha)
                    || (e.target_a == sib2_sha && e.target_b == sib1_sha)
            })
            .unwrap_or_else(|| {
                panic!(
                    "expected sib1<->sib2 merge-tree edge: {:?}",
                    report.conflict_matrix
                )
            });
        assert_eq!(edge.relation, "git_merge_tree");
        assert!(edge.git_merge_tree_conflict);
        assert!(edge.merge_tree_paths.contains(&"README.md".to_string()));
        assert!(edge.merge_tree_paths.contains(&"Cargo.toml".to_string()));
        // sib1 and sib2 must be in different compatible batches.
        assert_eq!(
            report.compatible_batches.len(),
            2,
            "batches={:?}",
            report.compatible_batches
        );
        for batch in &report.compatible_batches {
            assert!(
                !(batch.targets.contains(&sib1_sha) && batch.targets.contains(&sib2_sha)),
                "conflicting siblings must not share a batch: {:?}",
                report.compatible_batches
            );
        }

        // Opt-out: include_merge_tree = false skips native git merge-tree and notes it.
        let no_mt = plan_merge_queue(
            &repo,
            &store,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                include_merge_tree: false,
                ..Default::default()
            },
        )
        .expect("plan_merge_queue no_merge_tree");
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(no_mt.status, "clean", "no_mt={no_mt:?}");
        assert!(no_mt.verified);
        assert_eq!(no_mt.compatible_batches.len(), 1);
        assert!(
            no_mt
                .diagnostic_note
                .as_deref()
                .is_some_and(|n| n.contains("disabled")),
            "expected diagnostic_note recording merge-tree disabled: {:?}",
            no_mt.diagnostic_note
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn native_git_merge_tree_snapshots_dirty_worktree_and_splits_conflicting_batches() {
        let repo = scratch_path("native-merge-tree-worktree");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        run_git_ok(&repo, &["checkout", "-b", "branch-a"]);
        std::fs::write(repo.join("README.md"), "branch-a\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "branch-a"]);
        run_git_ok(&repo, &["checkout", "main"]);

        // Create two linked dirty worktrees:
        // - wt1 edits README.md (conflicts with branch-a) and Cargo.toml (conflicts with wt2)
        // - wt2 edits Cargo.toml (conflicts with wt1)
        let wt1_dir = scratch_path("native-merge-tree-wt1");
        let wt2_dir = scratch_path("native-merge-tree-wt2");
        let _ = std::fs::remove_dir_all(&wt1_dir);
        let _ = std::fs::remove_dir_all(&wt2_dir);
        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt1_dir.to_str().unwrap(),
                &base_sha,
            ],
        );
        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt2_dir.to_str().unwrap(),
                &base_sha,
            ],
        );
        std::fs::write(wt1_dir.join("README.md"), "dirty-worktree-1\n").unwrap();
        std::fs::write(
            wt1_dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        std::fs::write(
            wt2_dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.3.0\"\n",
        )
        .unwrap();

        let store = Store::open(&db_path).expect("open store");
        let wt1_str = wt1_dir.to_string_lossy().into_owned();
        let wt2_str = wt2_dir.to_string_lossy().into_owned();
        let report = plan_merge_queue(
            &repo,
            &store,
            &["branch-a".to_string(), wt1_str.clone(), wt2_str.clone()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");

        let _ = std::fs::remove_dir_all(&wt1_dir);
        let _ = std::fs::remove_dir_all(&wt2_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert!(report.verified, "report={report:?}");
        assert_eq!(report.has_conflicts, Some(true));
        assert!(
            report.base_conflicts.is_empty(),
            "no target conflicts with base: {:?}",
            report.base_conflicts
        );
        // branch-a <-> wt1 must conflict on README.md.
        assert!(
            report.conflict_matrix.iter().any(|e| {
                ((e.target_a == "branch-a" && e.target_b == wt1_str)
                    || (e.target_a == wt1_str && e.target_b == "branch-a"))
                    && e.git_merge_tree_conflict
                    && e.merge_tree_paths.contains(&"README.md".to_string())
            }),
            "expected README.md conflict between branch-a and wt1: {:?}",
            report.conflict_matrix
        );
        // wt1 <-> wt2 must conflict on Cargo.toml.
        assert!(
            report.conflict_matrix.iter().any(|e| {
                ((e.target_a == wt1_str && e.target_b == wt2_str)
                    || (e.target_a == wt2_str && e.target_b == wt1_str))
                    && e.git_merge_tree_conflict
                    && e.merge_tree_paths.contains(&"Cargo.toml".to_string())
            }),
            "expected Cargo.toml conflict between wt1 and wt2: {:?}",
            report.conflict_matrix
        );
        // Conflicting pairs must be split into separate batches.
        assert!(
            report.compatible_batches.len() >= 2,
            "expected at least 2 batches: {:?}",
            report.compatible_batches
        );
        for batch in &report.compatible_batches {
            assert!(
                !(batch.targets.contains(&"branch-a".to_string())
                    && batch.targets.contains(&wt1_str)),
                "branch-a and wt1 must not share a batch: {:?}",
                report.compatible_batches
            );
            assert!(
                !(batch.targets.contains(&wt1_str) && batch.targets.contains(&wt2_str)),
                "wt1 and wt2 must not share a batch: {:?}",
                report.compatible_batches
            );
        }
    }

    #[cfg(feature = "parse")]
    #[test]
    fn single_stale_branch_conflicting_with_base_sha_reports_base_conflict() {
        let repo = scratch_path("single-stale-base-conflict");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("README.md"), "version = 0\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "initial"]);
        let old_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // Advance main on README.md.
        std::fs::write(repo.join("README.md"), "version = main\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "main advances README"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        // Create a stale branch from old_sha that also modifies README.md.
        run_git_ok(&repo, &["checkout", "-b", "stale-pr", &old_sha]);
        std::fs::write(repo.join("README.md"), "version = stale\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "stale edits README"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let store = Store::open(&db_path).expect("open store");
        let report = plan_merge_queue(
            &repo,
            &store,
            &["stale-pr".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert!(report.verified, "report={report:?}");
        assert_eq!(report.has_conflicts, Some(true));
        assert_eq!(report.base_conflicts.len(), 1, "report={report:?}");
        assert_eq!(report.base_conflicts[0].target, "stale-pr");
        assert!(
            report.base_conflicts[0]
                .paths
                .contains(&"README.md".to_string()),
            "expected README.md in base_conflicts: {:?}",
            report.base_conflicts
        );
        assert!(
            report.compatible_batches.is_empty(),
            "base-conflicting target must not appear in compatible_batches: {:?}",
            report.compatible_batches
        );
        let stale_risk = report
            .targets
            .iter()
            .find(|t| t.target == "stale-pr")
            .expect("stale-pr in targets");
        assert!(stale_risk.conflicts_with_base);
        assert!(stale_risk
            .base_conflict_paths
            .contains(&"README.md".to_string()));
    }

    /// Go source with two functions; `alpha` has lines far enough apart that two
    /// edits of it merge without a textual conflict.
    #[cfg(feature = "parse")]
    fn two_functions(alpha_first: u32, alpha_last: u32, beta: u32) -> String {
        format!(
            "package app\n\nfunc alpha() int {{\n\ta := {alpha_first}\n\tb := 2\n\tc := 3\n\td := 4\n\te := 5\n\tf := {alpha_last}\n\treturn a + b + c + d + e + f\n}}\n\nfunc beta() int {{\n\tx := {beta}\n\treturn x + 1\n}}\n"
        )
    }

    /// What a pull request does to a checkout of the commit it starts from.
    #[cfg(feature = "parse")]
    type Change<'a> = &'a dyn Fn(&Path);

    /// Plans `head` and `sibling` against a base that ran `base` on the commit
    /// `head` starts from. `sibling` starts from that same commit too, or from
    /// the base when `sibling_is_current`. Files in `left_out` are not indexed.
    #[cfg(feature = "parse")]
    fn plan_after_base_moved_on(
        tag: &str,
        base: Change<'_>,
        head: Change<'_>,
        sibling: Change<'_>,
        sibling_is_current: bool,
        left_out: &[&str],
        include_merge_tree: bool,
    ) -> MergeQueuePlanReport {
        plan_from_fork_point(
            tag,
            &|_: &Path| {},
            base,
            head,
            sibling,
            sibling_is_current,
            left_out,
            include_merge_tree,
        )
    }

    /// [`plan_after_base_moved_on`] with `before` added to the commit they all
    /// start from.
    #[cfg(feature = "parse")]
    #[allow(clippy::too_many_arguments)]
    fn plan_from_fork_point(
        tag: &str,
        before: Change<'_>,
        base: Change<'_>,
        head: Change<'_>,
        sibling: Change<'_>,
        sibling_is_current: bool,
        left_out: &[&str],
        include_merge_tree: bool,
    ) -> MergeQueuePlanReport {
        let repo = scratch_path(tag);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("app.go"), two_functions(1, 6, 1)).unwrap();
        std::fs::write(repo.join("README.md"), "readme\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join(".git/info/exclude"), ".devmap/\n").unwrap();
        before(&repo);
        run_git_ok(&repo, &["add", "-A"]);
        run_git_ok(&repo, &["commit", "-m", "fork point"]);
        let fork = run_git_ok(&repo, &["rev-parse", "HEAD"]);
        let commit = |change: Change<'_>, from: &str, branch: &str| {
            run_git_ok(&repo, &["checkout", "-B", branch, from]);
            change(&repo);
            run_git_ok(&repo, &["add", "-A"]);
            run_git_ok(&repo, &["commit", "--allow-empty", "-m", branch]);
        };
        commit(head, &fork, "pr");
        commit(base, &fork, "main");
        let tracked = run_git_ok(&repo, &["ls-files", "*.go"]);
        let indexed: Vec<&str> = tracked
            .lines()
            .filter(|path| !left_out.contains(path))
            .collect();
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &indexed);
        let sibling_from = if sibling_is_current { &base_sha } else { &fork };
        commit(sibling, sibling_from, "sibling");
        run_git_ok(&repo, &["checkout", "main"]);

        let store = Store::open(&db_path).expect("open store");
        let report = plan_merge_queue(
            &repo,
            &store,
            &["pr".to_string(), "sibling".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                include_merge_tree,
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&repo);
        report
    }

    #[cfg(feature = "parse")]
    fn write_go(path: &'static str, source: String) -> impl Fn(&Path) {
        move |repo: &Path| std::fs::write(repo.join(path), &source).unwrap()
    }

    #[cfg(feature = "parse")]
    fn move_app(to: &'static str) -> impl Fn(&Path) {
        move |repo: &Path| {
            let to = repo.join(to);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::rename(repo.join("app.go"), to).unwrap();
        }
    }

    /// The symbols the head and the sibling both changed, of a plan that found
    /// that and nothing else.
    #[cfg(feature = "parse")]
    fn shared_symbols(report: &MergeQueuePlanReport) -> Vec<(String, String)> {
        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert!(report.verified, "report={report:?}");
        assert!(report.base_conflicts.is_empty(), "report={report:?}");
        assert_eq!(report.conflict_matrix.len(), 1, "report={report:?}");
        let edge = &report.conflict_matrix[0];
        assert_eq!(edge.relation, "same_csr_node", "report={report:?}");
        assert!(!edge.git_merge_tree_conflict, "report={report:?}");
        edge.direct_symbols
            .iter()
            .map(|s| {
                let leaf = s.qualified_name.rsplit("::").next().unwrap_or_default();
                (s.file_path.clone(), leaf.to_string())
            })
            .collect()
    }

    #[cfg(feature = "parse")]
    fn assert_clean(report: &MergeQueuePlanReport) {
        assert_eq!(report.status, "clean", "report={report:?}");
        assert!(report.verified, "report={report:?}");
    }

    /// The index is of the base commit, which has the file under its new path
    /// only. Both pull requests still name the old one.
    #[cfg(feature = "parse")]
    #[test]
    fn two_edits_of_a_function_whose_file_the_base_moved_conflict() {
        for to in ["moved.go", "pkg/app.go"] {
            let report = plan_after_base_moved_on(
                "base-moved-file",
                &move_app(to),
                &write_go("app.go", two_functions(10, 6, 1)),
                &write_go("app.go", two_functions(1, 60, 1)),
                false,
                &[],
                true,
            );
            assert_eq!(
                shared_symbols(&report),
                [(to.to_string(), "alpha".to_string())]
            );
        }
    }

    #[cfg(feature = "parse")]
    #[test]
    fn a_file_the_base_moved_and_edited_is_still_followed() {
        let report = plan_after_base_moved_on(
            "base-moved-and-edited",
            &|repo: &Path| {
                std::fs::remove_file(repo.join("app.go")).unwrap();
                let shifted = two_functions(1, 6, 7).replace(
                    "func alpha",
                    "func gamma() int {\n\treturn 9\n}\n\nfunc alpha",
                );
                std::fs::write(repo.join("moved.go"), shifted).unwrap();
            },
            &write_go("app.go", two_functions(10, 6, 1)),
            &write_go("app.go", two_functions(1, 60, 1)),
            false,
            &[],
            true,
        );
        assert_eq!(
            shared_symbols(&report),
            [("moved.go".to_string(), "alpha".to_string())]
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn a_sibling_that_starts_after_the_move_meets_a_head_from_before_it() {
        let report = plan_after_base_moved_on(
            "sibling-after-move",
            &move_app("moved.go"),
            &write_go("app.go", two_functions(10, 6, 1)),
            &write_go("moved.go", two_functions(1, 60, 1)),
            true,
            &[],
            true,
        );
        assert_eq!(
            shared_symbols(&report),
            [("moved.go".to_string(), "alpha".to_string())]
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn edits_of_different_functions_in_a_moved_file_stay_clean() {
        assert_clean(&plan_after_base_moved_on(
            "moved-disjoint",
            &move_app("moved.go"),
            &write_go("app.go", two_functions(10, 6, 1)),
            &write_go("app.go", two_functions(1, 6, 5)),
            false,
            &[],
            true,
        ));
    }

    #[cfg(feature = "parse")]
    #[test]
    fn two_edits_of_a_function_the_base_renamed_conflict() {
        let report = plan_after_base_moved_on(
            "base-renamed-function",
            &write_go(
                "app.go",
                two_functions(1, 6, 1).replace("func alpha", "func omega"),
            ),
            &write_go(
                "app.go",
                two_functions(1, 6, 1).replace("c := 3", "c := 30"),
            ),
            &write_go("app.go", two_functions(1, 60, 1)),
            false,
            &[],
            false,
        );
        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert_eq!(report.conflict_matrix[0].relation, "same_csr_node");
    }

    #[cfg(feature = "parse")]
    #[test]
    fn lines_the_base_shifted_do_not_change_which_function_was_edited() {
        let shift = |repo: &Path| {
            let shifted = two_functions(1, 6, 1).replace(
                "func alpha",
                "func gamma() int {\n\tg := 1\n\th := 2\n\ti := 3\n\treturn g + h + i\n}\n\nfunc alpha",
            );
            std::fs::write(repo.join("app.go"), shifted).unwrap();
        };
        let head = write_go("app.go", two_functions(10, 6, 1));
        let same = plan_after_base_moved_on(
            "shifted-same",
            &shift,
            &head,
            &write_go("app.go", two_functions(1, 60, 1)),
            false,
            &[],
            true,
        );
        assert_eq!(
            shared_symbols(&same),
            [("app.go".to_string(), "alpha".to_string())]
        );
        assert_clean(&plan_after_base_moved_on(
            "shifted-disjoint",
            &shift,
            &head,
            &write_go("app.go", two_functions(1, 6, 5)),
            false,
            &[],
            true,
        ));
    }

    #[cfg(feature = "parse")]
    #[test]
    fn two_additions_of_one_path_conflict_after_the_base_moved_on() {
        let report = plan_after_base_moved_on(
            "two-additions",
            &move_app("moved.go"),
            &write_go(
                "new.go",
                "package app\n\nfunc one() int { return 1 }\n".into(),
            ),
            &write_go(
                "new.go",
                "package app\n\nfunc two() int { return 2 }\n".into(),
            ),
            false,
            &[],
            true,
        );
        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert_eq!(report.conflict_matrix[0].relation, "path_add_add_collision");
        assert_eq!(report.conflict_matrix[0].added_path_collisions, ["new.go"]);
        assert!(report.base_conflicts.is_empty(), "report={report:?}");
    }

    /// The sibling is an ancestor of the base, so it has nothing left to merge.
    #[cfg(feature = "parse")]
    #[test]
    fn a_sibling_already_in_the_base_conflicts_with_nobody() {
        let repo = scratch_path("merged-sibling");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("app.go"), two_functions(1, 6, 1)).unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join(".git/info/exclude"), ".devmap/\n").unwrap();
        run_git_ok(&repo, &["add", "-A"]);
        run_git_ok(&repo, &["commit", "-m", "fork point"]);
        run_git_ok(&repo, &["checkout", "-b", "pr"]);
        std::fs::write(repo.join("app.go"), two_functions(10, 6, 1)).unwrap();
        run_git_ok(&repo, &["commit", "-am", "pr"]);
        run_git_ok(&repo, &["checkout", "-b", "sibling", "main"]);
        std::fs::write(repo.join("app.go"), two_functions(1, 60, 1)).unwrap();
        run_git_ok(&repo, &["commit", "-am", "sibling"]);
        run_git_ok(&repo, &["checkout", "main"]);
        run_git_ok(
            &repo,
            &["merge", "--no-ff", "-m", "merge sibling", "sibling"],
        );
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["app.go"]);
        let report = plan_merge_queue(
            &repo,
            &Store::open(&db_path).expect("open store"),
            &["pr".to_string(), "sibling".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&repo);
        assert_clean(&report);
    }

    /// An edit of a file the base deleted is a conflict with the base, which is
    /// reported for the sibling that has it and costs the head nothing.
    #[cfg(feature = "parse")]
    #[test]
    fn a_sibling_that_edits_a_file_the_base_deleted_conflicts_with_the_base_only() {
        let delete = |repo: &Path| std::fs::remove_file(repo.join("app.go")).unwrap();
        let sibling = write_go("app.go", two_functions(1, 60, 1));
        let alone = plan_after_base_moved_on(
            "deleted-in-base",
            &delete,
            &write_go(
                "other.go",
                "package app\n\nfunc one() int { return 1 }\n".into(),
            ),
            &sibling,
            false,
            &[],
            true,
        );
        assert!(alone.verified, "report={alone:?}");
        assert!(alone.conflict_matrix.is_empty(), "report={alone:?}");
        assert_eq!(alone.base_conflicts.len(), 1, "report={alone:?}");
        assert_eq!(alone.base_conflicts[0].target, "sibling");

        let both = plan_after_base_moved_on(
            "deleted-in-base-both",
            &delete,
            &write_go("app.go", two_functions(10, 6, 1)),
            &sibling,
            false,
            &[],
            true,
        );
        assert_eq!(both.base_conflicts.len(), 2, "report={both:?}");
        assert_eq!(both.conflict_matrix.len(), 1, "report={both:?}");
        assert_eq!(both.conflict_matrix[0].relation, "same_csr_node");
    }

    /// A changed function the index does not hold is compared by its name, and
    /// the target that has it is never reported as clean and verified.
    #[cfg(feature = "parse")]
    #[test]
    fn a_changed_function_the_index_does_not_hold_leaves_its_target_unverified() {
        let nothing = |_: &Path| {};
        let head = write_go("app.go", two_functions(10, 6, 1));
        let alone = plan_after_base_moved_on(
            "unindexed",
            &nothing,
            &head,
            &nothing,
            false,
            &["app.go"],
            true,
        );
        assert_eq!(alone.status, "degraded", "report={alone:?}");
        assert!(!alone.verified, "report={alone:?}");
        assert_eq!(alone.unverified_targets.len(), 1, "report={alone:?}");
        assert_eq!(alone.unverified_targets[0].target, "pr");
        assert!(
            alone.unverified_targets[0].reason.contains("app.go"),
            "report={alone:?}"
        );

        let both = plan_after_base_moved_on(
            "unindexed-both",
            &nothing,
            &head,
            &write_go("app.go", two_functions(1, 60, 1)),
            false,
            &["app.go"],
            true,
        );
        assert_eq!(both.unverified_targets.len(), 2, "report={both:?}");
        assert_eq!(both.conflict_matrix.len(), 1, "report={both:?}");
        assert_eq!(both.conflict_matrix[0].relation, "same_csr_node");
        assert_eq!(both.conflict_matrix[0].direct_symbols.len(), 1);
    }

    /// What the index leaves out by its own rules is no gap: the plan says that it
    /// compared those files as text only, and stays verified.
    #[cfg(feature = "parse")]
    #[test]
    fn a_file_left_out_of_the_index_on_purpose_is_named_and_costs_nothing() {
        let write = |path: &'static str, body: &'static str| {
            move |repo: &Path| {
                std::fs::create_dir_all(repo.join(path).parent().unwrap()).unwrap();
                std::fs::write(repo.join(path), body).unwrap();
                run_git_ok(repo, &["add", "-f", path]);
            }
        };
        for path in ["testdata/sample.go", "ignored/sample.go"] {
            let repo_before = |repo: &Path| {
                write(path, "package s\n\nfunc One() int { return 1 }\n")(repo);
                std::fs::write(repo.join(".gitignore"), "ignored/\n").unwrap();
            };
            let edit = write(path, "package s\n\nfunc One() int { return 2 }\n");
            let report = plan_from_fork_point(
                "left-out",
                &repo_before,
                &|_: &Path| {},
                &edit,
                &|_: &Path| {},
                false,
                &[path],
                true,
            );
            assert_clean(&report);
            assert!(
                report
                    .diagnostic_note
                    .as_deref()
                    .is_some_and(|note| note.contains(path)),
                "report={report:?}"
            );
        }
    }

    /// A file with no text or no symbols has none the index could miss.
    #[cfg(feature = "parse")]
    #[test]
    fn data_that_cannot_be_read_as_source_is_no_gap() {
        let large = |last: u8| {
            move |repo: &Path| {
                let mut body = "[".to_string() + &"1,".repeat(1_200_000);
                body.push_str(&format!("{last}]\n"));
                std::fs::write(repo.join("data.json"), body).unwrap();
            }
        };
        let video = |last: u8| {
            move |repo: &Path| std::fs::write(repo.join("clip.ts"), [0x47, 0, 0, last]).unwrap()
        };
        let nothing = |_: &Path| {};
        for (before, edit) in [
            (&large(1) as Change<'_>, &large(2) as Change<'_>),
            (&video(1), &video(2)),
        ] {
            assert_clean(&plan_from_fork_point(
                "data",
                before,
                &nothing,
                edit,
                &nothing,
                false,
                &[],
                true,
            ));
        }
    }

    /// Prose has no symbols, so that it is not indexed is no gap.
    #[cfg(feature = "parse")]
    #[test]
    fn an_edit_without_symbols_needs_no_index() {
        let readme = |repo: &Path| std::fs::write(repo.join("README.md"), "new\n").unwrap();
        assert_clean(&plan_after_base_moved_on(
            "prose",
            &|_: &Path| {},
            &readme,
            &|_: &Path| {},
            false,
            &[],
            true,
        ));
    }

    /// Points the submodule `path` at `commit`. The empty directory is a
    /// submodule nobody checked out.
    #[cfg(feature = "parse")]
    fn submodule_at(path: &'static str, commit: char) -> impl Fn(&Path) {
        move |repo: &Path| {
            std::fs::create_dir_all(repo.join(path)).unwrap();
            let entry = format!("160000,{},{path}", String::from(commit).repeat(40));
            run_git_ok(repo, &["update-index", "--add", "--cacheinfo", &entry]);
        }
    }

    /// A submodule holds no symbols, so a name that ends like source makes it no
    /// file the index missed.
    #[cfg(feature = "parse")]
    #[test]
    fn a_submodule_named_like_source_is_no_source() {
        let nothing = |_: &Path| {};
        let remove = |repo: &Path| {
            run_git_ok(repo, &["rm", "-q", "--cached", "three.js"]);
            std::fs::remove_dir_all(repo.join("three.js")).unwrap();
        };
        for change in [&submodule_at("three.js", 'b') as Change<'_>, &remove] {
            for merge_tree in [true, false] {
                assert_clean(&plan_from_fork_point(
                    "submodule",
                    &submodule_at("three.js", 'a'),
                    &nothing,
                    change,
                    &write_go("app.go", two_functions(1, 60, 1)),
                    false,
                    &[],
                    merge_tree,
                ));
            }
        }

        // Two pull requests that point it at different commits do conflict.
        let both = plan_from_fork_point(
            "submodule-both",
            &submodule_at("three.js", 'a'),
            &nothing,
            &submodule_at("three.js", 'b'),
            &submodule_at("three.js", 'c'),
            false,
            &[],
            true,
        );
        assert_eq!(both.status, "conflicts", "report={both:?}");
        assert!(both.verified, "report={both:?}");
        assert_eq!(both.conflict_matrix[0].relation, "path_add_add_collision");
        assert!(both.conflict_matrix[0].git_merge_tree_conflict);
    }

    /// Two targets that leave different things at the path of a submodule conflict
    /// in every mode, whatever the submodule is called, and also when the
    /// repository tells git not to show its changes.
    #[cfg(feature = "parse")]
    #[test]
    fn targets_that_disagree_about_a_submodule_conflict_in_every_mode() {
        for path in ["three.js", "vendor/lib"] {
            let repo = scratch_path("submodule-pairs");
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::write(repo.join("app.go"), two_functions(1, 6, 1)).unwrap();
            std::fs::write(
                repo.join(".gitmodules"),
                format!("[submodule \"lib\"]\n\tpath = {path}\n\turl = ./lib\n\tignore = all\n"),
            )
            .unwrap();
            run_git_ok(&repo, &["init", "-b", "main"]);
            std::fs::write(repo.join(".git/info/exclude"), ".devmap/\n").unwrap();
            run_git_ok(&repo, &["add", "-A"]);
            run_git_ok(&repo, &["commit", "-m", "before"]);
            let before = run_git_ok(&repo, &["rev-parse", "HEAD"]);
            let point = |commit: char| {
                let entry = format!("160000,{},{path}", String::from(commit).repeat(40));
                run_git_ok(&repo, &["update-index", "--add", "--cacheinfo", &entry]);
            };
            let put = |name: &str| {
                std::fs::write(repo.join("blob"), name).unwrap();
                let blob = run_git_ok(&repo, &["hash-object", "-w", "blob"]);
                std::fs::remove_file(repo.join("blob")).unwrap();
                let entry = format!("100644,{blob},{name}");
                run_git_ok(&repo, &["update-index", "--add", "--cacheinfo", &entry]);
            };
            let remove = || run_git_ok(&repo, &["rm", "-q", "--cached", path]);
            // Only the index is used, so no checkout has to hold the submodule.
            let branch = |name: &str, from: &str, change: &dyn Fn()| {
                run_git_ok(
                    &repo,
                    &["symbolic-ref", "HEAD", &format!("refs/heads/{name}")],
                );
                run_git_ok(&repo, &["update-ref", "HEAD", from]);
                run_git_ok(&repo, &["read-tree", "HEAD"]);
                change();
                run_git_ok(&repo, &["commit", "--allow-empty", "-m", name]);
            };
            let inside = format!("{path}/index.txt");
            branch("new-b", &before, &|| point('b'));
            branch("new-b-too", &before, &|| point('b'));
            branch("new-c", &before, &|| point('c'));
            branch("new-file", &before, &|| put(path));
            branch("new-inside", &before, &|| put(&inside));
            branch("main", &before, &|| point('a'));
            let fork = run_git_ok(&repo, &["rev-parse", "HEAD"]);
            branch("b", &fork, &|| point('b'));
            branch("b-too", &fork, &|| point('b'));
            branch("c", &fork, &|| point('c'));
            branch("in-base", &fork, &|| point('d'));
            branch("gone", &fork, &|| {
                remove();
            });
            branch("gone-too", &fork, &|| {
                remove();
            });
            branch("file", &fork, &|| {
                remove();
                put(path);
            });
            branch("inside", &fork, &|| {
                remove();
                put(&inside);
            });
            run_git_ok(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
            run_git_ok(&repo, &["read-tree", "HEAD"]);

            let plan = |db: &Path, base: &str, a: &str, b: &str, include_merge_tree: bool| {
                plan_merge_queue(
                    &repo,
                    &Store::open(db).expect("open store"),
                    &[a.to_string(), b.to_string()],
                    &MergeQueuePlanOptions {
                        base_ref: Some(base.to_string()),
                        include_merge_tree,
                        ..Default::default()
                    },
                )
                .expect("plan_merge_queue")
            };
            let semantic = |db: &Path, base: &str, a: &str, b: &str| {
                let store = Store::open(db).expect("open store");
                crate::stacked::query_semantic_conflicts(&repo, &store, a, b, Some(base), 16)
                    .expect("semantic conflicts")
            };
            let (db, base) = index_git_tree_at_head(&repo, &["app.go"]);
            for (a, b, conflict) in [
                ("b", "c", true),
                ("b", "gone", true),
                ("b", "file", true),
                ("b", "inside", true),
                ("gone", "file", true),
                ("b", "b-too", false),
                ("gone", "gone-too", false),
                ("new-b", "new-c", true),
                ("new-b", "new-file", true),
                ("new-b", "new-inside", true),
                ("new-b", "new-b-too", false),
            ] {
                for (a, b) in [(a, b), (b, a)] {
                    let report = plan(&db, &base, a, b, false);
                    let note = format!("{path}: {a} and {b}: {report:?}");
                    assert!(report.verified, "{note}");
                    assert_eq!(report.has_conflicts, Some(conflict), "{note}");
                    let report = semantic(&db, &base, a, b);
                    let note = format!("{path}: {a} and {b}: {report:?}");
                    assert!(report.verified, "{note}");
                    assert_eq!(report.has_conflicts, Some(conflict), "{note}");
                }
            }
            let report = plan(&db, &base, "b", "c", true);
            let edge = &report.conflict_matrix[0];
            assert_eq!(edge.relation, "path_add_add_collision", "{report:?}");
            assert_eq!(edge.path_add_add_collisions, 1, "{report:?}");
            assert_eq!(edge.added_path_collisions, [path], "{report:?}");
            assert!(edge.git_merge_tree_conflict, "{report:?}");

            // The base has moved on to the commit that one target points at.
            point('d');
            run_git_ok(&repo, &["commit", "--allow-empty", "-m", "base moves on"]);
            let (db, base) = index_git_tree_at_head(&repo, &["app.go"]);
            for (a, b, conflict) in [("in-base", "b", false), ("b", "c", true)] {
                let report = plan(&db, &base, a, b, false);
                assert_eq!(report.has_conflicts, Some(conflict), "{report:?}");
                let report = semantic(&db, &base, a, b);
                assert_eq!(report.has_conflicts, Some(conflict), "{report:?}");
            }

            // The base put files below the path, and one target did the same.
            branch("main", &fork, &|| {
                remove();
                put(&inside);
            });
            let (db, base) = index_git_tree_at_head(&repo, &["app.go"]);
            for (a, b, conflict) in [("inside", "b", false), ("b", "c", true)] {
                let report = plan(&db, &base, a, b, false);
                assert_eq!(report.has_conflicts, Some(conflict), "{report:?}");
                let report = semantic(&db, &base, a, b);
                assert_eq!(report.has_conflicts, Some(conflict), "{report:?}");
            }
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    /// Worktrees hold submodules that are checked out, with commits that are in no
    /// index yet and edits that are in no commit.
    #[cfg(feature = "parse")]
    #[test]
    fn uncommitted_submodule_commits_of_two_worktrees_are_compared() {
        let repo = scratch_path("submodule-worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("app.go"), two_functions(1, 6, 1)).unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join(".git/info/exclude"), ".devmap/\nlane-*/\nseed/\n").unwrap();
        // One submodule repository that every lane copies, with three commits.
        let seed = repo.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        run_git_ok(&seed, &["init", "-b", "main"]);
        let commits: Vec<String> = ["1", "2", "3"]
            .iter()
            .map(|n| {
                run_git_ok(&seed, &["commit", "--allow-empty", "-m", n]);
                run_git_ok(&seed, &["rev-parse", "HEAD"])
            })
            .collect();
        run_git_ok(&repo, &["add", "app.go"]);
        let entry = format!("160000,{},lib", commits[0]);
        run_git_ok(&repo, &["update-index", "--add", "--cacheinfo", &entry]);
        run_git_ok(&repo, &["commit", "-m", "fork point"]);
        let lane = |name: &str, commit: &str, dirty: bool| {
            let lane = repo.join(format!("lane-{name}"));
            let path = lane.to_str().unwrap().to_string();
            run_git_ok(&repo, &["worktree", "add", "--detach", &path]);
            let lib = lane.join("lib");
            let seed = seed.to_str().unwrap();
            run_git_ok(&repo, &["clone", "-q", seed, lib.to_str().unwrap()]);
            run_git_ok(&lib, &["checkout", "-q", commit]);
            if dirty {
                std::fs::write(lib.join("note.txt"), "note\n").unwrap();
            }
            path
        };
        let second = lane("second", &commits[1], false);
        let second_dirty = lane("second-dirty", &commits[1], true);
        let third = lane("third", &commits[2], false);
        let only_dirty = lane("only-dirty", &commits[0], true);
        let (db, base) = index_git_tree_at_head(&repo, &["app.go"]);
        let store = Store::open(&db).expect("open store");
        let conflicts = |a: &str, b: &str| {
            crate::stacked::query_semantic_conflicts(&repo, &store, a, b, Some(&base), 16)
                .expect("semantic conflicts")
                .has_conflicts
        };
        assert_eq!(conflicts(&second, &third), Some(true));
        assert_eq!(conflicts(&second_dirty, &third), Some(true));
        assert_eq!(conflicts(&second, &second_dirty), Some(false));
        assert_eq!(conflicts(&only_dirty, &third), Some(false));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A source file that becomes a submodule is deleted as source.
    #[cfg(feature = "parse")]
    #[test]
    fn a_source_file_replaced_by_a_submodule_still_conflicts_with_an_edit_of_it() {
        let replace = |repo: &Path| {
            std::fs::remove_file(repo.join("app.go")).unwrap();
            submodule_at("app.go", 'a')(repo);
        };
        let report = plan_after_base_moved_on(
            "source-to-submodule",
            &|_: &Path| {},
            &replace,
            &write_go("app.go", two_functions(1, 60, 1)),
            false,
            &[],
            false,
        );
        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert_eq!(report.conflict_matrix[0].relation, "same_csr_node");
    }

    /// The base gave a file without a source name one, so an edit of it is
    /// followed there like any other.
    #[cfg(feature = "parse")]
    #[test]
    fn a_file_the_base_renamed_to_source_is_followed() {
        let tool = |first: u32, last: u32| {
            move |repo: &Path| {
                std::fs::write(repo.join("tool"), two_functions(first, last, 1)).unwrap()
            }
        };
        let report = plan_from_fork_point(
            "renamed-to-source",
            &tool(1, 6),
            &|repo: &Path| std::fs::rename(repo.join("tool"), repo.join("tool.go")).unwrap(),
            &tool(10, 6),
            &tool(1, 60),
            false,
            &[],
            false,
        );
        assert_eq!(
            shared_symbols(&report),
            [("tool.go".to_string(), "alpha".to_string())]
        );
    }

    /// The base deleted the file already, so a pull request that repeats it
    /// changes nothing there.
    #[cfg(feature = "parse")]
    #[test]
    fn a_deletion_the_base_already_holds_conflicts_with_nobody() {
        let delete = |repo: &Path| std::fs::remove_file(repo.join("app.go")).unwrap();
        for merge_tree in [true, false] {
            assert_clean(&plan_after_base_moved_on(
                "deletion-in-base",
                &delete,
                &delete,
                &delete,
                false,
                &[],
                merge_tree,
            ));
        }

        // What it changes elsewhere still counts.
        let and_add = |body: &'static str| {
            move |repo: &Path| {
                delete(repo);
                std::fs::write(repo.join("new.go"), body).unwrap();
            }
        };
        let report = plan_after_base_moved_on(
            "deletion-in-base-and-more",
            &delete,
            &and_add("package app\n\nfunc one() int { return 1 }\n"),
            &and_add("package app\n\nfunc two() int { return 2 }\n"),
            false,
            &[],
            false,
        );
        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert_eq!(report.conflict_matrix[0].relation, "path_add_add_collision");
        assert_eq!(report.conflict_matrix[0].added_path_collisions, ["new.go"]);

        // An edit of the deleted file conflicts with the base, not with the pull
        // request that repeats the deletion, and is not clean without git.
        let edit = write_go("app.go", two_functions(1, 60, 1));
        let stale = plan_after_base_moved_on(
            "deletion-in-base-edited",
            &delete,
            &delete,
            &edit,
            false,
            &[],
            true,
        );
        assert_eq!(stale.status, "conflicts", "report={stale:?}");
        assert_eq!(stale.base_conflicts.len(), 1, "report={stale:?}");
        assert_eq!(stale.base_conflicts[0].target, "sibling");
        let no_git = plan_after_base_moved_on(
            "deletion-in-base-edited-no-git",
            &delete,
            &delete,
            &edit,
            false,
            &[],
            false,
        );
        assert!(!no_git.verified, "report={no_git:?}");
        assert!(no_git.conflict_matrix.is_empty(), "report={no_git:?}");
        assert_eq!(no_git.unverified_targets.len(), 1, "report={no_git:?}");
        assert_eq!(no_git.unverified_targets[0].target, "sibling");
    }

    /// The base only moved the file, so its deletion is a change.
    #[cfg(feature = "parse")]
    #[test]
    fn a_deletion_of_a_file_the_base_moved_is_a_change() {
        let report = plan_after_base_moved_on(
            "deletion-of-moved",
            &move_app("moved.go"),
            &|repo: &Path| std::fs::remove_file(repo.join("app.go")).unwrap(),
            &write_go("app.go", two_functions(1, 60, 1)),
            false,
            &[],
            false,
        );
        assert_eq!(
            shared_symbols(&report),
            [("moved.go".to_string(), "alpha".to_string())]
        );
    }

    /// Moves app.go to moved.go and gives it `source`.
    #[cfg(feature = "parse")]
    fn move_and_write(source: String) -> impl Fn(&Path) {
        move |repo: &Path| {
            std::fs::remove_file(repo.join("app.go")).unwrap();
            std::fs::write(repo.join("moved.go"), &source).unwrap();
        }
    }

    /// The base made the same move already: a pull request that repeats it
    /// changes no function of the file.
    #[cfg(feature = "parse")]
    #[test]
    fn a_move_the_base_already_holds_conflicts_with_nobody() {
        let edited = two_functions(1, 6, 7);
        for (base, repeated) in [
            (two_functions(1, 6, 1), two_functions(1, 6, 1)),
            // The move and an edit, both in the base.
            (edited.clone(), edited),
        ] {
            let base = move_and_write(base);
            let repeat = move_and_write(repeated);
            for merge_tree in [true, false] {
                assert_clean(&plan_after_base_moved_on(
                    "move-in-base-both",
                    &base,
                    &repeat,
                    &repeat,
                    false,
                    &[],
                    merge_tree,
                ));
                assert_clean(&plan_after_base_moved_on(
                    "move-in-base-old-name",
                    &base,
                    &repeat,
                    &write_go("app.go", two_functions(1, 60, 1)),
                    false,
                    &[],
                    merge_tree,
                ));
                assert_clean(&plan_after_base_moved_on(
                    "move-in-base-new-name",
                    &base,
                    &repeat,
                    &write_go("moved.go", two_functions(1, 60, 1)),
                    true,
                    &[],
                    merge_tree,
                ));
            }
        }
    }

    /// With the move out of the way, what a pull request edits in the moved file
    /// is compared function by function.
    #[cfg(feature = "parse")]
    #[test]
    fn an_edit_on_top_of_a_move_the_base_holds_is_compared_by_function() {
        let base = move_app("moved.go");
        let head = move_and_write(two_functions(10, 6, 1));
        let alpha = [("moved.go".to_string(), "alpha".to_string())];
        for (sibling, sibling_is_current, same) in [
            (
                &write_go("app.go", two_functions(1, 60, 1)) as Change<'_>,
                false,
                true,
            ),
            (&move_and_write(two_functions(1, 60, 1)), false, true),
            (&write_go("moved.go", two_functions(1, 60, 1)), true, true),
            (&write_go("app.go", two_functions(1, 6, 5)), false, false),
            (&move_and_write(two_functions(1, 6, 5)), false, false),
            (&write_go("moved.go", two_functions(1, 6, 5)), true, false),
        ] {
            for merge_tree in [true, false] {
                let report = plan_after_base_moved_on(
                    "edit-on-move",
                    &base,
                    &head,
                    sibling,
                    sibling_is_current,
                    &[],
                    merge_tree,
                );
                if same {
                    assert_eq!(shared_symbols(&report), alpha);
                } else {
                    assert_clean(&report);
                }
            }
        }
    }

    /// The sibling adds a file of its own at the path the base moved app.go to.
    #[cfg(feature = "parse")]
    #[test]
    fn a_file_added_where_the_base_moved_one_conflicts_with_an_edit_of_it() {
        let report = plan_after_base_moved_on(
            "added-at-moved-path",
            &move_app("moved.go"),
            &move_and_write(two_functions(10, 6, 1)),
            &write_go("moved.go", two_functions(1, 60, 1)),
            false,
            &[],
            false,
        );
        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert_eq!(report.conflict_matrix[0].relation, "same_csr_node");
    }

    /// A worktree has the move in its files only, untracked under the new name.
    #[cfg(feature = "parse")]
    #[test]
    fn an_uncommitted_move_the_base_holds_is_no_change_and_an_edit_of_it_is() {
        for (first, expected) in [(1, "clean"), (10, "conflicts")] {
            let repo = scratch_path("worktree-move");
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::write(repo.join("app.go"), two_functions(1, 6, 1)).unwrap();
            run_git_ok(&repo, &["init", "-b", "main"]);
            std::fs::write(repo.join(".git/info/exclude"), ".devmap/\nlane/\n").unwrap();
            run_git_ok(&repo, &["add", "-A"]);
            run_git_ok(&repo, &["commit", "-m", "fork point"]);
            let lane = repo.join("lane");
            run_git_ok(
                &repo,
                &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
            );
            move_and_write(two_functions(first, 6, 1))(&lane);
            run_git_ok(&repo, &["checkout", "-b", "sibling"]);
            std::fs::write(repo.join("app.go"), two_functions(1, 60, 1)).unwrap();
            run_git_ok(&repo, &["commit", "-am", "sibling"]);
            run_git_ok(&repo, &["checkout", "main"]);
            run_git_ok(&repo, &["mv", "app.go", "moved.go"]);
            run_git_ok(&repo, &["commit", "-m", "move"]);
            let (db_path, base_sha) = index_git_tree_at_head(&repo, &["moved.go"]);
            let report = plan_merge_queue(
                &repo,
                &Store::open(&db_path).expect("open store"),
                &[lane.to_str().unwrap().to_string(), "sibling".to_string()],
                &MergeQueuePlanOptions {
                    base_ref: Some(base_sha),
                    ..Default::default()
                },
            )
            .expect("plan_merge_queue");
            let _ = std::fs::remove_dir_all(&repo);
            assert_eq!(report.status, expected, "report={report:?}");
            assert!(report.verified, "report={report:?}");
        }
    }

    /// Two pull requests that each keep the deleted file under a name of their own
    /// do not repeat the deletion.
    #[cfg(feature = "parse")]
    #[test]
    fn two_moves_of_a_file_the_base_deleted_still_conflict() {
        let report = plan_after_base_moved_on(
            "moves-of-deleted",
            &|repo: &Path| std::fs::remove_file(repo.join("app.go")).unwrap(),
            &move_app("one.go"),
            &move_app("two.go"),
            false,
            &[],
            false,
        );
        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert_eq!(report.conflict_matrix[0].relation, "same_csr_node");
    }

    /// A fork point with app.go (alpha, beta, zeta), o.go and p.go, all with room
    /// for an edit.
    #[cfg(feature = "parse")]
    fn three_go_files(repo: &Path) {
        std::fs::write(
            repo.join("app.go"),
            go_functions(&[("alpha", 1), ("beta", 1), ("zeta", 1)]),
        )
        .unwrap();
        std::fs::write(repo.join("o.go"), go_functions(&[("omega", 1)])).unwrap();
        std::fs::write(repo.join("p.go"), go_functions(&[("psi", 1)])).unwrap();
    }

    #[cfg(feature = "parse")]
    fn go_functions(functions: &[(&str, u32)]) -> String {
        let mut source = "package app\n".to_string();
        for (name, value) in functions {
            source.push_str(&format!("\nfunc {name}() int {{\n\ta := {value}\n\tb := 2\n\tc := 3\n\td := 4\n\treturn a + b + c + d\n}}\n"));
        }
        source
    }

    /// Deletes app.go and writes these files instead.
    #[cfg(feature = "parse")]
    fn instead_of_app(
        files: &'static [(&'static str, &'static [(&'static str, u32)])],
    ) -> impl Fn(&Path) {
        move |repo: &Path| {
            std::fs::remove_file(repo.join("app.go")).unwrap();
            for (path, functions) in files {
                std::fs::write(repo.join(path), go_functions(functions)).unwrap();
            }
        }
    }

    /// A target that puts functions of a deleted file elsewhere does not only
    /// repeat the deletion. Merged, two of them declare the functions twice.
    #[cfg(feature = "parse")]
    #[test]
    fn functions_moved_out_of_a_file_the_base_deleted_still_conflict() {
        let delete = instead_of_app(&[]);
        let into_o = instead_of_app(&[("o.go", &[("omega", 1), ("alpha", 10)])]);
        let into_p = instead_of_app(&[("p.go", &[("psi", 1), ("alpha", 20)])]);
        let split = instead_of_app(&[
            ("x1.go", &[("alpha", 10)]),
            ("x2.go", &[("beta", 1)]),
            ("x3.go", &[("zeta", 1)]),
        ]);
        let other_split = instead_of_app(&[
            ("y1.go", &[("alpha", 20)]),
            ("y2.go", &[("beta", 1)]),
            ("y3.go", &[("zeta", 1)]),
        ]);
        let rewritten = |path: &'static str, line: &'static str| {
            move |repo: &Path| {
                std::fs::remove_file(repo.join("app.go")).unwrap();
                let body = format!("\t{line}\n").repeat(60);
                let source = format!("package app\n\nfunc alpha() int {{\n{body}\treturn 1\n}}\n");
                std::fs::write(repo.join(path), source).unwrap();
            }
        };
        let (one, two) = (
            rewritten("one.go", "print(1)"),
            rewritten("two.go", "println(2)"),
        );
        let whole = instead_of_app(&[("two.go", &[("alpha", 1), ("beta", 1), ("zeta", 2)])]);
        let text = instead_of_app(&[("app.txt", &[("alpha", 1), ("beta", 1), ("zeta", 2)])]);
        let prose = instead_of_app(&[("app.md", &[("alpha", 9), ("beta", 8), ("zeta", 7)])]);
        for (name, head, sibling) in [
            (
                "into other files",
                &into_o as Change<'_>,
                &into_p as Change<'_>,
            ),
            ("split", &split, &other_split),
            ("rewritten", &one, &two),
            ("into a file and as a file", &into_o, &whole),
            ("text", &text, &into_p),
            ("prose", &prose, &text),
        ] {
            for merge_tree in [true, false] {
                let report = plan_from_fork_point(
                    "moved-out",
                    &three_go_files,
                    &delete,
                    head,
                    sibling,
                    false,
                    &[],
                    merge_tree,
                );
                assert_eq!(report.has_conflicts, Some(true), "{name}: {report:?}");
                let pair = &report.conflict_matrix;
                assert_eq!(pair.len(), 1, "{name}: {report:?}");
                assert_eq!(pair[0].relation, "same_csr_node", "{name}: {report:?}");
            }
        }

        // The repeated deletion next to work that has nothing to do with it.
        let own = |path: &'static str, name: &'static str| {
            move |repo: &Path| {
                std::fs::remove_file(repo.join("app.go")).unwrap();
                std::fs::write(repo.join(path), go_functions(&[(name, 1)])).unwrap();
            }
        };
        assert_clean(&plan_from_fork_point(
            "deletion-and-own",
            &three_go_files,
            &delete,
            &own("x.go", "xi"),
            &own("y.go", "ypsilon"),
            false,
            &[],
            false,
        ));
    }

    /// The base moved app.go and left beta out, or split it. A target that holds
    /// the same moved file and has beta elsewhere changed beta.
    #[cfg(feature = "parse")]
    #[test]
    fn a_function_taken_elsewhere_on_top_of_a_held_move_still_conflicts() {
        const KEPT: &[(&str, u32)] = &[("alpha", 1), ("zeta", 1)];
        let base = instead_of_app(&[("moved.go", KEPT)]);
        let base_split = instead_of_app(&[("moved.go", KEPT), ("rest.go", &[("beta", 1)])]);
        let into_o = instead_of_app(&[("moved.go", KEPT), ("o.go", &[("omega", 1), ("beta", 10)])]);
        let into_p = instead_of_app(&[("moved.go", KEPT), ("p.go", &[("psi", 1), ("beta", 20)])]);
        let in_rest = instead_of_app(&[("moved.go", KEPT), ("rest.go", &[("beta", 10)])]);
        let edits_beta = |repo: &Path| {
            let source = go_functions(&[("alpha", 1), ("beta", 20), ("zeta", 1)]);
            std::fs::write(repo.join("app.go"), source).unwrap();
        };
        for (name, base, head, sibling) in [
            (
                "into other files",
                &base as Change<'_>,
                &into_o as Change<'_>,
                &into_p as Change<'_>,
            ),
            ("edited in the split", &base_split, &in_rest, &edits_beta),
        ] {
            for merge_tree in [true, false] {
                let report = plan_from_fork_point(
                    "held-move-and-more",
                    &three_go_files,
                    base,
                    head,
                    sibling,
                    false,
                    &[],
                    merge_tree,
                );
                assert_eq!(report.has_conflicts, Some(true), "{name}: {report:?}");
                assert_eq!(report.conflict_matrix.len(), 1, "{name}: {report:?}");
            }
        }
        // All of it held: nothing is changed.
        assert_clean(&plan_from_fork_point(
            "held-split",
            &three_go_files,
            &base_split,
            &base_split,
            &edits_beta,
            false,
            &[],
            false,
        ));
    }

    /// Git stores the path a link holds, not the file it leads to.
    #[cfg(all(feature = "parse", unix))]
    #[test]
    fn a_link_in_a_worktree_is_not_the_file_it_leads_to() {
        let repo = scratch_path("worktree-link");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("app.go"), two_functions(1, 6, 1)).unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        std::fs::write(
            repo.join(".git/info/exclude"),
            ".devmap/\nlane/\nsaved.go\n",
        )
        .unwrap();
        run_git_ok(&repo, &["add", "-A"]);
        run_git_ok(&repo, &["commit", "-m", "fork point"]);
        let lane = repo.join("lane");
        run_git_ok(
            &repo,
            &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
        );
        std::fs::rename(lane.join("app.go"), repo.join("saved.go")).unwrap();
        std::os::unix::fs::symlink(repo.join("saved.go"), lane.join("moved.go")).unwrap();
        run_git_ok(&repo, &["checkout", "-b", "sibling"]);
        std::fs::write(repo.join("app.go"), two_functions(1, 60, 1)).unwrap();
        run_git_ok(&repo, &["commit", "-am", "sibling"]);
        run_git_ok(&repo, &["checkout", "main"]);
        run_git_ok(&repo, &["mv", "app.go", "moved.go"]);
        run_git_ok(&repo, &["commit", "-m", "move"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["moved.go"]);
        let report = plan_merge_queue(
            &repo,
            &Store::open(&db_path).expect("open store"),
            &[lane.to_str().unwrap().to_string(), "sibling".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                include_merge_tree: false,
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&repo);
        assert_eq!(report.has_conflicts, Some(true), "report={report:?}");
    }

    /// Deletes `deleted` and writes `path`.
    #[cfg(feature = "parse")]
    fn instead_of(
        deleted: &'static str,
        path: &'static str,
        source: impl Into<String>,
    ) -> impl Fn(&Path) {
        let source = source.into();
        move |repo: &Path| {
            std::fs::remove_file(repo.join(deleted)).unwrap();
            if !path.is_empty() {
                std::fs::write(repo.join(path), &source).unwrap();
            }
        }
    }

    /// A Terraform block, a Ruby module and a TypeScript namespace are declared by
    /// the file, unlike the package it says it belongs to.
    #[cfg(feature = "parse")]
    #[test]
    fn a_module_taken_out_of_a_file_the_base_deleted_still_conflicts() {
        for (deleted, head_path, sibling_path, source) in [
            (
                "app.tf",
                "h.tf",
                "g.tf",
                "resource \"x\" \"alpha\" {\n  size = 1\n}\n",
            ),
            (
                "app.tf",
                "h.tf",
                "g.tf",
                "module \"alpha\" {\n  source = \"./n\"\n  size = 1\n}\n",
            ),
            ("app.rb", "h.rb", "g.rb", "module Alpha\n  SIZE = 1\nend\n"),
            (
                "app.ts",
                "h.ts",
                "g.ts",
                "namespace Alpha {\n  export const size = 1;\n}\n",
            ),
        ] {
            let before = |repo: &Path| std::fs::write(repo.join(deleted), source).unwrap();
            for merge_tree in [true, false] {
                let report = plan_from_fork_point(
                    "module-moved",
                    &before,
                    &instead_of(deleted, "", ""),
                    &instead_of(deleted, head_path, source.replace('1', &"2".repeat(200))),
                    &instead_of(deleted, sibling_path, source.replace('1', &"3".repeat(200))),
                    false,
                    &[],
                    merge_tree,
                );
                assert_eq!(report.has_conflicts, Some(true), "{deleted}: {report:?}");
                assert_eq!(report.conflict_matrix[0].relation, "same_csr_node");
            }
        }

        let class = |name: &str| {
            let fields = format!("    int {name}Count;\n").repeat(20);
            format!("namespace App.Core {{\n  class {name} {{\n{fields}  }}\n}}\n")
        };
        assert_clean(&plan_from_fork_point(
            "same-namespace",
            &|repo: &Path| std::fs::write(repo.join("app.cs"), class("Old")).unwrap(),
            &instead_of("app.cs", "", ""),
            &instead_of("app.cs", "h.cs", class("Head")),
            &instead_of("app.cs", "g.cs", class("Sibling")),
            false,
            &[],
            false,
        ));
    }

    /// Two targets that repeat a deletion, or a move, of the base and declare one
    /// new name in different files declare it twice once both are merged.
    #[cfg(feature = "parse")]
    #[test]
    fn one_new_name_next_to_a_repeated_deletion_or_move_conflicts() {
        const ALL: &[(&str, u32)] = &[("alpha", 1), ("beta", 1), ("zeta", 1)];
        for (name, base) in [
            ("deletion", &instead_of_app(&[]) as Change<'_>),
            ("move", &instead_of_app(&[("moved.go", ALL)])),
        ] {
            let with = |path: &'static str, new_name: &'static str, value: u32| {
                move |repo: &Path| {
                    base(repo);
                    let own = std::fs::read_to_string(repo.join(path)).unwrap();
                    let added = go_functions(&[(new_name, value)]).replace("package app\n", "");
                    std::fs::write(repo.join(path), own + &added).unwrap();
                }
            };
            for merge_tree in [true, false] {
                let plan = |sibling: Change<'_>| {
                    plan_from_fork_point(
                        "one-new-name",
                        &three_go_files,
                        base,
                        &with("o.go", "alpha2", 10),
                        sibling,
                        false,
                        &[],
                        merge_tree,
                    )
                };
                let report = plan(&with("p.go", "alpha2", 20));
                assert_eq!(report.has_conflicts, Some(true), "{name}: {report:?}");
                let edge = &report.conflict_matrix[0];
                assert_eq!(edge.relation, "same_csr_node", "{name}: {report:?}");
                assert_eq!(edge.direct_symbols.len(), 1, "{name}: {report:?}");
                assert_eq!(edge.direct_symbols[0].qualified_name, "alpha2");
                assert_clean(&plan(&with("p.go", "other", 20)));
                // Only one of them repeats the change of the base.
                let drops_it = |repo: &Path| {
                    instead_of_app(&[("p.go", &[("alpha2", 20)])])(repo);
                };
                let report = plan(&drops_it);
                assert_eq!(report.has_conflicts, Some(true), "{name}: {report:?}");
            }
        }
    }

    /// A file that the base and both targets added alike is in the base. Nobody
    /// changes it, whatever it declares or calls.
    #[cfg(feature = "parse")]
    #[test]
    fn a_file_the_base_added_alike_conflicts_with_nobody() {
        let source = "package app\n\nfunc gamma() int {\n\treturn alpha()\n}\n";
        let add = write_go("new.go", source.to_string());
        let add_and_edit = |repo: &Path| {
            add(repo);
            write_go("app.go", two_functions(10, 6, 1))(repo);
        };
        for merge_tree in [true, false] {
            let plan = |sibling: Change<'_>| {
                plan_after_base_moved_on("held-file", &add, &add, sibling, false, &[], merge_tree)
            };
            assert_clean(&plan(&add));
            assert_clean(&plan(&add_and_edit));
            let other = write_go("new.go", source.replace("alpha", "beta"));
            let report = plan_after_base_moved_on(
                "changed-held-file",
                &add,
                &other,
                &write_go("new.go", source.replace("alpha", "alpha() + beta")),
                false,
                &[],
                merge_tree,
            );
            assert_eq!(report.has_conflicts, Some(true), "{report:?}");
        }
    }

    /// The base renamed `app.go` to a name that is no source, so the index has no
    /// symbols of it. Its functions are compared all the same.
    #[cfg(feature = "parse")]
    #[test]
    fn a_source_file_the_base_moved_out_of_the_index_is_still_compared() {
        fn write(path: &'static str, source: String) -> impl Fn(&Path) {
            move |repo: &Path| {
                std::fs::remove_file(repo.join("app.go")).unwrap();
                std::fs::write(repo.join(path), &source).unwrap();
            }
        }
        for path in ["app.txt", "app.go.orig", "app.md", "vendor.min.js"] {
            let base = write(path, two_functions(1, 6, 1));
            let plan = |head: Change<'_>, sibling: Change<'_>| {
                plan_after_base_moved_on("moved-out", &base, head, sibling, false, &[], false)
            };
            let moved = write(path, two_functions(10, 6, 1));
            for sibling in [
                &write(path, two_functions(20, 6, 1)) as Change<'_>,
                &write_go("app.go", two_functions(20, 6, 1)),
            ] {
                let report = plan(&moved, sibling);
                assert_eq!(report.has_conflicts, Some(true), "{path}: {report:?}");
            }
            assert_clean(&plan(&moved, &write(path, two_functions(1, 6, 9))));
            assert_clean(&plan(&base, &moved));
            // One of them took a function out of it again.
            let taken = |repo: &Path| {
                base(repo);
                std::fs::write(repo.join("own.go"), two_functions(30, 6, 1)).unwrap();
            };
            let report = plan(&taken, &write_go("app.go", two_functions(20, 6, 1)));
            assert_eq!(report.has_conflicts, Some(true), "{path}: {report:?}");
        }
    }

    /// Two deleted files with one content, of which the base renamed one to source.
    /// That the other has the exact copy does not say which is which.
    #[cfg(feature = "parse")]
    #[test]
    fn a_twin_of_a_renamed_file_can_have_become_source() {
        const TOOLS: [&str; 2] = ["tool_a", "tool_b"];
        let before = |repo: &Path| {
            for tool in TOOLS {
                std::fs::write(repo.join(tool), two_functions(1, 6, 1)).unwrap();
            }
        };
        let base = |repo: &Path| {
            for tool in TOOLS {
                std::fs::remove_file(repo.join(tool)).unwrap();
            }
            std::fs::write(repo.join("tool_a.txt"), two_functions(1, 6, 1)).unwrap();
            std::fs::write(repo.join("tool_b.go"), two_functions(1, 6, 9)).unwrap();
        };
        let edit = |alpha: u32| {
            move |repo: &Path| {
                for tool in TOOLS {
                    std::fs::write(repo.join(tool), two_functions(alpha, 6, 1)).unwrap();
                }
            }
        };
        let report = plan_from_fork_point(
            "twin-blobs",
            &before,
            &base,
            &edit(10),
            &edit(20),
            false,
            &[],
            false,
        );
        assert_ne!(
            (report.status.as_str(), report.verified),
            ("clean", true),
            "{report:?}"
        );
    }

    /// One commit of a submodule in both targets does not hide that both declare the
    /// same new function.
    #[cfg(feature = "parse")]
    #[test]
    fn one_new_name_next_to_one_submodule_commit_conflicts() {
        let bump_and_add = |path: &'static str, name: &'static str, value: u32| {
            move |repo: &Path| {
                submodule_at("three.js", 'b')(repo);
                std::fs::write(repo.join(path), go_functions(&[(name, value)])).unwrap();
            }
        };
        let plan = |sibling: Change<'_>| {
            plan_from_fork_point(
                "submodule-new-name",
                &submodule_at("three.js", 'a'),
                &|_: &Path| {},
                &bump_and_add("o.go", "twin", 1),
                sibling,
                false,
                &[],
                true,
            )
        };
        let report = plan(&bump_and_add("p.go", "twin", 2));
        assert_eq!(report.has_conflicts, Some(true), "{report:?}");
        assert_clean(&plan(&bump_and_add("p.go", "other", 2)));
    }

    /// The base moved a submodule, and a target put a file where it went.
    #[cfg(feature = "parse")]
    #[test]
    fn a_moved_submodule_is_no_moved_file() {
        let remove = |repo: &Path| {
            std::fs::remove_dir_all(repo.join("old.js")).unwrap();
            run_git_ok(repo, &["rm", "-q", "--cached", "old.js"]);
        };
        let base = |repo: &Path| {
            remove(repo);
            submodule_at("new.js", 'a')(repo);
        };
        let file = |repo: &Path| {
            remove(repo);
            std::fs::write(repo.join("new.js"), "export const a = 1;\n").unwrap();
        };
        let bump = |repo: &Path| {
            remove(repo);
            submodule_at("new.js", 'b')(repo);
        };
        let report = plan_from_fork_point(
            "moved-submodule",
            &submodule_at("old.js", 'a'),
            &base,
            &file,
            &bump,
            false,
            &[],
            false,
        );
        assert_eq!(report.has_conflicts, Some(true), "{report:?}");
    }

    /// A function can go to a file of any name, so one that is too large to read
    /// leaves open whether a repeated deletion is all there is. A picture does not.
    #[cfg(feature = "parse")]
    #[test]
    fn a_file_that_cannot_be_read_leaves_a_repeated_deletion_open() {
        let delete = instead_of_app(&[]);
        let into = |path: &'static str, filler: &'static str, size: usize| {
            move |repo: &Path| {
                instead_of_app(&[])(repo);
                let kept = go_functions(&[("alpha", size as u32)]);
                std::fs::write(repo.join(path), kept + &filler.repeat(size)).unwrap();
            }
        };
        for merge_tree in [true, false] {
            let plan = |head: Change<'_>, sibling: Change<'_>| {
                plan_from_fork_point(
                    "unreadable",
                    &three_go_files,
                    &delete,
                    head,
                    sibling,
                    false,
                    &[],
                    merge_tree,
                )
            };
            let report = plan(
                &into("o.txt", "// filler\n", 300_000),
                &into("p.txt", "// filler\n", 300_001),
            );
            assert!(!report.verified, "{report:?}");
            assert_eq!(report.unverified_targets.len(), 2, "{report:?}");
            assert!(
                report.unverified_targets[0].reason.contains("app.go"),
                "{report:?}"
            );
            assert_clean(&plan(&into("o.png", "\0", 9), &into("p.png", "\0", 8)));
        }
    }

    #[cfg(feature = "parse")]
    fn utf_16(text: &str) -> Vec<u8> {
        let units = std::iter::once(0xfeff).chain(text.encode_utf16());
        units.flat_map(u16::to_le_bytes).collect()
    }

    /// The base deletes `deleted`, and both targets delete it and write a file of
    /// their own.
    #[cfg(feature = "parse")]
    fn plan_next_to_a_deletion(
        deleted: (&'static str, &[u8]),
        existing: &[(&'static str, &[u8])],
        head: (&'static str, &[u8]),
        sibling: (&'static str, &[u8]),
        merge_tree: bool,
    ) -> MergeQueuePlanReport {
        let instead = |(path, bytes): (&'static str, &[u8])| {
            let bytes = bytes.to_vec();
            move |repo: &Path| {
                std::fs::remove_file(repo.join(deleted.0)).unwrap();
                if !path.is_empty() {
                    std::fs::write(repo.join(path), &bytes).unwrap();
                }
            }
        };
        plan_from_fork_point(
            "unread-files",
            &|repo: &Path| {
                for (path, bytes) in existing.iter().chain([&deleted]) {
                    std::fs::write(repo.join(path), bytes).unwrap();
                }
            },
            &instead(("", &[])),
            &instead(head),
            &instead(sibling),
            false,
            &[],
            merge_tree,
        )
    }

    /// A function can go to a source file that nobody could read or parse. That is
    /// no file that declares nothing.
    #[cfg(feature = "parse")]
    #[test]
    fn a_function_kept_in_source_that_was_not_read_leaves_the_target_unverified() {
        const LARGE: usize = 1 << 20;
        let cs = |body: &str| format!("class Alpha {{\n  int Size() {{ return {body}; }}\n}}\n");
        let sql = |body: &str| format!("CREATE TABLE alpha (\n  id INT,\n  {body} INT\n);\n");
        let py = |body: &str| format!("def alpha():\n    return {body}\n");
        let go = |body: &str| format!("package app\n\nfunc alpha() int {{\n\treturn {body}\n}}\n");
        let ones = "1".repeat(300);
        let twos = "2".repeat(300);
        let fill = |line: &str| {
            let line = format!("{}{}\n", line.trim_end(), " filler".repeat(500));
            line.repeat(LARGE / line.len() + 1)
        };
        let check = |name: &str, report: MergeQueuePlanReport| {
            assert!(!report.verified, "{name}: {report:?}");
            assert_eq!(report.unverified_targets.len(), 2, "{name}: {report:?}");
        };
        for merge_tree in [true, false] {
            for (name, deleted, source, comment, head, sibling) in [
                (
                    "C#",
                    "old.cs",
                    &cs as &dyn Fn(&str) -> String,
                    "// filler\n",
                    "h.cs",
                    "s.cs",
                ),
                ("SQL", "old.sql", &sql, "-- filler\n", "h.sql", "s.sql"),
                ("Python", "old.py", &py, "# filler\n", "h.py", "s.py"),
                ("Go", "old.go", &go, "// filler\n", "h.go", "s.go"),
            ] {
                let old = source("b0");
                let (ours, theirs) = (source(&format!("b{ones}")), source(&format!("b{twos}")));
                let (wide_a, wide_b) = (utf_16(&ours), utf_16(&theirs));
                let plan = |existing: &[(&'static str, &[u8])], a: &[u8], b: &[u8]| {
                    let deleted = (deleted, old.as_bytes());
                    plan_next_to_a_deletion(deleted, existing, (head, a), (sibling, b), merge_tree)
                };
                check(name, plan(&[], &wide_a, &wide_b));
                let filler = fill(comment);
                let large = |source: &str| format!("{source}{filler}").into_bytes();
                check(name, plan(&[], &large(&ours), &large(&theirs)));
                if !merge_tree || !matches!(name, "C#" | "Go") {
                    continue;
                }
                // A file that is there already passes the limit by the function.
                let just_below = &filler[..LARGE - 100];
                let existing = [
                    (head, just_below.as_bytes()),
                    (sibling, just_below.as_bytes()),
                ];
                let grown = |source: &str| format!("{just_below}\n{source}").into_bytes();
                check(name, plan(&existing, &grown(&ours), &grown(&theirs)));
            }

            // What was deleted can be what nobody could read.
            let old = utf_16(&cs("0"));
            let (a, b) = (cs(&ones), cs(&twos));
            let deleted = ("old.cs", old.as_slice());
            let (head, sibling) = (("h.cs", a.as_bytes()), ("s.cs", b.as_bytes()));
            let report = plan_next_to_a_deletion(deleted, &[], head, sibling, merge_tree);
            assert_ne!(report.status, "clean", "{report:?}");
            // Code around an error can be lost.
            let old = go("0");
            let deleted = ("old.go", old.as_bytes());
            let broken = [&ones, &twos].map(|body| format!("func (((\n{}", go(body)));
            let (head, sibling) = (
                ("h.go", broken[0].as_bytes()),
                ("s.go", broken[1].as_bytes()),
            );
            let report = plan_next_to_a_deletion(deleted, &[], head, sibling, merge_tree);
            assert_ne!(report.status, "clean", "{report:?}");
        }
    }

    /// Pictures and data declare nothing, however large they are.
    #[cfg(feature = "parse")]
    #[test]
    fn pictures_and_large_data_next_to_a_repeated_deletion_stay_verified() {
        let old = "package app\n\nfunc alpha() int {\n\treturn 1\n}\n";
        let rows = "1,2,3\n".repeat(400_000);
        let json = format!("[{}0]", "1,".repeat(1_200_000));
        for (head, sibling) in [
            (
                ("h.png", b"\x89PNG\0\0one".as_slice()),
                ("s.png", b"\x89PNG\0\0two".as_slice()),
            ),
            (("h.csv", rows.as_bytes()), ("s.csv", &rows.as_bytes()[6..])),
            (("h.json", json.as_bytes()), ("s.json", b"[1]".as_slice())),
            (
                ("h.md", b"# About alpha\n".as_slice()),
                ("s.md", b"alpha is gone\n".as_slice()),
            ),
        ] {
            for merge_tree in [true, false] {
                let deleted = ("old.go", old.as_bytes());
                let report = plan_next_to_a_deletion(deleted, &[], head, sibling, merge_tree);
                assert_eq!(report.status, "clean", "{}: {report:?}", head.0);
                assert!(report.verified, "{}: {report:?}", head.0);
            }
        }
        // Two edits of source that is no UTF-8 are no edits of data.
        let report = plan_from_fork_point(
            "utf-16-edits",
            &|repo: &Path| std::fs::write(repo.join("a.cs"), utf_16("class A { }\n")).unwrap(),
            &|_: &Path| {},
            &|repo: &Path| std::fs::write(repo.join("a.cs"), utf_16("class B { }\n")).unwrap(),
            &|repo: &Path| std::fs::write(repo.join("a.cs"), utf_16("class C { }\n")).unwrap(),
            false,
            &[],
            false,
        );
        assert!(!report.verified, "{report:?}");
        // Source that nobody could read costs nothing where nothing was deleted.
        let wide = utf_16("class Alpha { }\n");
        assert_clean(&plan_after_base_moved_on(
            "unread-alone",
            &|_: &Path| {},
            &|repo: &Path| std::fs::write(repo.join("h.cs"), &wide).unwrap(),
            &write_go("app.go", two_functions(10, 6, 1)),
            false,
            &[],
            true,
        ));
    }

    /// A link is read as the path in it, and an attribute makes git call source
    /// binary. Neither says that nothing was declared or changed.
    #[cfg(all(feature = "parse", unix))]
    #[test]
    fn links_and_source_that_git_calls_binary_are_not_empty() {
        let link = |path: &'static str, to: &'static str| {
            move |repo: &Path| {
                std::fs::remove_file(repo.join("app.go")).unwrap();
                std::os::unix::fs::symlink(to, repo.join(path)).unwrap();
            }
        };
        let report = plan_after_base_moved_on(
            "link",
            &|repo: &Path| std::fs::remove_file(repo.join("app.go")).unwrap(),
            &link("h.py", "a.txt"),
            &link("s.py", "b.txt"),
            false,
            &[],
            true,
        );
        assert_eq!(report.unverified_targets.len(), 2, "{report:?}");

        let report = plan_from_fork_point(
            "binary-attribute",
            &|repo: &Path| std::fs::write(repo.join(".gitattributes"), "*.go -diff\n").unwrap(),
            &|_: &Path| {},
            &write_go("app.go", two_functions(10, 6, 1)),
            &write_go("app.go", two_functions(1, 60, 1)),
            false,
            &[],
            false,
        );
        assert_eq!(report.has_conflicts, Some(true), "{report:?}");
    }

    /// Every kind of source has files that declare nothing, or that are not parsed
    /// in full. They are read all the same, so only a name in question counts.
    #[cfg(feature = "parse")]
    #[test]
    fn ordinary_files_next_to_a_repeated_change_stay_verified() {
        type Write<'a> = &'a dyn Fn(&Path, &str, &str);
        let write: Write = &|repo, path, text| std::fs::write(repo.join(path), text).unwrap();
        let go =
            |name: &str, n: u8| format!("package app\n\nfunc {name}() int {{\n\treturn {n}\n}}\n");
        let files = [
            ("alter.sql", "ALTER TABLE t ADD COLUMN c1 INT;\n"),
            ("insert.sql", "INSERT INTO t (id) VALUES (1);\n"),
            ("x.h", "#define LIMIT 1\nint size_of(int a);\n"),
            ("page.php", "<ul>\n<?php foreach ($rows as $r): ?>\n<li>1</li>\n<?php endforeach; ?>\n</ul>\n"),
            ("note.py", "# version 1\n"),
            ("note.js", "// version 1\n"),
            ("conf.mjs", "export default { level: 1 };\n"),
            ("conf.lua", "local M = {}\nM.level = 1\nreturn M\n"),
            ("run.R", "x <- c(1, 2)\nsize <- function(a) {\n  a + 1\n}\n"),
            ("a.html", "<!doctype html>\n<html><body>\n<p>1</p>\n</body></html>\n"),
            ("mod.c", "static int __init start(void)\n{\n\treturn 1;\n}\nmodule_init(start);\n"),
            ("w.cpp", "class API_EXPORT Widget : public QObject {\n  Q_OBJECT\npublic:\n  int size() { return 1; }\n};\n"),
            (
                "n.ipynb",
                "{\"cells\": [{\"cell_type\": \"code\", \"source\": [\"x = 1\\n\"]}], \"nbformat\": 4}\n",
            ),
            ("c.vue", "<template>\n  <p>1</p>\n</template>\n"),
        ];
        let mut failures = Vec::new();
        for (path, text) in files {
            // The index of these tests holds only Go. A change of a symbol that is not
            // in it is open anyway, so a file that has symbols is added.
            let is_edited = !matches!(path, "run.R" | "mod.c" | "w.cpp" | "n.ipynb");
            let twin = format!("twin_{path}");
            let mut theirs = text.replace('1', "3");
            for (name, other) in [("size", "count"), ("start", "stop"), ("Widget", "Gadget")] {
                theirs = theirs.replace(name, other);
            }
            for (shared, is_deleted) in [("old.go", true), ("parent.go", false)] {
                for both in [false, true] {
                    let share = |repo: &Path| match is_deleted {
                        true => std::fs::remove_file(repo.join(shared)).unwrap(),
                        false => write(repo, shared, &go("parent", 1)),
                    };
                    let report = plan_from_fork_point(
                        "ordinary",
                        &|repo: &Path| {
                            for (path, name) in [("o.go", "other"), ("p.go", "plain")] {
                                write(repo, path, &go(name, 1));
                            }
                            if is_edited {
                                write(repo, path, text);
                                write(repo, &twin, text);
                            }
                            if is_deleted {
                                write(repo, shared, &go("parent", 1));
                            }
                        },
                        &share,
                        &|repo: &Path| {
                            share(repo);
                            write(repo, path, &text.replace('1', "2"));
                            write(repo, "o.go", &go("other", 2));
                        },
                        &|repo: &Path| {
                            share(repo);
                            write(repo, "p.go", &go("plain", 2));
                            if both {
                                write(repo, &twin, &theirs);
                            }
                        },
                        false,
                        &[],
                        true,
                    );
                    if report.status != "clean" || !report.verified {
                        let why = &report.unverified_targets;
                        failures.push(format!("{path} {shared} {both}: {} {why:?}", report.status));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// An edit of a text that is too large to parse, or of a notebook without code,
    /// is open to nobody: git compares its lines.
    #[cfg(feature = "parse")]
    #[test]
    fn edits_of_a_text_that_is_not_parsed_stay_verified() {
        let pad = "// filler\n".repeat(20);
        let large = format!(
            "class A {{ }}\n// 1\n{pad}// 2\n{}",
            "// filler\n".repeat(120_000)
        );
        let cell = |n: u8| format!("{{\"cell_type\": \"markdown\", \"source\": [\"v {n}\"]}}");
        let book = format!(
            "{{\"cells\": [{},\n{}{}], \"nbformat\": 4}}\n",
            cell(1),
            "\n".repeat(20),
            cell(2)
        );
        for (path, text) in [("big.cs", &large), ("n.ipynb", &book)] {
            let edit = |from: &'static str, to: &'static str| {
                let text = text.replacen(from, to, 1);
                move |repo: &Path| std::fs::write(repo.join(path), &text).unwrap()
            };
            let (first, last) = match path {
                "big.cs" => (edit("// 1", "// 3"), edit("// 2", "// 4")),
                _ => (edit("v 1", "v 3"), edit("v 2", "v 4")),
            };
            for merge_tree in [true, false] {
                assert_clean(&plan_from_fork_point(
                    "unparsed-edits",
                    &|repo: &Path| std::fs::write(repo.join(path), text).unwrap(),
                    &|_: &Path| {},
                    &first,
                    &last,
                    false,
                    &[],
                    merge_tree,
                ));
            }
        }
    }

    /// A file that is not parsed in full and holds a name in question can declare it.
    #[cfg(feature = "parse")]
    #[test]
    fn a_name_in_a_file_that_was_parsed_in_part_leaves_the_target_unverified() {
        let go =
            |name: &str, n: u8| format!("package app\n\nfunc {name}() int {{\n\treturn {n}\n}}\n");
        let broken = |name: &str| format!("func (((\n{}", go(name, 2));
        // The name of the deleted file, which only one of them may have kept.
        // It is known from the pattern of its line when that file is too large to parse.
        let old = |lines: usize| format!("{}{}", go("alpha", 1), "// padding\n".repeat(lines));
        for (name, unverified, lines) in [
            ("alpha", 1, 40),
            ("alpha", 1, 100_000),
            ("alphabet", 0, 40),
            ("alphabet", 0, 100_000),
        ] {
            let old = old(lines);
            let report = plan_next_to_a_deletion(
                ("old.go", old.as_bytes()),
                &[],
                ("h.go", broken(name).as_bytes()),
                ("s.go", go("beta", 1).as_bytes()),
                true,
            );
            assert_eq!(report.unverified_targets.len(), unverified, "{report:?}");
        }
        // The new name of the other target, next to a file both add.
        for (name, unverified) in [("beta", 1), ("gamma", 0)] {
            let write = |repo: &Path, path: &str, text: &str| {
                std::fs::write(repo.join("parent.go"), go("parent", 1)).unwrap();
                std::fs::write(repo.join(path), text).unwrap();
            };
            let report = plan_from_fork_point(
                "part-of-an-addition",
                &|_: &Path| {},
                &|repo: &Path| write(repo, "parent.go", &go("parent", 1)),
                &|repo: &Path| write(repo, "h.go", &broken(name)),
                &|repo: &Path| write(repo, "s.go", &go("beta", 1)),
                false,
                &[],
                true,
            );
            assert_eq!(report.unverified_targets.len(), unverified, "{report:?}");
        }
    }

    /// A deleted file that nobody could read says nothing about what was written
    /// next to it.
    #[cfg(feature = "parse")]
    #[test]
    fn a_deleted_file_that_was_not_read_is_no_gap_by_itself() {
        let wide = utf_16("class Alpha { }\n");
        let cs = |name: &str| format!("class {name} {{\n  int Size() {{ return 1; }}\n}}\n");
        let (ours, theirs, other) = (cs("Beta"), cs("Gamma"), utf_16(&cs("Alpha")));
        for (head, unverified) in [(ours.as_bytes(), 0), (other.as_slice(), 1)] {
            let report = plan_next_to_a_deletion(
                ("old.cs", &wide),
                &[],
                ("h.cs", head),
                ("s.cs", theirs.as_bytes()),
                true,
            );
            assert_eq!(report.unverified_targets.len(), unverified, "{report:?}");
        }
    }

    #[cfg(feature = "parse")]
    #[test]
    fn stale_branch_conflicting_with_base_costs_a_clean_sibling_no_batch() {
        let repo = scratch_path("stale-vs-healthy-sibling");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("README.md"), "status = initial\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "initial"]);
        let old_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // Advance main on README.md.
        std::fs::write(repo.join("README.md"), "status = main\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "main advances README"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        // Stale PR branched from old_sha conflicts with main on README.md.
        run_git_ok(&repo, &["checkout", "-b", "stale-pr", &old_sha]);
        std::fs::write(repo.join("README.md"), "status = stale\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "stale edits README"]);

        // Healthy PR branched from current main touches an unrelated file.
        run_git_ok(&repo, &["checkout", "-b", "healthy-pr", &base_sha]);
        std::fs::write(repo.join("NOTES.md"), "clean change\n").unwrap();
        run_git_ok(&repo, &["add", "NOTES.md"]);
        run_git_ok(&repo, &["commit", "-m", "healthy adds NOTES.md"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let store = Store::open(&db_path).expect("open store");
        let report = plan_merge_queue(
            &repo,
            &store,
            &["stale-pr".to_string(), "healthy-pr".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert!(report.verified, "report={report:?}");
        assert_eq!(report.has_conflicts, Some(true));
        assert_eq!(report.base_conflicts.len(), 1);
        assert_eq!(report.base_conflicts[0].target, "stale-pr");
        // healthy-pr holds main's README, so the pair does conflict. A caller that
        // blocks on pairs has to see it whether or not stale-pr merges into main.
        assert_eq!(report.conflict_matrix.len(), 1, "report={report:?}");
        assert!(report.conflict_matrix[0].git_merge_tree_conflict);
        assert_eq!(report.conflict_matrix[0].merge_tree_paths, ["README.md"]);

        let healthy = report
            .targets
            .iter()
            .find(|t| t.target == "healthy-pr")
            .expect("healthy-pr in targets");
        assert_eq!(healthy.conflict_degree, 1, "healthy={healthy:?}");
        assert!(!healthy.conflicts_with_base);
        assert_eq!(healthy.batch_index, 0);

        let stale = report
            .targets
            .iter()
            .find(|t| t.target == "stale-pr")
            .expect("stale-pr in targets");
        assert!(stale.conflicts_with_base);

        assert_eq!(report.compatible_batches.len(), 1);
        assert_eq!(
            report.compatible_batches[0].targets,
            vec!["healthy-pr".to_string()]
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn dirty_worktree_conflicting_with_base_reports_base_conflict_and_preserves_git_state() {
        let repo = scratch_path("dirty-wt-base-conflict-readonly");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("Cargo.toml"), "version = \"0.1.0\"\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "initial"]);
        let old_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);

        // Advance main on Cargo.toml.
        std::fs::write(repo.join("Cargo.toml"), "version = \"0.2.0\"\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "main bumps version"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        // Create a linked worktree checked out at old_sha with dirty Cargo.toml + untracked file.
        let wt_dir = scratch_path("dirty-wt-base-conflict-wt");
        let _ = std::fs::remove_dir_all(&wt_dir);
        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt_dir.to_str().unwrap(),
                &old_sha,
            ],
        );
        std::fs::write(wt_dir.join("Cargo.toml"), "version = \"0.9.0\"\n").unwrap();
        std::fs::write(wt_dir.join("UNTRACKED.md"), "untracked note\n").unwrap();

        let objects_dir = repo.join(".git").join("objects");
        let wt_git_dir = PathBuf::from(run_git_ok(&wt_dir, &["rev-parse", "--git-dir"]));
        let wt_index_path = if wt_git_dir.is_absolute() {
            wt_git_dir.join("index")
        } else {
            wt_dir.join(&wt_git_dir).join("index")
        };

        let before_loose = count_loose_objects(&objects_dir);
        let before_fsck = run_git_ok(&repo, &["fsck", "--dangling", "--no-progress"]);
        let before_wt_index = std::fs::read(&wt_index_path).expect("read worktree index before");

        let store = Store::open(&db_path).expect("open store");
        let wt_str = wt_dir.to_string_lossy().into_owned();
        let report = plan_merge_queue(
            &repo,
            &store,
            std::slice::from_ref(&wt_str),
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");

        let after_loose = count_loose_objects(&objects_dir);
        let after_fsck = run_git_ok(&repo, &["fsck", "--dangling", "--no-progress"]);
        let after_wt_index = std::fs::read(&wt_index_path).expect("read worktree index after");

        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert!(report.verified, "report={report:?}");
        assert_eq!(report.has_conflicts, Some(true));
        assert_eq!(report.base_conflicts.len(), 1);
        assert_eq!(report.base_conflicts[0].target, wt_str);
        assert!(
            report.base_conflicts[0]
                .paths
                .contains(&"Cargo.toml".to_string()),
            "expected Cargo.toml in base_conflicts: {:?}",
            report.base_conflicts
        );
        assert!(report.compatible_batches.is_empty());
        assert_eq!(
            after_loose, before_loose,
            "worktree snapshot + merge-tree must add zero loose objects to .git/objects"
        );
        assert_eq!(
            after_fsck, before_fsck,
            "worktree snapshot + merge-tree must leave git fsck --dangling unchanged"
        );
        assert_eq!(
            after_wt_index, before_wt_index,
            "worktree snapshot must never mutate the worktree's .git/index"
        );
    }

    #[cfg(all(feature = "parse", unix))]
    #[test]
    fn worktree_snapshot_failure_and_budget_timeout_fail_closed() {
        use std::os::unix::fs::PermissionsExt;

        let repo = scratch_path("wt-snapshot-fail-closed");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        let wt_dir = scratch_path("wt-snapshot-fail-wt");
        let _ = std::fs::remove_dir_all(&wt_dir);
        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt_dir.to_str().unwrap(),
                &base_sha,
            ],
        );
        std::fs::write(wt_dir.join("README.md"), "dirty\n").unwrap();

        let bin_dir = scratch_path("wt-snapshot-fake-git");
        std::fs::create_dir_all(&bin_dir).unwrap();

        // 1. Failing git double during snapshot.
        let failing_git = bin_dir.join("git-snapshot-fail");
        std::fs::write(
            &failing_git,
            "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    version) echo \"git version 2.45.0\"; exit 0 ;;\n    config) exit 0 ;;\n  esac\ndone\necho \"fatal: simulated snapshot error\" >&2\nexit 128\n",
        )
        .unwrap();
        std::fs::set_permissions(&failing_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 2. Slow git double that exceeds budget_ms during snapshot.
        let slow_git = bin_dir.join("git-snapshot-slow");
        std::fs::write(
            &slow_git,
            "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    version) echo \"git version 2.45.0\"; exit 0 ;;\n    config) exit 0 ;;\n  esac\ndone\nsleep 5\n",
        )
        .unwrap();
        std::fs::set_permissions(&slow_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Store::open(&db_path).expect("open store");
        let engine = StoreQueryEngine::new(&store);
        let wt_str = wt_dir.to_string_lossy().into_owned();
        let targets = vec![wt_str];

        let fail_report = plan_merge_queue_inner_with_git_program(
            &engine,
            &repo,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha.clone()),
                ..Default::default()
            },
            failing_git.as_os_str(),
        )
        .expect("failing snapshot plan");
        assert_eq!(fail_report.status, "degraded", "report={fail_report:?}");
        assert!(!fail_report.verified);
        assert_eq!(fail_report.has_conflicts, None);
        assert!(
            fail_report
                .degraded_reason
                .as_deref()
                .is_some_and(|r| r.contains("snapshot")),
            "expected snapshot failure in degraded_reason: {:?}",
            fail_report.degraded_reason
        );

        let timeout_report = plan_merge_queue_inner_with_git_program(
            &engine,
            &repo,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                budget_ms: 250,
                ..Default::default()
            },
            slow_git.as_os_str(),
        )
        .expect("timeout snapshot plan");

        let _ = std::fs::remove_dir_all(&bin_dir);
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(
            timeout_report.status, "degraded",
            "report={timeout_report:?}"
        );
        assert!(!timeout_report.verified);
        assert_eq!(timeout_report.has_conflicts, None);
        assert!(
            timeout_report
                .degraded_reason
                .as_deref()
                .is_some_and(|r| r.contains("timed out")),
            "expected timeout in degraded_reason: {:?}",
            timeout_report.degraded_reason
        );
    }

    /// A repository with `README.md` advanced on main, a `stale-pr` that
    /// conflicts with it, a `healthy-pr` that does not, and a clean linked
    /// worktree at the old commit. Returns (repo, db, base sha, worktree).
    #[cfg(feature = "parse")]
    fn repo_with_stale_healthy_and_worktree(tag: &str) -> (PathBuf, PathBuf, String, PathBuf) {
        let repo = scratch_path(tag);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("README.md"), "status = ready\n").unwrap();
        std::fs::write(repo.join("docs/guide.md"), "guide one\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "initial"]);
        let old_sha = run_git_ok(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("README.md"), "status = main\n").unwrap();
        std::fs::write(repo.join("docs/guide.md"), "guide two\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "main advances"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        run_git_ok(&repo, &["checkout", "-b", "stale-pr", &old_sha]);
        std::fs::write(repo.join("README.md"), "status = stale\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "stale edits README"]);
        run_git_ok(&repo, &["checkout", "-b", "healthy-pr", &base_sha]);
        std::fs::write(repo.join("NOTES.md"), "clean change\n").unwrap();
        run_git_ok(&repo, &["add", "NOTES.md"]);
        run_git_ok(&repo, &["commit", "-m", "healthy adds NOTES.md"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let wt_dir = scratch_path(&format!("{tag}-wt"));
        let _ = std::fs::remove_dir_all(&wt_dir);
        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt_dir.to_str().unwrap(),
                &old_sha,
            ],
        );
        (repo, db_path, base_sha, wt_dir)
    }

    /// The other targets' answer survives, and the one that was not checked is
    /// named, is in no batch, and keeps the plan from reading as verified.
    #[cfg(feature = "parse")]
    fn assert_only_the_worktree_is_unverified(report: &MergeQueuePlanReport, wt: &str, why: &str) {
        assert_eq!(report.status, "degraded", "report={report:?}");
        assert!(!report.verified);
        assert_eq!(report.has_conflicts, None);
        assert_eq!(report.targets_analyzed, 3, "report={report:?}");
        assert_eq!(report.base_conflicts.len(), 1, "report={report:?}");
        assert_eq!(report.base_conflicts[0].target, "stale-pr");
        assert_eq!(report.base_conflicts[0].paths, ["README.md"]);
        assert_eq!(report.compatible_batches.len(), 1, "report={report:?}");
        assert_eq!(report.compatible_batches[0].targets, ["healthy-pr"]);

        let json = serde_json::to_value(report).unwrap();
        let unverified = json["unverified_targets"].as_array().unwrap();
        assert_eq!(unverified.len(), 1, "{json}");
        assert_eq!(unverified[0]["target"], wt);
        let reason = unverified[0]["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        let degraded = report.degraded_reason.as_deref().unwrap_or_default();
        assert!(
            degraded.contains(wt) && degraded.contains(why),
            "{degraded}"
        );
        for row in json["targets"].as_array().unwrap() {
            assert_eq!(row["merge_unverified"], row["target"] == wt, "{row}");
        }
    }

    #[cfg(feature = "parse")]
    #[test]
    fn a_worktree_that_cannot_be_snapshotted_costs_no_other_target_its_answer() {
        let (repo, db_path, base_sha, wt_dir) = repo_with_stale_healthy_and_worktree("wt-unsnap");
        // git add refuses an untracked repository that has no commit.
        std::fs::create_dir_all(wt_dir.join("nested")).unwrap();
        run_git_ok(&wt_dir.join("nested"), &["init"]);

        let store = Store::open(&db_path).expect("open store");
        let wt = wt_dir.to_string_lossy().into_owned();
        let report = plan_merge_queue(
            &repo,
            &store,
            &[wt.clone(), "stale-pr".to_string(), "healthy-pr".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_only_the_worktree_is_unverified(&report, &wt, "add untracked");
    }

    #[cfg(all(feature = "parse", unix))]
    #[test]
    fn a_worktree_snapshot_that_hangs_leaves_time_for_the_other_targets() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, db_path, base_sha, wt_dir) = repo_with_stale_healthy_and_worktree("wt-hang");
        let bin_dir = scratch_path("wt-hang-git");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let hanging_git = bin_dir.join("git-add-hangs");
        std::fs::write(
            &hanging_git,
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = add ]; then exec sleep 60; fi\ndone\nexec git \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&hanging_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Store::open(&db_path).expect("open store");
        let engine = StoreQueryEngine::new(&store);
        let wt = wt_dir.to_string_lossy().into_owned();
        let report = plan_merge_queue_inner_with_git_program(
            &engine,
            &repo,
            &[wt.clone(), "stale-pr".to_string(), "healthy-pr".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                budget_ms: 8_000,
                ..Default::default()
            },
            hanging_git.as_os_str(),
        )
        .expect("plan with a hanging snapshot");
        let _ = std::fs::remove_dir_all(&bin_dir);
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_only_the_worktree_is_unverified(&report, &wt, "timed out");
    }

    /// Plans the worktree alone, against the advanced main.
    #[cfg(feature = "parse")]
    fn plan_worktree(repo: &Path, db: &Path, base_sha: String, wt: &Path) -> MergeQueuePlanReport {
        let store = Store::open(db).expect("open store");
        plan_merge_queue(
            repo,
            &store,
            &[wt.to_string_lossy().into_owned()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                ..Default::default()
            },
        )
        .expect("plan_merge_queue")
    }

    /// Files a sparse checkout leaves out are not deletions (main changed one of
    /// them, so reading it as deleted would be a conflict nobody made), and a new
    /// file outside the checked-out part is still an edit to check.
    #[cfg(feature = "parse")]
    #[test]
    fn a_sparse_worktree_is_snapshotted_as_its_owner_would_commit_it() {
        let (repo, db_path, base_sha, wt_dir) = repo_with_stale_healthy_and_worktree("wt-sparse");
        run_git_ok(&wt_dir, &["sparse-checkout", "set", "src"]);
        assert!(!wt_dir.join("docs/guide.md").exists());
        std::fs::create_dir_all(wt_dir.join("docs")).unwrap();
        std::fs::write(wt_dir.join("docs/extra.md"), "extra\n").unwrap();

        let report = plan_worktree(&repo, &db_path, base_sha, &wt_dir);
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "clean", "report={report:?}");
        assert!(report.verified);
    }

    /// Git reads a file whose time equals the index's own as possibly changed
    /// and compares its content. A copied index with a newer time loses that,
    /// and the edit below would be snapshotted as no edit.
    #[cfg(feature = "parse")]
    #[test]
    fn a_same_size_edit_within_the_index_timestamp_is_still_snapshotted() {
        let (repo, db_path, base_sha, wt_dir) = repo_with_stale_healthy_and_worktree("wt-racy");
        run_git_ok(&repo, &["config", "core.trustctime", "false"]);
        let when = std::time::SystemTime::now() - Duration::from_secs(3600);
        let set_time = |path: &Path| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        let readme = wt_dir.join("README.md");
        set_time(&readme);
        run_git_ok(&wt_dir, &["update-index", "--refresh"]);
        std::fs::write(&readme, "status = dirty\n").unwrap();
        set_time(&readme);
        let index = run_git_ok(&wt_dir, &["rev-parse", "--absolute-git-dir"]);
        set_time(&Path::new(&index).join("index"));

        let report = plan_worktree(&repo, &db_path, base_sha, &wt_dir);
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.base_conflicts.len(), 1, "report={report:?}");
        assert_eq!(report.base_conflicts[0].paths, ["README.md"]);
    }

    #[cfg(feature = "parse")]
    #[test]
    fn a_worktree_snapshot_writes_no_shared_index_into_the_git_directory() {
        let (repo, db_path, base_sha, wt_dir) = repo_with_stale_healthy_and_worktree("wt-split");
        run_git_ok(&repo, &["config", "core.splitIndex", "true"]);
        run_git_ok(&wt_dir, &["update-index", "--split-index"]);
        std::fs::write(wt_dir.join("README.md"), "status = dirty\n").unwrap();
        let git_dir = run_git_ok(&wt_dir, &["rev-parse", "--absolute-git-dir"]);
        let listing = || {
            let mut names: Vec<_> = std::fs::read_dir(&git_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let before = listing();
        let report = plan_worktree(&repo, &db_path, base_sha, &wt_dir);
        let after = listing();
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.base_conflicts.len(), 1, "report={report:?}");
        assert!(report.verified);
        assert_eq!(after, before);
    }

    #[cfg(all(feature = "parse", unix))]
    #[test]
    fn native_git_merge_tree_fails_closed_on_timeout_and_unsupported_git() {
        use std::os::unix::fs::PermissionsExt;

        let repo = scratch_path("native-merge-tree-degrade");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        run_git_ok(&repo, &["checkout", "-b", "br-a"]);
        std::fs::write(repo.join("src/shared.txt"), "a\n").unwrap();
        run_git_ok(&repo, &["add", "src/shared.txt"]);
        run_git_ok(&repo, &["commit", "-m", "a"]);

        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-b"]);
        std::fs::write(repo.join("src/shared.txt"), "b\n").unwrap();
        run_git_ok(&repo, &["add", "src/shared.txt"]);
        run_git_ok(&repo, &["commit", "-m", "b"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let bin_dir = scratch_path("fake-git-bins");
        std::fs::create_dir_all(&bin_dir).unwrap();
        // 1. Simulated unsupported git (< 2.38, rejects --stdin).
        let unsupported_git = bin_dir.join("git-unsupported");
        std::fs::write(
            &unsupported_git,
            "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    version) echo \"git version 2.35.0\"; exit 0 ;;\n    config) exit 0 ;;\n  esac\ndone\necho \"error: unknown option 'stdin'\" >&2\nexit 129\n",
        )
        .unwrap();
        std::fs::set_permissions(&unsupported_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 2. Simulated slow/hanging git merge-tree that exceeds budget_ms.
        let slow_git = bin_dir.join("git-slow");
        std::fs::write(
            &slow_git,
            "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    version) echo \"git version 2.45.0\"; exit 0 ;;\n    config) exit 0 ;;\n  esac\ndone\nsleep 5\n",
        )
        .unwrap();
        std::fs::set_permissions(&slow_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Store::open(&db_path).expect("open store");
        let engine = StoreQueryEngine::new(&store);
        let targets = vec!["br-a".to_string(), "br-b".to_string()];

        let unsupported_report = plan_merge_queue_inner_with_git_program(
            &engine,
            &repo,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha.clone()),
                ..Default::default()
            },
            unsupported_git.as_os_str(),
        )
        .expect("unsupported git plan");
        assert_eq!(unsupported_report.status, "degraded");
        assert!(!unsupported_report.verified);
        assert_eq!(unsupported_report.has_conflicts, None);
        assert!(
            unsupported_report
                .degraded_reason
                .as_deref()
                .is_some_and(|r| r.contains("unsupported")),
            "expected unsupported degraded_reason: {:?}",
            unsupported_report.degraded_reason
        );

        let timeout_report = plan_merge_queue_inner_with_git_program(
            &engine,
            &repo,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                budget_ms: 250,
                ..Default::default()
            },
            slow_git.as_os_str(),
        )
        .expect("timeout git plan");
        let _ = std::fs::remove_dir_all(&bin_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(timeout_report.status, "degraded");
        assert!(!timeout_report.verified);
        assert_eq!(timeout_report.has_conflicts, None);
        assert!(
            timeout_report
                .degraded_reason
                .as_deref()
                .is_some_and(|r| r.contains("timed out")),
            "expected timeout degraded_reason: {:?}",
            timeout_report.degraded_reason
        );
    }

    #[test]
    fn shared_callee_with_higher_blast_radius_and_conflict_degree_lands_in_batch_zero_ahead_of_leaf_callers(
    ) {
        // Two leaf callers (nodes 1 and 2) both call shared callee (node 3).
        // Callee has blast_radius = 2 and conflict_degree = 2 => risk_score = 2*10 + 2*25 + 1*3 = 73.
        // Each leaf caller has blast_radius = 0 and conflict_degree = 1 => risk_score = 0*10 + 1*25 + 1*3 = 28.
        let csr = build_csr(6, &[(1, 3), (2, 3)]);
        let targets = vec![
            make_target("a_caller_1", &[1], &["src/caller_1.rs"], &[], 0),
            make_target("b_caller_2", &[2], &["src/caller_2.rs"], &[], 0),
            make_target("z_shared_callee", &[3], &["src/callee.rs"], &[], 2),
        ];

        let opts = MergeQueuePlanOptions {
            block_on_1hop: true,
            ..Default::default()
        };
        let report = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);

        let callee = report
            .targets
            .iter()
            .find(|t| t.target == "z_shared_callee")
            .unwrap();
        let caller_1 = report
            .targets
            .iter()
            .find(|t| t.target == "a_caller_1")
            .unwrap();
        let caller_2 = report
            .targets
            .iter()
            .find(|t| t.target == "b_caller_2")
            .unwrap();

        assert!(
            callee.risk_score > caller_1.risk_score && callee.risk_score > caller_2.risk_score,
            "shared callee must have strictly higher risk_score ({}) than leaf callers ({}, {})",
            callee.risk_score,
            caller_1.risk_score,
            caller_2.risk_score
        );
        assert_eq!(
            callee.batch_index, 0,
            "shared callee must land in batch 0: {:?}",
            report.compatible_batches
        );
        assert_eq!(
            caller_1.batch_index, 1,
            "caller_1 must land in batch 1: {:?}",
            report.compatible_batches
        );
        assert_eq!(
            caller_2.batch_index, 1,
            "caller_2 must land in batch 1: {:?}",
            report.compatible_batches
        );
        assert_eq!(report.recommended_order[0], "z_shared_callee");
    }

    #[test]
    fn hard_topological_order_places_low_risk_caller_after_higher_risk_callee() {
        // Node 1 (caller) calls Node 2 (callee) => a_calls_b => callee must land first.
        // Node 3 shares a conflict with Node 2 so callee also has a higher conflict_degree.
        let csr = build_csr(6, &[(1, 2)]);
        let targets = vec![
            // Caller has blast_radius = 0 (very low risk_score) and conflict_degree = 1.
            make_target("a_caller_low_risk", &[1], &["src/caller.rs"], &[], 0),
            // Callee has blast_radius = 12 (much higher risk_score) and conflict_degree = 2.
            make_target("z_callee_high_risk", &[2], &["src/callee.rs"], &[], 12),
            // Independent blocker sharing node 2's file/node so callee has conflict_degree = 2
            // and is pushed to a later batch than batch 0.
            make_target("b_indep_conflict", &[2], &["src/callee.rs"], &[], 0),
            // Completely independent target with lowest risk.
            make_target("m_indep_clean", &[4], &["src/clean.rs"], &[], 0),
        ];

        let opts = MergeQueuePlanOptions {
            block_on_1hop: true,
            ..Default::default()
        };
        let report = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);

        assert_plan_verification(&report, "conflicts");
        assert!(
            report.conflict_matrix.iter().any(|e| {
                e.target_a == "a_caller_low_risk"
                    && e.target_b == "z_callee_high_risk"
                    && e.dependency_direction.as_deref() == Some("a_calls_b")
            }),
            "expected a_calls_b edge in conflict_matrix: {:?}",
            report.conflict_matrix
        );

        let caller_risk = report
            .targets
            .iter()
            .find(|t| t.target == "a_caller_low_risk")
            .unwrap();
        let callee_risk = report
            .targets
            .iter()
            .find(|t| t.target == "z_callee_high_risk")
            .unwrap();
        assert!(
            caller_risk.risk_score < callee_risk.risk_score,
            "test setup requires caller risk ({}) < callee risk ({})",
            caller_risk.risk_score,
            callee_risk.risk_score
        );

        let pos_callee = report
            .recommended_order
            .iter()
            .position(|t| t == "z_callee_high_risk")
            .unwrap();
        let pos_caller = report
            .recommended_order
            .iter()
            .position(|t| t == "a_caller_low_risk")
            .unwrap();
        assert!(
            pos_callee < pos_caller,
            "callee must strictly precede lower-risk caller in recommended_order: {:?}",
            report.recommended_order
        );
        assert!(
            callee_risk.batch_index < caller_risk.batch_index,
            "callee batch ({}) must strictly precede caller batch ({}): {:?}",
            callee_risk.batch_index,
            caller_risk.batch_index,
            report.compatible_batches
        );
    }

    #[test]
    fn cycles_resolve_deterministically_and_independent_targets_sort_by_risk_degree_lexical() {
        // 3-node cycle: 0 -> 1 -> 2 -> 0 (each target calls the next).
        let csr = build_csr(8, &[(0, 1), (1, 2), (2, 0)]);
        let targets = vec![
            make_target("cyc_c", &[0], &["src/c.rs"], &[], 1),
            make_target("cyc_a", &[1], &["src/a.rs"], &[], 5),
            make_target("cyc_b", &[2], &["src/b.rs"], &[], 2),
            // Independent targets with no dependency edges.
            make_target("ind_b", &[4], &["src/ib.rs"], &[], 1),
            make_target("ind_a", &[5], &["src/ia.rs"], &[], 1),
            make_target("ind_low", &[6], &["src/il.rs"], &[], 0),
        ];

        let opts = MergeQueuePlanOptions::default();
        let r1 = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);
        let r2 = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);
        assert_eq!(r1, r2, "cycle resolution must be strictly deterministic");

        // Independent targets have indegree 0 and sort by (risk_score, conflict_degree, lexical).
        assert_eq!(
            &r1.recommended_order[..3],
            &[
                "ind_low".to_string(),
                "ind_a".to_string(),
                "ind_b".to_string()
            ],
            "independent targets must sort by risk_score, conflict_degree, then lexical name: {:?}",
            r1.recommended_order
        );
        // Cycle starts at lexically smallest member `cyc_a`.
        assert_eq!(
            r1.recommended_order[3], "cyc_a",
            "cycle tie-breaker must start with lexically smallest target: {:?}",
            r1.recommended_order
        );
    }

    #[test]
    fn caller_callee_1hop_batches_in_parallel_when_callee_declaration_unchanged_and_splits_when_changed(
    ) {
        // Node 1 (caller) calls Node 2 (callee).
        let csr = build_csr(4, &[(1, 2)]);
        let opts = MergeQueuePlanOptions::default();

        // 1. Callee body-only edit (declaration_changed is empty on callee) -> parallel batch.
        let parallel_targets = vec![
            make_target_with_decl_changed("pr_caller", &[1], &[], &["src/caller.rs"], 1),
            make_target_with_decl_changed("pr_callee", &[2], &[], &["src/callee.rs"], 1),
        ];
        let parallel_report =
            plan_merge_queue_from_targets(&parallel_targets, &csr, None, &opts, None);
        assert_plan_verification(&parallel_report, "clean");
        assert_eq!(parallel_report.has_conflicts, Some(false));
        assert!(parallel_report.conflict_matrix.is_empty());
        assert_eq!(
            parallel_report.compatible_batches.len(),
            1,
            "unchanged callee declaration must allow parallel batching: {:?}",
            parallel_report.compatible_batches
        );

        // 2. Callee signature change (node 2 in declaration_changed) -> blocking caller_callee_1hop,
        //    callee ordered strictly ahead of caller in separate batches.
        let drift_targets = vec![
            make_target_with_decl_changed("pr_caller", &[1], &[], &["src/caller.rs"], 0),
            make_target_with_decl_changed("pr_callee", &[2], &[2], &["src/callee.rs"], 5),
        ];
        let drift_report = plan_merge_queue_from_targets(&drift_targets, &csr, None, &opts, None);
        assert_plan_verification(&drift_report, "conflicts");
        assert_eq!(drift_report.has_conflicts, Some(true));
        assert_eq!(drift_report.conflict_matrix.len(), 1);
        assert_eq!(
            drift_report.conflict_matrix[0].relation,
            "caller_callee_1hop"
        );
        assert_eq!(
            drift_report.conflict_matrix[0]
                .dependency_direction
                .as_deref(),
            Some("a_calls_b")
        );
        assert_eq!(drift_report.compatible_batches.len(), 2);
        assert_eq!(
            drift_report.compatible_batches[0].targets,
            vec!["pr_callee"]
        );
        assert_eq!(
            drift_report.compatible_batches[1].targets,
            vec!["pr_caller"]
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn plan_merge_queue_gates_1hop_on_real_declaration_hash_drift() {
        let repo = scratch_path("mq-decl-hash-gating");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let callee_base = "\
pub fn compute(x: i32) -> i32 {
    let a = x + 1;
    let b = a * 2;
    if b > 10 { b - 1 } else { b + 1 }
}
";
        let caller_base = "\
use crate::callee::compute;

pub fn handle(v: i32) -> i32 {
    let res = compute(v);
    res + 10
}
";
        std::fs::write(repo.join("src/callee.rs"), callee_base).unwrap();
        std::fs::write(repo.join("src/caller.rs"), caller_base).unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) =
            index_git_tree_at_head(&repo, &["src/callee.rs", "src/caller.rs"]);

        // PR caller edits caller body.
        run_git_ok(&repo, &["checkout", "-b", "pr-caller"]);
        std::fs::write(
            repo.join("src/caller.rs"),
            caller_base.replace("res + 10", "res + 20"),
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "edit caller body"]);

        // PR callee-body edits callee body only (signature intact).
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "pr-callee-body"]);
        std::fs::write(
            repo.join("src/callee.rs"),
            callee_base.replace("b - 1", "b - 2"),
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "edit callee body"]);

        // PR callee-sig changes callee signature (adds parameter).
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "pr-callee-sig"]);
        std::fs::write(
            repo.join("src/callee.rs"),
            callee_base.replace(
                "pub fn compute(x: i32) -> i32",
                "pub fn compute(x: i32, scale: i32) -> i32",
            ),
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "change callee signature"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let store = Store::open(&db_path).expect("open store");

        // Body-only callee edit + caller edit -> clean parallel batch.
        let clean_report = plan_merge_queue(
            &repo,
            &store,
            &["pr-caller".to_string(), "pr-callee-body".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha.clone()),
                ..Default::default()
            },
        )
        .expect("plan clean");
        assert_eq!(
            clean_report.status, "clean",
            "clean_report={clean_report:?}"
        );
        assert_eq!(clean_report.compatible_batches.len(), 1);

        // Signature-changing callee edit + caller edit -> caller_callee_1hop conflict, callee first.
        let conflict_report = plan_merge_queue(
            &repo,
            &store,
            &["pr-caller".to_string(), "pr-callee-sig".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                ..Default::default()
            },
        )
        .expect("plan conflict");
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(
            conflict_report.status, "conflicts",
            "conflict_report={conflict_report:?}"
        );
        assert!(
            conflict_report
                .conflict_matrix
                .iter()
                .any(|e| e.relation == "caller_callee_1hop"),
            "expected caller_callee_1hop conflict: {:?}",
            conflict_report.conflict_matrix
        );
        assert_eq!(conflict_report.compatible_batches.len(), 2);
        assert_eq!(
            conflict_report.compatible_batches[0].targets,
            vec!["pr-callee-sig"]
        );
        assert_eq!(
            conflict_report.compatible_batches[1].targets,
            vec!["pr-caller"]
        );
    }

    #[test]
    fn soft_1hop_advisory_keeps_same_batch_clean_status_and_callee_first_order() {
        // Node 1 (caller) calls Node 2 (callee).
        // Callee has higher blast_radius so its risk_score > caller's risk_score.
        // Neither declaration drifted: a drifted callee is a hard conflict even
        // without `block_on_1hop` (see the declaration-gating tests).
        let csr = build_csr(6, &[(1, 2)]);
        let targets = vec![
            make_target_with_decl_changed("a_caller", &[1], &[], &["src/caller.rs"], 0),
            make_target_with_decl_changed("z_callee", &[2], &[], &["src/callee.rs"], 4),
        ];

        let opts = MergeQueuePlanOptions::default();
        assert!(!opts.block_on_1hop, "block_on_1hop must default to false");
        let report = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);

        assert_plan_verification(&report, "clean");
        assert_eq!(report.has_conflicts, Some(false));
        assert!(
            report.conflict_matrix.is_empty(),
            "soft 1-hop must not populate conflict_matrix: {:?}",
            report.conflict_matrix
        );
        assert_eq!(report.advisory_links.len(), 1);
        let adv = &report.advisory_links[0];
        assert_eq!(adv.relation, "caller_callee_1hop");
        assert!(adv.caller_callee_links > 0);
        assert_eq!(adv.dependency_direction.as_deref(), Some("a_calls_b"));

        // Both targets stay in the same compatible batch without splitting.
        assert_eq!(
            report.compatible_batches.len(),
            1,
            "soft 1-hop must not split compatible_batches: {:?}",
            report.compatible_batches
        );
        assert_eq!(
            report.compatible_batches[0].targets,
            vec!["z_callee".to_string(), "a_caller".to_string()]
        );

        // Callee still sorts ahead of caller in recommended_order.
        assert_eq!(
            report.recommended_order,
            vec!["z_callee".to_string(), "a_caller".to_string()]
        );

        // Soft advisories must not inflate conflict_degree or risk_tier.
        for t in &report.targets {
            assert_eq!(t.conflict_degree, 0);
            assert_eq!(t.batch_index, 0);
        }
        let caller = report
            .targets
            .iter()
            .find(|t| t.target == "a_caller")
            .unwrap();
        assert_eq!(caller.risk_tier, "low");
    }

    #[test]
    fn strict_block_on_1hop_restores_serial_batches_and_conflict_matrix() {
        let csr = build_csr(6, &[(1, 2)]);
        let targets = vec![
            make_target("a_caller", &[1], &["src/caller.rs"], &[], 0),
            make_target("z_callee", &[2], &["src/callee.rs"], &[], 4),
        ];

        let opts = MergeQueuePlanOptions {
            block_on_1hop: true,
            ..Default::default()
        };
        let report = plan_merge_queue_from_targets(&targets, &csr, None, &opts, None);

        assert_plan_verification(&report, "conflicts");
        assert_eq!(report.has_conflicts, Some(true));
        assert!(
            report.advisory_links.is_empty(),
            "strict 1-hop must promote links to conflict_matrix, not advisory_links: {:?}",
            report.advisory_links
        );
        assert_eq!(report.conflict_matrix.len(), 1);
        assert_eq!(report.conflict_matrix[0].relation, "caller_callee_1hop");
        assert_eq!(
            report.conflict_matrix[0].dependency_direction.as_deref(),
            Some("a_calls_b")
        );
        assert_eq!(
            report.compatible_batches.len(),
            2,
            "strict block_on_1hop must force serial batches: {:?}",
            report.compatible_batches
        );
        assert_eq!(
            report.compatible_batches[0].targets,
            vec!["z_callee".to_string()]
        );
        assert_eq!(
            report.compatible_batches[1].targets,
            vec!["a_caller".to_string()]
        );
        for t in &report.targets {
            assert_eq!(t.conflict_degree, 1);
        }
    }

    #[test]
    fn advisory_links_deserializes_default_when_omitted_in_legacy_json() {
        let csr = build_csr(4, &[]);
        let targets = vec![make_target("t1", &[0], &["src/a.rs"], &[], 0)];
        let report = plan_merge_queue_from_targets(
            &targets,
            &csr,
            None,
            &MergeQueuePlanOptions::default(),
            None,
        );
        let mut value = serde_json::to_value(&report).expect("serialize report");
        value
            .as_object_mut()
            .expect("json object")
            .remove("advisory_links");
        let decoded: MergeQueuePlanReport =
            serde_json::from_value(value).expect("deserialize legacy json without advisory_links");
        assert!(decoded.advisory_links.is_empty());
        assert_eq!(decoded, report);
    }

    #[test]
    fn cycle_break_edge_marks_only_broken_back_edge_in_3_node_cycle() {
        // 3-node cycle: 0 (cyc_c) calls 1 (cyc_a), 1 calls 2 (cyc_b), 2 calls 0.
        // Callee-before-caller edges: cyc_a -> cyc_c -> cyc_b -> cyc_a.
        // Breaking at lexically smallest `cyc_a` breaks only `cyc_b -> cyc_a` (cyc_a calls cyc_b).
        let csr = build_csr(6, &[(0, 1), (1, 2), (2, 0)]);
        let targets = vec![
            make_target("cyc_c", &[0], &["src/c.rs"], &[], 1),
            make_target("cyc_a", &[1], &["src/a.rs"], &[], 5),
            make_target("cyc_b", &[2], &["src/b.rs"], &[], 2),
        ];

        let report = plan_merge_queue_from_targets(
            &targets,
            &csr,
            None,
            &MergeQueuePlanOptions::default(),
            None,
        );
        assert_plan_verification(&report, "conflicts");
        assert_eq!(report.recommended_order, vec!["cyc_a", "cyc_c", "cyc_b"]);
        assert_eq!(report.conflict_matrix.len(), 3);

        let broken: Vec<&MergeQueueConflictEdge> = report
            .conflict_matrix
            .iter()
            .filter(|e| e.cycle_break_edge)
            .collect();
        assert_eq!(
            broken.len(),
            1,
            "expected exactly one cycle_break_edge in 3-node cycle: {:?}",
            report.conflict_matrix
        );
        assert_eq!(broken[0].target_a, "cyc_a");
        assert_eq!(broken[0].target_b, "cyc_b");
        assert_eq!(broken[0].dependency_direction.as_deref(), Some("a_calls_b"));

        // Verify batch invariant: unmarked edges satisfy callee_batch < caller_batch,
        // marked cycle-break edges satisfy callee_batch != caller_batch.
        let batch_of: HashMap<&str, usize> = report
            .targets
            .iter()
            .map(|t| (t.target.as_str(), t.batch_index))
            .collect();
        for edge in &report.conflict_matrix {
            let (callee, caller) = match edge.dependency_direction.as_deref() {
                Some("a_calls_b") => (edge.target_b.as_str(), edge.target_a.as_str()),
                Some("b_calls_a") => (edge.target_a.as_str(), edge.target_b.as_str()),
                _ => continue,
            };
            let callee_batch = batch_of[callee];
            let caller_batch = batch_of[caller];
            if edge.cycle_break_edge {
                assert_ne!(callee_batch, caller_batch);
            } else {
                assert!(
                    callee_batch < caller_batch,
                    "unmarked edge {callee} -> {caller} must satisfy callee_batch ({callee_batch}) < caller_batch ({caller_batch})"
                );
            }
        }
    }

    #[test]
    fn cycle_tie_breaking_uses_source_scc_not_lexically_smaller_downstream_chain() {
        // 3-node cycle among cyc_b(0), cyc_c(1), cyc_d(2):
        //   0 calls 1, 1 calls 2, 2 calls 0 => topo cycle: 1 -> 0 -> 2 -> 1.
        // Downstream chain with lexically smaller names:
        //   a_mid(3) calls cyc_b(0) => topo edge 0 -> 3
        //   a_leaf(4) calls a_mid(3) => topo edge 3 -> 4
        // `a_mid` has an outgoing topo edge (3 -> 4) AND is lexically smaller than `cyc_b`,
        // but it is NOT in the source SCC, so cycle breaking must pick `cyc_b` first.
        let csr = build_csr(6, &[(0, 1), (1, 2), (2, 0), (3, 0), (4, 3)]);
        let targets = vec![
            make_target("cyc_b", &[0], &["src/b.rs"], &[], 1),
            make_target("cyc_c", &[1], &["src/c.rs"], &[], 1),
            make_target("cyc_d", &[2], &["src/d.rs"], &[], 1),
            make_target("a_mid", &[3], &["src/mid.rs"], &[], 1),
            make_target("a_leaf", &[4], &["src/leaf.rs"], &[], 1),
        ];

        let report = plan_merge_queue_from_targets(
            &targets,
            &csr,
            None,
            &MergeQueuePlanOptions::default(),
            None,
        );
        assert_plan_verification(&report, "conflicts");

        let pos = |name: &str| {
            report
                .recommended_order
                .iter()
                .position(|t| t == name)
                .unwrap()
        };
        assert_eq!(
            report.recommended_order[0], "cyc_b",
            "source SCC member cyc_b must be broken before lexically smaller downstream a_mid: {:?}",
            report.recommended_order
        );
        assert!(
            pos("cyc_b") < pos("a_mid") && pos("a_mid") < pos("a_leaf"),
            "downstream chain must follow cycle prerequisites: {:?}",
            report.recommended_order
        );

        let batch_of: HashMap<&str, usize> = report
            .targets
            .iter()
            .map(|t| (t.target.as_str(), t.batch_index))
            .collect();
        assert!(batch_of["cyc_b"] < batch_of["a_mid"]);
        assert!(batch_of["a_mid"] < batch_of["a_leaf"]);

        // Only the intra-SCC back-edge should be marked cycle_break_edge; downstream edges must remain unmarked.
        let broken: Vec<(&str, &str)> = report
            .conflict_matrix
            .iter()
            .filter(|e| e.cycle_break_edge)
            .map(|e| (e.target_a.as_str(), e.target_b.as_str()))
            .collect();
        assert_eq!(broken.len(), 1, "expected 1 broken edge: {:?}", broken);
        for edge in &report.conflict_matrix {
            if edge.target_a == "a_mid"
                || edge.target_b == "a_mid"
                || edge.target_a == "a_leaf"
                || edge.target_b == "a_leaf"
            {
                assert!(
                    !edge.cycle_break_edge,
                    "downstream acyclic edge must not be marked cycle_break_edge: {:?}",
                    edge
                );
            }
        }
    }

    #[test]
    fn cycle_tie_breaking_breaks_upstream_scc_before_lexically_smaller_downstream_scc() {
        // Upstream SCC: z1(0), z2(1), z3(2) with calls 0->1->2->0 (topo 1->0->2->1).
        // Downstream SCC: a1(3), a2(4), a3(5) with calls 3->4->5->3 (topo 4->3->5->4).
        // Cross-SCC dependency: a1(3) calls z1(0) => topo edge 0 -> 3 (z1 before a1).
        let csr = build_csr(6, &[(0, 1), (1, 2), (2, 0), (3, 4), (4, 5), (5, 3), (3, 0)]);
        let targets = vec![
            make_target("z1", &[0], &["src/z1.rs"], &[], 1),
            make_target("z2", &[1], &["src/z2.rs"], &[], 1),
            make_target("z3", &[2], &["src/z3.rs"], &[], 1),
            make_target("a1", &[3], &["src/a1.rs"], &[], 1),
            make_target("a2", &[4], &["src/a2.rs"], &[], 1),
            make_target("a3", &[5], &["src/a3.rs"], &[], 1),
        ];

        let report = plan_merge_queue_from_targets(
            &targets,
            &csr,
            None,
            &MergeQueuePlanOptions::default(),
            None,
        );
        assert_plan_verification(&report, "conflicts");
        assert_eq!(
            report.recommended_order[0], "z1",
            "upstream source SCC must be broken before lexically smaller downstream SCC: {:?}",
            report.recommended_order
        );

        let batch_of: HashMap<&str, usize> = report
            .targets
            .iter()
            .map(|t| (t.target.as_str(), t.batch_index))
            .collect();
        assert!(
            batch_of["z1"] < batch_of["a1"],
            "cross-SCC edge z1 -> a1 must be strictly satisfied: {:?}",
            batch_of
        );

        // Exactly two intra-SCC back-edges should be marked; cross-SCC edge z1 -> a1 must remain unmarked.
        let broken_count = report
            .conflict_matrix
            .iter()
            .filter(|e| e.cycle_break_edge)
            .count();
        assert_eq!(broken_count, 2);
        let cross_edge = report
            .conflict_matrix
            .iter()
            .find(|e| {
                (e.target_a == "z1" && e.target_b == "a1")
                    || (e.target_a == "a1" && e.target_b == "z1")
            })
            .expect("cross-SCC edge z1/a1");
        assert!(!cross_edge.cycle_break_edge);
    }

    #[test]
    fn cycle_break_edge_deserializes_false_when_omitted_in_legacy_json() {
        let csr = build_csr(4, &[(1, 2)]);
        let targets = vec![
            make_target("caller", &[1], &["src/caller.rs"], &[], 1),
            make_target("callee", &[2], &["src/callee.rs"], &[], 1),
        ];
        let report = plan_merge_queue_from_targets(
            &targets,
            &csr,
            None,
            &MergeQueuePlanOptions::default(),
            None,
        );
        assert_eq!(report.conflict_matrix.len(), 1);
        let mut value = serde_json::to_value(&report).expect("serialize report");
        value["conflict_matrix"][0]
            .as_object_mut()
            .expect("edge object")
            .remove("cycle_break_edge");
        let decoded: MergeQueuePlanReport = serde_json::from_value(value)
            .expect("deserialize legacy json without cycle_break_edge");
        assert!(!decoded.conflict_matrix[0].cycle_break_edge);
        assert_eq!(decoded, report);
    }

    fn assert_plan_verification(report: &MergeQueuePlanReport, expected_parsed_status: &str) {
        if cfg!(feature = "parse") {
            assert!(
                report.verified,
                "expected verified=true with parse enabled: {report:?}"
            );
            assert_eq!(report.status, expected_parsed_status);
            assert!(report.degraded_reason.is_none());
        } else {
            assert!(
                !report.verified,
                "expected verified=false without parse: {report:?}"
            );
            assert_eq!(report.status, "degraded");
            assert!(
                report.degraded_reason.is_some(),
                "expected degraded_reason without parse: {report:?}"
            );
        }
    }

    #[cfg(not(feature = "parse"))]
    #[test]
    fn no_parse_plan_merge_queue_from_targets_reports_unverified_degraded() {
        let csr = build_csr(4, &[(1, 2)]);
        let targets = vec![
            make_target("caller", &[1], &["src/caller.rs"], &[], 1),
            make_target("callee", &[2], &["src/callee.rs"], &[], 1),
        ];
        let report = plan_merge_queue_from_targets(
            &targets,
            &csr,
            None,
            &MergeQueuePlanOptions::default(),
            None,
        );
        assert!(!report.verified, "no-parse build must not claim verified");
        assert_eq!(report.status, "degraded");
        let reason = report
            .degraded_reason
            .as_deref()
            .expect("no-parse build must set degraded_reason");
        assert!(
            reason.contains("AST parsing is disabled"),
            "unexpected degraded_reason: {reason}"
        );
    }

    #[cfg(feature = "parse")]
    fn count_loose_objects(objects_dir: &Path) -> usize {
        let mut count = 0usize;
        let Ok(entries) = std::fs::read_dir(objects_dir) else {
            return 0;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            if s.len() != 2 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if let Ok(sub) = std::fs::read_dir(entry.path()) {
                count += sub.flatten().count();
            }
        }
        count
    }

    #[cfg(feature = "parse")]
    #[test]
    fn native_git_merge_tree_quarantine_leaves_git_objects_and_fsck_unchanged() {
        let repo = scratch_path("quarantine-zero-odb-mutation");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("README.md"), "line 1\nline 2\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        // Two branches conflicting on README.md (forces merge-tree to write
        // merged trees and conflict blobs) plus a third disjoint branch.
        run_git_ok(&repo, &["checkout", "-b", "br-conflict-a"]);
        std::fs::write(repo.join("README.md"), "conflict a\nline 2\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "conflict-a"]);

        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-conflict-b"]);
        std::fs::write(repo.join("README.md"), "conflict b\nline 2\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "conflict-b"]);

        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-disjoint"]);
        std::fs::write(repo.join("NOTES.md"), "independent\n").unwrap();
        run_git_ok(&repo, &["add", "NOTES.md"]);
        run_git_ok(&repo, &["commit", "-m", "disjoint"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let objects_dir = repo.join(".git").join("objects");
        let before_loose = count_loose_objects(&objects_dir);
        let before_fsck = run_git_ok(&repo, &["fsck", "--dangling", "--no-progress"]);

        let store = Store::open(&db_path).expect("open store");
        let targets = vec![
            "br-conflict-a".to_string(),
            "br-conflict-b".to_string(),
            "br-disjoint".to_string(),
        ];
        let report = plan_merge_queue(
            &repo,
            &store,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                include_merge_tree: true,
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");

        let after_loose = count_loose_objects(&objects_dir);
        let after_fsck = run_git_ok(&repo, &["fsck", "--dangling", "--no-progress"]);
        let _ = std::fs::remove_dir_all(&repo);

        assert!(report.verified, "report={report:?}");
        assert_eq!(report.status, "conflicts");
        assert!(
            report
                .conflict_matrix
                .iter()
                .any(|e| e.git_merge_tree_conflict
                    && e.merge_tree_paths.contains(&"README.md".to_string())),
            "expected README.md merge-tree conflict: {:?}",
            report.conflict_matrix
        );
        assert_eq!(
            after_loose, before_loose,
            "plan_merge_queue must add zero loose objects to .git/objects"
        );
        assert_eq!(
            after_fsck, before_fsck,
            "plan_merge_queue must add zero dangling objects to git fsck --dangling"
        );
    }

    /// A caller that gave up ends the merge-tree child at once, and the plan is
    /// abandoned rather than reported as degraded.
    #[cfg(all(feature = "parse", unix))]
    #[test]
    fn a_cancelled_request_stops_the_running_merge_tree() {
        use std::os::unix::fs::PermissionsExt;

        let repo = scratch_path("merge-tree-cancel");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);
        for branch in ["br-a", "br-b"] {
            run_git_ok(&repo, &["checkout", "-b", branch, &base_sha]);
            std::fs::write(repo.join("src/shared.txt"), branch).unwrap();
            run_git_ok(&repo, &["add", "src/shared.txt"]);
            run_git_ok(&repo, &["commit", "-m", branch]);
        }

        let bin_dir = scratch_path("merge-tree-cancel-bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let hanging_git = bin_dir.join("git-hanging");
        let running = bin_dir.join("running");
        std::fs::write(
            &hanging_git,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    version) echo \"git version 2.45.0\"; exit 0 ;;\n    config) exit 0 ;;\n  esac\ndone\n: > '{}'\nsleep 60\n",
                running.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hanging_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Store::open(&db_path).expect("open store");
        let cancel = crate::cancel::Cancel::new();
        let engine = StoreQueryEngine::new(&store).with_cancel(cancel.clone());
        let budget_ms = 20_000;
        let caller = std::thread::spawn({
            let running = running.clone();
            move || {
                let give_up = Instant::now() + Duration::from_millis(budget_ms);
                while !running.exists() && Instant::now() < give_up {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let started = running.exists();
                cancel.cancel();
                started
            }
        });
        let asked = Instant::now();
        let outcome = plan_merge_queue_inner_with_git_program(
            &engine,
            &repo,
            &["br-a".to_string(), "br-b".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                budget_ms,
                ..Default::default()
            },
            hanging_git.as_os_str(),
        );
        let waited = asked.elapsed();
        let started = caller.join().unwrap();
        let _ = std::fs::remove_dir_all(&bin_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert!(started, "the merge-tree child never started: {outcome:?}");
        let err = outcome.expect_err("a cancelled plan must not wait for its budget");
        assert!(
            err.downcast_ref::<crate::cancel::QueryCancelled>()
                .is_some(),
            "{err}"
        );
        // A child left to run would hold the plan until the budget ends.
        assert!(
            waited < Duration::from_millis(budget_ms),
            "the merge-tree child ran on for {waited:?} after its caller gave up"
        );
    }

    #[cfg(all(feature = "parse", unix))]
    #[test]
    fn native_git_merge_tree_quarantine_setup_failure_degrades_without_spawning_merge_tree() {
        use std::os::unix::fs::PermissionsExt;

        let repo = scratch_path("quarantine-setup-fail");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        run_git_ok(&repo, &["checkout", "-b", "br-a"]);
        std::fs::write(repo.join("src/shared.txt"), "a\n").unwrap();
        run_git_ok(&repo, &["add", "src/shared.txt"]);
        run_git_ok(&repo, &["commit", "-m", "a"]);

        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-b"]);
        std::fs::write(repo.join("src/shared.txt"), "b\n").unwrap();
        run_git_ok(&repo, &["add", "src/shared.txt"]);
        run_git_ok(&repo, &["commit", "-m", "b"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let scratch = scratch_path("quarantine-fail-hook");
        std::fs::create_dir_all(&scratch).unwrap();
        let file_as_temp_dir = scratch.join("not-a-directory");
        std::fs::write(&file_as_temp_dir, b"blocker").unwrap();
        let spawn_marker = scratch.join("merge-tree-was-spawned");
        let fake_git = scratch.join("git-marker");
        std::fs::write(
            &fake_git,
            format!(
                "#!/bin/sh\necho spawned > \"{}\"\nexit 0\n",
                spawn_marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Store::open(&db_path).expect("open store");
        let engine = StoreQueryEngine::new(&store);
        let targets = vec!["br-a".to_string(), "br-b".to_string()];

        let report = plan_merge_queue_inner_with_git_program_and_quarantine_dir(
            &engine,
            &repo,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                include_merge_tree: true,
                ..Default::default()
            },
            fake_git.as_os_str(),
            Some(&file_as_temp_dir),
        )
        .expect("plan_merge_queue");

        let spawned = spawn_marker.exists();
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "degraded");
        assert!(!report.verified);
        assert_eq!(report.has_conflicts, None);
        assert!(
            report
                .degraded_reason
                .as_deref()
                .is_some_and(|r| r.contains("quarantine")),
            "expected quarantine setup failure in degraded_reason: {:?}",
            report.degraded_reason
        );
        assert!(
            !spawned,
            "git merge-tree must never be spawned when quarantine setup fails"
        );
    }

    #[test]
    fn a_truncated_plan_gives_no_conflict_verdict_even_when_already_degraded() {
        for earlier in [None, Some("no parser in this build")] {
            let mut report =
                MergeQueuePlanReport::degraded(&["a".to_string(), "b".to_string()], None, "");
            report.degraded_reason = earlier.map(str::to_string);
            report.has_conflicts = Some(false);
            report.targets_analyzed = 1;

            report.fail_closed_when_truncated();
            assert_eq!(report.has_conflicts, Some(false), "not truncated");
            assert_eq!(report.degraded_reason.as_deref(), earlier);

            report.truncated = true;
            report.verified = true;
            report.fail_closed_when_truncated();
            assert_eq!(report.has_conflicts, None);
            assert!(!report.verified);
            assert_eq!(report.status, "degraded");
            let reason = report.degraded_reason.expect("a truncated plan says why");
            assert!(reason.contains("truncated (1 of 2 targets"), "{reason}");
            if let Some(earlier) = earlier {
                assert!(reason.starts_with(earlier), "{reason}");
            }
        }
    }

    // `git merge-tree` must see every pair: these two branches change no common
    // path, yet one renames the directory the other adds a file to.
    #[cfg(feature = "parse")]
    #[test]
    fn native_git_merge_tree_reports_a_directory_rename_conflict_between_disjoint_paths() {
        let repo = scratch_path("merge-tree-directory-rename");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("foo")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("foo/a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(repo.join("foo/b.txt"), "four\nfive\nsix\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/lib.rs"]);

        run_git_ok(&repo, &["checkout", "-b", "br-rename"]);
        run_git_ok(&repo, &["mv", "foo", "bar"]);
        run_git_ok(&repo, &["commit", "-m", "rename foo to bar"]);

        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-add"]);
        std::fs::write(repo.join("foo/new.txt"), "new\n").unwrap();
        run_git_ok(&repo, &["add", "foo/new.txt"]);
        run_git_ok(&repo, &["commit", "-m", "add foo/new.txt"]);
        run_git_ok(&repo, &["checkout", "main"]);

        let store = Store::open(&db_path).expect("open store");
        let report = plan_merge_queue(
            &repo,
            &store,
            &["br-rename".to_string(), "br-add".to_string()],
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                include_merge_tree: true,
                ..Default::default()
            },
        )
        .expect("plan_merge_queue");
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "conflicts", "report={report:?}");
        assert!(
            report
                .conflict_matrix
                .iter()
                .any(|e| e.git_merge_tree_conflict),
            "expected the directory-rename conflict: {:?}",
            report.conflict_matrix
        );
    }

    #[test]
    fn merge_tree_pre_filter_fails_closed_on_prefix_case_rename_submodule_truncated_unlocated_and_diverged_base(
    ) {
        use crate::overlay::{ChangedPathEnd, PathEnd, TargetConflictDelta};

        let base_sha = "1111111111111111111111111111111111111111";
        let older_sha = "2222222222222222222222222222222222222222";
        let make_target = |name: &str,
                           merge_base: Option<&str>,
                           touched: &[&str],
                           added: &[&str],
                           deleted: &[&str],
                           submodule: bool,
                           truncated: bool| {
            let mut delta = TargetConflictDelta::default();
            let mut touched_files = BTreeSet::new();
            for &p in touched {
                touched_files.insert(p.to_string());
                delta.changed_paths.insert(p.to_string());
                delta.path_ends.insert(
                    p.to_string(),
                    ChangedPathEnd {
                        end: if submodule {
                            PathEnd::Submodule(Some(
                                "3333333333333333333333333333333333333333".into(),
                            ))
                        } else {
                            PathEnd::File
                        },
                        was_submodule: false,
                    },
                );
            }
            for &p in added {
                touched_files.insert(p.to_string());
                delta.changed_paths.insert(p.to_string());
                delta.added_files.insert(p.to_string());
                delta.path_ends.insert(
                    p.to_string(),
                    ChangedPathEnd {
                        end: PathEnd::File,
                        was_submodule: false,
                    },
                );
            }
            for &p in deleted {
                touched_files.insert(p.to_string());
                delta.changed_paths.insert(p.to_string());
                delta.path_ends.insert(
                    p.to_string(),
                    ChangedPathEnd {
                        end: PathEnd::Nothing,
                        was_submodule: false,
                    },
                );
            }
            PrecollectedMergeTarget {
                target: name.to_string(),
                merge_base: merge_base.map(str::to_string),
                dirty: RoaringBitmap::new(),
                declaration_changed: RoaringBitmap::new(),
                node_symbols: HashMap::new(),
                delta,
                touched_files,
                blast_radius: 0,
                truncated,
            }
        };

        // 0: clean disjoint target A (`src/alpha.rs`)
        let t_a = make_target(
            "a",
            Some(base_sha),
            &["src/alpha.rs"],
            &[],
            &[],
            false,
            false,
        );
        // 1: clean disjoint target B (`src/beta.rs`) — provably disjoint from A
        let t_b = make_target(
            "b",
            Some(base_sha),
            &["src/beta.rs"],
            &[],
            &[],
            false,
            false,
        );
        // 2: directory-vs-file prefix collision with `pkg/node` vs `pkg/node/sub.rs`
        let t_file = make_target(
            "file",
            Some(base_sha),
            &["pkg/node"],
            &[],
            &[],
            false,
            false,
        );
        let t_dir = make_target(
            "dir",
            Some(base_sha),
            &["pkg/node/sub.rs"],
            &[],
            &[],
            false,
            false,
        );
        // 4: case-insensitive collision with `src/alpha.rs` (`SRC/Alpha.RS`)
        let t_case = make_target(
            "case",
            Some(base_sha),
            &["SRC/Alpha.RS"],
            &[],
            &[],
            false,
            false,
        );
        // 5: rename target (deletes `old.rs`, adds `new.rs`)
        let t_rename = make_target(
            "rename",
            Some(base_sha),
            &[],
            &["new.rs"],
            &["old.rs"],
            false,
            false,
        );
        // 6: submodule target
        let t_sub = make_target(
            "sub",
            Some(base_sha),
            &["vendor/lib"],
            &[],
            &[],
            true,
            false,
        );
        // 7: truncated target
        let t_trunc = make_target(
            "trunc",
            Some(base_sha),
            &["src/gamma.rs"],
            &[],
            &[],
            false,
            true,
        );
        // 8: unlocated target
        let t_unloc = make_target(
            "unloc",
            Some(base_sha),
            &["src/delta.rs"],
            &[],
            &[],
            false,
            false,
        );
        // 9: diverged merge base target
        let t_div = make_target(
            "div",
            Some(older_sha),
            &["src/eps.rs"],
            &[],
            &[],
            false,
            false,
        );

        let precollected = vec![
            t_a, t_b, t_file, t_dir, t_case, t_rename, t_sub, t_trunc, t_unloc, t_div,
        ];
        let effective: Vec<(usize, String)> = (0..precollected.len())
            .map(|i| (i, format!("{:040x}", i + 1)))
            .collect();
        let has_unlocated = vec![
            false, false, false, false, false, false, false, false, true, false,
        ];

        let pairs: BTreeSet<(usize, usize)> =
            select_merge_tree_pairwise_indices(base_sha, &precollected, &effective, &has_unlocated)
                .into_iter()
                .collect();

        // Provably disjoint pair (a, b) MUST be pruned.
        assert!(
            !pairs.contains(&(0, 1)),
            "disjoint (a, b) should be skipped"
        );
        assert!(
            !pairs.contains(&(0, 2)),
            "disjoint (a, file) should be skipped"
        );
        assert!(
            !pairs.contains(&(0, 3)),
            "disjoint (a, dir) should be skipped"
        );

        // Directory-vs-file prefix collision (file, dir) MUST fail closed.
        assert!(
            pairs.contains(&(2, 3)),
            "dir-vs-file prefix collision must remain"
        );
        // Case-insensitive path collision (a, case) MUST fail closed.
        assert!(
            pairs.contains(&(0, 4)),
            "case-insensitive collision must remain"
        );
        // Rename target MUST fail closed against even disjoint target A.
        assert!(pairs.contains(&(0, 5)), "rename target must fail closed");
        // Submodule target MUST fail closed against even disjoint target A.
        assert!(pairs.contains(&(0, 6)), "submodule target must fail closed");
        // Truncated target MUST fail closed against even disjoint target A.
        assert!(pairs.contains(&(0, 7)), "truncated target must fail closed");
        // Unlocated target MUST fail closed against even disjoint target A.
        assert!(pairs.contains(&(0, 8)), "unlocated target must fail closed");
        // Diverged merge-base target MUST fail closed against even disjoint target A.
        assert!(
            pairs.contains(&(0, 9)),
            "diverged merge-base target must fail closed"
        );
    }

    #[cfg(all(unix, feature = "parse"))]
    #[test]
    fn merge_tree_stdin_payload_prunes_disjoint_pairs_and_retains_all_base_and_fail_closed_pairs() {
        use std::os::unix::fs::PermissionsExt;

        let repo = scratch_path("merge-tree-stdin-prefilter");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        std::fs::write(repo.join("src/b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        std::fs::write(repo.join("src/c.rs"), "pub fn c() -> i32 { 3 }\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) =
            index_git_tree_at_head(&repo, &["src/a.rs", "src/b.rs", "src/c.rs"]);

        // Disjoint branches touching a.rs, b.rs, c.rs respectively.
        for (br, file, old, new) in [
            ("br-a", "src/a.rs", "1", "10"),
            ("br-b", "src/b.rs", "2", "20"),
            ("br-c", "src/c.rs", "3", "30"),
        ] {
            run_git_ok(&repo, &["checkout", &base_sha]);
            run_git_ok(&repo, &["checkout", "-b", br]);
            let content = std::fs::read_to_string(repo.join(file)).unwrap();
            std::fs::write(repo.join(file), content.replace(old, new)).unwrap();
            run_git_ok(&repo, &["commit", "-am", br]);
        }
        run_git_ok(&repo, &["checkout", "main"]);

        // Wrapper that logs `git merge-tree --stdin` input lines and delegates to real git.
        let bin_dir = scratch_path("merge-tree-stdin-wrapper");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let log_file = bin_dir.join("merge_tree_stdin.log");
        let wrapper = bin_dir.join("git-recording");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"merge-tree\" ]; then\n    tee '{}' | exec git \"$@\"\n  fi\ndone\nexec git \"$@\"\n",
                log_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Store::open(&db_path).expect("open store");
        let engine = StoreQueryEngine::new(&store);
        let targets = vec!["br-a".to_string(), "br-b".to_string(), "br-c".to_string()];
        let report = plan_merge_queue_inner_with_git_program(
            &engine,
            &repo,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha.clone()),
                include_merge_tree: true,
                ..Default::default()
            },
            wrapper.as_os_str(),
        )
        .expect("plan_merge_queue");

        let logged = std::fs::read_to_string(&log_file).unwrap_or_default();
        let lines: Vec<&str> = logged.lines().filter(|l| !l.trim().is_empty()).collect();

        let _ = std::fs::remove_dir_all(&bin_dir);
        let _ = std::fs::remove_dir_all(&repo);

        assert_eq!(report.status, "clean", "report={report:?}");
        assert_eq!(report.compatible_batches.len(), 1);
        // 3 base-vs-target checks MUST be present, and all 3 disjoint pairwise checks pruned.
        assert_eq!(
            lines.len(),
            3,
            "expected exactly 3 base checks and 0 pairwise checks, got: {lines:?}"
        );
        for line in &lines {
            assert!(
                line.starts_with(&format!("{base_sha} ")),
                "expected base-vs-target check, got: {line:?}"
            );
        }
    }

    #[cfg(feature = "parse")]
    #[test]
    fn overhauled_pipeline_matches_unfiltered_reference_across_branches_worktrees_renames_prefixes_and_diverged_bases(
    ) {
        let repo = scratch_path("merge-queue-parity-full");
        let wt1 = scratch_path("merge-queue-parity-wt1");
        let wt2 = scratch_path("merge-queue-parity-wt2");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        std::fs::write(repo.join("src/b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        std::fs::write(
            repo.join("src/shared.rs"),
            "pub fn shared() -> i32 { 10 }\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/rename_me.rs"),
            "pub fn moved() -> i32 { 99 }\n",
        )
        .unwrap();
        std::fs::write(repo.join("src/diverged.rs"), "pub fn div() -> i32 { 5 }\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "initial"]);

        // Create diverged branch BEFORE advancing main to base_sha.
        run_git_ok(&repo, &["checkout", "-b", "br-diverged"]);
        std::fs::write(repo.join("src/diverged.rs"), "pub fn div() -> i32 { 50 }\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "diverged change"]);

        // Advance main and index at base_sha.
        run_git_ok(&repo, &["checkout", "main"]);
        std::fs::write(
            repo.join("src/base_only.rs"),
            "pub fn base_only() -> i32 { 0 }\n",
        )
        .unwrap();
        run_git_ok(&repo, &["add", "src/base_only.rs"]);
        run_git_ok(&repo, &["commit", "-m", "advance main"]);
        let (db_path, base_sha) = index_git_tree_at_head(
            &repo,
            &[
                "src/a.rs",
                "src/b.rs",
                "src/shared.rs",
                "src/rename_me.rs",
                "src/diverged.rs",
                "src/base_only.rs",
            ],
        );

        // Disjoint branch A.
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-disjoint-a"]);
        std::fs::write(repo.join("src/a.rs"), "pub fn a() -> i32 { 11 }\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "edit a"]);

        // Disjoint branch B.
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-disjoint-b"]);
        std::fs::write(repo.join("src/b.rs"), "pub fn b() -> i32 { 22 }\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "edit b"]);

        // Overlapping pair on src/shared.rs.
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-overlap-1"]);
        std::fs::write(
            repo.join("src/shared.rs"),
            "pub fn shared() -> i32 { 101 }\n",
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "overlap 1"]);

        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-overlap-2"]);
        std::fs::write(
            repo.join("src/shared.rs"),
            "pub fn shared() -> i32 { 202 }\n",
        )
        .unwrap();
        run_git_ok(&repo, &["commit", "-am", "overlap 2"]);

        // Rename branch.
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-rename"]);
        run_git_ok(&repo, &["mv", "src/rename_me.rs", "src/renamed_ok.rs"]);
        run_git_ok(&repo, &["commit", "-m", "rename file"]);

        // Directory-vs-file prefix conflict pair (`pkg/slot` vs `pkg/slot/child.rs`).
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-prefix-file"]);
        std::fs::create_dir_all(repo.join("pkg")).unwrap();
        std::fs::write(repo.join("pkg/slot"), "file content\n").unwrap();
        run_git_ok(&repo, &["add", "pkg/slot"]);
        run_git_ok(&repo, &["commit", "-m", "add pkg/slot file"]);

        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-prefix-dir"]);
        std::fs::create_dir_all(repo.join("pkg/slot")).unwrap();
        std::fs::write(
            repo.join("pkg/slot/child.rs"),
            "pub fn child() -> i32 { 7 }\n",
        )
        .unwrap();
        run_git_ok(&repo, &["add", "pkg/slot/child.rs"]);
        run_git_ok(&repo, &["commit", "-m", "add pkg/slot/child.rs"]);

        run_git_ok(&repo, &["checkout", "main"]);

        // Two dirty worktrees (exercises parallel worktree snapshotting).
        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt1.to_str().unwrap(),
                &base_sha,
            ],
        );
        std::fs::write(wt1.join("src/wt1_new.rs"), "pub fn wt1() -> i32 { 1 }\n").unwrap();
        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt2.to_str().unwrap(),
                &base_sha,
            ],
        );
        std::fs::write(wt2.join("src/wt2_new.rs"), "pub fn wt2() -> i32 { 2 }\n").unwrap();

        let targets = vec![
            "br-disjoint-a".to_string(),
            "br-disjoint-b".to_string(),
            "br-overlap-1".to_string(),
            "br-overlap-2".to_string(),
            "br-rename".to_string(),
            "br-prefix-file".to_string(),
            "br-prefix-dir".to_string(),
            "br-diverged".to_string(),
            wt1.to_string_lossy().into_owned(),
            wt2.to_string_lossy().into_owned(),
        ];

        let store = Store::open(&db_path).expect("open store");
        let opts = MergeQueuePlanOptions {
            base_ref: Some(base_sha.clone()),
            include_merge_tree: true,
            ..Default::default()
        };

        // 1. Overhauled pipeline (parallel collection + batched git + pre-filter + parallel snapshots).
        let overhauled = plan_merge_queue(&repo, &store, &targets, &opts).expect("overhauled plan");

        // 2. Unfiltered reference: force every target ineligible in pre-filter by marking
        //    has_unlocated = true for all targets in run_native_git_merge_tree_with_program,
        //    and collect targets serially.
        let engine = StoreQueryEngine::new(&store);
        let csr_reader = store.open_latest_csr_sidecar().unwrap().unwrap();
        let lookup = CsrDigestLookup::from_reader(&csr_reader);
        let history = BaseHistory::new(
            OsStr::new("git"),
            &repo,
            &base_sha,
            Some(Instant::now() + Duration::from_secs(30)),
            engine.cancel(),
        );
        let mut ref_precollected = Vec::new();
        let mut ref_commits = Vec::new();
        for t in &targets {
            let col = collect_target_dirty_nodes(&store, &lookup, t, &history).unwrap();
            let seeds = collect_blast_seeds(&col.node_symbols, &col.touched_files);
            let blast_radius = if seeds.is_empty() {
                0
            } else {
                engine
                    .impact_layered_many(
                        &seeds,
                        BLAST_IMPACT_TOKEN_BUDGET,
                        BLAST_IMPACT_MIN_CONFIDENCE,
                        BLAST_IMPACT_MAX_DEPTH,
                    )
                    .map(|l| l.blast_radius.total_impacted as usize)
                    .unwrap_or(0)
            };
            ref_commits.push(col.commit_sha);
            ref_precollected.push(PrecollectedMergeTarget {
                target: t.clone(),
                merge_base: Some(col.merge_base_sha),
                dirty: col.dirty,
                declaration_changed: col.declaration_changed,
                node_symbols: col.node_symbols,
                delta: col.delta,
                touched_files: col.touched_files,
                blast_radius,
                truncated: col.truncated,
            });
        }
        // Passing all `true` for has_unlocated forces all n + n*(n-1)/2 pairs into git merge-tree.
        let all_unfiltered = vec![true; ref_precollected.len()];
        let mt_outcome = run_native_git_merge_tree_with_program(
            OsStr::new("git"),
            &repo,
            &base_sha,
            &ref_precollected,
            &ref_commits,
            &all_unfiltered,
            Instant::now() + Duration::from_secs(30),
            engine.cancel(),
            None,
        )
        .expect("reference merge-tree");
        let mut ref_opts = opts.clone();
        ref_opts.base_conflicts.extend(mt_outcome.base_conflicts);
        ref_opts
            .unverified_targets
            .extend(mt_outcome.unverified_targets);
        ref_opts
            .external_conflicts
            .extend(mt_outcome.pairwise_conflicts);
        let reference = plan_merge_queue_from_targets(
            &ref_precollected,
            &csr_reader,
            Some(base_sha),
            &ref_opts,
            None,
        );

        let _ = run_git_ok(
            &repo,
            &["worktree", "remove", "--force", wt1.to_str().unwrap()],
        );
        let _ = run_git_ok(
            &repo,
            &["worktree", "remove", "--force", wt2.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&wt1);
        let _ = std::fs::remove_dir_all(&wt2);
        let _ = std::fs::remove_dir_all(&repo);

        // Verify exact parity between overhauled pipeline and unfiltered reference.
        assert_eq!(overhauled.status, reference.status);
        assert_eq!(overhauled.verified, reference.verified);
        assert_eq!(overhauled.has_conflicts, reference.has_conflicts);
        assert_eq!(overhauled.base_conflicts, reference.base_conflicts);
        assert_eq!(overhauled.conflict_matrix, reference.conflict_matrix);
        assert_eq!(overhauled.advisory_links, reference.advisory_links);
        assert_eq!(overhauled.recommended_order, reference.recommended_order);
        assert_eq!(overhauled.compatible_batches, reference.compatible_batches);
        // Confirm real conflicts were detected for both overlapping pair and prefix pair.
        assert!(
            overhauled.conflict_matrix.iter().any(|e| {
                (e.target_a == "br-prefix-file" && e.target_b == "br-prefix-dir")
                    || (e.target_a == "br-prefix-dir" && e.target_b == "br-prefix-file")
            }),
            "expected directory-vs-file prefix conflict in matrix: {:?}",
            overhauled.conflict_matrix
        );
        assert!(
            overhauled.conflict_matrix.iter().any(|e| {
                (e.target_a == "br-overlap-1" && e.target_b == "br-overlap-2")
                    || (e.target_a == "br-overlap-2" && e.target_b == "br-overlap-1")
            }),
            "expected overlap conflict in matrix: {:?}",
            overhauled.conflict_matrix
        );
    }

    #[cfg(all(unix, feature = "parse"))]
    #[test]
    fn worker_threads_and_quarantined_snapshots_neutralize_filters_and_invalidate_config_scope() {
        let repo = scratch_path("merge-queue-filter-security");
        let wt1 = scratch_path("merge-queue-filter-wt1");
        let wt2 = scratch_path("merge-queue-filter-wt2");
        let marker = repo.join(".filter-ran-marker");
        let marker2 = repo.join(".filter2-ran-marker");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join(".gitattributes"), "*.rs filter=evil\n").unwrap();
        std::fs::write(repo.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        std::fs::write(repo.join("src/b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        run_git_ok(&repo, &["add", "."]);
        run_git_ok(&repo, &["commit", "-m", "base"]);
        let (db_path, base_sha) = index_git_tree_at_head(&repo, &["src/a.rs", "src/b.rs"]);

        // Create branches and two dirty worktrees to exercise parallel workers + parallel snapshots.
        run_git_ok(&repo, &["checkout", "-b", "br-a"]);
        std::fs::write(repo.join("src/a.rs"), "pub fn a() -> i32 { 10 }\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "a"]);
        run_git_ok(&repo, &["checkout", &base_sha]);
        run_git_ok(&repo, &["checkout", "-b", "br-b"]);
        std::fs::write(repo.join("src/b.rs"), "pub fn b() -> i32 { 20 }\n").unwrap();
        run_git_ok(&repo, &["commit", "-am", "b"]);
        run_git_ok(&repo, &["checkout", "main"]);

        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt1.to_str().unwrap(),
                &base_sha,
            ],
        );
        std::fs::write(wt1.join("src/a.rs"), "pub fn a() -> i32 { 100 }\n").unwrap();
        run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                wt2.to_str().unwrap(),
                &base_sha,
            ],
        );
        std::fs::write(wt2.join("src/b.rs"), "pub fn b() -> i32 { 200 }\n").unwrap();

        // Configure malicious repo-local filter AFTER git setup.
        let evil_cmd = format!("touch '{}' && cat", marker.display());
        run_git_ok(
            &repo,
            &["config", "--local", "filter.evil.clean", &evil_cmd],
        );
        run_git_ok(
            &repo,
            &["config", "--local", "filter.evil.smudge", &evil_cmd],
        );
        assert!(!marker.exists(), "marker must not exist before planning");

        let store = Store::open(&db_path).expect("open store");
        let targets = vec![
            "br-a".to_string(),
            "br-b".to_string(),
            wt1.to_string_lossy().into_owned(),
            wt2.to_string_lossy().into_owned(),
        ];

        // Open an outer config_scope to also verify .git/config stamp invalidation mid-scope.
        let _outer_scope = devmap_extract::subprocess::config_scope();
        let report1 = plan_merge_queue(
            &repo,
            &store,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha.clone()),
                include_merge_tree: true,
                ..Default::default()
            },
        )
        .expect("plan 1");
        assert!(
            !marker.exists(),
            "repo-local filter.evil must be neutralized across worker threads and snapshots"
        );
        assert_eq!(report1.status, "conflicts");

        // Mutate .git/config while outer config_scope is still active (changes file size),
        // adding a second malicious filter; verify stamp invalidation re-probes and neutralizes it.
        let evil2_cmd = format!("touch '{}' && cat", marker2.display());
        run_git_ok(
            &repo,
            &["config", "--local", "filter.evil2.clean", &evil2_cmd],
        );
        run_git_ok(
            &repo,
            &["config", "--local", "filter.evil2.smudge", &evil2_cmd],
        );
        std::fs::write(wt1.join(".gitattributes"), "*.rs filter=evil2\n").unwrap();

        let report2 = plan_merge_queue(
            &repo,
            &store,
            &targets,
            &MergeQueuePlanOptions {
                base_ref: Some(base_sha),
                include_merge_tree: true,
                ..Default::default()
            },
        )
        .expect("plan 2");
        assert!(
            !marker.exists() && !marker2.exists(),
            "mutated .git/config filter must be invalidated and neutralized inside active config_scope"
        );
        assert_eq!(report2.status, "conflicts");

        let _ = run_git_ok(
            &repo,
            &["worktree", "remove", "--force", wt1.to_str().unwrap()],
        );
        let _ = run_git_ok(
            &repo,
            &["worktree", "remove", "--force", wt2.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&wt1);
        let _ = std::fs::remove_dir_all(&wt2);
        let _ = std::fs::remove_dir_all(&repo);
    }
}
