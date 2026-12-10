//! Where each answer type keeps its `Response`s, so one exit can stamp them all.
//!
//! `StoreQueryEngine::exit` writes the store's freshness verdict onto every
//! `Response` an answer holds. This is the only place that knows the shape of
//! each answer. There is deliberately no blanket impl: a method that returns a
//! new type through `exit` fails to compile until the type lists its parts.

use crate::evidence::EvidencePack;
use crate::model::{
    AffectedTestsReport, BlastRadius, CloneReport, ExploreReport, LayeredImpact, Neighbors,
    Response, SkeletonReport, SourceFreshness,
};

pub(super) trait StoreVerdict {
    fn stamp(&mut self, verdict: &SourceFreshness);
}

impl<T> StoreVerdict for Response<T> {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.source_freshness = verdict.clone();
        self.sync_completeness();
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
}

impl StoreVerdict for Vec<Neighbors> {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        for neighbors in self {
            neighbors.callers.stamp(verdict);
            neighbors.callees.stamp(verdict);
        }
    }
}

impl StoreVerdict for LayeredImpact {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.edges.stamp(verdict);
        self.blast_radius.stamp(verdict);
        self.edges.completeness.merge(&self.blast_radius.layers.completeness);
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
}

impl StoreVerdict for AffectedTestsReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.tests.stamp(verdict);
        self.blast_radius.stamp(verdict);
        self.tests.completeness.merge(&self.blast_radius.layers.completeness);
    }
}

impl StoreVerdict for CloneReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.groups.stamp(verdict);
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
            self.completeness.resolution = crate::model::ResolutionState::unavailable(reason.clone());
        }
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
            self.completeness.resolution = crate::model::ResolutionState::unavailable(reason.clone());
        }
        self.completeness.merge(&self.related_tests.completeness);
    }
}

impl StoreVerdict for crate::model::PreviewReport {
    fn stamp(&mut self, verdict: &SourceFreshness) {
        self.broken_callers.stamp(verdict);
        self.completeness.merge(&self.broken_callers.completeness);
    }
}
