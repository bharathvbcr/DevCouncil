package prgate

import (
	"fmt"
	"slices"
	"sort"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gating"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// FixedGapMessage returns the fixed, privacy-safe description for a gap_type.
// PR comments, SARIF message.text, and workflow annotations ONLY use these
// strings — never Gap.Description, Gap.Evidence, or Gap.RecommendedFix.
func FixedGapMessage(gapType string) string {
	switch gapType {
	case "security_risk":
		return "Potential secret or credential detected in added lines."
	case "stub_detected":
		return "Placeholder or stub implementation detected in added lines."
	case "stub_declared":
		return "Author-declared allow-stub marker present."
	case "assert_free_test":
		return "Added test contains no assertion."
	case "skipped_test":
		return "Added test is unconditionally skipped."
	case "runner_hijack":
		return "Potential test-runner bypass or hijack detected."
	case "lean_tcb":
		return "Lean 4 TCB soundness hole detected."
	case "low_substance":
		return "Diff has low substantive line ratio."
	case "diff_not_exercised":
		return "Added lines were not exercised by supplied coverage profile."
	case "architecture_drift":
		return "Changed symbol lies outside the planned DevMap dependency cone."
	case "rigor_check_unavailable":
		return "Required verification gate could not run."
	case GapTypeSymbolCollision:
		return "Changed symbol overlaps with an active branch claim in refs/notes/waylode-claims."
	case "breaking_symbol_removed":
		return "Removed symbol still has un-updated callers in the repository."
	case "breaking_signature_change":
		return "Changed symbol declaration has un-updated downstream callers."
	case "breaking_transitive_caller":
		return "Transitive downstream caller may be broken by declaration change."
	case "breaking_route_mismatch":
		return "API route response contract mismatch detected with downstream consumers."
	case "breaking_signature_changed":
		return "Changed symbol signature affects callers in the repository."
	case "api_shape_mismatch":
		return "API route handler response shape is missing fields read by consumers."
	case "unwired_file":
		return "Changed or added file is not imported or wired into production code."
	case "dead_symbol":
		return "Unreferenced symbol detected in changed files."
	case "stranded_code":
		return "Abandoned symbol cycle detected in changed files."
	case "duplicate_code":
		return "Duplicated symbol body detected in changed files."
	case "structural_bloat":
		return "Structural complexity, hotspot, or import cycle detected in changed files."
	case "merge_tree_conflict":
		return "3-way textual merge conflict detected against a sibling ref via git merge-tree."
	default:
		return "Verification finding detected."
	}
}

// FixedDegradedMessage returns the fixed, privacy-safe description for a
// verify.RangeDegraded or DevMap breaking-change degraded code.
func FixedDegradedMessage(code string) string {
	switch code {
	case verify.DegradedDiffTooLarge:
		return "Diff exceeded verification size cap; prioritized partial scan ran and unscanned paths remain."
	case verify.DegradedGitlinkMoved:
		return "Submodule gitlink changed; submodule commit range was not scanned."
	case verify.DegradedBinaryDiffSuppressed:
		return "Diff was suppressed as binary on a text path (possible .gitattributes -diff)."
	case verify.DegradedSensitivePathChanged:
		return "Sensitive configuration or workflow file changed; manual review required."
	case verify.DegradedStubASTFallback:
		return "Stub AST parser degraded on one or more files; weaker line checks used."
	case verify.DegradedBinarySecretScanSkipped:
		return "Secret scan could not read one or more binary files."
	case verify.DegradedCoverageNotMeasured:
		return "Diff coverage enforcement is enabled, but coverage was not measured."
	case DegradedCollisionCheckIncomplete:
		return "Cross-branch symbol collision check could not complete; claims in refs/notes/waylode-claims were not fully verified."
	case "store_schema_mismatch", "breaking_store_schema_mismatch":
		return "DevMap store schema version does not match breaking-change engine; rebuild index."
	case "breaking_check_unavailable":
		return "Breaking-change check could not run completely."
	case "git_rev_invalid", "git_diff_failed", "file_blob_unreadable", "caller_resolution_failed", "route_contract_check_failed":
		return "Breaking-change check degraded on repository or graph read."
	case "route_scan_incomplete":
		return FixedDiffCheckDegradedMessage(code)
	case "route_shape_unproven":
		return "A client reads a response field that a changed handler may no longer return; devmap breaking-check names the route and the field."
	case "preview_unavailable":
		return "DevMap preview check failed or timed out."
	case "preview_parse_failed":
		return "DevMap preview failed to parse one or more changed source files."
	case "preview_skipped_files":
		return "DevMap preview skipped one or more changed source files due to timeout or budget."
	case "shape_check_unavailable":
		return "DevMap API shape-check failed or timed out."
	case "shape_check_incomplete":
		return "DevMap API shape-check scan did not complete."
	case verify.DegradedDevMapConeIncomplete:
		return "DevMap symbol-cone traversal was incomplete; scope containment could not be verified."
	case verify.DegradedDiagnosticsUnavailable:
		return "DevMap structural diagnostics could not run or were unavailable."
	case verify.DegradedDiagnosticsDeadIncomplete:
		return "DevMap dead-symbol analysis was incomplete."
	case verify.DegradedDiagnosticsDeadClustersIncomplete:
		return "DevMap abandoned-cycle analysis was incomplete."
	case verify.DegradedDiagnosticsDeadTruncated:
		return "DevMap dead-code results were truncated by a cap."
	case verify.DegradedDiagnosticsUnwiredIncomplete:
		return "DevMap unwired-file analysis was incomplete."
	case verify.DegradedDiagnosticsClonesIncomplete:
		return "DevMap duplicate-code analysis was incomplete or truncated."
	case verify.DegradedDiagnosticsGraphIntelIncomplete:
		return "DevMap graph intelligence analysis was incomplete or truncated."
	case "merge_tree_failed":
		return "3-way git merge-tree check could not complete for one or more sibling refs."
	case "merge_queue_plan_degraded":
		return "DevMap merge-queue-plan degraded or could not verify; fall back to git merge-tree and FIFO ordering."
	default:
		return "Verification check degraded and could not run completely."
	}
}

// Evaluate combines range verification and blast qualification into a single
// deterministic, fail-closed Report.
func Evaluate(in EvalInput) Report {
	mode, modeErr := verify.NormalizeRangeMode(in.Mode)
	if modeErr != nil {
		return errorReport(in, "invalid_mode", "devcouncil pr-gate: invalid gate mode")
	}

	if mode == "off" {
		return Report{
			Schema:          SchemaVersion,
			Outcome:         OutcomeSkipped,
			ExitCode:        ExitPass,
			ShouldPost:      false,
			StatusContext:   StatusContext,
			Mode:            "off",
			BaseSHA:         in.BaseSHA,
			HeadSHA:         in.HeadSHA,
			MergeBaseSHA:    in.MergeBaseSHA,
			GatesRun:        []string{},
			Checks:          []CheckStatus{},
			Coverage:        CoverageSummary{Measured: false, Status: "not measured"},
			Blast:           BlastQualification{AffectedTests: []string{}, Degraded: []DegradedItem{}, Notices: []NoticeItem{}},
			Findings:        []FindingItem{},
			StubAllowed:     []StubAllowedItem{},
			Degraded:        []DegradedItem{},
			Notices:         []NoticeItem{},
			SensitivePaths:  []string{},
			DependencyPaths: []string{},
		}
	}

	if in.CheckoutMismatch {
		return errorReport(in, "checkout_head_mismatch", "devcouncil pr-gate: checked-out HEAD does not match PR head SHA")
	}

	if in.FullSuiteVerifiedSHA != "" {
		if !gitrev.IsSHA40(in.FullSuiteVerifiedSHA) || !gitrev.IsSHA40(in.HeadSHA) || in.FullSuiteVerifiedSHA != in.HeadSHA {
			return errorReport(in, "full_suite_head_mismatch", "devcouncil pr-gate: full-suite fallback SHA does not match PR head SHA")
		}
	}

	blastPolicy := BlastPolicy{
		StrictUnattributed:   in.StrictUnattributed,
		FullSuiteVerifiedSHA: in.FullSuiteVerifiedSHA,
	}
	blastQ := QualifyBlastWithPolicyAndMap(in.Blast, in.BlastErr, in.HeadSHA, blastPolicy, in.RepoMap)

	var structEval verify.StructuralEvalResult
	hasStructuralDiagnostics := in.Diagnostics != nil || in.DiagnosticsErr != nil
	if hasStructuralDiagnostics {
		structEval = verify.EvaluateStructuralDiagnostics("", in.Diagnostics, in.DiagnosticsErr, in.Range.ChangedFiles, mode)
	}

	allGaps := make([]verify.Gap, 0, len(in.Range.Gaps)+len(structEval.Gaps))
	allGaps = append(allGaps, in.Range.Gaps...)
	allGaps = append(allGaps, structEval.Gaps...)

	findings := make([]FindingItem, 0, len(allGaps))
	stubAllowed := make([]StubAllowedItem, 0, in.Range.StubAllowedCount)
	blockingCount := 0
	advisoryCount := 0
	hardSafetyCount := 0

	for _, g := range allGaps {
		path := ""
		if g.File != nil {
			path = *g.File
		}
		line := 0
		if g.Line != nil {
			line = *g.Line
		}
		if g.GapType == "stub_declared" {
			stubAllowed = append(stubAllowed, StubAllowedItem{
				Path: redactSecretPath(path),
				Line: line,
			})
		}
		item := FindingItem{
			ID:         g.ID,
			GapType:    g.GapType,
			Severity:   g.Severity,
			Blocking:   g.Blocking,
			HardSafety: gating.IsHardSafetyGap(g.GapType),
			Path:       redactSecretPath(path),
			Line:       line,
			Message:    FixedGapMessage(g.GapType),
		}
		// Only carry dcverify's already-redacted evidence on security_risk
		// findings for JSON consumers, bounded and withheld on secret paths.
		if g.GapType == "security_risk" && !policy.SecretPathSpelling(path) && len(g.Evidence) > 0 {
			item.EvidenceRedacted = boundUTF8(g.Evidence[0], MaxEvidenceBytes)
		}
		findings = append(findings, item)
		if g.Blocking {
			blockingCount++
			if item.HardSafety {
				hardSafetyCount++
			}
		} else {
			advisoryCount++
		}
	}

	if !hasStructuralDiagnostics {
		for _, g := range in.StructuralGaps {
			path := ""
			if g.File != nil {
				path = *g.File
			}
			line := 0
			if g.Line != nil {
				line = *g.Line
			}
			// Structural findings default to advisory mode in PR gate and always
			// use privacy-safe FixedGapMessage text and redacted paths.
			item := FindingItem{
				ID:         g.ID,
				GapType:    g.GapType,
				Severity:   g.Severity,
				Blocking:   false,
				HardSafety: false,
				Path:       redactSecretPath(path),
				Line:       line,
				Message:    FixedGapMessage(g.GapType),
			}
			findings = append(findings, item)
			advisoryCount++
		}
	}

	if in.Collisions != nil {
		for _, c := range in.Collisions.Collisions {
			redactedPath := redactSecretPath(c.Path)
			shortHash := strings.TrimPrefix(c.SymbolHash, "sha256:")
			if len(shortHash) > 12 {
				shortHash = shortHash[:12]
			}
			blocking := mode == "enforce"
			item := FindingItem{
				ID:         fmt.Sprintf("%s:%s:%s", GapTypeSymbolCollision, redactedPath, shortHash),
				GapType:    GapTypeSymbolCollision,
				Severity:   "high",
				Blocking:   blocking,
				HardSafety: false,
				Path:       redactedPath,
				Message:    FixedGapMessage(GapTypeSymbolCollision),
			}
			findings = append(findings, item)
			if blocking {
				blockingCount++
			} else {
				advisoryCount++
			}
		}
	}

	sort.Slice(stubAllowed, func(i, j int) bool {
		if stubAllowed[i].Path != stubAllowed[j].Path {
			return stubAllowed[i].Path < stubAllowed[j].Path
		}
		return stubAllowed[i].Line < stubAllowed[j].Line
	})

	var degraded []DegradedItem
	for _, d := range in.Range.Degraded {
		degraded = append(degraded, DegradedItem{
			Code:    d.Code,
			Path:    redactSecretPath(d.Path),
			Message: FixedDegradedMessage(d.Code),
		})
	}
	for _, d := range blastQ.Degraded {
		degraded = append(degraded, DegradedItem{
			Code:    d.Code,
			Path:    redactSecretPath(d.Path),
			Message: d.Message,
		})
	}

	var breakingQ *BreakingQualification
	if in.BreakingErr != nil {
		breakingQ = &BreakingQualification{
			Available: false,
			Error:     true,
			ErrorCode: "breaking_check_unavailable",
		}
		degraded = append(degraded, DegradedItem{
			Code:    "breaking_check_unavailable",
			Message: FixedDegradedMessage("breaking_check_unavailable"),
		})
	} else if in.Breaking != nil {
		b := in.Breaking
		breakingQ = &BreakingQualification{
			Available:                    true,
			Schema:                       b.Schema,
			Verdict:                      b.Verdict,
			BlockingCount:                b.BlockingCount,
			AdvisoryCount:                b.AdvisoryCount,
			BrokenCallersCount:           b.BrokenCallersCount,
			TransitiveBrokenCallersCount: b.TransitiveBrokenCallersCount,
			UpdatedCallersCount:          b.UpdatedCallersCount,
			RouteMismatchesCount:         b.RouteMismatchesCount,
			RangeCacheHit:                b.CacheStats.RangeCacheHit,
			FileCacheHits:                b.CacheStats.FileCacheHits,
			FileCacheMisses:              b.CacheStats.FileCacheMisses,
		}
		for _, bf := range b.Findings {
			gapType := breakingFindingGapType(bf.Kind)
			item := FindingItem{
				ID:         bf.ID,
				GapType:    gapType,
				Severity:   bf.Severity,
				Blocking:   bf.Blocking,
				HardSafety: false,
				Path:       redactSecretPath(bf.FilePath),
				Line:       bf.Line,
				Message:    FixedGapMessage(gapType),
			}
			item.identify(bf.FilePath, bf.SymbolName)
			findings = append(findings, item)
			if bf.Blocking {
				blockingCount++
			} else {
				advisoryCount++
			}
		}
		for _, bd := range b.Degraded {
			code := safeWord(bd.Code)
			if code == "unknown" {
				code = "breaking_check_unavailable"
			}
			degraded = append(degraded, DegradedItem{
				Code:    code,
				Path:    redactSecretPath(bd.Path),
				Message: FixedDegradedMessage(code),
			})
		}
		if b.Verdict == "degraded" && len(b.Degraded) == 0 {
			degraded = append(degraded, DegradedItem{
				Code:    "breaking_check_unavailable",
				Message: FixedDegradedMessage("breaking_check_unavailable"),
			})
		}
	}
	for _, d := range structEval.Degraded {
		degraded = append(degraded, DegradedItem{
			Code:    d.Code,
			Path:    redactSecretPath(d.Path),
			Message: FixedDegradedMessage(d.Code),
		})
	}

	var diffCheckQ *DiffCheckQualification
	if in.DiffCheck != nil || in.DiffCheckErr != nil {
		dcQ, dcFindings, dcDegraded := QualifyDiffCheck(in.DiffCheck, in.DiffCheckErr, in.MergeBaseSHA, in.HeadSHA, mode)
		diffCheckQ = &dcQ
		for _, item := range dcFindings {
			findings = append(findings, item)
			if item.Blocking {
				blockingCount++
			} else {
				advisoryCount++
			}
		}
		degraded = append(degraded, dcDegraded...)
	}

	// Evaluate DevMap preview breaking-change findings and degradation signals.
	blockingBreaking := mode == "enforce"
	previewSkippedRecorded := false
	previewDegradedReason := ""
	previewsSorted := append([]PreviewCheckResult(nil), in.Previews...)
	sort.Slice(previewsSorted, func(i, j int) bool {
		pi := previewsSorted[i].Path
		if pi == "" && previewsSorted[i].Report != nil {
			pi = previewsSorted[i].Report.FilePath
		}
		pj := previewsSorted[j].Path
		if pj == "" && previewsSorted[j].Report != nil {
			pj = previewsSorted[j].Report.FilePath
		}
		return pi < pj
	})
	previewFindingSeq := 0
	for _, p := range previewsSorted {
		path := p.Path
		if path == "" && p.Report != nil {
			path = p.Report.FilePath
		}
		redactedPath := redactSecretPath(path)
		if p.Skipped {
			previewSkippedRecorded = true
			if previewDegradedReason == "" {
				previewDegradedReason = "preview_skipped_files"
			}
			degraded = append(degraded, DegradedItem{
				Code:    "preview_skipped_files",
				Path:    redactedPath,
				Message: FixedDegradedMessage("preview_skipped_files"),
			})
			continue
		}
		if p.Err != nil || p.Report == nil {
			if previewDegradedReason == "" {
				previewDegradedReason = "preview_unavailable"
			}
			degraded = append(degraded, DegradedItem{
				Code:    "preview_unavailable",
				Path:    redactedPath,
				Message: FixedDegradedMessage("preview_unavailable"),
			})
			if p.Report == nil {
				continue
			}
		}
		if !p.Report.DeltaAvailable || p.Report.ParseStatus == "Failed" || p.Report.ComparedAgainst == "unreadable" {
			if previewDegradedReason == "" {
				previewDegradedReason = "preview_parse_failed"
			}
			degraded = append(degraded, DegradedItem{
				Code:    "preview_parse_failed",
				Path:    redactedPath,
				Message: FixedDegradedMessage("preview_parse_failed"),
			})
			continue
		}
		callerTargets := make(map[string]bool, len(p.Report.BrokenCallers.Items))
		for _, caller := range p.Report.BrokenCallers.Items {
			callerTargets[caller.TargetSymbol] = true
		}
		hasUnlistedCallers := len(p.Report.BrokenCallers.Items) == 0 && p.Report.BrokenCallers.Total > 0
		for _, sym := range p.Report.Symbols {
			var gapType string
			switch sym.Change {
			case devmap.PreviewChangeRemoved:
				gapType = "breaking_symbol_removed"
			case devmap.PreviewChangeSignatureChanged, devmap.PreviewChangeChanged:
				if callerTargets[sym.QualifiedName] || hasUnlistedCallers {
					gapType = "breaking_signature_changed"
				}
			}
			if gapType == "" {
				continue
			}
			previewFindingSeq++
			item := FindingItem{
				ID:       fmt.Sprintf("%s_%d", gapType, previewFindingSeq),
				GapType:  gapType,
				Severity: "high",
				Blocking: blockingBreaking,
				Path:     redactedPath,
				Message:  FixedGapMessage(gapType),
			}
			name := sym.QualifiedName
			if name == "" {
				name = sym.SymbolName
			}
			item.identify(path, name)
			findings = append(findings, item)
			if item.Blocking {
				blockingCount++
			} else {
				advisoryCount++
			}
		}
	}
	if in.PreviewsErr != nil {
		if previewDegradedReason == "" {
			previewDegradedReason = "preview_unavailable"
		}
		degraded = append(degraded, DegradedItem{
			Code:    "preview_unavailable",
			Message: FixedDegradedMessage("preview_unavailable"),
		})
	}
	if in.PreviewSkippedCount > 0 && !previewSkippedRecorded {
		if previewDegradedReason == "" {
			previewDegradedReason = "preview_skipped_files"
		}
		degraded = append(degraded, DegradedItem{
			Code:    "preview_skipped_files",
			Message: FixedDegradedMessage("preview_skipped_files"),
		})
	}

	// Evaluate DevMap API shape-check mismatches and scan completeness.
	shapeMismatchCount := 0
	if in.ShapeCheckErr != nil {
		degraded = append(degraded, DegradedItem{
			Code:    "shape_check_unavailable",
			Message: FixedDegradedMessage("shape_check_unavailable"),
		})
	} else if in.ShapeCheck != nil {
		if !in.ShapeCheck.Scan.Complete {
			degraded = append(degraded, DegradedItem{
				Code:    "shape_check_incomplete",
				Message: FixedDegradedMessage("shape_check_incomplete"),
			})
		}
		mismatchRoutes := make(map[string]string)
		seenMismatch := make(map[string]struct{})
		var mismatchKeys []string
		collectMismatch := func(c devmap.ShapeCheckItem) {
			if !c.Mismatch && len(c.MissingInHandler) == 0 {
				return
			}
			key := c.RouteID
			if key == "" {
				key = c.Verb + " " + c.Route
			}
			if _, dup := seenMismatch[key]; !dup {
				seenMismatch[key] = struct{}{}
				mismatchKeys = append(mismatchKeys, key)
				mismatchRoutes[key] = strings.TrimSpace(c.Verb + " " + c.Route)
			}
		}
		for _, m := range in.ShapeCheck.Mismatches {
			collectMismatch(m)
		}
		for _, c := range in.ShapeCheck.Checks {
			collectMismatch(c)
		}
		sort.Strings(mismatchKeys)
		shapeMismatchCount = len(mismatchKeys)
		for i := range mismatchKeys {
			item := FindingItem{
				ID:       fmt.Sprintf("api_shape_mismatch_%d", i+1),
				GapType:  "api_shape_mismatch",
				Severity: "high",
				Blocking: blockingBreaking,
				Message:  FixedGapMessage("api_shape_mismatch"),
			}
			item.identify("", mismatchRoutes[mismatchKeys[i]])
			findings = append(findings, item)
			if item.Blocking {
				blockingCount++
			} else {
				advisoryCount++
			}
		}
	}

	if in.Collisions != nil && in.Collisions.Incomplete {
		degraded = append(degraded, DegradedItem{
			Code:    DegradedCollisionCheckIncomplete,
			Message: FixedDegradedMessage(DegradedCollisionCheckIncomplete),
		})
	}
	if in.MergeTree != nil {
		mtIdx := 0
		for _, res := range in.MergeTree.Results {
			if res.Error != "" {
				degraded = append(degraded, DegradedItem{
					Code:    "merge_tree_failed",
					Message: FixedDegradedMessage("merge_tree_failed"),
				})
				continue
			}
			if !res.HasConflict {
				continue
			}
			paths := res.ConflictPaths
			if len(paths) == 0 {
				paths = []string{""}
			}
			for _, p := range paths {
				mtIdx++
				item := FindingItem{
					ID:       fmt.Sprintf("merge_tree_conflict_%d", mtIdx),
					GapType:  "merge_tree_conflict",
					Severity: "error",
					Blocking: mode == "enforce",
					Path:     redactSecretPath(p),
					Message:  FixedGapMessage("merge_tree_conflict"),
				}
				findings = append(findings, item)
				if item.Blocking {
					blockingCount++
				} else {
					advisoryCount++
				}
			}
		}
	}
	if in.MergeQueueErr != nil || (in.MergeQueuePlan != nil && (in.MergeQueuePlan.Status == "degraded" || !in.MergeQueuePlan.Verified)) {
		degraded = append(degraded, DegradedItem{
			Code:    "merge_queue_plan_degraded",
			Message: FixedDegradedMessage("merge_queue_plan_degraded"),
		})
	}

	for _, f := range findings {
		if breakingFamily(f.GapType) == "" {
			continue
		}
		if f.Blocking {
			blockingCount--
		} else {
			advisoryCount--
		}
	}
	findings = deduplicateBreaking(findings)
	for _, f := range findings {
		if breakingFamily(f.GapType) == "" {
			continue
		}
		if f.Blocking {
			blockingCount++
		} else {
			advisoryCount++
		}
	}
	degraded = sortDegradedItems(degraded)

	var notices []NoticeItem
	for _, n := range blastQ.Notices {
		notices = append(notices, NoticeItem{
			Code:    n.Code,
			Path:    redactSecretPath(n.Path),
			Message: n.Message,
		})
	}
	for _, dep := range in.Range.DependencyFiles {
		notices = append(notices, NoticeItem{
			Code:    "dependency_manifest_changed",
			Path:    redactSecretPath(dep),
			Message: "Dependency manifest or lockfile changed.",
		})
	}
	if in.Range.StubASTNotApplicable {
		notices = append(notices, NoticeItem{
			Code:    "stub_ast_not_applicable",
			Message: "AST stub/test rigor checks are not applicable to the changed file types.",
		})
	}
	var structuralSummary *StructuralSummary
	if hasStructuralDiagnostics {
		var degradedCodes []string
		seenCode := make(map[string]struct{}, len(structEval.Degraded))
		for _, d := range structEval.Degraded {
			code := safeWord(d.Code)
			if _, ok := seenCode[code]; ok {
				continue
			}
			seenCode[code] = struct{}{}
			degradedCodes = append(degradedCodes, code)
		}
		sort.Strings(degradedCodes)
		structuralSummary = &StructuralSummary{
			Available:        structEval.Report.Available,
			Degraded:         structEval.Report.Degraded,
			GenerationID:     structEval.Report.GenerationID,
			UnwiredFiles:     structEval.Report.UnwiredFiles,
			DeadSymbols:      structEval.Report.DeadSymbols,
			StrandedClusters: structEval.Report.StrandedClusters,
			DuplicateGroups:  structEval.Report.DuplicateGroups,
			StructuralBloat:  structEval.Report.StructuralBloat,
			DegradedCodes:    degradedCodes,
		}
	} else if in.Structural != nil {
		var degradedCodes []string
		if in.Structural.GenerationDrift {
			degradedCodes = append(degradedCodes, "structural_generation_drift")
			notices = append(notices, NoticeItem{
				Code:    "structural_generation_drift",
				Message: "DevMap index generation changed during structural queries; inconsistent snapshot discarded.",
			})
		} else if in.Structural.Degraded {
			degradedCodes = append(degradedCodes, "structural_diagnostics_degraded")
			notices = append(notices, NoticeItem{
				Code:    "structural_diagnostics_degraded",
				Message: "DevMap structural diagnostics degraded or incomplete.",
			})
		}
		structuralSummary = &StructuralSummary{
			Available:        in.Structural.Available,
			Degraded:         in.Structural.Degraded,
			GenerationID:     in.Structural.GenerationID,
			UnwiredFiles:     in.Structural.UnwiredFiles,
			DeadSymbols:      in.Structural.DeadSymbols,
			StrandedClusters: in.Structural.StrandedClusters,
			DuplicateGroups:  in.Structural.DuplicateGroups,
			StructuralBloat:  in.Structural.StructuralBloat,
			DegradedCodes:    degradedCodes,
		}
	}
	if in.AccessProvenance != nil {
		for _, n := range ClassifyAccessProvenance(in.AccessProvenance) {
			notices = append(notices, NoticeItem{
				Code:    n.Code,
				Path:    redactSecretPath(n.Path),
				Message: n.Message,
			})
		}
	}
	notices = sortNoticeItems(notices)

	gatesRun := append([]string(nil), in.Range.RigorApplied...)
	if len(in.Previews) > 0 || in.PreviewSkippedCount > 0 || in.PreviewsErr != nil {
		gatesRun = append(gatesRun, "devmap_preview")
	}
	if in.ShapeCheck != nil || in.ShapeCheckErr != nil {
		gatesRun = append(gatesRun, "devmap_shape_check")
	}
	if in.Diagnostics != nil {
		gatesRun = append(gatesRun, "structural_diagnostics")
	}
	if gatesRun == nil {
		gatesRun = []string{}
	}
	if diffCheckQ != nil {
		gatesRun = append(gatesRun, "devmap_diff_check")
	}
	if in.Collisions != nil && in.Collisions.Checked && in.Collisions.NotesRefFound {
		gatesRun = append(gatesRun, "symbol_collisions")
	}
	if in.MergeTree != nil {
		gatesRun = append(gatesRun, "git_merge_tree")
	}
	if in.MergeQueuePlan != nil || in.MergeQueueErr != nil {
		gatesRun = append(gatesRun, "devmap_merge_queue_plan")
	}
	sort.Strings(gatesRun)

	sensitive := redactPaths(in.Range.SensitiveFiles)
	deps := redactPaths(in.Range.DependencyFiles)
	unscanned := redactPaths(in.Range.UnscannedPaths)

	cov := CoverageSummary{Measured: in.Range.CoverageMeasured, Status: "not measured"}
	if in.Range.CoverageMeasured {
		cov.Status = "measured"
	}

	var mutatingSeeds, readOnlySeeds, unrecordedSites int
	if in.AccessProvenance != nil && in.AccessProvenance.Available {
		mutatingSeeds = in.AccessProvenance.MutatingSeeds
		readOnlySeeds = in.AccessProvenance.ReadOnlySeeds
		unrecordedSites = in.AccessProvenance.UnrecordedSites
	}

	rep := Report{
		Schema:                  SchemaVersion,
		ShouldPost:              true,
		StatusContext:           StatusContext,
		Mode:                    mode,
		BaseSHA:                 in.BaseSHA,
		HeadSHA:                 in.HeadSHA,
		MergeBaseSHA:            in.MergeBaseSHA,
		BlastCompletenessTier:   blastQ.CompletenessTier,
		FullSuiteVerified:       blastQ.FullSuiteVerified,
		FullSuiteFallback:       blastQ.FullSuiteFallback,
		GatesRun:                gatesRun,
		Coverage:                cov,
		Blast:                   redactBlast(blastQ),
		Breaking:                breakingQ,
		DiffCheck:               diffCheckQ,
		Structural:              structuralSummary,
		MergeTree:               redactMergeTree(in.MergeTree),
		MergeQueuePlan:          RedactMergeQueuePlan(in.MergeQueuePlan),
		MergeQueueLabels:        in.MergeQueueLabels,
		MergeQueueExternalScope: in.MergeQueueExternalScope,
		Findings:                findings,
		StubAllowed:             stubAllowed,
		Degraded:                degraded,
		Notices:                 notices,
		SensitivePaths:          sensitive,
		DependencyPaths:         deps,
		UnscannedPaths:          unscanned,
		Summary: SummaryCounts{
			ChangedFiles:            len(in.Range.ChangedFiles),
			BlockingFindings:        blockingCount,
			AdvisoryFindings:        advisoryCount,
			HardSafety:              hardSafetyCount,
			StubAllowed:             len(stubAllowed),
			Degraded:                len(degraded),
			Notices:                 len(notices),
			SensitivePaths:          len(sensitive),
			DependencyPaths:         len(deps),
			AffectedTests:           len(blastQ.AffectedTests),
			BreakingBlocking:        breakingCountField(breakingQ, func(b *BreakingQualification) int { return b.BlockingCount }),
			BreakingBrokenCallers:   breakingCountField(breakingQ, func(b *BreakingQualification) int { return b.BrokenCallersCount + b.TransitiveBrokenCallersCount }),
			BreakingUpdatedCallers:  breakingCountField(breakingQ, func(b *BreakingQualification) int { return b.UpdatedCallersCount }),
			BreakingRouteMismatches: breakingCountField(breakingQ, func(b *BreakingQualification) int { return b.RouteMismatchesCount }),
			MutatingSeeds:           mutatingSeeds,
			ReadOnlySeeds:           readOnlySeeds,
			UnrecordedSites:         unrecordedSites,
		},
	}

	// Cross-check blast.ChangedFiles against range.ChangedFiles when blast
	// succeeded cleanly so a stale/partial blast cannot silently disagree with
	// git's commit range. When blast explicitly declared partial_coverage,
	// its changed files must still be a subset of git's range (never foreign
	// paths), while blastQ.Degraded keeps the gate fail-closed. A changed_files
	// list devmap cut to fit its byte budget is a prefix of the real one and is
	// held to the same rule: compared exactly, 1 kept file of 526 reads as a
	// disagreement with git and hides every blocking finding behind it.
	blastPartial := in.Blast != nil && in.Blast.Truncation.Cut("/changed_files")
	for _, d := range blastQ.Degraded {
		if d.Code == BlastDegPartialCoverage {
			blastPartial = true
			break
		}
	}
	blastChangedMismatch := blastQ.Available && !in.Range.RigorError && !blastQ.Error &&
		!changedFilesConsistent(in.Range.ChangedFiles, in.Blast.ChangedFiles, blastPartial)
	rep.Checks = buildPRGateChecks(
		in,
		blastQ,
		blastChangedMismatch,
		previewDegradedReason,
		previewFindingSeq,
		shapeMismatchCount,
		diffCheckQ,
		breakingQ,
		hasStructuralDiagnostics,
		structEval,
	)

	// Strict fail-closed outcome & exit-code mapping.
	// Degraded NEVER maps to neutral or success.
	// Success also requires in.Range.Status == "verified" && in.Range.Passed
	// (defence in depth so the two verdicts can never disagree).
	switch {
	case in.Range.RigorError:
		rep.Outcome = OutcomeError
		rep.ExitCode = ExitError
		rep.StatusState = "error"
		rep.ErrorCode = in.Range.RigorErrorCode
		rep.StatusDescription = clampDescription(fmt.Sprintf("devcouncil pr-gate: verification error (%s)", safeWord(in.Range.RigorErrorCode)))
	case blastQ.Error:
		rep.Outcome = OutcomeError
		rep.ExitCode = ExitError
		rep.StatusState = "error"
		rep.ErrorCode = blastQ.ErrorCode
		rep.StatusDescription = clampDescription(fmt.Sprintf("devcouncil pr-gate: blast error (%s)", safeWord(blastQ.ErrorCode)))
	case diffCheckQ != nil && diffCheckQ.Error:
		rep.Outcome = OutcomeError
		rep.ExitCode = ExitError
		rep.StatusState = "error"
		rep.ErrorCode = diffCheckQ.ErrorCode
		rep.StatusDescription = clampDescription(fmt.Sprintf("devcouncil pr-gate: diff-check error (%s)", safeWord(diffCheckQ.ErrorCode)))
	case blastChangedMismatch:
		rep.Outcome = OutcomeError
		rep.ExitCode = ExitError
		rep.StatusState = "error"
		rep.ErrorCode = "blast_changed_files_mismatch"
		rep.StatusDescription = clampDescription("devcouncil pr-gate: blast changed files disagree with git range")
	case blockingCount > 0:
		rep.Outcome = OutcomeFailure
		rep.ExitCode = ExitFail
		rep.StatusState = "failure"
		rep.StatusDescription = clampDescription(fmt.Sprintf("devcouncil pr-gate: %d blocking finding(s), %d degraded", blockingCount, len(degraded)))
	case len(degraded) > 0:
		rep.Outcome = OutcomeError
		rep.ExitCode = ExitError
		rep.StatusState = "error"
		rep.ErrorCode = "degraded"
		rep.StatusDescription = clampDescription(fmt.Sprintf("devcouncil pr-gate: degraded (%d incomplete check(s))", len(degraded)))
	case blastQ.Available && !blastQ.Complete && len(blastQ.Notices) == 0:
		rep.Outcome = OutcomeError
		rep.ExitCode = ExitError
		rep.StatusState = "error"
		rep.ErrorCode = BlastDegIncompleteUnexplained
		rep.StatusDescription = clampDescription("devcouncil pr-gate: blast incomplete without explained cause")
	case in.Range.Status != "verified" || !in.Range.Passed:
		rep.Outcome = OutcomeError
		rep.ExitCode = ExitError
		rep.StatusState = "error"
		rep.ErrorCode = "range_not_verified"
		rep.StatusDescription = clampDescription("devcouncil pr-gate: range verification did not reach verified state")
	default:
		rep.Outcome = OutcomeSuccess
		rep.ExitCode = ExitPass
		rep.StatusState = "success"
		switch {
		case blastQ.FullSuiteFallback == FullSuiteFallbackApplied:
			rep.StatusDescription = clampDescription(fmt.Sprintf("devcouncil pr-gate: passed with full-suite fallback (%d file(s), %d notice(s))", rep.Summary.ChangedFiles, len(notices)))
		case len(notices) > 0:
			rep.StatusDescription = clampDescription(fmt.Sprintf("devcouncil pr-gate: passed (%d file(s), %d advisory, %d allow-stub, %d notice(s))", rep.Summary.ChangedFiles, advisoryCount, len(stubAllowed), len(notices)))
		default:
			rep.StatusDescription = clampDescription(fmt.Sprintf("devcouncil pr-gate: passed (%d file(s), %d advisory, %d allow-stub)", rep.Summary.ChangedFiles, advisoryCount, len(stubAllowed)))
		}
	}

	return rep
}

func breakingFindingGapType(kind string) string {
	switch kind {
	case "symbol_removed":
		return "breaking_symbol_removed"
	case "signature_changed", "declaration_changed":
		return "breaking_signature_change"
	case "transitive_caller_broken":
		return "breaking_transitive_caller"
	case "route_shape_mismatch", "route_high_risk_impact":
		return "breaking_route_mismatch"
	default:
		return "breaking_signature_change"
	}
}

func breakingCountField(b *BreakingQualification, fn func(*BreakingQualification) int) int {
	if b == nil {
		return 0
	}
	return fn(b)
}

func changedFilesConsistent(rangeChanged []string, blastChanged []devmap.BlastChangedFile, allowSubset bool) bool {
	want := make(map[string]struct{}, len(rangeChanged))
	for _, p := range rangeChanged {
		if p != "" {
			want[p] = struct{}{}
		}
	}
	got := make(map[string]struct{}, len(blastChanged))
	for _, f := range blastChanged {
		if f.Path != "" {
			got[f.Path] = struct{}{}
		}
		if f.RenamedFrom != "" {
			got[f.RenamedFrom] = struct{}{}
		}
	}
	if allowSubset {
		for p := range got {
			if _, ok := want[p]; !ok {
				return false
			}
		}
		return true
	}
	if len(want) != len(got) {
		return false
	}
	for p := range want {
		if _, ok := got[p]; !ok {
			return false
		}
	}
	return true
}

func errorReport(in EvalInput, code, desc string) Report {
	return Report{
		Schema:            SchemaVersion,
		Outcome:           OutcomeError,
		ExitCode:          ExitError,
		ShouldPost:        true,
		StatusContext:     StatusContext,
		StatusState:       "error",
		StatusDescription: clampDescription(desc),
		Mode:              in.Mode,
		BaseSHA:           in.BaseSHA,
		HeadSHA:           in.HeadSHA,
		MergeBaseSHA:      in.MergeBaseSHA,
		ErrorCode:         code,
		GatesRun:          []string{},
		Checks:            []CheckStatus{},
		Coverage:          CoverageSummary{Measured: false, Status: "not measured"},
		Blast:             BlastQualification{AffectedTests: []string{}, Degraded: []DegradedItem{}, Notices: []NoticeItem{}},
		Findings:          []FindingItem{},
		StubAllowed:       []StubAllowedItem{},
		Degraded:          []DegradedItem{},
		Notices:           []NoticeItem{},
		SensitivePaths:    []string{},
		DependencyPaths:   []string{},
	}
}

func redactSecretPath(p string) string {
	if p == "" {
		return ""
	}
	if policy.SecretPathSpelling(p) {
		return policy.WithheldSecretPath
	}
	return p
}

// redactPathList is redactPaths in the producer's order, nil when empty.
func redactPathList(paths []string) []string {
	if len(paths) == 0 {
		return nil
	}
	out := make([]string, len(paths))
	for i, p := range paths {
		out[i] = redactSecretPath(p)
	}
	return out
}

// redactSymbolIn withholds a symbol name declared in a secret-spelled file: a
// qualified name spells its file.
func redactSymbolIn(file, symbol string) string {
	if policy.SecretPathSpelling(file) {
		return policy.WithheldSecretPath
	}
	return symbol
}

// redactMergeTree copies the summary with secret-spelled paths withheld. The
// caller's value is left as it was.
func redactMergeTree(in *MergeTreeSummary) *MergeTreeSummary {
	if in == nil {
		return nil
	}
	out := *in
	out.Results = slices.Clone(in.Results)
	for i := range out.Results {
		out.Results[i].ConflictPaths = redactPathList(out.Results[i].ConflictPaths)
	}
	return &out
}

// redactBlast withholds them in the reasons a blast is incomplete, whose paths
// are those of the changed files as git spells them. QualifyBlast built those
// lists, so no caller's value changes.
func redactBlast(q BlastQualification) BlastQualification {
	for i := range q.Degraded {
		q.Degraded[i].Path = redactSecretPath(q.Degraded[i].Path)
	}
	for i := range q.Notices {
		q.Notices[i].Path = redactSecretPath(q.Notices[i].Path)
	}
	if env := q.CompletenessEnvelope; env != nil {
		for i := range env.Unattributed {
			env.Unattributed[i].Path = redactSecretPath(env.Unattributed[i].Path)
		}
	}
	return q
}

var (
	jsonStringInText = lazyRegexp(`"(?:[^"\\]|\\.)*"`)
	// separatorInText ends a path that has no quotes, when anything does.
	separatorInText = lazyRegexp(`[,;:](?:\s|$)`)
)

const (
	// maxRedactedText is as much of a message as is looked at. What comes after
	// it is withheld.
	maxRedactedText = 16 << 10
	// A path has no more places than this where another path can start, and no
	// more bytes. What has is withheld as it is.
	maxStartsInPath = 16
	maxPathBytes    = 4096
)

// endOfText cuts a message that is too long before the last name in it, which
// can be the start of a secret path only.
func endOfText(text string) string {
	text = text[:maxRedactedText]
	if strings.Count(text, `"`)%2 == 1 {
		return text[:strings.LastIndexByte(text, '"')]
	}
	return text[:strings.LastIndexAny(text, " \t\r\n")+1]
}

// redactPathsInText withholds the secret-spelled paths a message names. The
// planner writes each path as a JSON string, so one that holds spaces, commas,
// semicolons or quotes is judged, and withheld, as a whole. An older planner and
// git's own messages name paths in any form; see withholdFreePaths.
func redactPathsInText(text string) string {
	if len(text) > maxRedactedText {
		return redactPathsInText(endOfText(text)) + policy.WithheldSecretPath
	}
	spans := jsonStringInText().FindAllStringIndex(text, -1)
	if !areJSONStrings(text, spans) {
		return withholdFreePaths(text, true)
	}
	var b strings.Builder
	at := 0
	for _, span := range spans {
		b.WriteString(withholdFreePaths(text[at:span[0]], false))
		name := text[span[0]:span[1]]
		path, err := strconv.Unquote(name)
		if err != nil {
			path = name[1 : len(name)-1]
		}
		if path != "" && policy.SecretPathSpelling(path) {
			name = strconv.Quote(policy.WithheldSecretPath)
		}
		b.WriteString(name)
		at = span[1]
	}
	b.WriteString(withholdFreePaths(text[at:], false))
	return b.String()
}

// areJSONStrings reports whether every quote of text opens or closes one of the
// spans, and each span stands by itself: a quote inside a word pairs with the
// wrong one.
func areJSONStrings(text string, spans [][]int) bool {
	at := 0
	for _, span := range spans {
		before, _ := utf8.DecodeLastRuneInString(text[:span[0]])
		after, _ := utf8.DecodeRuneInString(text[span[1]:])
		if strings.Contains(text[at:span[0]], `"`) || isPathRune(before) || isPathRune(after) {
			return false
		}
		at = span[1]
	}
	return !strings.Contains(text[at:], `"`)
}

// isPathRune reports whether a path goes on over r. The rest can stand around
// one, and utf8.RuneError is what the ends of a text decode to.
func isPathRune(r rune) bool {
	return r != utf8.RuneError && (strings.ContainsRune(`/\._-`, r) || unicode.IsLetter(r) || unicode.IsDigit(r))
}

// withholdFreePaths withholds the secret-spelled paths of a text that does not
// quote them as JSON. Nothing says for sure where such a path ends, so more goes
// with it than it may hold: up to the last quote or bracket that closes the one
// before it, or else up to a separator, and up to the end of the line when a
// quote stands in between or when wholeLine is set.
func withholdFreePaths(text string, wholeLine bool) string {
	closing := map[byte]string{'\'': "'", '"': `"`, '`': "`", '(': ")", '[': "]", '{': "}", '<': ">"}
	var b strings.Builder
	for {
		start := secretPathStart(text)
		if start < 0 {
			return b.String() + text
		}
		b.WriteString(text[:start] + policy.WithheldSecretPath)
		closer := ""
		if start > 0 {
			closer = closing[text[start-1]]
		}
		text = text[start:]
		line := text
		if end := strings.IndexAny(line, "\r\n"); end >= 0 {
			line = line[:end]
		}
		end := len(line)
		if !wholeLine {
			closed := -1
			if closer != "" {
				closed = strings.LastIndex(line, closer)
			}
			if closed >= 0 {
				end = closed
			} else if sep := separatorInText().FindStringIndex(line); sep != nil && !strings.ContainsAny(line[:sep[0]], "'\"`") {
				end = sep[0]
			}
		}
		text = text[end:]
	}
}

// secretPathStart returns where the first secret-spelled path of text starts, or
// -1. A path can follow any character that it does not hold itself, as in
// a.go:secrets/x or (secrets/x).
func secretPathStart(text string) int {
	const ends = " \t\r\n,;'\"`()[]{}<>|"
	for from := 0; from < len(text); {
		at := strings.IndexAny(text[from:], ends)
		if at == 0 {
			from++
			continue
		}
		run := text[from:]
		if at > 0 {
			run = run[:at]
		}
		if start := secretStartInRun(run); start >= 0 {
			return from + start
		}
		from += len(run)
	}
	return -1
}

// secretStartInRun is [secretPathStart] for a text without spaces, quotes and
// brackets. Each start has the rest of the run judged, so their number and its
// length are bounded.
func secretStartInRun(run string) int {
	previous, starts := utf8.RuneError, 0
	for i, r := range run {
		isStart := !isPathRune(previous) && isPathRune(r)
		previous = r
		if !isStart {
			continue
		}
		if starts++; starts > maxStartsInPath || len(run) > maxPathBytes {
			return i
		}
		name := run[i:]
		upToColon, _, _ := strings.Cut(name, ":")
		for n, path := range []string{name, strings.TrimRight(name, ".:!?"), upToColon} {
			if path != "" && (n == 0 || path != name) && policy.SecretPathSpelling(path) {
				return i
			}
		}
	}
	return -1
}

// RedactMergeQueuePlan is redactMergeTree for the merge-queue plan, whose
// conflict matrix names files and the symbols in them, and whose base conflicts,
// reason and note name files. The App's dedup report renders the same plan, so it calls this too.
func RedactMergeQueuePlan(in *devmap.MergeQueuePlanReport) *devmap.MergeQueuePlanReport {
	if in == nil {
		return nil
	}
	out := *in
	out.DegradedReason = redactPathsInText(in.DegradedReason)
	out.DiagnosticNote = redactPathsInText(in.DiagnosticNote)
	out.Targets = slices.Clone(in.Targets)
	for i := range out.Targets {
		out.Targets[i].BaseConflictPaths = redactPathList(out.Targets[i].BaseConflictPaths)
	}
	out.BaseConflicts = slices.Clone(in.BaseConflicts)
	for i := range out.BaseConflicts {
		out.BaseConflicts[i].Paths = redactPathList(out.BaseConflicts[i].Paths)
	}
	out.ConflictMatrix = slices.Clone(in.ConflictMatrix)
	for i := range out.ConflictMatrix {
		edge := &out.ConflictMatrix[i]
		edge.AddedPathCollisions = redactPathList(edge.AddedPathCollisions)
		edge.MergeTreePaths = redactPathList(edge.MergeTreePaths)
		edge.DirectSymbols = slices.Clone(edge.DirectSymbols)
		for j := range edge.DirectSymbols {
			s := &edge.DirectSymbols[j]
			s.QualifiedName = redactSymbolIn(s.FilePath, s.QualifiedName)
			s.FilePath = redactSecretPath(s.FilePath)
		}
		edge.CallerCalleeEdges = slices.Clone(edge.CallerCalleeEdges)
		for j := range edge.CallerCalleeEdges {
			l := &edge.CallerCalleeEdges[j]
			l.CallerSymbol = redactSymbolIn(l.CallerFile, l.CallerSymbol)
			l.CalleeSymbol = redactSymbolIn(l.CalleeFile, l.CalleeSymbol)
			l.CallerFile = redactSecretPath(l.CallerFile)
			l.CalleeFile = redactSecretPath(l.CalleeFile)
		}
	}
	return &out
}

func redactPaths(paths []string) []string {
	if len(paths) == 0 {
		return []string{}
	}
	out := make([]string, 0, len(paths))
	for _, p := range paths {
		out = append(out, redactSecretPath(p))
	}
	sort.Strings(out)
	return out
}

// safeRef is safeWord for a git ref, which also spells `/`, `-` and `.`. The
// characters gitrev admits in a ref token can close neither a code span nor a
// table cell.
func safeRef(s string) string {
	if !gitrev.IsRefToken(s) {
		return "unknown"
	}
	return s
}

func safeWord(s string) string {
	if s == "" || len(s) > 48 {
		return "unknown"
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_') {
			return "unknown"
		}
	}
	return s
}

func clampDescription(s string) string {
	if utf8.RuneCountInString(s) <= MaxStatusDescription {
		return s
	}
	runes := []rune(s)
	return string(runes[:MaxStatusDescription-1]) + "…"
}

func boundUTF8(s string, maxBytes int) string {
	s = strings.TrimSpace(s)
	if len(s) <= maxBytes {
		return s
	}
	cut := maxBytes
	for cut > 0 && !utf8.RuneStart(s[cut]) {
		cut--
	}
	return s[:cut] + "…"
}

func sortDegradedItems(in []DegradedItem) []DegradedItem {
	if len(in) == 0 {
		return []DegradedItem{}
	}
	out := append([]DegradedItem(nil), in...)
	sort.Slice(out, func(i, j int) bool {
		if out[i].Code != out[j].Code {
			return out[i].Code < out[j].Code
		}
		if out[i].Path != out[j].Path {
			return out[i].Path < out[j].Path
		}
		return out[i].Message < out[j].Message
	})
	return out
}

func sortNoticeItems(in []NoticeItem) []NoticeItem {
	if len(in) == 0 {
		return []NoticeItem{}
	}
	out := append([]NoticeItem(nil), in...)
	sort.Slice(out, func(i, j int) bool {
		if out[i].Code != out[j].Code {
			return out[i].Code < out[j].Code
		}
		if out[i].Path != out[j].Path {
			return out[i].Path < out[j].Path
		}
		return out[i].Message < out[j].Message
	})
	return out
}

func buildPRGateChecks(
	in EvalInput,
	blastQ BlastQualification,
	blastChangedMismatch bool,
	previewDegradedReason string,
	previewFindingCount int,
	shapeMismatchCount int,
	diffCheckQ *DiffCheckQualification,
	breakingQ *BreakingQualification,
	hasStructuralDiagnostics bool,
	structEval verify.StructuralEvalResult,
) []CheckStatus {
	byName := make(map[string]CheckStatus, len(in.Range.Checks)+7)
	add := func(name, status, reason string) {
		safeName := safeWord(name)
		safeReason := ""
		if reason != "" {
			safeReason = safeWord(reason)
		}
		byName[safeName] = CheckStatus{
			Name:   safeName,
			Status: sanitizeCheckStatus(status),
			Reason: safeReason,
		}
	}

	for _, c := range in.Range.Checks {
		add(c.Name, c.Status, c.Reason)
	}

	// 1. devmap_blast
	switch {
	case blastQ.Error:
		add("devmap_blast", verify.CheckStatusNotRun, blastQ.ErrorCode)
	case blastChangedMismatch:
		add("devmap_blast", verify.CheckStatusNotRun, "blast_changed_files_mismatch")
	case len(blastQ.Degraded) > 0:
		add("devmap_blast", verify.CheckStatusNotRun, blastQ.Degraded[0].Code)
	case blastQ.Available && !blastQ.Complete && len(blastQ.Notices) == 0:
		add("devmap_blast", verify.CheckStatusNotRun, BlastDegIncompleteUnexplained)
	case blastQ.Available:
		add("devmap_blast", verify.CheckStatusPassed, "")
	default:
		add("devmap_blast", verify.CheckStatusNotRun, BlastErrUnavailable)
	}

	// 2. devmap_preview. From here to 5 a check that found a break failed, even
	// when it could not read everything.
	switch {
	case len(in.Previews) == 0 && in.PreviewSkippedCount == 0 && in.PreviewsErr == nil:
		add("devmap_preview", verify.CheckStatusNotApplicable, "not_configured")
	case previewFindingCount > 0:
		add("devmap_preview", verify.CheckStatusFailed, "breaking_change_detected")
	case previewDegradedReason != "":
		add("devmap_preview", verify.CheckStatusNotRun, previewDegradedReason)
	default:
		add("devmap_preview", verify.CheckStatusPassed, "")
	}

	// 3. devmap_shape_check
	switch {
	case in.ShapeCheck == nil && in.ShapeCheckErr == nil:
		add("devmap_shape_check", verify.CheckStatusNotApplicable, "not_configured")
	case in.ShapeCheckErr != nil:
		add("devmap_shape_check", verify.CheckStatusNotRun, "shape_check_unavailable")
	case shapeMismatchCount > 0:
		add("devmap_shape_check", verify.CheckStatusFailed, "api_shape_mismatch")
	case !in.ShapeCheck.Scan.Complete:
		add("devmap_shape_check", verify.CheckStatusNotRun, "shape_check_incomplete")
	default:
		add("devmap_shape_check", verify.CheckStatusPassed, "")
	}

	// 4. devmap_diff_check
	switch {
	case diffCheckQ == nil:
		add("devmap_diff_check", verify.CheckStatusNotApplicable, "not_configured")
	case diffCheckQ.Error:
		add("devmap_diff_check", verify.CheckStatusNotRun, diffCheckQ.ErrorCode)
	case diffCheckQ.FindingsCount > 0:
		add("devmap_diff_check", verify.CheckStatusFailed, "breaking_change_detected")
	case !diffCheckQ.Complete:
		add("devmap_diff_check", verify.CheckStatusNotRun, "diff_check_incomplete")
	default:
		add("devmap_diff_check", verify.CheckStatusPassed, "")
	}

	// 5. breaking_check
	switch {
	case breakingQ == nil:
		add("breaking_check", verify.CheckStatusNotApplicable, "not_configured")
	case breakingQ.Error:
		add("breaking_check", verify.CheckStatusNotRun, breakingQ.ErrorCode)
	case breakingQ.BlockingCount > 0:
		add("breaking_check", verify.CheckStatusFailed, "breaking_change_detected")
	case in.Breaking != nil && len(in.Breaking.Degraded) > 0:
		code := safeWord(in.Breaking.Degraded[0].Code)
		if code == "unknown" {
			code = "breaking_check_unavailable"
		}
		add("breaking_check", verify.CheckStatusNotRun, code)
	case in.Breaking != nil && in.Breaking.Verdict == "degraded":
		add("breaking_check", verify.CheckStatusNotRun, "breaking_check_unavailable")
	case in.Breaking != nil && len(in.Breaking.Findings) > 0:
		add("breaking_check", verify.CheckStatusFailed, "breaking_change_detected")
	default:
		add("breaking_check", verify.CheckStatusPassed, "")
	}

	// 6. structural_diagnostics
	switch {
	case !hasStructuralDiagnostics && in.Structural == nil:
		add("structural_diagnostics", verify.CheckStatusNotApplicable, "not_configured")
	case hasStructuralDiagnostics && in.DiagnosticsErr != nil:
		add("structural_diagnostics", verify.CheckStatusNotRun, verify.DegradedDiagnosticsUnavailable)
	case hasStructuralDiagnostics && len(structEval.Degraded) > 0:
		add("structural_diagnostics", verify.CheckStatusNotRun, structEval.Degraded[0].Code)
	case hasStructuralDiagnostics && len(structEval.Gaps) > 0:
		add("structural_diagnostics", verify.CheckStatusFailed, "structural_findings")
	case hasStructuralDiagnostics:
		add("structural_diagnostics", verify.CheckStatusPassed, "")
	case in.Structural.GenerationDrift:
		add("structural_diagnostics", verify.CheckStatusNotRun, "structural_generation_drift")
	case in.Structural.Degraded || !in.Structural.Available:
		add("structural_diagnostics", verify.CheckStatusNotRun, "structural_diagnostics_degraded")
	case len(in.StructuralGaps) > 0:
		add("structural_diagnostics", verify.CheckStatusFailed, "structural_findings")
	default:
		add("structural_diagnostics", verify.CheckStatusPassed, "")
	}

	// 7. symbol_collisions
	switch {
	case in.Collisions == nil:
		add("symbol_collisions", verify.CheckStatusNotApplicable, "not_configured")
	case in.Collisions.Incomplete:
		add("symbol_collisions", verify.CheckStatusNotRun, DegradedCollisionCheckIncomplete)
	case !in.Collisions.Checked:
		add("symbol_collisions", verify.CheckStatusNotRun, "collision_check_not_run")
	case !in.Collisions.NotesRefFound:
		add("symbol_collisions", verify.CheckStatusNotApplicable, "notes_ref_absent")
	case len(in.Collisions.Collisions) > 0:
		add("symbol_collisions", verify.CheckStatusFailed, GapTypeSymbolCollision)
	default:
		add("symbol_collisions", verify.CheckStatusPassed, "")
	}

	// 8. merge_queue_plan (opt-in when --merge-queue and --sibling are provided)
	if in.MergeQueuePlan != nil || in.MergeQueueErr != nil {
		switch {
		case in.MergeQueueErr != nil:
			add("merge_queue_plan", verify.CheckStatusNotRun, "merge_queue_plan_degraded")
		case !in.MergeQueuePlan.Verified || in.MergeQueuePlan.Status == "degraded":
			add("merge_queue_plan", verify.CheckStatusNotRun, "merge_queue_plan_degraded")
		case in.MergeQueuePlan.Status == "conflicts" && !in.MergeQueuePlan.OnlyOtherBaseConflicts(in.HeadSHA):
			add("merge_queue_plan", verify.CheckStatusFailed, "merge_queue_conflicts")
		default:
			add("merge_queue_plan", verify.CheckStatusPassed, "")
		}
	}

	out := make([]CheckStatus, 0, len(byName))
	for _, c := range byName {
		out = append(out, c)
	}
	return verify.SortCheckStatuses(out)
}

func sanitizeCheckStatus(status string) string {
	switch status {
	case verify.CheckStatusPassed, verify.CheckStatusFailed,
		verify.CheckStatusNotRun, verify.CheckStatusNotApplicable:
		return status
	default:
		return verify.CheckStatusNotRun
	}
}
