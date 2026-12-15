package repomap

import (
	"os"
	"path/filepath"
	"testing"
)

func TestLoadUnifiesRepoMapHierarchyAndRetainsUncappedAdjacency(t *testing.T) {
	dir := t.TempDir()
	graphPath := filepath.Join(dir, "code_graph.json")
	repoMapPath := filepath.Join(dir, "repo_map.json")

	// code_graph.json has nested directories and an edge between two subsystems
	// that repo_map.json intentionally omitted from its capped neighbors list.
	graphJSON := `{
		"schema_version": 2,
		"meta": {"devmap_rust": {"generation_id": 7, "analysis_status": "ok"}},
		"nodes": [
			{"id": "f1", "kind": "file", "path": "backend/verify/sub/a.go", "area": "backend/verify/sub"},
			{"id": "f2", "kind": "file", "path": "backend/policy/sub/b.go", "area": "backend/policy/sub"},
			{"id": "f3", "kind": "file", "path": "backend/storage/c.go", "area": "backend/storage"}
		],
		"edges": [
			{"source": "f1", "target": "f2", "kind": "calls", "confidence": "extracted"},
			{"source": "f1", "target": "f3", "kind": "calls", "confidence": "extracted"}
		]
	}`
	// repo_map.json declares authoritative top-level subsystems with explicit layers
	// and a capped/empty neighbors list.
	repoMapJSON := `{
		"subsystems": [
			{"area": "backend/verify", "layer": "verification", "neighbors": []},
			{"area": "backend/policy", "layer": "policy", "neighbors": []}
		],
		"files": [
			{"path": "backend/verify/sub/a.go", "area": "backend/verify"},
			{"path": "backend/policy/sub/b.go", "area": "backend/policy"},
			{"path": "backend/storage/c.go", "area": "backend/storage"}
		]
	}`
	if err := os.WriteFile(graphPath, []byte(graphJSON), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(repoMapPath, []byte(repoMapJSON), 0o600); err != nil {
		t.Fatal(err)
	}

	m, err := Load(graphPath)
	if err != nil {
		t.Fatalf("Load failed: %v", err)
	}

	// Authoritative subsystem hierarchy from repo_map.json resolves nested files
	// to their declared subsystem boundary.
	areaA, layerA, ok := m.SubsystemForPath("backend/verify/sub/a.go")
	if !ok || areaA != "backend/verify" || layerA != "verification" {
		t.Fatalf("SubsystemForPath(a.go) = (%q, %q, %v), want (backend/verify, verification, true)", areaA, layerA, ok)
	}
	// Newly created file under a declared subsystem resolves to that subsystem.
	areaNew, ok := m.AreaForPath("backend/verify/sub/brand_new.go")
	if !ok || areaNew != "backend/verify" {
		t.Fatalf("AreaForPath(brand_new.go) = (%q, %v), want (backend/verify, true)", areaNew, ok)
	}

	// Uncapped adjacency from code_graph.json is preserved even though repo_map.json
	// had empty/capped neighbors lists.
	if !m.AreNeighbors("backend/verify", "backend/policy") {
		t.Fatalf("expected backend/verify and backend/policy to be neighbors from uncapped code_graph edges")
	}
	if !m.AreNeighbors("backend/verify", "backend/storage") {
		t.Fatalf("expected backend/verify and backend/storage to be neighbors from uncapped code_graph edges")
	}

	// Areas() exposes all areas with their layers.
	areas := m.Areas()
	if len(areas) != 3 {
		t.Fatalf("Areas() = %+v, want 3 areas", areas)
	}
	byName := map[string]AreaSummary{}
	for _, a := range areas {
		byName[a.Name] = a
	}
	if byName["backend/verify"].Layer != "verification" || byName["backend/policy"].Layer != "policy" {
		t.Fatalf("unexpected layers in Areas(): %+v", byName)
	}
	if byName["backend/storage"].Layer == "" {
		t.Fatalf("expected inferred layer for backend/storage, got empty")
	}
}

func TestLoadAcceptsOptionalAuxiliaryAreasSeparatelyFromSubsystems(t *testing.T) {
	dir := t.TempDir()
	graphPath := filepath.Join(dir, "code_graph.json")
	repoMapPath := filepath.Join(dir, "repo_map.json")

	graphJSON := `{
		"schema_version": 2,
		"meta": {"devmap_rust": {"generation_id": 8, "analysis_status": "ok"}},
		"nodes": [
			{"id": "f1", "kind": "file", "path": "backend/contracts/schema.go", "area": "backend/contracts"},
			{"id": "f2", "kind": "file", "path": "benchmarks/agenttokens/run.py", "area": "benchmarks/agenttokens"}
		],
		"edges": [
			{"source": "f1", "target": "f2", "kind": "calls", "confidence": "extracted"}
		]
	}`
	repoMapJSON := `{
		"subsystems": [
			{"area": "backend/contracts", "layer": "contracts", "neighbors": []}
		],
		"auxiliary_areas": [
			{"area": "benchmarks/agenttokens", "category": "benchmark", "layer": "tooling"},
			{"area": ".github/actions/setup", "category": "hidden_config", "layer": "config"}
		],
		"files": [
			{"path": "backend/contracts/schema.go", "area": "backend/contracts"},
			{"path": "benchmarks/agenttokens/run.py", "area": "benchmarks/agenttokens"}
		]
	}`
	if err := os.WriteFile(graphPath, []byte(graphJSON), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(repoMapPath, []byte(repoMapJSON), 0o600); err != nil {
		t.Fatal(err)
	}

	m, err := Load(graphPath)
	if err != nil {
		t.Fatalf("Load failed: %v", err)
	}

	if m.IsAuxiliaryArea("backend/contracts") {
		t.Fatalf("production subsystem backend/contracts must not be marked auxiliary")
	}
	if !m.IsAuxiliaryArea("benchmarks/agenttokens") {
		t.Fatalf("expected benchmarks/agenttokens to be marked auxiliary")
	}
	cat, ok := m.AuxiliaryCategory("benchmarks/agenttokens")
	if !ok || cat != "benchmark" {
		t.Fatalf("AuxiliaryCategory(benchmarks/agenttokens) = (%q, %v), want (benchmark, true)", cat, ok)
	}
	catCI, ok := m.AuxiliaryCategory(".github/actions/setup")
	if !ok || catCI != "hidden_config" {
		t.Fatalf("AuxiliaryCategory(.github/actions/setup) = (%q, %v), want (hidden_config, true)", catCI, ok)
	}
	if got := len(m.AuxiliaryAreas()); got != 2 {
		t.Fatalf("len(AuxiliaryAreas()) = %d, want 2", got)
	}
	// Paths under declared auxiliary areas still resolve cleanly via AreaForPath.
	areaAux, ok := m.AreaForPath(".github/actions/setup/new_step.js")
	if !ok || areaAux != ".github/actions/setup" {
		t.Fatalf("AreaForPath(new_step.js) = (%q, %v), want (.github/actions/setup, true)", areaAux, ok)
	}
}
