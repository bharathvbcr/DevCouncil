package verify

import (
	"context"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
)

type stubStructuralClient struct {
	statuses    []*devmap.Status
	statusCalls int
	dead        devmap.DeadResult
	deadErr     error
	clones      *devmap.ClonesResult
	clonesErr   error
	manifest    *devmap.ManifestDiagnostics
	manifestErr error
}

func (s *stubStructuralClient) Status(ctx context.Context) (*devmap.Status, error) {
	if len(s.statuses) == 0 {
		return &devmap.Status{DBPath: "/tmp/db.sqlite", GenerationID: 7, NodeCount: 50, EdgeCount: 100, IsFresh: true}, nil
	}
	idx := s.statusCalls
	if idx >= len(s.statuses) {
		idx = len(s.statuses) - 1
	}
	s.statusCalls++
	return s.statuses[idx], nil
}

func (s *stubStructuralClient) Dead(ctx context.Context) (devmap.DeadResult, error) {
	return s.dead, s.deadErr
}

func (s *stubStructuralClient) Clones(ctx context.Context, opts devmap.ClonesOptions) (*devmap.ClonesResult, error) {
	return s.clones, s.clonesErr
}

func (s *stubStructuralClient) StructuralManifest(ctx context.Context) (*devmap.ManifestDiagnostics, error) {
	return s.manifest, s.manifestErr
}

func TestVerifyRunEmitsAllFiveStructuralGapsScopedToChangedFiles(t *testing.T) {
	st := &devmap.Status{DBPath: "/repo/.devmap/devmap.sqlite", GenerationID: 9, NodeCount: 200, EdgeCount: 400, IsFresh: true}
	client := &stubStructuralClient{
		statuses: []*devmap.Status{st, st},
		dead: devmap.DeadResult{
			Result: devmap.Result[devmap.DeadSymbol]{
				Items: []devmap.DeadSymbol{
					{FilePath: "pkg/changed.go", Name: "unusedHelper", Confidence: 0.92, IsExempt: false},
					{FilePath: "pkg/changed.go", Name: "ExemptEntry", Confidence: 0.50, IsExempt: true},
					{FilePath: "pkg/untouched.go", Name: "oldDead", Confidence: 0.95, IsExempt: false},
				},
			},
			DeadClusters: []devmap.DeadCluster{
				{ClusterID: 3, Members: []string{"pkg/changed.go::cycleA", "pkg/changed.go::cycleB"}, Size: 2, Confidence: 0.8, Reason: "isolated component"},
				{ClusterID: 4, Members: []string{"pkg/untouched.go::x"}, Size: 1, Confidence: 0.8, Reason: "isolated"},
			},
			Excluded: &devmap.ExcludedPopulation{NotExamined: 5, Exempt: 2},
			Index:    st,
		},
		clones: &devmap.ClonesResult{
			Groups: []devmap.CloneGroup{
				{
					Kind:      "Exact",
					Signature: 0xdeadbeef,
					MinNodes:  60,
					Members: []devmap.CloneMember{
						{FilePath: "pkg/changed.go", SymbolName: "dupLogic", SpanStart: 12, SpanEnd: 40},
						{FilePath: "pkg/other.go", SymbolName: "dupLogicCopy", SpanStart: 5, SpanEnd: 33},
					},
				},
				{
					Kind:      "Structural",
					Signature: 0x1234,
					MinNodes:  50,
					Members: []devmap.CloneMember{
						{FilePath: "pkg/untouched.go", SymbolName: "u1", SpanStart: 1, SpanEnd: 10},
						{FilePath: "pkg/untouched2.go", SymbolName: "u2", SpanStart: 1, SpanEnd: 10},
					},
				},
			},
			SignedSymbols: 50,
			Index:         st,
		},
		manifest: &devmap.ManifestDiagnostics{
			GenerationID:      9,
			UnwiredCandidates: []string{"pkg/changed.go", "pkg/untouched.go"},
			UnreachableFiles:  []string{"pkg/untouched.go"},
			GraphIntel: devmap.GraphIntel{
				GodNodes:        []devmap.GodNode{{ID: "pkg/changed.go::Mega", Path: "pkg/changed.go", Name: "Mega", Degree: 40, FanIn: 25, FanOut: 15}},
				CircularImports: []devmap.ImportCycle{{Nodes: []string{"pkg/changed.go", "pkg/other.go"}, Length: 2}},
				Hotspots:        []devmap.Hotspot{{Path: "pkg/untouched.go", Churn: 20, FanIn: 10, Score: 200}},
			},
			Index: st,
		},
	}

	gaps, meta := Run(context.Background(), Input{
		Task: &store.Task{
			ID: "task-struct-1",
			PlannedFiles: []dc.PlannedFile{
				{Path: "pkg/changed.go", AllowedChange: dc.ChangeModify},
			},
		},
		GateMode:     "enforce",
		AllowNoRigor: true,
		ChangedFiles: []string{"pkg/changed.go"},
		WorkPresent:  true,
		DevMap:       client,
	})

	if meta.Structural == nil || !meta.Structural.Available || meta.Structural.Degraded {
		t.Fatalf("unexpected structural metadata: %+v", meta.Structural)
	}
	if meta.Structural.UnwiredFiles != 1 || meta.Structural.DeadSymbols != 1 ||
		meta.Structural.StrandedClusters != 1 || meta.Structural.DuplicateGroups != 1 ||
		meta.Structural.StructuralBloat != 2 {
		t.Fatalf("unexpected structural counts: %+v", meta.Structural)
	}

	seenTypes := map[string]bool{}
	for _, g := range gaps {
		if g.File != nil && *g.File == "pkg/untouched.go" {
			t.Fatalf("out-of-scope file leaked into gaps: %+v", g)
		}
		seenTypes[g.GapType] = true
	}
	// structural_bloat is advisory and routes to review: #305 set its category
	// on purpose, beside the diagnostics envelope that keeps it non-blocking.
	wantCategory := map[string]string{
		"unwired_file":     "fix_code",
		"dead_symbol":      "fix_code",
		"stranded_code":    "fix_code",
		"duplicate_code":   "fix_code",
		"structural_bloat": "review",
	}
	for _, g := range gaps {
		if g.GapType == "duplicate_code" && g.Line != nil {
			t.Errorf("duplicate_code line = %d: a clone member's span is in bytes, not lines", *g.Line)
		}
	}
	for _, want := range []string{"unwired_file", "dead_symbol", "stranded_code", "duplicate_code", "structural_bloat"} {
		if !seenTypes[want] {
			t.Errorf("missing expected gap_type %q in %+v", want, seenTypes)
		}
		if cat := dc.CategoryForGapType(want); cat != wantCategory[want] {
			t.Errorf("CategoryForGapType(%q) = %q, want %s", want, cat, wantCategory[want])
		}
	}

	// Verify routing through SplitNextActions produces actionable copy for all 5 types.
	blocking, _ := SplitNextActions(gaps)
	actionByType := map[string]string{}
	for _, act := range blocking {
		actionByType[act.GapType] = act.Action
	}
	if !strings.Contains(actionByType["dead_symbol"], "unusedHelper") {
		t.Errorf("dead_symbol action missing symbol name: %q", actionByType["dead_symbol"])
	}
	if !strings.Contains(actionByType["duplicate_code"], "pkg/changed.go") {
		t.Errorf("duplicate_code action missing file path: %q", actionByType["duplicate_code"])
	}
	if !strings.Contains(actionByType["structural_bloat"], "pkg/changed.go") {
		t.Errorf("structural_bloat action missing file path: %q", actionByType["structural_bloat"])
	}
}

func TestEvaluateStructuralDetectsGenerationDriftAndDiscardsInconsistentSnapshot(t *testing.T) {
	before := &devmap.Status{DBPath: "/repo/.devmap/devmap.sqlite", GenerationID: 10, NodeCount: 100, EdgeCount: 200, IsFresh: true}
	drifted := &devmap.Status{DBPath: "/repo/.devmap/devmap.sqlite", GenerationID: 11, NodeCount: 105, EdgeCount: 210, IsFresh: true}

	client := &stubStructuralClient{
		statuses: []*devmap.Status{before, drifted},
		dead: devmap.DeadResult{
			Result: devmap.Result[devmap.DeadSymbol]{
				Items: []devmap.DeadSymbol{{FilePath: "pkg/a.go", Name: "f", Confidence: 0.9}},
			},
			Index: before,
		},
		clones:   &devmap.ClonesResult{Index: before},
		manifest: &devmap.ManifestDiagnostics{GenerationID: 10, UnwiredCandidates: []string{"pkg/a.go"}, Index: before},
	}

	gaps, report := EvaluateStructural(context.Background(), client, "t1", []string{"pkg/a.go"}, StructuralOptions{})
	if len(gaps) != 0 {
		t.Fatalf("expected 0 gaps on generation drift (no merged inconsistent snapshot), got %+v", gaps)
	}
	if !report.Degraded || !report.GenerationDrift {
		t.Fatalf("expected degraded + generation_drift, got %+v", report)
	}
	if len(report.DegradedReasons) == 0 || !strings.Contains(report.DegradedReasons[0], "devmap_generation_drift") {
		t.Fatalf("expected devmap_generation_drift degraded reason, got %v", report.DegradedReasons)
	}
}

func TestEvaluateStructuralPropagatesIncompleteWalkAsDegraded(t *testing.T) {
	st := &devmap.Status{DBPath: "/repo/.devmap/devmap.sqlite", GenerationID: 12, NodeCount: 100, EdgeCount: 200, IsFresh: true}
	client := &stubStructuralClient{
		statuses: []*devmap.Status{st, st},
		dead: devmap.DeadResult{
			Result: devmap.Result[devmap.DeadSymbol]{
				Degraded: []string{"dead cluster scan incomplete: oversized graph"},
			},
			DeadClustersIncomplete: "oversized graph",
			Index:                  st,
		},
		clones:   &devmap.ClonesResult{Index: st},
		manifest: &devmap.ManifestDiagnostics{GenerationID: 12, Index: st},
	}

	gaps, meta := Run(context.Background(), Input{
		Task: &store.Task{
			ID:           "task-degraded",
			PlannedFiles: []dc.PlannedFile{{Path: "pkg/a.go", AllowedChange: dc.ChangeModify}},
		},
		GateMode:     "enforce",
		AllowNoRigor: true,
		ChangedFiles: []string{"pkg/a.go"},
		WorkPresent:  true,
		DevMap:       client,
	})
	status, passed, reasons := Verdict(gaps, meta)
	if status != "degraded" || passed {
		t.Fatalf("expected degraded verdict on incomplete walk, got status=%q passed=%t reasons=%v", status, passed, reasons)
	}
	if meta.Structural == nil || !meta.Structural.Degraded {
		t.Fatalf("expected Structural.Degraded=true, got %+v", meta.Structural)
	}
}
