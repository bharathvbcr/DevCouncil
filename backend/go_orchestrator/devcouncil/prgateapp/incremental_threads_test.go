package prgateapp

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/rsa"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

type recordingSliceRunner struct {
	mu          sync.Mutex
	sliceCalls  []devmap.SlicePROptions
	failIfSince string
}

func (r *recordingSliceRunner) Run(_ context.Context, req RunRequest) (prgate.Report, error) {
	return prgate.Report{
		Schema:            prgate.SchemaVersion,
		BaseSHA:           req.BaseSHA,
		HeadSHA:           req.HeadSHA,
		StatusState:       "success",
		StatusDescription: "passed",
	}, nil
}

func (r *recordingSliceRunner) RunReviewSlice(_ context.Context, _ RunRequest, opts devmap.SlicePROptions) (InternalReviewSlice, error) {
	r.mu.Lock()
	r.sliceCalls = append(r.sliceCalls, opts)
	failSince := r.failIfSince
	r.mu.Unlock()
	if failSince != "" && opts.Since == failSince {
		return InternalReviewSlice{}, errors.New("unreachable commit after force-push")
	}
	return InternalReviewSlice{
		Slice: &devmap.SlicePRResult{
			Symbols: []devmap.SliceSymbol{{FilePath: "file01.go", QualifiedName: "file01.go::F"}},
		},
	}, nil
}

type recordingDispatcher struct {
	mu   sync.Mutex
	reqs []ReviewDispatchRequest
}

func (d *recordingDispatcher) DispatchReview(_ context.Context, req ReviewDispatchRequest) error {
	d.mu.Lock()
	d.reqs = append(d.reqs, req)
	d.mu.Unlock()
	return nil
}

type threadCapableMockGitHub struct {
	mu             sync.Mutex
	headSHA        string
	ownComments    []prgate.ExistingReviewComment
	threads        []prgate.ReviewThread
	resolvedIDs    []string
	reviewsPosted  []PullRequestReviewRequest
	nextCheckRunID int64
}

func (g *threadCapableMockGitHub) CreateInstallationToken(context.Context, int64, string) (string, error) {
	return "inst-token", nil
}

func (g *threadCapableMockGitHub) CreateCheckRun(context.Context, string, string, string, CheckRunRequest) (*CheckRunResponse, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.nextCheckRunID++
	return &CheckRunResponse{ID: g.nextCheckRunID}, nil
}

func (g *threadCapableMockGitHub) UpdateCheckRun(_ context.Context, _, _, _ string, id int64, _ CheckRunRequest) (*CheckRunResponse, error) {
	return &CheckRunResponse{ID: id}, nil
}

func (g *threadCapableMockGitHub) CreatePullRequestReview(_ context.Context, _, _, _ string, _ int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	g.mu.Lock()
	g.reviewsPosted = append(g.reviewsPosted, req)
	g.mu.Unlock()
	return &PullRequestReviewResponse{ID: 55}, nil
}

func (g *threadCapableMockGitHub) ListOpenPullRequests(context.Context, string, string, string, string, int) ([]OpenPullRequest, error) {
	return nil, nil
}

func (g *threadCapableMockGitHub) ListPullRequestFiles(context.Context, string, string, string, int, int) ([]PullRequestFile, error) {
	return nil, nil
}

func (g *threadCapableMockGitHub) QuerySiblingPRs(context.Context, string, string, string, string, int, int) (SiblingDiscoverySnapshot, error) {
	return SiblingDiscoverySnapshot{}, nil
}

func (g *threadCapableMockGitHub) PullRequestHeadSHA(context.Context, string, string, string, int) (string, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.headSHA, nil
}

func (g *threadCapableMockGitHub) ListOwnReviewComments(context.Context, string, string, string, int) ([]prgate.ExistingReviewComment, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	return slices.Clone(g.ownComments), nil
}

func (g *threadCapableMockGitHub) ListOwnReviewThreads(context.Context, string, string, string, int) ([]prgate.ReviewThread, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	return slices.Clone(g.threads), nil
}

func (g *threadCapableMockGitHub) ResolveReviewThread(_ context.Context, _, threadID string) error {
	g.mu.Lock()
	g.resolvedIDs = append(g.resolvedIDs, threadID)
	g.mu.Unlock()
	return nil
}

type allowAllEntitlements struct{}

func (allowAllEntitlements) CheckPrivateRepo(context.Context, EntitlementRequest) (EntitlementResult, error) {
	return EntitlementResult{
		Allowed: true,
		Review: &ReviewEntitlement{
			Allowed: true,
			BudgetEnvelope: BudgetEnvelope{
				MaxSpendNanoUSD: 500_000_000,
				EnvelopeToken:   "gpbe_signed_token",
			},
			EgressConsent: EgressConsent{
				Approved: true,
				Provider: EgressProviderAWSBedrock,
			},
		},
	}, nil
}

func TestSynchronizeWebhookPropagatesLastReviewedSHAAndSliceSince(t *testing.T) {
	baseSHA := strings.Repeat("a", 40)
	head1 := strings.Repeat("b", 40)
	head2 := strings.Repeat("c", 40)
	head3 := strings.Repeat("d", 40)

	pub, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	const (
		webhookSecret  = "wh_sec_test"
		callbackSecret = "cb_sec_test"
		keyID          = "test-signer-1"
	)

	gh := &threadCapableMockGitHub{headSHA: head1}
	runner := &recordingSliceRunner{}
	disp := &recordingDispatcher{}
	now := time.Unix(1760001000, 0)

	signers, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{keyID: pub})
	if err != nil {
		t.Fatal(err)
	}
	srv := NewServer(ServerConfig{
		WebhookSecret:        webhookSecret,
		GitHub:               gh,
		Entitlements:         allowAllEntitlements{},
		Runner:               runner,
		ReviewDispatcher:     disp,
		ReviewCallbackSecret: callbackSecret,
		ReviewSigners:        signers,
		WorkerCount:          1,
		Now:                  func() time.Time { return now },
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()
	handler := srv.Handler()

	sendWebhook := func(deliveryID, action, before, head string) {
		t.Helper()
		gh.mu.Lock()
		gh.headSHA = head
		gh.mu.Unlock()
		ev := PullRequestEvent{
			Action: action,
			Number: 42,
			PullRequest: PullRequestBody{
				Number: 42,
				State:  "open",
				Title:  "Test PR",
				Base:   GitCommitRef{SHA: baseSHA, Ref: "main"},
				Head:   GitCommitRef{SHA: head, Ref: "feat"},
			},
			Repository:   RepositoryBody{ID: 1, Name: "widget", FullName: "acme/widget", Private: true, Owner: AccountOwner{Login: "acme"}},
			Installation: InstallationRef{ID: 99},
		}
		// GitHub sends `before`, and it must not count as reviewed.
		raw, _ := json.Marshal(struct {
			PullRequestEvent
			Before string `json:"before,omitempty"`
		}{ev, before})
		req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(raw))
		req.Header.Set("X-GitHub-Event", "pull_request")
		req.Header.Set("X-GitHub-Delivery", deliveryID)
		req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(webhookSecret, raw))
		rr := httptest.NewRecorder()
		handler.ServeHTTP(rr, req)
		if rr.Code != http.StatusAccepted {
			t.Fatalf("webhook %s: status=%d body=%s", deliveryID, rr.Code, rr.Body.String())
		}
		if err := srv.WaitIdle(context.Background()); err != nil {
			t.Fatalf("WaitIdle: %v", err)
		}
	}

	// 1. Opened PR: full review from baseSHA, empty LastReviewedSHA.
	sendWebhook("deliv-1", "opened", "", head1)
	if len(disp.reqs) != 1 {
		t.Fatalf("expected 1 dispatch, got %d", len(disp.reqs))
	}
	if disp.reqs[0].LastReviewedSHA != "" {
		t.Fatalf("expected empty LastReviewedSHA on opened PR, got %q", disp.reqs[0].LastReviewedSHA)
	}
	if runner.sliceCalls[0].Since != baseSHA {
		t.Fatalf("expected initial SlicePROptions.Since=%q, got %q", baseSHA, runner.sliceCalls[0].Since)
	}

	// 1b. A push while that review is unfinished: still a full review.
	head1b := strings.Repeat("e", 40)
	sendWebhook("deliv-1b", "synchronize", head1, head1b)
	if len(disp.reqs) != 2 || disp.reqs[1].LastReviewedSHA != "" || runner.sliceCalls[1].Since != baseSHA {
		t.Fatalf("a push over an unreviewed commit must be reviewed in full: reqs=%+v slices=%+v", disp.reqs, runner.sliceCalls)
	}

	// 2. Complete that newest review, so the server tracks lastReviewed = head1b.
	record := makeSignedReviewRecord(t, keyID, priv, dc.VerdictPassed, nil)
	record.SubjectHash, record.CriterionSHA256 = testReviewDigests(baseSHA, head1b)
	if err := record.Sign(keyID, priv); err != nil {
		t.Fatal(err)
	}
	cbPayload := ReviewCallbackPayload{
		Schema:         ReviewCallbackSchema,
		JobID:          "deliv-1b",
		InstallationID: 99,
		CheckRunID:     disp.reqs[1].CheckRunID,
		Owner:          "acme",
		Repo:           "widget",
		PullNumber:     42,
		BaseSHA:        baseSHA,
		HeadSHA:        head1b,
		FilesReviewed:  []string{"file01.go"},
		ReviewRecord:   record,
		Redaction:      "dcredact",
	}
	cbBytes, _ := json.Marshal(cbPayload)
	ts := strconv.FormatInt(now.Unix(), 10)
	cbReq := httptest.NewRequest(http.MethodPost, DefaultReviewCallbackPath, bytes.NewReader(cbBytes))
	cbReq.Header.Set(HeaderAppTimestamp, ts)
	cbReq.Header.Set(HeaderAppSignature, ComputeAppServiceSignature(callbackSecret, http.MethodPost, DefaultReviewCallbackPath, ts, cbBytes))
	cbRR := httptest.NewRecorder()
	handler.ServeHTTP(cbRR, cbReq)
	if cbRR.Code != http.StatusOK {
		t.Fatalf("callback status=%d body=%s", cbRR.Code, cbRR.Body.String())
	}

	// 3. Synchronize push to head2: LastReviewedSHA and SlicePROptions.Since must be head1b.
	sendWebhook("deliv-2", "synchronize", head1b, head2)
	if len(disp.reqs) != 3 {
		t.Fatalf("expected 3 dispatches, got %d", len(disp.reqs))
	}
	if disp.reqs[2].LastReviewedSHA != head1b {
		t.Fatalf("expected LastReviewedSHA=%q on synchronize, got %q", head1b, disp.reqs[2].LastReviewedSHA)
	}
	if runner.sliceCalls[2].Since != head1b {
		t.Fatalf("expected incremental SlicePROptions.Since=%q, got %q", head1b, runner.sliceCalls[2].Since)
	}

	// 4. Force-push to head3 where incremental slice fails on head1b -> falls back to baseSHA and clears LastReviewedSHA.
	runner.mu.Lock()
	runner.failIfSince = head1b
	runner.mu.Unlock()
	sendWebhook("deliv-3", "synchronize", head2, head3)
	if len(disp.reqs) != 4 {
		t.Fatalf("expected 4 dispatches after force-push fallback, got %d", len(disp.reqs))
	}
	if disp.reqs[3].LastReviewedSHA != "" {
		t.Fatalf("expected empty LastReviewedSHA after force-push slice fallback, got %q", disp.reqs[3].LastReviewedSHA)
	}
	if got := runner.sliceCalls[len(runner.sliceCalls)-1].Since; got != baseSHA {
		t.Fatalf("expected fallback SlicePROptions.Since=%q, got %q", baseSHA, got)
	}
}

func TestPostInlineReviewResolvesAddressedThreadsOnIncrementalAndCleanPush(t *testing.T) {
	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	lastSHA := strings.Repeat("c", 40)

	fpActive := prgate.FindingFingerprint("file01.go", "bug", "still bad")
	fpFixed := prgate.FindingFingerprint("file02.go", "bug", "fixed bad")

	threads := []prgate.ReviewThread{
		{ID: "PRRT_active", Path: "file01.go", BotAuthored: true, IsOutdated: true, RootBody: "Active\n\n" + prgate.FindingMarker(fpActive)},
		{ID: "PRRT_fixed", Path: "file02.go", BotAuthored: true, IsOutdated: true, RootBody: "Fixed\n\n" + prgate.FindingMarker(fpFixed)},
		{ID: "PRRT_human", Path: "file02.go", BotAuthored: false, IsOutdated: true, RootBody: "Human\n\n" + prgate.FindingMarker(fpFixed)},
	}
	// 8 open bot threads on untouched files file03.go..file10.go must remain open on incremental review.
	for i := 3; i <= 10; i++ {
		p := fmt.Sprintf("file%02d.go", i)
		fp := prgate.FindingFingerprint(p, "bug", fmt.Sprintf("untouched_%d", i))
		threads = append(threads, prgate.ReviewThread{
			ID: fmt.Sprintf("PRRT_untouched_%d", i), Path: p, BotAuthored: true, IsOutdated: true,
			RootBody: "Untouched\n\n" + prgate.FindingMarker(fp),
		})
	}

	gh := &threadCapableMockGitHub{
		headSHA: headSHA,
		threads: threads,
	}
	srv := NewServer(ServerConfig{
		WebhookSecret:              "wh",
		GitHub:                     gh,
		EnableInlineReviewComments: true,
		WorkerCount:                1,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	// 1. Incremental push with 1 active finding in file01.go and 2 reviewed files:
	// resolves PRRT_fixed only, keeps PRRT_active, PRRT_human, and all 8 untouched threads open.
	isolated := dc.ReviewIsolation{Probe: dc.IsolationPassed}
	incPayload := ReviewCallbackPayload{
		JobID:              "job-inc-1",
		InstallationID:     1,
		CheckRunID:         10,
		Owner:              "acme",
		Repo:               "widget",
		PullNumber:         42,
		BaseSHA:            baseSHA,
		HeadSHA:            headSHA,
		IncrementalFromSHA: lastSHA,
		FilesReviewed:      []string{"file01.go", "file02.go"},
		ReviewRecord:       dc.ReviewRecord{Isolation: isolated, Reviewers: []dc.ReviewerRun{{ID: "r1", Status: dc.ReviewerCompleted}, {ID: "r2", Status: dc.ReviewerCompleted}}},
	}
	placed := []PRReviewComment{{
		Path: "file01.go", Line: 12, Side: "RIGHT", Severity: "major",
		Category: "bug", Quote: "still bad", Body: "Still bad",
	}}
	res, inlined := srv.postInlineReview(context.Background(), "tok", incPayload, true, placed)
	if !inlined || res.posted != 1 || res.resolved != 1 {
		t.Fatalf("unexpected incremental postInlineReview result: res=%+v inlined=%v", res, inlined)
	}
	if !slices.Equal(gh.resolvedIDs, []string{"PRRT_fixed"}) {
		t.Fatalf("expected only PRRT_fixed resolved, got %v", gh.resolvedIDs)
	}

	// 2. Clean follow-up push (zero placed findings) on file01.go:
	// resolves PRRT_active and PRRT_fixed without posting any empty PR review.
	gh.mu.Lock()
	gh.resolvedIDs = nil
	gh.reviewsPosted = nil
	gh.mu.Unlock()

	cleanPayload := incPayload
	cleanPayload.JobID = "job-clean-2"
	cleanPayload.FilesReviewed = []string{"file01.go"}
	resClean, inlinedClean := srv.postInlineReview(context.Background(), "tok", cleanPayload, true, nil)
	if inlinedClean {
		t.Fatalf("expected inlined=false when zero findings placed")
	}
	if resClean.resolved != 1 {
		t.Fatalf("expected 1 thread resolved on clean push, got %d", resClean.resolved)
	}
	if !slices.Equal(gh.resolvedIDs, []string{"PRRT_active"}) {
		t.Fatalf("expected PRRT_active resolved on clean push, got %v", gh.resolvedIDs)
	}
	if len(gh.reviewsPosted) != 0 {
		t.Fatalf("expected zero empty reviews posted on clean push, got %d", len(gh.reviewsPosted))
	}
}

func TestHTTPGitHubClientGraphQLReviewThreadsAndNonRepeatableMutation(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}

	var (
		mu             sync.Mutex
		mutationCalls  int
		failNextMut502 bool
	)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/app" {
			_ = json.NewEncoder(w).Encode(map[string]string{"slug": "devcouncil-app"})
			return
		}
		if r.URL.Path != "/graphql" {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		var req struct {
			Query     string         `json:"query"`
			Variables map[string]any `json:"variables"`
		}
		_ = json.NewDecoder(r.Body).Decode(&req)

		mu.Lock()
		defer mu.Unlock()

		if strings.Contains(req.Query, "resolveReviewThread") {
			mutationCalls++
			if failNextMut502 {
				failNextMut502 = false
				w.WriteHeader(http.StatusBadGateway)
				_, _ = w.Write([]byte(`{"message":"bad gateway"}`))
				return
			}
			tid, _ := req.Variables["threadId"].(string)
			if tid == "PRRT_already" {
				_ = json.NewEncoder(w).Encode(map[string]any{
					"errors": []map[string]string{{"message": "already resolved"}},
				})
				return
			}
			_ = json.NewEncoder(w).Encode(map[string]any{
				"data": map[string]any{
					"resolveReviewThread": map[string]any{
						"thread": map[string]any{"id": tid, "isResolved": true},
					},
				},
			})
			return
		}

		_ = json.NewEncoder(w).Encode(map[string]any{
			"data": map[string]any{
				"repository": map[string]any{
					"pullRequest": map[string]any{
						"reviewThreads": map[string]any{
							"pageInfo": map[string]any{"hasNextPage": false, "endCursor": ""},
							"nodes": []map[string]any{
								{
									"id": "PRRT_bot", "isResolved": false, "path": "a.go",
									"comments": map[string]any{
										"nodes": []map[string]any{{
											"body":   "Bot comment",
											"author": map[string]any{"__typename": "Bot", "login": "devcouncil-app"},
										}},
									},
								},
								{
									"id": "PRRT_human", "isResolved": false, "path": "a.go",
									"comments": map[string]any{
										"nodes": []map[string]any{{
											"body":   "Human comment",
											"author": map[string]any{"__typename": "User", "login": "devcouncil-app"},
										}},
									},
								},
							},
						},
					},
				},
			},
		})
	}))
	defer srv.Close()

	httpClient := &HTTPGitHubClient{
		AppID:      "12345",
		PrivateKey: privKey,
		APIBase:    srv.URL,
		HTTPClient: srv.Client(),
		Sleep:      func(context.Context, time.Duration) error { return nil },
	}
	client := &ScrubbingGitHubClient{Inner: httpClient}

	threads, err := client.ListOwnReviewThreads(context.Background(), "tok", "acme", "widget", 42)
	if err != nil {
		t.Fatalf("ListOwnReviewThreads: %v", err)
	}
	if len(threads) != 2 || !threads[0].BotAuthored || threads[1].BotAuthored {
		t.Fatalf("unexpected bot ownership classification: %+v", threads)
	}
	if err := client.ResolveReviewThread(context.Background(), "tok", "PRRT_bot"); err != nil {
		t.Fatalf("ResolveReviewThread: %v", err)
	}
	if err := client.ResolveReviewThread(context.Background(), "tok", "PRRT_already"); err != nil {
		t.Fatalf("expected already resolved to succeed as no-op, got %v", err)
	}

	// Non-repeatable mutation must not retry on 502.
	mu.Lock()
	failNextMut502 = true
	before := mutationCalls
	mu.Unlock()
	if err := client.ResolveReviewThread(context.Background(), "tok", "PRRT_502"); err == nil {
		t.Fatalf("expected 502 error")
	}
	mu.Lock()
	attempts := mutationCalls - before
	mu.Unlock()
	if attempts != 1 {
		t.Fatalf("expected non-repeatable GraphQL mutation to attempt once on 502, got %d", attempts)
	}
}

// A review that leaves something out must neither close threads nor become the
// commit the next review starts from.
func TestThreadsStayOpenWhenAFindingCannotBeMatched(t *testing.T) {
	headSHA := strings.Repeat("b", 40)
	fp := prgate.FindingFingerprint("file01.go", "bug", "old quote")
	other := prgate.FindingFingerprint("file02.go", "bug", "other quote")
	isolated := dc.ReviewIsolation{Probe: dc.IsolationPassed}
	finished := []dc.ReviewerRun{{ID: "r1", Status: dc.ReviewerCompleted}, {ID: "r2", Status: dc.ReviewerCompleted}}
	open := func(location string) []dc.ReviewFinding {
		return []dc.ReviewFinding{{ID: "f1", Severity: dc.SeverityMajor, Resolution: dc.ResolutionOpen, Summary: "Still bad", Location: location}}
	}
	for name, tc := range map[string]struct {
		record dc.ReviewRecord
		err    string
		whole  bool
		want   []string
	}{
		"clean":                       {dc.ReviewRecord{Isolation: isolated, Reviewers: finished}, "", true, []string{"one", "two"}},
		"same file, no quote":         {dc.ReviewRecord{Isolation: isolated, Reviewers: finished, Findings: open("file01.go:3")}, "", true, []string{"two"}},
		"same file, no line":          {dc.ReviewRecord{Isolation: isolated, Reviewers: finished, Findings: open("file01.go")}, "", true, []string{"two"}},
		"no file":                     {dc.ReviewRecord{Isolation: isolated, Reviewers: finished, Findings: open("")}, "", true, nil},
		"a reviewer failed":           {dc.ReviewRecord{Isolation: isolated, Reviewers: append(slices.Clone(finished), dc.ReviewerRun{ID: "r3", Status: dc.ReviewerFailed})}, "", false, nil},
		"the worker reported a fault": {dc.ReviewRecord{Isolation: isolated, Reviewers: finished}, "budget spent", false, nil},
	} {
		t.Run(name, func(t *testing.T) {
			gh := &threadCapableMockGitHub{headSHA: headSHA, threads: []prgate.ReviewThread{
				{ID: "one", Path: "file01.go", BotAuthored: true, RootBody: "Old\n\n" + prgate.FindingMarker(fp)},
				{ID: "two", Path: "file02.go", BotAuthored: true, RootBody: "Old\n\n" + prgate.FindingMarker(other)},
			}}
			srv := NewServer(ServerConfig{WebhookSecret: "wh", GitHub: gh, EnableInlineReviewComments: true, WorkerCount: 1})
			defer func() { _ = srv.Shutdown(context.Background()) }()
			payload := ReviewCallbackPayload{
				JobID: "job", InstallationID: 1, CheckRunID: 10, Owner: "acme", Repo: "widget", PullNumber: 42,
				BaseSHA: strings.Repeat("a", 40), HeadSHA: headSHA, ReviewRecord: tc.record, Error: tc.err,
			}
			if got := reviewIsWhole(payload); got != tc.whole {
				t.Errorf("reviewIsWhole = %v, want %v", got, tc.whole)
			}
			placed, _ := placeableFindings(payload.ReviewRecord)
			srv.postInlineReview(context.Background(), "tok", payload, true, placed)
			if !slices.Equal(gh.resolvedIDs, tc.want) {
				t.Errorf("resolved %v, want %v", gh.resolvedIDs, tc.want)
			}
		})
	}
}
