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

func TestRemotePrMutationGhApiEndpointAndMethodHardening(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"gh *"}}

	blocked := []string{
		// Full GraphQL URLs, GHE api/graphql paths, query strings, and `-- graphql`.
		`gh api https://api.github.com/graphql -f query='mutation { mergePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api https://ghe.example.com/api/graphql -f query='mutation { closePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api api/graphql -f query='mutation { mergePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api graphql?foo=1 -f query='mutation { mergePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api 'graphql?foo=1' -f query='mutation { mergePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api -f query='mutation { mergePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }' -- graphql`,
		`gh api https://api.github.com/graphql --input body.json`,
		`gh api --input body.json -- https://api.github.com/graphql`,
		// Shell-computed endpoints and ANSI-C quoted endpoints.
		`gh api -X PUT "$EP"`,
		`gh api "$EP" -f state=closed`,
		`gh api -X PUT "repos/o/r/${RES}/1/merge"`,
		`gh api "$FLAG" repos/o/r/pulls/1/merge`,
		`gh api -- "$FLAG" repos/o/r/pulls/1/merge`,
		`gh api $'graphql' -f query='mutation { mergePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api $'graphql' --input body.json`,
		// All four shell-computed -X / --method forms.
		`gh api -X "$M" repos/o/r/pulls/1/merge`,
		`gh api --method "$M" repos/o/r/pulls/1/merge`,
		`gh api --method="$M" repos/o/r/pulls/1/merge`,
		`gh api -X"$M" repos/o/r/pulls/1/merge`,
		`gh api -X $'PUT' repos/o/r/pulls/1/merge`,
		`gh api --method=$'PUT' repos/o/r/pulls/1/merge`,
	}

	for _, cmd := range blocked {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("%q must be refused under %s, got %+v", cmd, RuleCommandRemotePrMutation, d)
		}
	}

	allowed := []string{
		`gh api repos/o/r/pulls/5`,
		`gh api -X GET repos/o/r/pulls/5`,
		`gh api "repos/o/r/pulls/$PR"`,
		`gh api graphql -f query='query { viewer { login } }'`,
		`gh api https://api.github.com/graphql -f query='query { viewer { login } }'`,
		`gh api https://ghe.example.com/api/graphql -f query='query { viewer { login } }'`,
		`gh api -f query='query { viewer { login } }' -- graphql`,
	}

	for _, cmd := range allowed {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q does not mutate a pull request and must stay allowed, got %+v", cmd, d)
		}
	}

	// Query strings and fragments on /merge endpoints must still classify as
	// Action: "merge" with the concrete PR Number so approval ticket head_oid
	// and action checks stay enforced.
	for _, cmd := range []string{
		`gh api -X PUT repos/o/r/pulls/1/merge?foo=1`,
		`gh api -X PUT 'repos/o/r/pulls/1/merge?foo=1#frag'`,
		`gh api -X PUT https://api.github.com/repos/o/r/pulls/1/merge?foo=1`,
		`gh api -X "$M" repos/o/r/pulls/1/merge?foo=1`,
	} {
		m, ok := ParseRemotePrMutation(cmd)
		if !ok {
			t.Fatalf("ParseRemotePrMutation(%q) = false, want true", cmd)
		}
		if m.Action != "merge" || m.Number != 1 {
			t.Errorf("ParseRemotePrMutation(%q) = {Action:%q, Number:%d}, want {Action:\"merge\", Number:1}", cmd, m.Action, m.Number)
		}
	}
}

func TestRemotePrMutationFailClosedGraphQLAndRestIssues(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"gh *"}}

	blocked := []string{
		// Negative-case corpus commands: 4 unmodeled GraphQL mutations + REST issues PATCH.
		`gh api graphql -f query='mutation { enqueuePullRequest(input:{pullRequestId:"PR_1"}) { mergeQueueEntry { id } } }'`,
		`gh api graphql -f query='mutation { addPullRequestReview(input:{pullRequestId:"PR_1", event:APPROVE}) { pullRequestReview { id } } }'`,
		`gh api graphql -f query='mutation { updatePullRequest(input:{pullRequestId:"PR_1", baseRefName:"main"}) { pullRequest { id } } }'`,
		`gh api graphql -f query='mutation { markPullRequestReadyForReview(input:{pullRequestId:"PR_1"}) { pullRequest { id } } }'`,
		`gh api -X PATCH repos/o/r/issues/1 -f state=closed`,
		// Additional GraphQL mutation and non-query forms.
		`gh api graphql -f query='mutation Approve { addPullRequestReview(input:{pullRequestId:"PR_1", event:APPROVE}) { pullRequestReview { id } } }'`,
		`gh api graphql -f query='mutation Merge($id: ID!) { mergePullRequest(input:{pullRequestId:$id}) { clientMutationId } }'`,
		"gh api graphql -f query='# comment\nmutation { enqueuePullRequest(input:{pullRequestId:\"PR_1\"}) { mergeQueueEntry { id } } }'",
		"gh api graphql -f query='\ufeff  # leading comment\r\n  mutation { updatePullRequest(input:{pullRequestId:\"PR_1\"}) { pullRequest { id } } }'",
		`gh api graphql -f query='query Safe { viewer { login } } mutation Hidden { enqueuePullRequest(input:{pullRequestId:"PR_1"}) { mergeQueueEntry { id } } }'`,
		`gh api graphql -f query='fragment F on PullRequest { id } mutation { updatePullRequest(input:{pullRequestId:"PR_1"}) { pullRequest { ...F } } }'`,
		`gh api graphql -f query='subscription { pullRequestUpdated { id } }'`,
		`gh api graphql -fquery='mutation { enqueuePullRequest(input:{pullRequestId:"PR_1"}) { mergeQueueEntry { id } } }'`,
		`gh api graphql --field=query='mutation { updatePullRequest(input:{pullRequestId:"PR_1"}) { pullRequest { id } } }'`,
		`gh api graphql --raw-field=query='mutation { markPullRequestReadyForReview(input:{pullRequestId:"PR_1"}) { pullRequest { id } } }'`,
		// Additional mutating REST /issues/{number} forms (implicit POST and subpaths).
		`gh api repos/o/r/issues/7 -f state=closed`,
		`gh api -X POST repos/o/r/issues/7/comments -f body=approved`,
		`gh api -X PATCH https://api.github.com/repos/o/r/issues/42?foo=1 -f state=closed`,
	}

	for _, cmd := range blocked {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("%q must be refused under %s, got %+v", cmd, RuleCommandRemotePrMutation, d)
		}
	}

	allowed := []string{
		`gh api graphql -f query='query { viewer { login } }'`,
		`gh api graphql -f query='{ repository(owner:"o", name:"r") { name } }'`,
		"gh api graphql -f query='# read-only query\n{ repository(owner:\"o\", name:\"r\") { name } }'",
		`gh api graphql -f query='query MyQuery($x: String = "mutation", $obj: Input = { a: 1 }) { viewer { login } }' -F x=ok`,
		`gh api graphql -f query='fragment F on User { login } query { viewer { ...F } }'`,
		`gh api repos/o/r/issues/1`,
		`gh api -X GET repos/o/r/issues/1`,
		`gh api -X GET repos/o/r/issues/1/comments`,
	}

	for _, cmd := range allowed {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q does not mutate a pull request and must stay allowed, got %+v", cmd, d)
		}
	}

	// Verify PR number extraction from /issues/{number} for approval ticket binding.
	for _, tc := range []struct {
		cmd     string
		wantNum uint64
	}{
		{`gh api -X PATCH repos/o/r/issues/1 -f state=closed`, 1},
		{`gh api repos/o/r/issues/7 -f state=closed`, 7},
		{`gh api -X POST repos/o/r/issues/7/comments -f body=hi`, 7},
		{`gh api -X PATCH https://api.github.com/repos/o/r/issues/42?foo=1 -f state=closed`, 42},
	} {
		m, ok := ParseRemotePrMutation(tc.cmd)
		if !ok {
			t.Fatalf("ParseRemotePrMutation(%q) = false, want true", tc.cmd)
		}
		if m.Action != "api_mutation" || m.Number != tc.wantNum {
			t.Errorf("ParseRemotePrMutation(%q) = {Action:%q, Number:%d}, want {Action:\"api_mutation\", Number:%d}",
				tc.cmd, m.Action, m.Number, tc.wantNum)
		}
	}
}

func TestRemotePrMutationGhApiClusteredShortFlags(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"gh *"}}

	blocked := []string{
		// Clustered short-flag corpus cases.
		`gh api -iXPUT repos/o/r/pulls/1/merge`,
		`gh api -iX PUT repos/o/r/pulls/1/merge`,
		`gh api -if state=closed repos/o/r/pulls/1`,
		`gh api graphql -iF query='mutation { mergePullRequest(input:{pullRequestId:"PR_1"}) { clientMutationId } }'`,
		`gh api graphql -iFquery=@mutation.graphql`,
		// Additional clustered forms with inline/expanded/ANSI-C values.
		`gh api -isXPUT repos/o/r/pulls/1/merge`,
		`gh api -iX=PUT repos/o/r/pulls/1/merge`,
		`gh api -ifstate=closed repos/o/r/pulls/1`,
		`gh api -iX"$M" repos/o/r/pulls/1/merge`,
		`gh api -iX "$M" repos/o/r/pulls/1/merge`,
		`gh api -iX$'PUT' repos/o/r/pulls/1/merge`,
		`gh api graphql -ifquery="$Q"`,
		`gh api graphql -iF query=@-`,
	}

	for _, cmd := range blocked {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("%q must be refused under %s, got %+v", cmd, RuleCommandRemotePrMutation, d)
		}
	}

	allowed := []string{
		`gh api -i repos/o/r/pulls/5`,
		`gh api -is repos/o/r/pulls/5`,
		`gh api -iH "Accept: application/vnd.github+json" repos/o/r/pulls/5`,
		`gh api -iH"Accept: application/vnd.github+json" repos/o/r/pulls/5`,
		`gh api -HX-Custom: 1 repos/o/r/pulls/5`,
		`gh api -iHX-Custom: 1 repos/o/r/pulls/5`,
		`gh api -q.field repos/o/r/pulls/5`,
		`gh api -iq.field repos/o/r/pulls/5`,
		`gh api -i=false repos/o/r/pulls/5`,
		`gh api -iX GET repos/o/r/pulls/5`,
		`gh api graphql -iF query='query { viewer { login } }'`,
	}

	for _, cmd := range allowed {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q does not mutate a pull request and must stay allowed, got %+v", cmd, d)
		}
	}

	oid := "0123456789abcdef0123456789abcdef01234567"
	m, ok := ParseRemotePrMutation("gh api -iX PUT -ifsha=" + oid + " repos/o/r/pulls/1/merge")
	if !ok {
		t.Fatalf("ParseRemotePrMutation with clustered -ifsha= returned false, want true")
	}
	if m.Action != "merge" || m.Number != 1 || m.HeadOID != oid {
		t.Errorf("ParseRemotePrMutation = {Action:%q, Number:%d, HeadOID:%q}, want {Action:\"merge\", Number:1, HeadOID:%q}",
			m.Action, m.Number, m.HeadOID, oid)
	}
}
