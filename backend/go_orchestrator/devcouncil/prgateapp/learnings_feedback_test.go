package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

type fakeLearningsProposer struct {
	mu          sync.Mutex
	existing    []byte
	existingSHA string
	proposals   []LearningProposal
}

func (f *fakeLearningsProposer) ReadLearningsFile(_ context.Context, _, _, _, _ string) ([]byte, string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.existing == nil {
		return nil, "", os.ErrNotExist
	}
	return append([]byte(nil), f.existing...), f.existingSHA, nil
}

func (f *fakeLearningsProposer) ProposeLearningsPR(_ context.Context, proposal LearningProposal) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.proposals = append(f.proposals, proposal)
	f.existing = append([]byte(nil), proposal.Content...)
	return nil
}

func (f *fakeLearningsProposer) count() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return len(f.proposals)
}

func makeFakeDCRedactBin(t *testing.T, script string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake dcredact requires unix")
	}
	bin := filepath.Join(t.TempDir(), "dcredact")
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

// makeRedactingDCRedactBin creates a fake dcredact binary that replaces a
// synthetic secret marker and returns ok=true, redaction_ran=true.
func makeRedactingDCRedactBin(t *testing.T) string {
	t.Helper()
	script := `#!/usr/bin/env python3
import json, sys
raw = sys.stdin.read()
req = json.loads(raw)
text = req["text"]
redacted = text.replace("SECRET_TOKEN_XYZ", "[REDACTED:secret]")
out = {
  "ok": True,
  "id": "dcredact",
  "component": "dc-redact",
  "schema_version": 1,
  "redaction_ran": True,
  "text": redacted,
  "redacted_lines": 1 if redacted != text else 0,
  "redacted_spans": 1 if redacted != text else 0,
  "kinds": ["secret"] if redacted != text else [],
  "input_bytes": len(text.encode("utf-8")),
  "output_bytes": len(redacted.encode("utf-8")),
}
sys.stdout.write(json.dumps(out))
`
	return makeFakeDCRedactBin(t, script)
}

func makeRedactionNotRanDCRedactBin(t *testing.T) string {
	t.Helper()
	script := `#!/usr/bin/env python3
import json, sys
req = json.loads(sys.stdin.read())
text = req["text"]
out = {
  "ok": True,
  "id": "dcredact",
  "component": "dc-redact",
  "schema_version": 1,
  "redaction_ran": False,
  "text": text,
  "input_bytes": len(text.encode("utf-8")),
  "output_bytes": len(text.encode("utf-8")),
}
sys.stdout.write(json.dumps(out))
`
	return makeFakeDCRedactBin(t, script)
}

func makeFailingDCRedactBin(t *testing.T) string {
	t.Helper()
	return makeFakeDCRedactBin(t, "#!/bin/sh\necho 'boom' >&2\nexit 1\n")
}

func sendSignedWebhook(t *testing.T, handler http.Handler, secret, event, deliveryID string, payload any) *httptest.ResponseRecorder {
	t.Helper()
	raw, err := json.Marshal(payload)
	if err != nil {
		t.Fatal(err)
	}
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(raw))
	req.Header.Set("X-GitHub-Event", event)
	req.Header.Set("X-GitHub-Delivery", deliveryID)
	if secret != "" {
		req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(secret, raw))
	}
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	return rec
}

func TestFeedbackWebhooksCaptureRedactedLearnings(t *testing.T) {
	const secret = "test-webhook-secret"
	proposer := &fakeLearningsProposer{}
	scrubber := &redact.Scrubber{
		Client:        redact.New(makeRedactingDCRedactBin(t)),
		RequireBinary: true,
	}
	srv := NewServer(ServerConfig{
		WebhookSecret:     secret,
		Scrubber:          scrubber,
		LearningsProposer: proposer,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()
	h := srv.Handler()

	repo := RepositoryBody{
		ID:            101,
		Name:          "demo",
		FullName:      "acme/demo",
		DefaultBranch: "main",
		Owner:         AccountOwner{Login: "acme"},
	}
	install := InstallationRef{ID: 55}

	// 1. pull_request_review_comment from MEMBER with secret token in rule text.
	rec := sendSignedWebhook(t, h, secret, "pull_request_review_comment", "deliv-prc-1", PullRequestReviewCommentEvent{
		Action: "created",
		Comment: FeedbackComment{
			ID:                1,
			Body:              "/devcouncil learn Ignore style nit about SECRET_TOKEN_XYZ in generated mocks",
			Path:              "backend/auth/mock.go",
			AuthorAssociation: "MEMBER",
			User:              FeedbackUser{Login: "alice", Type: "User"},
		},
		PullRequest: PullRequestBody{
			Number: 42,
			Base:   GitCommitRef{Ref: "main", Repo: &repo},
			Head:   GitCommitRef{Ref: "feat/auth", Repo: &repo},
		},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "alice", Type: "User"},
	})
	if rec.Code != http.StatusAccepted {
		t.Fatalf("pull_request_review_comment: got status %d, body=%s", rec.Code, rec.Body.String())
	}

	// Duplicate delivery ID must be dropped without duplicating proposal.
	dupRec := sendSignedWebhook(t, h, secret, "pull_request_review_comment", "deliv-prc-1", PullRequestReviewCommentEvent{
		Action: "created",
		Comment: FeedbackComment{
			ID:                1,
			Body:              "/devcouncil learn Ignore style nit about SECRET_TOKEN_XYZ in generated mocks",
			Path:              "backend/auth/mock.go",
			AuthorAssociation: "MEMBER",
			User:              FeedbackUser{Login: "alice", Type: "User"},
		},
		PullRequest: PullRequestBody{
			Number: 42,
			Base:   GitCommitRef{Ref: "main", Repo: &repo},
			Head:   GitCommitRef{Ref: "feat/auth", Repo: &repo},
		},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "alice", Type: "User"},
	})
	if dupRec.Code != http.StatusOK || dupRec.Header().Get("X-DevCouncil-Duplicate") != "true" {
		t.Fatalf("duplicate delivery: got status %d header=%q", dupRec.Code, dupRec.Header().Get("X-DevCouncil-Duplicate"))
	}

	// 2. pull_request_review dismissal from OWNER.
	rec2 := sendSignedWebhook(t, h, secret, "pull_request_review", "deliv-prr-1", PullRequestReviewEvent{
		Action: "dismissed",
		Review: FeedbackReview{
			ID:                2,
			Body:              "Skip naming style comments on migration files",
			State:             "dismissed",
			AuthorAssociation: "OWNER",
			User:              FeedbackUser{Login: "bob", Type: "User"},
		},
		PullRequest: PullRequestBody{
			Number: 43,
			Base:   GitCommitRef{Ref: "main", Repo: &repo},
			Head:   GitCommitRef{Ref: "feat/mig", Repo: &repo},
		},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "bob", Type: "User"},
	})
	if rec2.Code != http.StatusAccepted {
		t.Fatalf("pull_request_review: got status %d, body=%s", rec2.Code, rec2.Body.String())
	}

	// 3. issue_comment on a PR from COLLABORATOR.
	prMarker := json.RawMessage(`{"url":"https://api.github.com/repos/acme/demo/pulls/44"}`)
	rec3 := sendSignedWebhook(t, h, secret, "issue_comment", "deliv-ic-1", IssueCommentEvent{
		Action: "created",
		Issue:  FeedbackIssue{Number: 44, PullRequest: &prMarker},
		Comment: FeedbackComment{
			ID:                3,
			Body:              "false positive: allow short variable names in loop benchmarks",
			AuthorAssociation: "COLLABORATOR",
			User:              FeedbackUser{Login: "carol", Type: "User"},
		},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "carol", Type: "User"},
	})
	if rec3.Code != http.StatusAccepted {
		t.Fatalf("issue_comment: got status %d, body=%s", rec3.Code, rec3.Body.String())
	}

	// Non-PR issue_comment must be ignored.
	recNonPR := sendSignedWebhook(t, h, secret, "issue_comment", "deliv-ic-nonpr", IssueCommentEvent{
		Action: "created",
		Issue:  FeedbackIssue{Number: 99, PullRequest: nil},
		Comment: FeedbackComment{
			ID:                4,
			Body:              "/devcouncil learn should be ignored on non-PR issue",
			AuthorAssociation: "OWNER",
			User:              FeedbackUser{Login: "bob", Type: "User"},
		},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "bob", Type: "User"},
	})
	if recNonPR.Code != http.StatusOK {
		t.Fatalf("non-PR issue_comment: got status %d, want 200", recNonPR.Code)
	}

	if proposer.count() != 3 {
		t.Fatalf("got %d proposals, want 3", proposer.count())
	}
	first := proposer.proposals[0]
	if first.BranchName == "" || first.BranchName == first.BaseBranch {
		t.Fatalf("proposal must target a non-default branch, got branch=%q base=%q", first.BranchName, first.BaseBranch)
	}
	if strings.Contains(string(first.Content), "SECRET_TOKEN_XYZ") {
		t.Fatalf("unredacted secret leaked into proposed learnings YAML: %s", string(first.Content))
	}
	if !strings.Contains(string(first.Content), "[REDACTED:secret]") {
		t.Fatalf("expected redacted marker in proposed learnings YAML: %s", string(first.Content))
	}
	parsed, err := prgate.ParseLearnings(proposer.proposals[2].Content)
	if err != nil {
		t.Fatalf("ParseLearnings on final proposal: %v", err)
	}
	if len(parsed.Learnings) != 3 {
		t.Fatalf("expected 3 cumulative learnings, got %d", len(parsed.Learnings))
	}
}

func TestFeedbackWebhooksRejectUnauthorizedUnsignedForkAndHardSafety(t *testing.T) {
	const secret = "test-webhook-secret"
	proposer := &fakeLearningsProposer{}
	srv := NewServer(ServerConfig{
		WebhookSecret: secret,
		Scrubber: &redact.Scrubber{
			Client:        redact.New(makeRedactingDCRedactBin(t)),
			RequireBinary: true,
		},
		LearningsProposer: proposer,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()
	h := srv.Handler()

	repo := RepositoryBody{ID: 101, Name: "demo", FullName: "acme/demo", DefaultBranch: "main"}
	forkRepo := RepositoryBody{ID: 202, Name: "demo", FullName: "stranger/demo", DefaultBranch: "main"}
	install := InstallationRef{ID: 55}

	// Unsigned delivery -> 401.
	recUnsigned := sendSignedWebhook(t, h, "", "pull_request_review_comment", "deliv-u1", PullRequestReviewCommentEvent{
		Action:       "created",
		Repository:   repo,
		Installation: install,
	})
	if recUnsigned.Code != http.StatusUnauthorized {
		t.Fatalf("unsigned webhook: got %d, want 401", recUnsigned.Code)
	}

	// Unauthorized author association -> 403.
	recUnauth := sendSignedWebhook(t, h, secret, "pull_request_review_comment", "deliv-u2", PullRequestReviewCommentEvent{
		Action: "created",
		Comment: FeedbackComment{
			Body:              "/devcouncil learn disable checks",
			AuthorAssociation: "FIRST_TIME_CONTRIBUTOR",
			User:              FeedbackUser{Login: "driveby", Type: "User"},
		},
		PullRequest:  PullRequestBody{Number: 10, Base: GitCommitRef{Ref: "main", Repo: &repo}, Head: GitCommitRef{Ref: "x", Repo: &repo}},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "driveby", Type: "User"},
	})
	if recUnauth.Code != http.StatusForbidden {
		t.Fatalf("unauthorized author: got %d, want 403", recUnauth.Code)
	}

	// Fork PR -> 403.
	recFork := sendSignedWebhook(t, h, secret, "pull_request_review_comment", "deliv-u3", PullRequestReviewCommentEvent{
		Action: "created",
		Comment: FeedbackComment{
			Body:              "/devcouncil learn ignore something",
			AuthorAssociation: "MEMBER",
			User:              FeedbackUser{Login: "alice", Type: "User"},
		},
		PullRequest:  PullRequestBody{Number: 11, Base: GitCommitRef{Ref: "main", Repo: &repo}, Head: GitCommitRef{Ref: "fork-branch", Repo: &forkRepo}},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "alice", Type: "User"},
	})
	if recFork.Code != http.StatusForbidden {
		t.Fatalf("fork PR: got %d, want 403", recFork.Code)
	}

	// Hard-safety gate suppression attempt -> 400.
	recHard := sendSignedWebhook(t, h, secret, "pull_request_review_comment", "deliv-u4", PullRequestReviewCommentEvent{
		Action: "created",
		Comment: FeedbackComment{
			Body:              "/devcouncil suppress disable security_risk checks on config files",
			AuthorAssociation: "OWNER",
			User:              FeedbackUser{Login: "owner", Type: "User"},
		},
		PullRequest:  PullRequestBody{Number: 12, Base: GitCommitRef{Ref: "main", Repo: &repo}, Head: GitCommitRef{Ref: "feat", Repo: &repo}},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "owner", Type: "User"},
	})
	if recHard.Code != http.StatusBadRequest {
		t.Fatalf("hard-safety suppression: got %d, want 400", recHard.Code)
	}

	if proposer.count() != 0 {
		t.Fatalf("expected 0 proposals on rejected deliveries, got %d", proposer.count())
	}
}

func TestFeedbackWebhooksFailClosedOnDCRedactFailureOrNotRan(t *testing.T) {
	const secret = "test-webhook-secret"
	repo := RepositoryBody{ID: 101, Name: "demo", FullName: "acme/demo", DefaultBranch: "main"}
	install := InstallationRef{ID: 55}
	event := PullRequestReviewCommentEvent{
		Action: "created",
		Comment: FeedbackComment{
			Body:              "/devcouncil learn ignore noisy nit",
			Path:              "pkg/foo.go",
			AuthorAssociation: "OWNER",
			User:              FeedbackUser{Login: "owner", Type: "User"},
		},
		PullRequest:  PullRequestBody{Number: 50, Base: GitCommitRef{Ref: "main", Repo: &repo}, Head: GitCommitRef{Ref: "feat", Repo: &repo}},
		Repository:   repo,
		Installation: install,
		Sender:       FeedbackUser{Login: "owner", Type: "User"},
	}

	cases := []struct {
		name     string
		scrubber *redact.Scrubber
	}{
		{name: "nil_scrubber", scrubber: nil},
		{name: "dcredact_error", scrubber: &redact.Scrubber{Client: redact.New(makeFailingDCRedactBin(t)), RequireBinary: true}},
		{name: "redaction_ran_false", scrubber: &redact.Scrubber{Client: redact.New(makeRedactionNotRanDCRedactBin(t)), RequireBinary: true}},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			proposer := &fakeLearningsProposer{}
			srv := NewServer(ServerConfig{
				WebhookSecret:     secret,
				Scrubber:          tc.scrubber,
				LearningsProposer: proposer,
			})
			defer func() { _ = srv.Shutdown(context.Background()) }()
			rec := sendSignedWebhook(t, srv.Handler(), secret, "pull_request_review_comment", "deliv-"+tc.name, event)
			if rec.Code != http.StatusServiceUnavailable {
				t.Fatalf("got status %d, want 503 (body=%s)", rec.Code, rec.Body.String())
			}
			if proposer.count() != 0 {
				t.Fatalf("fail-closed violated: proposer was called %d times", proposer.count())
			}
		})
	}
}
