//! Deterministic speculative batching, optimistic merging (PFD), and binary
//! bisection state machine for the DevMap Semantic Merge Queue.
//!
//! Pure library module: zero hidden I/O, zero git or process spawning. Callers
//! feed [`CompatibleBatch`] inputs (or a [`MergeQueuePlanReport`]) and
//! [`TrainEvent`] outcomes, and execute the returned [`TrainAction`]s.

use crate::merge_queue::{CompatibleBatch, MergeQueuePlanReport};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Default concurrency ceiling for speculative batch chaining.
pub const DEFAULT_MAX_SPECULATIVE_BATCHES: usize = 3;
/// Default Pending Failure Depth (PFD) for optimistic downstream merging.
pub const DEFAULT_PENDING_FAILURE_DEPTH: usize = 1;

/// Configuration for [`MergeQueueTrain`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrainConfig {
    /// Maximum number of concurrent speculative batches in flight (default: 3).
    #[serde(default = "default_max_speculative_batches")]
    pub max_speculative_batches: usize,
    /// Pending Failure Depth: number of downstream speculative batches that may
    /// fail before an upstream batch failure triggers bisection or eviction (default: 1).
    #[serde(default = "default_pfd")]
    pub pfd: usize,
    /// Explicitly opt into sequential FIFO fallback when a [`MergeQueuePlanReport`]
    /// has `status == "degraded"`. When `false` (default), degraded plans fail closed.
    #[serde(default)]
    pub fifo_fallback: bool,
}

fn default_max_speculative_batches() -> usize {
    DEFAULT_MAX_SPECULATIVE_BATCHES
}

fn default_pfd() -> usize {
    DEFAULT_PENDING_FAILURE_DEPTH
}

impl Default for TrainConfig {
    fn default() -> Self {
        Self {
            max_speculative_batches: DEFAULT_MAX_SPECULATIVE_BATCHES,
            pfd: DEFAULT_PENDING_FAILURE_DEPTH,
            fifo_fallback: false,
        }
    }
}

/// Errors returned when constructing or driving [`MergeQueueTrain`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrainError {
    /// Fail-closed refusal when `MergeQueuePlanReport.status == "degraded"` and
    /// `fifo_fallback` is not enabled.
    DegradedPlanRefused { reason: String },
    /// Invalid configuration parameter.
    InvalidConfig(String),
    /// Event referenced a `job_id` that was never issued by this train.
    UnknownJob(u64),
}

impl std::fmt::Display for TrainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DegradedPlanRefused { reason } => {
                write!(
                    f,
                    "refusing speculative merge-queue execution on degraded plan: {reason}"
                )
            }
            Self::InvalidConfig(msg) => write!(f, "invalid merge-queue train config: {msg}"),
            Self::UnknownJob(id) => write!(f, "unknown merge-queue train job_id {id}"),
        }
    }
}

impl std::error::Error for TrainError {}

/// Explicit runner actions emitted by [`MergeQueueTrain`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TrainAction {
    /// Submit a candidate batch (or bisection sub-batch) to the gate runner.
    SubmitBatch {
        job_id: u64,
        base_sha: String,
        /// Targets introduced by this batch slot.
        batch_targets: Vec<String>,
        /// Full cumulative target set tested on top of `base_sha`.
        cumulative_targets: Vec<String>,
        /// `true` when this run is a binary bisection sub-batch.
        is_bisection: bool,
    },
    /// Cancel a superseded speculative job.
    CancelJob { job_id: u64, reason: String },
    /// Land a verified batch of targets onto the base branch.
    LandBatch {
        targets: Vec<String>,
        base_sha: String,
    },
    /// Evict a single isolated culprit target from the queue.
    EvictTarget { target: String, reason: String },
}

/// Terminal outcome of a submitted gate job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JobOutcome {
    Pass,
    Fail { reason: String },
    Cancelled,
}

/// External events fed into [`MergeQueueTrain::handle_event`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TrainEvent {
    JobFinished { job_id: u64, outcome: JobOutcome },
    BaseAdvanced { base_sha: String },
}

/// Canonical cache key `(sorted_target_subset, base_sha)` for failure caching.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FailureCacheKey {
    pub targets: Vec<String>,
    pub base_sha: String,
}

impl FailureCacheKey {
    pub fn new(targets: &[String], base_sha: impl Into<String>) -> Self {
        let mut sorted: Vec<String> = targets.to_vec();
        sorted.sort();
        sorted.dedup();
        Self {
            targets: sorted,
            base_sha: base_sha.into(),
        }
    }
}

/// Telemetry counters tracked deterministically by [`MergeQueueTrain`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrainMetrics {
    pub total_gate_runs: usize,
    pub bisection_runs: usize,
    pub flake_recoveries: usize,
    pub cache_hits: usize,
    pub cancelled_jobs: usize,
    pub landed_count: usize,
    pub evicted_count: usize,
}

/// Deterministic dry-run fixture configuration for simulation and replay.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyntheticFixtureConfig {
    /// Targets that always fail deterministically whenever included in a candidate tree.
    #[serde(default)]
    pub deterministic_failures: BTreeSet<String>,
    /// Targets that fail once (single-shot transient flake) and pass on subsequent runs.
    #[serde(default)]
    pub single_shot_flakes: BTreeSet<String>,
}

/// Full deterministic trace and metrics from [`simulate_train`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrainSimulationReport {
    pub base_sha: String,
    pub config: TrainConfig,
    pub serial_baseline_runs: usize,
    pub total_gate_runs: usize,
    pub gate_run_reduction_pct: u32,
    pub false_evictions: usize,
    pub landed_targets: Vec<String>,
    pub evicted_targets: Vec<String>,
    pub actions: Vec<TrainAction>,
    pub events: Vec<TrainEvent>,
    pub metrics: TrainMetrics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SlotStatus {
    Running,
    Passed,
    Failed { reason: String },
}

#[derive(Debug, Clone)]
struct SpeculativeSlot {
    job_id: u64,
    batch_targets: Vec<String>,
    cumulative_targets: Vec<String>,
    base_sha: String,
    status: SlotStatus,
}

#[derive(Debug, Clone)]
struct BisectionState {
    active_job_id: u64,
    testing: Vec<String>,
    /// Stack of right-hand sibling slices `(targets, known_suspect)`.
    /// When `known_suspect` is `true`, `testing ++ right` already failed, so if
    /// `testing` passes and `right.len() > 1`, `right` can be split immediately
    /// without re-running `right` as a whole.
    right_stack: Vec<(Vec<String>, bool)>,
}

/// Pure deterministic merge-train execution state machine.
#[derive(Debug, Clone)]
pub struct MergeQueueTrain {
    base_sha: String,
    config: TrainConfig,
    next_job_id: u64,
    pending_batches: VecDeque<Vec<String>>,
    speculative: Vec<SpeculativeSlot>,
    bisection: Option<BisectionState>,
    known_jobs: BTreeSet<u64>,
    cancelled_jobs: BTreeSet<u64>,
    failure_cache: BTreeMap<FailureCacheKey, String>,
    landed: Vec<String>,
    evicted: Vec<String>,
    metrics: TrainMetrics,
}

impl MergeQueueTrain {
    /// Construct a train from planned [`CompatibleBatch`]es on top of `base_sha`.
    pub fn from_batches(
        base_sha: impl Into<String>,
        batches: Vec<CompatibleBatch>,
        config: TrainConfig,
    ) -> Result<Self, TrainError> {
        if config.max_speculative_batches == 0 {
            return Err(TrainError::InvalidConfig(
                "max_speculative_batches must be at least 1".to_string(),
            ));
        }
        let base_sha = base_sha.into();
        let pending_batches: VecDeque<Vec<String>> = batches
            .into_iter()
            .map(|b| b.targets)
            .filter(|t| !t.is_empty())
            .collect();
        Ok(Self {
            base_sha,
            config,
            next_job_id: 1,
            pending_batches,
            speculative: Vec::new(),
            bisection: None,
            known_jobs: BTreeSet::new(),
            cancelled_jobs: BTreeSet::new(),
            failure_cache: BTreeMap::new(),
            landed: Vec::new(),
            evicted: Vec::new(),
            metrics: TrainMetrics::default(),
        })
    }

    /// Construct a train from a [`MergeQueuePlanReport`], failing closed on `"degraded"`
    /// unless `config.fifo_fallback` is `true`.
    pub fn from_plan_report(
        report: &MergeQueuePlanReport,
        mut config: TrainConfig,
    ) -> Result<Self, TrainError> {
        let base_sha = report
            .base_head_sha
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "HEAD".to_string());

        if report.status == "degraded" {
            if !config.fifo_fallback {
                let reason = report
                    .degraded_reason
                    .clone()
                    .unwrap_or_else(|| "merge-queue plan status is degraded".to_string());
                return Err(TrainError::DegradedPlanRefused { reason });
            }
            // Explicit FIFO fallback: strictly sequential 1-target batches, no speculative
            // chaining, no optimistic PFD deferral.
            config.max_speculative_batches = 1;
            config.pfd = 0;

            let fifo_targets: Vec<String> = if !report.recommended_order.is_empty() {
                report.recommended_order.clone()
            } else if !report.targets.is_empty() {
                report.targets.iter().map(|t| t.target.clone()).collect()
            } else {
                report
                    .compatible_batches
                    .iter()
                    .flat_map(|b| b.targets.iter().cloned())
                    .collect()
            };
            let fifo_batches: Vec<CompatibleBatch> = fifo_targets
                .into_iter()
                .enumerate()
                .map(|(idx, target)| CompatibleBatch {
                    batch_index: idx,
                    targets: vec![target],
                    max_risk_score: 0,
                    total_risk_score: 0,
                })
                .collect();
            return Self::from_batches(base_sha, fifo_batches, config);
        }

        let batches = if !report.compatible_batches.is_empty() {
            report.compatible_batches.clone()
        } else {
            report
                .recommended_order
                .iter()
                .enumerate()
                .map(|(idx, target)| CompatibleBatch {
                    batch_index: idx,
                    targets: vec![target.clone()],
                    max_risk_score: 0,
                    total_risk_score: 0,
                })
                .collect()
        };

        Self::from_batches(base_sha, batches, config)
    }

    /// Start the train and emit initial speculative [`TrainAction::SubmitBatch`] actions.
    pub fn start(&mut self) -> Vec<TrainAction> {
        let mut actions = Vec::new();
        self.fill_speculative(&mut actions);
        actions
    }

    /// Feed a [`TrainEvent`] and return the resulting deterministic [`TrainAction`]s.
    pub fn handle_event(&mut self, event: TrainEvent) -> Result<Vec<TrainAction>, TrainError> {
        let mut actions = Vec::new();
        match event {
            TrainEvent::BaseAdvanced { base_sha } => {
                if !base_sha.trim().is_empty() {
                    self.base_sha = base_sha;
                }
                Ok(actions)
            }
            TrainEvent::JobFinished { job_id, outcome } => {
                if !self.known_jobs.contains(&job_id) {
                    return Err(TrainError::UnknownJob(job_id));
                }
                if self.cancelled_jobs.contains(&job_id) {
                    // Late terminal event for a job we already cancelled: ignore cleanly.
                    return Ok(actions);
                }

                if let Some(bis) = &self.bisection {
                    if bis.active_job_id == job_id {
                        self.handle_bisection_finished(outcome, &mut actions);
                        return Ok(actions);
                    }
                }

                if let Some(slot) = self.speculative.iter_mut().find(|s| s.job_id == job_id) {
                    slot.status = match outcome {
                        JobOutcome::Pass => SlotStatus::Passed,
                        JobOutcome::Fail { reason } => SlotStatus::Failed { reason },
                        JobOutcome::Cancelled => SlotStatus::Failed {
                            reason: "job cancelled externally".to_string(),
                        },
                    };
                    self.resolve_speculative(&mut actions);
                    return Ok(actions);
                }

                // Job was already resolved (e.g., optimistically cleared); ignore safely.
                Ok(actions)
            }
        }
    }

    /// Pre-seed or record a known broken `(targets, base_sha)` subset in the failure cache.
    pub fn record_failure_cache(
        &mut self,
        targets: &[String],
        base_sha: impl Into<String>,
        reason: impl Into<String>,
    ) {
        self.failure_cache
            .insert(FailureCacheKey::new(targets, base_sha), reason.into());
    }

    /// Check whether `(targets, base_sha)` is present in the failure signature cache.
    pub fn failure_cache_contains(&self, targets: &[String], base_sha: &str) -> bool {
        self.failure_cache
            .contains_key(&FailureCacheKey::new(targets, base_sha))
    }

    /// Whether all batches have been resolved (landed or evicted) and no jobs remain in flight.
    pub fn is_complete(&self) -> bool {
        self.pending_batches.is_empty() && self.speculative.is_empty() && self.bisection.is_none()
    }

    pub fn base_sha(&self) -> &str {
        &self.base_sha
    }

    pub fn config(&self) -> &TrainConfig {
        &self.config
    }

    pub fn metrics(&self) -> &TrainMetrics {
        &self.metrics
    }

    pub fn landed_targets(&self) -> &[String] {
        &self.landed
    }

    pub fn evicted_targets(&self) -> &[String] {
        &self.evicted
    }

    fn allocate_job_id(&mut self) -> u64 {
        let id = self.next_job_id;
        self.next_job_id += 1;
        self.known_jobs.insert(id);
        id
    }

    fn fill_speculative(&mut self, actions: &mut Vec<TrainAction>) {
        if self.bisection.is_some() {
            return;
        }
        let mut running_count = self
            .speculative
            .iter()
            .filter(|s| matches!(s.status, SlotStatus::Running))
            .count();

        while running_count < self.config.max_speculative_batches
            && !self.pending_batches.is_empty()
        {
            let Some(batch_targets) = self.pending_batches.pop_front() else {
                break;
            };
            if batch_targets.is_empty() {
                continue;
            }
            let mut cumulative_targets: Vec<String> = self
                .speculative
                .iter()
                .flat_map(|s| s.batch_targets.iter().cloned())
                .collect();
            cumulative_targets.extend(batch_targets.iter().cloned());

            let job_id = self.allocate_job_id();
            let base_sha = self.base_sha.clone();
            actions.push(TrainAction::SubmitBatch {
                job_id,
                base_sha: base_sha.clone(),
                batch_targets: batch_targets.clone(),
                cumulative_targets: cumulative_targets.clone(),
                is_bisection: false,
            });
            self.speculative.push(SpeculativeSlot {
                job_id,
                batch_targets,
                cumulative_targets,
                base_sha,
                status: SlotStatus::Running,
            });
            self.metrics.total_gate_runs += 1;
            running_count += 1;
        }
    }

    fn resolve_speculative(&mut self, actions: &mut Vec<TrainAction>) {
        loop {
            // 1. Optimistic / standard pass: find the furthest passing speculative slot.
            if let Some(pass_idx) = self
                .speculative
                .iter()
                .rposition(|s| matches!(s.status, SlotStatus::Passed))
            {
                let drained: Vec<SpeculativeSlot> = self.speculative.drain(0..=pass_idx).collect();
                for slot in drained {
                    match slot.status {
                        SlotStatus::Running => {
                            self.cancelled_jobs.insert(slot.job_id);
                            self.metrics.cancelled_jobs += 1;
                            actions.push(TrainAction::CancelJob {
                                job_id: slot.job_id,
                                reason: "superseded by passing downstream speculative batch"
                                    .to_string(),
                            });
                        }
                        SlotStatus::Failed { .. } => {
                            self.metrics.flake_recoveries += 1;
                        }
                        SlotStatus::Passed => {}
                    }
                    self.metrics.landed_count += slot.batch_targets.len();
                    self.landed.extend(slot.batch_targets.iter().cloned());
                    actions.push(TrainAction::LandBatch {
                        targets: slot.batch_targets,
                        base_sha: self.base_sha.clone(),
                    });
                }
                continue;
            }

            // 2. Check head failure against Pending Failure Depth (PFD).
            let head_failed_reason = match self.speculative.first() {
                Some(SpeculativeSlot {
                    status: SlotStatus::Failed { reason },
                    ..
                }) => Some(reason.clone()),
                _ => None,
            };

            let Some(head_reason) = head_failed_reason else {
                break;
            };

            // If PFD > 0 and we have pending batches not yet submitted to test downstream,
            // submit them (within max_speculative_batches) before concluding PFD is exhausted.
            if self.speculative.len() <= self.config.pfd && !self.pending_batches.is_empty() {
                self.fill_speculative(actions);
            }

            let downstream_check_end = (self.config.pfd + 1).min(self.speculative.len());
            let waiting_on_downstream = self.speculative[1..downstream_check_end]
                .iter()
                .any(|s| matches!(s.status, SlotStatus::Running));

            if waiting_on_downstream {
                // Under PFD, keep waiting for downstream speculative batch(es) to finish.
                return;
            }

            // PFD exhausted (all available downstream slots up to PFD also failed, or none exist).
            // Cache failed subsets, cancel still-running downstream jobs, requeue downstream batches,
            // and either evict (if single target) or bisect (if multi-target).
            let all_slots: Vec<SpeculativeSlot> = std::mem::take(&mut self.speculative);
            let mut iter = all_slots.into_iter();
            let head = iter.next().expect("speculative head exists");

            self.failure_cache.insert(
                FailureCacheKey::new(&head.cumulative_targets, &head.base_sha),
                head_reason.clone(),
            );

            let mut requeue: Vec<Vec<String>> = Vec::new();
            for downstream in iter {
                match downstream.status {
                    SlotStatus::Running => {
                        self.cancelled_jobs.insert(downstream.job_id);
                        self.metrics.cancelled_jobs += 1;
                        actions.push(TrainAction::CancelJob {
                            job_id: downstream.job_id,
                            reason: "superseded by upstream batch failure".to_string(),
                        });
                    }
                    SlotStatus::Failed { ref reason } => {
                        self.failure_cache.insert(
                            FailureCacheKey::new(
                                &downstream.cumulative_targets,
                                &downstream.base_sha,
                            ),
                            reason.clone(),
                        );
                    }
                    SlotStatus::Passed => {}
                }
                requeue.push(downstream.batch_targets);
            }
            for batch in requeue.into_iter().rev() {
                self.pending_batches.push_front(batch);
            }

            if head.batch_targets.len() == 1 {
                let target = head.batch_targets.into_iter().next().unwrap();
                self.evicted.push(target.clone());
                self.metrics.evicted_count += 1;
                actions.push(TrainAction::EvictTarget {
                    target,
                    reason: head_reason,
                });
                continue;
            }

            self.start_bisection(head.batch_targets, Vec::new(), head_reason, actions);
            return;
        }

        self.fill_speculative(actions);
    }

    fn start_bisection(
        &mut self,
        targets: Vec<String>,
        mut right_stack: Vec<(Vec<String>, bool)>,
        reason: String,
        actions: &mut Vec<TrainAction>,
    ) {
        debug_assert!(targets.len() > 1);
        let mid = targets.len() / 2;
        let left = targets[..mid].to_vec();
        let right = targets[mid..].to_vec();
        right_stack.push((right, true));
        self.submit_or_skip_bisection(left, right_stack, reason, actions);
    }

    fn submit_or_skip_bisection(
        &mut self,
        mut candidate: Vec<String>,
        mut right_stack: Vec<(Vec<String>, bool)>,
        mut reason: String,
        actions: &mut Vec<TrainAction>,
    ) {
        loop {
            let key = FailureCacheKey::new(&candidate, &self.base_sha);
            if let Some(cached_reason) = self.failure_cache.get(&key).cloned() {
                self.metrics.cache_hits += 1;
                if candidate.len() == 1 {
                    let target = candidate.into_iter().next().unwrap();
                    self.evicted.push(target.clone());
                    self.metrics.evicted_count += 1;
                    actions.push(TrainAction::EvictTarget {
                        target,
                        reason: cached_reason,
                    });
                    self.requeue_right_stack(right_stack);
                    self.fill_speculative(actions);
                    return;
                }
                let mid = candidate.len() / 2;
                let left = candidate[..mid].to_vec();
                let right = candidate[mid..].to_vec();
                right_stack.push((right, true));
                candidate = left;
                reason = cached_reason;
                continue;
            }

            let job_id = self.allocate_job_id();
            let base_sha = self.base_sha.clone();
            let _ = reason;
            actions.push(TrainAction::SubmitBatch {
                job_id,
                base_sha,
                batch_targets: candidate.clone(),
                cumulative_targets: candidate.clone(),
                is_bisection: true,
            });
            self.metrics.total_gate_runs += 1;
            self.metrics.bisection_runs += 1;
            self.bisection = Some(BisectionState {
                active_job_id: job_id,
                testing: candidate,
                right_stack,
            });
            return;
        }
    }

    fn requeue_right_stack(&mut self, right_stack: Vec<(Vec<String>, bool)>) {
        let mut combined: Vec<String> = Vec::new();
        for (slice, _) in right_stack.into_iter().rev() {
            combined.extend(slice);
        }
        if !combined.is_empty() {
            self.pending_batches.push_front(combined);
        }
    }

    fn handle_bisection_finished(&mut self, outcome: JobOutcome, actions: &mut Vec<TrainAction>) {
        let Some(mut state) = self.bisection.take() else {
            return;
        };
        match outcome {
            JobOutcome::Pass => {
                self.metrics.landed_count += state.testing.len();
                self.landed.extend(state.testing.iter().cloned());
                actions.push(TrainAction::LandBatch {
                    targets: state.testing,
                    base_sha: self.base_sha.clone(),
                });

                if let Some((right, known_suspect)) = state.right_stack.pop() {
                    if known_suspect && right.len() > 1 {
                        self.start_bisection(
                            right,
                            state.right_stack,
                            "bisecting suspect right half after left half passed".to_string(),
                            actions,
                        );
                    } else {
                        self.submit_or_skip_bisection(
                            right,
                            state.right_stack,
                            "verifying remaining bisection candidate".to_string(),
                            actions,
                        );
                    }
                } else {
                    self.fill_speculative(actions);
                }
            }
            JobOutcome::Fail { reason } => {
                self.failure_cache.insert(
                    FailureCacheKey::new(&state.testing, &self.base_sha),
                    reason.clone(),
                );
                if state.testing.len() == 1 {
                    let target = state.testing.into_iter().next().unwrap();
                    self.evicted.push(target.clone());
                    self.metrics.evicted_count += 1;
                    actions.push(TrainAction::EvictTarget { target, reason });
                    self.requeue_right_stack(state.right_stack);
                    self.fill_speculative(actions);
                } else {
                    self.start_bisection(state.testing, state.right_stack, reason, actions);
                }
            }
            JobOutcome::Cancelled => {
                let mut combined = state.testing;
                for (slice, _) in state.right_stack.into_iter().rev() {
                    combined.extend(slice);
                }
                if !combined.is_empty() {
                    self.pending_batches.push_front(combined);
                }
                self.fill_speculative(actions);
            }
        }
    }
}

/// Build the canonical 8-branch synthetic fixture (1 deterministic failure, 1 single-shot flake).
pub fn default_eight_branch_fixture() -> (String, Vec<CompatibleBatch>, SyntheticFixtureConfig) {
    let batches = vec![
        CompatibleBatch {
            batch_index: 0,
            targets: vec![
                "branch-1".to_string(),
                "branch-2-flake".to_string(),
                "branch-3".to_string(),
            ],
            max_risk_score: 10,
            total_risk_score: 25,
        },
        CompatibleBatch {
            batch_index: 1,
            targets: vec![
                "branch-4".to_string(),
                "branch-5".to_string(),
                "branch-6".to_string(),
                "branch-7".to_string(),
            ],
            max_risk_score: 15,
            total_risk_score: 50,
        },
        CompatibleBatch {
            batch_index: 2,
            targets: vec!["branch-8-fail".to_string()],
            max_risk_score: 20,
            total_risk_score: 20,
        },
    ];
    let mut deterministic_failures = BTreeSet::new();
    deterministic_failures.insert("branch-8-fail".to_string());
    let mut single_shot_flakes = BTreeSet::new();
    single_shot_flakes.insert("branch-2-flake".to_string());
    (
        "base-00000000".to_string(),
        batches,
        SyntheticFixtureConfig {
            deterministic_failures,
            single_shot_flakes,
        },
    )
}

/// Deterministically simulate a [`MergeQueueTrain`] against a [`SyntheticFixtureConfig`].
pub fn simulate_train(
    base_sha: impl Into<String>,
    batches: Vec<CompatibleBatch>,
    config: TrainConfig,
    fixture: &SyntheticFixtureConfig,
) -> Result<TrainSimulationReport, TrainError> {
    let base_sha = base_sha.into();
    let serial_baseline_runs: usize = batches.iter().map(|b| b.targets.len()).sum();
    let mut train = MergeQueueTrain::from_batches(base_sha.clone(), batches, config.clone())?;
    run_simulation_loop(&mut train, base_sha, serial_baseline_runs, fixture)
}

/// Deterministically simulate a [`MergeQueueTrain`] built from a [`MergeQueuePlanReport`].
pub fn simulate_plan_report(
    report: &MergeQueuePlanReport,
    config: TrainConfig,
    fixture: &SyntheticFixtureConfig,
) -> Result<TrainSimulationReport, TrainError> {
    let mut train = MergeQueueTrain::from_plan_report(report, config)?;
    let base_sha = train.base_sha().to_string();
    let serial_baseline_runs: usize = train.pending_batches.iter().map(Vec::len).sum();
    run_simulation_loop(&mut train, base_sha, serial_baseline_runs, fixture)
}

fn run_simulation_loop(
    train: &mut MergeQueueTrain,
    base_sha: String,
    serial_baseline_runs: usize,
    fixture: &SyntheticFixtureConfig,
) -> Result<TrainSimulationReport, TrainError> {
    let config = train.config().clone();
    let mut actions = Vec::new();
    let mut events = Vec::new();
    let mut active_jobs: VecDeque<(u64, Vec<String>)> = VecDeque::new();
    let mut flake_triggered: BTreeSet<String> = BTreeSet::new();

    let enqueue_actions = |emitted: Vec<TrainAction>,
                           all_actions: &mut Vec<TrainAction>,
                           queue: &mut VecDeque<(u64, Vec<String>)>| {
        for action in emitted {
            match &action {
                TrainAction::SubmitBatch {
                    job_id,
                    cumulative_targets,
                    ..
                } => {
                    queue.push_back((*job_id, cumulative_targets.clone()));
                }
                TrainAction::CancelJob { job_id, .. } => {
                    queue.retain(|(id, _)| id != job_id);
                }
                TrainAction::LandBatch { .. } | TrainAction::EvictTarget { .. } => {}
            }
            all_actions.push(action);
        }
    };

    let initial = train.start();
    enqueue_actions(initial, &mut actions, &mut active_jobs);

    let mut guard = 0usize;
    while let Some((job_id, cumulative_targets)) = active_jobs.pop_front() {
        guard += 1;
        assert!(guard < 1024, "simulation exceeded safety iteration bound");

        let outcome = if let Some(culprit) = cumulative_targets
            .iter()
            .find(|t| fixture.deterministic_failures.contains(*t))
        {
            JobOutcome::Fail {
                reason: format!("deterministic failure in {culprit}"),
            }
        } else if let Some(flaky) = cumulative_targets
            .iter()
            .find(|t| fixture.single_shot_flakes.contains(*t) && !flake_triggered.contains(*t))
        {
            flake_triggered.insert(flaky.clone());
            JobOutcome::Fail {
                reason: format!("single-shot transient flake in {flaky}"),
            }
        } else {
            JobOutcome::Pass
        };

        let event = TrainEvent::JobFinished { job_id, outcome };
        events.push(event.clone());
        let next = train.handle_event(event)?;
        enqueue_actions(next, &mut actions, &mut active_jobs);
    }

    let metrics = train.metrics().clone();
    let total_gate_runs = metrics.total_gate_runs;
    let gate_run_reduction_pct =
        if serial_baseline_runs == 0 || total_gate_runs >= serial_baseline_runs {
            0
        } else {
            (((serial_baseline_runs - total_gate_runs) * 100) / serial_baseline_runs) as u32
        };
    let false_evictions = train
        .evicted_targets()
        .iter()
        .filter(|t| !fixture.deterministic_failures.contains(*t))
        .count();

    Ok(TrainSimulationReport {
        base_sha,
        config,
        serial_baseline_runs,
        total_gate_runs,
        gate_run_reduction_pct,
        false_evictions,
        landed_targets: train.landed_targets().to_vec(),
        evicted_targets: train.evicted_targets().to_vec(),
        actions,
        events,
        metrics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_batch(batch_index: usize, targets: &[&str]) -> CompatibleBatch {
        CompatibleBatch {
            batch_index,
            targets: targets.iter().map(|s| (*s).to_string()).collect(),
            max_risk_score: 10,
            total_risk_score: 10 * targets.len() as u64,
        }
    }

    #[test]
    fn four_branch_bisection_isolates_culprit_in_at_most_three_sub_batch_runs() {
        let targets = ["b1", "b2", "b3", "b4"];
        for culprit in targets {
            let mut det = BTreeSet::new();
            det.insert(culprit.to_string());
            let fixture = SyntheticFixtureConfig {
                deterministic_failures: det,
                single_shot_flakes: BTreeSet::new(),
            };
            let report = simulate_train(
                "base-sha",
                vec![mk_batch(0, &targets)],
                TrainConfig::default(),
                &fixture,
            )
            .expect("simulation must succeed");

            assert_eq!(
                report.evicted_targets,
                vec![culprit.to_string()],
                "culprit {culprit} must be isolated and evicted"
            );
            let expected_landed: Vec<String> = targets
                .iter()
                .filter(|&&t| t != culprit)
                .map(|s| (*s).to_string())
                .collect();
            assert_eq!(
                report.landed_targets, expected_landed,
                "all healthy branches must land for culprit {culprit}"
            );
            assert_eq!(report.false_evictions, 0);

            // Count sub-batch runs required to isolate and evict the culprit.
            let mut sub_batches_until_evict = 0usize;
            for action in &report.actions {
                match action {
                    TrainAction::SubmitBatch {
                        is_bisection: true, ..
                    } => sub_batches_until_evict += 1,
                    TrainAction::EvictTarget { target, .. } if target == culprit => break,
                    _ => {}
                }
            }
            assert!(
                sub_batches_until_evict > 0 && sub_batches_until_evict <= 3,
                "culprit {culprit} must be isolated in 1..=3 sub-batch runs, got {sub_batches_until_evict}"
            );
        }
    }

    #[test]
    fn failure_cache_skips_redundant_bisection_subset_on_same_base() {
        let mut train = MergeQueueTrain::from_batches(
            "base-same",
            vec![mk_batch(0, &["b1", "b2", "b3", "b4"])],
            TrainConfig::default(),
        )
        .expect("train init");

        // Pre-record [b1, b2] as already proven broken on base-same.
        train.record_failure_cache(
            &["b1".to_string(), "b2".to_string()],
            "base-same",
            "previously failed",
        );

        let initial = train.start();
        assert_eq!(initial.len(), 1);
        let job1 = match &initial[0] {
            TrainAction::SubmitBatch { job_id, .. } => *job_id,
            other => panic!("expected SubmitBatch, got {other:?}"),
        };

        // Fail the 4-branch batch -> bisection splits into [b1, b2] and [b3, b4].
        // Because [b1, b2] on base-same is in the failure cache, it must NOT be re-submitted;
        // instead bisection must immediately split [b1, b2] and submit [b1]!
        let next = train
            .handle_event(TrainEvent::JobFinished {
                job_id: job1,
                outcome: JobOutcome::Fail {
                    reason: "broken".to_string(),
                },
            })
            .expect("handle_event");

        assert!(
            train.metrics().cache_hits >= 1,
            "expected at least 1 failure cache hit"
        );
        let submitted: Vec<&Vec<String>> = next
            .iter()
            .filter_map(|a| match a {
                TrainAction::SubmitBatch {
                    cumulative_targets, ..
                } => Some(cumulative_targets),
                _ => None,
            })
            .collect();
        assert_eq!(
            submitted,
            vec![&vec!["b1".to_string()]],
            "must skip cached [b1, b2] and submit [b1] directly"
        );

        // Verify different base_sha does NOT match cached entry.
        assert!(train.failure_cache_contains(&["b2".to_string(), "b1".to_string()], "base-same"));
        assert!(!train.failure_cache_contains(&["b1".to_string(), "b2".to_string()], "base-other"));
    }

    #[test]
    fn pfd_one_optimistic_merge_clears_single_shot_flake_with_zero_false_evictions() {
        let mut flakes = BTreeSet::new();
        flakes.insert("b1-flake".to_string());
        let fixture = SyntheticFixtureConfig {
            deterministic_failures: BTreeSet::new(),
            single_shot_flakes: flakes,
        };
        let report = simulate_train(
            "base-pfd",
            vec![mk_batch(0, &["b1-flake", "b2"]), mk_batch(1, &["b3", "b4"])],
            TrainConfig {
                max_speculative_batches: 3,
                pfd: 1,
                fifo_fallback: false,
            },
            &fixture,
        )
        .expect("simulation");

        assert_eq!(report.false_evictions, 0);
        assert!(report.evicted_targets.is_empty());
        assert_eq!(
            report.landed_targets,
            vec!["b1-flake", "b2", "b3", "b4"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            report.metrics.flake_recoveries, 1,
            "expected 1 optimistic flake recovery under PFD=1"
        );
        assert_eq!(
            report.metrics.bisection_runs, 0,
            "optimistic merge must avoid bisection when downstream speculative batch passes"
        );
    }

    #[test]
    fn eight_branch_synthetic_fixture_beats_serial_baseline_by_at_least_40_percent() {
        let (base_sha, batches, fixture) = default_eight_branch_fixture();
        let report = simulate_train(base_sha, batches, TrainConfig::default(), &fixture)
            .expect("8-branch simulation");

        assert_eq!(report.serial_baseline_runs, 8);
        assert_eq!(report.false_evictions, 0);
        assert_eq!(report.evicted_targets, vec!["branch-8-fail".to_string()]);
        assert_eq!(report.landed_targets.len(), 7);
        assert!(
            report
                .landed_targets
                .contains(&"branch-2-flake".to_string()),
            "flaky branch must land without false eviction"
        );
        assert!(
            report.gate_run_reduction_pct >= 40,
            "expected >= 40% reduction vs 8-run serial baseline, got {}% ({} runs)",
            report.gate_run_reduction_pct,
            report.total_gate_runs
        );
    }

    #[test]
    fn superseded_speculative_jobs_emit_cancel_job_on_upstream_eviction() {
        let mut train = MergeQueueTrain::from_batches(
            "base-cancel",
            vec![
                mk_batch(0, &["bad-1"]),
                mk_batch(1, &["good-2"]),
                mk_batch(2, &["good-3"]),
            ],
            TrainConfig {
                max_speculative_batches: 3,
                pfd: 1,
                fifo_fallback: false,
            },
        )
        .expect("train init");

        let initial = train.start();
        assert_eq!(initial.len(), 3, "expected 3 speculative batches in flight");

        // Job 1 fails -> waits under PFD=1.
        let a1 = train
            .handle_event(TrainEvent::JobFinished {
                job_id: 1,
                outcome: JobOutcome::Fail {
                    reason: "bad-1 broken".to_string(),
                },
            })
            .expect("job 1 fail");
        assert!(a1.is_empty(), "PFD=1 must wait for downstream job 2");

        // Job 2 also fails -> PFD=1 exhausted, bad-1 evicted, job 3 cancelled!
        let a2 = train
            .handle_event(TrainEvent::JobFinished {
                job_id: 2,
                outcome: JobOutcome::Fail {
                    reason: "bad-1 broken downstream".to_string(),
                },
            })
            .expect("job 2 fail");

        assert!(
            a2.iter()
                .any(|a| matches!(a, TrainAction::CancelJob { job_id: 3, .. })),
            "expected CancelJob for superseded job 3, got {a2:?}"
        );
        assert!(
            a2.iter()
                .any(|a| matches!(a, TrainAction::EvictTarget { target, .. } if target == "bad-1")),
            "expected EvictTarget for bad-1, got {a2:?}"
        );
        assert_eq!(train.metrics().cancelled_jobs, 1);

        // Late cancelled event for job 3 must be ignored without error.
        let late = train
            .handle_event(TrainEvent::JobFinished {
                job_id: 3,
                outcome: JobOutcome::Cancelled,
            })
            .expect("late cancelled event must not fail");
        assert!(late.is_empty());
    }

    #[test]
    fn degraded_plan_refuses_speculative_execution_unless_fifo_fallback() {
        let report = MergeQueuePlanReport::degraded(
            &["b1".to_string(), "b2".to_string()],
            Some("base-deg".to_string()),
            "CSR graph sidecar unavailable",
        );

        let err = MergeQueueTrain::from_plan_report(&report, TrainConfig::default())
            .expect_err("degraded plan must fail closed by default");
        assert!(matches!(err, TrainError::DegradedPlanRefused { .. }));

        let mut report_with_order = report;
        report_with_order.recommended_order = vec!["b1".to_string(), "b2".to_string()];
        let mut fifo_train = MergeQueueTrain::from_plan_report(
            &report_with_order,
            TrainConfig {
                fifo_fallback: true,
                ..TrainConfig::default()
            },
        )
        .expect("fifo_fallback must allow degraded plan");
        let actions = fifo_train.start();
        assert_eq!(
            actions.len(),
            1,
            "FIFO fallback must only submit 1 batch at a time"
        );
        assert_eq!(fifo_train.config().max_speculative_batches, 1);
        assert_eq!(fifo_train.config().pfd, 0);
    }

    #[test]
    fn out_of_order_downstream_pass_cancels_upstream_and_lands_both() {
        let mut train = MergeQueueTrain::from_batches(
            "base-ooo",
            vec![mk_batch(0, &["b1"]), mk_batch(1, &["b2"])],
            TrainConfig::default(),
        )
        .expect("train init");

        let initial = train.start();
        assert_eq!(initial.len(), 2);

        // Job 2 finishes first and passes!
        let actions = train
            .handle_event(TrainEvent::JobFinished {
                job_id: 2,
                outcome: JobOutcome::Pass,
            })
            .expect("job 2 pass");

        assert!(actions
            .iter()
            .any(|a| matches!(a, TrainAction::CancelJob { job_id: 1, .. })));
        assert_eq!(
            train.landed_targets(),
            &["b1".to_string(), "b2".to_string()]
        );
        assert!(train.is_complete());
    }
}
