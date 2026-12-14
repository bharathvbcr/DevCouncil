package policy

import (
	"crypto/ed25519"
	"crypto/rand"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func TestRemotePrMutationRuleClassification(t *testing.T) {
	if SeverityOf(RuleCommandRemotePrMutation) != Hard {
		t.Fatalf("SeverityOf(%s) = %s, want Hard", RuleCommandRemotePrMutation, SeverityOf(RuleCommandRemotePrMutation))
	}
	if SubjectOf(RuleCommandRemotePrMutation) != SubjectCommand {
		t.Fatalf("SubjectOf(%s) = %s, want SubjectCommand", RuleCommandRemotePrMutation, SubjectOf(RuleCommandRemotePrMutation))
	}
	if IsUnreadableRule(RuleCommandRemotePrMutation) {
		t.Fatalf("%s must not be an unreadable rule", RuleCommandRemotePrMutation)
	}
	if AgentGrantable(RuleCommandRemotePrMutation) {
		t.Fatalf("%s must not be agent-grantable", RuleCommandRemotePrMutation)
	}
}

func TestCommandGateDeniesRemotePrMutationsHard(t *testing.T) {
	gate := CommandGate{
		HardRules: true,
		GlobalAllowedCommands: []string{
			"gh *",
			"env *",
			"sh *",
		},
	}
	task := &dc.Task{
		ID:              "T-1",
		AllowedCommands: []string{"gh *", "env *", "sh *"},
	}

	blocked := []string{
		"gh pr merge 42 --squash --match-head-commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		"gh pr close 42 --delete-branch",
		"gh pr reopen 42",
		"gh pr -R acme/app close 42",
		"gh pr --repo acme/app merge 42 --squash",
		"/usr/local/bin/gh pr merge 7",
		"env -i gh pr close 99",
		"sh -c 'gh pr merge 12'",
		"gh api -X PUT repos/acme/app/pulls/42/merge",
		"gh api --method PATCH repos/acme/app/pulls/42 -f state=closed",
		"gh api repos/acme/app/pulls/42 -f state=closed",
		`gh api graphql -f query='mutation { mergePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
		`gh api graphql -f query='mutation { closePullRequest(input: {pullRequestId: "PR_1"}) { clientMutationId } }'`,
	}

	for _, cmd := range blocked {
		d := gate.EvaluateCommand(cmd, task)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("EvaluateCommand(%q) = %s/%s/%s, want deny/hard/%s",
				cmd, d.Action, d.Severity, d.Rule, RuleCommandRemotePrMutation)
		}
	}

	allowed := []string{
		"gh pr view 42",
		"gh pr list --state open",
		"gh pr status",
		"gh pr diff 42",
		"gh pr checks 42",
		"gh api repos/acme/app/pulls/42",
		"gh api -X GET repos/acme/app/pulls/42",
		`echo "gh pr merge 42"`,
	}

	for _, cmd := range allowed {
		d := gate.EvaluateCommand(cmd, task)
		if d.Action == Deny && d.Rule == RuleCommandRemotePrMutation {
			t.Errorf("EvaluateCommand(%q) unexpectedly fired %s: %s", cmd, d.Rule, d.Reason)
		}
	}
}

func TestApprovalTicketVerifyConsumeReplayAndTamper(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	now := time.Date(2026, 12, 11, 16, 0, 0, 0, time.UTC)
	oid := "0123456789abcdef0123456789abcdef01234567"
	otherOID := "fedcba9876543210fedcba9876543210fedcba98"

	items := []BulkPlanItem{
		{Number: 42, Action: "merge", HeadOID: oid, Method: "squash", DeleteBranch: true},
		{Number: 43, Action: "close", HeadOID: otherOID},
	}
	ticket, err := SignApprovalTicket(priv, "acme/waylode", items, "human:alice", now, 10*time.Minute)
	if err != nil {
		t.Fatalf("SignApprovalTicket: %v", err)
	}

	ledgerPath := filepath.Join(t.TempDir(), "nonces.json")
	ledger, err := NewNonceLedger(ledgerPath)
	if err != nil {
		t.Fatalf("NewNonceLedger: %v", err)
	}
	verifier := NewTicketVerifier([]ed25519.PublicKey{pub}, ledger).WithClock(func() time.Time { return now.Add(time.Minute) })

	// Altered head_oid in command -> hard denial, nonce NOT consumed.
	mergeWrongOID := "gh pr merge 42 --squash --delete-branch --match-head-commit " + otherOID
	if err := verifier.VerifyAndConsumeForCommand(ticket, mergeWrongOID, "", "acme/waylode"); err == nil || !strings.Contains(err.Error(), "head_oid mismatch") {
		t.Fatalf("expected head_oid mismatch error, got: %v", err)
	}

	// Missing --match-head-commit on merge -> hard denial.
	if err := verifier.VerifyAndConsumeForCommand(ticket, "gh pr merge 42 --squash", "", "acme/waylode"); err == nil {
		t.Fatalf("expected error when --match-head-commit is omitted on merge")
	}

	// Valid command succeeds and consumes nonce.
	mergeCmd := "gh pr merge 42 --squash --delete-branch --match-head-commit " + oid
	if err := verifier.VerifyAndConsumeForCommand(ticket, mergeCmd, "", "acme/waylode"); err != nil {
		t.Fatalf("expected valid ticket to succeed, got: %v", err)
	}

	// Replay with same nonce -> hard denial (even across a reloaded ledger).
	reloadedLedger, err := NewNonceLedger(ledgerPath)
	if err != nil {
		t.Fatalf("reload NonceLedger: %v", err)
	}
	reloadedVerifier := NewTicketVerifier([]ed25519.PublicKey{pub}, reloadedLedger).WithClock(func() time.Time { return now.Add(2 * time.Minute) })
	if err := reloadedVerifier.VerifyAndConsumeForCommand(ticket, mergeCmd, "", "acme/waylode"); err == nil || !strings.Contains(err.Error(), "replay") {
		t.Fatalf("expected replay rejection, got: %v", err)
	}

	// Expired ticket -> hard denial.
	expiredVerifier := NewTicketVerifier([]ed25519.PublicKey{pub}, nil).WithClock(func() time.Time { return now.Add(15 * time.Minute) })
	if err := expiredVerifier.VerifyTicket(ticket); err == nil || !strings.Contains(err.Error(), "expired") {
		t.Fatalf("expected expiry rejection, got: %v", err)
	}

	// Tampered item head_oid -> plan_digest mismatch.
	tampered := *ticket
	tampered.Items = append([]BulkPlanItem(nil), ticket.Items...)
	tampered.Items[0].HeadOID = otherOID
	if err := verifier.VerifyTicket(&tampered); err == nil || !strings.Contains(err.Error(), "plan_digest mismatch") {
		t.Fatalf("expected plan_digest mismatch on tampered item, got: %v", err)
	}
}

func TestCommandGateDeniesUninspectableGraphQLPayloadHard(t *testing.T) {
	gate := CommandGate{
		HardRules:             true,
		GlobalAllowedCommands: []string{"gh *", "cat *"},
	}
	task := &dc.Task{ID: "T-1", AllowedCommands: []string{"gh *", "cat *"}}

	blocked := []string{
		"gh api graphql --input m.json",
		"gh api graphql --input=m.json",
		"gh api --input m.json graphql",
		"cat m.json | gh api graphql --input -",
		"cat m.json | gh api graphql --input=-",
		"gh api graphql -F query=@m.graphql",
		"gh api graphql -F query=@-",
		"gh api graphql -Fquery=@m.graphql",
		"gh api graphql --field query=@m.graphql",
		"gh api graphql --field=query=@m.graphql",
		"gh api graphql -f query=@m.graphql",
		"gh api graphql --raw-field=query=@-",
		`gh api graphql -f query="$Q"`,
		"gh api graphql -f query=`cat m.graphql`",
	}
	for _, cmd := range blocked {
		d := gate.EvaluateCommand(cmd, task)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("EvaluateCommand(%q) = %s/%s/%s, want deny/hard/%s",
				cmd, d.Action, d.Severity, d.Rule, RuleCommandRemotePrMutation)
		}
	}

	allowed := []string{
		`gh api graphql -f query='query { viewer { login } }'`,
		`gh api graphql -F owner=acme -f query='query($owner: String!) { repository(owner: $owner, name: "app") { id } }'`,
	}
	for _, cmd := range allowed {
		d := gate.EvaluateCommand(cmd, task)
		if d.Action == Deny && d.Rule == RuleCommandRemotePrMutation {
			t.Errorf("EvaluateCommand(%q) unexpectedly fired %s: %s", cmd, d.Rule, d.Reason)
		}
	}
}

// newTestTicketVerifier signs a ticket for repo over items and returns it with
// a verifier whose clock sits inside the ticket's validity window.
func newTestTicketVerifier(t *testing.T, repo string, items []BulkPlanItem) (*ApprovalTicket, *TicketVerifier) {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	now := time.Date(2026, 12, 11, 16, 0, 0, 0, time.UTC)
	ticket, err := SignApprovalTicket(priv, repo, items, "human:alice", now, 10*time.Minute)
	if err != nil {
		t.Fatalf("SignApprovalTicket: %v", err)
	}
	ledger, err := NewNonceLedger("")
	if err != nil {
		t.Fatalf("NewNonceLedger: %v", err)
	}
	verifier := NewTicketVerifier([]ed25519.PublicKey{pub}, ledger).WithClock(func() time.Time { return now.Add(time.Minute) })
	return ticket, verifier
}

func TestParseRemotePrMutationClassifiesOnlyExactRestForms(t *testing.T) {
	oid := "0123456789abcdef0123456789abcdef01234567"
	cases := []struct {
		cmd    string
		action string
	}{
		{"gh api -X PUT repos/acme/app/pulls/42/merge -f sha=" + oid + " -f merge_method=squash", "merge"},
		{"gh api --method PATCH repos/acme/app/pulls/42 -f state=closed", "close"},
		{"gh api -X PATCH repos/acme/app/pulls/42 -F state=closed", "close"},
		// Anything else that mutates a PR stays unclassified.
		{"gh api -X PATCH repos/acme/app/pulls/42 -f base=evil", "api_mutation"},
		{"gh api -X PATCH repos/acme/app/pulls/42 -f state=closed -f base=evil", "api_mutation"},
		{"gh api -X PATCH repos/acme/app/pulls/42 -f state=open", "api_mutation"},
		{"gh api -X PATCH repos/acme/app/pulls/42 --input body.json", "api_mutation"},
		{"gh api -X PATCH repos/acme/app/pulls/42 -F state=@state.txt", "api_mutation"},
		{"gh api repos/acme/app/pulls/42 -f state=closed", "api_mutation"},
		{"gh api -X POST repos/acme/app/pulls/42/requested_reviewers -f reviewers[]=mallory", "api_mutation"},
		{"gh api -X DELETE repos/acme/app/pulls/42/merge", "api_mutation"},
		{"gh api -X PUT repos/acme/app/pulls/42/merge -f sha=" + oid + " -f base=evil", "api_mutation"},
		{"gh api -X PUT repos/acme/app/pulls/42/merge --input body.json", "api_mutation"},
	}
	for _, tc := range cases {
		mut, ok := ParseRemotePrMutation(tc.cmd)
		if !ok {
			t.Errorf("ParseRemotePrMutation(%q) reported no mutation", tc.cmd)
			continue
		}
		if mut.Action != tc.action {
			t.Errorf("ParseRemotePrMutation(%q).Action = %q, want %q", tc.cmd, mut.Action, tc.action)
		}
	}
}

func TestApprovalTicketRejectsUnclassifiedRestMutation(t *testing.T) {
	oid := "0123456789abcdef0123456789abcdef01234567"
	closeOID := "fedcba9876543210fedcba9876543210fedcba98"
	ticket, verifier := newTestTicketVerifier(t, "acme/waylode", []BulkPlanItem{
		{Number: 42, Action: "merge", HeadOID: oid, Method: "merge"},
		{Number: 43, Action: "close", HeadOID: closeOID},
	})

	rejected := []string{
		"gh api -X PATCH repos/acme/waylode/pulls/42 -f base=evil",
		"gh api -X PATCH repos/acme/waylode/pulls/42 -f sha=" + oid + " -f base=evil",
		"gh api -X POST repos/acme/waylode/pulls/42/requested_reviewers -f reviewers[]=mallory",
		"gh api -X PATCH repos/acme/waylode/pulls/43 -f state=closed -f title=pwned",
		"gh api -X PATCH repos/acme/waylode/pulls/43 -f base=evil",
	}
	for _, cmd := range rejected {
		if err := verifier.VerifyAndConsumeForCommand(ticket, cmd, "", "acme/waylode"); err == nil {
			t.Fatalf("VerifyAndConsumeForCommand(%q) authorized an unclassified REST mutation", cmd)
		}
	}

	// The nonce was not consumed by any rejected command: the exact signed
	// close still verifies.
	closeCmd := "gh api -X PATCH repos/acme/waylode/pulls/43 -f state=closed"
	if err := verifier.VerifyAndConsumeForCommand(ticket, closeCmd, closeOID, "acme/waylode"); err != nil {
		t.Fatalf("VerifyAndConsumeForCommand(%q) = %v, want success", closeCmd, err)
	}
}

func TestApprovalTicketBindsMergeMethodAndDeleteBranch(t *testing.T) {
	oid := "0123456789abcdef0123456789abcdef01234567"
	closeOID := "fedcba9876543210fedcba9876543210fedcba98"
	items := []BulkPlanItem{
		{Number: 42, Action: "merge", HeadOID: oid, Method: "squash", DeleteBranch: false},
		{Number: 43, Action: "close", HeadOID: closeOID, DeleteBranch: true},
	}
	pin := " --match-head-commit " + oid

	rejected := []string{
		"gh pr merge 42 --rebase" + pin,
		"gh pr merge 42 --merge" + pin,
		"gh pr merge 42 -r" + pin,
		"gh pr merge 42 --squash --delete-branch" + pin,
		"gh pr merge 42 --rebase --delete-branch" + pin,
		"gh pr merge 42 -s -d" + pin,
		"gh pr merge 42 -sd" + pin,
		"gh pr merge 42 --squash --delete-branch=true" + pin,
		"gh pr merge 42 --squash=false --rebase" + pin,
		"gh pr merge 42 --squash --rebase" + pin,
		// No method: gh would prompt or refuse; the verifier does not guess.
		"gh pr merge 42" + pin,
		"gh pr merge 42 --squash=maybe" + pin,
		"gh api -X PUT repos/acme/waylode/pulls/42/merge -f sha=" + oid + " -f merge_method=rebase",
		// The REST default merge method is "merge", not the signed "squash".
		"gh api -X PUT repos/acme/waylode/pulls/42/merge -f sha=" + oid,
		"gh api -X PUT repos/acme/waylode/pulls/42/merge -f sha=" + oid + " -f merge_method=fast-forward",
		// The close was signed with branch deletion.
		"gh pr close 43",
		"gh pr close 43 --delete-branch=false",
		"gh api -X PATCH repos/acme/waylode/pulls/43 -f state=closed",
	}
	ticket, verifier := newTestTicketVerifier(t, "acme/waylode", items)
	for _, cmd := range rejected {
		if err := verifier.VerifyAndConsumeForCommand(ticket, cmd, closeOID, "acme/waylode"); err == nil {
			t.Fatalf("VerifyAndConsumeForCommand(%q) authorized options the signed plan does not pin", cmd)
		}
	}

	accepted := []string{
		"gh pr merge 42 --squash" + pin,
		"gh pr merge 42 -s" + pin,
		"gh pr merge 42 --squash --delete-branch=false" + pin,
		"gh pr merge --match-head-commit=" + oid + " -s 42",
		"gh api -X PUT repos/acme/waylode/pulls/42/merge -f sha=" + oid + " -f merge_method=squash",
		"gh pr close 43 --delete-branch",
		"gh pr close 43 -d",
	}
	for _, cmd := range accepted {
		ticket, verifier := newTestTicketVerifier(t, "acme/waylode", items)
		if err := verifier.VerifyAndConsumeForCommand(ticket, cmd, closeOID, "acme/waylode"); err != nil {
			t.Errorf("VerifyAndConsumeForCommand(%q) = %v, want success", cmd, err)
		}
	}
}

func TestApprovalTicketBindsRepository(t *testing.T) {
	oid := "0123456789abcdef0123456789abcdef01234567"
	items := []BulkPlanItem{
		{Number: 42, Action: "close", HeadOID: oid},
		{Number: 44, Action: "merge", HeadOID: oid, Method: "squash"},
	}
	merge := "gh pr merge 44 --squash --match-head-commit " + oid

	rejected := []struct {
		cmd, checkout string
	}{
		{"gh pr close 42 -R other/repo", "acme/waylode"},
		{"gh pr close 42 --repo other/repo", "acme/waylode"},
		{"gh pr close 42 --repo=other/repo", "acme/waylode"},
		{"gh pr close 42 -Rother/repo", "acme/waylode"},
		{"gh pr close -R other/repo 42", "acme/waylode"},
		{"gh pr -R other/repo close 42", "acme/waylode"},
		{"gh pr close 42 -R ghe.example.com/acme/waylode", "acme/waylode"},
		{"gh pr close https://github.com/other/repo/pull/42", "acme/waylode"},
		{"gh pr close https://ghe.example.com/acme/waylode/pull/42", "acme/waylode"},
		// -R and the URL disagree: ambiguous.
		{"gh pr close https://github.com/acme/waylode/pull/42 -R other/repo", "acme/waylode"},
		{"gh pr close 42 -R $REPO", "acme/waylode"},
		{"GH_REPO=other/repo gh pr close 42", "acme/waylode"},
		{"env GH_HOST=ghe.example.com gh pr close 42", "acme/waylode"},
		{"gh api -X PATCH repos/other/repo/pulls/42 -f state=closed", "acme/waylode"},
		{"gh api -X PATCH --hostname ghe.example.com repos/acme/waylode/pulls/42 -f state=closed", "acme/waylode"},
		{"gh api -X PUT repos/other/repo/pulls/44/merge -f sha=" + oid + " -f merge_method=squash", "acme/waylode"},
		// The checkout itself belongs to another repository.
		{"gh pr close 42", "other/repo"},
		{merge, "other/repo"},
		{"gh api -X PATCH repos/{owner}/{repo}/pulls/42 -f state=closed", "other/repo"},
		// No repository can be resolved at all.
		{"gh pr close 42", ""},
		{"gh api -X PATCH repos/{owner}/{repo}/pulls/42 -f state=closed", ""},
	}
	ticket, verifier := newTestTicketVerifier(t, "acme/waylode", items)
	for _, tc := range rejected {
		if err := verifier.VerifyAndConsumeForCommand(ticket, tc.cmd, oid, tc.checkout); err == nil {
			t.Fatalf("VerifyAndConsumeForCommand(%q, checkout %q) authorized a ticket for acme/waylode", tc.cmd, tc.checkout)
		}
	}

	accepted := []struct {
		cmd, checkout string
	}{
		{"gh pr close 42", "acme/waylode"},
		{"gh pr close 42", "github.com/Acme/Waylode"},
		{"gh pr close 42 -R acme/waylode", "other/repo"},
		{"gh pr close 42 -R ACME/Waylode", ""},
		{"gh pr close 42 -R github.com/acme/waylode", ""},
		{"gh pr -R acme/waylode close 42", ""},
		{"gh pr close https://github.com/acme/waylode/pull/42", ""},
		{"gh api -X PATCH repos/acme/waylode/pulls/42 -f state=closed", ""},
		{"gh api -X PATCH repos/{owner}/{repo}/pulls/42 -f state=closed", "acme/waylode"},
		{merge, "acme/waylode"},
		{"gh api -X PUT repos/acme/waylode/pulls/44/merge -f sha=" + oid + " -f merge_method=squash", "other/repo"},
	}
	for _, tc := range accepted {
		ticket, verifier := newTestTicketVerifier(t, "acme/waylode", items)
		if err := verifier.VerifyAndConsumeForCommand(ticket, tc.cmd, oid, tc.checkout); err != nil {
			t.Errorf("VerifyAndConsumeForCommand(%q, checkout %q) = %v, want success", tc.cmd, tc.checkout, err)
		}
	}
}

func TestCommandGateFindsTheGhPrVerbAfterFlags(t *testing.T) {
	gate := CommandGate{HardRules: true, GlobalAllowedCommands: []string{"gh *"}}
	task := &dc.Task{ID: "T-1", AllowedCommands: []string{"gh *"}}

	blocked := []string{
		"gh pr --repo acme/app merge 42",
		"gh pr -R acme/app close 1",
		"gh pr --repo=acme/app merge 42",
		"gh pr -Racme/app reopen 3",
		// gh accepts the persistent -R/--repo before `pr` too.
		"gh -R acme/app pr merge 42",
		"gh --repo acme/app pr close 42",
		// A word the gate cannot place in a known verb position fails closed.
		"gh pr --unknown merge 42",
		"gh pr acme/app merge 42",
		"gh pr frobnicate 42",
		"gh pr -- merge 42",
	}
	for _, cmd := range blocked {
		d := gate.EvaluateCommand(cmd, task)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("EvaluateCommand(%q) = %s/%s/%s, want deny/hard/%s",
				cmd, d.Action, d.Severity, d.Rule, RuleCommandRemotePrMutation)
		}
	}

	allowed := []string{
		"gh pr --repo a/b view 1",
		"gh pr --repo a/b create --title x --body y",
		"gh pr -R a/b list",
		"gh -R a/b pr view 1",
		"gh pr create --fill",
		"gh pr new --fill",
		"gh pr ls",
		"gh pr edit 1 --title x",
		"gh pr comment 1 --body x",
		"gh pr review 1 --approve",
		"gh pr ready 1",
		"gh pr checkout 1",
		"gh pr co 1",
		"gh pr checks 1",
		"gh pr diff 1",
		"gh pr status",
		"gh pr lock 1",
		"gh pr unlock 1",
		"gh pr update-branch 1",
		"gh pr revert 1",
		"gh pr",
		"gh pr --help",
	}
	for _, cmd := range allowed {
		d := gate.EvaluateCommand(cmd, task)
		if d.Action == Deny && d.Rule == RuleCommandRemotePrMutation {
			t.Errorf("EvaluateCommand(%q) unexpectedly fired %s: %s", cmd, d.Rule, d.Reason)
		}
	}
}

func TestApprovalTicketRequiresOneSimpleGhInvocation(t *testing.T) {
	oid := "0123456789abcdef0123456789abcdef01234567"
	items := []BulkPlanItem{
		{Number: 42, Action: "close", HeadOID: oid},
		{Number: 43, Action: "close", HeadOID: oid},
	}
	rejected := []string{
		`export GH_RE""PO=other/repo; gh pr close 42`,
		`export GH_RE""PO=other/repo
gh pr close 42`,
		`GH_RE""PO=other/repo gh pr close 42`,
		`GH_REP\O=other/repo gh pr close 42`,
		"cd /x && gh pr close 42",
		"pushd /x; gh pr close 42",
		"gh repo set-default other/repo; gh pr close 42",
		"env gh pr close 42",
		"command gh pr close 42",
		"eval gh pr close 42",
		"(gh pr close 42)",
		"{ gh pr close 42; }",
		"gh pr close 42 && gh pr close 43",
		"gh pr close 42; gh pr merge 43 --squash",
		"gh pr close 42 | cat",
		"gh pr close $(echo 42)",
		"gh pr close `echo 42`",
		"gh pr close 42 #",
		"gh pr close #42",
		"$GH pr close 42",
		`gh pr close "$N"`,
		"gh pr close 4[2]",
		"gh pr close {42,43}",
		"gh pr close 42 <(true)",
		"gh pr close $'42'",
		`'' gh pr close 42`,
		`"" gh pr close 42`,
	}
	for _, cmd := range rejected {
		ticket, verifier := newTestTicketVerifier(t, "acme/waylode", items)
		if err := verifier.VerifyAndConsumeForCommand(ticket, cmd, oid, "acme/waylode"); err == nil {
			t.Errorf("VerifyAndConsumeForCommand(%q) accepted a command that is not one simple gh invocation", cmd)
			continue
		}
		// The rejection did not consume the nonce.
		if err := verifier.VerifyAndConsumeForCommand(ticket, "gh pr close 42", oid, "acme/waylode"); err != nil {
			t.Errorf("after rejecting %q, VerifyAndConsumeForCommand(gh pr close 42) = %v, want success", cmd, err)
		}
	}
}
