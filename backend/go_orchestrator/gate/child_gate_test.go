package gate

import (
	"fmt"
	"strings"
	"sync"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
)

func TestNewChildPropagatesDenialAndMakesParentNonStrict(t *testing.T) {
	parent := newGate(t, nil)
	task := testTask()

	// Parent itself only performs a clean planned write.
	if d, err := parent.EvaluateWrite("src/calc.go", task, dc.OpWrite); err != nil || !d.Clean() {
		t.Fatalf("parent clean write: d=%+v err=%v", d, err)
	}
	if !parent.Report().Strict() {
		t.Fatal("parent should be strict before child denial")
	}

	wtRoot := t.TempDir()
	child := parent.NewChild(wtRoot, "worker-alpha")
	if child == nil {
		t.Fatal("NewChild returned nil")
	}
	if child.Root != wtRoot {
		t.Fatalf("child.Root = %q, want %q", child.Root, wtRoot)
	}

	// Child attempts a hard-denied secret write.
	d, err := child.EvaluateWrite(".env", task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if !d.Blocked() {
		t.Fatalf("expected child .env write to be blocked, got %+v", d)
	}

	rep := parent.Report()
	if rep.Strict() {
		t.Fatal("parent.Report().Strict() must be false after a child denial")
	}
	if rep.Total != 2 || rep.Clean != 1 || rep.Denied != 1 {
		t.Fatalf("parent aggregate counts = total:%d clean:%d denied:%d, want 2/1/1", rep.Total, rep.Clean, rep.Denied)
	}
	if len(rep.Children) != 1 {
		t.Fatalf("parent.Report().Children = %+v, want 1 child entry", rep.Children)
	}
	cr := rep.Children[0]
	if cr.Label != "worker-alpha" || cr.Root != wtRoot {
		t.Fatalf("child attribution = (%q, %q), want (%q, %q)", cr.Label, cr.Root, "worker-alpha", wtRoot)
	}
	if cr.Total != 1 || cr.Denied != 1 || len(cr.DenialLines) != 1 {
		t.Fatalf("child report = %+v, want 1 denial", cr)
	}
	if !strings.Contains(cr.DenialLines[0], ".env") {
		t.Fatalf("child denial line = %q, want mention of .env", cr.DenialLines[0])
	}

	// Child's own Report reflects only the child's decision.
	childRep := child.Report()
	if childRep.Total != 1 || childRep.Denied != 1 || len(childRep.Children) != 0 {
		t.Fatalf("child.Report() = %+v, want total=1 denied=1 children=0", childRep)
	}
}

func TestNewChildPropagatesOverrideGrantWithAttribution(t *testing.T) {
	parent := newGate(t, nil)
	task := testTask()
	wtRoot := t.TempDir()
	child := parent.NewChild(wtRoot, "worker-grant")

	first, err := child.EvaluateWrite("internal/other.go", task, dc.OpWrite)
	if err != nil || !first.Blocked() {
		t.Fatalf("first child write: d=%+v err=%v", first, err)
	}
	if _, err := child.RequestOverride(first,
		grants.Grantor{Authority: grants.Human, ID: "operator"},
		"worktree helper", ""); err != nil {
		t.Fatalf("RequestOverride: %v", err)
	}
	second, err := child.EvaluateWrite("internal/other.go", task, dc.OpWrite)
	if err != nil || second.Blocked() || second.GrantID == "" {
		t.Fatalf("second child write should be granted: d=%+v err=%v", second, err)
	}

	rep := parent.Report()
	if rep.Strict() {
		t.Fatal("parent.Report().Strict() must be false after a child override")
	}
	if rep.Granted != 1 || rep.Denied != 1 {
		t.Fatalf("parent report granted=%d denied=%d, want 1/1", rep.Granted, rep.Denied)
	}
	if len(rep.GrantLines) != 1 {
		t.Fatalf("parent GrantLines = %v, want 1", rep.GrantLines)
	}
	if len(rep.IssuedGrantLines) != 0 {
		t.Fatalf("parent IssuedGrantLines = %v, want 0 (grant was used by child)", rep.IssuedGrantLines)
	}
	if len(rep.Children) != 1 {
		t.Fatalf("parent Children = %+v, want 1", rep.Children)
	}
	cr := rep.Children[0]
	if cr.Label != "worker-grant" || cr.Root != wtRoot || cr.Granted != 1 || len(cr.GrantLines) != 1 {
		t.Fatalf("child report = %+v, want label=worker-grant granted=1 with grant line", cr)
	}
}

func TestNewChildConcurrentEightWayFanoutAttribution(t *testing.T) {
	parent := newGate(t, nil)
	task := testTask()

	const workers = 8
	roots := make([]string, workers)
	for i := range workers {
		roots[i] = t.TempDir()
	}

	var wg sync.WaitGroup
	for i := range workers {
		wg.Add(1)
		go func(idx int) {
			defer wg.Done()
			label := fmt.Sprintf("worker-%d", idx)
			child := parent.NewChild(roots[idx], label)
			if _, err := child.EvaluateWrite("src/calc.go", task, dc.OpWrite); err != nil {
				t.Errorf("%s clean write: %v", label, err)
			}
			if idx == 3 {
				if _, err := child.EvaluateWrite(".env", task, dc.OpWrite); err != nil {
					t.Errorf("%s denied write: %v", label, err)
				}
			}
		}(i)
	}
	wg.Wait()

	rep := parent.Report()
	if rep.Strict() {
		t.Fatal("parent.Report().Strict() must be false when worker-3 had a denial")
	}
	if rep.Total != workers+1 || rep.Clean != workers || rep.Denied != 1 {
		t.Fatalf("parent counts = total:%d clean:%d denied:%d, want %d/%d/1",
			rep.Total, rep.Clean, rep.Denied, workers+1, workers)
	}
	if len(rep.Children) != workers {
		t.Fatalf("len(rep.Children) = %d, want %d", len(rep.Children), workers)
	}
	for i, cr := range rep.Children {
		wantLabel := fmt.Sprintf("worker-%d", i)
		if cr.Label != wantLabel || cr.Root != roots[i] {
			t.Errorf("child[%d] = (%q, %q), want (%q, %q)", i, cr.Label, cr.Root, wantLabel, roots[i])
		}
		if i == 3 {
			if cr.Denied != 1 || cr.Clean != 1 || len(cr.DenialLines) != 1 {
				t.Errorf("worker-3 report = %+v, want clean=1 denied=1", cr)
			}
		} else if cr.Denied != 0 || cr.Clean != 1 {
			t.Errorf("%s report = %+v, want clean=1 denied=0", wantLabel, cr)
		}
	}
}
