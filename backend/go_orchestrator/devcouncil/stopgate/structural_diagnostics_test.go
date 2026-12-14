package stopgate

import (
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestStopGateRunEmitsStructuralDiagnosticsPrimaryAndFallback(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	for _, tc := range []struct {
		name     string
		fallback bool
	}{
		{name: "primary", fallback: false},
		{name: "fallback", fallback: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv(verify.AllowNoRigorEnv, "1")
			git := testsupport.Tool(t, "git")
			root := t.TempDir()
			runGit := func(args ...string) {
				t.Helper()
				cmd := exec.Command(git, args...)
				cmd.Dir = root
				cmd.Env = append(os.Environ(),
					"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@e.invalid",
					"GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@e.invalid",
				)
				if out, err := cmd.CombinedOutput(); err != nil {
					t.Fatalf("git %v: %v %s", args, err, out)
				}
			}
			runGit("init", "-q", root)
			if err := os.MkdirAll(filepath.Join(root, "pkg"), 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(root, "pkg", "a.go"), []byte("package pkg\nfunc A() {}\n"), 0o600); err != nil {
				t.Fatal(err)
			}
			runGit("add", ".")
			runGit("commit", "-qm", "base")
			if err := os.WriteFile(filepath.Join(root, "pkg", "a.go"), []byte("package pkg\nfunc A() {}\nfunc OrphanFn() {}\n"), 0o600); err != nil {
				t.Fatal(err)
			}
			if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
				t.Fatal(err)
			}
			dbPath := filepath.Join(root, ".devcouncil", "state.sqlite")
			client := store.New(testsupport.DCStore(t), dbPath)
			t.Cleanup(client.Close)
			if _, err := client.ActiveLeases(context.Background()); err != nil {
				t.Fatal(err)
			}
			scope, err := json.Marshal(map[string]any{
				"planned_files":  []map[string]string{{"path": "pkg/a.go", "allowed_change": "modify"}},
				"expected_tests": []string{"true"},
			})
			if err != nil {
				t.Fatal(err)
			}
			testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{ID: "T-SG", Title: "stopgate structural", Scope: string(scope)})

			diagArm := `  diagnostics)
    printf '%s\n' '{"schema_version":1,"generation_id":4,"resolution":"Resolved","scoped_paths":["pkg/a.go"],"dead":{"items":[{"name":"OrphanFn","file_path":"pkg/a.go","confidence":0.95}],"shown":1,"hidden":0,"total":1,"truncated":false,"tokens_used":10,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":1,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}'
    exit 0
    ;;
`
			if tc.fallback {
				diagArm = `  diagnostics)
    echo "error: unrecognized subcommand 'diagnostics'" >&2
    exit 2
    ;;
`
			}
			bin := filepath.Join(t.TempDir(), "devmap")
			script := `#!/bin/sh
if [ "$1" = "--root" ]; then shift 2; fi
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  mcp)
    echo "error: unrecognized subcommand 'mcp'" >&2
    exit 2
    ;;
  status)
    printf '%s\n' '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":4,"node_count":10,"edge_count":5,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"reader_ready":true,"query_ready":true}'
    exit 0
    ;;
  affected)
    printf '%s\n' '{"items":[{"file_path":"pkg/a.go","symbol_name":"A"}],"hidden":0}'
    exit 0
    ;;
  neighbors)
    printf '%s\n' '{"neighbors":[]}'
    exit 0
    ;;
` + diagArm + `  dead)
    printf '%s\n' '{"items":[{"name":"OrphanFn","file_path":"pkg/a.go","confidence":0.95}],"hidden":0,"dead_clusters":[]}'
    exit 0
    ;;
  clones)
    printf '%s\n' '{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"resolution":"Resolved"},"signed_symbols":1,"unsigned_symbols":0}'
    exit 0
    ;;
  manifest)
    out=""
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "--graph-output" ]; then out="$arg"; fi
      prev="$arg"
    done
    if [ -n "$out" ]; then
      mkdir -p "$(dirname "$out")"
      printf '%s\n' '{"generation_id":4,"unwired_candidates":[],"unreachable_files":[],"graph_intel":{"god_nodes":[],"circular_imports":[],"hotspots":[]}}' > "$out"
    fi
    printf '%s\n' '{"generation_id":4}'
    exit 0
    ;;
  *)
    echo "unexpected devmap args: $*" >&2
    exit 1
    ;;
esac
`
			if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
				t.Fatal(err)
			}
			t.Setenv("MANVI_MAP_BINARY", bin)

			outcome := Run(context.Background(), Input{
				Root:     root,
				Store:    client,
				TaskID:   "T-SG",
				GateMode: "enforce",
			})
			if outcome.Decision.Allow {
				t.Fatalf("expected stopgate to block on dead_symbol gap, got %+v", outcome.Decision)
			}
			if outcome.MCP.Structural == nil || !outcome.MCP.Structural.Available || outcome.MCP.Structural.DeadSymbols != 1 {
				t.Fatalf("expected Structural summary in stopgate MCP outcome, got %+v", outcome.MCP.Structural)
			}
			if outcome.MCP.Structural.FallbackUsed != tc.fallback {
				t.Fatalf("FallbackUsed = %v, want %v", outcome.MCP.Structural.FallbackUsed, tc.fallback)
			}
		})
	}
}
