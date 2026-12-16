package policy

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// TestRemotePushDryRunIsReadFromThePushArguments pins the command.remote_push
// dry-run exemption to the words git push itself is handed. Every refused
// line below pushed for real and was allowed under `git *` while the
// exemption matched --dry-run or -n anywhere in the line.
func TestRemotePushDryRunIsReadFromThePushArguments(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"git *"}}

	for _, cmd := range []string{
		// A comment is not an argument.
		"git push origin feat # --dry-run",
		// A push-option value is not a flag.
		`git push -o "ci -n skip" origin feat`,
		"git push -o -n origin feat",
		"git push --push-option -n origin feat",
		"git push --push -n origin feat",
		"git push --repo -n origin",
		// Nothing after -- is an option.
		"git push origin feat -- -n",
		// The last of --dry-run/-n and --no-dry-run wins.
		"git push -n origin feat --no-dry-run",
		"git push --dry-run --no-dry-run origin feat",
		"git push --dry-run --no-dry origin feat",
		// A redirection target is the shell's, not git's.
		"git push origin feat <> -n",
		"git push -n origin feat 2>&1 --no-dry-run",
		"git push -n origin feat &>/dev/null --no-dry-run",
		// A word the shell computes is not the text git is handed.
		"git push origin feat $(git push --dry-run origin feat)",
		"git push origin feat $[ -n ]",
		"git push -n origin feat $(echo --no-dry-run)",
		"git push -n origin feat `echo --no-dry-run`",
		"git push -n origin feat $(echo x)",
		`git push -n origin "$BRANCH"`,
		"git push -n origin feat ~-",
		// A warning noted from a substitution does not stand in for the
		// clause's own refusal.
		"git push origin feat $(git push origin main --dry-run)",
	} {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush {
			t.Errorf("%q pushes for real and must be refused under %s, got %+v", cmd, RuleCommandRemotePush, d)
		}
	}

	// A protected-branch push that is not a dry run is refused, not only warned.
	if d := gate.EvaluateCommand("git push origin main -o -n", task); !d.Blocked() || d.Rule != RuleCommandRemotePush {
		t.Errorf("a protected-branch push whose -n is a push-option value must be refused, got %+v", d)
	}

	for _, cmd := range []string{
		"git push --dry-run origin feat",
		"git push -n origin feat",
		"git push origin feat --dry-run",
		"git push --no-dry origin feat --dry-run",
		"git push -n -o x origin feat",
		"git push origin feat -n 2>/dev/null",
		"git push -n origin feat >/dev/null 2>&1",
		"git push origin feat 2>&1 -n",
		"git --no-pager push -n origin feat",
		"git -c core.pager=cat push --dry-run origin feat",
		"git push -n origin feat # comment",
		"git push origin 'feat' -n",
		"git push -n origin feat; git status",
	} {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q is a dry run and must stay allowed, got %+v", cmd, d)
		}
	}
}
