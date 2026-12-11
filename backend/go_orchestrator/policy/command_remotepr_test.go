package policy

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func TestRemotePrMutationRuleClassification(t *testing.T) {
	if got := SeverityOf(RuleCommandRemotePrMutation); got != Hard {
		t.Fatalf("SeverityOf(%q) = %q, want %q", RuleCommandRemotePrMutation, got, Hard)
	}
	if got := SubjectOf(RuleCommandRemotePrMutation); got != SubjectCommand {
		t.Fatalf("SubjectOf(%q) = %q, want %q", RuleCommandRemotePrMutation, got, SubjectCommand)
	}
}

func TestRemotePrMutationDeniedAsHard(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{
		ID:              "T-pr",
		AllowedCommands: []string{"gh *"},
	}

	blocked := []string{
		"gh pr merge 42 --squash --match-head-commit abcdef1234567890abcdef1234567890abcdef12",
		"gh pr close 42 --comment 'superseded' --delete-branch",
		"gh pr ready 42",
		"gh pr reopen 42",
		"gh -R owner/repo pr merge 7",
		"/usr/local/bin/gh pr close 7",
		`gh pr "merge" 42`,
		"env GH_HOST=github.com gh pr merge 42",
		"bash -c 'gh pr close 42'",
		"gh api -X PUT repos/owner/repo/pulls/42/merge",
		"gh api --method PATCH repos/owner/repo/pulls/42 -f state=closed",
		"gh api repos/owner/repo/pulls/42 -f state=closed",
		"gh api -X DELETE repos/owner/repo/pulls/42/requested_reviewers",
		`gh api graphql -f query='mutation { mergePullRequest(input:{pullRequestId:"PR_1"}) { pullRequest { id } } }'`,
		`gh api graphql --raw-field query='mutation { closePullRequest(input:{pullRequestId:"PR_1"}) { pullRequest { id } } }'`,
	}

	for _, cmd := range blocked {
		d := gate.EvaluateCommand(cmd, task)
		if d.Action != Deny {
			t.Errorf("%q: action = %q rule = %q, want deny/%q", cmd, d.Action, d.Rule, RuleCommandRemotePrMutation)
			continue
		}
		if d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("%q: rule = %q, want %q", cmd, d.Rule, RuleCommandRemotePrMutation)
		}
		if d.Severity != Hard {
			t.Errorf("%q: severity = %q, want %q", cmd, d.Severity, Hard)
		}
	}
}

func TestReadOnlyGhPrAndApiNotFlaggedAsRemotePrMutation(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{
		ID:              "T-pr-read",
		AllowedCommands: []string{"gh *"},
	}

	allowed := []string{
		"gh pr view 42 --json number,headRefOid",
		"gh pr list --state open",
		"gh pr diff 42",
		"gh pr checks 42",
		"gh pr status",
		"gh pr checkout 42",
		"gh api repos/owner/repo/pulls",
		"gh api -X GET repos/owner/repo/pulls/42",
		`gh api graphql -f query='query { repository(owner:"o", name:"r") { pullRequest(number:42) { title } } }'`,
		"rg 'gh pr merge' src/",
	}

	for _, cmd := range allowed {
		d := gate.EvaluateCommand(cmd, task)
		if d.Rule == RuleCommandRemotePrMutation {
			t.Errorf("%q: unexpectedly denied as %q: %s", cmd, d.Rule, d.Reason)
		}
	}
}
