//! Where each answer type keeps its `Response`s, so one exit can stamp them all.
//!
//! `StoreQueryEngine::exit` writes the store's freshness verdict onto every
//! `Response` an answer holds. This is the only place that knows the shape of
//! each answer. There is deliberately no blanket impl: a method that returns a
//! new type through `exit` fails to compile until the type lists its parts.

use crate::evidence::EvidencePack;
use crate::model::{
    AffectedTestsReport, BlastRadius, CloneReport, ExploreReport, IndexState, LayeredImpact,
    LiteralReport, Neighbors, RecoveryAction, Response, SkeletonReport, SourceFreshness,
};

pub(super) trait StoreVerdict {
    fn stamp(&mut self, verdict: &SourceFreshness);
    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>);
}

fn apply_health(
    current_state: &mut IndexState,
    current_recovery: &mut Option<RecoveryAction>,
    state: IndexState,
    recovery: Option<&RecoveryAction>,
) {
    // Preserve an already-specific non-Ready state (e.g. Unbuilt from the
    // pre-query readiness gate) rather than overwriting it with Ready.
    if *current_state == IndexState::Ready || state != IndexState::Ready {
        *current_state = state;
        *current_recovery = if state.is_ready() {
            None
        } else {
            recovery.cloned().or_else(|| current_recovery.clone())
        };
    } else if current_state.is_ready() {
        *current_recovery = None;
    }
}

impl<T> StoreVerdict for Response<T> {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.source_freshness = verdict.clone();
        self.sync_completeness();
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        apply_health(
            &mut self.index_state,
            &mut self.recovery_action,
            state,
            recovery,
        );
    }
}

impl StoreVerdict for BlastRadius {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        for target in &self.unmatched_targets {
            self.layers
                .completeness
                .push_unmatched_target(target.clone());
        }
        let mut nodes_omitted = 0u32;
        for layer in &self.layers.items {
            nodes_omitted = nodes_omitted.saturating_add(layer.nodes_omitted);
        }
        if nodes_omitted > 0 || self.seeds_omitted > 0 {
            self.layers.completeness.cap_truncation.truncated = true;
            if nodes_omitted > 0 {
                self.layers.completeness.cap_truncation.nodes_omitted = Some(nodes_omitted);
            }
        }
        self.layers.stamp(verdict);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.layers.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for Vec<Neighbors> {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        for neighbors in self {
            neighbors.callers.stamp(verdict);
            neighbors.callees.stamp(verdict);
        }
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        for neighbors in self {
            neighbors.callers.stamp_index_health(state, recovery);
            neighbors.callees.stamp_index_health(state, recovery);
        }
    }
}

impl StoreVerdict for LayeredImpact {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.edges.stamp(verdict);
        self.blast_radius.stamp(verdict);
        self.edges
            .completeness
            .merge(&self.blast_radius.layers.completeness);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.edges.stamp_index_health(state, recovery);
        self.blast_radius.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for ExploreReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.definitions.stamp(verdict);
        for definition in &mut self.definitions.items {
            definition.callers.stamp(verdict);
            definition.callees.stamp(verdict);
        }
        self.blast_radius.stamp(verdict);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.definitions.stamp_index_health(state, recovery);
        for definition in &mut self.definitions.items {
            definition.callers.stamp_index_health(state, recovery);
            definition.callees.stamp_index_health(state, recovery);
        }
        self.blast_radius.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for AffectedTestsReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.tests.stamp(verdict);
        self.blast_radius.stamp(verdict);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.tests.stamp_index_health(state, recovery);
        self.blast_radius.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for CloneReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.groups.stamp(verdict);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.groups.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for crate::model::BloatReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.oversized_symbols.stamp(verdict);
        self.god_files.stamp(verdict);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.oversized_symbols.stamp_index_health(state, recovery);
        self.god_files.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for crate::model::GraphIntelReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.god_nodes.stamp(verdict);
        self.circular_imports.stamp(verdict);
        self.hotspots.stamp(verdict);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.god_nodes.stamp_index_health(state, recovery);
        self.circular_imports.stamp_index_health(state, recovery);
        self.hotspots.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for SkeletonReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.source_freshness = verdict.clone();
        self.completeness.staleness.fresh = verdict.fresh;
        self.completeness.staleness.generation_id = verdict.generation_id;
        self.completeness.staleness.reason = verdict.reason.clone();
        self.completeness.staleness.verified_age_ms = verdict.verified_age_ms;
        if self.truncated {
            self.completeness.cap_truncation.truncated = true;
            self.completeness.cap_truncation.budget_truncated = Some(true);
            let hidden = self.total.saturating_sub(self.shown);
            if hidden > 0 {
                self.completeness.cap_truncation.hidden = Some(hidden);
            }
        }
        if let crate::model::ResolutionAvailability::Unavailable { ref reason } = self.resolution {
            self.completeness.resolution =
                crate::model::ResolutionState::unavailable(reason.clone());
        }
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        apply_health(
            &mut self.index_state,
            &mut self.recovery_action,
            state,
            recovery,
        );
    }
}

impl StoreVerdict for LiteralReport {
    fn stamp(&mut self, _verdict: &SourceFreshness) {}

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        apply_health(
            &mut self.index_state,
            &mut self.recovery_action,
            state,
            recovery,
        );
    }
}

impl StoreVerdict for EvidencePack {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.source_freshness = verdict.clone();
        self.related_tests.stamp(verdict);
        self.completeness.staleness.fresh = verdict.fresh;
        self.completeness.staleness.generation_id = verdict.generation_id;
        self.completeness.staleness.reason = verdict.reason.clone();
        self.completeness.staleness.verified_age_ms = verdict.verified_age_ms;
        if self.truncated || self.hidden > 0 {
            self.completeness.cap_truncation.truncated = true;
            self.completeness.cap_truncation.budget_truncated = Some(true);
            if self.hidden > 0 {
                self.completeness.cap_truncation.hidden = Some(self.hidden);
            }
        }
        if let Some(ref gap) = self.coverage_gap {
            self.completeness.push_coverage_gap(gap.clone());
        }
        if let crate::model::ResolutionAvailability::Unavailable { ref reason } = self.resolution {
            self.completeness.resolution =
                crate::model::ResolutionState::unavailable(reason.clone());
        }
        self.completeness.merge(&self.related_tests.completeness);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.related_tests.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for crate::model::PreviewReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.broken_callers.stamp(verdict);
        self.completeness.merge(&self.broken_callers.completeness);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.broken_callers.stamp_index_health(state, recovery);
    }
}

impl StoreVerdict for crate::architecture::ArchitectureReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.source_freshness = verdict.clone();
    }

    /// The architecture report holds no `Response` and carries no
    /// `index_state` of its own; an index with no persisted generation is
    /// reported through `ArchitectureReport::unavailable` instead.
    fn stamp_index_health(&mut self, _state: IndexState, _recovery: Option<&RecoveryAction>) {}
}

impl StoreVerdict for crate::model::DiagnosticsReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.source_freshness = verdict.clone();
        self.dead.stamp(verdict);
        self.clones.stamp(verdict);
    }

    fn stamp_index_health(&mut self, state: IndexState, recovery: Option<&RecoveryAction>) {
        self.dead.stamp_index_health(state, recovery);
        self.clones.stamp_index_health(state, recovery);
    }
}
