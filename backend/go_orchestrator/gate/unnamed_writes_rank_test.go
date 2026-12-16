package gate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// A command that writes files its text does not name is refused hard under a
// declared scope. A soft refusal for a target it does name (scope.unplanned,
// which a grant or a posture clears) must not be the answer instead: the
// unnamed writes would then run unexamined. `sed -n 'w out' x` became a named
// target when sed's w command was modelled, which is how this showed.
func TestUnnamedWritesOutrankSoftNamedTargetRefusal(t *testing.T) {
	g := newGate(t, nil)
	task := testTask()
	task.AllowedCommands = []string{"*"}
	for _, command := range []string{
		"xargs tee",
		"sed -n 'w internal/out' x ; xargs tee",
		"sed -n 'w internal/out' x & xargs tee",
		"echo x > internal/out ; xargs tee",
		"cp a internal/out ; xargs tee",
		"xargs tee ; cp a internal/out",
	} {
		d, err := g.EvaluateCommand(command, task)
		if err != nil {
			t.Fatalf("%q: %v", command, err)
		}
		if d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleCommandSubstitution {
			t.Errorf("%q = %s/%s/%s (%s); want deny/hard/%s", command, d.Action, d.Severity, d.Rule, d.Reason,
				policy.RuleCommandSubstitution)
		}
	}
	// A named target alone keeps its own refusal.
	d, err := g.EvaluateCommand("cp a internal/out", task)
	if err != nil {
		t.Fatal(err)
	}
	if d.Action != policy.Deny || d.Rule == policy.RuleCommandSubstitution {
		t.Errorf("cp a internal/out = %s/%s/%s; want its own scope refusal", d.Action, d.Severity, d.Rule)
	}
}
