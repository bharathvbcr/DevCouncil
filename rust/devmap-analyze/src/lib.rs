pub mod clones;
pub mod clustering;
pub mod dead_clusters;
pub mod dead_tier;
pub mod graph_intel;
pub mod liveness;
pub mod model;
pub mod pdg;
// The producer for `pdg`: source in, `FunctionPdgInput` out. Behind `parse`,
// because it needs a grammar — the whole module, not only its entry point:
// the sink table and its helpers have no reader without one, and left outside
// the gate they were four warnings the embedder shape carried for nobody.
#[cfg(feature = "parse")]
pub mod pdgsrc;
pub mod record_identity;
pub mod resolution_rate;
pub mod scoping;
pub mod traversal;

pub use scoping::*;

pub use clones::{
    candidates_from_extractions, clone_coverage, clone_signatures_under, group_clones,
    path_is_under, CloneCandidate, CloneCoverage, CloneGroup, CloneKind, CloneMember, CloneSummary,
};
pub use clustering::{detect_communities, CommunityDetection};
pub use dead_clusters::{
    dead_clusters, DeadClusterReport, DeadClusterScan, DEAD_CLUSTER_CAP, DEAD_CLUSTER_CONFIDENCE,
    DEAD_CLUSTER_MEMBER_CAP, DEAD_CLUSTER_QUALIFIED_CONFIDENCE,
};
pub use graph_intel::{
    graph_intel, FileChurn, GodNode, GraphIntel, Hotspot, ImportCycle, GOD_NODE_CAP, HOTSPOT_CAP,
    IMPORT_CYCLE_CAP,
};
pub use liveness::{
    analyze_liveness, analyze_liveness_with_coverage, confident_tier_eligible,
    confident_tier_unproven_reason, earned_confident_tier, exempt_symbol_names, exemption_token,
    extraction_coverage, extraction_gaps, language_can_reference, partial_parse_severity,
    DiscoveryCoverage, ExtractionCoverage, ExtractionGap, ExtractionGapEntry, LivenessOutcome,
    CALL_BLIND_REASON, CONFIDENT_TIER_ELIGIBLE, CONFIDENT_TIER_UNPROVEN,
    COVERAGE_LOSS_CONFIDENCE_CAP, COVERAGE_LOSS_REASON, EXPORTED_NOT_EXAMINED_REASON,
    EXPORTED_UNREFERENCED, EXTERNAL_SUPERTYPE, FILE_EXEMPT_REASON, GO_BUILD_VARIANT_REASON,
    GO_STD_INTERFACE_REASON, GO_TYPE_MENTION_REASON, GO_VALUE_MENTION_REASON,
    HIGHEST_DEGRADED_CONFIDENCE, NAMESPACE_READ_UNEXTRACTED, OBJECT_LITERAL_MEMBER,
    UNPROVEN_TIER_CONFIDENCE, UNRESOLVED_NAMESAKE_REASON, VISIBILITY_TOKENS,
};
pub use model::*;
pub use pdg::*;
pub use resolution_rate::{resolution_rate, LanguageResolution, Permille, ResolutionRate};
pub use traversal::*;

use devmap_extract::model::*;
use devmap_resolve::model::*;

/// Analyse a corpus that was handed to us directly, with no discovery step.
///
/// Correct for callers that build their own `extractions` — the single-file
/// preview path, and tests. A caller that walked a tree must use
/// [`analyze_with_discovery`] instead and pass what discovery refused, or the
/// summary will report full coverage of a corpus it never fully saw.
pub fn analyze(extractions: &[Extraction], resolution: &ResolutionResult) -> AnalysisSummary {
    analyze_with_discovery(extractions, resolution, DiscoveryCoverage::none())
}

/// Analyse a corpus, told what discovery refused before extraction saw it.
///
/// The refusal count cannot be recovered from `extractions`: a file discovery
/// turned away has no `Extraction` at all. That is why the gap survived the fix
/// which closed the parse-failure half of the same rule — every check was
/// computed from the slice, and the slice is exactly what the missing files are
/// missing from.
pub fn analyze_with_discovery(
    extractions: &[Extraction],
    resolution: &ResolutionResult,
    discovery: DiscoveryCoverage,
) -> AnalysisSummary {
    let discovery_refused_files = discovery.refused_files();
    let over_limit_files = discovery.over_limit_files();
    let liveness = analyze_liveness_with_coverage(extractions, resolution, discovery);
    let dead_symbols = liveness.reports;
    let detection = detect_communities(extractions, resolution);
    let clone_coverage = clone_coverage(extractions);
    let budget_reason = resolution_budget_reason(resolution);
    let oversized_reason = liveness.dead_clusters.incomplete_reason();
    let corpus_wide =
        detection.degraded.is_some() || budget_reason.is_some() || oversized_reason.is_some();
    let status = match combine_reasons(
        combine_reasons(
            combine_reasons(
                detection.degraded.clone(),
                liveness.coverage.degraded_reason(),
            ),
            budget_reason,
        ),
        oversized_reason,
    ) {
        None => AnalysisStatus::Ok,
        Some(reason) => AnalysisStatus::Partial { reason },
    };
    let partial_causes = matches!(status, AnalysisStatus::Partial { .. }).then(|| PartialCauses {
        parse_failed: liveness.coverage.parse_failed_files,
        pattern_recovered: liveness.coverage.pattern_recovered_files,
        call_blind: liveness.coverage.call_blind_files,
        over_limit: liveness.coverage.over_limit_files,
        partial_charged: liveness.coverage.partial_parse_files,
        discovery_refused: discovery_refused_files,
        corpus_wide,
    });

    let total_symbols = extractions.iter().map(|e| e.symbols.len()).sum();

    let mut dead_clusters = liveness.dead_clusters;
    let degraded = !liveness.coverage.is_complete();
    for cluster in &mut dead_clusters.clusters {
        cluster.confidence = liveness
            .coverage
            .cap_cluster(cluster.confidence, cluster.size);
        if degraded {
            cluster.reason.push_str(
                " — but call extraction did not cover every file, and one \
                 missed call edge into this component makes the whole \
                 finding wrong",
            );
        }
    }

    AnalysisSummary {
        total_files: extractions.len(),
        total_symbols,
        total_edges: resolution.edges.len(),
        dead_symbols,
        communities: detection.communities,
        status,
        partial_causes,
        unresolved_calls: resolution.unresolved.len(),
        clone_coverage,
        discovery_refused_files,
        over_limit_files,
        resolution_rate: crate::resolution_rate::resolution_rate(extractions, resolution),
        dead_clusters,
    }
}

/// Why the resolution itself is incomplete, or `None` when no budget cut it.
///
/// One sentence per exceeded budget, from the same
/// [`devmap_resolve::ResolutionBudgetGap::describe`] the stored coverage-gap row
/// and the build's stderr line use, so the three cannot word the loss
/// differently.
fn resolution_budget_reason(resolution: &ResolutionResult) -> Option<String> {
    let gaps = resolution.budget_gaps();
    if gaps.is_empty() {
        return None;
    }
    let sentences: Vec<String> = gaps.iter().map(|gap| gap.describe()).collect();
    Some(format!(
        "resolution was capped by a budget, so some ambiguous call sites carry a partial \
         candidate list or none: {}",
        sentences.join("; ")
    ))
}

/// Join two "why this answer is qualified" reasons, keeping `None` when
/// neither fired.
///
/// `None` is load-bearing: here it is the only value that produces
/// `AnalysisStatus::Ok`, and therefore `graph_degraded: false` and
/// `analysis_status: "ok"`. A clean corpus whose partition converged must
/// still report exactly that, or the flag stops meaning anything.
///
/// Concatenated rather than ranked, and public for the same reason: a reader
/// acting on a degraded answer needs every reason it holds, not the first one
/// that happened to fire, and the query layer qualifies its dead-symbol
/// answers with exactly this pair-of-reasons shape.
pub fn combine_reasons(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (None, None) => None,
        (Some(reason), None) | (None, Some(reason)) => Some(reason),
        (Some(first), Some(second)) => Some(format!("{first}; {second}")),
    }
}
