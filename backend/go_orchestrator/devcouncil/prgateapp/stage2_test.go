package prgateapp

import (
	"bufio"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/rsa"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

type fakeWorkspaceRunner struct {
	mu           sync.Mutex
	calls        []RunRequest
	report       prgate.Report
	checkoutPath string
	err          error
	cleanups     int
}

func (f *fakeWorkspaceRunner) Run(_ context.Context, req RunRequest) (prgate.Report, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.report, f.err
}

func (f *fakeWorkspaceRunner) RunWithWorkspace(_ context.Context, req RunRequest) (prgate.Report, string, func(), error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	if f.err != nil {
		return prgate.Report{}, "", nil, f.err
	}
	return f.report, f.checkoutPath, func() {
		f.mu.Lock()
		f.cleanups++
		f.mu.Unlock()
	}, nil
}

type fakeSidecar struct {
	mu     sync.Mutex
	calls  []SidecarReviewRequest
	result SidecarReviewResult
	err    error
}

func (f *fakeSidecar) ReviewPR(_ context.Context, req SidecarReviewRequest) (SidecarReviewResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	if f.err != nil {
		return SidecarReviewResult{}, f.err
	}
	res := f.result
	if res.ReviewedHeadSHA == "" {
		res.ReviewedHeadSHA = req.HeadSHA
	}
	return res, nil
}

type fakeAutoFixPusher struct {
	mu        sync.Mutex
	calls     []AutoFixPushRequest
	commitSHA string
	err       error
}

func (f *fakeAutoFixPusher) PushAutoFix(_ context.Context, req AutoFixPushRequest) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	if f.err != nil {
		return "", f.err
	}
	if f.commitSHA != "" {
		return f.commitSHA, nil
	}
	return "3333333333333333333333333333333333333333", nil
}

func makeSignedReviewRecord(t *testing.T, headSHA string) (dc.ReviewRecord, string) {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}
	rec := dc.ReviewRecord{
		Schema:                dc.ReviewRecordSchema,
		TaskID:                "pr-acme-widget-42",
		AcceptanceCriterionID: "ac-pr-review",
		SubjectHash:           "tree-sha256:" + strings.Repeat("a", 64),
		CriterionSHA256:       strings.Repeat("b", 64),
		Harness:               "manvi-serve/work.review.pr",
		Rubric: dc.ReviewRubric{
			Path:   "devcouncil/pr-review-rubric.md",
			SHA256: strings.Repeat("c", 64),
		},
		Isolation: dc.ReviewIsolation{
			Probe:  dc.IsolationPassed,
			Detail: "isolated read-only context for " + headSHA,
		},
		Reviewers: []dc.ReviewerRun{
			{ID: "r1", Persona: "security-auditor", Model: "anthropic.claude-sonnet-4-20250514-v1:0", Status: dc.ReviewerCompleted},
			{ID: "r2", Persona: "correctness-engineer", Model: "anthropic.claude-sonnet-4-20250514-v1:0", Status: dc.ReviewerCompleted},
		},
		Findings: []dc.ReviewFinding{},
	}
	if err := rec.Sign("manvi-test-key", priv); err != nil {
		t.Fatalf("sign review record: %v", err)
	}
	return rec, base64.StdEncoding.EncodeToString(pub)
}

func makePRPayloadWithHead(t *testing.T, private bool, visibility, action, headSHA, headRef, headRepoFullName string) []byte {
	t.Helper()
	var headRepo *RepositoryBody
	if headRepoFullName != "" {
		headRepo = &RepositoryBody{FullName: headRepoFullName}
	}
	ev := PullRequestEvent{
		Action: action,
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: headSHA, Ref: headRef, Repo: headRepo},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    private,
			Visibility: visibility,
			CloneURL:   "https://github.com/acme/widget.git",
			Owner: AccountOwner{
				ID:    1001,
				Login: "acme",
				Type:  "Organization",
			},
		},
		Installation: InstallationRef{ID: 777},
	}
	b, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal payload: %v", err)
	}
	return b
}

func postStage2Webhook(t *testing.T, srv *Server, deliveryID string, payload []byte) *httptest.ResponseRecorder {
	t.Helper()
	return postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), deliveryID, "pull_request")
}

func TestStage1RunsWithZeroSidecarForBaseSubscription(t *testing.T) {
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{
		result: EntitlementResult{
			Allowed:              true,
			StaticChecksAllowed:  true,
			AgenticReviewAllowed: false,
			MaxRunSpendNanoUSD:   0,
		},
	}
	runner := &fakeWorkspaceRunner{
		checkoutPath: t.TempDir(),
		report:       passingReport(),
	}
	sidecar := &fakeSidecar{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
		Sidecar:       sidecar,
		WorkerCount:   1,
		QueueCapacity: 4,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	rec := postStage2Webhook(t, srv, "delivery-base-1", makePRPayloadWithHead(t, true, "private", "opened", testHeadSHA, "feat/base", "acme/widget"))
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d: %s", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	if len(sidecar.calls) != 0 {
		t.Fatalf("expected zero sidecar calls for base subscription, got %d", len(sidecar.calls))
	}
	if len(gh.reviewCalls) != 0 {
		t.Fatalf("expected zero PR review mutations for base subscription, got %d", len(gh.reviewCalls))
	}
	if len(gh.scopedPerms) != 0 {
		t.Fatalf("expected zero scoped write tokens for base subscription, got %+v", gh.scopedPerms)
	}
	finals := gh.finalCheckRuns()
	if len(finals) != 1 || finals[0].Conclusion != "success" {
		t.Fatalf("expected 1 successful Stage 1 Check Run, got %+v", finals)
	}
}

// syntheticGitHubToken constructs a synthetic GitHub-shaped token at runtime
// without embedding a static PAT literal that trips secret scanners.
func syntheticGitHubToken(suffix string) string {
	return strings.Join([]string{"gh" + "p", suffix}, "_")
}

func TestStage2MeteredReviewPublishesScrubbedInlineComments(t *testing.T) {
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{
		result: EntitlementResult{
			Allowed:              true,
			StaticChecksAllowed:  true,
			AgenticReviewAllowed: true,
			MaxRunSpendNanoUSD:   250_000_000,
		},
	}
	runner := &fakeWorkspaceRunner{
		checkoutPath: t.TempDir(),
		report:       passingReport(),
	}
	fakePAT := syntheticGitHubToken("1234567890abcdefghijklmnopqrstuvwxyz")
	signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
	sidecar := &fakeSidecar{
		result: SidecarReviewResult{
			OK:               true,
			ReviewRecord:     signedRec,
			SigningPublicKey: pubKey,
			ReviewedHeadSHA:  testHeadSHA,
			Summary:          "2 independent personas reviewed pkg/auth.go",
			Comments: []SidecarInlineComment{
				{
					Path:     "pkg/auth.go",
					Line:     42,
					Side:     "RIGHT",
					Severity: "high",
					Persona:  "security-auditor",
					Body:     "Avoid hardcoded credential " + fakePAT + " in handler.",
				},
			},
			Budget: SidecarBudgetSummary{
				CeilingNanoUSD: 250_000_000,
				SettledNanoUSD: 4_200_000,
				SettledCalls:   2,
				InferenceTier:  "flex",
			},
		},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
		Sidecar:       sidecar,
		WorkerCount:   1,
		QueueCapacity: 4,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	rec := postStage2Webhook(t, srv, "delivery-metered-1", makePRPayloadWithHead(t, true, "private", "opened", testHeadSHA, "feat/metered", "acme/widget"))
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d: %s", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	if len(sidecar.calls) != 1 {
		t.Fatalf("expected 1 sidecar call, got %d", len(sidecar.calls))
	}
	if sidecar.calls[0].BudgetEnvelope.MaxSpendNanoUSD != 250_000_000 {
		t.Fatalf("expected budget ceiling 250_000_000, got %d", sidecar.calls[0].BudgetEnvelope.MaxSpendNanoUSD)
	}
	if len(gh.scopedPerms) != 1 {
		t.Fatalf("expected 1 scoped token for inline review, got %+v", gh.scopedPerms)
	}
	if gh.scopedPerms[0].PullRequests != "write" || gh.scopedPerms[0].Contents != "read" {
		t.Fatalf("expected pull_requests:write + contents:read, got %+v", gh.scopedPerms[0])
	}
	if len(gh.reviewCalls) != 1 {
		t.Fatalf("expected 1 PR review call, got %d", len(gh.reviewCalls))
	}
	rev := gh.reviewCalls[0]
	if rev.Event != "COMMENT" {
		t.Fatalf("expected non-merging COMMENT review event, got %q", rev.Event)
	}
	if len(rev.Comments) != 1 {
		t.Fatalf("expected 1 inline comment, got %d", len(rev.Comments))
	}
	if strings.Contains(rev.Comments[0].Body, fakePAT) {
		t.Fatalf("expected dcredact scrubber to redact secret token in inline comment, got: %s", rev.Comments[0].Body)
	}
	if !strings.Contains(rev.Comments[0].Body, "[REDACTED") {
		t.Fatalf("expected [REDACTED...] marker in scrubbed inline comment, got: %s", rev.Comments[0].Body)
	}
	finals := gh.finalCheckRuns()
	if len(finals) != 1 || finals[0].Conclusion != "success" {
		t.Fatalf("expected completed Stage 1 Check Run, got %+v", finals)
	}
	if !strings.Contains(finals[0].Output.Summary, "Metered multi-persona review published") {
		t.Fatalf("expected Stage 2 summary note appended to Check Run, got: %s", finals[0].Output.Summary)
	}
}

func TestStage2IncrementalRePushPassesLastReviewedSHA(t *testing.T) {
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{
		result: EntitlementResult{
			Allowed:              true,
			StaticChecksAllowed:  true,
			AgenticReviewAllowed: true,
			MaxRunSpendNanoUSD:   100_000_000,
		},
	}
	runner := &fakeWorkspaceRunner{
		checkoutPath: t.TempDir(),
		report:       passingReport(),
	}
	signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
	sidecar := &fakeSidecar{
		result: SidecarReviewResult{
			OK:               true,
			ReviewRecord:     signedRec,
			SigningPublicKey: pubKey,
			Summary:          "ok",
		},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
		Sidecar:       sidecar,
		WorkerCount:   1,
		QueueCapacity: 4,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	head1 := testHeadSHA
	head2 := "4444444444444444444444444444444444444444"

	rec1 := postStage2Webhook(t, srv, "delivery-inc-1", makePRPayloadWithHead(t, true, "private", "opened", head1, "feat/inc", "acme/widget"))
	if rec1.Code != http.StatusAccepted {
		t.Fatalf("first webhook failed: %d", rec1.Code)
	}
	waitIdle(t, srv)

	rec2 := postStage2Webhook(t, srv, "delivery-inc-2", makePRPayloadWithHead(t, true, "private", "synchronize", head2, "feat/inc", "acme/widget"))
	if rec2.Code != http.StatusAccepted {
		t.Fatalf("second webhook failed: %d", rec2.Code)
	}
	waitIdle(t, srv)

	if len(sidecar.calls) != 2 {
		t.Fatalf("expected 2 sidecar calls, got %d", len(sidecar.calls))
	}
	if sidecar.calls[0].LastReviewedSHA != "" {
		t.Fatalf("expected empty LastReviewedSHA on first run, got %q", sidecar.calls[0].LastReviewedSHA)
	}
	if sidecar.calls[1].LastReviewedSHA != head1 {
		t.Fatalf("expected LastReviewedSHA=%s on re-push, got %q", head1, sidecar.calls[1].LastReviewedSHA)
	}
}

func TestStage2OptInAutoFixNonForkVsFork(t *testing.T) {
	t.Run("non_fork_mints_separate_contents_write_and_pushes", func(t *testing.T) {
		gh := &fakeGitHub{}
		ent := &fakeEntitlement{
			result: EntitlementResult{
				Allowed:              true,
				StaticChecksAllowed:  true,
				AgenticReviewAllowed: true,
				AutoFixAllowed:       true,
				MaxRunSpendNanoUSD:   200_000_000,
			},
		}
		runner := &fakeWorkspaceRunner{
			checkoutPath: t.TempDir(),
			report:       passingReport(),
		}
		signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
		sidecar := &fakeSidecar{
			result: SidecarReviewResult{
				OK:               true,
				ReviewRecord:     signedRec,
				SigningPublicKey: pubKey,
				ReviewedHeadSHA:  testHeadSHA,
				Summary:          "verified autofix ready",
				AutoFix: &SidecarAutoFixResult{
					Requested:     true,
					Verified:      true,
					PatchDiff:     "diff --git a/pkg/fix.go b/pkg/fix.go\n--- a/pkg/fix.go\n+++ b/pkg/fix.go\n",
					CommitMessage: "fix: apply verified review fix",
				},
			},
		}
		pusher := &fakeAutoFixPusher{}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        gh,
			Entitlements:  ent,
			Runner:        runner,
			Sidecar:       sidecar,
			AutoFixPusher: pusher,
			WorkerCount:   1,
			QueueCapacity: 4,
		})
		defer func() { _ = srv.Shutdown(context.Background()) }()

		rec := postStage2Webhook(t, srv, "delivery-autofix-nonfork", makePRPayloadWithHead(t, true, "private", "opened", testHeadSHA, "feat/fix", "acme/widget"))
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)

		if len(pusher.calls) != 1 {
			t.Fatalf("expected 1 auto-fix push, got %d", len(pusher.calls))
		}
		if pusher.calls[0].HeadRef != "feat/fix" {
			t.Fatalf("expected head ref feat/fix, got %q", pusher.calls[0].HeadRef)
		}
		sawContentsWrite := false
		for _, p := range gh.scopedPerms {
			if p.Contents == "write" {
				sawContentsWrite = true
				if p.PullRequests != "" || p.Checks != "" {
					t.Fatalf("auto-fix token must be strictly scoped to contents:write only, got %+v", p)
				}
			}
		}
		if !sawContentsWrite {
			t.Fatalf("expected separate contents:write token for auto-fix, got %+v", gh.scopedPerms)
		}
	})

	t.Run("fork_pr_never_requests_contents_write_or_pushes", func(t *testing.T) {
		gh := &fakeGitHub{}
		ent := &fakeEntitlement{
			result: EntitlementResult{
				Allowed:              true,
				StaticChecksAllowed:  true,
				AgenticReviewAllowed: true,
				AutoFixAllowed:       true,
				MaxRunSpendNanoUSD:   200_000_000,
			},
		}
		runner := &fakeWorkspaceRunner{
			checkoutPath: t.TempDir(),
			report:       passingReport(),
		}
		signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
		sidecar := &fakeSidecar{
			result: SidecarReviewResult{
				OK:               true,
				ReviewRecord:     signedRec,
				SigningPublicKey: pubKey,
				ReviewedHeadSHA:  testHeadSHA,
				Summary:          "fork review only",
				AutoFix: &SidecarAutoFixResult{
					Requested: true,
					Verified:  true,
					PatchDiff: "diff --git a/pkg/fix.go b/pkg/fix.go\n",
				},
			},
		}
		pusher := &fakeAutoFixPusher{}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        gh,
			Entitlements:  ent,
			Runner:        runner,
			Sidecar:       sidecar,
			AutoFixPusher: pusher,
			WorkerCount:   1,
			QueueCapacity: 4,
		})
		defer func() { _ = srv.Shutdown(context.Background()) }()

		rec := postStage2Webhook(t, srv, "delivery-autofix-fork", makePRPayloadWithHead(t, true, "private", "opened", testHeadSHA, "feat/fork-fix", "external-contributor/widget"))
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)

		if len(pusher.calls) != 0 {
			t.Fatalf("expected zero auto-fix pushes on fork PR, got %d", len(pusher.calls))
		}
		for _, p := range gh.scopedPerms {
			if p.Contents == "write" {
				t.Fatalf("fork PR must NEVER request contents:write token, got %+v", p)
			}
		}
		if len(sidecar.calls) != 1 || (sidecar.calls[0].AutoFix != nil && (sidecar.calls[0].AutoFix.Enabled || !sidecar.calls[0].AutoFix.IsFork)) {
			t.Fatalf("fork PR must not enable sidecar AutoFix, got %+v", sidecar.calls)
		}
	})
}

func TestStage2SidecarFailurePreservesStage1CheckRun(t *testing.T) {
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{
		result: EntitlementResult{
			Allowed:              true,
			StaticChecksAllowed:  true,
			AgenticReviewAllowed: true,
			MaxRunSpendNanoUSD:   100_000_000,
		},
	}
	runner := &fakeWorkspaceRunner{
		checkoutPath: t.TempDir(),
		report:       passingReport(),
	}
	leakedToken := syntheticGitHubToken("secretShouldNeverLeakToCheckRun123456")
	sidecar := &fakeSidecar{
		err: errors.New("budget exhausted: " + leakedToken),
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
		Sidecar:       sidecar,
		WorkerCount:   1,
		QueueCapacity: 4,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	rec := postStage2Webhook(t, srv, "delivery-sidecar-err", makePRPayloadWithHead(t, true, "private", "opened", testHeadSHA, "feat/fail", "acme/widget"))
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected Stage 1 Check Run to still be published on Stage 2 failure, got %d", len(finals))
	}
	if finals[0].Status != "completed" || finals[0].Conclusion != "success" {
		t.Fatalf("expected completed/success Stage 1 Check Run, got %+v", finals[0])
	}
	if strings.Contains(finals[0].Output.Summary, leakedToken) {
		t.Fatalf("Stage 2 error secret leaked into Check Run summary: %s", finals[0].Output.Summary)
	}
}

func shortTestSocketPath(t *testing.T) string {
	t.Helper()
	dir, err := os.MkdirTemp("", "dc-s-*")
	if err != nil {
		t.Fatalf("create short socket temp dir: %v", err)
	}
	if err := os.Chmod(dir, 0o700); err != nil {
		_ = os.RemoveAll(dir)
		t.Fatalf("chmod short socket temp dir: %v", err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	return filepath.Join(dir, "s.sock")
}

func TestUnixSocketSidecarClientRoundTrip(t *testing.T) {
	sockPath := shortTestSocketPath(t)
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen unix socket: %v", err)
	}
	defer ln.Close()

	signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
	var receivedReq SidecarReviewRequest
	done := make(chan struct{})
	go func() {
		defer close(done)
		conn, acceptErr := ln.Accept()
		if acceptErr != nil {
			return
		}
		defer conn.Close()
		scanner := bufio.NewScanner(conn)
		enc := json.NewEncoder(conn)
		for scanner.Scan() {
			var frame struct {
				ID     string          `json:"id"`
				Op     string          `json:"op"`
				Params json.RawMessage `json:"params"`
			}
			if err := json.Unmarshal(scanner.Bytes(), &frame); err != nil {
				return
			}
			switch frame.Op {
			case "hello":
				_ = enc.Encode(map[string]any{
					"id":     frame.ID,
					"ok":     true,
					"result": map[string]any{"protocol": 1},
				})
			case OpWorkReviewPR:
				_ = json.Unmarshal(frame.Params, &receivedReq)
				_ = enc.Encode(map[string]any{
					"id": frame.ID,
					"ok": true,
					"result": SidecarReviewResult{
						OK:               true,
						ReviewRecord:     signedRec,
						SigningPublicKey: pubKey,
						ReviewedHeadSHA:  receivedReq.HeadSHA,
						Summary:          "unix socket round-trip verified",
						Comments: []SidecarInlineComment{
							{Path: "pkg/a.go", Line: 10, Severity: "medium", Persona: "correctness", Body: "Check nil guard."},
						},
					},
				})
				return
			}
		}
	}()

	client := &UnixSocketSidecarClient{
		SocketPath: sockPath,
		Timeout:    5 * time.Second,
	}
	res, err := client.ReviewPR(context.Background(), SidecarReviewRequest{
		CheckoutPath: t.TempDir(),
		BaseSHA:      testBaseSHA,
		HeadSHA:      testHeadSHA,
		Repository:   "acme/widget",
		PullNumber:   42,
		BudgetEnvelope: SidecarBudgetEnvelope{
			MaxSpendNanoUSD: 50_000_000,
		},
	})
	if err != nil {
		t.Fatalf("ReviewPR over unix socket failed: %v", err)
	}
	<-done
	if !res.OK || res.ReviewedHeadSHA != testHeadSHA {
		t.Fatalf("unexpected sidecar result: %+v", res)
	}
	if len(res.Comments) != 1 || res.Comments[0].Path != "pkg/a.go" {
		t.Fatalf("unexpected comments: %+v", res.Comments)
	}
	if receivedReq.Repository != "acme/widget" || receivedReq.BudgetEnvelope.MaxSpendNanoUSD != 50_000_000 {
		t.Fatalf("sidecar received unexpected request: %+v", receivedReq)
	}
}

func TestHTTPGitHubClientCreatePullRequestReviewAndScopedToken(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}

	var tokenBody map[string]any
	var reviewBody PullRequestReviewRequest
	var reviewPath string

	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			_ = json.NewDecoder(r.Body).Decode(&tokenBody)
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(map[string]any{"token": "ghs_scoped_123"})
		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/pulls/42/reviews":
			reviewPath = r.URL.Path
			_ = json.NewDecoder(r.Body).Decode(&reviewBody)
			w.WriteHeader(http.StatusOK)
			_ = json.NewEncoder(w).Encode(map[string]any{"id": 999, "html_url": "https://github.com/acme/widget/pull/42#pullrequestreview-999"})
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer api.Close()

	client := &HTTPGitHubClient{
		AppID:      "12345",
		PrivateKey: key,
		APIBase:    api.URL,
	}

	tok, err := client.CreateScopedInstallationToken(context.Background(), 777, "widget", InstallationPermissions{
		Contents:     "read",
		Checks:       "write",
		PullRequests: "write",
	})
	if err != nil {
		t.Fatalf("CreateScopedInstallationToken: %v", err)
	}
	if tok != "ghs_scoped_123" {
		t.Fatalf("unexpected token: %q", tok)
	}
	perms, _ := tokenBody["permissions"].(map[string]any)
	if perms["pull_requests"] != "write" || perms["contents"] != "read" || perms["checks"] != "write" {
		t.Fatalf("unexpected permissions payload: %+v", perms)
	}

	resp, err := client.CreatePullRequestReview(context.Background(), tok, "acme", "widget", 42, PullRequestReviewRequest{
		CommitID: testHeadSHA,
		Body:     "Automated review summary",
		Event:    "COMMENT",
		Comments: []PullRequestReviewComment{
			{Path: "pkg/a.go", Line: 12, Side: "RIGHT", Body: "Inline finding"},
		},
	})
	if err != nil {
		t.Fatalf("CreatePullRequestReview: %v", err)
	}
	if resp.ID != 999 || reviewPath != "/repos/acme/widget/pulls/42/reviews" {
		t.Fatalf("unexpected review response/path: %+v %q", resp, reviewPath)
	}
	if reviewBody.Event != "COMMENT" || len(reviewBody.Comments) != 1 {
		t.Fatalf("unexpected review payload: %+v", reviewBody)
	}
	// Attempting to pass a non-COMMENT event must fail closed.
	if _, err := client.CreatePullRequestReview(context.Background(), tok, "acme", "widget", 42, PullRequestReviewRequest{
		CommitID: testHeadSHA,
		Event:    "APPROVE",
	}); err == nil {
		t.Fatalf("expected CreatePullRequestReview to reject non-COMMENT event")
	}
}

func TestRelayEntitlementClientExtendedFields(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"allowed":                true,
			"static_checks_allowed":  true,
			"agentic_review_allowed": true,
			"auto_fix_allowed":       true,
			"max_run_spend_usd":      0.25,
			"reason_code":            "ok",
			"plan_tier":              "pro_metered",
		})
	}))
	defer srv.Close()

	client := &RelayEntitlementClient{
		BaseURL:      srv.URL,
		ServiceToken: testAppSecret,
	}
	res, err := client.CheckPrivateRepo(context.Background(), EntitlementRequest{
		InstallationID:       777,
		RepositoryID:         "42",
		RepositoryName:       "acme/widget",
		RepositoryOwnerID:    1001,
		RepositoryVisibility: "private",
		HeadSHA:              testHeadSHA,
	})
	if err != nil {
		t.Fatalf("CheckPrivateRepo: %v", err)
	}
	if !res.AllowsStaticChecks() || !res.AllowsAgenticReview() || !res.AllowsAutoFix() {
		t.Fatalf("expected all Stage 1/2 entitlements enabled, got %+v", res)
	}
	if res.MaxRunSpendNanoUSD != 250_000_000 {
		t.Fatalf("expected 250_000_000 nanoUSD from 0.25 USD, got %d", res.MaxRunSpendNanoUSD)
	}
}

func TestPullRequestEventIsForkFailClosed(t *testing.T) {
	base := RepositoryBody{ID: 42, FullName: "acme/widget"}
	if !(PullRequestEvent{Repository: base}).IsFork() {
		t.Fatalf("missing Head.Repo must fail closed as fork")
	}
	if !(PullRequestEvent{
		Repository:  base,
		PullRequest: PullRequestBody{Head: GitCommitRef{Repo: &RepositoryBody{}}},
	}).IsFork() {
		t.Fatalf("empty Head.Repo metadata must fail closed as fork")
	}
	if (PullRequestEvent{
		Repository:  base,
		PullRequest: PullRequestBody{Head: GitCommitRef{Repo: &RepositoryBody{ID: 42, FullName: "acme/widget"}}},
	}).IsFork() {
		t.Fatalf("matching repo ID/name must not be treated as fork")
	}
}

func TestValidatePinnedBinaryPath(t *testing.T) {
	checkoutDir := t.TempDir()
	outsideDir := t.TempDir()

	insideBin := filepath.Join(checkoutDir, "manvi")
	if err := os.WriteFile(insideBin, []byte("#!/bin/sh\n"), 0o700); err != nil {
		t.Fatalf("write inside bin: %v", err)
	}
	if _, err := validatePinnedBinaryPath(insideBin, checkoutDir); err == nil {
		t.Fatalf("expected binary inside checkoutPath to be rejected")
	}

	nonExecBin := filepath.Join(outsideDir, "manvi-nonexec")
	if err := os.WriteFile(nonExecBin, []byte("plain"), 0o600); err != nil {
		t.Fatalf("write non-exec bin: %v", err)
	}
	if _, err := validatePinnedBinaryPath(nonExecBin, checkoutDir); err == nil {
		t.Fatalf("expected non-executable binary to be rejected")
	}

	validBin := filepath.Join(outsideDir, "manvi-ok")
	if err := os.WriteFile(validBin, []byte("#!/bin/sh\n"), 0o700); err != nil {
		t.Fatalf("write valid bin: %v", err)
	}
	resolved, err := validatePinnedBinaryPath(validBin, checkoutDir)
	if err != nil {
		t.Fatalf("expected valid pinned binary outside checkout, got error: %v", err)
	}
	if !filepath.IsAbs(resolved) {
		t.Fatalf("expected absolute resolved binary path, got %q", resolved)
	}
}

func TestUnixSocketSidecarClientRejectsForgedOrUntrustedSignature(t *testing.T) {
	serveResult := func(t *testing.T, res SidecarReviewResult) string {
		t.Helper()
		sockPath := shortTestSocketPath(t)
		ln, err := net.Listen("unix", sockPath)
		if err != nil {
			t.Fatalf("listen unix socket: %v", err)
		}
		t.Cleanup(func() { _ = ln.Close() })
		go func() {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			defer conn.Close()
			scanner := bufio.NewScanner(conn)
			enc := json.NewEncoder(conn)
			for scanner.Scan() {
				var frame struct {
					ID string `json:"id"`
					Op string `json:"op"`
				}
				if err := json.Unmarshal(scanner.Bytes(), &frame); err != nil {
					return
				}
				switch frame.Op {
				case "hello":
					_ = enc.Encode(map[string]any{"id": frame.ID, "ok": true, "result": map[string]any{"protocol": 1}})
				case OpWorkReviewPR:
					_ = enc.Encode(map[string]any{"id": frame.ID, "ok": true, "result": res})
					return
				}
			}
		}()
		return sockPath
	}

	t.Run("tampered_payload_rejected", func(t *testing.T) {
		signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
		signedRec.TaskID = "tampered-task-id"
		sock := serveResult(t, SidecarReviewResult{
			OK:               true,
			ReviewRecord:     signedRec,
			SigningPublicKey: pubKey,
		})
		client := &UnixSocketSidecarClient{SocketPath: sock, Timeout: 5 * time.Second}
		if _, err := client.ReviewPR(context.Background(), SidecarReviewRequest{
			BaseSHA: testBaseSHA,
			HeadSHA: testHeadSHA,
		}); err == nil {
			t.Fatalf("expected tampered ReviewRecord signature to be rejected")
		}
	})

	t.Run("untrusted_key_id_rejected", func(t *testing.T) {
		signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
		otherPub, _, err := ed25519.GenerateKey(rand.Reader)
		if err != nil {
			t.Fatalf("generate other key: %v", err)
		}
		sock := serveResult(t, SidecarReviewResult{
			OK:               true,
			ReviewRecord:     signedRec,
			SigningPublicKey: pubKey,
		})
		client := &UnixSocketSidecarClient{
			SocketPath:     sock,
			Timeout:        5 * time.Second,
			TrustedSigners: map[string]ed25519.PublicKey{"pinned-other-key": otherPub},
		}
		if _, err := client.ReviewPR(context.Background(), SidecarReviewRequest{
			BaseSHA: testBaseSHA,
			HeadSHA: testHeadSHA,
		}); err == nil {
			t.Fatalf("expected untrusted key_id to be rejected when TrustedSigners is pinned")
		}
	})
}

func TestRelayEntitlementClientMalformedJSONAndStage2Preservation(t *testing.T) {
	t.Run("malformed_http_200_fails_closed", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"allowed":true,"agentic_review_allowed":true,"max_run_spend_nano_usd":1000`))
		}))
		defer srv.Close()

		client := &RelayEntitlementClient{BaseURL: srv.URL, ServiceToken: testAppSecret}
		res, err := client.CheckPrivateRepo(context.Background(), EntitlementRequest{
			InstallationID: 777, RepositoryID: "42", RepositoryName: "acme/widget", HeadSHA: testHeadSHA,
		})
		if err == nil || res.AllowsStaticChecks() || res.AllowsAgenticReview() {
			t.Fatalf("expected malformed HTTP 200 JSON to fail closed, got res=%+v err=%v", res, err)
		}
	})

	t.Run("preserves_stage2_permissions_when_static_denied", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"allowed":                false,
				"static_checks_allowed":  false,
				"agentic_review_allowed": true,
				"max_run_spend_nano_usd": 50_000_000,
			})
		}))
		defer srv.Close()

		client := &RelayEntitlementClient{BaseURL: srv.URL, ServiceToken: testAppSecret}
		res, err := client.CheckPrivateRepo(context.Background(), EntitlementRequest{
			InstallationID: 777, RepositoryID: "42", RepositoryName: "acme/widget", HeadSHA: testHeadSHA,
		})
		if err != nil {
			t.Fatalf("CheckPrivateRepo: %v", err)
		}
		if res.AllowsStaticChecks() {
			t.Fatalf("expected static checks disallowed, got %+v", res)
		}
		if !res.AllowsAgenticReview() || res.MaxRunSpendNanoUSD != 50_000_000 {
			t.Fatalf("expected Stage 2 permissions preserved, got %+v", res)
		}
	})
}

func TestStage2HardeningBehaviors(t *testing.T) {
	t.Run("does_not_record_reviewed_sha_on_publish_failure", func(t *testing.T) {
		gh := &fakeGitHub{reviewErr: errors.New("github 502")}
		ent := &fakeEntitlement{result: EntitlementResult{
			Allowed: true, StaticChecksAllowed: true, AgenticReviewAllowed: true, MaxRunSpendNanoUSD: 100_000_000,
		}}
		runner := &fakeWorkspaceRunner{checkoutPath: t.TempDir(), report: passingReport()}
		signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
		sidecar := &fakeSidecar{result: SidecarReviewResult{
			OK: true, ReviewRecord: signedRec, SigningPublicKey: pubKey, ReviewedHeadSHA: testHeadSHA,
		}}
		state := NewReviewStateCache(16)
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret, GitHub: gh, Entitlements: ent, Runner: runner,
			Sidecar: sidecar, ReviewState: state, WorkerCount: 1, QueueCapacity: 4,
		})
		defer func() { _ = srv.Shutdown(context.Background()) }()

		rec := postStage2Webhook(t, srv, "delivery-rev-fail", makePRPayloadWithHead(t, true, "private", "opened", testHeadSHA, "feat/a", "acme/widget"))
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)

		if got := state.LastReviewedSHA(42, "acme", "widget", 42); got != "" {
			t.Fatalf("expected empty LastReviewedSHA after publish failure, got %q", got)
		}
	})

	t.Run("caps_inline_comments_and_reports_autofix_failure", func(t *testing.T) {
		gh := &fakeGitHub{}
		ent := &fakeEntitlement{result: EntitlementResult{
			Allowed: true, StaticChecksAllowed: true, AgenticReviewAllowed: true, AutoFixAllowed: true, MaxRunSpendNanoUSD: 100_000_000,
		}}
		runner := &fakeWorkspaceRunner{checkoutPath: t.TempDir(), report: passingReport()}
		signedRec, pubKey := makeSignedReviewRecord(t, testHeadSHA)
		comments := make([]SidecarInlineComment, 55)
		for i := range comments {
			comments[i] = SidecarInlineComment{
				Path: "pkg/a.go", Line: i + 1, Severity: "low", Persona: "style", Body: fmt.Sprintf("finding %d", i),
			}
		}
		sidecar := &fakeSidecar{result: SidecarReviewResult{
			OK: true, ReviewRecord: signedRec, SigningPublicKey: pubKey, ReviewedHeadSHA: testHeadSHA,
			Comments: comments,
			AutoFix:  &SidecarAutoFixResult{Requested: true, Verified: true, PatchDiff: "diff --git a/a.go b/a.go\n"},
		}}
		pusher := &fakeAutoFixPusher{err: errors.New("push rejected")}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret, GitHub: gh, Entitlements: ent, Runner: runner,
			Sidecar: sidecar, AutoFixPusher: pusher, WorkerCount: 1, QueueCapacity: 4,
		})
		defer func() { _ = srv.Shutdown(context.Background()) }()

		rec := postStage2Webhook(t, srv, "delivery-cap-fail", makePRPayloadWithHead(t, true, "private", "opened", testHeadSHA, "feat/b", "acme/widget"))
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)

		if len(gh.reviewCalls) != 1 || len(gh.reviewCalls[0].Comments) != maxInlineReviewComments {
			t.Fatalf("expected %d capped inline comments, got %+v", maxInlineReviewComments, gh.reviewCalls)
		}
		if !strings.Contains(gh.reviewCalls[0].Body, "5 additional inline comment(s) were omitted") {
			t.Fatalf("expected omitted comments note in review body, got: %s", gh.reviewCalls[0].Body)
		}
		finals := gh.finalCheckRuns()
		if len(finals) != 1 || !strings.Contains(finals[0].Output.Summary, "Verified auto-fix patch could not be pushed") {
			t.Fatalf("expected auto-fix push failure reported in Check Run summary, got %+v", finals)
		}
	})

	t.Run("public_repo_relay_outage_distinct_from_missing_credits", func(t *testing.T) {
		gh := &fakeGitHub{}
		ent := &fakeEntitlement{err: errors.New("relay timeout")}
		runner := &fakeWorkspaceRunner{checkoutPath: t.TempDir(), report: passingReport()}
		sidecar := &fakeSidecar{}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret, GitHub: gh, Entitlements: ent, Runner: runner,
			Sidecar: sidecar, WorkerCount: 1, QueueCapacity: 4,
		})
		defer func() { _ = srv.Shutdown(context.Background()) }()

		rec := postStage2Webhook(t, srv, "delivery-pub-outage", makePRPayloadWithHead(t, false, "public", "opened", testHeadSHA, "feat/c", "acme/widget"))
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)

		finals := gh.finalCheckRuns()
		if len(finals) != 1 || finals[0].Conclusion != "success" {
			t.Fatalf("expected Stage 1 success for public repo despite relay outage, got %+v", finals)
		}
		if !strings.Contains(finals[0].Output.Summary, "entitlement_check_failed") {
			t.Fatalf("expected entitlement_check_failed in summary, got: %s", finals[0].Output.Summary)
		}
	})
}

func TestStartEphemeralManviSidecarPinnedBinary(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell script fixture")
	}
	binDir := t.TempDir()
	checkoutDir := t.TempDir()
	argsFile := filepath.Join(binDir, "args.txt")
	fakeBin := filepath.Join(binDir, "fake-manvi")
	script := fmt.Sprintf(`#!/bin/sh
printf '%%s\n' "$@" > %q
sock=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--listen" ]; then
    sock="$2"
    shift 2
    continue
  fi
  shift
done
: > "$sock"
sleep 30
`, argsFile)
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake manvi binary: %v", err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	sockPath, cleanup, err := startEphemeralManviSidecar(ctx, fakeBin, checkoutDir)
	if err != nil {
		t.Fatalf("startEphemeralManviSidecar failed: %v", err)
	}
	if _, err := os.Stat(sockPath); err != nil {
		cleanup()
		t.Fatalf("expected socket path %q to exist: %v", sockPath, err)
	}
	cleanup()
	if _, err := os.Stat(sockPath); !os.IsNotExist(err) {
		t.Fatalf("expected cleanup to remove socket dir, stat err=%v", err)
	}

	rawArgs, err := os.ReadFile(argsFile)
	if err != nil {
		t.Fatalf("read recorded args: %v", err)
	}
	gotArgs := strings.Split(strings.TrimSpace(string(rawArgs)), "\n")
	wantPrefix := []string{"serve", "--posture", "host", "--listen", sockPath, "--idle-exit", "2m"}
	if len(gotArgs) != len(wantPrefix) {
		t.Fatalf("unexpected sidecar args: got %q, want %q", gotArgs, wantPrefix)
	}
	for i := range wantPrefix {
		if gotArgs[i] != wantPrefix[i] {
			t.Fatalf("arg[%d] = %q, want %q", i, gotArgs[i], wantPrefix[i])
		}
	}
}
