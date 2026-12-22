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
	if ev.Structural == nil || !ev.Structural.Available || ev.Structural.Degraded ||
		ev.Structural.GenerationID != 9 || ev.Structural.UnwiredFiles != 1 ||
		ev.Structural.DeadSymbols != 1 || ev.Structural.StrandedClusters != 1 ||
		ev.Structural.DuplicateGroups != 1 || ev.Structural.StructuralBloat != 1 {
		t.Fatalf("expected Report.Structural populated from structEval, got %+v", ev.Structural)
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
	if degradedEv.Structural == nil || degradedEv.Structural.Available || !degradedEv.Structural.Degraded ||
		len(degradedEv.Structural.DegradedCodes) != 1 || degradedEv.Structural.DegradedCodes[0] != verify.DegradedDiagnosticsUnavailable {
		t.Fatalf("expected degraded Report.Structural on diagnostics error, got %+v", degradedEv.Structural)
	}
	degradedMD := RenderMarkdown(degradedEv)
	if strings.Contains(degradedMD, "SECRET_STDERR_PATH") {
		t.Fatalf("degraded markdown leaked raw error text:\n%s", degradedMD)
	}
}

func TestPRGateDiagnosticsSkipsLegacyStructuralGapsNoDuplicates(t *testing.T) {
	gen := 11
	diag := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Resolved"`),
		GenerationID:  &gen,
		ScopedPaths:   []string{"pkg/a.go"},
		Unwired: devmap.DiagnosticsUnwired{
			Paths: []string{"pkg/a.go"},
			Total: 1,
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			HotspotsComputed: true,
		},
	}
	path := "pkg/a.go"
	ev := Evaluate(EvalInput{
		Range:       cleanRange(),
		Blast:       cleanBlast(),
		Diagnostics: diag,
		StructuralGaps: []verify.Gap{
			{
				ID:       "LEGACY-UNWIRED-DUP",
				GapType:  "unwired_file",
				Severity: "medium",
				File:     &path,
			},
		},
		Structural: &verify.StructuralReport{
			Available:    true,
			GenerationID: 999,
			UnwiredFiles: 99,
		},
		HeadSHA: testHead,
		Mode:    "enforce",
	})
	unwiredCount := 0
	for _, f := range ev.Findings {
		if f.GapType == "unwired_file" {
			unwiredCount++
		}
		if f.ID == "LEGACY-UNWIRED-DUP" {
			t.Fatalf("legacy StructuralGaps must be skipped when Diagnostics is set, got %+v", ev.Findings)
		}
	}
	if unwiredCount != 1 {
		t.Fatalf("expected exactly 1 unwired_file finding, got %d (%+v)", unwiredCount, ev.Findings)
	}
	if ev.Structural == nil || ev.Structural.GenerationID != 11 || ev.Structural.UnwiredFiles != 1 {
		t.Fatalf("expected Report.Structural derived from structEval (gen=11, unwired=1), got %+v", ev.Structural)
	}
}

func TestPRGateRepoCoverageGapAndDisplayTruncationAreNotices(t *testing.T) {
	gen := 21
	diag := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Available"`),
		GenerationID:  &gen,
		ScopedPaths:   []string{"pkg/a.go"},
		Dead: devmap.DiagnosticsDead{
			WalkIncomplete:        "SECRET_RAW_REPO_GAP_DETAIL",
			RepoCoverageGap:       "SECRET_RAW_REPO_GAP_DETAIL",
			ScopeCoverageGap:      "",
			DeadClustersTruncated: 2,
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				Truncated: true,
				Hidden:    3,
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			HotspotsComputed:          false,
			HotspotsStatus:            "not_run",
			HotspotsUnavailableReason: "SECRET_HOTSPOTS_DETAIL",
			DisplayTruncated:          true,
			GodNodesTruncated:         true,
		},
	}
	for _, mode := range []string{"advisory", "enforce"} {
		rep := Evaluate(EvalInput{
			Range:       cleanRange(),
			Blast:       cleanBlast(),
			Diagnostics: diag,
			HeadSHA:     testHead,
			Mode:        mode,
		})
		if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
			t.Fatalf("mode=%s: expected OutcomeSuccess/ExitPass for repo-only gap + display truncations + hotspots not_run, got outcome=%s exit=%d degraded=%+v", mode, rep.Outcome, rep.ExitCode, rep.Degraded)
		}
		if len(rep.Degraded) != 0 {
			t.Fatalf("mode=%s: expected zero degraded items, got %+v", mode, rep.Degraded)
		}
		gotNotices := map[string]bool{}
		for _, n := range rep.Notices {
			gotNotices[n.Code] = true
			if strings.Contains(n.Message, "SECRET_") {
				t.Fatalf("mode=%s: notice message leaked raw detail: %+v", mode, n)
			}
		}
		for _, want := range []string{
			verify.NoticeDiagnosticsRepoCoverageGap,
			verify.NoticeDiagnosticsDeadTruncated,
			verify.NoticeDiagnosticsClonesTruncated,
			verify.NoticeDiagnosticsHotspotsNotRun,
			verify.NoticeDiagnosticsGraphIntelTruncated,
		} {
			if !gotNotices[want] {
				t.Fatalf("mode=%s: expected notice %q, got %+v", mode, want, rep.Notices)
			}
		}
		md := RenderMarkdown(rep)
		if strings.Contains(md, "SECRET_") {
			t.Fatalf("mode=%s: markdown leaked raw notice detail:\n%s", mode, md)
		}
	}

	// Scope-touching coverage gap MUST still fail closed in enforce mode.
	scopedDiag := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Available"`),
		GenerationID:  &gen,
		ScopedPaths:   []string{"pkg/a.go"},
		Dead: devmap.DiagnosticsDead{
			WalkIncomplete:   "SECRET_SCOPE_GAP",
			RepoCoverageGap:  "SECRET_SCOPE_GAP",
			ScopeCoverageGap: "SECRET_SCOPE_GAP",
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{HotspotsComputed: true, HotspotsStatus: "computed"},
	}
	scopedRep := Evaluate(EvalInput{
		Range:       cleanRange(),
		Blast:       cleanBlast(),
		Diagnostics: scopedDiag,
		HeadSHA:     testHead,
		Mode:        "enforce",
	})
	if scopedRep.Outcome != OutcomeError || scopedRep.ExitCode != ExitError {
		t.Fatalf("expected OutcomeError/ExitError for scope_coverage_gap in enforce mode, got outcome=%s exit=%d", scopedRep.Outcome, scopedRep.ExitCode)
	}
	if len(scopedRep.Degraded) != 1 || scopedRep.Degraded[0].Code != verify.DegradedDiagnosticsDeadIncomplete {
		t.Fatalf("expected diagnostics_dead_incomplete in Degraded, got %+v", scopedRep.Degraded)
	}
}

func TestPRGateExactSpansAndFallbackLineAnchors(t *testing.T) {
	gen := 22
	blast := cleanBlast()
	blast.Seeds = []devmap.BlastSeed{
		{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::Fn", StartLine: 9, EndLine: 15},
	}
	diag := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Available"`),
		GenerationID:  &gen,
		ScopedPaths:   []string{"pkg/a.go"},
		Unwired: devmap.DiagnosticsUnwired{
			Paths: []string{"pkg/a.go"},
			Total: 1,
		},
		Dead: devmap.DiagnosticsDead{
			Items: []devmap.DeadSymbol{
				{FilePath: "pkg/a.go", Name: "orphan", Confidence: 0.9, SpanStart: 22, SpanEnd: 25},
			},
			DeadClusters: []devmap.DeadCluster{
				{
					ClusterID: 1,
					Members:   []string{"pkg/a.go::cycA"},
					MemberSpans: []devmap.DeadClusterMember{
						{ID: "pkg/a.go::cycA", FilePath: "pkg/a.go", SymbolName: "cycA", SpanStart: 31, SpanEnd: 35},
					},
					Size:       2,
					Confidence: 0.5,
				},
			},
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				Items: []devmap.CloneGroup{
					{
						Kind:      "Exact",
						Signature: 0x1234,
						MinNodes:  12,
						Members: []devmap.CloneMember{
							{FilePath: "pkg/a.go", SymbolName: "dupA", SpanStart: 900, SpanEnd: 1000, StartLine: 44, EndLine: 52},
						},
					},
				},
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			HotspotsComputed: true,
			HotspotsStatus:   "computed",
			GodNodes: []devmap.GodNode{
				{ID: "pkg/a.go::Hub", Path: "pkg/a.go", Name: "Hub", Degree: 30, SpanStart: 63, SpanEnd: 80},
			},
		},
	}
	rep := Evaluate(EvalInput{
		Range:       cleanRange(),
		Blast:       blast,
		Diagnostics: diag,
		Previews: []PreviewCheckResult{
			{
				Path: "pkg/a.go",
				Report: &devmap.PreviewReport{
					FilePath:       "pkg/a.go",
					ParseStatus:    "Ok",
					DeltaAvailable: true,
					Symbols: []devmap.PreviewSymbol{
						{SymbolName: "OldAPI", QualifiedName: "pkg/a.go::OldAPI", Change: devmap.PreviewChangeRemoved, SpanStart: 88, SpanEnd: 92},
					},
				},
			},
		},
		ShapeCheck: &devmap.ShapeCheckReport{
			Scan: devmap.RouteScanStatus{Complete: true},
			Mismatches: []devmap.ShapeCheckItem{
				{Route: "/v1/items", Verb: "GET", RouteID: "GET /v1/items", File: "pkg/routes.go", SpanStart: 105, SpanEnd: 112, Mismatch: true, MissingInHandler: []string{"id"}},
			},
		},
		HeadSHA: testHead,
		Mode:    "advisory",
	})

	wantLines := map[string]int{
		"unwired_file":            9,   // fallback to Blast.Seeds StartLine for pkg/a.go
		"dead_symbol":             22,  // exact DeadSymbol.SpanStart
		"stranded_code":           31,  // exact DeadCluster.MemberSpans[0].SpanStart
		"duplicate_code":          44,  // exact CloneMember.StartLine
		"structural_bloat":        63,  // exact GodNode.SpanStart
		"breaking_symbol_removed": 88,  // exact PreviewSymbol.SpanStart
		"api_shape_mismatch":      105, // exact ShapeCheckItem.SpanStart
	}
	gotLines := map[string]int{}
	for _, f := range rep.Findings {
		if f.Path != "" && f.Line <= 0 {
			t.Fatalf("finding %s with path %q must have Line >= 1, got %+v", f.GapType, f.Path, f)
		}
		gotLines[f.GapType] = f.Line
	}
	for gapType, want := range wantLines {
		if gotLines[gapType] != want {
			t.Fatalf("gapType %s: expected Line=%d, got %d (all findings: %+v)", gapType, want, gotLines[gapType], rep.Findings)
		}
	}
}
