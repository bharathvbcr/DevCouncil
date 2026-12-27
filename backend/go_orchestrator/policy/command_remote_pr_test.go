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
		"gh pr list --search ready",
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
	mergeWrongOID := "gh pr merge 42 --squash --match-head-commit " + otherOID
	if err := verifier.VerifyAndConsumeForCommand(ticket, mergeWrongOID, ""); err == nil || !strings.Contains(err.Error(), "head_oid mismatch") {
		t.Fatalf("expected head_oid mismatch error, got: %v", err)
	}

	// Missing --match-head-commit on merge -> hard denial.
	if err := verifier.VerifyAndConsumeForCommand(ticket, "gh pr merge 42 --squash", ""); err == nil {
		t.Fatalf("expected error when --match-head-commit is omitted on merge")
	}

	// Valid command succeeds and consumes nonce.
	mergeCmd := "gh pr merge 42 --squash --match-head-commit " + oid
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

func TestApprovalTicketAllFiveActionsAndParityVectors(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	now := time.Date(2026, 12, 27, 12, 0, 0, 0, time.UTC)
	oid := "0123456789abcdef0123456789abcdef01234567"
	otherOID := "fedcba9876543210fedcba9876543210fedcba98"

	cases := []struct {
		name    string
		item    BulkPlanItem
		command string
	}{
		{
			name:    "create",
			item:    BulkPlanItem{Number: 0, Action: "create"},
			command: "gh pr create --title 'Add feature' --body 'Details' --base main --head feat --repo acme/gitpulse",
		},
		{
			name:    "review",
			item:    BulkPlanItem{Number: 7, Action: "review"},
			command: "gh pr review 7 --comment --body 'LGTM' --repo acme/gitpulse",
		},
		{
			name:    "api_mutation",
			item:    BulkPlanItem{Number: 7, Action: "api_mutation", HeadOID: oid},
			command: "gh api --method POST -H 'Accept: application/vnd.github+json' repos/acme/gitpulse/pulls/7/reviews --input -",
		},
		{
			name:    "merge",
			item:    BulkPlanItem{Number: 42, Action: "merge", HeadOID: oid, Method: "squash", DeleteBranch: true},
			command: "gh pr merge 42 --squash --match-head-commit " + oid + " --delete-branch --repo acme/gitpulse",
		},
		{
			name:    "close",
			item:    BulkPlanItem{Number: 43, Action: "close", HeadOID: otherOID},
			command: "gh pr close 43 --comment 'superseded' --repo acme/gitpulse",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			ticket, err := SignApprovalTicket(priv, "acme/gitpulse", []BulkPlanItem{tc.item}, "human:desktop", now, 5*time.Minute)
			if err != nil {
				t.Fatalf("SignApprovalTicket(%s): %v", tc.name, err)
			}
			ledger, err := NewNonceLedger(filepath.Join(t.TempDir(), "nonces.json"))
			if err != nil {
				t.Fatalf("NewNonceLedger: %v", err)
			}
			v := NewTicketVerifier([]ed25519.PublicKey{pub}, ledger).WithClock(func() time.Time { return now.Add(time.Minute) })
			if err := v.VerifyAndConsumeForCommand(ticket, tc.command, ""); err != nil {
				t.Fatalf("VerifyAndConsumeForCommand(%s) failed: %v", tc.name, err)
			}
			if err := v.VerifyAndConsumeForCommand(ticket, tc.command, ""); err == nil || !strings.Contains(err.Error(), "replay") {
				t.Fatalf("expected replay rejection for %s, got: %v", tc.name, err)
			}
		})
	}

	// HeadOID remains mandatory for merge and close, optional for create/review/api_mutation.
	if _, err := ComputePlanDigest("acme/gitpulse", []BulkPlanItem{{Number: 42, Action: "merge"}}); err == nil {
		t.Fatal("expected ComputePlanDigest to reject merge without head_oid")
	}
	if _, err := ComputePlanDigest("acme/gitpulse", []BulkPlanItem{{Number: 43, Action: "close"}}); err == nil {
		t.Fatal("expected ComputePlanDigest to reject close without head_oid")
	}
	if _, err := ComputePlanDigest("acme/gitpulse", []BulkPlanItem{{Number: 1, Action: "create"}}); err == nil {
		t.Fatal("expected ComputePlanDigest to reject create with non-zero PR number")
	}
	if _, err := ComputePlanDigest("acme/gitpulse", []BulkPlanItem{{Number: 7, Action: "review", HeadOID: "not-a-sha"}}); err == nil {
		t.Fatal("expected ComputePlanDigest to reject review with malformed head_oid")
	}

	// Multi-item bulk plan ticket authorizes each item once and rejects replay of either.
	bulkItems := []BulkPlanItem{
		{Number: 42, Action: "merge", HeadOID: oid, Method: "squash", DeleteBranch: true},
		{Number: 43, Action: "close", HeadOID: otherOID},
	}
	bulkTicket, err := SignApprovalTicket(priv, "acme/gitpulse", bulkItems, "human:desktop", now, 5*time.Minute)
	if err != nil {
		t.Fatalf("SignApprovalTicket(bulk): %v", err)
	}
	bulkLedger, err := NewNonceLedger(filepath.Join(t.TempDir(), "bulk-nonces.json"))
	if err != nil {
		t.Fatalf("NewNonceLedger: %v", err)
	}
	bulkVerifier := NewTicketVerifier([]ed25519.PublicKey{pub}, bulkLedger).WithClock(func() time.Time { return now.Add(time.Minute) })
	mergeCmd := "gh pr merge 42 --squash --match-head-commit " + oid + " --repo acme/gitpulse"
	closeCmd := "gh pr close 43 --repo acme/gitpulse"
	if err := bulkVerifier.VerifyAndConsumeForCommand(bulkTicket, mergeCmd, ""); err != nil {
		t.Fatalf("bulk merge failed: %v", err)
	}
	if err := bulkVerifier.VerifyAndConsumeForCommand(bulkTicket, closeCmd, ""); err != nil {
		t.Fatalf("bulk close failed: %v", err)
	}
	if err := bulkVerifier.VerifyAndConsumeForCommand(bulkTicket, closeCmd, ""); err == nil || !strings.Contains(err.Error(), "replay") {
		t.Fatalf("expected replay rejection on second close, got: %v", err)
	}

	// Compound commands and repo mismatches must be rejected.
	createTicket, err := SignApprovalTicket(priv, "acme/gitpulse", []BulkPlanItem{{Number: 0, Action: "create"}}, "human:desktop", now, 5*time.Minute)
	if err != nil {
		t.Fatalf("SignApprovalTicket(create): %v", err)
	}
	if err := bulkVerifier.VerifyAndConsumeForCommand(createTicket, "gh pr create --title x --body y && echo pwned", ""); err == nil {
		t.Fatal("expected compound command to be rejected")
	}
	if err := bulkVerifier.VerifyAndConsumeForCommand(createTicket, "gh pr create --title x --body y --repo evil/other", ""); err == nil || !strings.Contains(err.Error(), "repository mismatch") {
		t.Fatalf("expected repository mismatch error, got: %v", err)
	}
}

func TestApprovalTicketGoldenParityVectors(t *testing.T) {
	const (
		repo     = "acme/gitpulse"
		oid      = "0123456789abcdef0123456789abcdef01234567"
		otherOID = "fedcba9876543210fedcba9876543210fedcba98"
	)
	items := []BulkPlanItem{
		{Number: 0, Action: "create"},
		{Number: 7, Action: "review"},
		{Number: 7, Action: "api_mutation", HeadOID: oid},
		{Number: 42, Action: "merge", HeadOID: oid, Method: "squash", DeleteBranch: true},
		{Number: 43, Action: "close", HeadOID: otherOID},
	}
	digest, err := ComputePlanDigest(repo, items)
	if err != nil {
		t.Fatalf("ComputePlanDigest: %v", err)
	}
	// Pin exact digest so Rust cross-language parity test asserts the identical hash.
	const wantDigest = "2756d572654802f68690a5891386de1b327a8e4c53b4df1b3cba74952d3a4da3"
	if digest != wantDigest {
		t.Logf("actual digest = %s", digest)
		t.Fatalf("ComputePlanDigest = %s, want %s", digest, wantDigest)
	}
	ticket := &ApprovalTicket{
		Version:    ApprovalTicketVersion,
		TicketID:   "tkt_0102030405060708",
		Nonce:      "00112233445566778899aabbccddeeff",
		Repo:       repo,
		PlanDigest: digest,
		Items:      items,
		IssuedAt:   "2026-12-27T12:00:00Z",
		ExpiresAt:  "2026-12-27T12:05:00Z",
		IssuedBy:   "human:waylode-desktop",
		KeyID:      "0123456789abcdef",
	}
	wantMsg := "waylode-approval-ticket-v1\n" +
		"version=1\n" +
		"ticket_id=tkt_0102030405060708\n" +
		"nonce=00112233445566778899aabbccddeeff\n" +
		"repo=acme/gitpulse\n" +
		"plan_digest=" + digest + "\n" +
		"issued_at=2026-12-27T12:00:00Z\n" +
		"expires_at=2026-12-27T12:05:00Z\n" +
		"issued_by=human:waylode-desktop\n" +
		"key_id=0123456789abcdef\n"
	if got := string(ticket.CanonicalSigningMessage()); got != wantMsg {
		t.Fatalf("CanonicalSigningMessage mismatch:\ngot:\n%s\nwant:\n%s", got, wantMsg)
	}
}
