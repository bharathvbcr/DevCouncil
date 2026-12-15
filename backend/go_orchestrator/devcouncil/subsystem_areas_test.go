package devcouncil

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/gate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func TestRegistrySubsystemAreasUsesLiveDevMapArchitecture(t *testing.T) {
	root := t.TempDir()
	fakeBin := filepath.Join(root, "devmap")
	script := `#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "architecture" ]; then
    cat <<'EOF'
{
  "generation_id": 7,
  "subsystems": [
    {"subsystem_id": "backend/verify", "layer": "verification", "file_count": 1},
    {"subsystem_id": "backend/policy", "layer": "policy", "file_count": 1}
  ],
  "edges": [
    {"source_subsystem": "backend/verify", "target_subsystem": "backend/policy", "edge_count": 1}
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
	t.Setenv("MANVI_MAP_BINARY", fakeBin)
	t.Setenv("DEVMAP_BIN", "")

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
