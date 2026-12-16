package policy

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// TestRemotePrMutationIsFoundPastFlagsRedirectionsAndComputedWords pins the
// command.remote_pr_mutation rule to the command gh runs. Each refused line
// merged, closed or mutated a pull request and was allowed under `gh *`
// because the rule took the first word after gh (or after pr) that did not
// start with '-' as the subcommand, kept a leading redirection in command
// position, and read a GraphQL body only from inline argument text.
func TestRemotePrMutationIsFoundPastFlagsRedirectionsAndComputedWords(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"gh *", "echo *"}}

	for _, cmd := range []string{
		// -R/--repo takes the next word before or after pr.
		"gh -R acme/app pr merge 42",
		"gh --repo acme/app pr merge 42",
		"gh pr --repo acme/app merge 42",
		"gh -R acme/app pr close 42",
		// An unknown flag may take the next word as its value.
		"gh --unknown pr merge 42",
		// A redirection is not a word of the command.
		"gh >/dev/null pr merge 5",
		"gh pr 2>/dev/null merge 5",
		">/dev/null gh pr merge 5",
		"echo x &>/dev/null gh pr merge 5",
		// A computed subcommand or verb may be the mutation.
		"gh $(echo pr) merge 5",
		"gh pr ${verb:-merge} 5",
		// A GraphQL body the gate cannot read.
		"gh api graphql --input body.json",
		"gh api graphql --input=body.json",
		"gh api graphql -F query=@-",
		"gh api graphql --field=query=@q.graphql",
		`gh api graphql -f query="$Q"`,
		// The earlier first-word reading still applies: a flag read as
		// taking no value leaves the next word as the command word.
		"gh -R pr merge 5",
		"gh pr -R merge 42",
		"gh - pr merge 5",
		"gh --repo api -X PUT repos/o/r/pulls/5/merge",
	} {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("%q must be refused under %s, got %+v", cmd, RuleCommandRemotePrMutation, d)
		}
	}

	for _, cmd := range []string{
		"gh pr list",
		"gh pr view 42",
		"gh -R acme/app pr view 42",
		"gh pr --repo acme/app checks 42",
		"gh pr diff 42 >/dev/null",
		"gh api graphql -f query='query { viewer { login } }'",
		"gh api graphql -f query='query { viewer { login } }' -F first=10",
		"gh api repos/o/r/pulls/5",
	} {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q does not mutate a pull request and must stay allowed, got %+v", cmd, d)
		}
	}
}
