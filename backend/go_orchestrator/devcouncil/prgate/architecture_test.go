package prgate_test

import (
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/arch"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func prgateTestHierarchy(t *testing.T) *arch.HierarchyAdapter {
	t.Helper()
	t.Setenv(repomap.DevmapHomeEnv, "")
	root := t.TempDir()
	graphDir := filepath.Join(root, ".devcouncil", "graph")
	if err := os.MkdirAll(graphDir, 0o755); err != nil {
		t.Fatal(err)
	}
	var nodes []map[string]any
	for _, f := range []string{"api/handler.go", "service/order.go", "core/auth/token.go"} {
		area := filepath.ToSlash(filepath.Dir(f))
		nodes = append(nodes,
			map[string]any{"id": f, "kind": "file", "path": f, "area": area},
			map[string]any{"id": f + "::F", "kind": "function", "path": f, "area": area},
		)
	}
	raw, err := json.Marshal(map[string]any{
		"schema_version": 2,
		"meta": map[string]any{
			"devmap_rust": map[string]any{
				"generation_id":   11,
				"analysis_status": "complete",
			},
		},
		"nodes": nodes,
		"edges": []map[string]any{{
			"source": "api/handler.go::F", "target": "service/order.go::F",
			"kind": "calls", "confidence": repomap.ConfidenceExtracted,
		}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(graphDir, "code_graph.json"), raw, 0o644); err != nil {
		t.Fatal(err)
	}
	h, err := arch.LoadHierarchy(root, nil)
	if err != nil || h == nil {
		t.Fatalf("LoadHierarchy: %v", err)
	}
	return h
}

func TestQualifyBlastWithHierarchyAttributesSubsystems(t *testing.T) {
	h := prgateTestHierarchy(t)
	head := "2222222222222222222222222222222222222222"
	blast := &devmap.Blast{
		Change:   "1111111111111111111111111111111111111111.." + head,
		Complete: true,
		ChangedFiles: []devmap.BlastChangedFile{
			{Path: "api/handler.go", Status: "modified"},
			{Path: "core/auth/token.go", Status: "modified"},
		},
		Seeds: []devmap.BlastSeed{
			{FilePath: "api/handler.go", QualifiedName: "api.F"},
		},
		Impacted: []devmap.BlastImpact{
			{Distance: 1, FilePath: "service/order.go", QualifiedName: "service.F"},
		},
		Tests: []devmap.BlastTest{
			{Distance: 1, Path: "api/handler.go"},
		},
	}

	q := prgate.QualifyBlastWithHierarchy(blast, nil, head, h)
	if !q.Available || q.Error {
		t.Fatalf("expected valid blast qualification, got %+v", q)
	}
	if !slices.Equal(q.TouchedSubsystems, []string{"api", "core/auth"}) {
		t.Fatalf("TouchedSubsystems = %v, want [api core/auth]", q.TouchedSubsystems)
	}
	if len(q.Subsystems) != 3 {
		t.Fatalf("Subsystems = %+v, want 3 entries", q.Subsystems)
	}
	if q.Subsystems[0].Subsystem != "api" || q.Subsystems[0].ChangedFilesCount != 1 || q.Subsystems[0].SeedsCount != 1 || q.Subsystems[0].AffectedTests != 1 {
		t.Fatalf("unexpected api attribution: %+v", q.Subsystems[0])
	}
	if q.Subsystems[1].Subsystem != "core/auth" || q.Subsystems[1].ChangedFilesCount != 1 {
		t.Fatalf("unexpected core/auth attribution: %+v", q.Subsystems[1])
	}
	if q.Subsystems[2].Subsystem != "service" || q.Subsystems[2].ImpactedCount != 1 {
		t.Fatalf("unexpected service attribution: %+v", q.Subsystems[2])
	}
}

func TestEvaluateBlocksProtectedBoundaryUnderWarnMode(t *testing.T) {
	h := prgateTestHierarchy(t)
	base := "1111111111111111111111111111111111111111"
	head := "2222222222222222222222222222222222222222"
	blast := &devmap.Blast{
		Change:   base + ".." + head,
		Complete: true,
		ChangedFiles: []devmap.BlastChangedFile{
			{Path: "api/handler.go", Status: "modified"},
			{Path: "core/auth/token.go", Status: "modified"},
		},
	}
	rep := prgate.Evaluate(prgate.EvalInput{
		Mode:         "warn",
		BaseSHA:      base,
		HeadSHA:      head,
		MergeBaseSHA: base,
		Range: verify.RangeResult{
			Status:       "verified",
			Passed:       true,
			GateMode:     "warn",
			ChangedFiles: []string{"api/handler.go", "core/auth/token.go"},
			RigorApplied: []string{"secret_scan", "stub_detection"},
		},
		Blast:             blast,
		Hierarchy:         h,
		AllowedSubsystems: []string{"api"},
		ProtectedLayers:   []string{"core/auth"},
	})
	if rep.Outcome != prgate.OutcomeFailure || rep.ExitCode != prgate.ExitFail {
		t.Fatalf("expected warn mode to fail on protected architectural boundary violation, got outcome=%q exit=%d report=%+v", rep.Outcome, rep.ExitCode, rep)
	}
	var foundProtected bool
	for _, f := range rep.Findings {
		if f.GapType == "protected_architecture_boundary_violation" {
			foundProtected = true
			if !f.HardSafety || !f.Blocking || f.Subsystem != "core/auth" {
				t.Fatalf("unexpected protected finding attribution: %+v", f)
			}
		}
	}
	if !foundProtected {
		t.Fatalf("expected protected_architecture_boundary_violation in findings, got %+v", rep.Findings)
	}
}
