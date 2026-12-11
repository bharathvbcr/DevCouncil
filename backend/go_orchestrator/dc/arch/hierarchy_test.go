package arch_test

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/arch"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func writeTestCodeGraph(t *testing.T, root string, extraEdges ...map[string]any) {
	t.Helper()
	t.Setenv(repomap.DevmapHomeEnv, "")
	graphDir := filepath.Join(root, ".devcouncil", "graph")
	if err := os.MkdirAll(graphDir, 0o755); err != nil {
		t.Fatal(err)
	}
	var nodes []map[string]any
	for _, f := range []string{
		"api/handler.go",
		"service/order.go",
		"core/auth/token.go",
		"storage/db.go",
		"cli/cmd.go",
	} {
		area := filepath.ToSlash(filepath.Dir(f))
		nodes = append(nodes,
			map[string]any{"id": f, "kind": "file", "path": f, "area": area},
			map[string]any{"id": f + "::Run", "kind": "function", "path": f, "area": area},
		)
	}
	edges := []map[string]any{
		{
			"source": "api/handler.go::Run", "target": "service/order.go::Run",
			"kind": "calls", "confidence": repomap.ConfidenceExtracted,
		},
	}
	edges = append(edges, extraEdges...)
	raw, err := json.Marshal(map[string]any{
		"schema_version": 2,
		"generated_head": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		"meta": map[string]any{
			"devmap_rust": map[string]any{
				"generation_id":   7,
				"analysis_status": "complete",
			},
		},
		"nodes": nodes,
		"edges": edges,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(graphDir, "code_graph.json"), raw, 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestHierarchyAdapterImplementsSubsystemMapAndEvaluatesBoundaries(t *testing.T) {
	root := t.TempDir()
	writeTestCodeGraph(t, root)

	h, err := arch.LoadHierarchy(root, nil)
	if err != nil {
		t.Fatalf("LoadHierarchy: %v", err)
	}
	if h == nil {
		t.Fatal("LoadHierarchy returned nil for valid graph")
	}

	// Compile-time + runtime check that HierarchyAdapter satisfies policy.SubsystemMap.
	var sm policy.SubsystemMap = h
	if area, ok := sm.AreaForPath("api/handler.go"); !ok || area != "api" {
		t.Fatalf("AreaForPath(api/handler.go) = (%q, %v), want (api, true)", area, ok)
	}
	if !sm.AreNeighbors("api", "service") {
		t.Fatal("expected api and service to be neighbors")
	}
	if sm.AreNeighbors("api", "storage") {
		t.Fatal("expected api and storage not to be neighbors")
	}
	if sm.NeighborsArePermissive() {
		t.Fatal("expected sparse 5-subsystem graph not to be permissive")
	}
	digest := h.GenerationDigest(context.Background())
	if len(digest) != 64 {
		t.Fatalf("GenerationDigest = %q (len %d), want 64-hex SHA-256", digest, len(digest))
	}

	// Direct neighbor allowed when includeDirectNeighbors=true.
	eval := h.EvaluatePaths(context.Background(),
		[]string{"api/handler.go", "service/order.go"},
		[]string{"api"},
		[]string{"core/auth"},
		true,
	)
	if len(eval.OutOfScopeSubsystems) != 0 || len(eval.ProtectedViolations) != 0 || len(eval.DegradedReasons) != 0 {
		t.Fatalf("expected clean evaluation within direct neighbor cone, got %+v", eval)
	}

	// Protected layer violation + out-of-scope subsystem.
	bad := h.EvaluatePaths(context.Background(),
		[]string{"api/handler.go", "core/auth/token.go", "storage/db.go"},
		[]string{"api"},
		[]string{"core/auth"},
		false,
	)
	if !slices.Equal(bad.OutOfScopeSubsystems, []string{"core/auth", "storage"}) {
		t.Fatalf("OutOfScopeSubsystems = %v, want [core/auth storage]", bad.OutOfScopeSubsystems)
	}
	if len(bad.ProtectedViolations) != 1 || bad.ProtectedViolations[0].Layer != "core/auth" || bad.ProtectedViolations[0].Subsystem != "core/auth" {
		t.Fatalf("ProtectedViolations = %+v, want 1 violation on core/auth", bad.ProtectedViolations)
	}
}

func TestHierarchyAdapterAttributeBlast(t *testing.T) {
	root := t.TempDir()
	writeTestCodeGraph(t, root)

	h, err := arch.LoadHierarchy(root, nil)
	if err != nil || h == nil {
		t.Fatalf("LoadHierarchy: %v", err)
	}
	blast := &devmap.Blast{
		ChangedFiles: []devmap.BlastChangedFile{
			{Path: "api/handler.go", Status: "modified"},
			{Path: "service/order.go", Status: "modified"},
		},
		Seeds: []devmap.BlastSeed{
			{FilePath: "api/handler.go", QualifiedName: "api.Run"},
		},
		Impacted: []devmap.BlastImpact{
			{Distance: 1, FilePath: "service/order.go", QualifiedName: "service.Run"},
			{Distance: 2, FilePath: "cli/cmd.go", QualifiedName: "cli.Run"},
		},
		Tests: []devmap.BlastTest{
			{Distance: 1, Path: "api/handler.go"},
		},
	}
	subs := h.AttributeBlast(blast)
	if len(subs) != 3 {
		t.Fatalf("AttributeBlast len = %d, want 3: %+v", len(subs), subs)
	}
	if subs[0].Subsystem != "api" || subs[0].ChangedFilesCount != 1 || subs[0].SeedsCount != 1 || subs[0].AffectedTests != 1 {
		t.Fatalf("unexpected api blast attribution: %+v", subs[0])
	}
	if subs[1].Subsystem != "cli" || subs[1].ImpactedCount != 1 {
		t.Fatalf("unexpected cli blast attribution: %+v", subs[1])
	}
	if subs[2].Subsystem != "service" || subs[2].ChangedFilesCount != 1 || subs[2].ImpactedCount != 1 {
		t.Fatalf("unexpected service blast attribution: %+v", subs[2])
	}
}
