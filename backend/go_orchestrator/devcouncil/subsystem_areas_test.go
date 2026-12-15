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
		"nodes": [
			{"id": "f1", "kind": "file", "path": "backend/verify/a.go", "area": "backend/verify"},
			{"id": "f2", "kind": "file", "path": "backend/policy/b.go", "area": "backend/policy"}
		],
		"edges": [
			{"source": "f1", "target": "f2", "kind": "calls", "confidence": "extracted"}
		]
	}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(graphDir, "repo_map.json"), []byte(`{
		"subsystems": [
			{"area": "backend/verify", "layer": "verification"},
			{"area": "backend/policy", "layer": "policy"}
		]
	}`), 0o600); err != nil {
		t.Fatal(err)
	}

	m, err := repomap.LoadForRoot(root)
	if err != nil || m == nil {
		t.Fatalf("LoadForRoot: m=%v err=%v", m, err)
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
	if len(areas) != 2 {
		t.Fatalf("Registry.SubsystemAreas() = %+v, want 2 areas", areas)
	}
	if reg.Lease == nil || reg.Lease.AreasProvider == nil {
		t.Fatal("expected Lease.AreasProvider to be wired by NewRegistry")
	}
	leaseAreas := reg.Lease.AreasProvider()
	if len(leaseAreas) != 2 {
		t.Fatalf("Lease.AreasProvider() = %+v, want 2 areas", leaseAreas)
	}
}
