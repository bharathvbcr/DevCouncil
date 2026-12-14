package stopgate_test

import (
	"context"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/stopgate"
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

func TestRunEmitsBlockingRemoteCollisionAndDegradedGapsInEnforceMode(t *testing.T) {
	useBuiltDCVerify(t)
	root := repoWithWorkingTreeChange(t, "src/handler.go", "// placeholder\nconst answer = 42\n")
	client := newStore(t)
	plantTask(t, client, "RC-STOP", "src/handler.go")

	// 1. Unwaived remote collision blocks stopgate in enforce mode.
	outCollision := stopgate.Run(context.Background(), stopgate.Input{
		Root: root, Store: client, TaskID: "RC-STOP", GateMode: "enforce",
		RemoteCollisionCheck: func(_ context.Context) (*stopgate.RemoteCollisionResult, error) {
			return &stopgate.RemoteCollisionResult{
				BlockingCollisions: []stopgate.RemoteCollisionFinding{
					{Path: "src/handler.go", CollisionKind: "shared_symbol", TeammateHandle: "bob"},
				},
			}, nil
		},
	})
	if outCollision.Decision.Allow || outCollision.MCP.Passed {
		t.Fatalf("unwaived remote collision must block stopgate: %+v", outCollision)
	}
	foundCol := false
	for _, g := range outCollision.MCP.BlockingGaps {
		if g.GapType == "remote_symbol_collision" && g.Blocking {
			foundCol = true
		}
	}
	if !foundCol {
		t.Fatalf("expected blocking remote_symbol_collision gap, got %+v", outCollision.MCP.BlockingGaps)
	}

	// 2. Degraded checker blocks stopgate in enforce mode.
	outDegraded := stopgate.Run(context.Background(), stopgate.Input{
		Root: root, Store: client, TaskID: "RC-STOP", GateMode: "enforce",
		RemoteCollisionCheck: func(_ context.Context) (*stopgate.RemoteCollisionResult, error) {
			return &stopgate.RemoteCollisionResult{
				DegradedCode:   "remote_collision_checker_unavailable",
				DegradedReason: "waylode-mcp binary not found",
			}, nil
		},
	})
	if outDegraded.Decision.Allow || outDegraded.MCP.Passed {
		t.Fatalf("degraded remote collision checker must block stopgate: %+v", outDegraded)
	}
	foundDeg := false
	for _, g := range outDegraded.MCP.BlockingGaps {
		if g.GapType == "remote_collision_degraded" && g.Blocking {
			foundDeg = true
		}
	}
	if !foundDeg {
		t.Fatalf("expected blocking remote_collision_degraded gap, got %+v", outDegraded.MCP.BlockingGaps)
	}
}
