package policy

import (
	"crypto/ed25519"
	"crypto/rand"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

const (
	ticketOID      = "0123456789abcdef0123456789abcdef01234567"
	ticketOtherOID = "fedcba9876543210fedcba9876543210fedcba98"
)

// useTicket signs items for acme/app and presents the ticket with command to a
// verifier that has not seen it before.
func useTicket(t *testing.T, items []BulkPlanItem, command, currentHead string) error {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	ticket, err := SignApprovalTicket(priv, "acme/app", items, "human:alice", time.Now(), time.Minute)
	if err != nil {
		t.Fatalf("SignApprovalTicket(%+v): %v", items, err)
	}
	return NewTicketVerifier([]ed25519.PublicKey{pub}, nil).VerifyAndConsumeForCommand(ticket, command, currentHead)
}

func planItem(action, method string) BulkPlanItem {
	return BulkPlanItem{Number: 7, Action: action, Method: method, HeadOID: ticketOID}
}

func TestApprovalTicketAuthorizesWhatWasSigned(t *testing.T) {
	squashAndDelete := planItem("merge", "squash")
	squashAndDelete.DeleteBranch = true
	for _, tc := range []struct {
		item    BulkPlanItem
		command string
	}{
		{BulkPlanItem{Action: "create"}, `gh pr create --title "Add it" --body 'costs $5; really' --base main --head feat --draft --repo acme/app`},
		{planItem("review", "approve"), "gh pr review 7 --approve --repo acme/app"},
		{planItem("review", "comment"), "gh pr review 7 -c -b 'Looks fine' -R acme/app"},
		{planItem("review", "request-changes"), "gh pr review 7 --request-changes --body=no --repo=acme/app"},
		{planItem("ready", ""), "gh pr ready 7 --repo acme/app"},
		{planItem("ready", "undo"), "gh pr ready 7 --undo --repo acme/app"},
		{planItem("reopen", ""), "gh pr reopen 7 --repo ACME/App"},
		{planItem("close", ""), "gh pr close https://github.com/acme/app/pull/7 --comment 'superseded by #8'"},
		{planItem("merge", ""), "gh pr merge 7 --merge --repo github.com/acme/app --match-head-commit " + ticketOID},
		{squashAndDelete, "gh pr merge 7 -s -d --repo acme/app --match-head-commit=" + ticketOID},
		// Doing less than was signed is allowed.
		{squashAndDelete, "gh pr merge 7 --squash --repo acme/app --match-head-commit " + ticketOID},
	} {
		if err := useTicket(t, []BulkPlanItem{tc.item}, tc.command, ""); err != nil {
			t.Errorf("%s: %v", tc.command, err)
		}
	}
}

func TestApprovalTicketRefusesWhatWasNotSigned(t *testing.T) {
	pin := " --match-head-commit " + ticketOID
	for _, tc := range []struct {
		name    string
		item    BulkPlanItem
		command string
		want    string // part of the error
	}{
		// Only the strictly scoped PR review `gh api` call is covered; other endpoints/flags are refused.
		{"api close with a review ticket", planItem("review", "comment"), "gh api -X PATCH repos/acme/app/pulls/7 -f state=closed", "not covered"},
		{"api merge with a merge ticket", planItem("merge", ""), "gh api -X PUT repos/acme/app/pulls/7/merge -f sha=" + ticketOID, "not covered"},

		{"approve with a comment ticket", planItem("review", "comment"), "gh pr review 7 --approve --repo acme/app", "method mismatch"},
		{"review of no kind", planItem("review", "comment"), "gh pr review 7 --repo acme/app", "method mismatch"},
		{"two kinds of review", planItem("review", "comment"), "gh pr review 7 --approve --comment --repo acme/app", "more than once"},
		{"undo with a ready ticket", planItem("ready", ""), "gh pr ready 7 --undo --repo acme/app", "method mismatch"},
		{"ready with an undo ticket", planItem("ready", "undo"), "gh pr ready 7 --repo acme/app", "method mismatch"},
		{"undo=false", planItem("ready", "undo"), "gh pr ready 7 --undo=false --repo acme/app", "without a value"},
		{"reopen with a close ticket", planItem("close", ""), "gh pr reopen 7 --repo acme/app", "not authorized"},
		{"other PR", planItem("close", ""), "gh pr close 8 --repo acme/app", "not authorized"},

		{"rebase with a squash ticket", planItem("merge", "squash"), "gh pr merge 7 --rebase --repo acme/app" + pin, "method mismatch"},
		{"merge with no method", planItem("merge", ""), "gh pr merge 7 --repo acme/app" + pin, "method mismatch"},
		{"admin", planItem("merge", ""), "gh pr merge 7 --merge --admin --repo acme/app" + pin, "not covered"},
		{"auto", planItem("merge", ""), "gh pr merge 7 --merge --auto --repo acme/app" + pin, "not covered"},
		{"joined short flags", planItem("merge", ""), "gh pr merge 7 -md --repo acme/app" + pin, "not covered"},
		{"merge deletes branch", planItem("merge", ""), "gh pr merge 7 --merge -d --repo acme/app" + pin, "deleting the branch"},
		{"close deletes branch", planItem("close", ""), "gh pr close 7 --delete-branch --repo acme/app", "deleting the branch"},
		{"two heads", planItem("merge", ""), "gh pr merge 7 --merge --repo acme/app" + pin + " --match-head-commit " + ticketOtherOID, "more than once"},
		{"short head", planItem("merge", ""), "gh pr merge 7 --merge --repo acme/app --match-head-commit 0123456", "full commit SHA"},

		{"no repository", planItem("close", ""), "gh pr close 7", "name its repository"},
		{"other --repo", planItem("close", ""), "gh pr close 7 --repo evil/other", "repository mismatch"},
		{"other URL", planItem("close", ""), "gh pr close https://github.com/evil/other/pull/7", "repository mismatch"},
		{"URL against --repo", planItem("close", ""), "gh pr close https://github.com/evil/other/pull/7 --repo acme/app", "two repositories"},
		{"--repo twice", planItem("close", ""), "gh pr close 7 -R acme/app --repo evil/other", "more than once"},
		{"other host", planItem("close", ""), "gh pr close 7 --repo ghe.evil.com/acme/app", "not an owner/repo"},
		{"GH_REPO", planItem("close", ""), "GH_REPO=evil/other gh pr close 7 --repo acme/app", "only a plain"},

		{"chained", planItem("close", ""), "gh pr close 7 --repo acme/app && gh pr merge 8", "one plain command"},
		{"second line", planItem("close", ""), "gh pr close 7 --repo acme/app\ngh pr merge 8", "one plain command"},
		{"sh -c", planItem("close", ""), "sh -c 'gh pr close 7 --repo acme/app && gh pr merge 8'", "only a plain"},
		{"substitution", planItem("close", ""), `gh pr close 7 --repo acme/app -c "$(gh pr merge 8)"`, "single quotes"},
		{"backticks", planItem("close", ""), "gh pr close 7 --repo acme/app -c \"`gh pr merge 8`\"", "single quotes"},
		{"process substitution", planItem("close", ""), "gh pr close 7 --repo acme/app -c <(gh pr merge 8)", "one plain command"},
		{"another gh", planItem("close", ""), "./gh pr close 7 --repo acme/app", "only a plain"},
		{"unclosed quote", planItem("close", ""), "gh pr close 7 --repo acme/app -c 'x", "unclosed"},

		{"create with a target", BulkPlanItem{Action: "create"}, "gh pr create feat --repo acme/app", "unexpected argument"},
		{"no PR named", planItem("close", ""), "gh pr close --repo acme/app", "concrete PR number"},
		{"branch as PR", planItem("close", ""), "gh pr close feat --repo acme/app", "concrete PR number"},
		{"two PRs", planItem("close", ""), "gh pr close 7 8 --repo acme/app", "unexpected argument"},
		{"verb without a ticket", planItem("close", ""), "gh pr edit 7 --repo acme/app", "cannot be authorized"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := useTicket(t, []BulkPlanItem{tc.item}, tc.command, "")
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("%s: got %v, want an error with %q", tc.command, err, tc.want)
			}
		})
	}
}

func TestApprovalTicketComparesTheCurrentHead(t *testing.T) {
	for _, tc := range []struct {
		item    BulkPlanItem
		command string
	}{
		{planItem("review", "approve"), "gh pr review 7 --approve --repo acme/app"},
		{planItem("ready", ""), "gh pr ready 7 --repo acme/app"},
		{planItem("close", ""), "gh pr close 7 --repo acme/app"},
		// The caller's head counts even when the command pins the signed one.
		{planItem("merge", ""), "gh pr merge 7 --merge --repo acme/app --match-head-commit " + ticketOID},
	} {
		if err := useTicket(t, []BulkPlanItem{tc.item}, tc.command, ticketOtherOID); err == nil || !strings.Contains(err.Error(), "head_oid mismatch") {
			t.Errorf("%s with a moved head: %v", tc.command, err)
		}
		if err := useTicket(t, []BulkPlanItem{tc.item}, tc.command, strings.ToUpper(ticketOID)); err != nil {
			t.Errorf("%s with the signed head: %v", tc.command, err)
		}
	}
	// A head the caller knows does not replace the pin gh itself enforces.
	if err := useTicket(t, []BulkPlanItem{planItem("merge", "")}, "gh pr merge 7 --merge --repo acme/app", ticketOID); err == nil {
		t.Error("a merge without --match-head-commit was authorized")
	}
}

func TestApprovalPlanRejectsUnclearItems(t *testing.T) {
	for name, item := range map[string]BulkPlanItem{
		"api_mutation with method": planItem("api_mutation", "approve"),
		"api_mutation without PR":  {Action: "api_mutation", HeadOID: ticketOID},
		"api_mutation bad head":    {Number: 7, Action: "api_mutation", HeadOID: "0123456"},
		"api_mutation deletes":     {Number: 7, Action: "api_mutation", HeadOID: ticketOID, DeleteBranch: true},
		"unknown action":           planItem("edit", ""),
		"review without kind":      planItem("review", ""),
		"unknown review":           planItem("review", "lgtm"),
		"unknown ready":            planItem("ready", "later"),
		"reopen with method":       planItem("reopen", "squash"),
		"review without head":      {Number: 7, Action: "review", Method: "approve"},
		"ready without head":       {Number: 7, Action: "ready"},
		"reopen without PR":        {Action: "reopen", HeadOID: ticketOID},
		"create with PR":           {Number: 7, Action: "create"},
		"create with head":         {Action: "create", HeadOID: ticketOID},
		"ready deletes":            {Number: 7, Action: "ready", HeadOID: ticketOID, DeleteBranch: true},
	} {
		if _, err := ComputePlanDigest("acme/app", []BulkPlanItem{item}); err == nil {
			t.Errorf("%s: the plan was accepted", name)
		}
	}
}

func TestApprovalTicketUsesEachItemOnce(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	// Two reviews of one PR: the second must be found past the first.
	ticket, err := SignApprovalTicket(priv, "acme/app", []BulkPlanItem{
		planItem("review", "comment"), planItem("review", "approve"),
	}, "human:alice", time.Now(), time.Minute)
	if err != nil {
		t.Fatalf("SignApprovalTicket: %v", err)
	}
	ledgerPath := filepath.Join(t.TempDir(), "nonces.json")
	for _, step := range []struct {
		command string
		replay  bool
	}{
		{"gh pr review 7 --approve --repo acme/app", false},
		{"gh pr review 7 --approve --repo acme/app", true},
		{"gh pr review 7 --comment --body hi --repo acme/app", false},
		{"gh pr review 7 --comment --body hi --repo acme/app", true},
	} {
		ledger, err := NewNonceLedger(ledgerPath)
		if err != nil {
			t.Fatalf("NewNonceLedger: %v", err)
		}
		err = NewTicketVerifier([]ed25519.PublicKey{pub}, ledger).VerifyAndConsumeForCommand(ticket, step.command, "")
		if step.replay && (err == nil || !strings.Contains(err.Error(), "replay")) {
			t.Fatalf("second %s: got %v, want a replay error", step.command, err)
		}
		if !step.replay && err != nil {
			t.Fatalf("%s: %v", step.command, err)
		}
	}
}

// The digests are part of the ticket format: another implementation has to
// compute the same ones. The first is what v1 produced before the later actions
// were added, so tickets already signed stay valid.
func TestApprovalPlanDigestVectors(t *testing.T) {
	mergeAndClose := []BulkPlanItem{
		{Number: 42, Action: "merge", HeadOID: ticketOID, Method: "squash", DeleteBranch: true},
		{Number: 43, Action: "close", HeadOID: ticketOtherOID},
	}
	for _, tc := range []struct {
		items []BulkPlanItem
		want  string
	}{
		{mergeAndClose, "a30a38cad685204953bcd9b9c2c8638cd77092bfbb21c895ddeb0aa8e255cec2"},
		{append(slices.Clone(mergeAndClose),
			BulkPlanItem{Action: "create"},
			planItem("review", "approve"),
			planItem("ready", ""),
			planItem("ready", "undo"),
			planItem("reopen", ""),
		), "e5e0a9761f8e82577abd099a186ddf31b9fdae43f0431099173509881d41a447"},
	} {
		got, err := ComputePlanDigest("acme/app", tc.items)
		if err != nil {
			t.Fatalf("ComputePlanDigest: %v", err)
		}
		if got != tc.want {
			t.Errorf("digest of %d items = %s, want %s", len(tc.items), got, tc.want)
		}
	}
}

func TestApprovalTicketAuthorizesScopedPRReviewAPIMutation(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	now := time.Now().UTC().Truncate(time.Second)
	item := BulkPlanItem{Number: 42, Action: "api_mutation", HeadOID: ticketOID}

	validCmd := `gh api --method POST -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28" repos/acme/gitpulse/pulls/42/reviews --input -`
	validCommands := []struct {
		name    string
		item    BulkPlanItem
		command string
		head    string
	}{
		{
			name:    "full headers",
			item:    item,
			command: validCmd,
			head:    ticketOID,
		},
		{
			name:    "with hostname",
			item:    item,
			command: validCmd + " --hostname ghe.example.com",
			head:    ticketOID,
		},
		{
			name:    "without optional headers",
			item:    item,
			command: "gh api --method POST repos/acme/gitpulse/pulls/42/reviews --input -",
			head:    "",
		},
		{
			name:    "inline comment review without pinned head",
			item:    BulkPlanItem{Number: 42, Action: "api_mutation"},
			command: validCmd,
			head:    "",
		},
		{
			name:    "case-insensitive repo match",
			item:    item,
			command: `gh api --method=POST --header="Accept: application/vnd.github+json" --header="X-GitHub-Api-Version: 2022-11-28" repos/ACME/GitPulse/pulls/42/reviews --input=-`,
			head:    strings.ToUpper(ticketOID),
		},
	}

	for _, tc := range validCommands {
		t.Run("accept/"+tc.name, func(t *testing.T) {
			ticket, err := SignApprovalTicket(priv, "acme/gitpulse", []BulkPlanItem{tc.item}, "human:alice", now, time.Minute)
			if err != nil {
				t.Fatalf("SignApprovalTicket: %v", err)
			}
			ledger, err := NewNonceLedger(filepath.Join(t.TempDir(), "nonces.json"))
			if err != nil {
				t.Fatalf("NewNonceLedger: %v", err)
			}
			v := NewTicketVerifier([]ed25519.PublicKey{pub}, ledger)
			if err := v.VerifyAndConsumeForCommand(ticket, tc.command, tc.head); err != nil {
				t.Fatalf("VerifyAndConsumeForCommand(%q): %v", tc.command, err)
			}
			if err := v.VerifyAndConsumeForCommand(ticket, tc.command, tc.head); err == nil || !strings.Contains(err.Error(), "replay") {
				t.Fatalf("replay of %q: got %v, want replay error", tc.command, err)
			}
		})
	}

	t.Run("reject/moved head_oid", func(t *testing.T) {
		ticket, err := SignApprovalTicket(priv, "acme/gitpulse", []BulkPlanItem{item}, "human:alice", now, time.Minute)
		if err != nil {
			t.Fatalf("SignApprovalTicket: %v", err)
		}
		err = NewTicketVerifier([]ed25519.PublicKey{pub}, nil).VerifyAndConsumeForCommand(ticket, validCmd, ticketOtherOID)
		if err == nil || !strings.Contains(err.Error(), "head_oid mismatch") {
			t.Fatalf("got %v, want head_oid mismatch", err)
		}
	})

	rejected := []struct {
		name    string
		command string
	}{
		{"wrong PR number", `gh api --method POST -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28" repos/acme/gitpulse/pulls/43/reviews --input -`},
		{"wrong repo", `gh api --method POST -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28" repos/evil/other/pulls/42/reviews --input -`},
		{"merge endpoint", `gh api --method POST repos/acme/gitpulse/pulls/42/merge --input -`},
		{"pull endpoint", `gh api --method POST repos/acme/gitpulse/pulls/42 --input -`},
		{"graphql endpoint", `gh api --method POST graphql --input -`},
		{"issue comments endpoint", `gh api --method POST repos/acme/gitpulse/issues/42/comments --input -`},
		{"wrong method PUT", `gh api --method PUT repos/acme/gitpulse/pulls/42/reviews --input -`},
		{"wrong method PATCH", `gh api --method PATCH repos/acme/gitpulse/pulls/42/reviews --input -`},
		{"wrong method GET", `gh api --method GET repos/acme/gitpulse/pulls/42/reviews --input -`},
		{"missing method", `gh api repos/acme/gitpulse/pulls/42/reviews --input -`},
		{"missing input", `gh api --method POST repos/acme/gitpulse/pulls/42/reviews`},
		{"file input instead of stdin", `gh api --method POST repos/acme/gitpulse/pulls/42/reviews --input /tmp/body.json`},
		{"field flag", `gh api --method POST repos/acme/gitpulse/pulls/42/reviews --input - -f event=APPROVE`},
		{"raw field flag", `gh api --method POST repos/acme/gitpulse/pulls/42/reviews --input - --field event=APPROVE`},
		{"short method flag -X", `gh api -X POST repos/acme/gitpulse/pulls/42/reviews --input -`},
		{"arbitrary header", `gh api --method POST -H "Authorization: Bearer secret" repos/acme/gitpulse/pulls/42/reviews --input -`},
		{"duplicate header", `gh api --method POST -H "Accept: application/vnd.github+json" -H "Accept: application/vnd.github+json" repos/acme/gitpulse/pulls/42/reviews --input -`},
		{"duplicate method", `gh api --method POST --method POST repos/acme/gitpulse/pulls/42/reviews --input -`},
		{"duplicate hostname", `gh api --method POST repos/acme/gitpulse/pulls/42/reviews --input - --hostname a.example.com --hostname b.example.com`},
		{"invalid hostname", `gh api --method POST repos/acme/gitpulse/pulls/42/reviews --input - --hostname "bad/host"`},
		{"extra positional arg", `gh api --method POST repos/acme/gitpulse/pulls/42/reviews extra --input -`},
	}

	for _, tc := range rejected {
		t.Run("reject/"+tc.name, func(t *testing.T) {
			ticket, err := SignApprovalTicket(priv, "acme/gitpulse", []BulkPlanItem{item}, "human:alice", now, time.Minute)
			if err != nil {
				t.Fatalf("SignApprovalTicket: %v", err)
			}
			if err := NewTicketVerifier([]ed25519.PublicKey{pub}, nil).VerifyAndConsumeForCommand(ticket, tc.command, ticketOID); err == nil {
				t.Fatalf("VerifyAndConsumeForCommand(%q) succeeded, want error", tc.command)
			}
		})
	}
}
