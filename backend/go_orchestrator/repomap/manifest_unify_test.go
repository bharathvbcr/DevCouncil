package repomap

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

func TestFromArchitectureResolvesSubsystemsLayersAndAdjacency(t *testing.T) {
	report := &devmap.ArchitectureReport{
		GenerationID: 7,
		Subsystems: []devmap.ArchitectureSubsystem{
			{SubsystemID: "backend/verify", Layer: "verification", FileCount: 4},
			{SubsystemID: "backend/policy", Layer: "policy", FileCount: 3},
			{SubsystemID: "backend/storage", Layer: "storage", FileCount: 2},
		},
		Edges: []devmap.ArchitectureEdge{
			{SourceSubsystem: "backend/verify", TargetSubsystem: "backend/policy", EdgeCount: 5},
			{SourceSubsystem: "backend/verify", TargetSubsystem: "backend/storage", EdgeCount: 2},
		},
		SubsystemManifest: &devmap.SubsystemManifest{
			SchemaVersion: 1,
			GenerationID:  7,
			Subsystems: []devmap.SubsystemManifestEntry{
				{SubsystemID: "backend/policy", Layer: "policy"},
				{SubsystemID: "backend/storage", Layer: "storage"},
				{SubsystemID: "backend/verify", Layer: "verification"},
			},
		},
	}

	m, err := FromArchitecture(report)
	if err != nil {
		t.Fatalf("FromArchitecture failed: %v", err)
	}

	// Authoritative subsystem hierarchy resolves nested files to their declared
	// subsystem boundary.
	areaA, layerA, ok := m.SubsystemForPath("backend/verify/sub/a.go")
	if !ok || areaA != "backend/verify" || layerA != "verification" {
		t.Fatalf("SubsystemForPath(a.go) = (%q, %q, %v), want (backend/verify, verification, true)", areaA, layerA, ok)
	}
	// Newly created file under a declared subsystem resolves to that subsystem.
	areaNew, ok := m.AreaForPath("backend/verify/sub/brand_new.go")
	if !ok || areaNew != "backend/verify" {
		t.Fatalf("AreaForPath(brand_new.go) = (%q, %v), want (backend/verify, true)", areaNew, ok)
	}
	// Unknown area does not fabricate a heuristic layer.
	if got := m.LayerForArea("unknown/area"); got != "" {
		t.Fatalf("LayerForArea(unknown/area) = %q, want empty", got)
	}

	// Symmetric adjacency from architecture edges.
	if !m.AreNeighbors("backend/verify", "backend/policy") {
		t.Fatalf("expected backend/verify and backend/policy to be neighbors")
	}
	if !m.AreNeighbors("backend/verify", "backend/storage") {
		t.Fatalf("expected backend/verify and backend/storage to be neighbors")
	}

	// Areas() exposes all areas with their authoritative layers and file counts.
	areas := m.Areas()
	if len(areas) != 3 {
		t.Fatalf("Areas() = %+v, want 3 areas", areas)
	}
	byName := map[string]AreaSummary{}
	for _, a := range areas {
		byName[a.Name] = a
	}
	if byName["backend/verify"].Layer != "verification" || byName["backend/verify"].Files != 4 {
		t.Fatalf("unexpected backend/verify summary: %+v", byName["backend/verify"])
	}
	if byName["backend/policy"].Layer != "policy" || byName["backend/policy"].Files != 3 {
		t.Fatalf("unexpected backend/policy summary: %+v", byName["backend/policy"])
	}
	if byName["backend/storage"].Layer != "storage" || byName["backend/storage"].Files != 2 {
		t.Fatalf("unexpected backend/storage summary: %+v", byName["backend/storage"])
	}
}

func TestLoadFromClientQueriesLiveArchitectureAndFailsClosedWhenUnavailable(t *testing.T) {
	dir := t.TempDir()
	fakeBin := filepath.Join(dir, "devmap")
	script := `#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "architecture" ]; then
    cat <<'EOF'
{
  "generation_id": 7,
  "subsystems": [
    {"subsystem_id": "backend/verify", "layer": "verification", "file_count": 2},
    {"subsystem_id": "backend/policy", "layer": "policy", "file_count": 1}
  ],
  "edges": [
    {"source_subsystem": "backend/verify", "target_subsystem": "backend/policy", "edge_count": 3}
  ]
}
EOF
    exit 0
  fi
done
exit 1
`
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	dm := devmap.New(fakeBin, dir)
	m, err := LoadFromClient(context.Background(), dm)
	if err != nil {
		t.Fatalf("LoadFromClient failed: %v", err)
	}
	if area, layer, ok := m.SubsystemForPath("backend/verify/check.go"); !ok || area != "backend/verify" || layer != "verification" {
		t.Fatalf("SubsystemForPath = (%q, %q, %v)", area, layer, ok)
	}
	if _, err := LoadFromClient(context.Background(), nil); err == nil {
		t.Fatal("expected error when devmap client is nil")
	}
}
