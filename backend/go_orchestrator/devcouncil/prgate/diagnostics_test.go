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
		Attestation: cleanAttestation(),
		Diagnostics: diag,
		HeadSHA:     testHead,
		Mode:        "advisory",
	})
	if adv.Outcome != OutcomeSuccess || adv.ExitCode != ExitPass {
		t.Fatalf("expected OutcomeSuccess/ExitPass in advisory mode, got outcome=%s exit=%d", adv.Outcome, adv.ExitCode)
	}

	// Fail closed on degraded diagnostics error. The attestation is clean, so
	// the only thing between this input and a pass is the diagnostics error.
	degradedEv := Evaluate(EvalInput{
		Range:          cleanRange(),
		Blast:          cleanBlast(),
		Attestation:    cleanAttestation(),
		DiagnosticsErr: errors.New("SECRET_STDERR_PATH_/home/user/.secret"),
		HeadSHA:        testHead,
		Mode:           "enforce",
	})
	if degradedEv.Outcome != OutcomeError || degradedEv.ExitCode != ExitError || degradedEv.ErrorCode != "degraded" {
		t.Fatalf("expected OutcomeError/ExitError/degraded on diagnostics error, got outcome=%s exit=%d error_code=%s", degradedEv.Outcome, degradedEv.ExitCode, degradedEv.ErrorCode)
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
