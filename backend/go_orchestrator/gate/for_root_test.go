package gate

import (
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestForRootNilReceiverReturnsNil(t *testing.T) {
	var g *Gate
	if got := g.ForRoot(t.TempDir()); got != nil {
		t.Fatalf("(*Gate)(nil).ForRoot = %v, want nil", got)
	}
}

func TestForRootSharesAuditSinkForDenialAndGrant(t *testing.T) {
	parent := newGate(t, nil)
	wtRoot := t.TempDir()
	child := parent.ForRoot(wtRoot)
	if child.Root != wtRoot {
		t.Fatalf("child.Root = %q, want %q", child.Root, wtRoot)
	}
	if parent.Root == wtRoot {
		t.Fatalf("parent.Root was unexpectedly mutated to %q", wtRoot)
	}

	task := testTask()
	// Child clean write inside its own worktree root.
	cleanPath := filepath.Join(wtRoot, "src", "calc.go")
	d, err := child.EvaluateWrite(cleanPath, task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if !d.Clean() {
		t.Fatalf("expected clean allow for worktree path, got %+v", d)
	}
	if rep := parent.Report(); rep.Total != 1 || rep.Clean != 1 || !rep.Strict() {
		t.Fatalf("after clean child write, parent.Report() = %+v, want total=1 clean=1 strict=true", rep)
	}

	// Child denial on a forbidden path must immediately surface on parent.Report().
	denied, err := child.EvaluateWrite("src/legacy/old.go", task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if !denied.Blocked() {
		t.Fatalf("expected forbidden write to be blocked, got %+v", denied)
	}
	rep := parent.Report()
	if rep.Denied != 1 || rep.Total != 2 {
		t.Fatalf("after child denial, parent.Report() = %+v, want total=2 denied=1", rep)
	}
	if rep.Strict() {
		t.Fatalf("parent.Report().Strict() = true after child denial, want false")
	}

	// Child path outside wtRoot (pointing into parent.Root) must be denied.
	outsidePath := filepath.Join(parent.Root, "src", "calc.go")
	outside, err := child.EvaluateWrite(outsidePath, task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if !outside.Blocked() {
		t.Fatalf("expected parent-root path to be blocked by child gate, got %+v", outside)
	}
	if rep := parent.Report(); rep.Denied != 2 || rep.Strict() {
		t.Fatalf("after outside-root denial, parent.Report() = %+v, want denied=2 strict=false", rep)
	}

	// Issue a grant for an unplanned path and verify child usage increments parent Granted.
	unplanned, err := child.EvaluateWrite("internal/other.go", task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if !unplanned.Blocked() {
		t.Fatalf("expected unplanned write to be blocked before grant, got %+v", unplanned)
	}
	if _, err := child.RequestOverride(unplanned, grants.Grantor{Authority: grants.Human, ID: "op"}, "needed for test", task.ID); err != nil {
		t.Fatalf("RequestOverride: %v", err)
	}
	granted, err := child.EvaluateWrite("internal/other.go", task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if granted.Blocked() || granted.GrantID == "" {
		t.Fatalf("expected write to be cleared by grant, got %+v", granted)
	}
	rep = parent.Report()
	if rep.Granted != 1 || len(rep.GrantLines) != 1 || rep.Strict() {
		t.Fatalf("after child grant, parent.Report() = %+v, want granted=1 grant_lines=1 strict=false", rep)
	}
	if len(parent.Decisions()) != rep.Total {
		t.Fatalf("len(parent.Decisions()) = %d, want %d", len(parent.Decisions()), rep.Total)
	}
}

func TestForRootSharesDemotedWidenedAndDegradedCounters(t *testing.T) {
	parent := newGate(t, map[string]string{
		flags.HarnessPosture: flags.PostureDev,
	})
	child := parent.ForRoot(t.TempDir())

	// Soft denial demoted in dev posture.
	d, err := child.EvaluateWrite("internal/other.go", testTask(), dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if d.Demoted == "" {
		t.Fatalf("expected demoted decision in dev posture, got %+v", d)
	}

	// Record a widened and a degraded decision through the child gate.
	beforeDegraded := parent.Report().Degraded
	child.record(policy.Decision{Action: policy.Allow, Widened: "widened-scope"})
	child.record(policy.Decision{Action: policy.Allow, Degraded: []string{"no-repomap"}})

	rep := parent.Report()
	if rep.Demoted != 1 || rep.Widened != 1 || rep.Degraded != beforeDegraded+1 {
		t.Fatalf("parent.Report() = %+v, want demoted=1 widened=1 degraded=%d", rep, beforeDegraded+1)
	}
	if rep.Strict() {
		t.Fatalf("parent.Report().Strict() = true, want false")
	}
}

func TestForRootConcurrent8WayFanOutIsRaceFree(t *testing.T) {
	parent := newGate(t, nil)
	const workers = 8
	const perWorker = 25

	roots := make([]string, workers)
	for i := range roots {
		roots[i] = t.TempDir()
		if err := os.MkdirAll(filepath.Join(roots[i], "src"), 0o750); err != nil {
			t.Fatal(err)
		}
	}

	task := testTask()
	var wg sync.WaitGroup
	errCh := make(chan error, workers*perWorker)

	for i := 0; i < workers; i++ {
		child := parent.ForRoot(roots[i])
		wg.Add(1)
		go func(idx int, g *Gate) {
			defer wg.Done()
			for j := 0; j < perWorker; j++ {
				path := "src/calc.go"
				if j%5 == 0 {
					path = "src/legacy/old.go"
				}
				if _, err := g.EvaluateWrite(path, task, dc.OpWrite); err != nil {
					errCh <- fmt.Errorf("worker %d step %d: %w", idx, j, err)
					return
				}
				// Interleave concurrent Report() reads from children and parent.
				_ = parent.Report()
				_ = g.Report()
			}
		}(i, child)
	}
	wg.Wait()
	close(errCh)
	for err := range errCh {
		t.Fatal(err)
	}

	rep := parent.Report()
	wantTotal := workers * perWorker
	wantDenied := workers * (perWorker / 5)
	wantClean := wantTotal - wantDenied
	if rep.Total != wantTotal || rep.Denied != wantDenied || rep.Clean != wantClean {
		t.Fatalf("concurrent parent.Report() = %+v, want total=%d denied=%d clean=%d",
			rep, wantTotal, wantDenied, wantClean)
	}
	if rep.Strict() {
		t.Fatal("parent.Report().Strict() = true after concurrent denials, want false")
	}
}
