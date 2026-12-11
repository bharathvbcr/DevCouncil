package verify

import (
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
)

func sampleDiagnosticsEnvelope() *devmap.Diagnostics {
	line10 := 10
	gen := 5
	return &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Resolved"`),
		GenerationID:  &gen,
		ScopedPaths:   []string{"pkg/changed.go"},
		Dead: devmap.DiagnosticsDead{
			Resolution: []byte(`"Resolved"`),
			Items: []devmap.DeadSymbol{
				{
					Name:       "OrphanFunc",
					FilePath:   "pkg/changed.go",
					Confidence: 0.9,
					Evidence:   &devmap.DeadEvidence{FirstLine: &line10},
				},
				{
					Name:       "LegacyDeadOutsideScope",
					FilePath:   "legacy/old.go",
					Confidence: 0.95,
				},
			},
			Total: 2,
			DeadClusters: []devmap.DeadCluster{
				{
					ClusterID:  1,
					Size:       2,
					Members:    []string{"pkg/changed.go::CycleA", "pkg/changed.go::CycleB"},
					Confidence: 0.85,
					Reason:     "mutually recursive dead pair",
				},
				{
					ClusterID:  2,
					Size:       2,
					Members:    []string{"legacy/old.go::OldA", "legacy/old.go::OldB"},
					Confidence: 0.85,
				},
			},
		},
		Unwired: devmap.DiagnosticsUnwired{
			Paths: []string{"pkg/changed.go", "legacy/unwired.go"},
			Total: 2,
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				Resolution: []byte(`"Resolved"`),
				Items: []devmap.CloneGroup{
					{
						Kind:      "exact",
						Signature: 12345,
						MinNodes:  12,
						Members: []devmap.CloneMember{
							{SymbolName: "DupChanged", QualifiedName: "pkg/changed.go::DupChanged", FilePath: "pkg/changed.go", SpanStart: 20, SpanEnd: 40},
							{SymbolName: "DupOther", QualifiedName: "pkg/other.go::DupOther", FilePath: "pkg/other.go", SpanStart: 5, SpanEnd: 25},
						},
					},
				},
				Total: 1,
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			GodNodes: []devmap.GodNode{
				{ID: "n1", Name: "HugeHub", Path: "pkg/changed.go", FanIn: 20, FanOut: 15, Degree: 35},
			},
			CircularImports: []devmap.ImportCycle{
				{Nodes: []string{"pkg/changed.go", "pkg/other.go"}, Length: 2},
			},
			Hotspots: []devmap.Hotspot{
				{Path: "pkg/changed.go", Churn: 12, FanIn: 9, Score: 108.0},
			},
			HotspotsComputed: true,
		},
	}
}

func TestEvaluateStructuralDiagnosticsScopingAndGapTypes(t *testing.T) {
	diag := sampleDiagnosticsEnvelope()

	res := EvaluateStructuralDiagnostics("T-1", diag, nil, []string{"pkg/changed.go"}, "enforce")
	if len(res.Degraded) != 0 {
		t.Fatalf("expected no degraded signals for complete envelope, got %+v", res.Degraded)
	}

	byType := map[string][]Gap{}
	for _, g := range res.Gaps {
		if g.File != nil && strings.HasPrefix(*g.File, "legacy/") {
			t.Fatalf("out-of-scope legacy file leaked into gaps: %+v", g)
		}
		if strings.Contains(strings.ToLower(g.RecommendedFix), "delete") {
			t.Fatalf("recommended fix must never suggest automatic deletion: %q", g.RecommendedFix)
		}
		byType[g.GapType] = append(byType[g.GapType], g)
	}

	for _, want := range []string{"unwired_file", "dead_symbol", "stranded_code", "duplicate_code", "structural_bloat"} {
		if len(byType[want]) == 0 {
			t.Fatalf("expected gap of type %q, got types %+v", want, byType)
		}
		if cat := dc.CategoryForGapType(want); cat == "" {
			t.Fatalf("dc.CategoryForGapType(%q) returned empty", want)
		}
	}

	// In enforce mode: high-confidence unwired_file, dead_symbol, stranded_code block;
	// duplicate_code and structural_bloat remain advisory.
	if !byType["unwired_file"][0].Blocking {
		t.Fatalf("expected unwired_file to block in enforce mode")
	}
	if !byType["dead_symbol"][0].Blocking {
		t.Fatalf("expected high-confidence dead_symbol to block in enforce mode")
	}
	if !byType["stranded_code"][0].Blocking {
		t.Fatalf("expected high-confidence stranded_code to block in enforce mode")
	}
	if byType["duplicate_code"][0].Blocking {
		t.Fatalf("expected duplicate_code to remain non-blocking")
	}
	for _, g := range byType["structural_bloat"] {
		if g.Blocking {
			t.Fatalf("expected structural_bloat to remain non-blocking: %+v", g)
		}
	}

	// Advisory mode: nothing blocks.
	adv := EvaluateStructuralDiagnostics("T-1", diag, nil, []string{"pkg/changed.go"}, "advisory")
	for _, g := range adv.Gaps {
		if g.Blocking {
			t.Fatalf("expected non-blocking gap in advisory mode: %+v", g)
		}
	}

	// Off mode: emits nothing.
	off := EvaluateStructuralDiagnostics("T-1", diag, nil, []string{"pkg/changed.go"}, "off")
	if len(off.Gaps) != 0 || len(off.Degraded) != 0 {
		t.Fatalf("expected empty result in off mode, got %+v", off)
	}

	// Next actions cover every emitted gap type; new structural actions never instruct deletion.
	actions := BuildNextActions(res.Gaps, false)
	if len(actions) == 0 {
		t.Fatalf("expected next actions for structural gaps")
	}
	for _, a := range actions {
		if (a.GapType == "duplicate_code" || a.GapType == "structural_bloat") && strings.Contains(strings.ToLower(a.Action), "delete") {
			t.Fatalf("next action for %s must not instruct deletion: %+v", a.GapType, a)
		}
	}
}

func TestEvaluateStructuralDiagnosticsFailsClosedOnIncomplete(t *testing.T) {
	// 1. Error fails closed.
	errRes := EvaluateStructuralDiagnostics("T-1", nil, errors.New("devmap crashed"), []string{"pkg/a.go"}, "enforce")
	if len(errRes.Degraded) != 1 || errRes.Degraded[0].Code != DegradedDiagnosticsUnavailable {
		t.Fatalf("expected diagnostics_unavailable on error, got %+v", errRes.Degraded)
	}

	// 2. Incomplete flags across passes all produce degraded reasons.
	gen := 1
	diag := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Resolved"`),
		GenerationID:  &gen,
		Dead: devmap.DiagnosticsDead{
			WalkIncomplete:         "budget hit",
			DeadClustersIncomplete: "cycle budget hit",
			DeadClustersTruncated:  2,
		},
		Unwired: devmap.DiagnosticsUnwired{
			IncompleteReason: "import graph partial",
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				WalkIncomplete: "clone walk cap",
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			HotspotsComputed:          false,
			HotspotsUnavailableReason: "churn disabled",
		},
	}
	res := EvaluateStructuralDiagnostics("T-1", diag, nil, []string{"pkg/a.go"}, "enforce")
	codes := map[string]bool{}
	for _, d := range res.Degraded {
		codes[d.Code] = true
	}
	for _, want := range []string{
		DegradedDiagnosticsDeadIncomplete,
		DegradedDiagnosticsDeadClustersIncomplete,
		DegradedDiagnosticsDeadTruncated,
		DegradedDiagnosticsUnwiredIncomplete,
		DegradedDiagnosticsClonesIncomplete,
		DegradedDiagnosticsGraphIntelIncomplete,
	} {
		if !codes[want] {
			t.Fatalf("expected degraded code %q, got %+v", want, res.Degraded)
		}
	}
}

func TestVerifyRunIntegratesStructuralDiagnostics(t *testing.T) {
	diag := sampleDiagnosticsEnvelope()
	task := &store.Task{
		ID:    "T-42",
		Title: "Wire structural diagnostics",
	}
	gaps, meta := Run(context.Background(), Input{
		Root:              t.TempDir(),
		Task:              task,
		GateMode:          "enforce",
		ChangedFiles:      []string{"pkg/changed.go"},
		DiffContent:       "diff --git a/pkg/changed.go b/pkg/changed.go\n+func x() {}\n",
		WorkPresent:       true,
		DevMapDiagnostics: diag,
	})
	foundUnwired := false
	hasBlocking := false
	for _, g := range gaps {
		if g.GapType == "unwired_file" {
			foundUnwired = true
		}
		if g.Blocking {
			hasBlocking = true
		}
	}
	if !foundUnwired || !hasBlocking {
		t.Fatalf("expected blocking unwired_file gap in verify.Run result, got gaps=%+v meta=%+v", gaps, meta)
	}

	// Fail closed when diagnostics error is passed.
	_, degradedMeta := Run(context.Background(), Input{
		Root:                 t.TempDir(),
		Task:                 task,
		GateMode:             "enforce",
		ChangedFiles:         []string{"pkg/changed.go"},
		DiffContent:          "diff --git a/pkg/changed.go b/pkg/changed.go\n+func x() {}\n",
		WorkPresent:          true,
		DevMapDiagnosticsErr: errors.New("binary missing"),
	})
	if len(degradedMeta.DegradedReasons) == 0 {
		t.Fatalf("expected degraded reasons in verify.Run when DevMapDiagnosticsErr is set")
	}
}
