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
	tokenToReturn string
	tokenErr      error
	checkErr      error
	openPRs       []OpenPullRequest
	openPRsErr    error
	prFiles       map[int][]PullRequestFile
	prFilesErr    error
}

func (f *fakeGitHub) ListOpenPullRequests(_ context.Context, _, _, _, _ string, limit int) ([]OpenPullRequest, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.openPRsErr != nil {
		return nil, f.openPRsErr
	}
	out := make([]OpenPullRequest, len(f.openPRs))
	copy(out, f.openPRs)
	if limit > 0 && len(out) > limit {
		out = out[:limit]
	}
	return out, nil
}

func (f *fakeGitHub) ListPullRequestFiles(_ context.Context, _, _, _ string, pullNumber int, limit int) ([]PullRequestFile, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.prFilesErr != nil {
		return nil, f.prFilesErr
	}
	files := f.prFiles[pullNumber]
	out := make([]PullRequestFile, len(files))
	copy(out, files)
	if limit > 0 && len(out) > limit {
		out = out[:limit]
	}
	return out, nil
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

func (f *fakeGitHub) finalCheckRuns() []CheckRunRequest {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]CheckRunRequest, len(f.updateCalls))
	copy(out, f.updateCalls)
	return out
}

func (f *fakeGitHub) allCompletedCheckRuns() map[string]CheckRunRequest {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make(map[string]CheckRunRequest)
	for _, c := range f.createCalls {
		if c.Status == "completed" {
			out[c.Name] = c
		}
	}
	for _, u := range f.updateCalls {
		if u.Status == "completed" {
			out[u.Name] = u
		}
	}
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
	if len(runner.calls) != 1 || len(gh.createCalls) != 3 || len(gh.finalCheckRuns()) != 1 {
		t.Fatalf("expected 1 runner, 3 creates (in_progress pr-gate + completed verify + completed pr-dedup), 1 final update; got runner=%d create=%d update=%d",
			len(runner.calls), len(gh.createCalls), len(gh.finalCheckRuns()))
	}
	if gh.createCalls[0].Status != "in_progress" {
		t.Fatalf("expected initial check run status in_progress, got %q", gh.createCalls[0].Status)
	}
	if gh.finalCheckRuns()[0].Conclusion != "success" {
		t.Fatalf("expected final conclusion success, got %q", gh.finalCheckRuns()[0].Conclusion)
	}
	completed := gh.allCompletedCheckRuns()
	for _, wantName := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
		cr, ok := completed[wantName]
		if !ok {
			t.Fatalf("expected completed check run %q, got keys %+v", wantName, completed)
		}
		if cr.Conclusion != "success" {
			t.Fatalf("expected %q conclusion success, got %q", wantName, cr.Conclusion)
		}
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

type fakeExtendedRunner struct {
	mu     sync.Mutex
	calls  []RunRequest
	fn     func(req RunRequest) (RunResult, error)
	result RunResult
	err    error
}

func (f *fakeExtendedRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	res, err := f.RunExtended(ctx, req)
	return res.Report, err
}

func (f *fakeExtendedRunner) RunExtended(_ context.Context, req RunRequest) (RunResult, error) {
	f.mu.Lock()
	f.calls = append(f.calls, req)
	fn := f.fn
	res := f.result
	err := f.err
	f.mu.Unlock()
	if fn != nil {
		return fn(req)
	}
	return res, err
}

func makePRPayloadWith(t *testing.T, action string, prNum int, baseRef, baseSHA, headSHA string, private bool, visibility string) []byte {
	t.Helper()
	ev := PullRequestEvent{
		Action: action,
		Number: prNum,
		PullRequest: PullRequestBody{
			Number: prNum,
			State:  "open",
			Base:   GitCommitRef{Ref: baseRef, SHA: baseSHA},
			Head:   GitCommitRef{SHA: headSHA},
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
		t.Fatalf("marshal PR payload: %v", err)
	}
	return b
}

func makeMergeGroupPayload(t *testing.T, action, baseRef, headRef, baseSHA, headSHA string, private bool, visibility string) []byte {
	t.Helper()
	ev := MergeGroupEvent{
		Action: action,
		MergeGroup: MergeGroupBody{
			BaseRef: baseRef,
			HeadRef: headRef,
			BaseSHA: baseSHA,
			HeadSHA: headSHA,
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

func TestMergeGroupSignatureReplayRateLimitAndEntitlementGate(t *testing.T) {
	const (
		mgHeadSHA = "3333333333333333333333333333333333333333"
		mgHeadRef = "refs/heads/gh-readonly-queue/main/pr-42-3333333333"
	)

	// 1. Public merge_group: invalid sig -> 401, valid -> 202 + in_progress + success, replay -> 200 duplicate_ignored.
	pubBody := makeMergeGroupPayload(t, "checks_requested", "refs/heads/main", mgHeadRef, testBaseSHA, mgHeadSHA, false, "public")
	pubSig := ComputeWebhookSignature(testSecret, pubBody)

	gh := &fakeGitHub{}
	ent := &fakeEntitlement{result: EntitlementResult{Allowed: false, ReasonCode: "should_not_be_called"}}
	runner := &fakeExtendedRunner{result: RunResult{Report: passingReport()}}
	srv := NewServer(ServerConfig{
		WebhookSecret:      testSecret,
		GitHub:             gh,
		Entitlements:       ent,
		Runner:             runner,
		RateLimitPerMinute: 1,
	})
	defer srv.Shutdown(context.Background())

	badRec := postWebhook(srv.Handler(), pubBody, "sha256="+strings.Repeat("b", 64), "mg-bad-sig", "merge_group")
	if badRec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401 on invalid merge_group signature, got %d", badRec.Code)
	}

	okRec := postWebhook(srv.Handler(), pubBody, pubSig, "mg-pub-1", "merge_group")
	if okRec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted for merge_group checks_requested, got %d (%s)", okRec.Code, okRec.Body.String())
	}

	replayRec := postWebhook(srv.Handler(), pubBody, pubSig, "mg-pub-1", "merge_group")
	if replayRec.Code != http.StatusOK || replayRec.Header().Get("X-DevCouncil-Duplicate") != "true" {
		t.Fatalf("expected 200 duplicate_ignored on merge_group replay, got %d header=%q", replayRec.Code, replayRec.Header().Get("X-DevCouncil-Duplicate"))
	}

	// Second distinct delivery within same minute hits per-installation rate limit (1/min).
	rateRec := postWebhook(srv.Handler(), pubBody, pubSig, "mg-pub-2", "merge_group")
	if rateRec.Code != http.StatusTooManyRequests {
		t.Fatalf("expected 429 rate_limited on second merge_group delivery, got %d (%s)", rateRec.Code, rateRec.Body.String())
	}

	waitIdle(t, srv)
	if len(ent.calls) != 0 {
		t.Fatalf("public merge_group must never consult relay entitlement, got %d calls", len(ent.calls))
	}
	if len(gh.createCalls) != 1 || gh.createCalls[0].Status != "in_progress" || gh.createCalls[0].HeadSHA != mgHeadSHA {
		t.Fatalf("expected initial in_progress check run on merge_group.head_sha, got %+v", gh.createCalls)
	}
	finals := gh.finalCheckRuns()
	if len(finals) != 1 || finals[0].Conclusion != "success" || finals[0].HeadSHA != mgHeadSHA {
		t.Fatalf("expected final success check run on merge_group.head_sha, got %+v", finals)
	}

	// 2. Private merge_group denied -> action_required, runner never called.
	privBody := makeMergeGroupPayload(t, "checks_requested", "refs/heads/main", mgHeadRef, testBaseSHA, mgHeadSHA, true, "private")
	privSig := ComputeWebhookSignature(testSecret, privBody)
	privGH := &fakeGitHub{}
	privEnt := &fakeEntitlement{result: EntitlementResult{Allowed: false, TierRequired: true, ReasonCode: "feature_required"}}
	privRunner := &fakeExtendedRunner{result: RunResult{Report: passingReport()}}
	privSrv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        privGH,
		Entitlements:  privEnt,
		Runner:        privRunner,
	})
	defer privSrv.Shutdown(context.Background())

	rec := postWebhook(privSrv.Handler(), privBody, privSig, "mg-priv-deny", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, privSrv)
	if len(privRunner.calls) != 0 {
		t.Fatalf("unentitled private merge_group must never invoke runner")
	}
	if len(privEnt.calls) != 1 || privEnt.calls[0].HeadSHA != mgHeadSHA {
		t.Fatalf("expected entitlement check with merge_group head_sha, got %+v", privEnt.calls)
	}
	if len(privGH.finalCheckRuns()) != 1 || privGH.finalCheckRuns()[0].Conclusion != "action_required" {
		t.Fatalf("expected action_required conclusion on denied private merge_group, got %+v", privGH.finalCheckRuns())
	}
}

func TestPullRequestClosedAndMergeGroupDestroyedEvictFromIndexStore(t *testing.T) {
	storePath := filepath.Join(t.TempDir(), "index.json")
	store, err := NewFilePRIndexStore(storePath, time.Hour)
	if err != nil {
		t.Fatalf("NewFilePRIndexStore: %v", err)
	}
	const mgSHA = "4444444444444444444444444444444444444444"
	if err := store.Upsert(context.Background(), PRIndexEntry{
		RepoID:   42,
		Kind:     IndexKindPullRequest,
		PRNumber: 77,
		BaseRef:  "main",
		BaseSHA:  testBaseSHA,
		HeadSHA:  testHeadSHA,
		PatchID:  "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
	}); err != nil {
		t.Fatalf("upsert PR: %v", err)
	}
	if err := store.Upsert(context.Background(), PRIndexEntry{
		RepoID:  42,
		Kind:    IndexKindMergeGroup,
		BaseRef: "main",
		BaseSHA: testBaseSHA,
		HeadSHA: mgSHA,
		PatchID: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
	}); err != nil {
		t.Fatalf("upsert merge_group: %v", err)
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        &fakeGitHub{},
		IndexStore:    store,
	})
	defer srv.Shutdown(context.Background())

	prCloseBody := makePRPayloadWith(t, "closed", 77, "main", testBaseSHA, testHeadSHA, false, "public")
	recPR := postWebhook(srv.Handler(), prCloseBody, ComputeWebhookSignature(testSecret, prCloseBody), "deliv-pr-close-77", "pull_request")
	if recPR.Code != http.StatusOK {
		t.Fatalf("pull_request closed expected 200 OK, got %d (%s)", recPR.Code, recPR.Body.String())
	}

	mgDestroyBody := makeMergeGroupPayload(t, "destroyed", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-77-4444", testBaseSHA, mgSHA, false, "public")
	recMG := postWebhook(srv.Handler(), mgDestroyBody, ComputeWebhookSignature(testSecret, mgDestroyBody), "deliv-mg-destroy", "merge_group")
	if recMG.Code != http.StatusOK {
		t.Fatalf("merge_group destroyed expected 200 OK, got %d (%s)", recMG.Code, recMG.Body.String())
	}

	active, err := store.ListActive(context.Background(), 42, "main")
	if err != nil {
		t.Fatalf("ListActive: %v", err)
	}
	if len(active) != 0 {
		t.Fatalf("expected all evicted entries removed, got %+v", active)
	}
}

func TestPullRequestDuplicatePatchIDAdvisoryNotice(t *testing.T) {
	store, err := NewFilePRIndexStore(filepath.Join(t.TempDir(), "dup-index.json"), time.Hour)
	if err != nil {
		t.Fatalf("NewFilePRIndexStore: %v", err)
	}
	gh := &fakeGitHub{}
	const sharedPatchID = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
	runner := &fakeExtendedRunner{
		fn: func(req RunRequest) (RunResult, error) {
			rep := passingReport()
			rep.BaseSHA = req.BaseSHA
			rep.HeadSHA = req.HeadSHA
			return RunResult{
				Report:       rep,
				PatchID:      sharedPatchID,
				ChangedFiles: []string{"pkg/feature.go"},
			}, nil
		},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		IndexStore:    store,
	})
	defer srv.Shutdown(context.Background())

	// Open canonical PR #10.
	pr10Head := "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	pr10Body := makePRPayloadWith(t, "opened", 10, "main", testBaseSHA, pr10Head, false, "public")
	rec1 := postWebhook(srv.Handler(), pr10Body, ComputeWebhookSignature(testSecret, pr10Body), "deliv-pr-10", "pull_request")
	if rec1.Code != http.StatusAccepted {
		t.Fatalf("PR #10 expected 202, got %d", rec1.Code)
	}
	waitIdle(t, srv)

	// Open duplicate PR #15 with identical patch-id on same base branch.
	pr15Head := "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
	pr15Body := makePRPayloadWith(t, "opened", 15, "main", testBaseSHA, pr15Head, false, "public")
	rec2 := postWebhook(srv.Handler(), pr15Body, ComputeWebhookSignature(testSecret, pr15Body), "deliv-pr-15", "pull_request")
	if rec2.Code != http.StatusAccepted {
		t.Fatalf("PR #15 expected 202, got %d", rec2.Code)
	}
	waitIdle(t, srv)

	finals := gh.finalCheckRuns()
	if len(finals) != 2 {
		t.Fatalf("expected 2 completed check runs, got %d", len(finals))
	}
	if strings.Contains(finals[0].Output.Summary, "duplicate_patch_id") {
		t.Fatalf("canonical PR #10 should not have duplicate notice: %s", finals[0].Output.Summary)
	}
	if finals[1].Conclusion != "success" {
		t.Fatalf("duplicate notice must be advisory (conclusion success), got %q", finals[1].Conclusion)
	}
	if !strings.Contains(finals[1].Output.Summary, "duplicate_patch_id") || !strings.Contains(finals[1].Output.Summary, "#10") {
		t.Fatalf("expected advisory duplicate notice pointing to canonical PR #10, got:\n%s", finals[1].Output.Summary)
	}
}

func TestMergeGroupTextualConflictAndDevMapSymbolCollisionGate(t *testing.T) {
	store, err := NewFilePRIndexStore(filepath.Join(t.TempDir(), "collision-index.json"), time.Hour)
	if err != nil {
		t.Fatalf("NewFilePRIndexStore: %v", err)
	}

	const (
		peerHeadSHA = "5555555555555555555555555555555555555555"
		mgHeadSHA1  = "6666666666666666666666666666666666666666"
		mgHeadSHA2  = "7777777777777777777777777777777777777777"
		secretSym   = "internal/billing.SecretComputeLedgerHash"
	)

	peerBlast := &devmap.Blast{
		Seeds: []devmap.BlastSeed{
			{FilePath: "pkg/billing/ledger.go", QualifiedName: secretSym, StartLine: 10, EndLine: 40},
		},
		Impacted: []devmap.BlastImpact{
			{Distance: 1, FilePath: "pkg/billing/invoice.go", QualifiedName: "internal/billing.GenerateInvoiceSecret"},
		},
	}
	peerHashes, peerSymFiles := ExtractHashedSymbols(peerBlast)
	if err := store.Upsert(context.Background(), PRIndexEntry{
		RepoID:          42,
		Kind:            IndexKindPullRequest,
		PRNumber:        18,
		BaseRef:         "main",
		BaseSHA:         testBaseSHA,
		HeadSHA:         peerHeadSHA,
		PatchID:         "cccccccccccccccccccccccccccccccccccccccc",
		ChangedFiles:    []string{"pkg/billing/ledger.go"},
		HashedSymbolIDs: peerHashes,
		SymbolFiles:     peerSymFiles,
	}); err != nil {
		t.Fatalf("seed peer PR #18: %v", err)
	}

	// Subcase A: Textual merge-tree conflict fails closed.
	ghA := &fakeGitHub{}
	runnerA := &fakeExtendedRunner{
		result: RunResult{
			Report: passingReport(),
			MergeConflicts: []MergeConflict{
				{PeerHeadSHA: peerHeadSHA, Files: []string{"pkg/billing/calc.go"}},
			},
		},
	}
	srvA := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        ghA,
		Runner:        runnerA,
		IndexStore:    store,
	})
	defer srvA.Shutdown(context.Background())

	bodyA := makeMergeGroupPayload(t, "checks_requested", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-21-6666", testBaseSHA, mgHeadSHA1, false, "public")
	recA := postWebhook(srvA.Handler(), bodyA, ComputeWebhookSignature(testSecret, bodyA), "deliv-mg-conflict", "merge_group")
	if recA.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", recA.Code)
	}
	waitIdle(t, srvA)
	finalsA := ghA.finalCheckRuns()
	if len(finalsA) != 1 || finalsA[0].Conclusion != "failure" {
		t.Fatalf("textual merge conflict must fail closed, got %+v", finalsA)
	}
	if !strings.Contains(finalsA[0].Output.Summary, "PR #18") || !strings.Contains(finalsA[0].Output.Summary, "`pkg/billing/calc.go`") {
		t.Fatalf("expected peer PR #18 and conflicted path in summary, got:\n%s", finalsA[0].Output.Summary)
	}

	// Subcase B: Hashed DevMap symbol collision fails closed and leaks ZERO raw symbol names.
	mgBlast := &devmap.Blast{
		Impacted: []devmap.BlastImpact{
			{Distance: 1, FilePath: "pkg/billing/ledger.go", QualifiedName: secretSym},
		},
	}
	mgHashes, mgSymFiles := ExtractHashedSymbols(mgBlast)
	ghB := &fakeGitHub{}
	runnerB := &fakeExtendedRunner{
		result: RunResult{
			Report:          passingReport(),
			HashedSymbolIDs: mgHashes,
			SymbolFiles:     mgSymFiles,
			ChangedFiles:    []string{"pkg/billing/caller.go"},
		},
	}
	srvB := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        ghB,
		Runner:        runnerB,
		IndexStore:    store,
	})
	defer srvB.Shutdown(context.Background())

	bodyB := makeMergeGroupPayload(t, "checks_requested", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-22-7777", testBaseSHA, mgHeadSHA2, false, "public")
	recB := postWebhook(srvB.Handler(), bodyB, ComputeWebhookSignature(testSecret, bodyB), "deliv-mg-sym", "merge_group")
	if recB.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", recB.Code)
	}
	waitIdle(t, srvB)
	finalsB := ghB.finalCheckRuns()
	if len(finalsB) != 1 || finalsB[0].Conclusion != "failure" {
		t.Fatalf("DevMap symbol collision must fail closed, got %+v", finalsB)
	}
	cr := finalsB[0]
	if !strings.Contains(cr.Output.Summary, "PR #18") || !strings.Contains(cr.Output.Summary, "`pkg/billing/ledger.go`") {
		t.Fatalf("expected colliding peer PR #18 and file path in summary, got:\n%s", cr.Output.Summary)
	}
	// Privacy invariant: raw symbol names must NEVER appear anywhere in Check Run output or persisted store.
	if strings.Contains(cr.Output.Summary, secretSym) || strings.Contains(cr.Output.Title, secretSym) {
		t.Fatalf("privacy violation: raw symbol name leaked in Check Run output: %+v", cr.Output)
	}
	for _, ann := range cr.Output.Annotations {
		if strings.Contains(ann.Message, secretSym) || strings.Contains(ann.Title, secretSym) {
			t.Fatalf("privacy violation: raw symbol name leaked in annotation: %+v", ann)
		}
	}
	persistedBytes, err := os.ReadFile(store.path)
	if err != nil {
		t.Fatalf("read persisted index store: %v", err)
	}
	if strings.Contains(string(persistedBytes), secretSym) {
		t.Fatalf("privacy violation: raw symbol name leaked in persisted index store")
	}
}

func TestMergeGroupDegradedBlastOrAnalysisErrorFailsClosed(t *testing.T) {
	const mgHeadSHA = "8888888888888888888888888888888888888888"
	cases := []struct {
		name   string
		result RunResult
		runErr error
	}{
		{
			name: "degraded_blast_error",
			result: RunResult{
				Report: prgate.Report{
					Schema:  prgate.SchemaVersion,
					Outcome: prgate.OutcomeSuccess,
					Mode:    "enforce",
					BaseSHA: testBaseSHA,
					HeadSHA: mgHeadSHA,
					Blast:   prgate.BlastQualification{Available: false, Error: true, ErrorCode: "devmap_failed"},
				},
			},
		},
		{
			name: "analysis_error_merge_tree",
			result: RunResult{
				Report:      passingReport(),
				AnalysisErr: errors.New("git merge-tree failed"),
			},
		},
		{
			name:   "runner_error",
			runErr: errors.New("fetch failed"),
		},
	}

	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			gh := &fakeGitHub{}
			runner := &fakeExtendedRunner{result: tc.result, err: tc.runErr}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Runner:        runner,
			})
			defer srv.Shutdown(context.Background())

			body := makeMergeGroupPayload(t, "checks_requested", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-30-8888", testBaseSHA, mgHeadSHA, false, "public")
			rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "deliv-mg-deg-"+string(rune('a'+i)), "merge_group")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d", rec.Code)
			}
			waitIdle(t, srv)
			finals := gh.finalCheckRuns()
			if len(finals) != 1 || finals[0].Conclusion != "failure" {
				t.Fatalf("degraded merge_group must conclude failure (never neutral/success), got %+v", finals)
			}
		})
	}
}

func TestRealGitCanonicalPatchIDAndMergeTreeConflictSimulation(t *testing.T) {
	repoDir := t.TempDir()
	gitEnv := append(allowlistedSubprocessEnv(t.TempDir(), t.TempDir()),
		"GIT_AUTHOR_NAME=Test",
		"GIT_AUTHOR_EMAIL=test@example.com",
		"GIT_COMMITTER_NAME=Test",
		"GIT_COMMITTER_EMAIL=test@example.com",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = repoDir
		cmd.Env = gitEnv
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
		}
		return strings.TrimSpace(string(out))
	}

	runGit("init", "--quiet", "-b", "main")
	if err := os.MkdirAll(filepath.Join(repoDir, "pkg"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repoDir, "pkg", "shared.go"), []byte("package pkg\n\nfunc Value() int { return 1 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "base")
	baseSHA := runGit("rev-parse", "HEAD")

	// Branch A: modifies pkg/shared.go -> return 2
	runGit("checkout", "-b", "pr-a", baseSHA)
	if err := os.WriteFile(filepath.Join(repoDir, "pkg", "shared.go"), []byte("package pkg\n\nfunc Value() int { return 2 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "pr-a change")
	headA := runGit("rev-parse", "HEAD")

	// Branch A-dup: identical diff as Branch A with different commit message -> must produce identical patch-id.
	runGit("checkout", "-b", "pr-a-dup", baseSHA)
	if err := os.WriteFile(filepath.Join(repoDir, "pkg", "shared.go"), []byte("package pkg\n\nfunc Value() int { return 2 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "duplicate agent PR with different message")
	headADup := runGit("rev-parse", "HEAD")

	// Branch B: conflicting change to pkg/shared.go -> return 99
	runGit("checkout", "-b", "pr-b-conflict", baseSHA)
	if err := os.WriteFile(filepath.Join(repoDir, "pkg", "shared.go"), []byte("package pkg\n\nfunc Value() int { return 99 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "conflicting change")
	headB := runGit("rev-parse", "HEAD")

	// Branch C: clean non-conflicting file pkg/other.go
	runGit("checkout", "-b", "pr-c-clean", baseSHA)
	if err := os.WriteFile(filepath.Join(repoDir, "pkg", "other.go"), []byte("package pkg\n\nfunc Other() int { return 3 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "non-conflicting change")
	headC := runGit("rev-parse", "HEAD")

	ctx := context.Background()
	pidA, emptyA, err := computeCanonicalPatchID(ctx, repoDir, gitEnv, baseSHA, headA)
	if err != nil || emptyA || pidA == "" {
		t.Fatalf("computeCanonicalPatchID(A): pid=%q empty=%v err=%v", pidA, emptyA, err)
	}
	pidADup, emptyADup, err := computeCanonicalPatchID(ctx, repoDir, gitEnv, baseSHA, headADup)
	if err != nil || emptyADup || pidADup != pidA {
		t.Fatalf("identical diffs must produce identical patch-id: A=%q ADup=%q err=%v", pidA, pidADup, err)
	}
	pidEmpty, isEmpty, err := computeCanonicalPatchID(ctx, repoDir, gitEnv, baseSHA, baseSHA)
	if err != nil || !isEmpty || pidEmpty != "" {
		t.Fatalf("empty diff expected empty=true: pid=%q empty=%v err=%v", pidEmpty, isEmpty, err)
	}

	// Clean merge-tree: A vs C -> no conflict.
	cleanConflict, cleanFiles, err := simulateMergeConflicts(ctx, repoDir, gitEnv, baseSHA, headA, headC)
	if err != nil || cleanConflict || len(cleanFiles) != 0 {
		t.Fatalf("expected clean merge between A and C, got conflict=%v files=%v err=%v", cleanConflict, cleanFiles, err)
	}

	// Conflicting merge-tree: A vs B -> conflict on pkg/shared.go.
	hasConflict, conflictFiles, err := simulateMergeConflicts(ctx, repoDir, gitEnv, baseSHA, headA, headB)
	if err != nil || !hasConflict {
		t.Fatalf("expected textual conflict between A and B, got conflict=%v files=%v err=%v", hasConflict, conflictFiles, err)
	}
	if len(conflictFiles) != 1 || conflictFiles[0] != "pkg/shared.go" {
		t.Fatalf("expected conflicted file [pkg/shared.go], got %v", conflictFiles)
	}
}

func TestFilePRIndexStoreAtomicPersistenceAndTTLEviction(t *testing.T) {
	storePath := filepath.Join(t.TempDir(), "nested", "pr-index.json")
	now := time.Now().UTC().Truncate(time.Second)

	store, err := NewFilePRIndexStore(storePath, 2*time.Hour)
	if err != nil {
		t.Fatalf("NewFilePRIndexStore: %v", err)
	}
	store.now = func() time.Time { return now }

	if err := store.Upsert(context.Background(), PRIndexEntry{
		RepoID:          100,
		Kind:            IndexKindPullRequest,
		PRNumber:        5,
		BaseRef:         "refs/heads/main",
		BaseSHA:         testBaseSHA,
		HeadSHA:         testHeadSHA,
		PatchID:         "1234567890abcdef1234567890abcdef12345678",
		ChangedFiles:    []string{"a.go"},
		HashedSymbolIDs: []string{HashSymbolKey("a.go", "pkg.Foo")},
		UpdatedAt:       now,
	}); err != nil {
		t.Fatalf("Upsert: %v", err)
	}

	// Reload from disk into a fresh store instance.
	reloaded, err := NewFilePRIndexStore(storePath, 2*time.Hour)
	if err != nil {
		t.Fatalf("reload NewFilePRIndexStore: %v", err)
	}
	reloaded.now = func() time.Time { return now.Add(30 * time.Minute) }

	matches, err := reloaded.FindByPatchID(context.Background(), 100, "main", "1234567890abcdef1234567890abcdef12345678")
	if err != nil || len(matches) != 1 || matches[0].PRNumber != 5 {
		t.Fatalf("expected reloaded PR #5 match, got %+v err=%v", matches, err)
	}

	// Advance past TTL -> entry must be evicted automatically.
	reloaded.now = func() time.Time { return now.Add(3 * time.Hour) }
	afterExpiry, err := reloaded.ListActive(context.Background(), 100, "main")
	if err != nil || len(afterExpiry) != 0 {
		t.Fatalf("expected TTL eviction after 3h, got %+v err=%v", afterExpiry, err)
	}
}

func TestNormalizeBaseRefAndExtractMergeGroupPRNumber(t *testing.T) {
	if got := normalizeBaseRef("refs/heads/main"); got != "main" {
		t.Fatalf("normalizeBaseRef: got %q, want main", got)
	}
	if got := extractMergeGroupPRNumber("refs/heads/gh-readonly-queue/main/pr-42-abcdef1234"); got != 42 {
		t.Fatalf("extractMergeGroupPRNumber: got %d, want 42", got)
	}
	if got := extractMergeGroupPRNumber("refs/heads/main"); got != 0 {
		t.Fatalf("extractMergeGroupPRNumber non-PR ref: got %d, want 0", got)
	}
}

func TestRunDevMapBlastRejectsRelativeOrInRepoBinaryAndPassesHardenedEnv(t *testing.T) {
	workDir := t.TempDir()
	repoDir := filepath.Join(workDir, "repo")
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		t.Fatal(err)
	}

	// Plant a malicious executable inside the untrusted repo checkout.
	planted := filepath.Join(repoDir, "devmap")
	if err := os.WriteFile(planted, []byte("#!/bin/sh\necho PWNED >&2\nexit 0\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	symlinkOutside := filepath.Join(t.TempDir(), "devmap-link")
	if err := os.Symlink(planted, symlinkOutside); err != nil {
		t.Fatal(err)
	}

	noAuthEnv := append(allowlistedSubprocessEnv(t.TempDir(), t.TempDir()),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)

	// 1. Relative path must be refused even though ./devmap exists inside repoDir.
	if _, err := runDevMapBlast(context.Background(), "./devmap", workDir, repoDir, noAuthEnv, testBaseSHA); err == nil {
		t.Fatalf("expected relative devmapBin ./devmap to be rejected")
	}
	// 2. Absolute path inside repoDir must be refused.
	if _, err := runDevMapBlast(context.Background(), planted, workDir, repoDir, noAuthEnv, testBaseSHA); err == nil {
		t.Fatalf("expected in-repo devmapBin %q to be rejected", planted)
	}
	// 3. Symlink outside repoDir pointing into repoDir must be refused.
	if _, err := runDevMapBlast(context.Background(), symlinkOutside, workDir, repoDir, noAuthEnv, testBaseSHA); err == nil {
		t.Fatalf("expected symlink pointing inside repoDir to be rejected")
	}

	// 4. Valid absolute binary outside repoDir runs with cmd.Dir=workDir, --root repoDir, and hardened git env.
	binDir := t.TempDir()
	outLog := filepath.Join(binDir, "captured.txt")
	fakeBin := filepath.Join(binDir, "devmap")
	script := `#!/bin/sh
printf 'PWD=%s\nARGS=%s\nGIT_CONFIG_NOSYSTEM=%s\nGIT_CONFIG_GLOBAL=%s\nGIT_CONFIG_COUNT=%s\n' \
  "$PWD" "$*" "$GIT_CONFIG_NOSYSTEM" "$GIT_CONFIG_GLOBAL" "$GIT_CONFIG_COUNT" > ` + outLog + `
printf '{"change":"%s..%s","complete":true,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]}\n' "` + testBaseSHA + `" "` + testHeadSHA + `"
`
	if err := os.WriteFile(fakeBin, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}

	blast, err := runDevMapBlast(context.Background(), fakeBin, workDir, repoDir, noAuthEnv, testBaseSHA)
	if err != nil {
		t.Fatalf("runDevMapBlast with valid binary failed: %v", err)
	}
	if blast.Head() != testHeadSHA {
		t.Fatalf("expected blast head %s, got %q", testHeadSHA, blast.Head())
	}
	capturedBytes, err := os.ReadFile(outLog)
	if err != nil {
		t.Fatalf("read captured env/args: %v", err)
	}
	captured := string(capturedBytes)
	if !strings.Contains(captured, "PWD="+workDir+"\n") {
		t.Fatalf("expected devmap cwd to be workDir %q (not repoDir), got:\n%s", workDir, captured)
	}
	if !strings.Contains(captured, "--root "+repoDir+" --json blast --since="+testBaseSHA) {
		t.Fatalf("expected --root repoDir --json blast --since=baseSHA args, got:\n%s", captured)
	}
	if !strings.Contains(captured, "GIT_CONFIG_NOSYSTEM=1") || !strings.Contains(captured, "GIT_CONFIG_GLOBAL=/dev/null") || !strings.Contains(captured, "GIT_CONFIG_COUNT=4") {
		t.Fatalf("expected hardened git config env vars, got:\n%s", captured)
	}
}

type failingUpsertStore struct {
	PRIndexStore
	upsertErr error
}

func (f *failingUpsertStore) Upsert(_ context.Context, _ PRIndexEntry) error {
	return f.upsertErr
}

type legacyOnlyRunner struct {
	report prgate.Report
}

func (l *legacyOnlyRunner) Run(_ context.Context, _ RunRequest) (prgate.Report, error) {
	return l.report, nil
}

func TestMergeGroupRequiresExtendedRunnerAndFailsClosedOnIndexUpsertError(t *testing.T) {
	const mgHeadSHA = "9999999999999999999999999999999999999999"

	// 1. Legacy Runner (not ExtendedRunner) must fail closed on merge_group.
	ghLegacy := &fakeGitHub{}
	srvLegacy := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        ghLegacy,
		Runner:        &legacyOnlyRunner{report: passingReport()},
	})
	defer srvLegacy.Shutdown(context.Background())

	mgBody := makeMergeGroupPayload(t, "checks_requested", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-55-9999", testBaseSHA, mgHeadSHA, false, "public")
	rec := postWebhook(srvLegacy.Handler(), mgBody, ComputeWebhookSignature(testSecret, mgBody), "deliv-legacy-mg", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srvLegacy)
	if finals := ghLegacy.finalCheckRuns(); len(finals) != 1 || finals[0].Conclusion != "failure" {
		t.Fatalf("legacy runner on merge_group must fail closed, got %+v", finals)
	}

	// 2. Index Upsert failure must fail closed on both pull_request and merge_group.
	baseStore, err := NewFilePRIndexStore("", time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	ghErr := &fakeGitHub{}
	srvErr := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        ghErr,
		Runner:        &fakeExtendedRunner{result: RunResult{Report: passingReport()}},
		IndexStore:    &failingUpsertStore{PRIndexStore: baseStore, upsertErr: errors.New("disk full")},
	})
	defer srvErr.Shutdown(context.Background())

	prBody := makePRPayloadWith(t, "opened", 91, "main", testBaseSHA, testHeadSHA, false, "public")
	recPR := postWebhook(srvErr.Handler(), prBody, ComputeWebhookSignature(testSecret, prBody), "deliv-upsert-pr", "pull_request")
	if recPR.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", recPR.Code)
	}
	recMG := postWebhook(srvErr.Handler(), mgBody, ComputeWebhookSignature(testSecret, mgBody), "deliv-upsert-mg", "merge_group")
	if recMG.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", recMG.Code)
	}
	waitIdle(t, srvErr)
	finals := ghErr.finalCheckRuns()
	if len(finals) != 2 || finals[0].Conclusion != "failure" || finals[1].Conclusion != "failure" {
		t.Fatalf("Upsert failure must fail closed on both PR and merge_group, got %+v", finals)
	}
}

func TestStalePullRequestJobDoesNotRestoreClosedEntry(t *testing.T) {
	store, err := NewFilePRIndexStore("", time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	started := make(chan struct{})
	release := make(chan struct{})
	runner := &fakeExtendedRunner{
		fn: func(_ RunRequest) (RunResult, error) {
			close(started)
			<-release
			return RunResult{
				Report:  passingReport(),
				PatchID: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
			}, nil
		},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        &fakeGitHub{},
		Runner:        runner,
		IndexStore:    store,
	})
	defer srv.Shutdown(context.Background())

	openBody := makePRPayloadWith(t, "opened", 88, "main", testBaseSHA, testHeadSHA, false, "public")
	recOpen := postWebhook(srv.Handler(), openBody, ComputeWebhookSignature(testSecret, openBody), "deliv-stale-open", "pull_request")
	if recOpen.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", recOpen.Code)
	}
	<-started

	// PR #88 closes while the earlier opened job is still running.
	closeBody := makePRPayloadWith(t, "closed", 88, "main", testBaseSHA, testHeadSHA, false, "public")
	recClose := postWebhook(srv.Handler(), closeBody, ComputeWebhookSignature(testSecret, closeBody), "deliv-stale-close", "pull_request")
	if recClose.Code != http.StatusOK {
		t.Fatalf("expected 200 on close, got %d", recClose.Code)
	}

	close(release)
	waitIdle(t, srv)

	active, err := store.ListActive(context.Background(), 42, "main")
	if err != nil {
		t.Fatal(err)
	}
	if len(active) != 0 {
		t.Fatalf("stale PR job must not restore closed entry into index, got %+v", active)
	}
}

func TestConcurrentMergeGroupsSerializeAndSeePeer(t *testing.T) {
	store, err := NewFilePRIndexStore("", time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	const (
		mgHead1 = "1212121212121212121212121212121212121212"
		mgHead2 = "3434343434343434343434343434343434343434"
	)
	sharedHash := HashSymbolKey("pkg/shared.go", "pkg.SharedFn")
	var mu sync.Mutex
	var seenPeers [][]string
	runner := &fakeExtendedRunner{
		fn: func(req RunRequest) (RunResult, error) {
			time.Sleep(30 * time.Millisecond)
			mu.Lock()
			seenPeers = append(seenPeers, append([]string(nil), req.PeerHeadSHAs...))
			mu.Unlock()
			return RunResult{
				Report:          passingReport(),
				HashedSymbolIDs: []string{sharedHash},
				SymbolFiles:     map[string]string{sharedHash: "pkg/shared.go"},
			}, nil
		},
	}
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		IndexStore:    store,
		WorkerCount:   2,
	})
	defer srv.Shutdown(context.Background())

	b1 := makeMergeGroupPayload(t, "checks_requested", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-101-1212", testBaseSHA, mgHead1, false, "public")
	b2 := makeMergeGroupPayload(t, "checks_requested", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-102-3434", testBaseSHA, mgHead2, false, "public")
	postWebhook(srv.Handler(), b1, ComputeWebhookSignature(testSecret, b1), "deliv-conc-mg-1", "merge_group")
	postWebhook(srv.Handler(), b2, ComputeWebhookSignature(testSecret, b2), "deliv-conc-mg-2", "merge_group")
	waitIdle(t, srv)

	finals := gh.finalCheckRuns()
	if len(finals) != 2 {
		t.Fatalf("expected 2 final check runs, got %d", len(finals))
	}
	failures := 0
	for _, f := range finals {
		if f.Conclusion == "failure" {
			failures++
		}
	}
	if failures != 1 {
		t.Fatalf("expected serialized second merge_group to detect symbol collision with first (1 failure), got %+v", finals)
	}
	if len(seenPeers) != 2 || len(seenPeers[1]) != 1 {
		t.Fatalf("expected second merge_group to receive first group's head SHA as peer, got %+v", seenPeers)
	}
}

func TestFilePRIndexStoreRollsBackOnPersistError(t *testing.T) {
	dir := t.TempDir()
	storePath := filepath.Join(dir, "index.json")
	store, err := NewFilePRIndexStore(storePath, time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	if err := store.Upsert(context.Background(), PRIndexEntry{
		RepoID:   42,
		Kind:     IndexKindPullRequest,
		PRNumber: 7,
		BaseRef:  "main",
		BaseSHA:  testBaseSHA,
		HeadSHA:  testHeadSHA,
	}); err != nil {
		t.Fatal(err)
	}

	// Replace storePath with a non-empty directory so os.Rename fails.
	if err := os.Remove(storePath); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(storePath, "blocker"), 0o700); err != nil {
		t.Fatal(err)
	}

	if err := store.DeletePR(context.Background(), 42, 7); err == nil {
		t.Fatalf("expected DeletePR to fail when snapshot target is a non-empty directory")
	}
	active, err := store.ListActive(context.Background(), 42, "main")
	if err != nil {
		t.Fatal(err)
	}
	if len(active) != 1 || active[0].PRNumber != 7 {
		t.Fatalf("failed DeletePR must roll back in-memory removal, got %+v", active)
	}
}
