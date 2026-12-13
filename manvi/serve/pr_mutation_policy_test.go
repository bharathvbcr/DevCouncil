package serve

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestPostureHostDoesNotDemoteRemotePRMutations(t *testing.T) {
	for _, cmd := range []string{
		"gh pr merge 1",
		"gh pr merge 42 --squash --match-head-commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --repo acme/gitpulse",
		"gh pr close 7",
		"gh pr close 7 --delete-branch --comment superseded --repo acme/gitpulse",
		"/usr/local/bin/gh pr merge 12",
		"GH_TOKEN=secret gh pr close 12",
		"env GH_TOKEN=secret gh pr merge 12",
		"command gh pr close 12",
		"echo ok && gh pr merge 12",
		"echo $(gh pr close 12)",
		// gh api REST merge
		"gh api -X PUT repos/acme/gitpulse/pulls/42/merge",
		"gh api --method=PUT repos/{owner}/{repo}/pulls/42/merge -f merge_method=squash",
		"gh api https://api.github.com/repos/acme/gitpulse/pulls/42/merge?commit_title=x",
		"gh -R acme/gitpulse api repos/acme/gitpulse/pulls/42/merge",
		// gh api REST close
		"gh api -X PATCH repos/acme/gitpulse/pulls/7 -f state=closed",
		"gh api --method PATCH repos/{owner}/{repo}/pulls/7 -F state=closed",
		"gh api -X POST repos/acme/gitpulse/pulls/7 --input close.json",
		"gh api repos/acme/gitpulse/pulls/7 --input=-",
		// gh api GraphQL mutations & fail-closed payloads
		`gh api graphql -f query='mutation { mergePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api graphql -F query='mutation { closePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api https://api.github.com/graphql -f query='mutation { enablePullRequestAutoMerge(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		"gh api graphql --input mutation.json",
		"gh api graphql -F query=@mutation.graphql",
		"echo $(gh api -X PUT repos/acme/gitpulse/pulls/42/merge)",
	} {
		d := decodeDecision(t, roundTrip(t, hostOpts(), commandCheckWith(t, CommandCheckParams{
			Command: cmd,
		}))[0])
		if d.Action != policy.Deny {
			t.Errorf("%q: action = %q rule = %q demoted = %q, want deny", cmd, d.Action, d.Rule, d.Demoted)
			continue
		}
		if d.Rule != policy.RuleCommandNotAllowed {
			t.Errorf("%q: rule = %q, want %q", cmd, d.Rule, policy.RuleCommandNotAllowed)
		}
		if d.Demoted != "" {
			t.Errorf("%q: demoted = %q, want empty", cmd, d.Demoted)
		}
	}
}

func TestPostureHostStillDemotesNonMutatingGhPrCommandsAndAllowsExplicitAllowlist(t *testing.T) {
	for _, cmd := range []string{
		"gh pr view 7",
		"gh pr list",
		"gh pr create --title test --body body --base main --head feat",
		"gh pr review 7 --approve",
		"gh pr checkout 7",
		`echo "gh pr merge 1"`,
		"gh api repos/acme/gitpulse/pulls/7",
		"gh api -X GET repos/acme/gitpulse/pulls/7",
		"gh api repos/acme/gitpulse/issues",
		"gh api -X PATCH repos/acme/gitpulse/pulls/7 -f title=updated",
		`gh api graphql -f query='query { viewer { login } }'`,
	} {
		d := decodeDecision(t, roundTrip(t, hostOpts(), commandCheckWith(t, CommandCheckParams{
			Command: cmd,
		}))[0])
		if d.Action != policy.Allow {
			t.Errorf("%q: action = %q rule = %q demoted = %q, want demoted allow", cmd, d.Action, d.Rule, d.Demoted)
		}
	}

	// An explicitly allowlisted gh pr merge is cleanly allowed (never demoted).
	explicit := "gh pr merge 9 --squash --match-head-commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --repo acme/gitpulse"
	d := decodeDecision(t, roundTrip(t, hostOpts(), commandCheckWith(t, CommandCheckParams{
		Command:         explicit,
		AllowedCommands: []string{explicit},
	}))[0])
	if d.Action != policy.Allow || d.Rule != policy.RuleNone || d.Demoted != "" {
		t.Errorf("explicit allowlisted merge: got action=%q rule=%q demoted=%q, want clean allow", d.Action, d.Rule, d.Demoted)
	}
}

func TestPostureDemoteUnitGuard(t *testing.T) {
	for _, target := range []string{
		"gh pr merge 1",
		"gh pr close 2 --delete-branch",
		"gh api -X PUT repos/acme/gitpulse/pulls/1/merge",
		"gh api --method=PUT /repos/{owner}/{repo}/pulls/1/merge",
		"gh api -X PATCH repos/acme/gitpulse/pulls/2 -f state=closed",
		"gh api /graphql --input payload.json",
	} {
		denied := policy.Decision{
			Action:   policy.Deny,
			Severity: policy.Soft,
			Rule:     policy.RuleCommandNotAllowed,
			Target:   target,
		}
		got := PostureHost.demote(denied, "host")
		if got.Action != policy.Deny || got.Demoted != "" {
			t.Fatalf("PostureHost.demote demoted %q: %+v", target, got)
		}
	}

	for _, target := range []string{
		"gh pr view 2",
		"gh api repos/acme/gitpulse/pulls/2",
		`gh api graphql -f query='query { viewer { login } }'`,
	} {
		deniedOther := policy.Decision{
			Action:   policy.Deny,
			Severity: policy.Soft,
			Rule:     policy.RuleCommandNotAllowed,
			Target:   target,
		}
		gotOther := PostureHost.demote(deniedOther, "host")
		if gotOther.Action != policy.Allow || gotOther.Demoted != "host" {
			t.Fatalf("PostureHost.demote should still demote %q: %+v", target, gotOther)
		}
	}
}
