package stopgate_test

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/stopgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestStopgateResolvesConfiguredProfilePath(t *testing.T) {
	useBuiltDCVerify(t)

	root := repoWithWorkingTreeChange(t, "src/handler.go",
		"package src\nfunc handler() int {\n\treturn 42\n}\n")
	dcDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dcDir, 0o755); err != nil {
		t.Fatal(err)
	}
	cfgYAML := "verification:\n  diff_coverage:\n    enforce: true\n    profile_path: coverage.lcov\n"
	if err := os.WriteFile(filepath.Join(dcDir, "config.yaml"), []byte(cfgYAML), 0o600); err != nil {
		t.Fatal(err)
	}

	client := newStore(t)
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{
		ID:    "COV-STOPGATE",
		Title: "coverage stopgate",
		Scope: `{"planned_files":[{"path":"src/handler.go","allowed_change":"modify"}],"expected_tests":["true"]}`,
	})

	// Without coverage.lcov on disk, enforced stopgate.Run must degrade (never pass).
	missingOut := stopgate.Run(context.Background(), stopgate.Input{
		Root: root, Store: client, TaskID: "COV-STOPGATE", GateMode: "enforce",
	})
	if missingOut.Decision.Skipped {
		t.Fatalf("unexpected skip: %+v", missingOut.Decision)
	}
	if missingOut.MCP.Status != "degraded" || missingOut.MCP.Passed || missingOut.Decision.Allow {
		t.Fatalf("expected degraded non-passing outcome when configured profile is missing: mcp=%+v decision=%+v", missingOut.MCP, missingOut.Decision)
	}

	// Write fresh coverage.lcov covering added lines (2, 3, 4) and ignore it in .gitignore so it's not an orphan file.
	if err := os.WriteFile(filepath.Join(root, ".gitignore"), []byte("coverage.lcov\n.gitignore\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	lcov := "SF:src/handler.go\nDA:1,1\nDA:2,1\nDA:3,1\nDA:4,1\nend_of_record\n"
	if err := os.WriteFile(filepath.Join(root, "coverage.lcov"), []byte(lcov), 0o600); err != nil {
		t.Fatal(err)
	}

	// stopgate.Run with empty CoveragePath (as MCP devcouncil_verify_task calls it)
	// must automatically resolve coverage.lcov and verify cleanly.
	out := stopgate.Run(context.Background(), stopgate.Input{
		Root: root, Store: client, TaskID: "COV-STOPGATE", GateMode: "enforce",
	})
	if out.Decision.Skipped {
		t.Fatalf("unexpected skip: %+v", out.Decision)
	}
	if !out.MCP.CoverageMeasured {
		t.Fatalf("expected CoverageMeasured=true from configured profile_path, skippedReason=%q", out.MCP.CoverageSkippedReason)
	}
	if out.MCP.Status != "verified" || !out.MCP.Passed || !out.Decision.Allow {
		t.Fatalf("expected verified pass with configured profile_path: mcp=%+v decision=%+v gaps=%+v", out.MCP, out.Decision, out.Gaps)
	}
}
