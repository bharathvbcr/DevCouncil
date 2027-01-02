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
		"gh pr ready 42",
		"gh pr ready 42 --undo",
		"gh pr ready",
		"gh -R acme/app pr ready 42",
		"sh -c 'gh pr ready 42'",
		"gh pr reopen 42",
		"gh pr review 42 --approve",
		"gh pr review 42 --request-changes",
		"gh pr review --comment",
		"gh pr edit 42 --base main",
		"gh pr edit 42 --title foo",
		"gh pr edit 42 --add-label bug",
		"gh -R acme/app pr review 42 --approve",
		"gh -R acme/app pr edit 42 --base main",
		"sh -c 'gh pr review 42 --approve'",
		"sh -c 'gh pr edit 42 --base main'",
		"env -i gh pr review 42 --approve",
		">/dev/null gh pr edit 42 --title foo",
		"gh pr REVIEW 42 --approve",
		"gh pr EDIT 42 --base main",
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
		`echo "gh pr ready 42"`,
		`echo "gh pr review 42"`,
		`echo "gh pr edit 42"`,
		"gh pr list --search ready",
		"gh pr list --search review",
		"gh pr list --search edit",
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
	mergeWrongOID := "gh pr merge 42 --squash --repo acme/waylode --match-head-commit " + otherOID
	if err := verifier.VerifyAndConsumeForCommand(ticket, mergeWrongOID, ""); err == nil || !strings.Contains(err.Error(), "head_oid mismatch") {
		t.Fatalf("expected head_oid mismatch error, got: %v", err)
	}

	// Missing --match-head-commit on merge -> hard denial.
	if err := verifier.VerifyAndConsumeForCommand(ticket, "gh pr merge 42 --squash --repo acme/waylode", ""); err == nil || !strings.Contains(err.Error(), "--match-head-commit") {
		t.Fatalf("expected error when --match-head-commit is omitted on merge")
	}

	// Valid command succeeds and consumes nonce.
	mergeCmd := "gh pr merge 42 --squash --repo acme/waylode --match-head-commit " + oid
	if err := verifier.VerifyAndConsumeForCommand(ticket, mergeCmd, ""); err != nil {
		t.Fatalf("expected valid ticket to succeed, got: %v", err)
	}

	// Replay with same nonce -> hard denial (even across a reloaded ledger).
	reloadedLedger, err := NewNonceLedger(ledgerPath)
	if err != nil {
		t.Fatalf("reload NonceLedger: %v", err)
	}
	reloadedVerifier := NewTicketVerifier([]ed25519.PublicKey{pub}, reloadedLedger).WithClock(func() time.Time { return now.Add(2 * time.Minute) })
	if err := reloadedVerifier.VerifyAndConsumeForCommand(ticket, mergeCmd, ""); err == nil || !strings.Contains(err.Error(), "replay") {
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
