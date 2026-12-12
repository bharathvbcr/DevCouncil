package gate

import (
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// R4: a line refused on another clause still runs cmd, in a clause behind a
// launcher; the marker is never attached to it, by gate.Gate or by a plane that
// composes the ladder as Manvi's serve plane does. (R5: the launcher is one the
// model knows. An allowlisted program the gate does not know may run anything,
// cmd included; that is what allowlisting it means, and it is out of scope.)
func TestUnreadableOnlyIsNotAttachedWhenAnotherClauseNamesCmd(t *testing.T) {
	line := "cd x && gsudo cmd /C 'echo hi'"
	g := newGate(t, nil)
	task := testTask()
	task.AllowedCommands = []string{"*", "gsudo *"}
	d, err := g.EvaluateCommand(line, task)
	if err != nil {
		t.Fatal(err)
	}
	if !d.Blocked() || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
		t.Errorf("gate: %q = %+v; want a refusal without %s", line, d, policy.DegradedUnreadableOnly)
	}

	root := t.TempDir()
	scope := &dc.Task{ID: "host", AllowedCommands: []string{"*", "gsudo *"}}
	served := policy.CommandGate{HardRules: true, Root: root}.EvaluateCommand(line, scope)
	unreadable := served.Blocked() && served.Severity == policy.Hard && policy.IsUnreadableRule(served.Rule)
	refusal, err := EvaluateRedirectsOpsInRoot(line, root, "host", false, func(target string, _ dc.Operation) (policy.Decision, error) {
		return policy.Decision{Action: policy.Allow, Target: target}, nil
	}, func(siblingRoot, target string, op dc.Operation) (policy.Decision, error) {
		return EvaluateSiblingHardRules(siblingRoot, target, op, true, nil, nil), nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if !refusal.Refused && unreadable {
		served = policy.WithUnreadableOnly(served)
	}
	if slices.Contains(served.Degraded, policy.DegradedUnreadableOnly) {
		t.Errorf("serve composition: %q = %+v; it carries %s", line, served, policy.DegradedUnreadableOnly)
	}
}
