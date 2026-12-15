package prgate

import (
	"context"
	"fmt"
	"path"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// Graph enrichment notice codes (non-degrading).
const (
	NoticeGraphEnrichCapped       = "graph_enrich_capped"
	NoticeGraphEnrichTimeout      = "graph_enrich_timeout"
	NoticeGraphEnrichQueryFailed  = "graph_enrich_query_failed"
	NoticeGraphPreviewUnavailable = "graph_preview_unavailable"
)

// EnrichInput configures bounded DevMap graph enrichment after `dm.Blast`.
type EnrichInput struct {
	Client *devmap.Client
	Blast  *devmap.Blast
	// Detail controls output privacy ("paths" default vs "symbols").
	Detail string
	// Budget overrides the token budget per enrichment query (defaults to
	// DefaultGraphBudget).
	Budget int
	// Timeout bounds total wall-clock time across all enrichment queries.
	Timeout time.Duration
	// ReadBaseFile reads the merge-base content of a modified repository path
	// for `devmap preview`. Optional; if nil, preview is skipped with a notice.
	ReadBaseFile func(ctx context.Context, repoPath string) (string, error)
}

// ComputeEnrichTimeout returns a bounded enrichment timeout slice derived from
// the overall PR Gate timeout, capped at DefaultGraphEnrichTimeout (30s).
func ComputeEnrichTimeout(totalTimeout time.Duration) time.Duration {
	if totalTimeout <= 0 {
		return DefaultGraphEnrichTimeout
	}
	slice := totalTimeout / 4
	if slice > DefaultGraphEnrichTimeout {
		return DefaultGraphEnrichTimeout
	}
	if slice < 5*time.Second {
		if totalTimeout < 5*time.Second {
			return totalTimeout
		}
		return 5 * time.Second
	}
	return slice
}

// EnrichGraph runs bounded `Neighbors`, `Deps`, `Dead`, and `Preview` queries
// over a warm DevMap client. Failures, caps, and timeouts emit structured
// non-degrading NoticeItems and never weaken core fail-closed verdicts.
func EnrichGraph(ctx context.Context, in EnrichInput) *GraphEnrichment {
	detail := BlastDetailPaths
	if in.Detail == BlastDetailSymbols {
		detail = BlastDetailSymbols
	}

	out := &GraphEnrichment{
		Enabled:         true,
		Detail:          detail,
		BrokenCallers:   []GraphBrokenCaller{},
		Neighbors:       []GraphNeighborSummary{},
		CrossModuleDeps: []GraphModuleEdge{},
		DeadSymbols:     []GraphDeadSymbol{},
		Notices:         []NoticeItem{},
	}

	if in.Client == nil || in.Blast == nil {
		return out
	}

	timeout := in.Timeout
	if timeout <= 0 {
		timeout = DefaultGraphEnrichTimeout
	}
	enrichCtx, cancel := context.WithTimeout(devmap.WithCall(ctx), timeout)
	defer cancel()

	// Configure a scoped client sharing the warm session with the enrichment
	// budget and timeout so we never mutate the caller's Client settings.
	dm := in.Client.WarmSession()
	defer func() { _ = dm.Close() }()
	if in.Budget > 0 {
		dm.Budget = in.Budget
	} else if dm.Budget <= 0 {
		dm.Budget = DefaultGraphBudget
	}
	if dm.Timeout <= 0 || dm.Timeout > timeout {
		dm.Timeout = timeout
	}

	changedSet := make(map[string]struct{}, len(in.Blast.ChangedFiles))
	changedReadable := make([]string, 0, len(in.Blast.ChangedFiles))
	modifiedFiles := make([]string, 0, len(in.Blast.ChangedFiles))
	for _, f := range in.Blast.ChangedFiles {
		if err := gitrev.CheckRepoPath(f.Path); err != nil {
			continue
		}
		changedSet[f.Path] = struct{}{}
		if f.Status != "deleted" && f.Status != "binary" && f.Status != "unreadable" {
			changedReadable = append(changedReadable, f.Path)
		}
		if f.Status == "modified" {
			modifiedFiles = append(modifiedFiles, f.Path)
		}
	}
	sort.Strings(changedReadable)
	sort.Strings(modifiedFiles)

	timedOut := false
	checkTimeout := func() bool {
		if enrichCtx.Err() != nil {
			if !timedOut {
				timedOut = true
				out.Truncated = true
				out.Notices = append(out.Notices, NoticeItem{
					Code:    NoticeGraphEnrichTimeout,
					Message: "DevMap graph enrichment reached its time budget; partial call-graph details reported.",
				})
			}
			return true
		}
		return false
	}

	// 1. Neighbors (depth 1, max 16 targets) for top seeds sorted by changed_lines.
	if !checkTimeout() && len(in.Blast.Seeds) > 0 {
		enrichNeighbors(enrichCtx, dm, in.Blast.Seeds, detail, out, checkTimeout)
	}

	// 2. Deps for changed files (bounded).
	if !checkTimeout() && len(changedReadable) > 0 {
		enrichDeps(enrichCtx, dm, changedReadable, out, checkTimeout)
	}

	// 3. Dead symbols filtered strictly to changed files.
	if !checkTimeout() && len(changedSet) > 0 {
		enrichDead(enrichCtx, dm, changedSet, detail, out, checkTimeout)
	}

	// 4. Preview for modified files (bounded).
	if !checkTimeout() && len(modifiedFiles) > 0 && in.ReadBaseFile != nil {
		enrichPreview(enrichCtx, dm, modifiedFiles, detail, in.ReadBaseFile, out, checkTimeout)
	}

	out.Notices = sortNoticeItems(out.Notices)
	return out
}

func enrichNeighbors(
	ctx context.Context,
	dm *devmap.Client,
	seeds []devmap.BlastSeed,
	detail string,
	out *GraphEnrichment,
	checkTimeout func() bool,
) {
	sorted := make([]devmap.BlastSeed, 0, len(seeds))
	for _, s := range seeds {
		if err := gitrev.CheckRepoPath(s.FilePath); err != nil || s.QualifiedName == "" {
			continue
		}
		sorted = append(sorted, s)
	}
	if len(sorted) == 0 {
		return
	}
	sort.Slice(sorted, func(i, j int) bool {
		if sorted[i].ChangedLines != sorted[j].ChangedLines {
			return sorted[i].ChangedLines > sorted[j].ChangedLines
		}
		if sorted[i].FilePath != sorted[j].FilePath {
			return sorted[i].FilePath < sorted[j].FilePath
		}
		return sorted[i].QualifiedName < sorted[j].QualifiedName
	})

	if len(sorted) > MaxEnrichNeighborTargets {
		out.Truncated = true
		out.Notices = append(out.Notices, NoticeItem{
			Code:    NoticeGraphEnrichCapped,
			Message: fmt.Sprintf("DevMap neighbors enrichment capped to top %d of %d changed symbol(s).", MaxEnrichNeighborTargets, len(sorted)),
		})
		sorted = sorted[:MaxEnrichNeighborTargets]
	}

	targets := make([]string, 0, len(sorted))
	targetToFile := make(map[string]string, len(sorted))
	for _, s := range sorted {
		if _, dup := targetToFile[s.QualifiedName]; dup {
			continue
		}
		targets = append(targets, s.QualifiedName)
		targetToFile[s.QualifiedName] = s.FilePath
	}
	if len(targets) == 0 {
		return
	}
	out.NeighborTargetsQueried = len(targets)

	res, err := dm.Neighbors(ctx, 1, targets...)
	if err != nil {
		if !checkTimeout() {
			out.Notices = append(out.Notices, NoticeItem{
				Code:    NoticeGraphEnrichQueryFailed,
				Message: "DevMap neighbors query could not complete; call-graph neighbor summary omitted.",
			})
		}
		return
	}

	if detail == BlastDetailPaths {
		type fileAgg struct {
			callers int
			callees int
			hidden  int
		}
		byFile := make(map[string]*fileAgg)
		for _, entry := range res.Items {
			rawFile := targetToFile[entry.Target]
			if rawFile == "" {
				if idx := strings.Index(entry.Target, "::"); idx > 0 {
					rawFile = entry.Target[:idx]
				}
			}
			if rawFile == "" || gitrev.CheckRepoPath(rawFile) != nil {
				continue
			}
			safeFile := redactSecretPath(rawFile)
			agg := byFile[safeFile]
			if agg == nil {
				agg = &fileAgg{}
				byFile[safeFile] = agg
			}
			agg.callers += len(entry.Callers.Items)
			agg.callees += len(entry.Callees.Items)
			agg.hidden += entry.Callers.Hidden + entry.Callees.Hidden
		}
		for safeFile, agg := range byFile {
			out.Neighbors = append(out.Neighbors, GraphNeighborSummary{
				FilePath:     safeFile,
				CallersCount: agg.callers,
				CalleesCount: agg.callees,
				HiddenEdges:  agg.hidden,
			})
		}
	} else {
		for _, entry := range res.Items {
			rawFile := targetToFile[entry.Target]
			if rawFile == "" {
				if idx := strings.Index(entry.Target, "::"); idx > 0 {
					rawFile = entry.Target[:idx]
				}
			}
			if rawFile == "" || gitrev.CheckRepoPath(rawFile) != nil {
				continue
			}
			safeFile := redactSecretPath(rawFile)
			targetName := entry.Target
			if policy.SecretPathSpelling(rawFile) {
				targetName = safeFile
			}
			out.Neighbors = append(out.Neighbors, GraphNeighborSummary{
				FilePath:     safeFile,
				Target:       targetName,
				CallersCount: len(entry.Callers.Items),
				CalleesCount: len(entry.Callees.Items),
				HiddenEdges:  entry.Callers.Hidden + entry.Callees.Hidden,
			})
		}
	}

	sort.Slice(out.Neighbors, func(i, j int) bool {
		if out.Neighbors[i].CallersCount != out.Neighbors[j].CallersCount {
			return out.Neighbors[i].CallersCount > out.Neighbors[j].CallersCount
		}
		if out.Neighbors[i].FilePath != out.Neighbors[j].FilePath {
			return out.Neighbors[i].FilePath < out.Neighbors[j].FilePath
		}
		return out.Neighbors[i].Target < out.Neighbors[j].Target
	})
}

func enrichDeps(
	ctx context.Context,
	dm *devmap.Client,
	files []string,
	out *GraphEnrichment,
	checkTimeout func() bool,
) {
	selected := files
	if len(selected) > MaxEnrichFiles {
		out.Truncated = true
		out.Notices = append(out.Notices, NoticeItem{
			Code:    NoticeGraphEnrichCapped,
			Message: fmt.Sprintf("DevMap deps enrichment capped to %d of %d changed file(s).", MaxEnrichFiles, len(selected)),
		})
		selected = selected[:MaxEnrichFiles]
	}

	type modEdgeKey struct {
		src string
		dst string
	}
	edgeCounts := make(map[modEdgeKey]int)
	failedCount := 0

	for _, f := range selected {
		if checkTimeout() {
			break
		}
		res, err := dm.Deps(ctx, f)
		if err != nil {
			if checkTimeout() {
				break
			}
			failedCount++
			continue
		}
		out.DepsFilesAnalyzed++
		for _, e := range res.Items {
			if gitrev.CheckRepoPath(e.SourceFile) != nil || gitrev.CheckRepoPath(e.TargetFile) != nil {
				continue
			}
			srcMod := moduleDir(redactSecretPath(e.SourceFile))
			dstMod := moduleDir(redactSecretPath(e.TargetFile))
			if srcMod == dstMod {
				continue
			}
			edgeCounts[modEdgeKey{src: srcMod, dst: dstMod}]++
		}
	}

	if failedCount > 0 {
		out.Notices = append(out.Notices, NoticeItem{
			Code:    NoticeGraphEnrichQueryFailed,
			Message: fmt.Sprintf("DevMap deps query failed on %d file(s); cross-module dependency summary is a lower bound.", failedCount),
		})
	}

	for k, cnt := range edgeCounts {
		out.CrossModuleDeps = append(out.CrossModuleDeps, GraphModuleEdge{
			SourceModule: k.src,
			TargetModule: k.dst,
			EdgeCount:    cnt,
		})
	}
	sort.Slice(out.CrossModuleDeps, func(i, j int) bool {
		if out.CrossModuleDeps[i].EdgeCount != out.CrossModuleDeps[j].EdgeCount {
			return out.CrossModuleDeps[i].EdgeCount > out.CrossModuleDeps[j].EdgeCount
		}
		if out.CrossModuleDeps[i].SourceModule != out.CrossModuleDeps[j].SourceModule {
			return out.CrossModuleDeps[i].SourceModule < out.CrossModuleDeps[j].SourceModule
		}
		return out.CrossModuleDeps[i].TargetModule < out.CrossModuleDeps[j].TargetModule
	})
}

func enrichDead(
	ctx context.Context,
	dm *devmap.Client,
	changedSet map[string]struct{},
	detail string,
	out *GraphEnrichment,
	checkTimeout func() bool,
) {
	res, err := dm.Dead(ctx)
	if err != nil {
		if !checkTimeout() {
			out.Notices = append(out.Notices, NoticeItem{
				Code:    NoticeGraphEnrichQueryFailed,
				Message: "DevMap dead-symbol query could not complete; newly dead symbol summary omitted.",
			})
		}
		return
	}

	if detail == BlastDetailPaths {
		type deadAgg struct {
			count  int
			exempt int
		}
		byFile := make(map[string]*deadAgg)
		for _, d := range res.Items {
			if _, ok := changedSet[d.FilePath]; !ok {
				continue
			}
			if gitrev.CheckRepoPath(d.FilePath) != nil {
				continue
			}
			safeFile := redactSecretPath(d.FilePath)
			agg := byFile[safeFile]
			if agg == nil {
				agg = &deadAgg{}
				byFile[safeFile] = agg
			}
			agg.count++
			if d.IsExempt {
				agg.exempt++
			}
		}
		for safeFile, agg := range byFile {
			out.DeadSymbols = append(out.DeadSymbols, GraphDeadSymbol{
				FilePath:    safeFile,
				Count:       agg.count,
				ExemptCount: agg.exempt,
			})
		}
	} else {
		for _, d := range res.Items {
			if _, ok := changedSet[d.FilePath]; !ok {
				continue
			}
			if gitrev.CheckRepoPath(d.FilePath) != nil {
				continue
			}
			safeFile := redactSecretPath(d.FilePath)
			symName := d.Name
			if policy.SecretPathSpelling(d.FilePath) {
				symName = ""
			}
			out.DeadSymbols = append(out.DeadSymbols, GraphDeadSymbol{
				FilePath:   safeFile,
				Symbol:     symName,
				Confidence: d.Confidence,
				IsExempt:   d.IsExempt,
				Count:      1,
			})
		}
	}

	sort.Slice(out.DeadSymbols, func(i, j int) bool {
		if out.DeadSymbols[i].Count != out.DeadSymbols[j].Count {
			return out.DeadSymbols[i].Count > out.DeadSymbols[j].Count
		}
		if out.DeadSymbols[i].FilePath != out.DeadSymbols[j].FilePath {
			return out.DeadSymbols[i].FilePath < out.DeadSymbols[j].FilePath
		}
		return out.DeadSymbols[i].Symbol < out.DeadSymbols[j].Symbol
	})
}

func enrichPreview(
	ctx context.Context,
	dm *devmap.Client,
	modifiedFiles []string,
	detail string,
	readBaseFile func(ctx context.Context, repoPath string) (string, error),
	out *GraphEnrichment,
	checkTimeout func() bool,
) {
	selected := modifiedFiles
	if len(selected) > MaxEnrichFiles {
		out.Truncated = true
		out.Notices = append(out.Notices, NoticeItem{
			Code:    NoticeGraphEnrichCapped,
			Message: fmt.Sprintf("DevMap preview enrichment capped to %d of %d modified file(s).", MaxEnrichFiles, len(selected)),
		})
		selected = selected[:MaxEnrichFiles]
	}

	type pathPair struct {
		caller string
		target string
	}
	pairAgg := make(map[pathPair]*GraphBrokenCaller)
	failedCount := 0
	unavailableCount := 0

	for _, f := range selected {
		if checkTimeout() {
			break
		}
		baseContent, err := readBaseFile(ctx, f)
		if err != nil {
			if checkTimeout() {
				break
			}
			failedCount++
			continue
		}
		if len(baseContent) > devmap.PreviewMaxSourceBytes {
			unavailableCount++
			continue
		}
		rep, err := dm.Preview(ctx, f, []byte(baseContent))
		if err != nil {
			if checkTimeout() {
				break
			}
			failedCount++
			continue
		}
		out.PreviewFilesAnalyzed++
		if !rep.DeltaAvailable {
			unavailableCount++
			continue
		}
		safeTarget := redactSecretPath(f)
		targetIsSecret := policy.SecretPathSpelling(f)
		for _, bc := range rep.BrokenCallers.Items {
			if gitrev.CheckRepoPath(bc.CallerFile) != nil {
				continue
			}
			safeCaller := redactSecretPath(bc.CallerFile)
			callerIsSecret := policy.SecretPathSpelling(bc.CallerFile)
			if detail == BlastDetailPaths {
				key := pathPair{caller: safeCaller, target: safeTarget}
				existing := pairAgg[key]
				if existing == nil {
					existing = &GraphBrokenCaller{
						CallerFile: safeCaller,
						TargetFile: safeTarget,
						Confidence: bc.Confidence,
					}
					pairAgg[key] = existing
				}
				existing.Count++
				if bc.Confidence > existing.Confidence {
					existing.Confidence = bc.Confidence
				}
			} else {
				callerSym := bc.CallerSymbol
				targetSym := bc.TargetSymbol
				if callerIsSecret {
					callerSym = safeCaller
				}
				if targetIsSecret {
					targetSym = safeTarget
				}
				out.BrokenCallers = append(out.BrokenCallers, GraphBrokenCaller{
					CallerFile:   safeCaller,
					CallerSymbol: callerSym,
					TargetFile:   safeTarget,
					TargetSymbol: targetSym,
					Confidence:   bc.Confidence,
					Count:        1,
				})
			}
		}
	}

	if detail == BlastDetailPaths {
		for _, item := range pairAgg {
			out.BrokenCallers = append(out.BrokenCallers, *item)
		}
	}

	if unavailableCount > 0 {
		out.Notices = append(out.Notices, NoticeItem{
			Code:    NoticeGraphPreviewUnavailable,
			Message: fmt.Sprintf("DevMap preview delta was unavailable for %d modified file(s); broken-caller list is a lower bound.", unavailableCount),
		})
	}
	if failedCount > 0 {
		out.Notices = append(out.Notices, NoticeItem{
			Code:    NoticeGraphEnrichQueryFailed,
			Message: fmt.Sprintf("DevMap preview query failed on %d modified file(s); broken-caller list is a lower bound.", failedCount),
		})
	}

	sort.Slice(out.BrokenCallers, func(i, j int) bool {
		if out.BrokenCallers[i].Count != out.BrokenCallers[j].Count {
			return out.BrokenCallers[i].Count > out.BrokenCallers[j].Count
		}
		if out.BrokenCallers[i].TargetFile != out.BrokenCallers[j].TargetFile {
			return out.BrokenCallers[i].TargetFile < out.BrokenCallers[j].TargetFile
		}
		if out.BrokenCallers[i].CallerFile != out.BrokenCallers[j].CallerFile {
			return out.BrokenCallers[i].CallerFile < out.BrokenCallers[j].CallerFile
		}
		if out.BrokenCallers[i].TargetSymbol != out.BrokenCallers[j].TargetSymbol {
			return out.BrokenCallers[i].TargetSymbol < out.BrokenCallers[j].TargetSymbol
		}
		return out.BrokenCallers[i].CallerSymbol < out.BrokenCallers[j].CallerSymbol
	})
}

func moduleDir(repoPath string) string {
	if repoPath == policy.WithheldSecretPath {
		return policy.WithheldSecretPath
	}
	dir := path.Dir(repoPath)
	if dir == "" || dir == "/" {
		return "."
	}
	return dir
}
