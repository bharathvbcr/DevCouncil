package policy

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// TestGuardedSubcommandsAreReadPastRedirections pins git safety and the
// harness-only rule to the command the shell runs when a redirection stands
// before the command name or between it and its subcommand. Each refused line
// pushed, or recorded a review, and was allowed under a `*` allowlist.
func TestGuardedSubcommandsAreReadPastRedirections(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"*"}}

	for _, tc := range []struct {
		cmd  string
		rule RuleID
	}{
		{"git 2>&1 push origin feat", RuleCommandRemotePush},
		{"git >/dev/null push origin feat", RuleCommandRemotePush},
		{"'git' 2>&1 push origin feat", RuleCommandRemotePush},
		{"g''it 2>&1 push origin feat", RuleCommandRemotePush},
		{"git 2>&1 \\\npush origin feat", RuleCommandRemotePush},
		{"sh -c 'git 2>&1 push origin feat'", RuleCommandRemotePush},
		{"bash -lc 'git >/dev/null push origin feat'", RuleCommandRemotePush},
		{"git 2>/dev/null push --force origin feat", RuleCommandForcePush},
		{"</dev/null devcouncil review record x", RuleCommandHarnessOnly},
		{"devcouncil 2>&1 review record x", RuleCommandHarnessOnly},
		// The host drops --progress and its value before it dispatches.
		{"devcouncil --progress never review record x", RuleCommandHarnessOnly},
		{"devcouncil --progress=never review record x", RuleCommandHarnessOnly},
		{`devcouncil --progress "$p" review list`, RuleCommandHarnessOnly},
	} {
		d := gate.EvaluateCommand(tc.cmd, task)
		if !d.Blocked() || d.Rule != tc.rule {
			t.Errorf("%q must be refused under %s, got %+v", tc.cmd, tc.rule, d)
		}
	}

	for _, cmd := range []string{
		"git status 2>&1",
		"git log --oneline >/dev/null",
		"git push -n origin feat >/dev/null 2>&1",
		"devcouncil --progress never review list",
		"devcouncil 2>&1 review subject",
	} {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q must stay allowed, got %+v", cmd, d)
		}
	}
}
