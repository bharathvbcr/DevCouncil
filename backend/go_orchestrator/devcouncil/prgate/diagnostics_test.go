package prgate

import (
	"errors"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func TestPRGateStructuralDiagnosticsPrivacyAndFailClosed(t *testing.T) {
	gen := 9
	diag := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Resolved"`),
		GenerationID:  &gen,
		ScopedPaths:   []string{".env.production", "pkg/a.go"},
		Dead: devmap.DiagnosticsDead{
			Items: []devmap.DeadSymbol{
				{
					Name:       "SECRET_DEAD_SYMBOL_DO_NOT_LEAK",
					FilePath:   ".env.production",
					Confidence: 0.95,
				},
			},
			DeadClusters: []devmap.DeadCluster{
				{
					ClusterID:  1,
					Size:       2,
					Members:    []string{"pkg/a.go::SECRET_CLUSTER_MEMBER_DO_NOT_LEAK"},
					Confidence: 0.9,
					Reason:     "SECRET_REASON_DO_NOT_LEAK",
				},
			},
		},
		Unwired: devmap.DiagnosticsUnwired{
			Paths: []string{"pkg/a.go"},
			Total: 1,
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				Items: []devmap.CloneGroup{
					{
						Kind:      "exact",
						Signature: 999,
						Members: []devmap.CloneMember{
							{SymbolName: "SECRET_CLONE_SYMBOL_DO_NOT_LEAK", FilePath: "pkg/a.go", SpanStart: 1, SpanEnd: 10},
							{SymbolName: "OtherClone", FilePath: "pkg/b.go", SpanStart: 1, SpanEnd: 10},
						},
					},
				},
				Total: 1,
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			GodNodes: []devmap.GodNode{
				{ID: "n1", Name: "SECRET_GOD_NODE_DO_NOT_LEAK", Path: "pkg/a.go", FanIn: 20, FanOut: 20, Degree: 40},
			},
			HotspotsComputed: true,
		},
	}

	rng := cleanRange()
	rng.ChangedFiles = []string{"pkg/a.go", ".env.production"}
	blast := cleanBlast()
	blast.ChangedFiles = append(blast.ChangedFiles, devmap.BlastChangedFile{Path: ".env.production", Status: "modified"})
	ev := Evaluate(EvalInput{
		Range:       rng,
		Blast:       blast,
		Diagnostics: diag,
		HeadSHA:     testHead,
		Mode:        "enforce",
	})

	if ev.Outcome != OutcomeFailure || ev.ExitCode != ExitFail {
		t.Fatalf("expected OutcomeFailure/ExitFail in enforce mode, got outcome=%s exit=%d degraded=%+v", ev.Outcome, ev.ExitCode, ev.Degraded)
	}
	foundGate := false
	for _, g := range ev.GatesRun {
		if g == "structural_diagnostics" {
			foundGate = true
		}
	}
	if !foundGate {
		t.Fatalf("expected structural_diagnostics in GatesRun, got %+v", ev.GatesRun)
	}

	// Render Markdown, SARIF, and Annotations and ensure ZERO raw symbol names,
	// raw reasons, or secret paths leak into any rendered surface.
	md := RenderMarkdown(ev)
	sarifBytes, err := RenderSARIF(ev)
	if err != nil {
		t.Fatalf("RenderSARIF failed: %v", err)
	}
	annLines := RenderAnnotations(ev)

	surfaces := map[string]string{
		"markdown":    md,
		"sarif":       string(sarifBytes),
		"annotations": strings.Join(annLines, "\n"),
	}
	forbidden := []string{
		"SECRET_DEAD_SYMBOL_DO_NOT_LEAK",
		"SECRET_CLUSTER_MEMBER_DO_NOT_LEAK",
		"SECRET_REASON_DO_NOT_LEAK",
		"SECRET_CLONE_SYMBOL_DO_NOT_LEAK",
		"SECRET_GOD_NODE_DO_NOT_LEAK",
		".env.production",
	}
	for surface, body := range surfaces {
		for _, bad := range forbidden {
			if strings.Contains(body, bad) {
				t.Fatalf("%s leaked forbidden string %q:\n%s", surface, bad, body)
			}
		}
	}
	if !strings.Contains(md, "`secret_path`") {
		t.Fatalf("expected redacted secret path marker in markdown:\n%s", md)
	}

	// Advisory mode: findings do not cause non-zero exit code.
	adv := Evaluate(EvalInput{
		Range:       cleanRange(),
		Blast:       cleanBlast(),
		Diagnostics: diag,
		HeadSHA:     testHead,
		Mode:        "advisory",
	})
	if adv.Outcome != OutcomeSuccess || adv.ExitCode != ExitPass {
		t.Fatalf("expected OutcomeSuccess/ExitPass in advisory mode, got outcome=%s exit=%d", adv.Outcome, adv.ExitCode)
	}

	// Fail closed on degraded diagnostics error.
	degradedEv := Evaluate(EvalInput{
		Range:          cleanRange(),
		Blast:          cleanBlast(),
		DiagnosticsErr: errors.New("SECRET_STDERR_PATH_/home/user/.secret"),
		HeadSHA:        testHead,
		Mode:           "enforce",
	})
	if degradedEv.Outcome != OutcomeError || degradedEv.ExitCode != ExitError {
		t.Fatalf("expected OutcomeError/ExitError on diagnostics error, got outcome=%s exit=%d", degradedEv.Outcome, degradedEv.ExitCode)
	}
	degradedMD := RenderMarkdown(degradedEv)
	if strings.Contains(degradedMD, "SECRET_STDERR_PATH") {
		t.Fatalf("degraded markdown leaked raw error text:\n%s", degradedMD)
	}
}

func TestPRGateEvaluateDeduplicatesOverlappingDiagnosticsAndStructuralGaps(t *testing.T) {
	gen := 11
	diag := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Resolved"`),
		GenerationID:  &gen,
		ScopedPaths:   []string{"pkg/a.go", ".env.production"},
		Dead: devmap.DiagnosticsDead{
			Items: []devmap.DeadSymbol{
				{Name: "OrphanFn", FilePath: "pkg/a.go", Confidence: 0.95},
				{Name: "SecretDead1", FilePath: ".env.production", Confidence: 0.9},
			},
			DeadClusters: []devmap.DeadCluster{
				{ClusterID: 4, Size: 2, Members: []string{"pkg/a.go::C1", "pkg/a.go::C2"}, Confidence: 0.9},
			},
		},
		Unwired: devmap.DiagnosticsUnwired{
			Paths: []string{"pkg/a.go"},
			Total: 1,
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				Items: []devmap.CloneGroup{
					{
						Kind:      "Exact",
						Signature: 0xbeef,
						MinNodes:  40,
						Members: []devmap.CloneMember{
							{SymbolName: "DupA", FilePath: "pkg/a.go", SpanStart: 1, SpanEnd: 10},
							{SymbolName: "DupB", FilePath: "pkg/b.go", SpanStart: 1, SpanEnd: 10},
						},
					},
				},
				Total: 1,
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			GodNodes: []devmap.GodNode{
				{ID: "pkg/a.go::Hub", Name: "Hub", Path: "pkg/a.go", FanIn: 20, FanOut: 20, Degree: 40},
			},
			CircularImports: []devmap.ImportCycle{
				{Nodes: []string{"pkg/b.go", "pkg/a.go"}, Length: 2},
			},
			Hotspots: []devmap.Hotspot{
				{Path: "pkg/a.go", Churn: 15, FanIn: 10, Score: 150},
			},
			HotspotsComputed: true,
		},
	}

	// Build overlapping gaps in the exact shape EvaluateStructural produces,
	// plus two distinct non-overlapping gaps (unreachable_files and a dead symbol
	// in a second distinct secret file .env.local).
	overlappingStructuralGaps := []verify.Gap{
		{
			ID:       verify.StableGapID("", "UNWIRED-pkg/a.go"),
			GapType:  "unwired_file",
			Severity: "medium",
			Blocking: false,
			File:     strPtrTest("./pkg/a.go"),
			Evidence: []string{"pkg/a.go", "source: devmap.manifest.unwired_candidates"},
		},
		{
			ID:       verify.StableGapID("", "DEAD-pkg/a.go::OrphanFn"),
			GapType:  "dead_symbol",
			Severity: "medium",
			Blocking: false,
			File:     strPtrTest("pkg/a.go"),
			Evidence: []string{"pkg/a.go", "symbol: OrphanFn", "confidence: 0.95"},
		},
		{
			ID:       verify.StableGapID("", "STRANDED-CLUSTER-4-pkg/a.go"),
			GapType:  "stranded_code",
			Severity: "medium",
			Blocking: false,
			File:     strPtrTest("pkg/a.go"),
			Evidence: []string{"pkg/a.go", "cluster_id: 4", "cluster_size: 2"},
		},
		{
			ID:       verify.StableGapID("", "CLONE-beef-pkg/a.go"),
			GapType:  "duplicate_code",
			Severity: "low",
			Blocking: false,
			File:     strPtrTest("pkg/a.go"),
			Evidence: []string{"pkg/a.go", "symbol: DupA", "clone_kind: exact", "min_nodes: 40"},
		},
		{
			ID:          verify.StableGapID("", "BLOAT-GOD-pkg/a.go-Hub"),
			GapType:     "structural_bloat",
			Severity:    "low",
			Blocking:    false,
			File:        strPtrTest("pkg/a.go"),
			Description: "High-coupling god node Hub in pkg/a.go (degree=40, fan_in=20, fan_out=20).",
			Evidence:    []string{"pkg/a.go", "symbol: Hub", "degree: 40 (fan_in=20, fan_out=20)"},
		},
		{
			ID:       verify.StableGapID("", "BLOAT-CYCLE-pkg/a.go-2"),
			GapType:  "structural_bloat",
			Severity: "medium",
			Blocking: false,
			File:     strPtrTest("pkg/a.go"),
			Evidence: []string{"pkg/a.go", "cycle: pkg/a.go -> pkg/b.go"},
		},
		{
			ID:       verify.StableGapID("", "BLOAT-HOTSPOT-pkg/a.go"),
			GapType:  "structural_bloat",
			Severity: "low",
			Blocking: false,
			File:     strPtrTest("pkg/a.go"),
			Evidence: []string{"pkg/a.go", "hotspot: churn=15 fan_in=10 score=150.00"},
		},
		// Non-overlapping finding 1: unreachable_files
		{
			ID:       verify.StableGapID("", "STRANDED-FILE-pkg/a.go"),
			GapType:  "stranded_code",
			Severity: "medium",
			Blocking: false,
			File:     strPtrTest("pkg/a.go"),
			Evidence: []string{"pkg/a.go", "source: devmap.manifest.unreachable_files"},
		},
		// Non-overlapping finding 2: different secret path (.env.local vs .env.production)
		{
			ID:       verify.StableGapID("", "DEAD-.env.local::SecretDead2"),
			GapType:  "dead_symbol",
			Severity: "medium",
			Blocking: false,
			File:     strPtrTest(".env.local"),
			Evidence: []string{".env.local", "symbol: SecretDead2"},
		},
	}

	rng := cleanRange()
	rng.ChangedFiles = []string{"pkg/a.go", ".env.production"}
	blast := cleanBlast()
	blast.ChangedFiles = append(blast.ChangedFiles, devmap.BlastChangedFile{Path: ".env.production", Status: "modified"})

	rep := Evaluate(EvalInput{
		Mode:           "enforce",
		BaseSHA:        testBase,
		HeadSHA:        testHead,
		MergeBaseSHA:   testBase,
		Range:          rng,
		Blast:          blast,
		Diagnostics:    diag,
		StructuralGaps: overlappingStructuralGaps,
	})

	// Diagnostics produces 8 findings:
	//   blocking (4): unwired_file(pkg/a.go), dead_symbol(pkg/a.go::OrphanFn), dead_symbol(.env.production::SecretDead1), stranded_code(cluster 4)
	//   advisory (4): duplicate_code(beef), structural_bloat(god Hub), structural_bloat(cycle), structural_bloat(hotspot)
	// StructuralGaps overlaps 7 of them and adds 2 distinct advisory findings:
	//   advisory (+2): stranded_code(unreachable_files), dead_symbol(.env.local::SecretDead2)
	// Total expected: 4 blocking, 6 advisory = 10 findings (not 17!).
	if rep.Summary.BlockingFindings != 4 || rep.Summary.AdvisoryFindings != 6 || len(rep.Findings) != 10 {
		t.Fatalf("unexpected deduplicated counts: blocking=%d advisory=%d total=%d\nfindings=%+v",
			rep.Summary.BlockingFindings, rep.Summary.AdvisoryFindings, len(rep.Findings), rep.Findings)
	}

	// Verify higher severity and blocking status from EvaluateStructuralDiagnostics were preserved.
	for _, f := range rep.Findings {
		if f.GapType == "unwired_file" && f.Path == "pkg/a.go" {
			if !f.Blocking || f.Severity != "high" {
				t.Fatalf("expected unwired_file to preserve high/blocking from Diagnostics, got %+v", f)
			}
		}
		if f.GapType == "duplicate_code" && f.Path == "pkg/a.go" {
			if f.Severity != "medium" {
				t.Fatalf("expected duplicate_code to preserve medium severity from Diagnostics, got %+v", f)
			}
		}
	}

	// Verify rep.Structural is populated consistently even when in.Structural is nil.
	if rep.Structural == nil || !rep.Structural.Available || rep.Structural.GenerationID != 11 {
		t.Fatalf("expected StructuralSummary derived from Diagnostics, got %+v", rep.Structural)
	}
	if rep.Structural.UnwiredFiles != 1 || rep.Structural.DeadSymbols != 2 ||
		rep.Structural.StrandedClusters != 1 || rep.Structural.DuplicateGroups != 1 ||
		rep.Structural.StructuralBloat != 3 {
		t.Fatalf("unexpected StructuralSummary counts: %+v", rep.Structural)
	}
}

func TestPRGateEvaluateFallbackNoticeAndDriftFailClosed(t *testing.T) {
	// 1. Healthy fallback emits structural_diagnostics_fallback notice and registers gate.
	rep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		Structural: &verify.StructuralReport{
			Available:      true,
			GenerationID:   6,
			FallbackUsed:   true,
			FallbackNotice: verify.StructuralFallbackNotice,
		},
	})
	if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
		t.Fatalf("expected clean fallback pass, got outcome=%s exit=%d degraded=%+v", rep.Outcome, rep.ExitCode, rep.Degraded)
	}
	foundFallbackNotice := false
	for _, n := range rep.Notices {
		if n.Code == "structural_diagnostics_fallback" {
			foundFallbackNotice = true
		}
	}
	if !foundFallbackNotice {
		t.Fatalf("expected structural_diagnostics_fallback notice, got %+v", rep.Notices)
	}
	foundGate := false
	for _, g := range rep.GatesRun {
		if g == "structural_diagnostics" {
			foundGate = true
		}
	}
	if !foundGate {
		t.Fatalf("expected structural_diagnostics in GatesRun on fallback path, got %+v", rep.GatesRun)
	}

	// 2. Generation drift on fallback fails closed into Degraded -> OutcomeError/ExitError.
	driftRep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		Structural: &verify.StructuralReport{
			Available:       true,
			GenerationID:    6,
			Degraded:        true,
			GenerationDrift: true,
			FallbackUsed:    true,
			DegradedReasons: []string{"devmap_generation_drift: SECRET_DB_PATH"},
		},
	})
	if driftRep.Outcome != OutcomeError || driftRep.ExitCode != ExitError {
		t.Fatalf("expected fail-closed OutcomeError/ExitError on generation drift, got outcome=%s exit=%d", driftRep.Outcome, driftRep.ExitCode)
	}
	md := RenderMarkdown(driftRep)
	if strings.Contains(md, "SECRET_DB_PATH") {
		t.Fatalf("markdown leaked secret db path:\n%s", md)
	}
}
