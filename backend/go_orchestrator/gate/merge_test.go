package gate

import (
	"fmt"
	"sync"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func newChildGate(parent *Gate, root string) *Gate {
	return &Gate{
		Flags:                 parent.Flags,
		Ledger:                parent.Ledger,
		Root:                  root,
		Subsystems:            parent.Subsystems,
		GlobalAllowedCommands: append([]string(nil), parent.GlobalAllowedCommands...),
		Matcher:               parent.Matcher,
		OnIssue:               parent.OnIssue,
		OnChange:              parent.OnChange,
	}
}

func TestGateMergeFromFoldsTallyDecisionsAndGrants(t *testing.T) {
	parent := newGate(t, nil)
	task := testTask()

	// Parent records one clean decision.
	if _, err := parent.EvaluateWrite("src/calc.go", task, dc.OpWrite); err != nil {
		t.Fatal(err)
	}
	if !parent.Report().Strict() {
		t.Fatalf("parent report should start strict: %+v", parent.Report())
	}

	// Child gate shares parent's Flags and Ledger, rooted at its own worktree.
	child := newChildGate(parent, t.TempDir())

	// Child records a soft denial, gets an override, then succeeds with that grant.
	blocked, err := child.EvaluateWrite("internal/other.go", task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if !blocked.Blocked() {
		t.Fatalf("expected child write to be blocked, got %+v", blocked)
	}
	if _, err := child.RequestOverride(blocked,
		grants.Grantor{Authority: grants.Human, ID: "operator"}, "needed in worktree", ""); err != nil {
		t.Fatal(err)
	}
	cleared, err := child.EvaluateWrite("internal/other.go", task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	if cleared.GrantID == "" {
		t.Fatalf("expected grant to clear child write, got %+v", cleared)
	}

	// Before merge, parent has not seen child decisions.
	before := parent.Report()
	if before.Total != 1 || before.Denied != 0 || before.Granted != 0 {
		t.Fatalf("unexpected parent report before merge: %+v", before)
	}

	parent.MergeFrom(child)

	after := parent.Report()
	if after.Total != 3 || after.Clean != 1 || after.Denied != 1 || after.Granted != 1 {
		t.Fatalf("parent counts after merge = %+v, want total=3 clean=1 denied=1 granted=1", after)
	}
	if after.Strict() {
		t.Fatalf("parent.Report().Strict() = true after merging child denial/grant, want false")
	}
	if len(after.GrantLines) != 1 {
		t.Fatalf("parent GrantLines = %v, want 1 applied grant line", after.GrantLines)
	}
	if len(after.IssuedGrantLines) != 0 {
		t.Fatalf("parent IssuedGrantLines = %v, want empty because child applied the grant", after.IssuedGrantLines)
	}
	decisions := parent.Decisions()
	if len(decisions) != 3 {
		t.Fatalf("parent Decisions() len = %d, want 3", len(decisions))
	}
	if decisions[0].Target != "src/calc.go" || decisions[1].Target != "internal/other.go" || decisions[2].GrantID == "" {
		t.Fatalf("unexpected merged decision order: %+v", decisions)
	}
}

func TestGateMergeFromNilSelfAndEmptyAreNoOps(t *testing.T) {
	var nilGate *Gate
	parent := newGate(t, nil)
	emptyChild := newChildGate(parent, t.TempDir())

	if _, err := parent.EvaluateWrite("src/calc.go", testTask(), dc.OpWrite); err != nil {
		t.Fatal(err)
	}

	nilGate.MergeFrom(parent)
	parent.MergeFrom(nil)
	parent.MergeFrom(parent)
	parent.MergeFrom(emptyChild)

	rep := parent.Report()
	if rep.Total != 1 || rep.Clean != 1 || !rep.Strict() {
		t.Fatalf("no-op merges mutated parent report: %+v", rep)
	}
}

func TestGateMergeFromAllTallyCountersAndRingWrap(t *testing.T) {
	parent := newGate(t, nil)
	child := newChildGate(parent, t.TempDir())

	// Seed parent with 10 clean decisions.
	for i := 0; i < 10; i++ {
		parent.record(policy.Decision{Action: policy.Allow, Target: fmt.Sprintf("p-%d", i)})
	}

	// Seed child with > maxRecordedDecisions decisions spanning every tally bucket.
	child.record(policy.Decision{Action: policy.Deny, Rule: policy.RuleNoTask, Target: "c-denied"})
	child.record(policy.Decision{Action: policy.Allow, GrantID: "g-1", Target: "c-granted"})
	child.record(policy.Decision{Action: policy.Allow, Demoted: "policy.file_mode=advisory", Target: "c-demoted"})
	child.record(policy.Decision{Action: policy.Allow, Widened: "widened", Target: "c-widened"})
	child.record(policy.Decision{Action: policy.Allow, Degraded: []string{"no_subsystems"}, Target: "c-degraded"})
	const extraClean = maxRecordedDecisions + 5
	for i := 0; i < extraClean; i++ {
		child.record(policy.Decision{Action: policy.Allow, Target: fmt.Sprintf("c-clean-%d", i)})
	}

	parent.MergeFrom(child)

	rep := parent.Report()
	wantTotal := 10 + 5 + extraClean
	if rep.Total != wantTotal {
		t.Fatalf("Total = %d, want %d", rep.Total, wantTotal)
	}
	if rep.Clean != 10+extraClean || rep.Denied != 1 || rep.Granted != 1 || rep.Demoted != 1 || rep.Widened != 1 || rep.Degraded != 1 {
		t.Fatalf("unexpected tally breakdown: %+v", rep)
	}
	if rep.DecisionsSampled != maxRecordedDecisions {
		t.Fatalf("DecisionsSampled = %d, want %d", rep.DecisionsSampled, maxRecordedDecisions)
	}
	if rep.DecisionsDropped != wantTotal-maxRecordedDecisions {
		t.Fatalf("DecisionsDropped = %d, want %d", rep.DecisionsDropped, wantTotal-maxRecordedDecisions)
	}
	kept := parent.Decisions()
	if last := kept[len(kept)-1]; last.Target != fmt.Sprintf("c-clean-%d", extraClean-1) {
		t.Fatalf("newest decision = %+v, want c-clean-%d", last, extraClean-1)
	}
}

func TestGateMergeFromConcurrentFanOut(t *testing.T) {
	parent := newGate(t, nil)
	task := testTask()

	const workers = 8
	const perWorker = 25
	var wg sync.WaitGroup
	wg.Add(workers)
	for w := 0; w < workers; w++ {
		go func(id int) {
			defer wg.Done()
			child := newChildGate(parent, t.TempDir())
			for i := 0; i < perWorker; i++ {
				path := "src/calc.go"
				if i%5 == 0 {
					path = "src/legacy/old.go"
				}
				if _, err := child.EvaluateWrite(path, task, dc.OpWrite); err != nil {
					t.Errorf("worker %d write %d: %v", id, i, err)
					return
				}
			}
			parent.MergeFrom(child)
		}(w)
	}
	wg.Wait()

	rep := parent.Report()
	wantTotal := workers * perWorker
	wantDenied := workers * (perWorker / 5)
	if rep.Total != wantTotal || rep.Denied != wantDenied || rep.Clean != wantTotal-wantDenied {
		t.Fatalf("concurrent merge report = %+v, want total=%d denied=%d clean=%d",
			rep, wantTotal, wantDenied, wantTotal-wantDenied)
	}
	if rep.Strict() {
		t.Fatalf("parent.Report().Strict() = true after concurrent denials, want false")
	}
}
