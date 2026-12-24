package verify

import (
	"fmt"
	"path"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// Structured degradation codes for DevMap structural diagnostics.
// Fixed vocabulary so downstream PR gate renderers never leak raw stderr or source text.
const (
	DegradedDiagnosticsUnavailable            = "diagnostics_unavailable"
	DegradedDiagnosticsDeadIncomplete         = "diagnostics_dead_incomplete"
	DegradedDiagnosticsDeadClustersIncomplete = "diagnostics_dead_clusters_incomplete"
	DegradedDiagnosticsDeadTruncated          = "diagnostics_dead_truncated"
	DegradedDiagnosticsUnwiredIncomplete      = "diagnostics_unwired_incomplete"
	DegradedDiagnosticsClonesIncomplete       = "diagnostics_clones_incomplete"
	DegradedDiagnosticsGraphIntelIncomplete   = "diagnostics_graph_intel_incomplete"
)

// StructuralEvalResult holds the canonical gaps, fail-closed degraded
// signals, and summary report produced from one DevMap diagnostics envelope.
type StructuralEvalResult struct {
	Gaps            []Gap
	Degraded        []RangeDegraded
	DegradedReasons []string
	Report          StructuralReport
}

// ObservationFacts projects a StructuralReport into the canonical
// `devmap.diagnostics.*` observation fact keys consumed by `rust/dc-evidence`.
// Returns nil when r is nil.
func (r *StructuralReport) ObservationFacts() map[string]any {
	if r == nil {
		return nil
	}
	var genID any
	if r.GenerationID > 0 {
		genID = r.GenerationID
	}
	reasons := make([]string, len(r.DegradedReasons))
	copy(reasons, r.DegradedReasons)
	return map[string]any{
		"devmap.diagnostics.schema_version":      1,
		"devmap.diagnostics.generation_id":       genID,
		"devmap.diagnostics.dead_symbol_count":   r.DeadSymbols,
		"devmap.diagnostics.dead_cluster_count":  r.StrandedClusters,
		"devmap.diagnostics.unwired_file_count":  r.UnwiredFiles,
		"devmap.diagnostics.clone_group_count":   r.DuplicateGroups,
		"devmap.diagnostics.bloat_finding_count": r.StructuralBloat,
		"devmap.diagnostics.incomplete":          r.Degraded || !r.Available,
		"devmap.diagnostics.degraded_reasons":    reasons,
	}
}

// EvaluateStructuralDiagnostics converts a DevMap diagnostics envelope into
// canonical read-only verification gaps and fail-closed degraded reasons.
//
// Invariants:
//   - Strictly read-only: never modifies, deletes, or rewrites files or symbols.
//   - Scoped to scopePaths when non-empty so unrelated legacy debt does not
//     block a task or pull request.
//   - Fails closed: if diagErr != nil or any diagnostic pass reports
//     walk_incomplete, dead_clusters_incomplete, truncation, incomplete_reason,
//     or hotspots_computed == false, a degraded signal is recorded instead of
//     treating an empty list as a clean pass.
//   - Respects gateMode ("off" skips, "advisory" marks all gaps non-blocking,
//     "enforce" marks high-confidence unwired_file, dead_symbol, and
//     stranded_code gaps blocking while keeping duplicate_code and
//     structural_bloat advisory).
func EvaluateStructuralDiagnostics(
	taskID string,
	diag *devmap.Diagnostics,
	diagErr error,
	scopePaths []string,
	gateMode string,
) StructuralEvalResult {
	mode := strings.ToLower(strings.TrimSpace(gateMode))
	if mode == "off" {
		return StructuralEvalResult{}
	}
	enforce := mode == "enforce"

	scopeSet := normalizeScopePaths(scopePaths)
	out := StructuralEvalResult{
		Report: StructuralReport{
			ScopedFiles: len(scopeSet),
		},
	}
	addDegraded := func(code, detail string) {
		out.Degraded = append(out.Degraded, RangeDegraded{
			Code:   code,
			Detail: detail,
		})
		reason := code
		if detail != "" {
			reason = code + ": " + detail
		}
		out.DegradedReasons = append(out.DegradedReasons, reason)
		out.Report.Degraded = true
		out.Report.DegradedReasons = append(out.Report.DegradedReasons, reason)
	}

	if diagErr != nil {
		addDegraded(DegradedDiagnosticsUnavailable, diagErr.Error())
		return out
	}
	if diag == nil {
		return out
	}
	if strings.Contains(string(diag.Resolution), "Unavailable") {
		addDegraded(DegradedDiagnosticsUnavailable, "devmap diagnostics resolution unavailable")
		return out
	}

	out.Report.Available = true
	if diag.GenerationID != nil {
		out.Report.GenerationID = *diag.GenerationID
	}
	out.Report.Excluded = diag.Dead.Excluded

	inScope := func(p string) bool {
		if len(scopeSet) == 0 {
			return true
		}
		norm := normalizeSlashPath(p)
		for _, s := range scopeSet {
			if norm == s || strings.HasPrefix(norm, s+"/") {
				return true
			}
		}
		return false
	}

	// Fail-closed completeness checks across all four diagnostic passes.
	if strings.TrimSpace(diag.Dead.WalkIncomplete) != "" {
		addDegraded(DegradedDiagnosticsDeadIncomplete, diag.Dead.WalkIncomplete)
	}
	if strings.TrimSpace(diag.Dead.DeadClustersIncomplete) != "" {
		addDegraded(DegradedDiagnosticsDeadClustersIncomplete, diag.Dead.DeadClustersIncomplete)
	}
	if diag.Dead.DeadClustersTruncated > 0 || diag.Dead.Truncated {
		addDegraded(
			DegradedDiagnosticsDeadTruncated,
			fmt.Sprintf("dead items truncated=%t, dead_clusters_truncated=%d", diag.Dead.Truncated, diag.Dead.DeadClustersTruncated),
		)
	}
	if strings.TrimSpace(diag.Unwired.IncompleteReason) != "" {
		addDegraded(DegradedDiagnosticsUnwiredIncomplete, diag.Unwired.IncompleteReason)
	}
	if strings.TrimSpace(diag.Clones.Groups.WalkIncomplete) != "" || diag.Clones.Groups.Truncated {
		detail := diag.Clones.Groups.WalkIncomplete
		if detail == "" {
			detail = fmt.Sprintf("clones truncated (hidden=%d)", diag.Clones.Groups.Hidden)
		}
		addDegraded(DegradedDiagnosticsClonesIncomplete, detail)
	}
	gi := diag.GraphIntel
	if strings.TrimSpace(gi.IncompleteReason) != "" ||
		!gi.HotspotsComputed ||
		gi.GodNodesTruncated ||
		gi.CircularImportsTruncated ||
		gi.HotspotsTruncated ||
		gi.HotspotsChurnTruncated {
		var parts []string
		if gi.IncompleteReason != "" {
			parts = append(parts, gi.IncompleteReason)
		}
		if !gi.HotspotsComputed {
			reason := gi.HotspotsUnavailableReason
			if reason == "" {
				reason = "hotspots_computed=false"
			}
			parts = append(parts, reason)
		}
		if gi.GodNodesTruncated {
			parts = append(parts, "god_nodes truncated")
		}
		if gi.CircularImportsTruncated {
			parts = append(parts, "circular_imports truncated")
		}
		if gi.HotspotsTruncated {
			parts = append(parts, "hotspots truncated")
		}
		if gi.HotspotsChurnTruncated {
			parts = append(parts, "hotspots churn truncated")
		}
		addDegraded(DegradedDiagnosticsGraphIntelIncomplete, strings.Join(parts, "; "))
	}

	// 1. Unwired files -> unwired_file
	unwiredPaths := append([]string(nil), diag.Unwired.Paths...)
	sort.Strings(unwiredPaths)
	for _, p := range unwiredPaths {
		if !inScope(p) {
			continue
		}
		out.Report.UnwiredFiles++
		out.Gaps = append(out.Gaps, Gap{
			ID:             StableGapID(taskID, "UNWIRED-"+p),
			Severity:       "high",
			GapType:        "unwired_file",
			TaskID:         taskID,
			Description:    fmt.Sprintf("File %s has no production inbound imports or wiring evidence.", p),
			Evidence:       []string{p},
			RecommendedFix: "Import or register " + p + " from its intended non-test caller, or verify whether it should be an entry point.",
			Blocking:       enforce,
			File:           filePtr(p),
		})
	}

	// 2. Dead symbols -> dead_symbol
	for _, sym := range diag.Dead.Items {
		if sym.IsExempt || !inScope(sym.FilePath) {
			continue
		}
		out.Report.DeadSymbols++
		confident := aboveUnconfirmedTier(sym.Confidence)
		severity := "medium"
		if confident {
			severity = "high"
		}
		evidence := []string{
			sym.FilePath,
			"symbol:" + sym.Name,
			fmt.Sprintf("confidence:%.2f", sym.Confidence),
		}
		if sym.ExemptionReason != nil && *sym.ExemptionReason != "" {
			evidence = append(evidence, "note:"+*sym.ExemptionReason)
		}
		var linePtr *int
		if sym.Evidence != nil && sym.Evidence.FirstLine != nil && *sym.Evidence.FirstLine > 0 {
			l := *sym.Evidence.FirstLine
			linePtr = &l
		}
		out.Gaps = append(out.Gaps, Gap{
			ID:             StableGapID(taskID, "DEAD-"+sym.FilePath+"::"+sym.Name),
			Severity:       severity,
			GapType:        "dead_symbol",
			TaskID:         taskID,
			Description:    fmt.Sprintf("Symbol %s in %s has no discovered callers (confidence %.2f).", sym.Name, sym.FilePath, sym.Confidence),
			Evidence:       evidence,
			RecommendedFix: fmt.Sprintf("Call or register %s from the code that needs it, or review whether it is intentionally unused.", sym.Name),
			Blocking:       enforce && confident,
			File:           filePtr(sym.FilePath),
			Line:           linePtr,
		})
	}

	// 3. Abandoned dead clusters -> stranded_code
	for _, cluster := range diag.Dead.DeadClusters {
		matchedFile := ""
		for _, member := range cluster.Members {
			file := member
			if idx := strings.Index(member, "::"); idx >= 0 {
				file = member[:idx]
			}
			if inScope(file) {
				matchedFile = file
				break
			}
		}
		if matchedFile == "" {
			continue
		}
		out.Report.StrandedClusters++
		confident := aboveUnconfirmedTier(cluster.Confidence)
		severity := "medium"
		if confident {
			severity = "high"
		}
		evidence := []string{
			matchedFile,
			fmt.Sprintf("cluster_id:%d", cluster.ClusterID),
			fmt.Sprintf("size:%d", cluster.Size),
		}
		if cluster.Reason != "" {
			evidence = append(evidence, "reason:"+cluster.Reason)
		}
		out.Gaps = append(out.Gaps, Gap{
			ID:             StableGapID(taskID, fmt.Sprintf("STRANDED-%d-%s", cluster.ClusterID, matchedFile)),
			Severity:       severity,
			GapType:        "stranded_code",
			TaskID:         taskID,
			Description:    fmt.Sprintf("Abandoned symbol cycle (%d symbols, cluster %d) touching %s is unreachable from outside.", cluster.Size, cluster.ClusterID, matchedFile),
			Evidence:       evidence,
			RecommendedFix: "Restore the import or call that keeps this component reachable, or review whether the stranded component is intentionally unused.",
			Blocking:       enforce && confident,
			File:           filePtr(matchedFile),
		})
	}

	// 4. Duplicate bodies -> duplicate_code (advisory)
	for _, group := range diag.Clones.Groups.Items {
		matchedFile := ""
		for _, member := range group.Members {
			if inScope(member.FilePath) {
				matchedFile = member.FilePath
				break
			}
		}
		if matchedFile == "" {
			continue
		}
		out.Report.DuplicateGroups++
		evidence := []string{
			matchedFile,
			fmt.Sprintf("clone_kind:%s", strings.ToLower(group.Kind)),
			fmt.Sprintf("members:%d", len(group.Members)),
			fmt.Sprintf("min_nodes:%d", group.MinNodes),
		}
		out.Gaps = append(out.Gaps, Gap{
			ID:             StableGapID(taskID, fmt.Sprintf("CLONE-%x-%s", group.Signature, matchedFile)),
			Severity:       "medium",
			GapType:        "duplicate_code",
			TaskID:         taskID,
			Description:    fmt.Sprintf("Duplicated %s symbol body (%d members, %d nodes) involving %s.", strings.ToLower(group.Kind), len(group.Members), group.MinNodes, matchedFile),
			Evidence:       evidence,
			RecommendedFix: "Extract shared logic or consolidate duplicated symbol bodies in " + matchedFile + ", or document why duplication is intentional.",
			Blocking:       false,
			File:           filePtr(matchedFile),
		})
	}

	// 5. Graph intelligence -> structural_bloat (advisory)
	for _, cycle := range gi.CircularImports {
		matchedFile := ""
		for _, node := range cycle.Nodes {
			if inScope(node) {
				matchedFile = node
				break
			}
		}
		if matchedFile == "" {
			continue
		}
		out.Report.StructuralBloat++
		out.Gaps = append(out.Gaps, Gap{
			ID:             StableGapID(taskID, "BLOAT-CYCLE-"+matchedFile+"-"+strings.Join(cycle.Nodes, ",")),
			Severity:       "medium",
			GapType:        "structural_bloat",
			TaskID:         taskID,
			Description:    fmt.Sprintf("Circular import of length %d involves %s.", cycle.Length, matchedFile),
			Evidence:       append([]string{matchedFile, fmt.Sprintf("cycle_length:%d", cycle.Length)}, cycle.Nodes...),
			RecommendedFix: "Break the circular import involving " + matchedFile + " by extracting shared types or inverting a dependency.",
			Blocking:       false,
			File:           filePtr(matchedFile),
		})
	}
	for _, node := range gi.GodNodes {
		if !inScope(node.Path) {
			continue
		}
		out.Report.StructuralBloat++
		out.Gaps = append(out.Gaps, Gap{
			ID:             StableGapID(taskID, "BLOAT-GOD-"+node.ID),
			Severity:       "low",
			GapType:        "structural_bloat",
			TaskID:         taskID,
			Description:    fmt.Sprintf("Symbol %s in %s is a heavily-connected hub (degree %d, fan-in %d, fan-out %d).", node.Name, node.Path, node.Degree, node.FanIn, node.FanOut),
			Evidence:       []string{node.Path, fmt.Sprintf("degree:%d", node.Degree), fmt.Sprintf("fan_in:%d", node.FanIn), fmt.Sprintf("fan_out:%d", node.FanOut)},
			RecommendedFix: "Review coupling around " + node.Path + " and consider decomposing responsibilities.",
			Blocking:       false,
			File:           filePtr(node.Path),
		})
	}
	for _, spot := range gi.Hotspots {
		if !inScope(spot.Path) {
			continue
		}
		out.Report.StructuralBloat++
		out.Gaps = append(out.Gaps, Gap{
			ID:             StableGapID(taskID, "BLOAT-HOTSPOT-"+spot.Path),
			Severity:       "low",
			GapType:        "structural_bloat",
			TaskID:         taskID,
			Description:    fmt.Sprintf("File %s is a high churn-coupling hotspot (churn %d, fan-in %d, score %.2f).", spot.Path, spot.Churn, spot.FanIn, spot.Score),
			Evidence:       []string{spot.Path, fmt.Sprintf("churn:%d", spot.Churn), fmt.Sprintf("fan_in:%d", spot.FanIn), fmt.Sprintf("score:%.2f", spot.Score)},
			RecommendedFix: "Review high-churn, high-fan-in coupling in " + spot.Path + " and add targeted tests or narrow interfaces.",
			Blocking:       false,
			File:           filePtr(spot.Path),
		})
	}

	return out
}

// unconfirmedDeadTier is the confidence DevMap gives a dead-code row it could
// not confirm (UNPROVEN_TIER_CONFIDENCE and DEAD_CLUSTER_QUALIFIED_CONFIDENCE
// in rust/devmap-analyze). Rows at or below it are reported but never block.
const unconfirmedDeadTier float32 = 0.4

// aboveUnconfirmedTier compares in 32 bits because DevMap does: its 0.4 decodes
// into a float64 as 0.4000000059604645, which is greater than the float64 0.4.
func aboveUnconfirmedTier(confidence float64) bool {
	return float32(confidence) > unconfirmedDeadTier
}

func normalizeScopePaths(paths []string) []string {
	if len(paths) == 0 {
		return nil
	}
	out := make([]string, 0, len(paths))
	for _, p := range paths {
		norm := normalizeSlashPath(p)
		if norm != "" && norm != "." {
			out = append(out, norm)
		}
	}
	sort.Strings(out)
	return out
}

func normalizeSlashPath(p string) string {
	p = strings.TrimSpace(strings.ReplaceAll(p, "\\", "/"))
	p = strings.TrimPrefix(p, "./")
	p = strings.TrimSuffix(p, "/")
	if p == "" {
		return ""
	}
	return path.Clean(p)
}
