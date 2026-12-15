package devmap

import (
	"context"
	"os"
	"path/filepath"
	"runtime"
	"testing"
)

func writeFakeArchDevMap(t *testing.T, script string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell fake devmap helper")
	}
	bin := filepath.Join(t.TempDir(), "devmap")
	if err := os.WriteFile(bin, []byte("#!/bin/sh\n"+script+"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

func TestClientArchitectureAndArchCheckCLI(t *testing.T) {
	root := t.TempDir()
	bin := writeFakeArchDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      cat <<'JSON'
{"db_path":"/tmp/devmap.sqlite","generation_id":7,"node_count":20,"edge_count":8,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":1,"expected_schema_version":1,"host_contract_version":2,"reader_ready":true,"query_ready":true,"capabilities":{"architecture":true,"arch_check":true}}
JSON
      exit 0
      ;;
    architecture)
      cat <<'JSON'
{"generation_id":7,"layers":[{"layer":"api","rank":2,"subsystem_count":1,"file_count":3},{"layer":"data","rank":4,"subsystem_count":1,"file_count":2}],"subsystems":[{"subsystem_id":"backend/api","name":"backend/api","layer":"api","depth":1,"summary":"api","cohesion_score":0.9,"file_count":3,"symbol_count":10,"entry_points":["backend/api/main.go"],"outbound_edges":1,"inbound_edges":0},{"subsystem_id":"backend/store","name":"backend/store","layer":"data","depth":1,"summary":"store","cohesion_score":0.95,"file_count":2,"symbol_count":6,"entry_points":[],"outbound_edges":0,"inbound_edges":1}],"edges":[{"source_subsystem":"backend/api","target_subsystem":"backend/store","edge_count":2,"sample_edges":["backend/api/main.go -> backend/store/db.go"]}],"shown":2,"hidden":0,"total":2,"truncated":false,"total_layers":2,"edges_shown":1,"edges_hidden":0,"edges_total":1,"edges_truncated":false,"resolution":"Available","subsystem_manifest":{"schema_version":1,"generation_id":7,"subsystems":[{"subsystem_id":"backend/api","layer":"api"},{"subsystem_id":"backend/store","layer":"data"}]}}
JSON
      exit 0
      ;;
    arch-check)
      cat <<'JSON'
{"available":true,"generation_id":7,"min_confidence":0.9,"config_path":".devcouncil/boundaries.toml","subsystems_analyzed":2,"cross_subsystem_edges_total":1,"cross_subsystem_pairs":1,"subsystem_cycles":[],"subsystem_cycles_total":0,"boundary_violations":[{"rule_from":"backend/store","rule_to":"backend/api","action":"deny","reason":"data must not depend on api","edge":{"source_subsystem":"backend/store","target_subsystem":"backend/api","source_file":"backend/store/db.go","target_file":"backend/api/main.go","source_symbol":"Query","target_symbol":"Handle","edge_kind":"calls","confidence_millis":1000}}],"boundary_violations_total":1,"budget_exceeded":false,"passed":false}
JSON
      exit 0
      ;;
  esac
done
echo '{}'
`)

	client := New(bin, root)

	arch, err := client.Architecture(context.Background(), ArchitectureOptions{Budget: 5000})
	if err != nil {
		t.Fatalf("Architecture: %v", err)
	}
	if !arch.Available() || arch.GenerationID != 7 || len(arch.Subsystems) != 2 {
		t.Fatalf("unexpected ArchitectureReport: %+v", arch)
	}
	if arch.SubsystemManifest == nil || len(arch.SubsystemManifest.Subsystems) != 2 {
		t.Fatalf("missing SubsystemManifest: %+v", arch.SubsystemManifest)
	}
	rawManifest, digestHex, err := arch.SubsystemManifest.CanonicalJSON()
	if err != nil || len(rawManifest) == 0 || len(digestHex) != 64 {
		t.Fatalf("CanonicalJSON = (%d bytes, %q, %v)", len(rawManifest), digestHex, err)
	}

	ac, err := client.ArchCheck(context.Background(), ArchCheckOptions{})
	if err != nil {
		t.Fatalf("ArchCheck: %v", err)
	}
	if !ac.Available || ac.Passed || ac.BoundaryViolationsTotal != 1 || len(ac.BoundaryViolations) != 1 {
		t.Fatalf("unexpected ArchCheckReport: %+v", ac)
	}
	if ac.BoundaryViolations[0].Edge.SourceSubsystem != "backend/store" || ac.BoundaryViolations[0].Edge.TargetSubsystem != "backend/api" {
		t.Fatalf("unexpected violation edge: %+v", ac.BoundaryViolations[0])
	}

	// Advanced() also routes QueryArchitecture and QueryArchCheck cleanly.
	advArch, err := client.Advanced(context.Background(), AdvancedQuery{Kind: QueryArchitecture, Budget: 2000})
	if err != nil || len(advArch.Data) == 0 {
		t.Fatalf("Advanced(QueryArchitecture) = (%+v, %v)", advArch, err)
	}
	advCheck, err := client.Advanced(context.Background(), AdvancedQuery{Kind: QueryArchCheck})
	if err != nil || len(advCheck.Data) == 0 {
		t.Fatalf("Advanced(QueryArchCheck) = (%+v, %v)", advCheck, err)
	}
}

func TestWarmMCPToolMapsArchitectureAndArchCheck(t *testing.T) {
	c := New("/bin/devmap", "/tmp/repo")

	tool, args, ok := c.mapWarmToolArgs(context.Background(), nil, []string{"architecture", "--budget", "4000", "--subsystem", "rust/devmap-query", "--layer", "service", "--depth", "1"})
	if !ok || tool != "devmap_architecture" {
		t.Fatalf("mapWarmToolArgs(architecture) = (%q, %+v, %v)", tool, args, ok)
	}
	if args["budget"] != 4000 || args["subsystem"] != "rust/devmap-query" || args["layer"] != "service" || args["depth"] != 1 {
		t.Fatalf("unexpected architecture toolArgs: %+v", args)
	}

	tool, args, ok = c.mapWarmToolArgs(context.Background(), nil, []string{"arch-check", "--config", ".devcouncil/boundaries.toml", "--min-confidence", "0.9", "--since", "3"})
	if !ok || tool != "devmap_arch_check" {
		t.Fatalf("mapWarmToolArgs(arch-check) = (%q, %+v, %v)", tool, args, ok)
	}
	if args["config"] != ".devcouncil/boundaries.toml" || args["since"] != 3 {
		t.Fatalf("unexpected arch-check toolArgs: %+v", args)
	}
}
