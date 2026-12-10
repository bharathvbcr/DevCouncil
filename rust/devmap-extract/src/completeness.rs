//! Unified graph-query completeness envelope.
//!
//! Canonical Rust owner of `backend/contracts/completeness.schema.json`.
//! Ungated (no `parse` feature dependency) so `devmap-query`, `dc-regress`,
//! `dc-regress-store`, and `devmap-cli` all share one wire type.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Unified completeness metadata carried by every graph query and blast report.
///
/// Mirrors `backend/contracts/completeness.schema.json` field-for-field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletenessEnvelope {
    pub staleness: CompletenessStaleness,
    pub cap_truncation: CapTruncation,
    pub graph_coverage_gaps: Vec<String>,
    pub call_blind_files: Vec<CallBlindFile>,
    pub unmatched_targets: Vec<String>,
    pub unresolved_namesakes: UnresolvedNamesakesSummary,
    pub resolution: ResolutionState,
}

impl Default for CompletenessEnvelope {
    fn default() -> Self {
        Self::clean()
    }
}

/// Index freshness and queue state for the generation behind this answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletenessStaleness {
    pub fresh: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantined_count: Option<u64>,
}

impl Default for CompletenessStaleness {
    fn default() -> Self {
        Self::unverified("whole-tree source freshness was not checked for this answer")
    }
}

impl CompletenessStaleness {
    pub fn unverified(reason: impl Into<String>) -> Self {
        Self {
            fresh: None,
            generation_id: None,
            reason: Some(reason.into()),
            verified_age_ms: None,
            pending_count: None,
            quarantined_count: None,
        }
    }

    pub fn verified(fresh: bool, generation_id: u32) -> Self {
        Self {
            fresh: Some(fresh),
            generation_id: Some(generation_id),
            reason: None,
            verified_age_ms: None,
            pending_count: None,
            quarantined_count: None,
        }
    }

    pub fn is_stale(&self) -> bool {
        self.fresh == Some(false)
            || self.pending_count.unwrap_or(0) > 0
            || self.quarantined_count.unwrap_or(0) > 0
    }
}

/// Benign budget, depth, or node caps that make an answer a lower bound
/// without indicating a broken or blind graph.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapTruncation {
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth_capped: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_capped: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nodes_omitted: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A file touched by the query whose language/parser has no call extractor.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CallBlindFile {
    pub path: String,
    pub language: String,
}

/// Summary of unresolved call sites sharing the target's bare name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedNamesakesSummary {
    pub present: bool,
    pub count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names_not_checked: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sites_omitted: Option<usize>,
}

/// Resolution availability state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionStatus {
    Available,
    Unavailable,
}

/// Whether symbol/edge resolution was available for this query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionState {
    pub status: ResolutionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Default for ResolutionState {
    fn default() -> Self {
        Self::available()
    }
}

impl ResolutionState {
    pub fn available() -> Self {
        Self {
            status: ResolutionStatus::Available,
            reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: ResolutionStatus::Unavailable,
            reason: Some(reason.into()),
        }
    }

    pub fn is_unavailable(&self) -> bool {
        self.status == ResolutionStatus::Unavailable
    }
}

impl CompletenessEnvelope {
    /// Construct a clean envelope with available resolution and no gaps.
    pub fn clean() -> Self {
        Self {
            staleness: CompletenessStaleness::default(),
            cap_truncation: CapTruncation::default(),
            graph_coverage_gaps: Vec::new(),
            call_blind_files: Vec::new(),
            unmatched_targets: Vec::new(),
            unresolved_namesakes: UnresolvedNamesakesSummary::default(),
            resolution: ResolutionState::available(),
        }
    }

    /// Construct an envelope representing an unavailable resolution.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        let mut env = Self::clean();
        env.resolution = ResolutionState::unavailable(reason);
        env
    }

    /// Construct an envelope representing cap/budget truncation alone.
    pub fn cap_truncated(reason: impl Into<String>) -> Self {
        let mut env = Self::clean();
        env.cap_truncation.truncated = true;
        env.cap_truncation.reason = Some(reason.into());
        env
    }

    /// Record a graph coverage gap (deduplicated).
    pub fn push_coverage_gap(&mut self, gap: impl Into<String>) {
        let gap = gap.into();
        if !gap.is_empty() && !self.graph_coverage_gaps.contains(&gap) {
            self.graph_coverage_gaps.push(gap);
        }
    }

    /// Record a call-blind file (deduplicated).
    pub fn push_call_blind_file(&mut self, path: impl Into<String>, language: impl Into<String>) {
        let entry = CallBlindFile {
            path: path.into(),
            language: language.into(),
        };
        if !entry.path.is_empty() && !self.call_blind_files.contains(&entry) {
            self.call_blind_files.push(entry);
        }
    }

    /// Record an unmatched target (deduplicated).
    pub fn push_unmatched_target(&mut self, target: impl Into<String>) {
        let target = target.into();
        if !target.is_empty() && !self.unmatched_targets.contains(&target) {
            self.unmatched_targets.push(target);
        }
    }

    /// True when graph gaps, call-blind files, unmatched targets, or unavailable
    /// resolution affect this answer (blocking / degraded signals).
    pub fn has_graph_gaps(&self) -> bool {
        !self.graph_coverage_gaps.is_empty()
            || !self.call_blind_files.is_empty()
            || !self.unmatched_targets.is_empty()
            || self.resolution.is_unavailable()
    }

    /// True when any completeness signal (cap truncation, graph gaps, staleness,
    /// or unresolved namesakes) is present.
    pub fn is_incomplete(&self) -> bool {
        self.cap_truncation.truncated
            || self.has_graph_gaps()
            || self.staleness.is_stale()
            || self.unresolved_namesakes.present
    }

    /// Merge another completeness envelope into `self`, preserving the worst
    /// completeness signal across both.
    pub fn merge(&mut self, other: &CompletenessEnvelope) {
        // Staleness: false outranks None outranks true.
        self.staleness.fresh = match (self.staleness.fresh, other.staleness.fresh) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (None, _) | (_, None) => None,
            (Some(true), Some(true)) => Some(true),
        };
        if self.staleness.generation_id.is_none() {
            self.staleness.generation_id = other.staleness.generation_id;
        }
        if self.staleness.reason.is_none() || other.staleness.fresh == Some(false) {
            if other.staleness.reason.is_some() {
                self.staleness.reason = other.staleness.reason.clone();
            }
        }
        if let Some(age) = other.staleness.verified_age_ms {
            self.staleness.verified_age_ms = Some(
                self.staleness
                    .verified_age_ms
                    .map_or(age, |cur| cur.max(age)),
            );
        }
        if let Some(p) = other.staleness.pending_count {
            self.staleness.pending_count = Some(
                self.staleness
                    .pending_count
                    .map_or(p, |cur| cur.max(p)),
            );
        }
        if let Some(q) = other.staleness.quarantined_count {
            self.staleness.quarantined_count = Some(
                self.staleness
                    .quarantined_count
                    .map_or(q, |cur| cur.max(q)),
            );
        }

        // Cap truncation
        self.cap_truncation.truncated |= other.cap_truncation.truncated;
        if other.cap_truncation.budget_truncated == Some(true) {
            self.cap_truncation.budget_truncated = Some(true);
        }
        if other.cap_truncation.depth_capped == Some(true) {
            self.cap_truncation.depth_capped = Some(true);
        }
        if other.cap_truncation.node_capped == Some(true) {
            self.cap_truncation.node_capped = Some(true);
        }
        if let Some(hidden) = other.cap_truncation.hidden {
            self.cap_truncation.hidden = Some(
                self.cap_truncation
                    .hidden
                    .unwrap_or(0)
                    .saturating_add(hidden),
            );
        }
        if let Some(omitted) = other.cap_truncation.nodes_omitted {
            self.cap_truncation.nodes_omitted = Some(
                self.cap_truncation
                    .nodes_omitted
                    .unwrap_or(0)
                    .saturating_add(omitted),
            );
        }
        if let Some(ref reason) = other.cap_truncation.reason {
            match &mut self.cap_truncation.reason {
                Some(existing) if !existing.contains(reason.as_str()) => {
                    existing.push_str("; ");
                    existing.push_str(reason);
                }
                None => self.cap_truncation.reason = Some(reason.clone()),
                _ => {}
            }
        }

        // Deduplicated lists
        let mut gaps: BTreeSet<String> = self.graph_coverage_gaps.iter().cloned().collect();
        for g in &other.graph_coverage_gaps {
            if gaps.insert(g.clone()) {
                self.graph_coverage_gaps.push(g.clone());
            }
        }
        let mut blind: BTreeSet<CallBlindFile> = self.call_blind_files.iter().cloned().collect();
        for f in &other.call_blind_files {
            if blind.insert(f.clone()) {
                self.call_blind_files.push(f.clone());
            }
        }
        self.call_blind_files.sort();
        let mut unmatched: BTreeSet<String> = self.unmatched_targets.iter().cloned().collect();
        for t in &other.unmatched_targets {
            if unmatched.insert(t.clone()) {
                self.unmatched_targets.push(t.clone());
            }
        }

        // Unresolved namesakes
        self.unresolved_namesakes.present |= other.unresolved_namesakes.present;
        self.unresolved_namesakes.count = self
            .unresolved_namesakes
            .count
            .saturating_add(other.unresolved_namesakes.count);
        if other.unresolved_namesakes.truncated == Some(true) {
            self.unresolved_namesakes.truncated = Some(true);
        }
        if let Some(n) = other.unresolved_namesakes.names_not_checked {
            self.unresolved_namesakes.names_not_checked = Some(
                self.unresolved_namesakes
                    .names_not_checked
                    .unwrap_or(0)
                    .saturating_add(n),
            );
        }
        if let Some(s) = other.unresolved_namesakes.sites_omitted {
            self.unresolved_namesakes.sites_omitted = Some(
                self.unresolved_namesakes
                    .sites_omitted
                    .unwrap_or(0)
                    .saturating_add(s),
            );
        }

        // Resolution: Unavailable outranks Available.
        if other.resolution.is_unavailable() {
            self.resolution.status = ResolutionStatus::Unavailable;
            if let Some(ref reason) = other.resolution.reason {
                match &mut self.resolution.reason {
                    Some(existing) if !existing.contains(reason.as_str()) => {
                        existing.push_str("; ");
                        existing.push_str(reason);
                    }
                    None => self.resolution.reason = Some(reason.clone()),
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialized_envelope_matches_contract_schema_required_keys() {
        let schema: serde_json::Value = serde_json::from_str(include_str!(
            "../../../backend/contracts/completeness.schema.json"
        ))
        .expect("completeness.schema.json must be valid JSON");

        let required: BTreeSet<String> = schema["required"]
            .as_array()
            .expect("required array")
            .iter()
            .map(|v| v.as_str().expect("string").to_string())
            .collect();

        let properties: BTreeSet<String> = schema["properties"]
            .as_object()
            .expect("properties object")
            .keys()
            .cloned()
            .collect();

        let env = CompletenessEnvelope::clean();
        let val = serde_json::to_value(&env).expect("serialize");
        let keys: BTreeSet<String> = val
            .as_object()
            .expect("object")
            .keys()
            .cloned()
            .collect();

        assert_eq!(keys, required, "serialized keys must match schema required");
        assert_eq!(keys, properties, "serialized keys must match schema properties");
    }

    #[test]
    fn merge_preserves_worst_signals() {
        let mut a = CompletenessEnvelope::clean();
        a.staleness = CompletenessStaleness::verified(true, 5);
        let mut b = CompletenessEnvelope::clean();
        b.staleness = CompletenessStaleness::verified(false, 5);
        b.cap_truncation.truncated = true;
        b.cap_truncation.depth_capped = Some(true);
        b.push_coverage_gap("3 unattributed calls");
        b.push_call_blind_file("src/foo.rb", "ruby");
        b.push_unmatched_target("missing::fn");
        b.resolution = ResolutionState::unavailable("no index");

        a.merge(&b);
        assert_eq!(a.staleness.fresh, Some(false));
        assert!(a.cap_truncation.truncated);
        assert_eq!(a.cap_truncation.depth_capped, Some(true));
        assert_eq!(a.graph_coverage_gaps, vec!["3 unattributed calls"]);
        assert_eq!(
            a.call_blind_files,
            vec![CallBlindFile {
                path: "src/foo.rb".into(),
                language: "ruby".into()
            }]
        );
        assert_eq!(a.unmatched_targets, vec!["missing::fn"]);
        assert!(a.resolution.is_unavailable());
        assert!(a.has_graph_gaps());
        assert!(a.is_incomplete());
    }
}
