package stopgate_test

import (
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/stopgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestSkippedNeverAllows(t *testing.T) {
	r := stopgate.Evaluate(context.Background(), stopgate.Input{
		SkipVerify: true, SkipReason: "no lease", TaskID: "T1",
	})
	if r.Allow {
		t.Fatal("skipped stop gate must not allow")
	}
	if !r.Skipped || r.SkipReason == "" {
		t.Fatalf("expected skip reason, got %+v", r)
	}
}

func TestMissingStoreNeverAllows(t *testing.T) {
	r := stopgate.Evaluate(context.Background(), stopgate.Input{TaskID: "T1"})
	if r.Allow {
		t.Fatal("missing store must not allow")
	}
	if !r.Skipped {
		t.Fatal("missing store must be skipped, not a silent pass")
	}
}

func TestRunSkipDoesNotInventMCPPass(t *testing.T) {
	out := stopgate.Run(context.Background(), stopgate.Input{
		SkipVerify: true, SkipReason: "no lease", TaskID: "T1",
	})
	if out.Decision.Allow {
		t.Fatal("skipped stop gate must not allow")
	}
	if out.MCP.OK || out.MCP.Passed {
		t.Fatalf("skipped run invented a pass: %+v", out.MCP)
	}
	if out.MCP.Status != "" {
		t.Fatalf("skipped run invented a status: %q", out.MCP.Status)
	}
}

func TestStopGateRunPropagatesDevMapStructuralDiagnostics(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell fake helpers")
	}
	root := t.TempDir()
	runGit := func(args ...string) {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = root
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	runGit("init", "-b", "main")
	if err := os.MkdirAll(filepath.Join(root, "pkg"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "pkg", "a.go"), []byte("package pkg\nfunc A() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "base")
	if err := os.WriteFile(filepath.Join(root, "pkg", "a.go"), []byte("package pkg\nfunc A() {}\nfunc DeadFn() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	binDir := t.TempDir()
	sc := store.New(testsupport.DCStore(t), filepath.Join(binDir, "state.sqlite"))
	t.Cleanup(sc.Close)
	if _, err := sc.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	scope, err := json.Marshal(map[string]any{
		"planned_files":  []map[string]string{{"path": "pkg/a.go", "allowed_change": string(dc.ChangeModify)}},
		"expected_tests": []string{"true"},
	})
	if err != nil {
		t.Fatal(err)
	}
	testsupport.SeedTask(t, sc.DB, testsupport.TaskSeed{
		ID:    "T-STOP-DIAG",
		Title: "Stop gate structural diagnostics",
		Scope: string(scope),
	})

	devmapBin := filepath.Join(binDir, "devmap")
	diagJSON := `{"schema_version":1,"generation_id":4,"resolution":"Resolved","dead":{"items":[{"name":"DeadFn","file_path":"pkg/a.go","confidence":0.95}],"shown":1,"hidden":0,"total":1,"truncated":false,"tokens_used":10,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":["pkg/a.go"],"total":1},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}`
	devmapScript := `#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    status) echo '{"db_path":"/tmp/codeintel.db","generation_id":4,"node_count":10,"edge_count":5,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"host_contract_version":3,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true}}'; exit 0 ;;
    affected) echo '{"targets":["pkg/a.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}'; exit 0 ;;
    diagnostics) printf '%s\n' '` + diagJSON + `'; exit 0 ;;
  esac
done
echo '{}'
`
	if err := os.WriteFile(devmapBin, []byte(devmapScript), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("MANVI_MAP_BINARY", devmapBin)
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")

	out := stopgate.Run(context.Background(), stopgate.Input{
		Root:     root,
		Store:    sc,
		TaskID:   "T-STOP-DIAG",
		GateMode: "enforce",
	})
	if out.Decision.Allow || out.Decision.StopDecision != "CONTINUE" {
		t.Fatalf("expected stopgate to block on structural gaps, got decision=%+v", out.Decision)
	}
	if out.MCP.Structural == nil || !out.MCP.Structural.Available || out.MCP.Structural.DeadSymbols != 1 || out.MCP.Structural.UnwiredFiles != 1 {
		t.Fatalf("expected MCP.Structural counts populated, got %+v", out.MCP.Structural)
	}
}
