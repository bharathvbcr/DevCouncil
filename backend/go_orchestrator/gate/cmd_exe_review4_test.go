package gate

import (
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// R4: a line refused on another clause still names cmd, in a clause run by a
// launcher the model does not know; the marker is never attached to it, by
// gate.Gate or by a plane that composes the ladder as Manvi's serve plane does.
func TestUnreadableOnlyIsNotAttachedWhenAnotherClauseNamesCmd(t *testing.T) {
	line := "cd x && mylauncher cmd /C 'echo hi'"
	g := newGate(t, nil)
	task := testTask()
	task.AllowedCommands = []string{"*", "mylauncher *"}
	d, err := g.EvaluateCommand(line, task)
	if err != nil {
		t.Fatal(err)
	}
	if !d.Blocked() || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
		t.Errorf("gate: %q = %+v; want a refusal without %s", line, d, policy.DegradedUnreadableOnly)
	}

	scope := &dc.Task{ID: "host", AllowedCommands: []string{"*", "mylauncher *"}}
	served := policy.CommandGate{HardRules: true, Root: t.TempDir()}.EvaluateCommand(line, scope)
	unreadable := served.Blocked() && served.Severity == policy.Hard && policy.IsUnreadableRule(served.Rule)
	refusal, err := EvaluateRedirects(line, "host", false, func(target string) (policy.Decision, error) {
		return policy.Decision{Action: policy.Allow, Target: target}, nil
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
