package prgateapp

import (
	"bytes"
	"context"
	"crypto"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"encoding/pem"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	testBaseSHA   = "1111111111111111111111111111111111111111"
	testHeadSHA   = "2222222222222222222222222222222222222222"
	testSecret    = "whsec_test_super_secret_key_12345"
	testAppSecret = "test-pr-gate-app-secret-0123456789"
)

type fakeGitHub struct {
	mu            sync.Mutex
	tokenCalls    int
	createCalls   []CheckRunRequest
	updateCalls   []CheckRunRequest
	listCalls     []listOpenPRsCall
	filesCalls    []int
	tokenToReturn string
	tokenErr      error
	checkErr      error
	openPRs       []OpenPullRequest
	openPRsErr    error
	prFiles       map[int][]PullRequestFile
	prFilesErr    error
}

type listOpenPRsCall struct {
	baseRef string
	limit   int
}

func (f *fakeGitHub) CreateInstallationToken(_ context.Context, _ int64, _ string) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.tokenCalls++
	if f.tokenErr != nil {
		return "", f.tokenErr
	}
	if f.tokenToReturn != "" {
		return f.tokenToReturn, nil
	}
	return "ghs_test_installation_token", nil
}

func (f *fakeGitHub) CreateCheckRun(_ context.Context, _, _, _ string, req CheckRunRequest) (*CheckRunResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.checkErr != nil {
		return nil, f.checkErr
	}
	f.createCalls = append(f.createCalls, req)
	return &CheckRunResponse{ID: int64(100 + len(f.createCalls))}, nil
}

func (f *fakeGitHub) UpdateCheckRun(_ context.Context, _, _, _ string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.checkErr != nil {
		return nil, f.checkErr
	}
	f.updateCalls = append(f.updateCalls, req)
	return &CheckRunResponse{ID: id}, nil
}

func (f *fakeGitHub) ListOpenPullRequests(_ context.Context, _, _, _, baseRef string, limit int) ([]OpenPullRequest, bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.listCalls = append(f.listCalls, listOpenPRsCall{baseRef: baseRef, limit: limit})
	if f.openPRsErr != nil {
		return nil, false, f.openPRsErr
	}
	if limit <= 0 {
		limit = DefaultMaxPeerPRs
	}
	if len(f.openPRs) > limit {
		out := make([]OpenPullRequest, limit)
		copy(out, f.openPRs[:limit])
		return out, true, nil
	}
	out := make([]OpenPullRequest, len(f.openPRs))
	copy(out, f.openPRs)
	return out, false, nil
}

func (f *fakeGitHub) GetPullRequestFiles(_ context.Context, _, _, _ string, pullNumber int) ([]PullRequestFile, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.filesCalls = append(f.filesCalls, pullNumber)
	if f.prFilesErr != nil {
		return nil, f.prFilesErr
	}
	files := f.prFiles[pullNumber]
	out := make([]PullRequestFile, len(files))
	copy(out, files)
	return out, nil
}

func (f *fakeGitHub) finalCheckRuns() []CheckRunRequest {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]CheckRunRequest, len(f.updateCalls))
	copy(out, f.updateCalls)
	return out
}

type fakeEntitlement struct {
	mu     sync.Mutex
	calls  []EntitlementRequest
	result EntitlementResult
	err    error
}

func (f *fakeEntitlement) CheckPrivateRepo(_ context.Context, req EntitlementRequest) (EntitlementResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.result, f.err
}

type fakeRunner struct {
	mu     sync.Mutex
	calls  []RunRequest
	report prgate.Report
	err    error
	block  chan struct{}
}

func (f *fakeRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	if f.block != nil {
		select {
		case <-f.block:
		case <-ctx.Done():
			return prgate.Report{}, ctx.Err()
		}
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.report, f.err
}

func makePRPayload(t *testing.T, private bool, visibility string) []byte {
	t.Helper()
	ev := PullRequestEvent{
		Action: "opened",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{SHA: testBaseSHA},
			Head:   GitCommitRef{SHA: testHeadSHA},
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

func postWebhook(handler http.Handler, body []byte, sig, deliveryID, eventType string) *httptest.ResponseRecorder {
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	if sig != "" {
		req.Header.Set("X-Hub-Signature-256", sig)
	}
	if deliveryID != "" {
		req.Header.Set("X-GitHub-Delivery", deliveryID)
	}
	if eventType != "" {
		req.Header.Set("X-GitHub-Event", eventType)
	}
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	return rec
}

func waitIdle(t *testing.T, srv *Server) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.WaitIdle(ctx); err != nil {
		t.Fatalf("WaitIdle timed out: %v", err)
	}
}

func passingReport() prgate.Report {
	return prgate.Report{
		Schema:  prgate.SchemaVersion,
		Outcome: prgate.OutcomeSuccess,
		Mode:    "enforce",
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		Summary: prgate.SummaryCounts{ChangedFiles: 2},
		Blast:   prgate.BlastQualification{Available: true, Complete: true},
	}
}

// TestSharedCrossRepoEntitlementKATVector asserts the locked cross-repo C2
// HMAC-SHA256 fixture vector (#74) shared between DevCouncil and gitpulse-relay.
func TestSharedCrossRepoEntitlementKATVector(t *testing.T) {
	const (
		secret = "test-pr-gate-app-secret-0123456789"
		ts     = "1700000000"
		body   = `{"head_sha":"0123456789abcdef0123456789abcdef01234567","installation_id":777,"repository_id":"42","repository_name":"acme/private-repo","repository_owner_id":1001,"repository_visibility":"private"}`
	)
	// Verify deterministic JSON serialization matches the fixture byte-for-byte.
	marshaled, err := json.Marshal(EntitlementRequest{
		HeadSHA:              "0123456789abcdef0123456789abcdef01234567",
		InstallationID:       777,
		RepositoryID:         "42",
		RepositoryName:       "acme/private-repo",
		RepositoryOwnerID:    1001,
		RepositoryVisibility: "private",
	})
	if err != nil {
		t.Fatalf("marshal KAT request: %v", err)
	}
	if string(marshaled) != body {
		t.Fatalf("KAT JSON mismatch:\n got: %s\nwant: %s", string(marshaled), body)
	}
	sig := ComputeAppServiceSignature(secret, http.MethodPost, DefaultEntitlementPath, ts, marshaled)
	const wantSig = "sha256=3ea26854e4fcf95bcbb21683168b17dd101bac0c69a6f74dcc740769fab21f06"
	if sig != wantSig {
		t.Fatalf("KAT signature mismatch:\n got: %s\nwant: %s", sig, wantSig)
	}
	if !VerifyAppServiceSignature(secret, http.MethodPost, DefaultEntitlementPath, ts, marshaled, sig) {
		t.Fatalf("VerifyAppServiceSignature failed for valid KAT")
	}
	if VerifyAppServiceSignature("wrong-secret", http.MethodPost, DefaultEntitlementPath, ts, marshaled, sig) {
		t.Fatalf("VerifyAppServiceSignature accepted wrong secret")
	}
}

func TestWebhookSignatureInvalidAndFailClosedWhenUnset(t *testing.T) {
	body := makePRPayload(t, false, "public")

	unsetSrv := NewServer(ServerConfig{})
	defer unsetSrv.Shutdown(context.Background())
	rec := postWebhook(unsetSrv.Handler(), body, ComputeWebhookSignature("any", body), "deliv-unset", "pull_request")
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("expected 503 when secret unset, got %d (%s)", rec.Code, rec.Body.String())
	}

	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	rec = postWebhook(srv.Handler(), body, "sha256="+strings.Repeat("a", 64), "deliv-bad-sig", "pull_request")
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401 on bad signature, got %d (%s)", rec.Code, rec.Body.String())
	}

	rec = postWebhook(srv.Handler(), body, "", "deliv-missing-sig", "pull_request")
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401 on missing signature, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)
	if len(runner.calls) != 0 || len(gh.createCalls) != 0 {
		t.Fatalf("invalid signatures must never invoke runner or GitHub API")
	}
}

func TestWebhookAsync202AcceptedAndDuplicateDeliveryReplayIgnored(t *testing.T) {
	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)
	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	rec1 := postWebhook(srv.Handler(), body, sig, "delivery-replay-1", "pull_request")
	if rec1.Code != http.StatusAccepted {
		t.Fatalf("first delivery expected 202 Accepted, got %d (%s)", rec1.Code, rec1.Body.String())
	}
	rec2 := postWebhook(srv.Handler(), body, sig, "delivery-replay-1", "pull_request")
	if rec2.Code != http.StatusOK {
		t.Fatalf("replay delivery expected 200 duplicate_ignored, got %d (%s)", rec2.Code, rec2.Body.String())
	}
	if rec2.Header().Get("X-DevCouncil-Duplicate") != "true" {
		t.Fatalf("expected X-DevCouncil-Duplicate: true on replay, got %q", rec2.Header().Get("X-DevCouncil-Duplicate"))
	}
	waitIdle(t, srv)
	if len(runner.calls) != 1 || len(gh.createCalls) != 1 || len(gh.finalCheckRuns()) != 1 {
		t.Fatalf("expected 1 runner, 1 initial in_progress check, 1 final update; got runner=%d create=%d update=%d",
			len(runner.calls), len(gh.createCalls), len(gh.finalCheckRuns()))
	}
	if gh.createCalls[0].Status != "in_progress" {
		t.Fatalf("expected initial check run status in_progress, got %q", gh.createCalls[0].Status)
	}
	if gh.finalCheckRuns()[0].Conclusion != "success" {
		t.Fatalf("expected final conclusion success, got %q", gh.finalCheckRuns()[0].Conclusion)
	}
}

func TestTransientFailureClearsDeliveryCacheForRedelivery(t *testing.T) {
	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)
	gh := &fakeGitHub{tokenErr: errors.New("github 502")}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	rec1 := postWebhook(srv.Handler(), body, sig, "delivery-retry-1", "pull_request")
	if rec1.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec1.Code)
	}
	waitIdle(t, srv)
	if len(runner.calls) != 0 {
		t.Fatalf("runner should not run when token failed")
	}

	// Clear error and redeliver the exact same delivery ID: must be accepted & processed (C4).
	gh.mu.Lock()
	gh.tokenErr = nil
	gh.mu.Unlock()

	rec2 := postWebhook(srv.Handler(), body, sig, "delivery-retry-1", "pull_request")
	if rec2.Code != http.StatusAccepted {
		t.Fatalf("redelivery after failure must be accepted (202), got %d (%s)", rec2.Code, rec2.Body.String())
	}
	waitIdle(t, srv)
	if len(gh.finalCheckRuns()) != 1 || gh.finalCheckRuns()[0].Conclusion != "success" {
		t.Fatalf("expected successful redelivery check run, got %+v", gh.finalCheckRuns())
	}
}

func TestRateLimitAndQueueBackpressureFailClosed(t *testing.T) {
	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)

	// 1. Per-installation rate limit (C5)
	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret:      testSecret,
		GitHub:             gh,
		Runner:             runner,
		RateLimitPerMinute: 1,
	})
	defer srv.Shutdown(context.Background())

	rec1 := postWebhook(srv.Handler(), body, sig, "rate-1", "pull_request")
	if rec1.Code != http.StatusAccepted {
		t.Fatalf("first request expected 202, got %d", rec1.Code)
	}
	rec2 := postWebhook(srv.Handler(), body, sig, "rate-2", "pull_request")
	if rec2.Code != http.StatusTooManyRequests {
		t.Fatalf("second request expected 429 rate_limited, got %d (%s)", rec2.Code, rec2.Body.String())
	}
	waitIdle(t, srv)

	// 2. Queue saturation returns 503 and clears delivery ID (C4 + C5)
	blocker := make(chan struct{})
	qRunner := &fakeRunner{report: passingReport(), block: blocker}
	qSrv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        &fakeGitHub{},
		Runner:        qRunner,
		WorkerCount:   1,
		QueueCapacity: 1,
	})
	defer func() {
		close(blocker)
		_ = qSrv.Shutdown(context.Background())
	}()

	// Job 1 enters worker; Job 2 fills queue buffer of size 1; Job 3 must 503.
	_ = postWebhook(qSrv.Handler(), body, sig, "q-1", "pull_request")
	time.Sleep(30 * time.Millisecond)
	_ = postWebhook(qSrv.Handler(), body, sig, "q-2", "pull_request")
	rec3 := postWebhook(qSrv.Handler(), body, sig, "q-3", "pull_request")
	if rec3.Code != http.StatusServiceUnavailable {
		t.Fatalf("overflow request expected 503 worker_queue_full, got %d (%s)", rec3.Code, rec3.Body.String())
	}
}

func TestAllowlistedSubprocessEnvStripsHostSecrets(t *testing.T) {
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "top-secret-webhook")
	t.Setenv("GITPULSE_PR_GATE_APP_SECRET", "top-secret-relay")
	t.Setenv("DEVCOUNCIL_RELAY_TOKEN", "top-secret-token")
	t.Setenv("DEVCOUNCIL_APP_PRIVATE_KEY_FILE", "/etc/secrets/app.pem")

	env := allowlistedSubprocessEnv("/tmp/isolated-home", "/tmp/isolated-tmp")
	joined := strings.Join(env, "\n")
	for _, forbidden := range []string{
		"DEVCOUNCIL_WEBHOOK_SECRET",
		"GITPULSE_PR_GATE_APP_SECRET",
		"DEVCOUNCIL_RELAY_TOKEN",
		"DEVCOUNCIL_APP_PRIVATE_KEY_FILE",
		"top-secret",
	} {
		if strings.Contains(joined, forbidden) {
			t.Fatalf("allowlistedSubprocessEnv leaked %q in env:\n%s", forbidden, joined)
		}
	}
	if !strings.Contains(joined, "HOME=/tmp/isolated-home") {
		t.Fatalf("expected isolated HOME in env: %s", joined)
	}
}

func TestPublicPRRunsFreeWithoutCallingRelayEntitlement(t *testing.T) {
	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{result: EntitlementResult{Allowed: false, ReasonCode: "should_not_be_called"}}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	rec := postWebhook(srv.Handler(), body, sig, "delivery-public-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)
	if len(ent.calls) != 0 {
		t.Fatalf("public repo must NEVER call relay entitlement checker, got %d calls", len(ent.calls))
	}
	if len(runner.calls) != 1 {
		t.Fatalf("expected 1 runner call, got %d", len(runner.calls))
	}
	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected 1 completed check run, got %d", len(finals))
	}
	cr := finals[0]
	if cr.Name != CheckRunName || cr.Conclusion != "success" || cr.HeadSHA != testHeadSHA {
		t.Fatalf("unexpected check run: %+v", cr)
	}
}

func TestPrivatePREntitledPassesAndPostsSanitizedAnnotations(t *testing.T) {
	body := makePRPayload(t, true, "private")
	sig := ComputeWebhookSignature(testSecret, body)
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{result: EntitlementResult{Allowed: true, Tier: "team"}}
	rep := passingReport()
	rep.Outcome = prgate.OutcomeFailure
	rep.Summary.BlockingFindings = 1
	rep.Findings = []prgate.FindingItem{
		{
			ID:       "f1",
			GapType:  "stub_or_placeholder",
			Severity: "high",
			Blocking: true,
			Path:     "pkg/billing/calc.go",
			Line:     27,
			Message:  "Unimplemented stub detected\nin line 27",
		},
	}
	runner := &fakeRunner{report: rep}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	rec := postWebhook(srv.Handler(), body, sig, "delivery-priv-ok", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)
	if len(ent.calls) != 1 || ent.calls[0].RepositoryName != "acme/widget" || ent.calls[0].RepositoryID != "42" || ent.calls[0].RepositoryOwnerID != 1001 || ent.calls[0].HeadSHA != testHeadSHA {
		t.Fatalf("unexpected entitlement call: %+v", ent.calls)
	}
	if len(runner.calls) != 1 {
		t.Fatalf("expected runner to execute for entitled private repo")
	}
	cr := gh.finalCheckRuns()[0]
	if cr.Conclusion != "failure" {
		t.Fatalf("expected blocking finding conclusion failure, got %q", cr.Conclusion)
	}
	if len(cr.Output.Annotations) != 1 || cr.Output.Annotations[0].Path != "pkg/billing/calc.go" || cr.Output.Annotations[0].StartLine != 27 {
		t.Fatalf("unexpected annotations: %+v", cr.Output.Annotations)
	}
	if strings.Contains(cr.Output.Annotations[0].Message, "\n") {
		t.Fatalf("annotation message must strip control characters: %q", cr.Output.Annotations[0].Message)
	}
}

func TestPrivatePRQuotaAndTierDeniedFailClosed(t *testing.T) {
	var mu sync.Mutex
	var relayStatus int
	var relayPayload string
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != DefaultEntitlementPath {
			t.Errorf("unexpected relay path %q", r.URL.Path)
			w.WriteHeader(http.StatusNotFound)
			return
		}
		rawBody, _ := io.ReadAll(r.Body)
		ts := r.Header.Get(HeaderAppTimestamp)
		sig := r.Header.Get(HeaderAppSignature)
		if !VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, ts, rawBody, sig) {
			t.Errorf("relay HMAC verification failed: ts=%q sig=%q", ts, sig)
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		var req EntitlementRequest
		if err := json.Unmarshal(rawBody, &req); err != nil || req.RepositoryID != "42" || req.RepositoryOwnerID != 1001 || req.HeadSHA != testHeadSHA {
			t.Errorf("unexpected entitlement payload: %s", string(rawBody))
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		mu.Lock()
		st, pl := relayStatus, relayPayload
		mu.Unlock()
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(st)
		_, _ = w.Write([]byte(pl))
	}))
	defer relaySrv.Close()

	entClient := &RelayEntitlementClient{
		BaseURL:      relaySrv.URL,
		ServiceToken: testAppSecret,
	}

	cases := []struct {
		name           string
		status         int
		payload        string
		wantConclusion string
	}{
		{
			name:           "feature_required_403",
			status:         http.StatusForbidden,
			payload:        `{"allowed":false,"error":"feature_required","tier_required":true}`,
			wantConclusion: "action_required",
		},
		{
			name:           "quota_exceeded_429",
			status:         http.StatusTooManyRequests,
			payload:        `{"allowed":false,"error":"pr_gate_quota_exceeded","quota_limited":true}`,
			wantConclusion: "action_required",
		},
		{
			name:           "relay_500_fail_closed",
			status:         http.StatusInternalServerError,
			payload:        `{"error":"internal"}`,
			wantConclusion: "failure",
		},
	}

	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			mu.Lock()
			relayStatus = tc.status
			relayPayload = tc.payload
			mu.Unlock()

			gh := &fakeGitHub{}
			runner := &fakeRunner{report: passingReport()}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Entitlements:  entClient,
				Runner:        runner,
			})
			defer srv.Shutdown(context.Background())

			body := makePRPayload(t, true, "private")
			sig := ComputeWebhookSignature(testSecret, body)
			rec := postWebhook(srv.Handler(), body, sig, "delivery-deny-"+string(rune('a'+i)), "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
			}
			waitIdle(t, srv)
			if len(runner.calls) != 0 {
				t.Fatalf("unentitled private PR must NEVER invoke runner")
			}
			finals := gh.finalCheckRuns()
			if len(finals) != 1 {
				t.Fatalf("expected 1 completed check run posted, got %d", len(finals))
			}
			got := finals[0].Conclusion
			if got != tc.wantConclusion {
				t.Fatalf("expected conclusion %q, got %q", tc.wantConclusion, got)
			}
			if got == "neutral" || got == "success" {
				t.Fatalf("denied private PR must never conclude %q", got)
			}
		})
	}
}

func TestDegradedEvaluationAlwaysConcludesFailureNeverNeutral(t *testing.T) {
	cases := []struct {
		name   string
		report prgate.Report
		runErr error
	}{
		{
			name: "degraded_outcome_error",
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Outcome: prgate.OutcomeError,
				Mode:    "enforce",
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
				Summary: prgate.SummaryCounts{Degraded: 1},
				Degraded: []prgate.DegradedItem{
					{Code: "devmap_unavailable", Message: "devmap build timed out"},
				},
			},
		},
		{
			name: "degraded_items_even_if_outcome_claims_success",
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Outcome: prgate.OutcomeSuccess,
				Mode:    "enforce",
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
				Summary: prgate.SummaryCounts{Degraded: 1},
				Degraded: []prgate.DegradedItem{
					{Code: "blast_incomplete", Path: "pkg/core.go", Message: "walk incomplete"},
				},
			},
		},
		{
			name:   "runner_process_error",
			runErr: errors.New("shallow clone timeout"),
		},
	}

	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			gh := &fakeGitHub{}
			runner := &fakeRunner{report: tc.report, err: tc.runErr}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Runner:        runner,
			})
			defer srv.Shutdown(context.Background())

			body := makePRPayload(t, false, "public")
			sig := ComputeWebhookSignature(testSecret, body)
			rec := postWebhook(srv.Handler(), body, sig, "delivery-deg-"+string(rune('a'+i)), "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
			}
			waitIdle(t, srv)
			finals := gh.finalCheckRuns()
			if len(finals) != 1 {
				t.Fatalf("expected 1 check run, got %d", len(finals))
			}
			cr := finals[0]
			if cr.Conclusion != "failure" {
				t.Fatalf("degraded MUST conclude 'failure' (NEVER 'neutral' or 'success'), got %q", cr.Conclusion)
			}
		})
	}
}

func TestHTTPGitHubClientRS256JWTAndChecksAPI(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate RSA key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(privKey),
	})
	parsedKey, err := ParseRSAPrivateKeyPEM(pemBytes)
	if err != nil {
		t.Fatalf("parse PEM key: %v", err)
	}

	var gotCreate, gotUpdate CheckRunRequest
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			auth := strings.TrimPrefix(r.Header.Get("Authorization"), "Bearer ")
			parts := strings.Split(auth, ".")
			if len(parts) != 3 {
				t.Errorf("malformed JWT: %q", auth)
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			signingInput := parts[0] + "." + parts[1]
			sigBytes, err := base64.RawURLEncoding.DecodeString(parts[2])
			if err != nil {
				t.Errorf("decode JWT sig: %v", err)
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			digest := sha256.Sum256([]byte(signingInput))
			if err := rsa.VerifyPKCS1v15(&privKey.PublicKey, crypto.SHA256, digest[:], sigBytes); err != nil {
				t.Errorf("RS256 JWT signature verification failed: %v", err)
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_minted_scoped_token"}`))

		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/check-runs":
			if r.Header.Get("Authorization") != "Bearer ghs_minted_scoped_token" {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			if err := json.NewDecoder(r.Body).Decode(&gotCreate); err != nil {
				t.Errorf("decode create check run: %v", err)
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":55501,"html_url":"https://github.com/acme/widget/runs/55501"}`))

		case r.Method == http.MethodPatch && r.URL.Path == "/repos/acme/widget/check-runs/55501":
			if r.Header.Get("Authorization") != "Bearer ghs_minted_scoped_token" {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			if err := json.NewDecoder(r.Body).Decode(&gotUpdate); err != nil {
				t.Errorf("decode update check run: %v", err)
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"id":55501,"html_url":"https://github.com/acme/widget/runs/55501"}`))

		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "123456",
		PrivateKey: parsedKey,
		APIBase:    ghSrv.URL,
		Now:        func() time.Time { return time.Unix(1_700_000_000, 0) },
	}
	token, err := client.CreateInstallationToken(context.Background(), 777, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if token != "ghs_minted_scoped_token" {
		t.Fatalf("unexpected token %q", token)
	}
	created, err := client.CreateCheckRun(context.Background(), token, "acme", "widget", CheckRunRequest{
		Name:    CheckRunName,
		HeadSHA: testHeadSHA,
		Status:  "in_progress",
		Output:  CheckRunOutput{Title: "Running", Summary: "In progress"},
	})
	if err != nil {
		t.Fatalf("CreateCheckRun: %v", err)
	}
	updated, err := client.UpdateCheckRun(context.Background(), token, "acme", "widget", created.ID, CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    testHeadSHA,
		Status:     "completed",
		Conclusion: "success",
		Output:     CheckRunOutput{Title: "Passed", Summary: "All static gates passed."},
	})
	if err != nil {
		t.Fatalf("UpdateCheckRun: %v", err)
	}
	if created.ID != 55501 || updated.ID != 55501 || gotCreate.Status != "in_progress" || gotUpdate.Conclusion != "success" {
		t.Fatalf("unexpected check run exchange: created=%+v updated=%+v create=%+v update=%+v", created, updated, gotCreate, gotUpdate)
	}
}

func makeMergeGroupPayload(t *testing.T, action string, private bool, visibility, baseSHA, headSHA string) []byte {
	t.Helper()
	ev := MergeGroupEvent{
		Action: action,
		MergeGroup: MergeGroupBody{
			BaseSHA: baseSHA,
			BaseRef: "refs/heads/main",
			HeadSHA: headSHA,
			HeadRef: "refs/heads/gh-readonly-queue/main/pr-42-1111",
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
		t.Fatalf("marshal merge_group payload: %v", err)
	}
	return b
}

func TestMergeGroupWebhookRoutingAndEntitlement(t *testing.T) {
	// 1. Public repo merge_group checks_requested -> 202 Accepted and completes Check Run.
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{result: EntitlementResult{Allowed: false, ReasonCode: "should_not_be_called"}}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	ignoredBody := makeMergeGroupPayload(t, "destroyed", false, "public", testBaseSHA, testHeadSHA)
	recIgnored := postWebhook(srv.Handler(), ignoredBody, ComputeWebhookSignature(testSecret, ignoredBody), "mg-ignored-1", "merge_group")
	if recIgnored.Code != http.StatusOK {
		t.Fatalf("expected 200 ignored_action for merge_group destroyed, got %d (%s)", recIgnored.Code, recIgnored.Body.String())
	}

	body := makeMergeGroupPayload(t, "checks_requested", false, "public", testBaseSHA, testHeadSHA)
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "mg-pub-1", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted for merge_group checks_requested, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	if len(ent.calls) != 0 {
		t.Fatalf("public merge_group must never consult relay entitlement, got %d calls", len(ent.calls))
	}
	if len(runner.calls) != 1 {
		t.Fatalf("expected 1 runner call, got %d", len(runner.calls))
	}
	if runner.calls[0].EventType != "merge_group" || runner.calls[0].BaseRef != "main" {
		t.Fatalf("unexpected runner request: %+v", runner.calls[0])
	}
	finals := gh.finalCheckRuns()
	if len(finals) != 1 || finals[0].Conclusion != "success" || finals[0].HeadSHA != testHeadSHA {
		t.Fatalf("unexpected merge_group check run: %+v", finals)
	}

	// 2. Private repo merge_group denied by entitlement -> fails closed without listing PRs or running gate.
	ghPriv := &fakeGitHub{}
	entDenied := &fakeEntitlement{result: EntitlementResult{Allowed: false, TierRequired: true, ReasonCode: "feature_required"}}
	runnerPriv := &fakeRunner{report: passingReport()}
	privSrv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        ghPriv,
		Entitlements:  entDenied,
		Runner:        runnerPriv,
	})
	defer privSrv.Shutdown(context.Background())

	privBody := makeMergeGroupPayload(t, "checks_requested", true, "private", testBaseSHA, testHeadSHA)
	recPriv := postWebhook(privSrv.Handler(), privBody, ComputeWebhookSignature(testSecret, privBody), "mg-priv-1", "merge_group")
	if recPriv.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", recPriv.Code)
	}
	waitIdle(t, privSrv)

	if len(entDenied.calls) != 1 || entDenied.calls[0].HeadSHA != testHeadSHA {
		t.Fatalf("expected private merge_group to verify entitlement, got %+v", entDenied.calls)
	}
	if len(ghPriv.listCalls) != 0 || len(runnerPriv.calls) != 0 {
		t.Fatalf("unentitled private merge_group must not list peers or run gate: list=%d runner=%d", len(ghPriv.listCalls), len(runnerPriv.calls))
	}
	if finals := ghPriv.finalCheckRuns(); len(finals) != 1 || finals[0].Conclusion != "action_required" {
		t.Fatalf("expected action_required conclusion for unentitled private merge_group, got %+v", finals)
	}
}

func TestHTTPGitHubClientListOpenPullRequestsAndFiles(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate RSA key: %v", err)
	}

	var gotPerms map[string]string
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			var reqBody struct {
				Permissions map[string]string `json:"permissions"`
			}
			if err := json.NewDecoder(r.Body).Decode(&reqBody); err != nil {
				t.Errorf("decode access_tokens body: %v", err)
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			gotPerms = reqBody.Permissions
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_scoped_read_token"}`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls":
			q := r.URL.Query()
			if q.Get("state") != "open" || q.Get("base") != "main" || q.Get("sort") != "created" || q.Get("direction") != "asc" {
				t.Errorf("unexpected pulls query: %s", r.URL.RawQuery)
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[
				{"number":10,"state":"open","base":{"sha":"` + testBaseSHA + `","ref":"main"},"head":{"sha":"3333333333333333333333333333333333333333","ref":"feat-a"}},
				{"number":11,"state":"open","base":{"sha":"` + testBaseSHA + `","ref":"main"},"head":{"sha":"4444444444444444444444444444444444444444","ref":"feat-b"}},
				{"number":12,"state":"open","base":{"sha":"` + testBaseSHA + `","ref":"main"},"head":{"sha":"5555555555555555555555555555555555555555","ref":"feat-c"}}
			]`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls/10/files":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[
				{"filename":"pkg/a.go","status":"modified"},
				{"filename":"pkg/b.go","status":"added"}
			]`))

		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "123456",
		PrivateKey: privKey,
		APIBase:    ghSrv.URL,
		Now:        func() time.Time { return time.Unix(1_700_000_000, 0) },
	}

	token, err := client.CreateInstallationToken(context.Background(), 777, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if gotPerms["contents"] != "read" || gotPerms["checks"] != "write" || gotPerms["pull_requests"] != "read" || len(gotPerms) != 3 {
		t.Fatalf("unexpected installation token permissions (must add only pull_requests: read): %+v", gotPerms)
	}

	prs, truncated, err := client.ListOpenPullRequests(context.Background(), token, "acme", "widget", "refs/heads/main", 2)
	if err != nil {
		t.Fatalf("ListOpenPullRequests: %v", err)
	}
	if !truncated || len(prs) != 2 || prs[0].Number != 10 || prs[1].Number != 11 {
		t.Fatalf("expected 2 truncated PRs (#10, #11), got len=%d truncated=%v prs=%+v", len(prs), truncated, prs)
	}

	files, err := client.GetPullRequestFiles(context.Background(), token, "acme", "widget", 10)
	if err != nil {
		t.Fatalf("GetPullRequestFiles: %v", err)
	}
	if len(files) != 2 || files[0].Filename != "pkg/a.go" || files[1].Filename != "pkg/b.go" {
		t.Fatalf("unexpected PR files: %+v", files)
	}
}

func runTestGit(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(),
		"GIT_AUTHOR_NAME=Test Author",
		"GIT_AUTHOR_EMAIL=test@example.com",
		"GIT_COMMITTER_NAME=Test Author",
		"GIT_COMMITTER_EMAIL=test@example.com",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

func writeTestFile(t *testing.T, dir, rel, content string) {
	t.Helper()
	full := filepath.Join(dir, rel)
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatalf("mkdir %s: %v", full, err)
	}
	if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
		t.Fatalf("write %s: %v", full, err)
	}
}

type localRepoPeerRunner struct {
	repoDir string
	report  prgate.Report
}

func (r *localRepoPeerRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	rep := r.report
	rep.BaseSHA = req.BaseSHA
	rep.HeadSHA = req.HeadSHA
	env := allowlistedSubprocessEnv(r.repoDir, os.TempDir())
	evaluatePeersInRepo(ctx, r.repoDir, env, "", req, &rep)
	return rep, nil
}

func TestPatchIDDeduplicationAdvisoryNotice(t *testing.T) {
	repoDir := t.TempDir()
	runTestGit(t, repoDir, "init", "-b", "main")
	writeTestFile(t, repoDir, "pkg/calc.go", "package pkg\n\nfunc Add(a, b int) int { return a + b }\n")
	runTestGit(t, repoDir, "add", ".")
	runTestGit(t, repoDir, "commit", "-m", "base commit")
	baseSHA := runTestGit(t, repoDir, "rev-parse", "HEAD")

	// Older open PR #10: modifies pkg/calc.go.
	runTestGit(t, repoDir, "checkout", "-b", "pr-10", baseSHA)
	writeTestFile(t, repoDir, "pkg/calc.go", "package pkg\n\nfunc Add(a, b int) int {\n\treturn a + b\n}\n")
	runTestGit(t, repoDir, "commit", "-am", "PR 10 formatting")
	pr10SHA := runTestGit(t, repoDir, "rev-parse", "HEAD")

	// Distinct open PR #15: modifies another file.
	runTestGit(t, repoDir, "checkout", "-b", "pr-15", baseSHA)
	writeTestFile(t, repoDir, "pkg/other.go", "package pkg\n\nfunc Sub(a, b int) int { return a - b }\n")
	runTestGit(t, repoDir, "add", ".")
	runTestGit(t, repoDir, "commit", "-m", "PR 15 distinct")
	pr15SHA := runTestGit(t, repoDir, "rev-parse", "HEAD")

	// Newer duplicate PR #42: different commit message & SHA, identical patch to PR #10.
	runTestGit(t, repoDir, "checkout", "-b", "pr-42", baseSHA)
	writeTestFile(t, repoDir, "pkg/calc.go", "package pkg\n\nfunc Add(a, b int) int {\n\treturn a + b\n}\n")
	runTestGit(t, repoDir, "commit", "-am", "PR 42 duplicate agent attempt")
	pr42SHA := runTestGit(t, repoDir, "rev-parse", "HEAD")

	if pr10SHA == pr42SHA {
		t.Fatalf("expected distinct commit SHAs for duplicate patches")
	}

	env := allowlistedSubprocessEnv(repoDir, os.TempDir())
	pid10, empty10, err := ComputeCanonicalPatchID(context.Background(), repoDir, env, baseSHA, pr10SHA)
	if err != nil || empty10 {
		t.Fatalf("ComputeCanonicalPatchID(pr10): pid=%q empty=%v err=%v", pid10, empty10, err)
	}
	pid42, empty42, err := ComputeCanonicalPatchID(context.Background(), repoDir, env, baseSHA, pr42SHA)
	if err != nil || empty42 {
		t.Fatalf("ComputeCanonicalPatchID(pr42): pid=%q empty=%v err=%v", pid42, empty42, err)
	}
	if pid10 != pid42 {
		t.Fatalf("expected matching canonical patch-id for duplicate PRs, got %q vs %q", pid10, pid42)
	}

	gh := &fakeGitHub{
		openPRs: []OpenPullRequest{
			{Number: 10, State: "open", Base: GitCommitRef{SHA: baseSHA, Ref: "main"}, Head: GitCommitRef{SHA: pr10SHA}},
			{Number: 15, State: "open", Base: GitCommitRef{SHA: baseSHA, Ref: "main"}, Head: GitCommitRef{SHA: pr15SHA}},
			{Number: 42, State: "open", Base: GitCommitRef{SHA: baseSHA, Ref: "main"}, Head: GitCommitRef{SHA: pr42SHA}},
		},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        &localRepoPeerRunner{repoDir: repoDir, report: passingReport()},
	})
	defer srv.Shutdown(context.Background())

	ev := PullRequestEvent{
		Action: "opened",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{SHA: baseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: pr42SHA, Ref: "pr-42"},
		},
		Repository: RepositoryBody{
			ID:       42,
			Name:     "widget",
			FullName: "acme/widget",
			CloneURL: "https://github.com/acme/widget.git",
			Owner:    AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 777},
	}
	body, _ := json.Marshal(ev)
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "dedup-pr-42", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected 1 check run, got %d", len(finals))
	}
	cr := finals[0]
	if cr.Conclusion != "success" {
		t.Fatalf("duplicate patch-id must be advisory (conclusion success), got %q: %s", cr.Conclusion, cr.Output.Summary)
	}
	if !strings.Contains(cr.Output.Summary, NoticeCodeDuplicatePatchID) || !strings.Contains(cr.Output.Summary, "#10") {
		t.Fatalf("expected advisory duplicate notice referencing #10 in summary, got:\n%s", cr.Output.Summary)
	}
}

func TestMergeGroupMergeTreeConflictAndFileCollisionFailClosed(t *testing.T) {
	repoDir := t.TempDir()
	runTestGit(t, repoDir, "init", "-b", "main")
	writeTestFile(t, repoDir, "pkg/shared.go", "package pkg\n\nconst Version = \"v1\"\n")
	writeTestFile(t, repoDir, "pkg/other.go", "package pkg\n\nconst A = 1\n\n\n\n\n\nconst B = 2\n")
	runTestGit(t, repoDir, "add", ".")
	runTestGit(t, repoDir, "commit", "-m", "base commit")
	baseSHA := runTestGit(t, repoDir, "rev-parse", "HEAD")

	// merge_group head commit: changes Version to v2 and A to 10.
	runTestGit(t, repoDir, "checkout", "-b", "mg-head", baseSHA)
	writeTestFile(t, repoDir, "pkg/shared.go", "package pkg\n\nconst Version = \"v2\"\n")
	writeTestFile(t, repoDir, "pkg/other.go", "package pkg\n\nconst A = 10\n\n\n\n\n\nconst B = 2\n")
	runTestGit(t, repoDir, "commit", "-am", "merge group candidate")
	mgHeadSHA := runTestGit(t, repoDir, "rev-parse", "HEAD")

	// Peer PR #20: conflicting edit to Version in pkg/shared.go.
	runTestGit(t, repoDir, "checkout", "-b", "pr-20", baseSHA)
	writeTestFile(t, repoDir, "pkg/shared.go", "package pkg\n\nconst Version = \"v3-conflict\"\n")
	runTestGit(t, repoDir, "commit", "-am", "peer 20 conflicting change")
	pr20SHA := runTestGit(t, repoDir, "rev-parse", "HEAD")

	// Peer PR #21: non-conflicting edit to bottom of pkg/other.go (file collision only).
	runTestGit(t, repoDir, "checkout", "-b", "pr-21", baseSHA)
	writeTestFile(t, repoDir, "pkg/other.go", "package pkg\n\nconst A = 1\n\n\n\n\n\nconst B = 20\n")
	runTestGit(t, repoDir, "commit", "-am", "peer 21 clean overlap")
	pr21SHA := runTestGit(t, repoDir, "rev-parse", "HEAD")

	// Verify ChangedFilesFromBlast + DetectFileCollisions directly as well.
	blastFiles := ChangedFilesFromBlast(&devmap.Blast{
		ChangedFiles: []devmap.BlastChangedFile{
			{Path: "pkg/shared.go", Status: "modified"},
			{Path: "pkg/other.go", Status: "modified"},
		},
	})
	cols := DetectFileCollisions(blastFiles, []PeerPullRequest{
		{Number: 20, ChangedFiles: []string{"pkg/shared.go"}},
		{Number: 21, ChangedFiles: []string{"pkg/other.go"}},
	})
	if len(cols) != 2 || cols[0].Path != "pkg/other.go" || cols[1].Path != "pkg/shared.go" {
		t.Fatalf("unexpected file collisions: %+v", cols)
	}

	gh := &fakeGitHub{
		openPRs: []OpenPullRequest{
			{Number: 20, State: "open", Base: GitCommitRef{SHA: baseSHA, Ref: "main"}, Head: GitCommitRef{SHA: pr20SHA}},
			{Number: 21, State: "open", Base: GitCommitRef{SHA: baseSHA, Ref: "main"}, Head: GitCommitRef{SHA: pr21SHA}},
		},
		prFiles: map[int][]PullRequestFile{
			20: {{Filename: "pkg/shared.go", Status: "modified"}},
			21: {{Filename: "pkg/other.go", Status: "modified"}},
		},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        &localRepoPeerRunner{repoDir: repoDir, report: passingReport()},
	})
	defer srv.Shutdown(context.Background())

	body := makeMergeGroupPayload(t, "checks_requested", false, "public", baseSHA, mgHeadSHA)
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "mg-conflict-1", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected 1 check run, got %d", len(finals))
	}
	cr := finals[0]
	if cr.Conclusion != "failure" {
		t.Fatalf("merge_group with merge-tree conflict MUST fail closed (conclusion failure, never neutral), got %q", cr.Conclusion)
	}
	if !strings.Contains(cr.Output.Summary, DegradedCodeMergeTreeConflict) || !strings.Contains(cr.Output.Summary, "pkg/shared.go") {
		t.Fatalf("expected merge_tree_conflict for pkg/shared.go in summary, got:\n%s", cr.Output.Summary)
	}
	if !strings.Contains(cr.Output.Summary, NoticeCodeMergeGroupFileCollision) || !strings.Contains(cr.Output.Summary, "pkg/other.go") {
		t.Fatalf("expected merge_group_file_collision for pkg/other.go in summary, got:\n%s", cr.Output.Summary)
	}
}

func TestPeerEvaluationAPIFailureFailsClosed(t *testing.T) {
	t.Run("list_open_prs_error_on_merge_group", func(t *testing.T) {
		gh := &fakeGitHub{openPRsErr: errors.New("github 503")}
		runner := &fakeRunner{report: passingReport()}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        gh,
			Runner:        runner,
		})
		defer srv.Shutdown(context.Background())

		body := makeMergeGroupPayload(t, "checks_requested", false, "public", testBaseSHA, testHeadSHA)
		rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "mg-api-err-1", "merge_group")
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)
		if len(runner.calls) != 0 {
			t.Fatalf("runner must not execute when GitHub API peer listing fails")
		}
		finals := gh.finalCheckRuns()
		if len(finals) != 1 || finals[0].Conclusion != "failure" {
			t.Fatalf("expected fail-closed failure conclusion on API error, got %+v", finals)
		}
	})

	t.Run("get_pr_files_error_on_merge_group", func(t *testing.T) {
		gh := &fakeGitHub{
			openPRs: []OpenPullRequest{
				{Number: 10, State: "open", Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: "3333333333333333333333333333333333333333"}},
			},
			prFilesErr: errors.New("github 502"),
		}
		runner := &fakeRunner{report: passingReport()}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        gh,
			Runner:        runner,
		})
		defer srv.Shutdown(context.Background())

		body := makeMergeGroupPayload(t, "checks_requested", false, "public", testBaseSHA, testHeadSHA)
		rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "mg-files-err-1", "merge_group")
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)
		if len(runner.calls) != 0 {
			t.Fatalf("runner must not execute when GetPullRequestFiles fails")
		}
		finals := gh.finalCheckRuns()
		if len(finals) != 1 || finals[0].Conclusion != "failure" {
			t.Fatalf("expected fail-closed failure conclusion on files API error, got %+v", finals)
		}
	})
}

func TestPeerComparisonCapDeterministicNotice(t *testing.T) {
	gh := &fakeGitHub{
		openPRs: []OpenPullRequest{
			{Number: 1, State: "open", Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: "3333333333333333333333333333333333333333"}},
			{Number: 2, State: "open", Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: "4444444444444444444444444444444444444444"}},
			{Number: 3, State: "open", Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: "5555555555555555555555555555555555555555"}},
		},
	}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		MaxPeerPRs:    2,
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, false, "public")
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "pr-cap-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(gh.listCalls) != 1 || gh.listCalls[0].limit != 2 {
		t.Fatalf("expected ListOpenPullRequests called with limit=2, got %+v", gh.listCalls)
	}
	if len(runner.calls) != 1 || !runner.calls[0].PeersTruncated || len(runner.calls[0].Peers) != 2 {
		t.Fatalf("expected bounded 2 peers with PeersTruncated=true, got %+v", runner.calls)
	}
	finals := gh.finalCheckRuns()
	if len(finals) != 1 || finals[0].Conclusion != "success" {
		t.Fatalf("bounded peer cap must remain non-blocking success, got %+v", finals)
	}
	if !strings.Contains(finals[0].Output.Summary, NoticeCodePeerComparisonCapped) {
		t.Fatalf("expected %s notice in Check Run summary, got:\n%s", NoticeCodePeerComparisonCapped, finals[0].Output.Summary)
	}
}
