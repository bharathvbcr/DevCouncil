package prgate

import (
	"context"
	"fmt"
	"sort"
	"strings"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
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
			GatesRun:        []string{},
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
		// findings for JSON/Markdown consumers, bounded and withheld on secret paths.
		if g.GapType == "security_risk" && !policy.SecretPathSpelling(path) && len(g.Evidence) > 0 {
			redactedEv := redactAndBoundText(g.Evidence[0], MaxEvidenceBytes)
			item.EvidenceRedacted = redactedEv
			item.EvidenceSummary = redactedEv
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
			if !policy.SecretPathSpelling(bf.FilePath) {
				item.Symbol = redactAndBoundText(bf.SymbolName, MaxSymbolBytes)
				item.EvidenceSummary = formatBreakingEvidenceSummary(bf)
			}
			findings = append(findings, item)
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
		findings = append(findings, dcFindings...)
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
		callersByTarget := make(map[string][]string, len(p.Report.BrokenCallers.Items))
		callerTargets := make(map[string]bool, len(p.Report.BrokenCallers.Items))
		for _, caller := range p.Report.BrokenCallers.Items {
			callerTargets[caller.TargetSymbol] = true
			if caller.CallerFile != "" {
				callersByTarget[caller.TargetSymbol] = append(callersByTarget[caller.TargetSymbol], redactSecretPath(caller.CallerFile))
			}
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
			if !policy.SecretPathSpelling(path) {
				symName := strings.TrimSpace(sym.QualifiedName)
				if symName == "" {
					symName = strings.TrimSpace(sym.SymbolName)
				}
				item.Symbol = redactAndBoundText(symName, MaxSymbolBytes)
				item.Callers = normalizeCallers(callersByTarget[sym.QualifiedName])
				var evParts []string
				if sym.Was != "" && sym.Now != "" {
					evParts = append(evParts, fmt.Sprintf("was=%s; now=%s", sym.Was, sym.Now))
				} else if sym.Change != "" {
					evParts = append(evParts, "change="+sym.Change)
				}
				if len(item.Callers) > 0 {
					evParts = append(evParts, fmt.Sprintf("broken_callers=%d", len(item.Callers)))
				} else if hasUnlistedCallers {
					evParts = append(evParts, fmt.Sprintf("broken_callers=%d", p.Report.BrokenCallers.Total))
				}
				if len(evParts) > 0 {
					item.EvidenceSummary = redactAndBoundText(strings.Join(evParts, "; "), MaxEvidenceBytes)
				}
			}
			findings = append(findings, item)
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
		seenMismatch := make(map[string]devmap.ShapeCheckItem)
		var mismatchKeys []string
		collectMismatch := func(c devmap.ShapeCheckItem) {
			if !c.Mismatch && len(c.MissingInHandler) == 0 {
				return
			}
			key := strings.TrimSpace(c.RouteID)
			if key == "" {
				key = strings.TrimSpace(c.Verb + " " + c.Route)
			}
			if _, dup := seenMismatch[key]; !dup {
				seenMismatch[key] = c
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
		for i, key := range mismatchKeys {
			c := seenMismatch[key]
			var evParts []string
			if len(c.MissingInHandler) > 0 {
				missing := append([]string(nil), c.MissingInHandler...)
				sort.Strings(missing)
				evParts = append(evParts, "missing_in_handler="+strings.Join(missing, ","))
			}
			if c.ConsumerCount > 0 {
				evParts = append(evParts, fmt.Sprintf("consumers=%d", c.ConsumerCount))
			}
			item := FindingItem{
				ID:              fmt.Sprintf("api_shape_mismatch_%d", i+1),
				GapType:         "api_shape_mismatch",
				Severity:        "high",
				Blocking:        blockingBreaking,
				Symbol:          redactAndBoundText(key, MaxSymbolBytes),
				Message:         FixedGapMessage("api_shape_mismatch"),
				EvidenceSummary: redactAndBoundText(strings.Join(evParts, "; "), MaxEvidenceBytes),
			}
			findings = append(findings, item)
		}
	}

	findings = deduplicateBreakingFindings(findings)
	blockingCount = 0
	advisoryCount = 0
	hardSafetyCount = 0
	for _, f := range findings {
		if f.Blocking {
			blockingCount++
			if f.HardSafety {
				hardSafetyCount++
			}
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
	if in.Structural != nil {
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
	if len(in.Previews) > 0 || in.PreviewSkippedCount > 0 {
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
		GatesRun:              gatesRun,
		Coverage:              cov,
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
		GatesRun:          []string{},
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

func redactAndBoundText(s string, maxBytes int) string {
	s = strings.TrimSpace(s)
	if s == "" {
		return ""
	}
	var b strings.Builder
	b.Grow(len(s))
	for _, r := range s {
		if r < 0x20 || r == 0x7f {
			b.WriteByte(' ')
		} else {
			b.WriteRune(r)
		}
	}
	clean := strings.Join(strings.Fields(b.String()), " ")
	scrubbed, err := (&redact.Scrubber{}).Scrub(context.Background(), clean)
	if err != nil {
		return ""
	}
	return boundUTF8(scrubbed, maxBytes)
}

func normalizeCallers(in []string) []string {
	if len(in) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(in))
	out := make([]string, 0, len(in))
	for _, c := range in {
		c = strings.TrimSpace(c)
		if c == "" {
			continue
		}
		if _, dup := seen[c]; dup {
			continue
		}
		seen[c] = struct{}{}
		out = append(out, c)
	}
	sort.Strings(out)
	if len(out) > MaxFindingCallers {
		out = out[:MaxFindingCallers]
	}
	return out
}

func formatBreakingEvidenceSummary(bf devmap.BreakingFinding) string {
	var parts []string
	if bf.DirectBrokenCallers > 0 {
		parts = append(parts, fmt.Sprintf("direct_broken_callers=%d", bf.DirectBrokenCallers))
	}
	if bf.TransitiveBrokenCallers > 0 {
		parts = append(parts, fmt.Sprintf("transitive_broken_callers=%d", bf.TransitiveBrokenCallers))
	}
	if bf.UpdatedCallers > 0 {
		parts = append(parts, fmt.Sprintf("updated_callers=%d", bf.UpdatedCallers))
	}
	if summary := strings.TrimSpace(bf.Summary); summary != "" {
		parts = append(parts, summary)
	}
	return redactAndBoundText(strings.Join(parts, "; "), MaxEvidenceBytes)
}

func isBreakingGapType(gapType string) bool {
	switch gapType {
	case "breaking_symbol_removed",
		"breaking_signature_change",
		"breaking_signature_changed",
		"breaking_transitive_caller",
		"breaking_route_mismatch",
		"api_shape_mismatch":
		return true
	default:
		return false
	}
}

func normalizeBreakingGapType(gapType string) string {
	switch gapType {
	case "breaking_signature_changed":
		return "breaking_signature_change"
	case "api_shape_mismatch":
		return "breaking_route_mismatch"
	default:
		return gapType
	}
}

func normalizeDedupSymbol(path, symbol string) string {
	s := strings.TrimSpace(symbol)
	if s == "" {
		return ""
	}
	if path != "" {
		if after, ok := strings.CutPrefix(s, path+"::"); ok && after != "" {
			s = after
		}
	}
	return s
}

func severityRank(sev string) int {
	switch strings.ToLower(strings.TrimSpace(sev)) {
	case "critical", "blocking":
		return 4
	case "high":
		return 3
	case "medium":
		return 2
	case "low":
		return 1
	default:
		return 0
	}
}

func mergeFindingItem(dst *FindingItem, src FindingItem) {
	if dst.Path == "" && src.Path != "" {
		dst.Path = src.Path
	}
	if dst.Line == 0 && src.Line > 0 {
		dst.Line = src.Line
	}
	if len(src.Symbol) > len(dst.Symbol) {
		dst.Symbol = src.Symbol
	}
	if src.Blocking {
		dst.Blocking = true
	}
	if src.HardSafety {
		dst.HardSafety = true
	}
	if severityRank(src.Severity) > severityRank(dst.Severity) {
		dst.Severity = src.Severity
	}
	if len(src.Callers) > 0 {
		combined := make([]string, 0, len(dst.Callers)+len(src.Callers))
		combined = append(combined, dst.Callers...)
		combined = append(combined, src.Callers...)
		dst.Callers = normalizeCallers(combined)
	}
	if len(src.EvidenceSummary) > len(dst.EvidenceSummary) {
		dst.EvidenceSummary = src.EvidenceSummary
	}
}

type breakingDedupKey struct {
	gapType string
	path    string
	line    int
	symbol  string
}

// deduplicateBreakingFindings deterministically collapses overlapping
// breaking-change findings across BreakingCheck, DiffCheck, Preview, and
// ShapeCheck using (normalized gap_type, path, line, normalized symbol).
// Line-0 findings from engines without line numbers (Preview, ShapeCheck) also
// merge into an existing finding with the same (normalized gap_type, path,
// normalized symbol) or route mismatch symbol.
func deduplicateBreakingFindings(in []FindingItem) []FindingItem {
	if len(in) <= 1 {
		return in
	}
	out := make([]FindingItem, 0, len(in))
	exactIdx := make(map[breakingDedupKey]int, len(in))
	noLineIdx := make(map[breakingDedupKey]int, len(in))
	routeIdx := make(map[string]int)

	for _, f := range in {
		if !isBreakingGapType(f.GapType) {
			out = append(out, f)
			continue
		}
		normType := normalizeBreakingGapType(f.GapType)
		normSym := normalizeDedupSymbol(f.Path, f.Symbol)
		exactKey := breakingDedupKey{
			gapType: normType,
			path:    f.Path,
			line:    f.Line,
			symbol:  normSym,
		}
		noLineKey := breakingDedupKey{
			gapType: normType,
			path:    f.Path,
			line:    0,
			symbol:  normSym,
		}

		matched := -1
		if idx, ok := exactIdx[exactKey]; ok {
			matched = idx
		} else if normSym != "" && f.Line == 0 {
			if idx, ok := noLineIdx[noLineKey]; ok {
				matched = idx
			}
		} else if normSym != "" && f.Line > 0 {
			if idx, ok := exactIdx[noLineKey]; ok {
				matched = idx
			}
		}
		if matched < 0 && normType == "breaking_route_mismatch" && normSym != "" {
			if idx, ok := routeIdx[normSym]; ok {
				matched = idx
			}
		}

		if matched >= 0 {
			mergeFindingItem(&out[matched], f)
			exactIdx[exactKey] = matched
			if normSym != "" {
				noLineIdx[noLineKey] = matched
				if normType == "breaking_route_mismatch" {
					routeIdx[normSym] = matched
				}
			}
			continue
		}

		idx := len(out)
		out = append(out, f)
		exactIdx[exactKey] = idx
		if normSym != "" {
			if _, exists := noLineIdx[noLineKey]; !exists {
				noLineIdx[noLineKey] = idx
			}
			if normType == "breaking_route_mismatch" {
				if _, exists := routeIdx[normSym]; !exists {
					routeIdx[normSym] = idx
				}
			}
		}
	}
	return out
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
