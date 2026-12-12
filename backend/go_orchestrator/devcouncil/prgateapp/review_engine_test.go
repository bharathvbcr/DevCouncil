package prgateapp

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prreview"
)

type fakeContextRunner struct {
	mu     sync.Mutex
	calls  []RunRequest
	bundle RunBundle
	err    error
}

func (f *fakeContextRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	b, err := f.RunWithContext(ctx, req)
	return b.Report, err
}

func (f *fakeContextRunner) RunWithContext(_ context.Context, req RunRequest) (RunBundle, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.bundle, f.err
}

type stubRouter struct {
	mu      sync.Mutex
	calls   []modelrouter.InvokeRequest
	handler func(req modelrouter.InvokeRequest) (modelrouter.InvokeResponse, error)
}

func (r *stubRouter) Route(in modelrouter.RouteInput) modelrouter.RouteDecision {
	return (modelrouter.RoutingPolicy{}).Decide(in)
}

func (r *stubRouter) Invoke(_ context.Context, req modelrouter.InvokeRequest) (modelrouter.InvokeResponse, error) {
	r.mu.Lock()
	r.calls = append(r.calls, req)
	r.mu.Unlock()
	return r.handler(req)
}

const reviewSampleDiff = `diff --git a/pkg/handler.go b/pkg/handler.go
--- a/pkg/handler.go
+++ b/pkg/handler.go
@@ -1,3 +1,5 @@
 package pkg
+func Serve(id string) string {
+	return "SELECT * FROM users WHERE id=" + id
+}
`

func TestCreateInstallationTokenRequestsExpandedPermissions(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}

	var gotPerms map[string]string
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body struct {
			Permissions map[string]string `json:"permissions"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Errorf("decode token request: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		gotPerms = body.Permissions
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusCreated)
		_, _ = w.Write([]byte(`{"token":"ghs_expanded_perms"}`))
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "4242",
		PrivateKey: privKey,
		APIBase:    ghSrv.URL,
		Now:        func() time.Time { return time.Unix(1_700_000_000, 0) },
	}
	tok, err := client.CreateInstallationToken(context.Background(), 777, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if tok != "ghs_expanded_perms" {
		t.Fatalf("unexpected token %q", tok)
	}
	want := map[string]string{
		"contents":      "read",
		"checks":        "write",
		"pull_requests": "write",
		"issues":        "write",
	}
	for k, v := range want {
		if gotPerms[k] != v {
			t.Fatalf("permission %q = %q, want %q (all=%+v)", k, gotPerms[k], v, gotPerms)
		}
	}
}

func TestPullRequestPostsStaticCheckRunAndMultiPersonaReviewWithBlast(t *testing.T) {
	gh := &fakeGitHub{}
	runner := &fakeContextRunner{
		bundle: RunBundle{
			Report: passingReport(),
			Diff:   reviewSampleDiff,
			Blast: &devmap.Blast{
				Complete: true,
				ChangedFiles: []devmap.BlastChangedFile{
					{Path: "pkg/handler.go", Status: "modified"},
				},
				Seeds: []devmap.BlastSeed{
					{FilePath: "pkg/handler.go", QualifiedName: "pkg.Serve", StartLine: 2, EndLine: 4},
				},
				Tests: []devmap.BlastTest{
					{Distance: 1, Path: "pkg/handler_test.go"},
				},
			},
		},
	}

	router := &stubRouter{
		handler: func(req modelrouter.InvokeRequest) (modelrouter.InvokeResponse, error) {
			var suggestions []map[string]any
			if req.Route.Persona == "security" {
				suggestions = []map[string]any{
					{
						"path":           "pkg/handler.go",
						"line":           3,
						"severity":       "blocker",
						"title":          "Use parameterized SQL query",
						"rationale":      "Avoid SQL injection via string concatenation.",
						"suggested_code": "\treturn db.Query(\"SELECT * FROM users WHERE id=$1\", id)",
					},
				}
			}
			out, _ := json.Marshal(map[string]any{
				"summary":     "Reviewed " + req.Route.Persona,
				"suggestions": suggestions,
			})
			return modelrouter.InvokeResponse{
				Text:    string(out),
				ModelID: "anthropic.claude-sonnet-4-20250514-v1:0",
				Tier:    modelrouter.TierFlex,
			}, nil
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		ReviewEngine:  &prreview.Orchestrator{Router: router},
	})
	defer srv.Shutdown(context.Background())

	payload := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, payload)
	rec := postWebhook(srv.Handler(), payload, sig, "deliv-pr-review-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d: %s", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	// 1. Static devcouncil/pr-gate Check Run was posted and concluded success.
	finals := gh.finalCheckRuns()
	if len(finals) != 1 || finals[0].Conclusion != "success" || finals[0].Name != CheckRunName {
		t.Fatalf("expected 1 passing static check run, got %+v", finals)
	}

	// 2. Sticky walkthrough comment with DevMap blast context was posted.
	if len(gh.issueComments) != 1 {
		t.Fatalf("expected 1 sticky walkthrough comment, got %d", len(gh.issueComments))
	}
	if !strings.HasPrefix(gh.issueComments[0].Body, prreview.StickyMarker) {
		t.Fatalf("missing sticky marker in walkthrough: %s", gh.issueComments[0].Body)
	}
	if !strings.Contains(gh.issueComments[0].Body, "pkg/handler_test.go") {
		t.Fatalf("missing DevMap affected test in walkthrough: %s", gh.issueComments[0].Body)
	}

	// 3. GitHub Pull Request Review with inline suggestion block was posted.
	if len(gh.reviews) != 1 {
		t.Fatalf("expected 1 pull request review, got %d", len(gh.reviews))
	}
	if len(gh.reviews[0].Comments) != 1 {
		t.Fatalf("expected 1 inline suggestion comment, got %d", len(gh.reviews[0].Comments))
	}
	c := gh.reviews[0].Comments[0]
	if c.Path != "pkg/handler.go" || c.Line != 3 || !strings.Contains(c.Body, "```suggestion\n") {
		t.Fatalf("unexpected inline suggestion comment: %+v", c)
	}
}

func TestSlashCommandReviewAndImproveAndAskAndBotLoopPrevention(t *testing.T) {
	gh := &fakeGitHub{}
	runner := &fakeContextRunner{
		bundle: RunBundle{
			Report: passingReport(),
			Diff:   reviewSampleDiff,
		},
	}
	router := &stubRouter{
		handler: func(req modelrouter.InvokeRequest) (modelrouter.InvokeResponse, error) {
			if req.Route.Trigger == modelrouter.TriggerSlashAsk {
				return modelrouter.InvokeResponse{
					Text:    "Parameterized queries prevent SQL injection on line 3.",
					ModelID: "anthropic.claude-sonnet-4-20250514-v1:0",
					Tier:    modelrouter.TierFlex,
				}, nil
			}
			out, _ := json.Marshal(map[string]any{
				"summary": "Improved " + req.Route.Persona,
				"suggestions": []map[string]any{
					{
						"path":           "pkg/handler.go",
						"line":           3,
						"severity":       "major",
						"title":          "Use bound parameter",
						"rationale":      "Replace concatenation with $1.",
						"suggested_code": "\treturn db.Query(\"SELECT * FROM users WHERE id=$1\", id)",
					},
				},
			})
			return modelrouter.InvokeResponse{
				Text:    string(out),
				ModelID: "anthropic.claude-sonnet-4-20250514-v1:0",
				Tier:    modelrouter.TierFlex,
			}, nil
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		ReviewEngine:  &prreview.Orchestrator{Router: router},
	})
	defer srv.Shutdown(context.Background())

	prMarker := json.RawMessage(`{"url":"https://api.github.com/repos/acme/widget/pulls/42"}`)

	// 1. Self-bot comment MUST be ignored (no loop).
	botPayload, _ := json.Marshal(IssueCommentEvent{
		Action: "created",
		Issue:  IssueBody{Number: 42, PullRequest: &prMarker},
		Comment: CommentBody{
			ID:   10,
			Body: "/review",
			User: AccountOwner{Login: DefaultBotLogin, Type: "Bot"},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Visibility: "public",
		},
		Installation: InstallationRef{ID: 777},
		Sender:       AccountOwner{Login: DefaultBotLogin, Type: "Bot"},
	})
	recBot := postWebhook(srv.Handler(), botPayload, ComputeWebhookSignature(testSecret, botPayload), "deliv-bot-1", "issue_comment")
	if recBot.Code != http.StatusOK || !strings.Contains(recBot.Body.String(), "ignored_bot") {
		t.Fatalf("expected bot comment to be ignored, got %d %s", recBot.Code, recBot.Body.String())
	}

	// 2. Human `/improve` issue_comment triggers review with inline suggestion.
	improvePayload, _ := json.Marshal(IssueCommentEvent{
		Action: "created",
		Issue:  IssueBody{Number: 42, Title: "Handler change", PullRequest: &prMarker},
		Comment: CommentBody{
			ID:   11,
			Body: "/improve focus on SQL safety",
			User: AccountOwner{Login: "alice", Type: "User"},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Visibility: "public",
		},
		Installation: InstallationRef{ID: 777},
		Sender:       AccountOwner{Login: "alice", Type: "User"},
	})
	recImprove := postWebhook(srv.Handler(), improvePayload, ComputeWebhookSignature(testSecret, improvePayload), "deliv-improve-1", "issue_comment")
	if recImprove.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for /improve, got %d: %s", recImprove.Code, recImprove.Body.String())
	}
	waitIdle(t, srv)
	if len(gh.reviews) != 1 || len(gh.reviews[0].Comments) == 0 {
		t.Fatalf("expected inline suggestion review from /improve, got %+v", gh.reviews)
	}

	// 3. Inline `pull_request_review_comment` `/ask` replies in-thread via flex inference.
	askPayload, _ := json.Marshal(PullRequestReviewCommentEvent{
		Action: "created",
		PullRequest: PullRequestBody{
			Number: 42,
			Title:  "Handler change",
			Base:   GitCommitRef{SHA: testBaseSHA},
			Head:   GitCommitRef{SHA: testHeadSHA},
		},
		Comment: CommentBody{
			ID:   22,
			Body: "/ask why is line 3 unsafe?",
			Path: "pkg/handler.go",
			Line: 3,
			User: AccountOwner{Login: "bob", Type: "User"},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Visibility: "public",
		},
		Installation: InstallationRef{ID: 777},
		Sender:       AccountOwner{Login: "bob", Type: "User"},
	})
	recAsk := postWebhook(srv.Handler(), askPayload, ComputeWebhookSignature(testSecret, askPayload), "deliv-ask-1", "pull_request_review_comment")
	if recAsk.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for /ask review comment, got %d: %s", recAsk.Code, recAsk.Body.String())
	}
	waitIdle(t, srv)
	if len(gh.reviewReplies) != 1 || gh.reviewReplies[0].CommentID != 22 {
		t.Fatalf("expected 1 review comment reply on comment 22, got %+v", gh.reviewReplies)
	}
	if !strings.Contains(gh.reviewReplies[0].Body, "SQL injection") {
		t.Fatalf("unexpected /ask reply body: %s", gh.reviewReplies[0].Body)
	}
}

func TestPrivateRepoSlashCommandFailsClosedBeforeBedrockWhenUnentitled(t *testing.T) {
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{
		result: EntitlementResult{Allowed: false, TierRequired: true, ReasonCode: "tier_required"},
	}
	router := &stubRouter{
		handler: func(req modelrouter.InvokeRequest) (modelrouter.InvokeResponse, error) {
			t.Errorf("Bedrock router MUST NOT be invoked when private repo is unentitled")
			return modelrouter.InvokeResponse{}, nil
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		ReviewEngine:  &prreview.Orchestrator{Router: router},
	})
	defer srv.Shutdown(context.Background())

	prMarker := json.RawMessage(`{"url":"https://api.github.com/repos/acme/secret-repo/pulls/7"}`)
	payload, _ := json.Marshal(IssueCommentEvent{
		Action: "created",
		Issue:  IssueBody{Number: 7, PullRequest: &prMarker},
		Comment: CommentBody{
			ID:   33,
			Body: "/review",
			User: AccountOwner{Login: "alice", Type: "User"},
		},
		Repository: RepositoryBody{
			ID: 99, Name: "secret-repo", FullName: "acme/secret-repo", Private: true, Visibility: "private",
			Owner: AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 777},
		Sender:       AccountOwner{Login: "alice", Type: "User"},
	})
	rec := postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), "deliv-priv-deny-1", "issue_comment")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(ent.calls) != 1 {
		t.Fatalf("expected 1 entitlement check, got %d", len(ent.calls))
	}
	if len(router.calls) != 0 {
		t.Fatalf("expected 0 Bedrock calls when unentitled, got %d", len(router.calls))
	}
	if len(gh.reviews) != 0 || len(gh.issueComments) != 0 {
		t.Fatalf("expected no GitHub review/comment egress when unentitled")
	}
}

func TestReviewEgressScrubberErrorFailsClosedWithoutPosting(t *testing.T) {
	gh := &fakeGitHub{}
	runner := &fakeContextRunner{
		bundle: RunBundle{
			Report: passingReport(),
			Diff:   reviewSampleDiff,
		},
	}
	router := &stubRouter{
		handler: func(req modelrouter.InvokeRequest) (modelrouter.InvokeResponse, error) {
			return modelrouter.InvokeResponse{
				Text:    "Leaked secret: ghp_abcdefghijklmnopqrstuvwxyz0123456789",
				ModelID: "anthropic.claude-sonnet-4-20250514-v1:0",
				Tier:    modelrouter.TierFlex,
			}, nil
		},
	}

	// RequireBinary=true with nil Client forces scrubber to error.
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		ReviewEngine:  &prreview.Orchestrator{Router: router},
		Scrubber:      &redact.Scrubber{RequireBinary: true},
	})
	defer srv.Shutdown(context.Background())

	prMarker := json.RawMessage(`{"url":"https://api.github.com/repos/acme/widget/pulls/42"}`)
	payload, _ := json.Marshal(IssueCommentEvent{
		Action: "created",
		Issue:  IssueBody{Number: 42, PullRequest: &prMarker},
		Comment: CommentBody{
			ID:   44,
			Body: "/ask what changed?",
			User: AccountOwner{Login: "alice", Type: "User"},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Visibility: "public",
		},
		Installation: InstallationRef{ID: 777},
		Sender:       AccountOwner{Login: "alice", Type: "User"},
	})
	rec := postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), "deliv-scrub-fail-1", "issue_comment")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(gh.issueComments) != 0 || len(gh.reviews) != 0 || len(gh.reviewReplies) != 0 {
		t.Fatalf("expected fail-closed scrubber error to block ALL GitHub review egress, got comments=%d reviews=%d replies=%d",
			len(gh.issueComments), len(gh.reviews), len(gh.reviewReplies))
	}
}
