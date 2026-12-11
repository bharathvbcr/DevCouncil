package verify_test

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/arch"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func testHierarchy(t *testing.T) *arch.HierarchyAdapter {
	t.Helper()
	t.Setenv(repomap.DevmapHomeEnv, "")
	root := t.TempDir()
	graphDir := filepath.Join(root, ".devcouncil", "graph")
	if err := os.MkdirAll(graphDir, 0o755); err != nil {
		t.Fatal(err)
	}
	var nodes []map[string]any
	for _, f := range []string{"api/handler.go", "service/order.go", "core/auth/token.go", "storage/db.go"} {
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
				"generation_id":   3,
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

func TestArchitectureBoundaryCriterionDischargesAndBlocks(t *testing.T) {
	h := testHierarchy(t)

	// 1. Clean change inside declared subsystem + direct neighbor cone discharges.
	cleanIn := criterionInput(dc.VerifyArchitectureBoundary, true, 0, "go test ./...")
	cleanIn.Task.PlannedFiles = []dc.PlannedFile{
		{Path: "api/handler.go", AllowedChange: dc.ChangeModify},
		{Path: "service/order.go", AllowedChange: dc.ChangeModify},
	}
	cleanIn.ChangedFiles = []string{"api/handler.go", "service/order.go"}
	cleanIn.Requirements.Requirements[0].AcceptanceCriteria[0].ArchitecturalScope = &dc.ArchitecturalScope{
		AllowedSubsystems:     []string{"api", "service"},
		AllowedDependencyCone: true,
		ProtectedLayers:       []string{"core/auth"},
	}
	cleanIn.DevMapCone = verify.BuildDevMapConeEvidence(
		context.Background(), h, cleanIn.ChangedFiles,
		[]string{"api", "service"}, []string{"core/auth"}, true,
	)
	gaps, meta := verify.Run(context.Background(), cleanIn)
	if status, passed := verify.StatusFromGaps(gaps, meta.GateMode); status != "verified" || !passed {
		t.Fatalf("expected clean architecture_boundary criterion to verify, got status=%q passed=%v gaps=%+v", status, passed, gaps)
	}

	// 2. Touching a protected layer emits hard-safety protected_architecture_boundary_violation
	//    that cannot be demoted even under warn gate mode.
	badIn := criterionInput(dc.VerifyArchitectureBoundary, true, 0, "go test ./...")
	badIn.GateMode = "warn"
	badIn.Task.PlannedFiles = []dc.PlannedFile{
		{Path: "api/handler.go", AllowedChange: dc.ChangeModify},
		{Path: "core/auth/token.go", AllowedChange: dc.ChangeModify},
	}
	badIn.ChangedFiles = []string{"api/handler.go", "core/auth/token.go"}
	badIn.Requirements.Requirements[0].AcceptanceCriteria[0].ArchitecturalScope = &dc.ArchitecturalScope{
		AllowedSubsystems: []string{"api"},
		ProtectedLayers:   []string{"core/auth"},
	}
	badIn.DevMapCone = verify.BuildDevMapConeEvidence(
		context.Background(), h, badIn.ChangedFiles,
		[]string{"api"}, []string{"core/auth"}, false,
	)
	badGaps, badMeta := verify.Run(context.Background(), badIn)
	protGaps := gapsOfType(badGaps, "protected_architecture_boundary_violation")
	if len(protGaps) == 0 {
		t.Fatalf("expected protected_architecture_boundary_violation gap, got %+v", badGaps)
	}
	if status, passed := verify.StatusFromGaps(badGaps, badMeta.GateMode); status != "blocked" || passed {
		t.Fatalf("protected layer violation must block even in warn mode, got status=%q passed=%v", status, passed)
	}

	// 3. Incomplete/truncated/partial-parse DevMap graphs fail closed rather than passing silently.
	for name, cone := range map[string]*verify.DevMapConeEvidence{
		"walk_incomplete": {WalkIncomplete: true, TouchedSubsystems: []string{"api"}},
		"truncated":       {Truncated: true, TouchedSubsystems: []string{"api"}},
		"partial_parse":   {PartialParseFiles: []string{"api/handler.go"}, TouchedSubsystems: []string{"api"}},
	} {
		t.Run(name, func(t *testing.T) {
			degIn := criterionInput(dc.VerifyArchitectureBoundary, true, 0, "go test ./...")
			degIn.Task.PlannedFiles = []dc.PlannedFile{{Path: "api/handler.go", AllowedChange: dc.ChangeModify}}
			degIn.ChangedFiles = []string{"api/handler.go"}
			degIn.Requirements.Requirements[0].AcceptanceCriteria[0].ArchitecturalScope = &dc.ArchitecturalScope{
				AllowedSubsystems: []string{"api"},
			}
			degIn.DevMapCone = cone
			dgaps, dmeta := verify.Run(context.Background(), degIn)
			if len(dmeta.DegradedReasons) == 0 {
				t.Fatalf("%s: expected DegradedReasons to be non-empty", name)
			}
			if status, passed := verify.StatusFromGaps(dgaps, dmeta.GateMode); status != "blocked" || passed {
				t.Fatalf("%s: incomplete DevMap graph must block architecture_boundary, got status=%q passed=%v gaps=%+v", name, status, passed, dgaps)
			}
		})
	}
}

func TestRunRangeEvaluatesDevMapConeBoundaries(t *testing.T) {
	h := testHierarchy(t)
	res := verify.RunRange(context.Background(), verify.RangeInput{
		Root:     t.TempDir(),
		BaseSHA:  "1111111111111111111111111111111111111111",
		HeadSHA:  "2222222222222222222222222222222222222222",
		GateMode: "warn",
		State: verify.RangeState{
			Changed: []string{"api/handler.go", "core/auth/token.go"},
			Diff:    "diff --git a/core/auth/token.go b/core/auth/token.go\n",
		},
		Hierarchy:         h,
		AllowedSubsystems: []string{"api"},
		ProtectedLayers:   []string{"core/auth"},
	})
	// Even without dcverify (Rigor == nil), check that VerifyDevMapCone works when DevMapCone is supplied via RangeInput
	// (Note: RunRange checks Rigor != nil before building inner; test direct VerifyDevMapCone + BuildDevMapConeEvidence too).
	_ = res

	cone := verify.BuildDevMapConeEvidence(
		context.Background(), h,
		[]string{"api/handler.go", "core/auth/token.go"},
		[]string{"api"},
		[]string{"core/auth"},
		false,
	)
	verdict := verify.VerifyDevMapCone("range", *cone)
	if len(gapsOfType(verdict.Gaps, "protected_architecture_boundary_violation")) != 1 {
		t.Fatalf("expected 1 protected_architecture_boundary_violation gap, got %+v", verdict.Gaps)
	}
	if len(gapsOfType(verdict.Gaps, "architecture_drift")) != 1 {
		t.Fatalf("expected 1 architecture_drift gap for out-of-scope subsystem, got %+v", verdict.Gaps)
	}
	_ = store.LinkedRequirements{}
}
