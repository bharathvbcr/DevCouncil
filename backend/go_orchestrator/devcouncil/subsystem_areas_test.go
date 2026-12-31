package devcouncil

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/gate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func TestRegistrySubsystemAreasUsesUnifiedRepoMap(t *testing.T) {
	t.Setenv(repomap.DevmapHomeEnv, "")
	root := t.TempDir()
	graphDir := filepath.Join(root, ".devmap", "graph")
	if err := os.MkdirAll(graphDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(graphDir, "code_graph.json"), []byte(`{
		"schema_version": 2,
		"indexed_hash": "h1", "content_fingerprint": "c3:f1",
		"meta": {"devmap_rust": {"generation_id": 1}},
		"nodes": [
			{"id": "f1", "kind": "file", "path": "backend/verify/a.go", "area": "backend/verify"},
			{"id": "f2", "kind": "file", "path": "backend/policy/b.go", "area": "backend/policy"},
			{"id": "f3", "kind": "file", "path": "backend/policy/sub/c.go", "area": "backend/policy/sub"}
		],
		"edges": [
			{"source": "f1", "target": "f2", "kind": "calls", "confidence": "extracted"}
		]
	}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".devmap", "repo_map.json"), []byte(`{
		"map_engine": "devmap-rust", "generated_head": "unavailable",
		"indexed_hash": "h1", "content_fingerprint": "c3:f1", "freshness": {"generation_id": 1},
		"subsystems": [
			{"area": "backend/verify", "layer": "verification"},
			{"area": "backend/policy", "layer": "review"}
		],
		"files": [
			{"path": "backend/verify/a.go", "area": "backend/verify"},
			{"path": "backend/policy/b.go", "area": "backend/policy"},
			{"path": "backend/policy/sub/c.go", "area": "backend/policy"}
		]
	}`), 0o600); err != nil {
		t.Fatal(err)
	}

	// Named as a pair: there is no store here to ask whether they are current,
	// and what is under test is that the registry answers from the gate's map.
	m, err := repomap.LoadWithManifest(repomap.CodeGraphPath(root), repomap.RepoMapPath(root))
	if err != nil {
		t.Fatalf("LoadWithManifest: %v", err)
	}
	regFlags, err := flags.NewHarnessRegistry(filepath.Join(root, ".devcouncil", "config.yaml"))
	if err != nil {
		t.Fatalf("NewHarnessRegistry: %v", err)
	}
	g, err := gate.New(regFlags, root, m)
	if err != nil {
		t.Fatalf("gate.New: %v", err)
	}

	reg := NewRegistry(root, nil, g)
	areas := reg.SubsystemAreas()
	// Three directories and two declared subsystems: two areas is the answer only
	// when the manifest was read, and "review" could not have been inferred.
	if len(areas) != 2 || areas[0].Name != "backend/policy" || areas[0].Layer != "review" {
		t.Fatalf("Registry.SubsystemAreas() = %+v, want backend/policy (review) and backend/verify", areas)
	}
	if reg.Lease == nil || reg.Lease.AreasProvider == nil {
		t.Fatal("expected Lease.AreasProvider to be wired by NewRegistry")
	}
	leaseAreas := reg.Lease.AreasProvider()
	if len(leaseAreas) != 2 {
		t.Fatalf("Lease.AreasProvider() = %+v, want 2 areas", leaseAreas)
	}
}
