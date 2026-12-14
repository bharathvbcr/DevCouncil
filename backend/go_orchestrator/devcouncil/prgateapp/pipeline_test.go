package prgateapp

import (
	"bufio"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
)

type fakeScopedGitHub struct {
	mu              sync.Mutex
	mintedScopes    []TokenScope
	prInfo          *PullRequestInfo
	createChecks    []CheckRunRequest
	updateChecks    []CheckRunRequest
	reviews         []PullRequestReviewRequest
	createdComments []string
	updatedComments map[int64][]string
	autofixCommits  []AutoFixCommitRequest
	nextCommentID   int64
}

func newFakeScopedGitHub(prInfo *PullRequestInfo) *fakeScopedGitHub {
	return &fakeScopedGitHub{
		prInfo:          prInfo,
		updatedComments: make(map[int64][]string),
		nextCommentID:   5000,
	}
}

func (f *fakeScopedGitHub) CreateInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	return f.CreateScopedInstallationToken(ctx, installationID, repoName, TokenScopeChecks)
}

func (f *fakeScopedGitHub) CreateScopedInstallationToken(_ context.Context, _ int64, _ string, scope TokenScope) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.mintedScopes = append(f.mintedScopes, scope)
	return "ghs_scope_" + string(scope), nil
}

func (f *fakeScopedGitHub) CreateCheckRun(_ context.Context, _, _, _ string, req CheckRunRequest) (*CheckRunResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.createChecks = append(f.createChecks, req)
	return &CheckRunResponse{ID: int64(100 + len(f.createChecks))}, nil
}

func (f *fakeScopedGitHub) UpdateCheckRun(_ context.Context, _, _, _ string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.updateChecks = append(f.updateChecks, req)
	return &CheckRunResponse{ID: id}, nil
}

func (f *fakeScopedGitHub) ListOpenPullRequests(_ context.Context, _, _, _, _ string, _ int) ([]OpenPullRequest, error) {
	return nil, nil
}

func (f *fakeScopedGitHub) ListPullRequestFiles(_ context.Context, _, _, _ string, _ int, _ int) ([]PullRequestFile, error) {
	return nil, nil
}

func (f *fakeScopedGitHub) GetPullRequest(_ context.Context, _, _, _ string, _ int) (*PullRequestInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.prInfo == nil {
		return nil, errors.New("PR not found")
	}
	cp := *f.prInfo
	return &cp, nil
}

func (f *fakeScopedGitHub) CreatePullRequestReview(_ context.Context, _, _, _ string, _ int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	if strings.ToUpper(req.Event) != "COMMENT" {
		return nil, fmt.Errorf("unexpected review event %q", req.Event)
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	f.reviews = append(f.reviews, req)
	return &PullRequestReviewResponse{ID: int64(2000 + len(f.reviews))}, nil
}

func (f *fakeScopedGitHub) CreateIssueComment(_ context.Context, _, _, _ string, _ int, body string) (*IssueCommentResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.nextCommentID++
	f.createdComments = append(f.createdComments, body)
	return &IssueCommentResponse{ID: f.nextCommentID}, nil
}

func (f *fakeScopedGitHub) UpdateIssueComment(_ context.Context, _, _, _ string, commentID int64, body string) (*IssueCommentResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.updatedComments[commentID] = append(f.updatedComments[commentID], body)
	return &IssueCommentResponse{ID: commentID}, nil
}

func (f *fakeScopedGitHub) CommitAutoFix(_ context.Context, token string, req AutoFixCommitRequest) (*AutoFixCommitResponse, error) {
	if token != "ghs_scope_autofix" {
		return nil, fmt.Errorf("autofix must use on-demand autofix token, got %q", token)
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	f.autofixCommits = append(f.autofixCommits, req)
	return &AutoFixCommitResponse{CommitSHA: strings.Repeat("f", 40)}, nil
}

type fakeAgenticEntitlement struct {
	mu     sync.Mutex
	calls  []AgenticBudgetRequest
	result AgenticBudgetResult
	err    error
}

func (f *fakeAgenticEntitlement) AuthorizeAgenticBudget(_ context.Context, req AgenticBudgetRequest) (AgenticBudgetResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.result, f.err
}

type fakeAgenticReviewer struct {
	mu       sync.Mutex
	calls    []PRReviewParams
	privKey  ed25519.PrivateKey
	keyID    string
	summary  string
	comments []PRInlineComment
	autoFix  *PRAutoFixResult
	err      error
}

func (f *fakeAgenticReviewer) ReviewPR(_ context.Context, params PRReviewParams) (PRReviewResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, params)
	if f.err != nil {
		return PRReviewResult{}, f.err
	}
	rec := makeSignedReviewRecord(f.keyID, f.privKey, params.TaskID, params.BaseSHA, params.HeadSHA)
	pub := f.privKey.Public().(ed25519.PublicKey)
	summary := f.summary
	if summary == "" {
		summary = "Multi-persona review completed."
	}
	return PRReviewResult{
		OK:                 true,
		ReviewRecord:       rec,
		SigningPublicKey:   base64.StdEncoding.EncodeToString(pub),
		Comments:           f.comments,
		Summary:            summary,
		ReviewedHeadSHA:    params.HeadSHA,
		IncrementalFromSHA: params.LastReviewedSHA,
		Budget: PRReviewBudgetSummary{
			CeilingNanoUSD: params.BudgetEnvelope.MaxSpendNanoUSD,
			SettledNanoUSD: 500_000,
			SettledCalls:   2,
			InferenceTier:  InferenceTierFlex,
		},
		AutoFix: f.autoFix,
	}, nil
}

func makeSignedReviewRecord(keyID string, priv ed25519.PrivateKey, taskID, baseSHA, headSHA string) dc.ReviewRecord {
	if taskID == "" {
		taskID = "pr-42"
	}
	critSum := sha256.Sum256([]byte("pr-review:" + baseSHA + ".." + headSHA))
	subjSum := sha256.Sum256([]byte(headSHA))
	rubricSum := sha256.Sum256([]byte("default-rubric"))
	rec := dc.ReviewRecord{
		Schema:                dc.ReviewRecordSchema,
		TaskID:                taskID,
		AcceptanceCriterionID: "pr-multi-persona-review",
		SubjectHash:           "commit-sha256:" + hex.EncodeToString(subjSum[:]),
		CriterionSHA256:       hex.EncodeToString(critSum[:]),
		Harness:               "manvi-serve",
		Rubric: dc.ReviewRubric{
			Path:   ".devcouncil/pr_review_rubric.md",
			SHA256: hex.EncodeToString(rubricSum[:]),
		},
		Isolation: dc.ReviewIsolation{
			Probe:  dc.IsolationPassed,
			Detail: "isolated read-only personas",
		},
		Reviewers: []dc.ReviewerRun{
			{ID: "security-auditor-1", Persona: "security-auditor", Model: "bedrock-flex", Status: dc.ReviewerCompleted},
			{ID: "correctness-reviewer-1", Persona: "correctness-reviewer", Model: "bedrock-flex", Status: dc.ReviewerCompleted},
		},
		Findings: []dc.ReviewFinding{},
	}
	if err := rec.Sign(keyID, priv); err != nil {
		panic(err)
	}
	return rec
}

func makeSignedPRPayload(t *testing.T, headSHA string, isFork bool) []byte {
	t.Helper()
	headRepo := &RepositoryBody{ID: 42, Name: "widget", FullName: "acme/widget"}
	if isFork {
		headRepo = &RepositoryBody{ID: 9999, Name: "widget", FullName: "contributor/widget"}
	}
	ev := PullRequestEvent{
		Action: "synchronize",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{Ref: "main", SHA: testBaseSHA},
			Head:   GitCommitRef{Ref: "feat/queue", SHA: headSHA, Repo: headRepo},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 777},
	}
	b, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal pr event: %v", err)
	}
	return b
}

func makeSlashCommentPayload(t *testing.T, commentBody string, commentID int64) []byte {
	t.Helper()
	ev := IssueCommentEvent{
		Action: "created",
		Issue: IssueBody{
			Number:      42,
			State:       "open",
			PullRequest: &IssuePullRef{URL: "https://api.github.com/repos/acme/widget/pulls/42"},
		},
		Comment: IssueCommentBody{
			ID:   commentID,
			Body: commentBody,
			User: AccountOwner{ID: 2002, Login: "maintainer"},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 777},
	}
	b, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal issue_comment event: %v", err)
	}
	return b
}

func TestThreeServicePipelineRapidRepushCoalescingAndIncrementalDiff(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}
	signers, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{"manvi-prod-1": pub})
	if err != nil {
		t.Fatalf("NewReviewSigners: %v", err)
	}

	storePath := filepath.Join(t.TempDir(), "queue.json")
	store, err := NewFileJobStore(FileJobStoreConfig{Path: storePath})
	if err != nil {
		t.Fatalf("NewFileJobStore: %v", err)
	}

	// 1. Isolated Publisher service behind authenticated HTTP boundary.
	gh := newFakeScopedGitHub(nil)
	pubSvc := NewPublisherService(PublisherConfig{
		GitHub:             gh,
		TrustedSigners:     signers,
		InternalAuthSecret: "internal-pub-secret",
	})
	pubHTTP := httptest.NewServer(pubSvc.Handler())
	defer pubHTTP.Close()
	pubClient := &HTTPPublisherClient{
		BaseURL:      pubHTTP.URL,
		ServiceToken: "internal-pub-secret",
	}

	// 2. Isolated Ingress service (zero GitHub keys, zero runner).
	ingress := NewIngressService(IngressConfig{
		WebhookSecret: testSecret,
		Store:         store,
	})

	// Rapidly push 3 commits BEFORE workers start: sha1 and sha2 must coalesce into sha3.
	sha1 := strings.Repeat("1", 40)
	sha2 := strings.Repeat("2", 40)
	sha3 := strings.Repeat("3", 40)
	for i, sha := range []string{sha1, sha2, sha3} {
		body := makeSignedPRPayload(t, sha, false)
		rec := postWebhook(ingress.Handler(), body, ComputeWebhookSignature(testSecret, body), fmt.Sprintf("repush-%d", i+1), "pull_request")
		if rec.Code != http.StatusAccepted {
			t.Fatalf("push %d expected 202, got %d (%s)", i+1, rec.Code, rec.Body.String())
		}
	}

	// 3. Start isolated ReviewWorkerPool (zero GitHub App private key).
	reviewer := &fakeAgenticReviewer{
		privKey: priv,
		keyID:   "manvi-prod-1",
		comments: []PRInlineComment{
			{Path: "pkg/api.go", Line: 18, Side: "RIGHT", Severity: "major", Persona: "correctness-reviewer", Body: "Check error return."},
		},
	}
	budgetChecker := &fakeAgenticEntitlement{
		result: AgenticBudgetResult{
			Allowed:        true,
			Tier:           "team",
			BudgetEnvelope: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 5_000_000},
		},
	}
	runner := &fakeRunner{report: passingReport()}

	workers := NewReviewWorkerPool(WorkerPoolConfig{
		Store:               store,
		Tokens:              pubClient,
		Publisher:           pubClient,
		AgenticEntitlements: budgetChecker,
		Runner:              runner,
		Reviewer:            reviewer,
		FlexWorkers:         2,
	})

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := workers.WaitIdle(ctx); err != nil {
		t.Fatalf("WaitIdle(1): %v", err)
	}
	_ = workers.Shutdown(ctx)

	// Verify coalescing: only sha3 ran!
	if len(reviewer.calls) != 1 || reviewer.calls[0].HeadSHA != sha3 || reviewer.calls[0].LastReviewedSHA != "" {
		t.Fatalf("expected 1 review for sha3 with empty last_reviewed_sha, got %+v", reviewer.calls)
	}
	if len(gh.reviews) != 1 || gh.reviews[0].Event != "COMMENT" || len(gh.reviews[0].Comments) != 1 {
		t.Fatalf("expected 1 inline PR review COMMENT, got %+v", gh.reviews)
	}
	if len(gh.createdComments) != 1 {
		t.Fatalf("expected 1 sticky comment created, got %d", len(gh.createdComments))
	}

	// 4. Simulate full process restart (reopen FileJobStore from disk) and push sha4!
	storeAfterRestart, err := NewFileJobStore(FileJobStoreConfig{Path: storePath})
	if err != nil {
		t.Fatalf("reopen FileJobStore: %v", err)
	}
	ingress2 := NewIngressService(IngressConfig{WebhookSecret: testSecret, Store: storeAfterRestart})
	sha4 := strings.Repeat("4", 40)
	body4 := makeSignedPRPayload(t, sha4, false)
	rec4 := postWebhook(ingress2.Handler(), body4, ComputeWebhookSignature(testSecret, body4), "repush-4", "pull_request")
	if rec4.Code != http.StatusAccepted {
		t.Fatalf("push 4 expected 202, got %d", rec4.Code)
	}

	workers2 := NewReviewWorkerPool(WorkerPoolConfig{
		Store:               storeAfterRestart,
		Tokens:              pubClient,
		Publisher:           pubClient,
		AgenticEntitlements: budgetChecker,
		Runner:              runner,
		Reviewer:            reviewer,
		FlexWorkers:         1,
	})
	defer workers2.Shutdown(context.Background())

	if err := workers2.WaitIdle(ctx); err != nil {
		t.Fatalf("WaitIdle(2): %v", err)
	}

	// Verify incremental diffing from sha3 -> sha4 AND sticky comment update!
	if len(reviewer.calls) != 2 || reviewer.calls[1].HeadSHA != sha4 || reviewer.calls[1].LastReviewedSHA != sha3 {
		t.Fatalf("expected incremental review from %s to %s, got %+v", sha3, sha4, reviewer.calls[1])
	}
	if len(gh.updatedComments) != 1 {
		t.Fatalf("expected existing sticky comment to be updated across restart, got %+v", gh.updatedComments)
	}
}

type blockingBatchSubmitter struct {
	block     chan struct{}
	submitted atomic.Int64
}

func (b *blockingBatchSubmitter) SubmitBatchReview(ctx context.Context, _ BatchReviewSubmission) (BatchReviewReceipt, error) {
	select {
	case <-b.block:
	case <-ctx.Done():
		return BatchReviewReceipt{}, ctx.Err()
	}
	n := b.submitted.Add(1)
	return BatchReviewReceipt{BatchID: fmt.Sprintf("batch-%d", n), Status: "submitted"}, nil
}

func TestInteractiveSlashCommandsFlexLaneUnderBatchLoad(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate key: %v", err)
	}
	signers, _ := dc.NewReviewSigners(map[string]ed25519.PublicKey{"manvi-flex": pub})

	store := NewMemoryJobStore(256)
	gh := newFakeScopedGitHub(&PullRequestInfo{
		Number:  42,
		State:   "open",
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		HeadRef: "feat/interactive",
		IsFork:  false,
	})
	pubSvc := NewPublisherService(PublisherConfig{GitHub: gh, TrustedSigners: signers})
	ingress := NewIngressService(IngressConfig{WebhookSecret: testSecret, Store: store})

	batchBlocker := make(chan struct{})
	defer close(batchBlocker)
	batchSub := &blockingBatchSubmitter{block: batchBlocker}

	// Enqueue 20 background batch sweep jobs onto LaneBatch BEFORE interactive commands arrive.
	for i := 0; i < 20; i++ {
		if _, err := ingress.EnqueueBatchSweep(context.Background(), ReviewJob{
			DeliveryID:     fmt.Sprintf("batch-%d", i),
			InstallationID: 777,
			Owner:          "acme",
			Repo:           "widget",
			PullNumber:     100 + i,
			BaseSHA:        testBaseSHA,
			HeadSHA:        testHeadSHA,
		}); err != nil {
			t.Fatalf("EnqueueBatchSweep %d: %v", i, err)
		}
	}

	reviewer := &fakeAgenticReviewer{
		privKey: priv,
		keyID:   "manvi-flex",
		autoFix: &PRAutoFixResult{
			Requested:     true,
			Verified:      true,
			PatchDiff:     "--- a/a.go\n+++ b/a.go\n",
			FilesChanged:  []string{"a.go"},
			FileUpdates:   []AutoFixFileUpdate{{Path: "a.go", Content: "package a\n"}},
			CommitMessage: "fix: verified patch",
		},
	}
	budgetChecker := &fakeAgenticEntitlement{
		result: AgenticBudgetResult{
			Allowed:        true,
			BudgetEnvelope: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 2_000_000},
		},
	}

	workers := NewReviewWorkerPool(WorkerPoolConfig{
		Store:               store,
		Tokens:              pubSvc,
		Publisher:           pubSvc,
		AgenticEntitlements: budgetChecker,
		Runner:              &fakeRunner{report: passingReport()},
		Reviewer:            reviewer,
		BatchSubmitter:      batchSub,
		FlexWorkers:         2,
		BatchWorkers:        1, // blocked on batchBlocker!
	})
	defer workers.Shutdown(context.Background())

	// Send all 4 interactive slash commands while batch workers are completely saturated!
	commands := []string{"/review", "/describe", "/autofix", "/ask How does coalescing work?"}
	for i, cmdText := range commands {
		body := makeSlashCommentPayload(t, cmdText, int64(800+i))
		rec := postWebhook(ingress.Handler(), body, ComputeWebhookSignature(testSecret, body), fmt.Sprintf("slash-%d", i), "issue_comment")
		if rec.Code != http.StatusAccepted {
			t.Fatalf("slash command %q expected 202, got %d (%s)", cmdText, rec.Code, rec.Body.String())
		}
	}

	// Wait for all 4 flex-lane interactive slash commands to complete (including publishing)
	// while batch jobs stay blocked.
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		st, err := store.Stats(context.Background())
		if err == nil && st.Completed+st.Failed >= len(commands) {
			break
		}
		time.Sleep(15 * time.Millisecond)
	}

	st, err := store.Stats(context.Background())
	if err != nil {
		t.Fatalf("store.Stats: %v", err)
	}
	if st.Failed != 0 {
		t.Fatalf("expected 0 failed slash command jobs, got %d (completed=%d)", st.Failed, st.Completed)
	}
	reviewer.mu.Lock()
	gotReviews := len(reviewer.calls)
	reviewer.mu.Unlock()
	if st.Completed != len(commands) || gotReviews != len(commands) {
		t.Fatalf("expected all %d interactive slash commands to complete on flex lane while batch lane is saturated, got completed=%d reviews=%d", len(commands), st.Completed, gotReviews)
	}
	if batchSub.submitted.Load() != 0 {
		t.Fatalf("expected batch jobs to remain blocked during flex completion check")
	}

	// Verify non-fork /autofix committed using on-demand contents:write token.
	gh.mu.Lock()
	afCommits := len(gh.autofixCommits)
	gh.mu.Unlock()
	if afCommits != 1 {
		t.Fatalf("expected 1 verified non-fork /autofix commit, got %d", afCommits)
	}
}

func TestPublisherVerifiesEd25519AndScrubsEgressFailClosed(t *testing.T) {
	pub, priv, _ := ed25519.GenerateKey(rand.Reader)
	_, untrustedPriv, _ := ed25519.GenerateKey(rand.Reader)
	signers, _ := dc.NewReviewSigners(map[string]ed25519.PublicKey{"trusted-key": pub})

	gh := newFakeScopedGitHub(nil)
	pubSvc := NewPublisherService(PublisherConfig{
		GitHub:         gh,
		Scrubber:       &redact.Scrubber{},
		TrustedSigners: signers,
	})

	// 1. Tampered signature must fail closed and post NOTHING.
	tamperedRec := makeSignedReviewRecord("trusted-key", priv, "pr-42", testBaseSHA, testHeadSHA)
	tamperedRec.Harness = "tampered-harness"
	if _, err := pubSvc.PublishReview(context.Background(), PublishRequest{
		InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 42, HeadSHA: testHeadSHA,
		AgenticReview: &PRReviewResult{OK: true, ReviewRecord: tamperedRec, Summary: "tampered"},
	}); err == nil {
		t.Fatalf("expected tampered ReviewRecord signature to fail closed")
	}
	if len(gh.reviews) != 0 {
		t.Fatalf("tampered review must never be posted to GitHub")
	}

	// 2. Untrusted signer key must fail closed.
	untrustedRec := makeSignedReviewRecord("rogue-key", untrustedPriv, "pr-42", testBaseSHA, testHeadSHA)
	if _, err := pubSvc.PublishReview(context.Background(), PublishRequest{
		InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 42, HeadSHA: testHeadSHA,
		AgenticReview: &PRReviewResult{OK: true, ReviewRecord: untrustedRec, Summary: "untrusted"},
	}); err == nil {
		t.Fatalf("expected untrusted signer key to fail closed")
	}

	// 3. Valid signature scrubs high-confidence secrets from summary, inline comments, and sticky comment.
	validRec := makeSignedReviewRecord("trusted-key", priv, "pr-42", testBaseSHA, testHeadSHA)
	leakedToken := "ghp_" + strings.Repeat("A", 36)
	_, err := pubSvc.PublishReview(context.Background(), PublishRequest{
		InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 42, HeadSHA: testHeadSHA,
		AgenticReview: &PRReviewResult{
			OK:           true,
			ReviewRecord: validRec,
			Summary:      "Summary leaking " + leakedToken,
			Comments: []PRInlineComment{
				{Path: "main.go", Line: 5, Body: "Inline leaking " + leakedToken},
			},
		},
		StickyMarkdown: "Sticky leaking " + leakedToken,
	})
	if err != nil {
		t.Fatalf("valid signed PublishReview failed: %v", err)
	}
	if strings.Contains(gh.reviews[0].Body, leakedToken) || strings.Contains(gh.reviews[0].Comments[0].Body, leakedToken) || strings.Contains(gh.createdComments[0], leakedToken) {
		t.Fatalf("egress scrubber failed to redact secret token from GitHub output")
	}

	// 4. Fork PR /autofix MUST NEVER mint TokenScopeAutoFix (`contents: write`).
	_, err = pubSvc.PublishReview(context.Background(), PublishRequest{
		InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 42, HeadSHA: testHeadSHA,
		HeadRef: "fork-branch", IsFork: true, CommitAutoFix: true,
		AgenticReview: &PRReviewResult{
			OK:           true,
			ReviewRecord: validRec,
			Summary:      "Fork autofix attempt",
			AutoFix: &PRAutoFixResult{
				Requested:   true,
				Verified:    true,
				FileUpdates: []AutoFixFileUpdate{{Path: "main.go", Content: "package main\n"}},
			},
		},
	})
	if err == nil {
		t.Fatalf("expected fork /autofix commit to be refused")
	}
	for _, sc := range gh.mintedScopes {
		if sc == TokenScopeAutoFix {
			t.Fatalf("fork PR must NEVER mint TokenScopeAutoFix (contents:write)")
		}
	}

	// 5. HTTPGitHubClient.CreatePullRequestReview must strictly reject APPROVE.
	httpGH := &HTTPGitHubClient{}
	if _, err := httpGH.CreatePullRequestReview(context.Background(), "tok", "acme", "widget", 42, PullRequestReviewRequest{
		Event: "APPROVE",
		Body:  "auto-approve",
	}); err == nil {
		t.Fatalf("CreatePullRequestReview must strictly refuse APPROVE event")
	}
}

func TestStrictStaticVsAgenticEntitlementSeparation(t *testing.T) {
	// Relay returning allowed=true with max_spend_nano_usd=0 (flat unlimited) MUST fail closed.
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != DefaultAgenticBudgetPath {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"allowed":true,"tier":"team","max_spend_nano_usd":0}`))
	}))
	defer relaySrv.Close()

	relayClient := &RelayEntitlementClient{
		BaseURL:      relaySrv.URL,
		ServiceToken: testAppSecret,
	}
	res, err := relayClient.AuthorizeAgenticBudget(context.Background(), AgenticBudgetRequest{
		HeadSHA:              testHeadSHA,
		InstallationID:       777,
		RepositoryID:         "42",
		RepositoryName:       "acme/widget",
		RepositoryOwnerID:    1001,
		RepositoryVisibility: "public",
		InferenceLane:        string(LaneFlex),
	})
	if err != nil {
		t.Fatalf("AuthorizeAgenticBudget unexpected transport error: %v", err)
	}
	if res.Allowed || res.ReasonCode != "budget_envelope_required" {
		t.Fatalf("zero/unlimited agentic budget MUST fail closed, got %+v", res)
	}

	// Public repo with denied agentic budget STILL gets unlimited static pr-gate Check Runs!
	gh := newFakeScopedGitHub(nil)
	staticEnt := &fakeEntitlement{result: EntitlementResult{Allowed: false, ReasonCode: "should_not_be_called"}}
	pub, priv, _ := ed25519.GenerateKey(rand.Reader)
	signers, _ := dc.NewReviewSigners(map[string]ed25519.PublicKey{"k1": pub})
	reviewer := &fakeAgenticReviewer{privKey: priv, keyID: "k1"}

	srv := NewServer(ServerConfig{
		WebhookSecret:       testSecret,
		GitHub:              gh,
		Entitlements:        staticEnt,
		AgenticEntitlements: relayClient,
		Runner:              &fakeRunner{report: passingReport()},
		Reviewer:            reviewer,
		TrustedSigners:      signers,
	})
	defer srv.Shutdown(context.Background())

	body := makeSignedPRPayload(t, testHeadSHA, false)
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "pub-static-only-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(staticEnt.calls) != 0 {
		t.Fatalf("public repo must never consult static private-repo entitlement")
	}
	if len(reviewer.calls) != 0 {
		t.Fatalf("agentic reviewer must not run when metered budget envelope is denied")
	}
	if len(gh.updateChecks) != 1 || gh.updateChecks[0].Conclusion != "success" {
		t.Fatalf("public repo static pr-gate Check Run must still succeed, got %+v", gh.updateChecks)
	}
}

func TestManviServeClientNDJSONAndZeroGitHubTokensInEnv(t *testing.T) {
	// Plant forbidden host secrets in the current process environment and verify
	// ManviServeClient strips ALL of them before spawning `manvi serve`.
	t.Setenv("GITHUB_TOKEN", "ghp_secret_must_never_reach_manvi")
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_must_never_reach_manvi")
	t.Setenv("GITPULSE_PR_GATE_APP_SECRET", "relay_must_never_reach_manvi")
	t.Setenv("DEVCOUNCIL_APP_PRIVATE_KEY_FILE", "/etc/secrets/github-app.pem")
	t.Setenv("GO_WANT_MANVI_HELPER", "1")

	// Build a tiny wrapper script invoking `go test` binary as TestHelperManviServe.
	exe, err := os.Executable()
	if err != nil {
		t.Fatalf("os.Executable: %v", err)
	}
	client := &ManviServeClient{
		ManviBin:  exe,
		ExtraArgs: []string{"-test.run=TestHelperManviServe", "--"},
		Timeout:   15 * time.Second,
	}
	// Note: ManviServeClient passes `args := append([]string{"serve"}, ExtraArgs...)`.
	// For the Go test binary, `-test.run` must come before positional args, so
	// wrap it in a 2-line shell script outside the checkout.
	wrapper := filepath.Join(t.TempDir(), "fake-manvi.sh")
	script := fmt.Sprintf("#!/bin/sh\nexec %q -test.run=^TestHelperManviServe$ -- \"$@\"\n", exe)
	if err := os.WriteFile(wrapper, []byte(script), 0o700); err != nil {
		t.Fatalf("write fake manvi wrapper: %v", err)
	}
	client.ManviBin = wrapper
	client.ExtraArgs = nil

	// Unbudgeted call must fail closed BEFORE spawning subprocess.
	if _, err := client.ReviewPR(context.Background(), PRReviewParams{
		CheckoutPath: t.TempDir(),
		BaseSHA:      testBaseSHA,
		HeadSHA:      testHeadSHA,
	}); err == nil {
		t.Fatalf("expected unbudgeted ReviewPR to fail closed")
	}

	res, err := client.ReviewPR(context.Background(), PRReviewParams{
		CheckoutPath:    t.TempDir(),
		BaseSHA:         testBaseSHA,
		HeadSHA:         testHeadSHA,
		LastReviewedSHA: testBaseSHA,
		Repository:      "acme/widget",
		PullNumber:      42,
		BudgetEnvelope:  PRReviewBudgetEnvelope{MaxSpendNanoUSD: 1_500_000},
	})
	if err != nil {
		t.Fatalf("ManviServeClient.ReviewPR failed: %v", err)
	}
	if !res.OK || res.ReviewedHeadSHA != testHeadSHA || res.IncrementalFromSHA != testBaseSHA {
		t.Fatalf("unexpected ManviServeClient result: %+v", res)
	}
	if err := res.ReviewRecord.Validate(); err != nil {
		t.Fatalf("returned ReviewRecord invalid: %v", err)
	}
}

// TestHelperManviServe acts as a pure-Go fake `manvi serve` NDJSON process for
// TestManviServeClientNDJSONAndZeroGitHubTokensInEnv.
func TestHelperManviServe(t *testing.T) {
	// Only execute when invoked as a child subprocess (stdin has NDJSON requests
	// and argv contains "serve").
	isChild := false
	for _, arg := range os.Args {
		if arg == "serve" {
			isChild = true
			break
		}
	}
	if !isChild {
		return
	}

	// Security audit assertion: verify zero GitHub/webhook/key secrets leaked into env.
	for _, forbidden := range []string{
		"GITHUB_TOKEN",
		"DEVCOUNCIL_WEBHOOK_SECRET",
		"GITPULSE_PR_GATE_APP_SECRET",
		"DEVCOUNCIL_APP_PRIVATE_KEY_FILE",
	} {
		if os.Getenv(forbidden) != "" {
			fmt.Fprintf(os.Stderr, "SECURITY VIOLATION: %s leaked into manvi serve env\n", forbidden)
			os.Exit(99)
		}
	}

	_, priv, _ := ed25519.GenerateKey(rand.Reader)
	scanner := bufio.NewScanner(os.Stdin)
	enc := json.NewEncoder(os.Stdout)
	for scanner.Scan() {
		var req manviNDJSONRequest
		if err := json.Unmarshal(scanner.Bytes(), &req); err != nil {
			os.Exit(2)
		}
		switch req.Op {
		case OpManviHello:
			_ = enc.Encode(map[string]any{"id": req.ID, "ok": true, "result": map[string]any{"version": 1}})
		case OpManviWorkReviewPR:
			rawParams, _ := json.Marshal(req.Params)
			var p PRReviewParams
			_ = json.Unmarshal(rawParams, &p)
			rec := makeSignedReviewRecord("helper-key", priv, "pr-42", p.BaseSHA, p.HeadSHA)
			_ = enc.Encode(map[string]any{
				"id": req.ID,
				"ok": true,
				"result": PRReviewResult{
					OK:                 true,
					ReviewRecord:       rec,
					Summary:            "NDJSON helper review complete",
					ReviewedHeadSHA:    p.HeadSHA,
					IncrementalFromSHA: p.LastReviewedSHA,
					Budget: PRReviewBudgetSummary{
						CeilingNanoUSD: p.BudgetEnvelope.MaxSpendNanoUSD,
						SettledNanoUSD: 250_000,
						SettledCalls:   2,
						InferenceTier:  InferenceTierFlex,
					},
				},
			})
		}
	}
	os.Exit(0)
}
