package prgateapp

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/rsa"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prreview"
)

type fakeStage2Reviewer struct {
	mu     sync.Mutex
	calls  []Stage2ReviewRequest
	output *Stage2ReviewOutput
	err    error
}

func (f *fakeStage2Reviewer) Review(_ context.Context, req Stage2ReviewRequest) (*Stage2ReviewOutput, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.output, f.err
}

type fakeAutoFixPusher struct {
	mu    sync.Mutex
	calls []struct {
		token   string
		owner   string
		repo    string
		headRef string
		patch   prreview.AutoFixPatch
	}
}

func (f *fakeAutoFixPusher) PushAutoFix(_ context.Context, writeToken, owner, repo, headRef string, patch prreview.AutoFixPatch) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, struct {
		token   string
		owner   string
		repo    string
		headRef string
		patch   prreview.AutoFixPatch
	}{writeToken, owner, repo, headRef, patch})
	return nil
}

func TestStage1BaseRepoZeroLLMCalls(t *testing.T) {
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{result: EntitlementResult{Allowed: true, MeteredReviewAllowed: false}}
	runner := &fakeRunner{report: prgate.Report{Outcome: prgate.OutcomeSuccess}}
	reviewer := &fakeStage2Reviewer{}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
		Reviewer:      reviewer,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	payload := makePRPayload(t, true, "private")
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(payload))
	req.Header.Set("X-GitHub-Event", "pull_request")
	req.Header.Set("X-GitHub-Delivery", "deliv-base-stage1")
	req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(testSecret, payload))
	rec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}

	waitCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.WaitIdle(waitCtx); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}

	if len(gh.finalCheckRuns()) != 1 || gh.finalCheckRuns()[0].Conclusion != "success" {
		t.Fatalf("expected Stage 1 check run success, got %+v", gh.finalCheckRuns())
	}
	if len(reviewer.calls) != 0 {
		t.Fatalf("expected 0 Stage 2 LLM calls for base repo, got %d", len(reviewer.calls))
	}
	if len(gh.reviewCalls) != 0 || gh.writeTokenCalls != 0 {
		t.Fatalf("expected 0 inline reviews and 0 write tokens for base repo")
	}
}

func TestStage2MeteredReviewPostsInlineCommentsAndNonForkAutoFix(t *testing.T) {
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{result: EntitlementResult{
		Allowed:              true,
		MeteredReviewAllowed: true,
		AutoFixAllowed:       true,
		ReviewBudgetNanoUSD:  2_000_000_000,
	}}
	runner := &fakeRunner{report: prgate.Report{Outcome: prgate.OutcomeSuccess}}
	reviewer := &fakeStage2Reviewer{
		output: &Stage2ReviewOutput{
			Review: &prreview.ReviewResult{
				InlineComments: []prreview.InlineComment{
					{
						Path:     "auth/token.go",
						Line:     42,
						Side:     "RIGHT",
						Body:     "[security_auditor / blocker] Avoid hardcoded fallback secret",
						Severity: dc.SeverityBlocker,
						Persona:  "security_auditor",
					},
				},
			},
			AutoFix: &prreview.AutoFixResult{
				Verified:     true,
				RigorPassed:  true,
				DevMapPassed: true,
				Patch:        prreview.AutoFixPatch{CommitMessage: "fix: remove fallback secret"},
			},
		},
	}
	pusher := &fakeAutoFixPusher{}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
		Reviewer:      reviewer,
		AutoFixPusher: pusher,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	ev := PullRequestEvent{
		Action: "opened",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat/auth", Repo: &RepositoryBody{ID: 42, FullName: "acme/widget"}},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Private: true, Visibility: "private",
			CloneURL: "https://github.com/acme/widget.git",
			Owner:    AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 777},
	}
	payload, _ := json.Marshal(ev)
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(payload))
	req.Header.Set("X-GitHub-Event", "pull_request")
	req.Header.Set("X-GitHub-Delivery", "deliv-stage2-metered")
	req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(testSecret, payload))
	rec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}

	waitCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.WaitIdle(waitCtx); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}

	if len(reviewer.calls) != 1 {
		t.Fatalf("expected 1 Stage 2 review call, got %d", len(reviewer.calls))
	}
	if len(gh.reviewCalls) != 1 || gh.reviewCalls[0].Event != "COMMENT" || len(gh.reviewCalls[0].Comments) != 1 {
		t.Fatalf("expected 1 COMMENT inline review, got %+v", gh.reviewCalls)
	}
	if gh.writeTokenCalls != 1 {
		t.Fatalf("expected 1 separate short-lived write token call for verified non-fork auto-fix, got %d", gh.writeTokenCalls)
	}
	if len(pusher.calls) != 1 || pusher.calls[0].token != "ghs_test_short_lived_write_token" || pusher.calls[0].headRef != "feat/auth" {
		t.Fatalf("unexpected autofix push calls: %+v", pusher.calls)
	}

	// Fork PR must NEVER mint a write token or push auto-fix commits.
	ev.PullRequest.Head.Repo = &RepositoryBody{ID: 99999, FullName: "forker/widget"}
	forkPayload, _ := json.Marshal(ev)
	req2 := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(forkPayload))
	req2.Header.Set("X-GitHub-Event", "pull_request")
	req2.Header.Set("X-GitHub-Delivery", "deliv-stage2-fork")
	req2.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(testSecret, forkPayload))
	rec2 := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec2, req2)
	if err := srv.WaitIdle(waitCtx); err != nil {
		t.Fatalf("WaitIdle fork: %v", err)
	}
	if gh.writeTokenCalls != 1 || len(pusher.calls) != 1 {
		t.Fatalf("fork PR must not mint write token or push auto-fix: writeTokens=%d pushes=%d", gh.writeTokenCalls, len(pusher.calls))
	}
}

func TestHTTPGitHubClientInlineReviewAndWriteToken(t *testing.T) {
	priv, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	var gotPerms map[string]string
	var gotReviewEvent string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/app/installations/777/access_tokens":
			var body struct {
				Permissions map[string]string `json:"permissions"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			gotPerms = body.Permissions
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(map[string]string{"token": "ghs_write_tok"})
		case "/repos/acme/widget/pulls/42/reviews":
			var body PullRequestReviewRequest
			_ = json.NewDecoder(r.Body).Decode(&body)
			gotReviewEvent = body.Event
			w.WriteHeader(http.StatusOK)
			_ = json.NewEncoder(w).Encode(PullRequestReviewResponse{ID: 9001})
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	client := &HTTPGitHubClient{
		AppID:      "12345",
		PrivateKey: priv,
		APIBase:    srv.URL,
		HTTPClient: srv.Client(),
	}

	tok, err := client.CreateWriteInstallationToken(context.Background(), 777, "widget")
	if err != nil || tok != "ghs_write_tok" {
		t.Fatalf("CreateWriteInstallationToken: tok=%q err=%v", tok, err)
	}
	if len(gotPerms) != 1 || gotPerms["contents"] != "write" {
		t.Fatalf("expected strictly contents:write permissions, got %+v", gotPerms)
	}

	// Even if a caller passes Event: "APPROVE", CreatePullRequestReview forces "COMMENT".
	resp, err := client.CreatePullRequestReview(context.Background(), "ghs_tok", "acme", "widget", 42, PullRequestReviewRequest{
		Event: "APPROVE",
		Body:  "summary",
		Comments: []PullRequestReviewComment{
			{Path: "a.go", Line: 10, Side: "RIGHT", Body: "comment"},
		},
	})
	if err != nil || resp.ID != 9001 {
		t.Fatalf("CreatePullRequestReview: resp=%+v err=%v", resp, err)
	}
	if gotReviewEvent != "COMMENT" {
		t.Fatalf("expected Event forced to COMMENT, got %q", gotReviewEvent)
	}
}

// TestStage2ReviewUsesReviewOnlyInstallationToken pins that the Stage 2
// inline review is posted with the separate pull_requests:write review token
// (CreateReviewInstallationToken), never with the job token, which stays
// pull_requests:read (TestCreateInstallationTokenRemainsStrictlyReadOnlyContents
// pins the permissions each token asks for). When the review token cannot be
// minted, no review is posted.
func TestStage2ReviewUsesReviewOnlyInstallationToken(t *testing.T) {
	const jobToken = "ghs_test_job_token_pull_requests_read"
	const reviewToken = "ghs_test_short_lived_review_token"

	run := func(t *testing.T, gh *fakeGitHub, delivery string) *fakeRunner {
		t.Helper()
		ent := &fakeEntitlement{result: EntitlementResult{
			Allowed:              true,
			MeteredReviewAllowed: true,
			ReviewBudgetNanoUSD:  2_000_000_000,
		}}
		runner := &fakeRunner{report: prgate.Report{Outcome: prgate.OutcomeSuccess}}
		reviewer := &fakeStage2Reviewer{
			output: &Stage2ReviewOutput{
				Review: &prreview.ReviewResult{
					InlineComments: []prreview.InlineComment{{
						Path: "auth/token.go", Line: 42, Side: "RIGHT",
						Body:     "[security_auditor / blocker] Avoid hardcoded fallback secret",
						Severity: dc.SeverityBlocker, Persona: "security_auditor",
					}},
				},
			},
		}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        gh,
			Entitlements:  ent,
			Runner:        runner,
			Reviewer:      reviewer,
		})
		defer func() { _ = srv.Shutdown(context.Background()) }()

		ev := PullRequestEvent{
			Action: "opened",
			Number: 42,
			PullRequest: PullRequestBody{
				Number: 42,
				State:  "open",
				Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
				Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat/auth", Repo: &RepositoryBody{ID: 42, FullName: "acme/widget"}},
			},
			Repository: RepositoryBody{
				ID: 42, Name: "widget", FullName: "acme/widget", Private: true, Visibility: "private",
				CloneURL: "https://github.com/acme/widget.git",
				Owner:    AccountOwner{ID: 1001, Login: "acme"},
			},
			Installation: InstallationRef{ID: 777},
		}
		payload, _ := json.Marshal(ev)
		req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(payload))
		req.Header.Set("X-GitHub-Event", "pull_request")
		req.Header.Set("X-GitHub-Delivery", delivery)
		req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(testSecret, payload))
		rec := httptest.NewRecorder()
		srv.Handler().ServeHTTP(rec, req)
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := srv.WaitIdle(waitCtx); err != nil {
			t.Fatalf("WaitIdle: %v", err)
		}
		if len(reviewer.calls) != 1 {
			t.Fatalf("expected 1 Stage 2 review call, got %d", len(reviewer.calls))
		}
		return runner
	}

	t.Run("review posted with the review token", func(t *testing.T) {
		gh := &fakeGitHub{tokenToReturn: jobToken}
		runner := run(t, gh, "deliv-stage2-review-token")
		gh.mu.Lock()
		defer gh.mu.Unlock()
		if gh.reviewTokenCalls != 1 {
			t.Fatalf("expected exactly 1 review token mint, got %d", gh.reviewTokenCalls)
		}
		if len(gh.reviewCalls) != 1 || len(gh.reviewCallTokens) != 1 {
			t.Fatalf("expected 1 posted review, got %+v", gh.reviewCalls)
		}
		if got := gh.reviewCallTokens[0]; got != reviewToken {
			t.Fatalf("review posted with token %q, want the review-only token %q (never the job token)", got, reviewToken)
		}
		runner.mu.Lock()
		defer runner.mu.Unlock()
		if len(runner.calls) != 1 || runner.calls[0].InstallToken != jobToken {
			t.Fatalf("the analysis run must get the job token, got %+v", runner.calls)
		}
		if gh.writeTokenCalls != 0 {
			t.Fatalf("no auto-fix was entitled, so no write token may be minted, got %d", gh.writeTokenCalls)
		}
	})

	t.Run("no review when the review token cannot be minted", func(t *testing.T) {
		gh := &fakeGitHub{tokenToReturn: jobToken, reviewTokenErr: errReviewTokenDenied}
		run(t, gh, "deliv-stage2-review-token-denied")
		gh.mu.Lock()
		defer gh.mu.Unlock()
		if gh.reviewTokenCalls != 1 {
			t.Fatalf("expected 1 review token attempt, got %d", gh.reviewTokenCalls)
		}
		if len(gh.reviewCalls) != 0 {
			t.Fatalf("no review may be posted without the review token, got %+v (tokens %q)", gh.reviewCalls, gh.reviewCallTokens)
		}
	})
}

var errReviewTokenDenied = errors.New("review token denied")
