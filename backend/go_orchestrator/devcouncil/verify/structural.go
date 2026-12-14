package verify

import (
	"context"
	"errors"
	"fmt"
	"path"
	"sort"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// StructuralClient is the subset of *devmap.Client required by the multi-query
// structural diagnostics adapter.
type StructuralClient interface {
	Status(ctx context.Context) (*devmap.Status, error)
	Dead(ctx context.Context) (devmap.DeadResult, error)
	Clones(ctx context.Context, opts devmap.ClonesOptions) (*devmap.ClonesResult, error)
	StructuralManifest(ctx context.Context) (*devmap.ManifestDiagnostics, error)
}

// StructuralOptions controls how EvaluateStructural emits findings.
type StructuralOptions struct {
	// Advisory marks all structural gaps as non-blocking (Blocking: false).
	Advisory bool
	// CloneMinNodes optionally raises the clone AST node floor.
	CloneMinNodes int
}

// StructuralReport is the optional sidecar metadata summary emitted in
// verification and PR gate JSON artifacts (never contract-level provenance).
type StructuralReport struct {
	Available        bool                       `json:"available"`
	GenerationID     int                        `json:"generation_id,omitempty"`
	Degraded         bool                       `json:"degraded"`
	DegradedReasons  []string                   `json:"degraded_reasons,omitempty"`
	GenerationDrift  bool                       `json:"generation_drift,omitempty"`
	FallbackUsed     bool                       `json:"fallback_used,omitempty"`
	FallbackNotice   string                     `json:"fallback_notice,omitempty"`
	ScopedFiles      int                        `json:"scoped_files"`
	UnwiredFiles     int                        `json:"unwired_files"`
	DeadSymbols      int                        `json:"dead_symbols"`
	StrandedClusters int                        `json:"stranded_clusters"`
	DuplicateGroups  int                        `json:"duplicate_groups"`
	StructuralBloat  int                        `json:"structural_bloat"`
	Excluded         *devmap.ExcludedPopulation `json:"excluded,omitempty"`
}

// EvaluateStructural runs existing DevMap queries (status, dead, clones,
// manifest) and aggregates structural diagnostics scoped to scopedFiles
// (changed or planned files).
//
// Read-only: never modifies or deletes files or symbols.
// Fail-safe on drift: if the DevMap store identity or generation changes
// between sequential calls, inconsistent snapshots are discarded and the
// report is marked degraded with a clear degraded reason.
func EvaluateStructural(
	ctx context.Context,
	client StructuralClient,
	taskID string,
	scopedFiles []string,
	opts StructuralOptions,
) ([]Gap, StructuralReport) {
	scope := normalizeScopedFiles(scopedFiles)
	report := StructuralReport{
		ScopedFiles: len(scope),
	}
	if client == nil || len(scope) == 0 {
		return nil, report
	}

	before, err := client.Status(ctx)
	if err != nil {
		report.Degraded = true
		report.DegradedReasons = append(report.DegradedReasons, "devmap structural status unavailable: "+err.Error())
		return nil, report
	}
	if before == nil || before.GenerationID <= 0 || before.NodeCount <= 0 {
		report.Degraded = true
		report.DegradedReasons = append(report.DegradedReasons, "devmap structural check skipped: index has no committed generation with symbols")
		return nil, report
	}
	if before.DegradedReason != nil && *before.DegradedReason != "" {
		report.Degraded = true
		report.DegradedReasons = append(report.DegradedReasons, "devmap index degraded: "+*before.DegradedReason)
	}
	report.Available = true
	report.GenerationID = before.GenerationID

	// 1. Dead symbols & dead clusters.
	deadRes, deadErr := client.Dead(ctx)
	if deadErr != nil {
		if errors.Is(deadErr, devmap.ErrGenerationDrift) {
			return driftAbort(report, deadErr)
		}
		report.Degraded = true
		report.DegradedReasons = append(report.DegradedReasons, "devmap dead query failed: "+deadErr.Error())
	} else {
		if err := devmap.CheckGenerationMatch(before, deadRes.Index); err != nil {
			return driftAbort(report, err)
		}
		report.Excluded = deadRes.Excluded
		if len(deadRes.Degraded) > 0 {
			report.Degraded = true
			report.DegradedReasons = append(report.DegradedReasons, deadRes.Degraded...)
		}
	}

	// 2. Duplicate code (clones).
	clonesRes, clonesErr := client.Clones(ctx, devmap.ClonesOptions{MinNodes: opts.CloneMinNodes})
	if clonesErr != nil {
		if errors.Is(clonesErr, devmap.ErrGenerationDrift) {
			return driftAbort(report, clonesErr)
		}
		report.Degraded = true
		report.DegradedReasons = append(report.DegradedReasons, "devmap clones query failed: "+clonesErr.Error())
	} else if clonesRes != nil {
		if err := devmap.CheckGenerationMatch(before, clonesRes.Index); err != nil {
			return driftAbort(report, err)
		}
		if len(clonesRes.Degraded) > 0 {
			report.Degraded = true
			report.DegradedReasons = append(report.DegradedReasons, clonesRes.Degraded...)
		}
	}

	// 3. Manifest-derived unwired_candidates, unreachable_files, and graph_intel.
	manifestRes, manifestErr := client.StructuralManifest(ctx)
	if manifestErr != nil {
		if errors.Is(manifestErr, devmap.ErrGenerationDrift) {
			return driftAbort(report, manifestErr)
		}
		report.Degraded = true
		report.DegradedReasons = append(report.DegradedReasons, "devmap structural manifest failed: "+manifestErr.Error())
	} else if manifestRes != nil {
		if err := devmap.CheckGenerationMatch(before, manifestRes.Index); err != nil {
			return driftAbort(report, err)
		}
		if len(manifestRes.Degraded) > 0 {
			report.Degraded = true
			report.DegradedReasons = append(report.DegradedReasons, manifestRes.Degraded...)
		}
	}

	// Final snapshot verification across the entire multi-query batch.
	after, afterErr := client.Status(ctx)
	if afterErr != nil {
		report.Degraded = true
		report.DegradedReasons = append(report.DegradedReasons, "devmap post-query status check failed: "+afterErr.Error())
		return nil, report
	}
	if err := devmap.CheckGenerationMatch(before, after); err != nil {
		return driftAbort(report, err)
	}

	blocking := !opts.Advisory
	var gaps []Gap

	// Map unwired_candidates -> unwired_file gaps.
	if manifestErr == nil && manifestRes != nil {
		unwiredSeen := make(map[string]struct{})
		for _, rawPath := range manifestRes.UnwiredCandidates {
			p := normalizeRelPath(rawPath)
			if _, ok := scope[p]; !ok {
				continue
			}
			if _, dup := unwiredSeen[p]; dup {
				continue
			}
			unwiredSeen[p] = struct{}{}
			report.UnwiredFiles++
			gaps = append(gaps, Gap{
				ID:             StableGapID(taskID, "UNWIRED-"+p),
				Severity:       "medium",
				GapType:        "unwired_file",
				TaskID:         taskID,
				Description:    fmt.Sprintf("Changed file %s has no production importers or wiring in the DevMap graph.", p),
				Evidence:       []string{p, "source: devmap.manifest.unwired_candidates"},
				RecommendedFix: fmt.Sprintf("Import or register %s from its intended production caller, or remove it if intentionally unused.", p),
				Blocking:       blocking,
				File:           filePtr(p),
			})
		}
	}

	// Map dead symbols -> dead_symbol gaps.
	if deadErr == nil {
		deadSeen := make(map[string]struct{})
		for _, item := range deadRes.Items {
			if item.IsExempt {
				continue
			}
			p := normalizeRelPath(item.FilePath)
			if _, ok := scope[p]; !ok {
				continue
			}
			key := p + "::" + item.Name
			if _, dup := deadSeen[key]; dup {
				continue
			}
			deadSeen[key] = struct{}{}
			report.DeadSymbols++
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "DEAD-"+key),
				Severity: "medium",
				GapType:  "dead_symbol",
				TaskID:   taskID,
				Description: fmt.Sprintf("Unreferenced symbol %s in %s (confidence %.2f).",
					item.Name, p, item.Confidence),
				Evidence: []string{
					p,
					"symbol: " + item.Name,
					fmt.Sprintf("confidence: %.2f", item.Confidence),
				},
				RecommendedFix: fmt.Sprintf("Call or register %s in %s from its intended caller, or remove it if unused.", item.Name, p),
				Blocking:       blocking,
				File:           filePtr(p),
			})
		}
	}

	// Map dead_clusters and unreachable_files -> stranded_code gaps.
	strandedSeen := make(map[string]struct{})
	if deadErr == nil {
		for _, cluster := range deadRes.DeadClusters {
			matched := matchingClusterFiles(cluster.Members, scope)
			if len(matched) == 0 {
				continue
			}
			primary := matched[0]
			key := fmt.Sprintf("cluster:%d:%s", cluster.ClusterID, primary)
			if _, dup := strandedSeen[key]; dup {
				continue
			}
			strandedSeen[key] = struct{}{}
			report.StrandedClusters++
			evidence := []string{
				primary,
				fmt.Sprintf("cluster_id: %d", cluster.ClusterID),
				fmt.Sprintf("cluster_size: %d", cluster.Size),
			}
			if cluster.Reason != "" {
				evidence = append(evidence, "reason: "+cluster.Reason)
			}
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, fmt.Sprintf("STRANDED-CLUSTER-%d-%s", cluster.ClusterID, primary)),
				Severity: "medium",
				GapType:  "stranded_code",
				TaskID:   taskID,
				Description: fmt.Sprintf("Dead symbol cluster #%d (%d symbol(s)) touches changed file %s with no external callers.",
					cluster.ClusterID, cluster.Size, primary),
				Evidence:       evidence,
				RecommendedFix: fmt.Sprintf("Restore the caller/import that keeps %s live, or remove the stranded component if intentionally unused.", primary),
				Blocking:       blocking,
				File:           filePtr(primary),
			})
		}
	}
	if manifestErr == nil && manifestRes != nil {
		for _, rawPath := range manifestRes.UnreachableFiles {
			p := normalizeRelPath(rawPath)
			if _, ok := scope[p]; !ok {
				continue
			}
			key := "file:" + p
			if _, dup := strandedSeen[key]; dup {
				continue
			}
			strandedSeen[key] = struct{}{}
			report.StrandedClusters++
			gaps = append(gaps, Gap{
				ID:             StableGapID(taskID, "STRANDED-FILE-"+p),
				Severity:       "medium",
				GapType:        "stranded_code",
				TaskID:         taskID,
				Description:    fmt.Sprintf("Every declared symbol in changed file %s sits in an unreachable dead cluster.", p),
				Evidence:       []string{p, "source: devmap.manifest.unreachable_files"},
				RecommendedFix: fmt.Sprintf("Wire %s into a live caller or remove the stranded module if intentionally unused.", p),
				Blocking:       blocking,
				File:           filePtr(p),
			})
		}
	}

	// Map clones -> duplicate_code gaps.
	if clonesErr == nil && clonesRes != nil {
		cloneSeen := make(map[string]struct{})
		for _, grp := range clonesRes.Groups {
			var matchedMember *devmap.CloneMember
			for i := range grp.Members {
				m := &grp.Members[i]
				if _, ok := scope[normalizeRelPath(m.FilePath)]; ok {
					matchedMember = m
					break
				}
			}
			if matchedMember == nil {
				continue
			}
			p := normalizeRelPath(matchedMember.FilePath)
			key := fmt.Sprintf("%s:%x:%s", strings.ToLower(grp.Kind), grp.Signature, p)
			if _, dup := cloneSeen[key]; dup {
				continue
			}
			cloneSeen[key] = struct{}{}
			report.DuplicateGroups++
			var linePtr *int
			if matchedMember.SpanStart > 0 {
				ln := matchedMember.SpanStart
				linePtr = &ln
			}
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "CLONE-"+strconv.FormatUint(grp.Signature, 16)+"-"+p),
				Severity: "low",
				GapType:  "duplicate_code",
				TaskID:   taskID,
				Description: fmt.Sprintf("%s duplicate symbol body (%d members, %d AST nodes) involving %s in %s.",
					grp.Kind, len(grp.Members)+grp.MembersOmitted, grp.MinNodes, matchedMember.SymbolName, p),
				Evidence: []string{
					p,
					"symbol: " + matchedMember.SymbolName,
					fmt.Sprintf("clone_kind: %s", strings.ToLower(grp.Kind)),
					fmt.Sprintf("min_nodes: %d", grp.MinNodes),
				},
				RecommendedFix: fmt.Sprintf("Extract shared logic for %s in %s to eliminate duplicate code, or document why the copy is intentional.", matchedMember.SymbolName, p),
				Blocking:       blocking,
				File:           filePtr(p),
				Line:           linePtr,
			})
		}
	}

	// Map graph_intel (god_nodes, circular_imports, hotspots) -> structural_bloat gaps.
	if manifestErr == nil && manifestRes != nil {
		bloatSeen := make(map[string]struct{})
		for _, gn := range manifestRes.GraphIntel.GodNodes {
			p := normalizeRelPath(gn.Path)
			if _, ok := scope[p]; !ok {
				continue
			}
			key := "god:" + p + "::" + gn.Name
			if _, dup := bloatSeen[key]; dup {
				continue
			}
			bloatSeen[key] = struct{}{}
			report.StructuralBloat++
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "BLOAT-GOD-"+p+"-"+gn.Name),
				Severity: "low",
				GapType:  "structural_bloat",
				TaskID:   taskID,
				Description: fmt.Sprintf("High-coupling god node %s in %s (degree=%d, fan_in=%d, fan_out=%d).",
					gn.Name, p, gn.Degree, gn.FanIn, gn.FanOut),
				Evidence: []string{
					p,
					"symbol: " + gn.Name,
					fmt.Sprintf("degree: %d (fan_in=%d, fan_out=%d)", gn.Degree, gn.FanIn, gn.FanOut),
				},
				RecommendedFix: fmt.Sprintf("Reduce fan-in/fan-out of %s in %s by decomposing responsibilities.", gn.Name, p),
				Blocking:       blocking,
				File:           filePtr(p),
			})
		}
		for _, cyc := range manifestRes.GraphIntel.CircularImports {
			matched := matchingPaths(cyc.Nodes, scope)
			if len(matched) == 0 {
				continue
			}
			primary := matched[0]
			sortedNodes := append([]string(nil), cyc.Nodes...)
			sort.Strings(sortedNodes)
			key := "cycle:" + strings.Join(sortedNodes, "->")
			if _, dup := bloatSeen[key]; dup {
				continue
			}
			bloatSeen[key] = struct{}{}
			report.StructuralBloat++
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "BLOAT-CYCLE-"+primary+"-"+strconv.Itoa(cyc.Length)),
				Severity: "medium",
				GapType:  "structural_bloat",
				TaskID:   taskID,
				Description: fmt.Sprintf("Circular import cycle (%d file(s)) involves changed file %s.",
					cyc.Length, primary),
				Evidence: []string{
					primary,
					"cycle: " + strings.Join(sortedNodes, " -> "),
				},
				RecommendedFix: fmt.Sprintf("Break the circular import involving %s by introducing a shared interface or lower-level package.", primary),
				Blocking:       blocking,
				File:           filePtr(primary),
			})
		}
		for _, hs := range manifestRes.GraphIntel.Hotspots {
			p := normalizeRelPath(hs.Path)
			if _, ok := scope[p]; !ok {
				continue
			}
			key := "hotspot:" + p
			if _, dup := bloatSeen[key]; dup {
				continue
			}
			bloatSeen[key] = struct{}{}
			report.StructuralBloat++
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "BLOAT-HOTSPOT-"+p),
				Severity: "low",
				GapType:  "structural_bloat",
				TaskID:   taskID,
				Description: fmt.Sprintf("Changed file %s is a high-churn coupling hotspot (churn=%d, fan_in=%d, score=%.2f).",
					p, hs.Churn, hs.FanIn, hs.Score),
				Evidence: []string{
					p,
					fmt.Sprintf("hotspot: churn=%d fan_in=%d score=%.2f", hs.Churn, hs.FanIn, hs.Score),
				},
				RecommendedFix: fmt.Sprintf("Consider isolating changes or splitting high-churn responsibilities in %s.", p),
				Blocking:       blocking,
				File:           filePtr(p),
			})
		}
	}

	report.DegradedReasons = dedupSorted(report.DegradedReasons)
	return gaps, report
}

func driftAbort(report StructuralReport, err error) ([]Gap, StructuralReport) {
	report.Degraded = true
	report.GenerationDrift = true
	report.DegradedReasons = append(report.DegradedReasons,
		"devmap_generation_drift: "+err.Error()+"; inconsistent structural snapshot discarded")
	report.DegradedReasons = dedupSorted(report.DegradedReasons)
	return nil, report
}

func normalizeScopedFiles(files []string) map[string]struct{} {
	out := make(map[string]struct{}, len(files))
	for _, f := range files {
		p := normalizeRelPath(f)
		if p != "" && p != "." {
			out[p] = struct{}{}
		}
	}
	return out
}

func normalizeRelPath(p string) string {
	p = strings.TrimSpace(strings.ReplaceAll(p, "\\", "/"))
	if p == "" {
		return ""
	}
	p = path.Clean(p)
	p = strings.TrimPrefix(p, "./")
	return p
}

func matchingClusterFiles(members []string, scope map[string]struct{}) []string {
	seen := make(map[string]struct{})
	var out []string
	for _, member := range members {
		filePart := member
		if idx := strings.Index(member, "::"); idx >= 0 {
			filePart = member[:idx]
		}
		p := normalizeRelPath(filePart)
		if _, ok := scope[p]; !ok {
			continue
		}
		if _, dup := seen[p]; dup {
			continue
		}
		seen[p] = struct{}{}
		out = append(out, p)
	}
	sort.Strings(out)
	return out
}

func matchingPaths(nodes []string, scope map[string]struct{}) []string {
	seen := make(map[string]struct{})
	var out []string
	for _, n := range nodes {
		p := normalizeRelPath(n)
		if _, ok := scope[p]; !ok {
			continue
		}
		if _, dup := seen[p]; dup {
			continue
		}
		seen[p] = struct{}{}
		out = append(out, p)
	}
	sort.Strings(out)
	return out
}

func dedupSorted(items []string) []string {
	if len(items) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(items))
	out := make([]string, 0, len(items))
	for _, item := range items {
		if item == "" {
			continue
		}
		if _, ok := seen[item]; ok {
			continue
		}
		seen[item] = struct{}{}
		out = append(out, item)
	}
	sort.Strings(out)
	return out
}
