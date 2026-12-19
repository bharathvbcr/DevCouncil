package prgate

import (
	"fmt"
	"sort"
	"strings"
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
			Checks:          []CheckItem{},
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
		dcQ, dcFindings, dcDegraded := QualifyDiffCheck(in.DiffCheck, in.DiffCheckErr, in.HeadSHA, mode)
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
			degraded = append(degraded, DegradedItem{
				Code:    "preview_skipped_files",
				Path:    redactedPath,
				Message: FixedDegradedMessage("preview_skipped_files"),
			})
			continue
		}
		if p.Err != nil || p.Report == nil {
			degraded = append(degraded, DegradedItem{
				Code:    "preview_unavailable",
				Path:    redactedPath,
				Message: FixedDegradedMessage("preview_unavailable"),
			})
			continue
		}
		if !p.Report.DeltaAvailable || p.Report.ParseStatus == "Failed" || p.Report.ComparedAgainst == "unreadable" {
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
			findings = append(findings, item)
			if item.Blocking {
				blockingCount++
			} else {
				advisoryCount++
			}
		}
	}
	if in.PreviewSkippedCount > 0 && !previewSkippedRecorded {
		degraded = append(degraded, DegradedItem{
			Code:    "preview_skipped_files",
			Message: FixedDegradedMessage("preview_skipped_files"),
		})
	}

	// Evaluate DevMap API shape-check mismatches and scan completeness.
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
			}
		}
		for _, m := range in.ShapeCheck.Mismatches {
			collectMismatch(m)
		}
		for _, c := range in.ShapeCheck.Checks {
			collectMismatch(c)
		}
		sort.Strings(mismatchKeys)
		for i := range mismatchKeys {
			item := FindingItem{
				ID:       fmt.Sprintf("api_shape_mismatch_%d", i+1),
				GapType:  "api_shape_mismatch",
				Severity: "high",
				Blocking: blockingBreaking,
				Message:  FixedGapMessage("api_shape_mismatch"),
			}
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

	checks := buildPRGateChecks(in, blastQ, breakingQ, diffCheckQ, structuralSummary, findings, degraded)

	sensitive := redactPaths(in.Range.SensitiveFiles)
	deps := redactPaths(in.Range.DependencyFiles)
	unscanned := redactPaths(in.Range.UnscannedPaths)

	var mutatingSeeds, readOnlySeeds, unrecordedSites int
	if in.AccessProvenance != nil && in.AccessProvenance.Available {
		mutatingSeeds = in.AccessProvenance.MutatingSeeds
		readOnlySeeds = in.AccessProvenance.ReadOnlySeeds
		unrecordedSites = in.AccessProvenance.UnrecordedSites
	}

	rep := Report{
		Schema:                SchemaVersion,
		ShouldPost:            true,
		StatusContext:         StatusContext,
		Mode:                  mode,
		BaseSHA:               in.BaseSHA,
		HeadSHA:               in.HeadSHA,
		MergeBaseSHA:          in.MergeBaseSHA,
		BlastCompletenessTier: blastQ.CompletenessTier,
		FullSuiteVerified:     blastQ.FullSuiteVerified,
		FullSuiteFallback:     blastQ.FullSuiteFallback,
		Checks:                checks,
		Blast:                 blastQ,
		Breaking:              breakingQ,
		DiffCheck:             diffCheckQ,
		Structural:            structuralSummary,
		Findings:              findings,
		StubAllowed:           stubAllowed,
		Degraded:              degraded,
		Notices:               notices,
		SensitivePaths:        sensitive,
		DependencyPaths:       deps,
		UnscannedPaths:        unscanned,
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
	// paths), while blastQ.Degraded keeps the gate fail-closed.
	blastPartial := false
	for _, d := range blastQ.Degraded {
		if d.Code == BlastDegPartialCoverage {
			blastPartial = true
			break
		}
	}
	blastChangedMismatch := blastQ.Available && !in.Range.RigorError && !blastQ.Error &&
		!changedFilesConsistent(in.Range.ChangedFiles, in.Blast.ChangedFiles, blastPartial)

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
		Checks:            []CheckItem{},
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

func sanitizeCheckItem(c CheckItem) CheckItem {
	name := safeWord(c.Name)
	status := CheckStatusNotRun
	switch c.Status {
	case CheckStatusPassed, CheckStatusFailed, CheckStatusNotRun, CheckStatusNotApplicable:
		status = c.Status
	}
	reason := ""
	if c.ReasonCode != "" {
		reason = safeWord(c.ReasonCode)
	}
	return CheckItem{
		Name:       name,
		Status:     status,
		ReasonCode: reason,
	}
}

// buildPRGateChecks assembles the single canonical, privacy-safe, sorted
// Report.Checks array from verify.RangeResult.Checks plus PR-gate-level checks.
func buildPRGateChecks(
	in EvalInput,
	blastQ BlastQualification,
	breakingQ *BreakingQualification,
	diffCheckQ *DiffCheckQualification,
	structuralSummary *StructuralSummary,
	findings []FindingItem,
	degraded []DegradedItem,
) []CheckItem {
	byName := make(map[string]CheckItem, len(in.Range.Checks)+8)
	put := func(c CheckItem) {
		s := sanitizeCheckItem(c)
		byName[s.Name] = s
	}

	if len(in.Range.Checks) > 0 {
		for _, c := range in.Range.Checks {
			put(CheckItem{
				Name:       c.Name,
				Status:     c.Status,
				ReasonCode: c.ReasonCode,
			})
		}
	} else {
		// Synthetic RangeResult without Checks populated: derive range checks
		// cleanly from RigorApplied, CoverageMeasured, and StubASTNotApplicable.
		for _, g := range in.Range.RigorApplied {
			put(CheckItem{Name: g, Status: CheckStatusPassed})
		}
		if in.Range.StubASTNotApplicable {
			put(CheckItem{
				Name:       "assert_free_test",
				Status:     CheckStatusNotApplicable,
				ReasonCode: "no_supported_ast_files",
			})
		}
		if in.Range.CoverageMeasured {
			covStatus := CheckStatusPassed
			covReason := ""
			for _, f := range findings {
				if f.GapType == "diff_not_exercised" {
					covStatus = CheckStatusFailed
					covReason = "coverage_gaps_detected"
					break
				}
			}
			put(CheckItem{Name: "diff_coverage", Status: covStatus, ReasonCode: covReason})
		} else {
			put(CheckItem{
				Name:       "diff_coverage",
				Status:     CheckStatusNotRun,
				ReasonCode: "coverage_profile_not_supplied",
			})
		}
	}

	// PR-gate-level checks:
	// 1. DevMap blast qualification.
	blastCheck := CheckItem{Name: "devmap_blast", Status: CheckStatusPassed}
	switch {
	case blastQ.Error:
		blastCheck.Status = CheckStatusNotRun
		blastCheck.ReasonCode = blastQ.ErrorCode
		if blastCheck.ReasonCode == "" {
			blastCheck.ReasonCode = BlastErrUnavailable
		}
	case !blastQ.Available:
		blastCheck.Status = CheckStatusNotRun
		blastCheck.ReasonCode = BlastErrUnavailable
	case len(blastQ.Degraded) > 0:
		blastCheck.Status = CheckStatusNotRun
		blastCheck.ReasonCode = blastQ.Degraded[0].Code
	}
	put(blastCheck)

	// 2. DevMap preview.
	if len(in.Previews) > 0 || in.PreviewSkippedCount > 0 {
		previewCheck := CheckItem{Name: "devmap_preview", Status: CheckStatusPassed}
		for _, d := range degraded {
			if d.Code == "preview_unavailable" || d.Code == "preview_parse_failed" || d.Code == "preview_skipped_files" {
				previewCheck.Status = CheckStatusNotRun
				previewCheck.ReasonCode = d.Code
				break
			}
		}
		put(previewCheck)
	}

	// 3. DevMap API shape check.
	if in.ShapeCheck != nil || in.ShapeCheckErr != nil {
		shapeCheck := CheckItem{Name: "devmap_shape_check", Status: CheckStatusPassed}
		for _, f := range findings {
			if f.GapType == "api_shape_mismatch" {
				shapeCheck.Status = CheckStatusFailed
				shapeCheck.ReasonCode = "api_shape_mismatch"
				break
			}
		}
		if shapeCheck.Status == CheckStatusPassed {
			for _, d := range degraded {
				if d.Code == "shape_check_unavailable" || d.Code == "shape_check_incomplete" {
					shapeCheck.Status = CheckStatusNotRun
					shapeCheck.ReasonCode = d.Code
					break
				}
			}
		}
		put(shapeCheck)
	}

	// 4. DevMap diff check.
	if diffCheckQ != nil {
		dcCheck := CheckItem{Name: "devmap_diff_check", Status: CheckStatusPassed}
		switch {
		case diffCheckQ.Error:
			dcCheck.Status = CheckStatusNotRun
			dcCheck.ReasonCode = diffCheckQ.ErrorCode
			if dcCheck.ReasonCode == "" {
				dcCheck.ReasonCode = "diff_check_error"
			}
		case !diffCheckQ.Complete:
			dcCheck.Status = CheckStatusNotRun
			dcCheck.ReasonCode = "diff_check_incomplete"
		case diffCheckQ.FindingsCount > 0:
			dcCheck.Status = CheckStatusFailed
			dcCheck.ReasonCode = "findings_detected"
		}
		put(dcCheck)
	}

	// 5. Breaking-change check.
	if breakingQ != nil {
		brkCheck := CheckItem{Name: "breaking_check", Status: CheckStatusPassed}
		switch {
		case breakingQ.Error || !breakingQ.Available:
			brkCheck.Status = CheckStatusNotRun
			brkCheck.ReasonCode = breakingQ.ErrorCode
			if brkCheck.ReasonCode == "" {
				brkCheck.ReasonCode = "breaking_check_unavailable"
			}
		case breakingQ.BlockingCount > 0:
			brkCheck.Status = CheckStatusFailed
			brkCheck.ReasonCode = "breaking_changes_detected"
		}
		put(brkCheck)
	}

	// 6. Structural diagnostics.
	if in.Diagnostics != nil || in.DiagnosticsErr != nil || in.Structural != nil {
		structCheck := CheckItem{Name: "structural_diagnostics", Status: CheckStatusPassed}
		hasStructFinding := false
		for _, f := range findings {
			switch f.GapType {
			case "unwired_file", "dead_symbol", "stranded_code", "duplicate_code", "structural_bloat":
				hasStructFinding = true
			}
		}
		switch {
		case hasStructFinding:
			structCheck.Status = CheckStatusFailed
			structCheck.ReasonCode = "findings_detected"
		case structuralSummary != nil && (!structuralSummary.Available || structuralSummary.Degraded):
			structCheck.Status = CheckStatusNotRun
			if len(structuralSummary.DegradedCodes) > 0 {
				structCheck.ReasonCode = structuralSummary.DegradedCodes[0]
			} else {
				structCheck.ReasonCode = "structural_diagnostics_degraded"
			}
		case in.DiagnosticsErr != nil:
			structCheck.Status = CheckStatusNotRun
			structCheck.ReasonCode = verify.DegradedDiagnosticsUnavailable
		}
		put(structCheck)
	}

	// 7. Cross-branch symbol collisions.
	if in.Collisions != nil {
		collCheck := CheckItem{Name: "symbol_collisions", Status: CheckStatusPassed}
		switch {
		case in.Collisions.Incomplete:
			collCheck.Status = CheckStatusNotRun
			collCheck.ReasonCode = DegradedCollisionCheckIncomplete
		case len(in.Collisions.Collisions) > 0:
			collCheck.Status = CheckStatusFailed
			collCheck.ReasonCode = GapTypeSymbolCollision
		case !in.Collisions.NotesRefFound:
			collCheck.Status = CheckStatusNotApplicable
			collCheck.ReasonCode = "no_claims_ref"
		}
		put(collCheck)
	}

	out := make([]CheckItem, 0, len(byName))
	for _, c := range byName {
		out = append(out, c)
	}
	sort.Slice(out, func(i, j int) bool {
		return out[i].Name < out[j].Name
	})
	return out
}
