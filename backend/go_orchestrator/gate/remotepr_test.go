package gate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestRemotePrMutationHardDeniedUnderDevAndStrictPostures(t *testing.T) {
	commands := []string{
		"gh pr merge 42 --squash",
		"gh pr close 42",
		"gh pr ready 42",
		"gh pr reopen 42",
		"gh api -X PUT repos/owner/repo/pulls/42/merge",
		"gh api repos/owner/repo/pulls/42 -f state=closed",
	}

	for _, posture := range []string{flags.PostureDev, flags.PostureStrict} {
		t.Run("posture_"+posture, func(t *testing.T) {
			g := newGate(t, map[string]string{flags.HarnessPosture: posture})
			task := &dc.Task{
				ID:              "T-posture",
				AllowedCommands: []string{"gh *"},
			}
			for _, cmd := range commands {
				d, err := g.EvaluateCommand(cmd, task)
				if err != nil {
					t.Fatalf("%q: unexpected error: %v", cmd, err)
				}
				if d.Action != policy.Deny {
					t.Errorf("posture=%s %q: action=%q rule=%q demoted=%q, want deny/%q",
						posture, cmd, d.Action, d.Rule, d.Demoted, policy.RuleCommandRemotePrMutation)
				}
				if d.Rule != policy.RuleCommandRemotePrMutation {
					t.Errorf("posture=%s %q: rule=%q, want %q",
						posture, cmd, d.Rule, policy.RuleCommandRemotePrMutation)
				}
				if d.Severity != policy.Hard {
					t.Errorf("posture=%s %q: severity=%q, want %q",
						posture, cmd, d.Severity, policy.Hard)
				}
				if d.Demoted != "" {
					t.Errorf("posture=%s %q: unexpectedly demoted (%q)", posture, cmd, d.Demoted)
				}
			}
		})
	}
}
