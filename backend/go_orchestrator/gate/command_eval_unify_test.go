package gate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestEvaluateRedirectsOpsInRootFailsClosedWithoutSiblingEvaluator(t *testing.T) {
	mainRoot, _, _ := setupGateWorktreeEnv(t)
	allowAll := func(target string, _ dc.Operation) (policy.Decision, error) {
		return policy.Decision{Action: policy.Allow, Target: target}, nil
	}

	for _, cmd := range []string{
		"git -C ../wt-b reset --hard HEAD~1",
		"git -C ../wt-b checkout -- .env",
	} {
		refusal, err := EvaluateRedirectsOpsInRoot(cmd, mainRoot, "TASK-1", false, allowAll, nil)
		if err != nil {
			t.Fatalf("EvaluateRedirectsOpsInRoot(%q): %v", cmd, err)
		}
		if !refusal.Refused || refusal.Decision.Severity != policy.Hard || refusal.Decision.Rule != policy.RuleCommandSubstitution {
			t.Errorf("EvaluateRedirectsOpsInRoot(%q, nil evalSibling) = %+v; want hard %s refusal",
				cmd, refusal, policy.RuleCommandSubstitution)
		}
	}
}

func TestEvaluateCommandOrdersSoftCommandBeforeSoftFileAndHardRedirectFirst(t *testing.T) {
	t.Run("hard redirect beats soft command.not_allowed", func(t *testing.T) {
		g := newGate(t, nil)
		task := &dc.Task{
			ID:           "TASK-001",
			PlannedFiles: []dc.PlannedFile{{Path: "src/app.go", AllowedChange: dc.ChangeModify}},
		}
		d, err := g.EvaluateCommand("printf unallowed-ran > .env", task)
		if err != nil {
			t.Fatal(err)
		}
		if !d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleSecretPath {
			t.Fatalf("got %s/%s/%s (%s); want hard %s", d.Action, d.Rule, d.Severity, d.Reason, policy.RuleSecretPath)
		}
		if rep := g.Report(); rep.Denied != 1 || rep.Total != 1 {
			t.Fatalf("report = %+v; want Denied=1 Total=1", rep)
		}
	})

	t.Run("soft command.not_allowed settles before soft scope.operation", func(t *testing.T) {
		g := newGate(t, nil)
		task := &dc.Task{
			ID:           "TASK-001",
			PlannedFiles: []dc.PlannedFile{{Path: "src/app.go", AllowedChange: dc.ChangeModify}},
		}
		const cmd = "rm src/app.go && printf unallowed-ran"

		// Step 1: both command.not_allowed and scope.operation fire; command.not_allowed surfaces first.
		d1, err := g.EvaluateCommand(cmd, task)
		if err != nil {
			t.Fatal(err)
		}
		if !d1.Blocked() || d1.Rule != policy.RuleCommandNotAllowed || d1.Severity != policy.Soft {
			t.Fatalf("step 1: got %s/%s/%s (%s); want soft %s", d1.Action, d1.Rule, d1.Severity, d1.Reason, policy.RuleCommandNotAllowed)
		}

		// Issue a human grant keyed to the raw command line (matching Registry.escalate).
		rawCmdDecision := d1
		rawCmdDecision.Target = cmd
		if _, err := g.RequestOverride(rawCmdDecision, grants.Grantor{Authority: grants.Human, ID: "op"}, "approved command", task.ID); err != nil {
			t.Fatalf("command grant: %v", err)
		}

		// Step 2: command.not_allowed is cleared by the raw-command grant, so scope.operation surfaces.
		d2, err := g.EvaluateCommand(cmd, task)
		if err != nil {
			t.Fatal(err)
		}
		if !d2.Blocked() || d2.Rule != policy.RuleOperation || d2.Target != "src/app.go" {
			t.Fatalf("step 2: got %s/%s target=%q (%s); want %s on src/app.go",
				d2.Action, d2.Rule, d2.Target, d2.Reason, policy.RuleOperation)
		}

		// Issue a human grant for scope.operation on src/app.go.
		if _, err := g.RequestOverride(d2, grants.Grantor{Authority: grants.Human, ID: "op"}, "approved delete", task.ID); err != nil {
			t.Fatalf("file grant: %v", err)
		}

		// Step 3: both grants are active, so the command is now allowed.
		d3, err := g.EvaluateCommand(cmd, task)
		if err != nil {
			t.Fatal(err)
		}
		if d3.Blocked() {
			t.Fatalf("step 3: got %s/%s (%s); want allow", d3.Action, d3.Rule, d3.Reason)
		}
	})
}
