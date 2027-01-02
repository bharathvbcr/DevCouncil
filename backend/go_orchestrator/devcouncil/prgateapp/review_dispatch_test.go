package prgateapp

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/repocache"
)

type fakeReviewSliceRunner struct {
	mu           sync.Mutex
	suiteResult  SuiteResult
	sliceResult  InternalReviewSlice
	sliceErr     error
	sliceCalls   int
	lastSliceReq RunRequest
	lastOpts     devmap.SlicePROptions
}

func (f *fakeReviewSliceRunner) Run(_ context.Context, _ RunRequest) (prgate.Report, error) {
	return f.suiteResult.PRGate, f.suiteResult.PRGateErr
}

func (f *fakeReviewSliceRunner) RunSuite(_ context.Context, _ RunRequest) (SuiteResult, error) {
	return f.suiteResult, nil
}

func (f *fakeReviewSliceRunner) RunReviewSlice(_ context.Context, req RunRequest, opts devmap.SlicePROptions) (InternalReviewSlice, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.sliceCalls++
	f.lastSliceReq = req
	f.lastOpts = opts
	if f.sliceErr != nil {
		return InternalReviewSlice{}, f.sliceErr
	}
	return f.sliceResult, nil
}

func (f *fakeReviewSliceRunner) SliceCalls() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.sliceCalls
}

type recordingGitHubClient struct {
	mu            sync.Mutex
	nextID        int64
	createdChecks []CheckRunRequest
	updatedChecks []struct {
		ID  int64
		Req CheckRunRequest
	}
}

func (g *recordingGitHubClient) CreateInstallationToken(_ context.Context, _ int64, _ string) (string, error) {
	return "ghs_test_install_token_never_leaked", nil
}

func (g *recordingGitHubClient) CreateCheckRun(_ context.Context, _, _, _ string, req CheckRunRequest) (*CheckRunResponse, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.nextID++
	g.createdChecks = append(g.createdChecks, req)
	return &CheckRunResponse{ID: g.nextID}, nil
}

func (g *recordingGitHubClient) UpdateCheckRun(_ context.Context, _, _, _ string, checkRunID int64, req CheckRunRequest) (*CheckRunResponse, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.updatedChecks = append(g.updatedChecks, struct {
		ID  int64
		Req CheckRunRequest
	}{ID: checkRunID, Req: req})
	return &CheckRunResponse{ID: checkRunID}, nil
}

func (g *recordingGitHubClient) ListOpenPullRequests(_ context.Context, _, _, _, _ string, _ int) ([]OpenPullRequest, error) {
	return nil, nil
}

func (g *recordingGitHubClient) ListPullRequestFiles(_ context.Context, _, _, _ string, _ int, _ int) ([]PullRequestFile, error) {
	return nil, nil
}

func (g *recordingGitHubClient) QuerySiblingPRs(_ context.Context, _, _, _, _ string, _, _ int) (SiblingDiscoverySnapshot, error) {
	return SiblingDiscoverySnapshot{}, nil
}

func (g *recordingGitHubClient) CreatePullRequestReview(_ context.Context, _, _, _ string, _ int, _ PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	return &PullRequestReviewResponse{ID: 1}, nil
}

// testReviewDigests derives the digests Manvi signs for a pull request review.
// TestReviewRecordMatchesCommitsGolden pins the derivation to fixed values.
func testReviewDigests(baseSHA, headSHA string) (subject, criterion string) {
	subj := sha256.Sum256([]byte(headSHA))
	crit := sha256.Sum256([]byte("pr-review:" + baseSHA + ".." + headSHA))
	return "commit-sha256:" + hex.EncodeToString(subj[:]), hex.EncodeToString(crit[:])
}

// makeSignedReviewRecord signs a review of the commits the callback tests use,
// aaaa... to bbbb...
func makeSignedReviewRecord(t *testing.T, keyID string, priv ed25519.PrivateKey, verdict dc.ReviewVerdict, findings []dc.ReviewFinding) dc.ReviewRecord {
	t.Helper()
	subject, criterion := testReviewDigests(strings.Repeat("a", 40), strings.Repeat("b", 40))
	rec := dc.NewReviewRecord(
		"pr-42",
		"ac-1",
		subject,
		criterion,
		"manvi/work.review.pr",
		dc.ReviewRubric{
			Path:   ".devcouncil/pr_review_rubric.md",
			SHA256: strings.Repeat("e", 64),
		},
		dc.ReviewIsolation{
			Probe:  dc.IsolationPassed,
			Detail: "isolated",
		},
		[]dc.ReviewerRun{
			{ID: "security", Persona: "security", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
			{ID: "correctness", Persona: "correctness", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
		},
		findings,
		verdict,
	)
	if err := rec.Sign(keyID, priv); err != nil {
		t.Fatalf("sign review record: %v", err)
	}
	if err := rec.Validate(); err != nil {
		t.Fatalf("validate signed review record: %v", err)
	}
	return rec
}

func TestRelayEntitlementClientCheckReviewEntitlementFailClosed(t *testing.T) {
	const secret = "relay_shared_hmac_secret"
	now := time.Unix(1760000000, 0)

	cases := []struct {
		name       string
		status     int
		body       string
		wantAllow  bool
		wantReason string
		wantErr    bool
	}{
		{
			name:   "authorized_aws_bedrock",
			status: http.StatusOK,
			body: `{
				"allowed": true,
				"review": {
					"allowed": true,
					"budget_envelope": {"max_spend_nano_usd": 500000000, "envelope_token": "envtok_signed_123"},
					"egress_consent": {"approved": true, "provider": "aws_bedrock"}
				}
			}`,
			wantAllow: true,
		},
		{
			name:   "authorized_anthropic_api_flat",
			status: http.StatusOK,
			body: `{
				"allowed": true,
				"review_allowed": true,
				"budget_envelope": {"max_spend_nano_usd": 250000000, "envelope_token": "envtok_signed_456"},
				"egress_consent": {"approved": true, "provider": "anthropic_api"}
			}`,
			wantAllow: true,
		},
		{
			name:   "zero_budget_fails_closed",
			status: http.StatusOK,
			body: `{
				"allowed": true,
				"review": {
					"allowed": true,
					"budget_envelope": {"max_spend_nano_usd": 0, "envelope_token": "envtok_signed_123"},
					"egress_consent": {"approved": true, "provider": "aws_bedrock"}
				}
			}`,
			wantAllow:  false,
			wantReason: "invalid_budget_envelope",
		},
		{
			name:   "missing_envelope_token_fails_closed",
			status: http.StatusOK,
			body: `{
				"allowed": true,
				"review": {
					"allowed": true,
					"budget_envelope": {"max_spend_nano_usd": 1000, "envelope_token": ""},
					"egress_consent": {"approved": true, "provider": "aws_bedrock"}
				}
			}`,
			wantAllow:  false,
			wantReason: "invalid_budget_envelope",
		},
		{
			name:   "unapproved_egress_fails_closed",
			status: http.StatusOK,
			body: `{
				"allowed": true,
				"review": {
					"allowed": true,
					"budget_envelope": {"max_spend_nano_usd": 1000, "envelope_token": "envtok"},
					"egress_consent": {"approved": false, "provider": "aws_bedrock"}
				}
			}`,
			wantAllow:  false,
			wantReason: "invalid_egress_consent",
		},
		{
			name:   "invalid_provider_class_fails_closed",
			status: http.StatusOK,
			body: `{
				"allowed": true,
				"review": {
					"allowed": true,
					"budget_envelope": {"max_spend_nano_usd": 1000, "envelope_token": "envtok"},
					"egress_consent": {"approved": true, "provider": "bedrock-custom"}
				}
			}`,
			wantAllow:  false,
			wantReason: "invalid_egress_consent",
		},
		{
			name:       "relay_http_500_fails_closed",
			status:     http.StatusInternalServerError,
			body:       `{"error":"internal"}`,
			wantAllow:  false,
			wantReason: "relay_http_500",
			wantErr:    true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var sawRequestReview bool
			var sigValid bool
			ts := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				raw, _ := io.ReadAll(r.Body)
				sigValid = VerifyAppServiceSignature(secret, r.Method, r.URL.Path, r.Header.Get(HeaderAppTimestamp), raw, r.Header.Get(HeaderAppSignature))
				var req EntitlementRequest
				_ = json.Unmarshal(raw, &req)
				sawRequestReview = req.RequestReview
				w.WriteHeader(tc.status)
				_, _ = w.Write([]byte(tc.body))
			}))
			defer ts.Close()

			client := &RelayEntitlementClient{
				BaseURL:      ts.URL,
				ServiceToken: secret,
				HTTPClient:   ts.Client(),
				Now:          func() time.Time { return now },
			}
			res, err := client.CheckReviewEntitlement(context.Background(), EntitlementRequest{
				HeadSHA:              strings.Repeat("b", 40),
				InstallationID:       99,
				RepositoryID:         "1001",
				RepositoryName:       "acme/app",
				RepositoryOwnerID:    55,
				RepositoryVisibility: "private",
			})
			if !sigValid {
				t.Fatalf("expected valid HMAC signature on review entitlement request")
			}
			if !sawRequestReview {
				t.Fatalf("expected request_review=true in entitlement payload")
			}
			if tc.wantErr && err == nil {
				t.Fatalf("expected error, got nil")
			}
			if !tc.wantErr && err != nil {
				t.Fatalf("unexpected error: %v", err)
			}
			if res.Allowed != tc.wantAllow || res.IsAuthorized() != tc.wantAllow {
				t.Fatalf("got allowed=%v isAuthorized=%v, want %v (reason=%q)", res.Allowed, res.IsAuthorized(), tc.wantAllow, res.ReasonCode)
			}
			if tc.wantReason != "" && res.ReasonCode != tc.wantReason {
				t.Fatalf("got reason=%q, want %q", res.ReasonCode, tc.wantReason)
			}
		})
	}
}

func TestEndToEndEntitledPRDispatchesSignedReviewAndCallbackUpdatesCheckRun(t *testing.T) {
	const (
		webhookSecret  = "whsec_review_e2e"
		relaySecret    = "relay_hmac_e2e"
		callbackSecret = "cb_hmac_e2e"
		keyID          = "manvi-worker-prod-1"
	)
	now := time.Unix(1760000100, 0)
	pub, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}
	signers, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{keyID: pub})
	if err != nil {
		t.Fatalf("new review signers: %v", err)
	}

	var (
		mu             sync.Mutex
		dispatchedReqs []ReviewDispatchRequest
		dispatchSigsOK []bool
	)
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		ok := VerifyAppServiceSignature(relaySecret, r.Method, r.URL.Path, r.Header.Get(HeaderAppTimestamp), raw, r.Header.Get(HeaderAppSignature))
		switch r.URL.Path {
		case DefaultEntitlementPath:
			if !ok {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{
				"allowed": true,
				"tier": "team",
				"review": {
					"allowed": true,
					"budget_envelope": {"max_spend_nano_usd": 750000000, "envelope_token": "envtok_valid_750m"},
					"egress_consent": {"approved": true, "provider": "aws_bedrock"}
				}
			}`))
		case DefaultReviewDispatchPath:
			var dReq ReviewDispatchRequest
			_ = json.Unmarshal(raw, &dReq)
			mu.Lock()
			dispatchedReqs = append(dispatchedReqs, dReq)
			dispatchSigsOK = append(dispatchSigsOK, ok)
			mu.Unlock()
			w.WriteHeader(http.StatusAccepted)
			_, _ = w.Write([]byte(`{"queued":true}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer relaySrv.Close()

	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	leakedSecret := "ghp_1234567890abcdefghijklmnopqrstuvwxyz"

	runner := &fakeReviewSliceRunner{
		suiteResult: SuiteResult{
			PRGate: prgate.Evaluate(prgate.EvalInput{
				Mode:    "enforce",
				BaseSHA: baseSHA,
				HeadSHA: headSHA,
				Blast: &devmap.Blast{
					Change:   baseSHA + ".." + headSHA,
					Complete: true,
				},
			}),
			Verify: VerifyReport{
				BaseSHA: baseSHA,
				HeadSHA: headSHA,
			},
			Dedup: DedupReport{
				BaseRef: "main",
				BaseSHA: baseSHA,
				HeadSHA: headSHA,
			},
		},
		sliceResult: InternalReviewSlice{
			Owner:      "acme",
			Repo:       "payments",
			PullNumber: 42,
			BaseSHA:    baseSHA,
			HeadSHA:    headSHA,
			Slice: &devmap.SlicePRResult{
				Change:     baseSHA + ".." + headSHA,
				HeadSHA:    headSHA,
				Budget:     8000,
				Resolution: "indexed",
				Complete:   true,
				Symbols: []devmap.SliceSymbol{
					{
						QualifiedName: "billing/engine.go::CalculateTax",
						FilePath:      "billing/engine.go",
						StartLine:     10,
						EndLine:       25,
						ChangedLines:  5,
						Body:          "func CalculateTax() { token := \"" + leakedSecret + "\" }",
						Tokens:        40,
					},
				},
				Callers: []devmap.SliceContextSymbol{
					{
						QualifiedName: "billing/handler.go::HandleCheckout",
						FilePath:      "billing/engine.go",
						Distance:      1,
					},
				},
			},
		},
	}

	gh := &recordingGitHubClient{}
	srv := NewServer(ServerConfig{
		WebhookSecret: webhookSecret,
		GitHub:        gh,
		Entitlements: &RelayEntitlementClient{
			BaseURL:      relaySrv.URL,
			ServiceToken: relaySecret,
			HTTPClient:   relaySrv.Client(),
			Now:          func() time.Time { return now },
		},
		Runner: runner,
		ReviewDispatcher: &HTTPRelayReviewDispatcher{
			BaseURL:      relaySrv.URL,
			ServiceToken: relaySecret,
			HTTPClient:   relaySrv.Client(),
			Now:          func() time.Time { return now },
		},
		ReviewCallbackSecret: callbackSecret,
		ReviewCallbackURL:    "https://app.devcouncil.example/callbacks/manvi-review",
		ReviewSigners:        signers,
		Now:                  func() time.Time { return now },
	})
	defer srv.Shutdown(context.Background())

	ev := PullRequestEvent{
		Action: "opened",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Title:  "Fix tax rounding",
			Body:   "Adjusts rounding logic",
			Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
			Head:   GitCommitRef{Ref: "feat/tax", SHA: headSHA, Repo: &RepositoryBody{ID: 1001, FullName: "acme/payments"}},
		},
		Repository: RepositoryBody{
			ID:         1001,
			Name:       "payments",
			FullName:   "acme/payments",
			Private:    true,
			Visibility: "private",
			Owner:      AccountOwner{ID: 77, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 500},
	}
	evBytes, _ := json.Marshal(ev)
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(evBytes))
	req.Header.Set("X-GitHub-Event", "pull_request")
	req.Header.Set("X-GitHub-Delivery", "deliv-review-e2e-1")
	req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(webhookSecret, evBytes))
	rec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d: %s", rec.Code, rec.Body.String())
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}

	if runner.SliceCalls() != 1 {
		t.Fatalf("expected RunReviewSlice to be called once, got %d", runner.SliceCalls())
	}

	mu.Lock()
	if len(dispatchedReqs) != 1 {
		mu.Unlock()
		t.Fatalf("expected 1 review dispatch, got %d", len(dispatchedReqs))
	}
	dReq := dispatchedReqs[0]
	sigOK := dispatchSigsOK[0]
	mu.Unlock()

	if !sigOK {
		t.Fatalf("expected valid HMAC signature on review dispatch request")
	}
	if dReq.BudgetEnvelope.MaxSpendNanoUSD != 750000000 || dReq.BudgetEnvelope.EnvelopeToken != "envtok_valid_750m" {
		t.Fatalf("unexpected budget envelope: %+v", dReq.BudgetEnvelope)
	}
	if !dReq.EgressConsent.Approved || dReq.EgressConsent.Provider != EgressProviderAWSBedrock {
		t.Fatalf("unexpected egress consent: %+v", dReq.EgressConsent)
	}
	if len(dReq.DevMapSlices) != 1 || dReq.DevMapSlices[0].Path != "billing/engine.go" {
		t.Fatalf("unexpected devmap_slices: %+v", dReq.DevMapSlices)
	}
	// Secret inside InternalReviewSlice must be scrubbed before relay dispatch.
	if strings.Contains(dReq.DevMapSlices[0].Snippet, leakedSecret) {
		t.Fatalf("dispatched snippet leaked secret token: %q", dReq.DevMapSlices[0].Snippet)
	}
	// Privacy invariant: deterministic Check Runs must never contain InternalReviewSlice symbols/body.
	gh.mu.Lock()
	var inProgressReviewID int64
	for i, c := range gh.createdChecks {
		if c.Name == ManviReviewCheckRunName && c.Status == "in_progress" {
			inProgressReviewID = int64(i + 1)
		} else if strings.Contains(c.Output.Summary, "CalculateTax") {
			gh.mu.Unlock()
			t.Fatalf("deterministic check run %q leaked InternalReviewSlice symbol", c.Name)
		}
	}
	gh.mu.Unlock()
	if inProgressReviewID == 0 || dReq.CheckRunID != inProgressReviewID {
		t.Fatalf("expected in_progress %s check run ID=%d, dispatch had %d", ManviReviewCheckRunName, inProgressReviewID, dReq.CheckRunID)
	}

	// Now simulate the HMAC-signed completion callback with an Ed25519-signed dc.ReviewRecord
	// containing a secret in summary to prove ScrubbingGitHubClient scrubs it on Check Run update.
	signedRec := makeSignedReviewRecord(t, keyID, priv, dc.VerdictPassed, nil)
	cbPayload := ReviewCallbackPayload{
		Schema:                ReviewCallbackSchema,
		JobID:                 dReq.JobID,
		InstallationID:        500,
		CheckRunID:            dReq.CheckRunID,
		Owner:                 "acme",
		Repo:                  "payments",
		PullNumber:            42,
		BaseSHA:               baseSHA,
		HeadSHA:               headSHA,
		ReviewRecord:          signedRec,
		Summary:               "Looks great! Note: accidental echo " + leakedSecret,
		VerdictRecommendation: "approve",
		Redaction:             "dcredact",
	}
	cbBytes, _ := json.Marshal(cbPayload)
	tsStr := strconv.FormatInt(now.Unix(), 10)
	cbReq := httptest.NewRequest(http.MethodPost, DefaultReviewCallbackPath, bytes.NewReader(cbBytes))
	cbReq.Header.Set(HeaderAppTimestamp, tsStr)
	cbReq.Header.Set(HeaderAppSignature, ComputeAppServiceSignature(callbackSecret, http.MethodPost, DefaultReviewCallbackPath, tsStr, cbBytes))
	cbRec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(cbRec, cbReq)
	if cbRec.Code != http.StatusOK {
		t.Fatalf("expected 200 OK on callback, got %d: %s", cbRec.Code, cbRec.Body.String())
	}

	gh.mu.Lock()
	defer gh.mu.Unlock()
	var foundUpdate bool
	for _, upd := range gh.updatedChecks {
		if upd.ID == dReq.CheckRunID && upd.Req.Name == ManviReviewCheckRunName {
			foundUpdate = true
			if upd.Req.Status != "completed" || upd.Req.Conclusion != "success" {
				t.Fatalf("unexpected updated review check run: status=%q conclusion=%q", upd.Req.Status, upd.Req.Conclusion)
			}
			if strings.Contains(upd.Req.Output.Summary, leakedSecret) {
				t.Fatalf("ScrubbingGitHubClient failed to scrub secret from Check Run summary: %q", upd.Req.Output.Summary)
			}
		}
	}
	if !foundUpdate {
		t.Fatalf("expected Check Run %d (%s) to be updated by callback", dReq.CheckRunID, ManviReviewCheckRunName)
	}
}

func TestStage1DedupShortCircuitAndUnentitledSkipReviewDispatch(t *testing.T) {
	const webhookSecret = "whsec_skip_test"
	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)

	t.Run("stage1_dedup_short_circuit_skips_review", func(t *testing.T) {
		var dispatchCount int
		dispatcher := reviewDispatchFunc(func(_ context.Context, _ ReviewDispatchRequest) error {
			dispatchCount++
			return nil
		})
		runner := &fakeReviewSliceRunner{
			suiteResult: SuiteResult{
				ShortCircuitedByDedup: true,
				Dedup: DedupReport{
					BaseRef: "main",
					BaseSHA: baseSHA,
					HeadSHA: headSHA,
					Overlaps: []SiblingOverlap{
						{Number: 10, DuplicatePatch: true},
					},
				},
			},
		}
		srv := NewServer(ServerConfig{
			WebhookSecret: webhookSecret,
			GitHub:        &recordingGitHubClient{},
			Entitlements: staticEntitlementChecker{
				res: EntitlementResult{
					Allowed: true,
					Review: &ReviewEntitlement{
						Allowed:        true,
						BudgetEnvelope: BudgetEnvelope{MaxSpendNanoUSD: 500000, EnvelopeToken: "tok"},
						EgressConsent:  EgressConsent{Approved: true, Provider: EgressProviderAWSBedrock},
					},
				},
			},
			Runner:           runner,
			ReviewDispatcher: dispatcher,
		})
		defer srv.Shutdown(context.Background())

		ev := PullRequestEvent{
			Action: "opened",
			Number: 42,
			PullRequest: PullRequestBody{
				Number: 42,
				Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
				Head:   GitCommitRef{Ref: "feat/dup", SHA: headSHA, Repo: &RepositoryBody{ID: 1, FullName: "o/r"}},
			},
			Repository: RepositoryBody{
				ID: 1, Name: "r", FullName: "o/r", Private: true, Visibility: "private",
				Owner: AccountOwner{ID: 2, Login: "o"},
			},
			Installation: InstallationRef{ID: 3},
		}
		raw, _ := json.Marshal(ev)
		req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(raw))
		req.Header.Set("X-GitHub-Event", "pull_request")
		req.Header.Set("X-GitHub-Delivery", "deliv-dedup-1")
		req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(webhookSecret, raw))
		rec := httptest.NewRecorder()
		srv.Handler().ServeHTTP(rec, req)
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		_ = srv.WaitIdle(context.Background())

		if runner.SliceCalls() != 0 || dispatchCount != 0 {
			t.Fatalf("expected zero slice calls and dispatches on Stage 1 dedup short-circuit, got slice=%d dispatch=%d", runner.SliceCalls(), dispatchCount)
		}
	})

	t.Run("public_repo_without_review_entitlement_runs_static_only", func(t *testing.T) {
		var dispatchCount int
		dispatcher := reviewDispatchFunc(func(_ context.Context, _ ReviewDispatchRequest) error {
			dispatchCount++
			return nil
		})
		runner := &fakeReviewSliceRunner{
			suiteResult: SuiteResult{
				PRGate: prgate.Evaluate(prgate.EvalInput{Mode: "enforce", BaseSHA: baseSHA, HeadSHA: headSHA}),
				Verify: VerifyReport{BaseSHA: baseSHA, HeadSHA: headSHA},
			},
		}
		gh := &recordingGitHubClient{}
		srv := NewServer(ServerConfig{
			WebhookSecret:    webhookSecret,
			GitHub:           gh,
			Entitlements:     staticEntitlementChecker{res: EntitlementResult{Allowed: false}},
			Runner:           runner,
			ReviewDispatcher: dispatcher,
		})
		defer srv.Shutdown(context.Background())

		ev := PullRequestEvent{
			Action: "opened",
			Number: 7,
			PullRequest: PullRequestBody{
				Number: 7,
				Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
				Head:   GitCommitRef{Ref: "feat/oss", SHA: headSHA, Repo: &RepositoryBody{ID: 9, FullName: "org/oss"}},
			},
			Repository: RepositoryBody{
				ID: 9, Name: "oss", FullName: "org/oss", Private: false, Visibility: "public",
				Owner: AccountOwner{ID: 2, Login: "org"},
			},
			Installation: InstallationRef{ID: 3},
		}
		raw, _ := json.Marshal(ev)
		req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(raw))
		req.Header.Set("X-GitHub-Event", "pull_request")
		req.Header.Set("X-GitHub-Delivery", "deliv-oss-1")
		req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(webhookSecret, raw))
		rec := httptest.NewRecorder()
		srv.Handler().ServeHTTP(rec, req)
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		_ = srv.WaitIdle(context.Background())

		if runner.SliceCalls() != 0 || dispatchCount != 0 {
			t.Fatalf("expected zero review dispatches on unentitled public repo, got slice=%d dispatch=%d", runner.SliceCalls(), dispatchCount)
		}
	})
}

func TestReviewCallbackRejectsBadSignatureAndUntrustedAttestation(t *testing.T) {
	const (
		webhookSecret  = "whsec_cb_sec"
		callbackSecret = "cb_hmac_sec"
		keyID          = "trusted-worker-1"
	)
	now := time.Unix(1760000200, 0)
	pub, priv, _ := ed25519.GenerateKey(nil)
	_, roguePriv, _ := ed25519.GenerateKey(nil)
	signers, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{keyID: pub})
	if err != nil {
		t.Fatalf("NewReviewSigners: %v", err)
	}

	gh := &recordingGitHubClient{}
	srv := NewServer(ServerConfig{
		WebhookSecret:        webhookSecret,
		GitHub:               gh,
		ReviewCallbackSecret: callbackSecret,
		ReviewSigners:        signers,
		Now:                  func() time.Time { return now },
	})
	defer srv.Shutdown(context.Background())

	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)

	postCB := func(payload ReviewCallbackPayload, ts string, sig string) *httptest.ResponseRecorder {
		raw, _ := json.Marshal(payload)
		if sig == "" {
			sig = ComputeAppServiceSignature(callbackSecret, http.MethodPost, DefaultReviewCallbackPath, ts, raw)
		}
		req := httptest.NewRequest(http.MethodPost, DefaultReviewCallbackPath, bytes.NewReader(raw))
		req.Header.Set(HeaderAppTimestamp, ts)
		req.Header.Set(HeaderAppSignature, sig)
		rec := httptest.NewRecorder()
		srv.Handler().ServeHTTP(rec, req)
		return rec
	}

	validRec := makeSignedReviewRecord(t, keyID, priv, dc.VerdictPassed, nil)
	basePayload := ReviewCallbackPayload{
		Schema:         ReviewCallbackSchema,
		JobID:          "job-1",
		InstallationID: 10,
		CheckRunID:     20,
		Owner:          "acme",
		Repo:           "app",
		PullNumber:     1,
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
		ReviewRecord:   validRec,
		Redaction:      "dcredact",
	}

	tsNow := strconv.FormatInt(now.Unix(), 10)
	if rec := postCB(basePayload, tsNow, "sha256="+strings.Repeat("0", 64)); rec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401 on bad HMAC signature, got %d", rec.Code)
	}

	tsExpired := strconv.FormatInt(now.Add(-10*time.Minute).Unix(), 10)
	if rec := postCB(basePayload, tsExpired, ""); rec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401 on expired timestamp, got %d", rec.Code)
	}

	roguePayload := basePayload
	roguePayload.ReviewRecord = makeSignedReviewRecord(t, keyID, roguePriv, dc.VerdictPassed, nil)
	if rec := postCB(roguePayload, tsNow, ""); rec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401 on untrusted Ed25519 signature, got %d", rec.Code)
	}

	builtinPayload := basePayload
	builtinPayload.Redaction = "builtin"
	if rec := postCB(builtinPayload, tsNow, ""); rec.Code != http.StatusUnprocessableEntity {
		t.Fatalf("expected 422 when redaction != dcredact, got %d", rec.Code)
	}
}

func TestReviewCallbackEnforcesIsolationAndQuorum(t *testing.T) {
	const (
		webhookSecret  = "whsec_cb_iso"
		callbackSecret = "cb_hmac_iso"
		keyID          = "trusted-worker-iso"
	)
	now := time.Unix(1760000300, 0)
	pub, priv, _ := ed25519.GenerateKey(nil)
	signers, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{keyID: pub})
	if err != nil {
		t.Fatalf("NewReviewSigners: %v", err)
	}

	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	subject, criterion := testReviewDigests(baseSHA, headSHA)

	makeCustomRecord := func(t *testing.T, iso dc.ReviewIsolation, reviewers []dc.ReviewerRun) dc.ReviewRecord {
		t.Helper()
		rec := dc.NewReviewRecord(
			"pr-42",
			"ac-1",
			subject,
			criterion,
			"manvi/work.review.pr",
			dc.ReviewRubric{
				Path:   ".devcouncil/pr_review_rubric.md",
				SHA256: strings.Repeat("e", 64),
			},
			iso,
			reviewers,
			nil,
			dc.VerdictPassed,
		)
		if err := rec.Sign(keyID, priv); err != nil {
			t.Fatalf("sign review record: %v", err)
		}
		if err := rec.Validate(); err != nil {
			t.Fatalf("validate signed review record: %v", err)
		}
		return rec
	}

	twoCompleted := []dc.ReviewerRun{
		{ID: "security", Persona: "security", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
		{ID: "correctness", Persona: "correctness", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
	}

	cases := []struct {
		name            string
		isolation       dc.ReviewIsolation
		reviewers       []dc.ReviewerRun
		wantConclusion  string
		wantTitleSubs   []string
		wantSummarySubs []string
		forbidSummary   []string
	}{
		{
			name: "isolation_failed",
			isolation: dc.ReviewIsolation{
				Probe:  dc.IsolationFailed,
				Detail: "author prompt leaked\nsecond line",
			},
			reviewers:      twoCompleted,
			wantConclusion: "failure",
			wantTitleSubs:  []string{"isolation probe failed"},
			wantSummarySubs: []string{
				"- **Reviewers:** 2 of 2 completed (minimum 2)",
				"- **Isolation:** `failed` (author prompt leaked second line)",
				"- **Gate failure:**",
				"isolation probe `failed` did not pass",
			},
		},
		{
			name: "isolation_not_run",
			isolation: dc.ReviewIsolation{
				Probe:  dc.IsolationNotRun,
				Detail: "probe skipped by harness",
			},
			reviewers:      twoCompleted,
			wantConclusion: "failure",
			wantTitleSubs:  []string{"isolation probe not_run"},
			wantSummarySubs: []string{
				"- **Reviewers:** 2 of 2 completed (minimum 2)",
				"- **Isolation:** `not_run` (probe skipped by harness)",
				"- **Gate failure:**",
				"isolation probe `not_run` did not pass",
			},
		},
		{
			name: "single_completed_reviewer",
			isolation: dc.ReviewIsolation{
				Probe:  dc.IsolationPassed,
				Detail: "isolated",
			},
			reviewers: []dc.ReviewerRun{
				{ID: "security", Persona: "security", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
			},
			wantConclusion: "failure",
			wantTitleSubs:  []string{"1 of 1 reviewer(s) completed; need at least 2"},
			wantSummarySubs: []string{
				"- **Reviewers:** 1 of 1 completed (minimum 2)",
				"- **Isolation:** `passed` (isolated)",
				"- **Gate failure:**",
				"reviewer quorum not met: 1 of 1 completed (minimum 2 independent reviewers required)",
			},
		},
		{
			name: "two_reviewers_one_failed",
			isolation: dc.ReviewIsolation{
				Probe:  dc.IsolationPassed,
				Detail: "isolated",
			},
			reviewers: []dc.ReviewerRun{
				{ID: "security", Persona: "security", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
				{ID: "correctness", Persona: "correctness", Model: "claude-sonnet", Status: dc.ReviewerFailed, Error: "timeout"},
			},
			wantConclusion: "failure",
			wantTitleSubs:  []string{"1 of 2 reviewer(s) completed; need at least 2"},
			wantSummarySubs: []string{
				"- **Reviewers:** 1 of 2 completed (minimum 2)",
				"- **Isolation:** `passed` (isolated)",
				"- **Gate failure:**",
				"reviewer quorum not met: 1 of 2 completed (minimum 2 independent reviewers required)",
			},
		},
		{
			name: "two_reviewers_one_cancelled",
			isolation: dc.ReviewIsolation{
				Probe:  dc.IsolationPassed,
				Detail: "isolated",
			},
			reviewers: []dc.ReviewerRun{
				{ID: "security", Persona: "security", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
				{ID: "correctness", Persona: "correctness", Model: "claude-sonnet", Status: dc.ReviewerCancelled, Error: "deadline"},
			},
			wantConclusion: "failure",
			wantTitleSubs:  []string{"1 of 2 reviewer(s) completed; need at least 2"},
			wantSummarySubs: []string{
				"- **Reviewers:** 1 of 2 completed (minimum 2)",
				"- **Isolation:** `passed` (isolated)",
				"- **Gate failure:**",
				"reviewer quorum not met: 1 of 2 completed (minimum 2 independent reviewers required)",
			},
		},
		{
			name: "isolation_failed_and_under_quorum",
			isolation: dc.ReviewIsolation{
				Probe:  dc.IsolationFailed,
				Detail: "context leak",
			},
			reviewers: []dc.ReviewerRun{
				{ID: "security", Persona: "security", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
				{ID: "correctness", Persona: "correctness", Model: "claude-sonnet", Status: dc.ReviewerFailed},
			},
			wantConclusion: "failure",
			wantTitleSubs:  []string{"isolation failed", "1 of 2 reviewer(s) completed, need 2"},
			wantSummarySubs: []string{
				"- **Reviewers:** 1 of 2 completed (minimum 2)",
				"- **Isolation:** `failed` (context leak)",
				"- **Gate failure:**",
				"isolation probe `failed` did not pass (context leak)",
				"reviewer quorum not met: 1 of 2 completed (minimum 2 independent reviewers required)",
			},
		},
		{
			name: "valid_isolated_two_reviewers",
			isolation: dc.ReviewIsolation{
				Probe:  dc.IsolationPassed,
				Detail: "isolated",
			},
			reviewers:      twoCompleted,
			wantConclusion: "success",
			wantTitleSubs:  []string{"passed (2 of 2 reviewer(s) completed)"},
			wantSummarySubs: []string{
				"- **Reviewers:** 2 of 2 completed (minimum 2)",
				"- **Isolation:** `passed` (isolated)",
			},
			forbidSummary: []string{"- **Gate failure:**"},
		},
		{
			name:      "triage_only",
			isolation: dc.ReviewIsolation{Probe: dc.IsolationPassed, Detail: "isolated"},
			reviewers: []dc.ReviewerRun{
				{ID: "triage", Persona: prgate.ManviTriagePersona, Model: "m", Status: dc.ReviewerCompleted},
			},
			wantConclusion:  "failure",
			wantTitleSubs:   []string{"0 of 0 reviewer(s) completed; need at least 2"},
			wantSummarySubs: []string{"- **Reviewers:** 0 of 0 completed (minimum 2)", "reviewer quorum not met: 0 of 0 completed"},
		},
		{
			name:      "triage_and_one_reviewer",
			isolation: dc.ReviewIsolation{Probe: dc.IsolationPassed, Detail: "isolated"},
			reviewers: []dc.ReviewerRun{
				{ID: "triage", Persona: prgate.ManviTriagePersona, Model: "m", Status: dc.ReviewerCompleted},
				{ID: "security", Persona: "security", Model: "m", Status: dc.ReviewerCompleted},
			},
			wantConclusion:  "failure",
			wantTitleSubs:   []string{"1 of 1 reviewer(s) completed; need at least 2"},
			wantSummarySubs: []string{"- **Reviewers:** 1 of 1 completed (minimum 2)", "reviewer quorum not met: 1 of 1 completed"},
		},
		{
			name:      "triage_one_completed_one_failed",
			isolation: dc.ReviewIsolation{Probe: dc.IsolationPassed, Detail: "isolated"},
			reviewers: []dc.ReviewerRun{
				{ID: "triage", Persona: prgate.ManviTriagePersona, Model: "m", Status: dc.ReviewerCompleted},
				{ID: "security", Persona: "security", Model: "m", Status: dc.ReviewerCompleted},
				{ID: "correctness", Persona: "correctness", Model: "m", Status: dc.ReviewerFailed},
			},
			wantConclusion:  "failure",
			wantTitleSubs:   []string{"1 of 2 reviewer(s) completed; need at least 2"},
			wantSummarySubs: []string{"- **Reviewers:** 1 of 2 completed (minimum 2)", "reviewer quorum not met: 1 of 2 completed"},
		},
		{
			name:      "triage_and_two_reviewers",
			isolation: dc.ReviewIsolation{Probe: dc.IsolationPassed, Detail: "isolated"},
			reviewers: []dc.ReviewerRun{
				{ID: "triage", Persona: prgate.ManviTriagePersona, Model: "m", Status: dc.ReviewerCompleted},
				{ID: "security", Persona: "security", Model: "m", Status: dc.ReviewerCompleted},
				{ID: "correctness", Persona: "correctness", Model: "m", Status: dc.ReviewerCompleted},
			},
			wantConclusion:  "success",
			wantTitleSubs:   []string{"passed (2 of 2 reviewer(s) completed)"},
			wantSummarySubs: []string{"- **Reviewers:** 2 of 2 completed (minimum 2)"},
			forbidSummary:   []string{"**Gate failure:**"},
		},
		// Enough completed for quorum, but one failed so coverage is incomplete.
		{
			name:      "three_reviewers_one_failed",
			isolation: dc.ReviewIsolation{Probe: dc.IsolationPassed, Detail: "isolated"},
			reviewers: []dc.ReviewerRun{
				{ID: "security", Persona: "security", Model: "m", Status: dc.ReviewerCompleted},
				{ID: "correctness", Persona: "correctness", Model: "m", Status: dc.ReviewerCompleted},
				{ID: "tests", Persona: "tests", Model: "m", Status: dc.ReviewerFailed},
			},
			wantConclusion: "action_required",
			wantTitleSubs:  []string{"action required", "incomplete coverage", "2 of 3 reviewer(s) completed"},
			wantSummarySubs: []string{
				"- **Reviewers:** 2 of 3 completed (minimum 2)",
				"#### Coverage",
				"- **Coverage:** incomplete; findings may be missing and human review is needed",
				"- **Reviewer completion:** not every reviewer run completed",
			},
			forbidSummary: []string{"**Gate failure:**"},
		},
	}

	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			gh := &recordingGitHubClient{}
			srv := NewServer(ServerConfig{
				WebhookSecret:        webhookSecret,
				GitHub:               gh,
				ReviewCallbackSecret: callbackSecret,
				ReviewSigners:        signers,
				Now:                  func() time.Time { return now },
			})
			defer srv.Shutdown(context.Background())

			checkRunID := int64(100 + i)
			payload := ReviewCallbackPayload{
				Schema:         ReviewCallbackSchema,
				JobID:          fmt.Sprintf("job-iso-%d", i),
				InstallationID: 10,
				CheckRunID:     checkRunID,
				Owner:          "acme",
				Repo:           "app",
				PullNumber:     42,
				BaseSHA:        baseSHA,
				HeadSHA:        headSHA,
				ReviewRecord:   makeCustomRecord(t, tc.isolation, tc.reviewers),
				Redaction:      "dcredact",

				VerdictRecommendation: "no_concerns_found",
				Summary:               "Nothing to report.",
			}

			raw, err := json.Marshal(payload)
			if err != nil {
				t.Fatalf("marshal payload: %v", err)
			}
			ts := strconv.FormatInt(now.Unix(), 10)
			sig := ComputeAppServiceSignature(callbackSecret, http.MethodPost, DefaultReviewCallbackPath, ts, raw)
			req := httptest.NewRequest(http.MethodPost, DefaultReviewCallbackPath, bytes.NewReader(raw))
			req.Header.Set(HeaderAppTimestamp, ts)
			req.Header.Set(HeaderAppSignature, sig)
			rec := httptest.NewRecorder()
			srv.Handler().ServeHTTP(rec, req)

			if rec.Code != http.StatusOK {
				t.Fatalf("expected HTTP 200, got %d: %s", rec.Code, rec.Body.String())
			}

			var respBody struct {
				Conclusion string `json:"conclusion"`
			}
			if err := json.Unmarshal(rec.Body.Bytes(), &respBody); err != nil {
				t.Fatalf("decode callback response: %v", err)
			}
			if respBody.Conclusion != tc.wantConclusion {
				t.Fatalf("callback response conclusion = %q, want %q", respBody.Conclusion, tc.wantConclusion)
			}

			gh.mu.Lock()
			defer gh.mu.Unlock()
			if len(gh.updatedChecks) != 1 {
				t.Fatalf("expected 1 Check Run update, got %d", len(gh.updatedChecks))
			}
			upd := gh.updatedChecks[0]
			if upd.ID != checkRunID {
				t.Fatalf("updated CheckRunID = %d, want %d", upd.ID, checkRunID)
			}
			if upd.Req.Status != "completed" || upd.Req.Conclusion != tc.wantConclusion {
				t.Fatalf("check run status=%q conclusion=%q, want completed/%q", upd.Req.Status, upd.Req.Conclusion, tc.wantConclusion)
			}
			for _, sub := range tc.wantTitleSubs {
				if !strings.Contains(upd.Req.Output.Title, sub) {
					t.Errorf("check run title %q missing substring %q", upd.Req.Output.Title, sub)
				}
			}
			for _, sub := range tc.wantSummarySubs {
				if !strings.Contains(upd.Req.Output.Summary, sub) {
					t.Errorf("check run summary %q missing substring %q", upd.Req.Output.Summary, sub)
				}
			}
			// The record says passed in every case. Only a review that counts may
			// show that, and its recommendation, as the outcome.
			counted := []string{"- **Verdict:** `passed`", "- **Recommendation:** `no_concerns_found`", "#### Summary\n"}
			uncounted := []string{
				"- **Gate failure:** this review does not count: ",
				"- **Reported verdict (does not count):** `passed`",
				"- **Reported recommendation (does not count):** `no_concerns_found`",
				"#### Reported summary (does not count)\n",
			}
			want, unwanted := counted, uncounted
			if tc.wantConclusion == "failure" {
				want, unwanted = uncounted, counted
			}
			for _, sub := range want {
				if !strings.Contains(upd.Req.Output.Summary, sub) {
					t.Errorf("check run summary %q missing %q", upd.Req.Output.Summary, sub)
				}
			}
			for _, sub := range unwanted {
				if strings.Contains(upd.Req.Output.Summary, sub) {
					t.Errorf("check run summary %q contains %q", upd.Req.Output.Summary, sub)
				}
			}
			for _, forbid := range tc.forbidSummary {
				if strings.Contains(upd.Req.Output.Summary, forbid) {
					t.Errorf("check run summary %q unexpectedly contains %q", upd.Req.Output.Summary, forbid)
				}
			}
		})
	}
}

func TestCLIRunnerRunReviewSlicePurgesAuthBeforeDevMap(t *testing.T) {
	const installToken = "ghs_secret_install_token"
	fixture := newGitHTTPFixture(t, installToken)
	defer fixture.server.Close()

	if err := os.WriteFile(filepath.Join(fixture.workDir, "main.go"), []byte("package main\nfunc A() int { return 1 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(t, fixture.workDir, "add", ".")
	runGit(t, fixture.workDir, "commit", "-m", "base")
	baseSHA := runGit(t, fixture.workDir, "rev-parse", "HEAD")

	if err := os.WriteFile(filepath.Join(fixture.workDir, "main.go"), []byte("package main\nfunc A() int { return 2 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(t, fixture.workDir, "add", ".")
	runGit(t, fixture.workDir, "commit", "-m", "head")
	headSHA := runGit(t, fixture.workDir, "rev-parse", "HEAD")
	runGit(t, fixture.workDir, "push", fixture.bareDir, "main:refs/heads/main")

	tmp := t.TempDir()
	// Fake devmap binary outside checkout that verifies no git token leaked in env
	// and emits a valid devmap slice-pr --json payload.
	fakeDevMap := filepath.Join(tmp, "fake-devmap.sh")
	script := `#!/bin/sh
set -eu
if [ -n "${GIT_CONFIG_PARAMETERS:-}" ] || [ -n "${GITHUB_TOKEN:-}" ]; then
  echo "auth env leaked" >&2
  exit 99
fi
if [ -f ".git/config" ] && grep -q "ghs_secret_install_token" ".git/config"; then
  echo "install token leaked in .git/config" >&2
  exit 98
fi
for arg in "$@"; do
  case "$arg" in
    --help|-h)
      echo "devmap fake help --graph-output"
      exit 0
      ;;
    status)
      echo '{"host_contract_version":4,"schema_version":19,"expected_schema_version":19,"schema_relation":"compatible","reader_ready":true,"query_ready":true,"db_path":".devmap/codeintel/devmap.sqlite","generation_id":1,"capabilities":{"slice_pr":true},"complete":true,"head_sha":"` + headSHA + `","files_indexed":1,"symbols":1,"edges":0}'
      exit 0
      ;;
    build)
      echo '{"ok":true,"files_indexed":1,"symbols":1,"edges":0}'
      exit 0
      ;;
    slice-pr)
      echo '{"change":"` + baseSHA + `..` + headSHA + `","head_sha":"` + headSHA + `","budget":8000,"depth":2,"max_hunks":16,"resolution":"indexed","shown":1,"total":1,"hidden":0,"truncated":false,"tokens_used":24,"complete":true,"hunks":[],"symbols":[{"qualified_name":"main.go::A","file_path":"main.go","start_line":2,"end_line":2,"changed_lines":1,"deletion_only":false,"body":"func A() int { return 2 }","tokens":24}],"callers":[],"callees":[],"unattributed":[],"unavailable":[]}'
      exit 0
      ;;
  esac
done
echo "unexpected args: $*" >&2
exit 1
`
	if err := os.WriteFile(fakeDevMap, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}

	runner := &CLIRunner{
		DevMapBin:  fakeDevMap,
		BuildIndex: true,
	}
	slice, err := runner.RunReviewSlice(context.Background(), RunRequest{
		Owner:        "acme",
		Repo:         "demo",
		PullNumber:   5,
		CloneURL:     fixture.cloneURL,
		InstallToken: installToken,
		BaseRef:      "main",
		BaseSHA:      baseSHA,
		HeadSHA:      headSHA,
	}, devmap.SlicePROptions{Budget: 8000})
	if err != nil {
		t.Fatalf("CLIRunner.RunReviewSlice failed: %v", err)
	}
	if !fixture.authVerified.Load() {
		t.Fatalf("expected git fetch to authenticate with install token before purging")
	}
	if slice.Slice == nil || len(slice.Slice.Symbols) != 1 || slice.Slice.Symbols[0].QualifiedName != "main.go::A" {
		t.Fatalf("unexpected slice result: %+v", slice.Slice)
	}
	mapped := BuildReviewDispatchSlices(slice)
	if len(mapped) != 1 || mapped[0].Path != "main.go" || len(mapped[0].ImpactedSymbols) != 1 {
		t.Fatalf("unexpected mapped devmap slices: %+v", mapped)
	}
	// Ensure Scrubber is referenced cleanly so import stays verified.
	_ = (*redact.Scrubber)(nil)
}

type reviewDispatchFunc func(ctx context.Context, req ReviewDispatchRequest) error

func (f reviewDispatchFunc) DispatchReview(ctx context.Context, req ReviewDispatchRequest) error {
	return f(ctx, req)
}

type staticEntitlementChecker struct {
	res EntitlementResult
	err error
}

func (s staticEntitlementChecker) CheckPrivateRepo(_ context.Context, _ EntitlementRequest) (EntitlementResult, error) {
	return s.res, s.err
}

type fakeRepoCacheLeaser struct {
	mu      sync.Mutex
	calls   int
	lastReq repocache.SyncAndLeaseRequest
	resp    repocache.SyncAndLeaseResponse
	err     error
}

func (f *fakeRepoCacheLeaser) SyncAndLease(_ context.Context, req repocache.SyncAndLeaseRequest) (repocache.SyncAndLeaseResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls++
	f.lastReq = req
	if f.err != nil {
		return repocache.SyncAndLeaseResponse{}, f.err
	}
	return f.resp, nil
}

func TestDispatchManviReviewAttachesCheckoutLeaseAndFailsClosed(t *testing.T) {
	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	now := time.Date(2026, 12, 21, 16, 0, 0, 0, time.UTC)

	leaseTok, _, err := repocache.MintLeaseToken("lease-test-secret", repocache.CheckoutLeaseClaims{
		JobID:          "deliv-lease-1",
		InstallationID: 77,
		Owner:          "acme",
		Repo:           "payments",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}, now)
	if err != nil {
		t.Fatalf("MintLeaseToken: %v", err)
	}
	expiresAt := now.Add(repocache.DefaultCheckoutLeaseTTL).UTC().Format(time.RFC3339)

	var (
		mu         sync.Mutex
		dispatched []ReviewDispatchRequest
	)
	gh := &recordingGitHubClient{}
	leaser := &fakeRepoCacheLeaser{
		resp: repocache.SyncAndLeaseResponse{
			LeaseToken: leaseTok,
			LeaseID:    "lease-1",
			ExpiresAt:  expiresAt,
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: "whsec",
		GitHub:        gh,
		RepoCache:     leaser,
		ReviewDispatcher: reviewDispatchFunc(func(_ context.Context, req ReviewDispatchRequest) error {
			mu.Lock()
			dispatched = append(dispatched, req)
			mu.Unlock()
			return nil
		}),
		Now: func() time.Time { return now },
	})
	defer srv.Shutdown(context.Background())

	job := prGateJob{
		deliveryID:   "deliv-lease-1",
		eventType:    "pull_request",
		baseRef:      "main",
		baseSHA:      baseSHA,
		headSHA:      headSHA,
		pullNumber:   42,
		owner:        "acme",
		repoName:     "payments",
		installation: InstallationRef{ID: 77},
		repository:   RepositoryBody{FullName: "acme/payments", Private: true},
	}
	ent := &EntitlementResult{
		Allowed: true,
		Review: &ReviewEntitlement{
			Allowed:        true,
			BudgetEnvelope: BudgetEnvelope{MaxSpendNanoUSD: 500_000_000, EnvelopeToken: "gpbe_signed"},
			EgressConsent:  EgressConsent{Approved: true, Provider: EgressProviderAWSBedrock},
		},
	}

	srv.maybeDispatchManviReview(context.Background(), "ghs_install_tok", job, ent)

	mu.Lock()
	gotCount := len(dispatched)
	var gotReq ReviewDispatchRequest
	if gotCount > 0 {
		gotReq = dispatched[0]
	}
	mu.Unlock()

	if gotCount != 1 {
		t.Fatalf("expected 1 dispatched review, got %d", gotCount)
	}
	if gotReq.CheckoutLeaseToken != leaseTok {
		t.Fatalf("expected checkout_lease_token=%q, got %q", leaseTok, gotReq.CheckoutLeaseToken)
	}
	if gotReq.CheckoutLeaseExpiresAt != expiresAt {
		t.Fatalf("expected checkout_lease_expires_at=%q, got %q", expiresAt, gotReq.CheckoutLeaseExpiresAt)
	}
	if leaser.lastReq.InstallToken != "ghs_install_tok" {
		t.Fatalf("expected SyncAndLease to receive installation token for mirror refresh")
	}

	// Fail closed when repo-cache returns an error: zero dispatch.
	leaser.err = io.ErrUnexpectedEOF
	job.headSHA = strings.Repeat("c", 40) // a new change: the first is already dispatched
	srv.maybeDispatchManviReview(context.Background(), "ghs_install_tok", job, ent)
	mu.Lock()
	afterErrCount := len(dispatched)
	mu.Unlock()
	if afterErrCount != 1 {
		t.Fatalf("expected fail-closed skip when repo-cache fails, got %d dispatches", afterErrCount)
	}
}

// A draft is not paid for, however often it is pushed to; marking it ready pays
// once, and turning it back into a draft does not replace the review it had.
func TestDraftPullRequestIsReviewedOnceItIsReady(t *testing.T) {
	const webhookSecret = "whsec_draft_test"
	base, first, second := strings.Repeat("a", 40), strings.Repeat("b", 40), strings.Repeat("c", 40)
	var dispatched []string
	runner := &fakeReviewSliceRunner{suiteResult: SuiteResult{
		PRGate: prgate.Evaluate(prgate.EvalInput{Mode: "enforce", BaseSHA: base, HeadSHA: first}),
		Verify: VerifyReport{BaseSHA: base, HeadSHA: first},
	}}
	gh := &recordingGitHubClient{}
	srv := NewServer(ServerConfig{
		WebhookSecret: webhookSecret,
		GitHub:        gh,
		Entitlements: staticEntitlementChecker{res: EntitlementResult{Allowed: true, Review: &ReviewEntitlement{
			Allowed:        true,
			BudgetEnvelope: BudgetEnvelope{MaxSpendNanoUSD: 500000, EnvelopeToken: "tok"},
			EgressConsent:  EgressConsent{Approved: true, Provider: EgressProviderAWSBedrock},
		}}},
		Runner: runner,
		ReviewDispatcher: reviewDispatchFunc(func(_ context.Context, req ReviewDispatchRequest) error {
			dispatched = append(dispatched, req.HeadSHA)
			return nil
		}),
		ReviewCallbackSecret: "cb",
		ReviewCallbackURL:    "https://app.devcouncil.example/callbacks/manvi-review",
	})
	defer srv.Shutdown(context.Background())

	deliver := func(id, action, head string, draft bool) (reviewChecks []CheckRunRequest) {
		t.Helper()
		gh.mu.Lock()
		seen := len(gh.createdChecks)
		gh.mu.Unlock()
		raw, _ := json.Marshal(PullRequestEvent{
			Action: action,
			Number: 42,
			PullRequest: PullRequestBody{
				Number: 42,
				Draft:  draft,
				Base:   GitCommitRef{Ref: "main", SHA: base},
				Head:   GitCommitRef{Ref: "feat/x", SHA: head, Repo: &RepositoryBody{ID: 1, FullName: "o/r"}},
			},
			Repository: RepositoryBody{
				ID: 1, Name: "r", FullName: "o/r", Private: true, Visibility: "private",
				Owner: AccountOwner{ID: 2, Login: "o"},
			},
			Installation: InstallationRef{ID: 3},
		})
		req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(raw))
		req.Header.Set("X-GitHub-Event", "pull_request")
		req.Header.Set("X-GitHub-Delivery", id)
		req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(webhookSecret, raw))
		rec := httptest.NewRecorder()
		srv.Handler().ServeHTTP(rec, req)
		if rec.Code != http.StatusAccepted {
			t.Fatalf("%s: got %d %s", action, rec.Code, rec.Body)
		}
		if err := srv.WaitIdle(context.Background()); err != nil {
			t.Fatal(err)
		}
		gh.mu.Lock()
		defer gh.mu.Unlock()
		for _, c := range gh.createdChecks[seen:] {
			if c.Name == ManviReviewCheckRunName {
				reviewChecks = append(reviewChecks, c)
			}
		}
		return reviewChecks
	}

	for i, step := range []struct{ action, head string }{{"opened", first}, {"synchronize", second}} {
		checks := deliver(fmt.Sprintf("draft-%d", i), step.action, step.head, true)
		if len(dispatched) != 0 || runner.SliceCalls() != 0 {
			t.Fatalf("%s: a draft started a review: %v, %d slice run(s)", step.action, dispatched, runner.SliceCalls())
		}
		if len(checks) != 1 || checks[0].Conclusion != "action_required" || !strings.Contains(checks[0].Output.Summary, "Mark it ready") {
			t.Fatalf("%s: review checks = %+v, want one that waits and does not pass", step.action, checks)
		}
	}
	deliver("ready", "ready_for_review", second, false)
	if !slices.Equal(dispatched, []string{second}) {
		t.Fatalf("dispatched %v, want one review of the head that was marked ready", dispatched)
	}
	if checks := deliver("back", "reopened", second, true); len(dispatched) != 1 || len(checks) != 0 {
		t.Fatalf("a reviewed head made a draft again: %d dispatch(es), checks %+v; want its review left as it is", len(dispatched), checks)
	}
}

// draftGitHub holds the draft's review check open while it is being posted.
type draftGitHub struct {
	recordingGitHubClient
	entered, release chan struct{}
	once             sync.Once
}

func (g *draftGitHub) CreateCheckRun(ctx context.Context, token, owner, repo string, req CheckRunRequest) (*CheckRunResponse, error) {
	if g.release != nil && req.Name == ManviReviewCheckRunName && req.Conclusion == "action_required" {
		g.once.Do(func() { close(g.entered); <-g.release })
	}
	return g.recordingGitHubClient.CreateCheckRun(ctx, token, owner, repo, req)
}

// switchEntitlement is an entitlement that can be withdrawn between two jobs.
type switchEntitlement struct {
	mu  sync.Mutex
	res EntitlementResult
}

func (e *switchEntitlement) CheckPrivateRepo(context.Context, EntitlementRequest) (EntitlementResult, error) {
	e.mu.Lock()
	defer e.mu.Unlock()
	return e.res, nil
}

// A pull request marked ready is reviewed even while its draft's check is still
// being posted, and that check never outlasts the draft: where no review can
// start, it says why instead of asking for something already done.
func TestReadyPullRequestIsNotLeftWithItsDraftCheck(t *testing.T) {
	base, head := strings.Repeat("a", 40), strings.Repeat("b", 40)
	suite := SuiteResult{
		PRGate: prgate.Evaluate(prgate.EvalInput{Mode: "enforce", BaseSHA: base, HeadSHA: head}),
		Verify: VerifyReport{BaseSHA: base, HeadSHA: head},
	}
	for _, tc := range []struct {
		name       string
		during     bool // ready arrives while the draft's check is being posted
		change     func(*fakeReviewSliceRunner, *switchEntitlement)
		dispatches int
		replaced   string
	}{
		{name: "ready after the draft", dispatches: 1},
		{name: "ready while the draft check is posted", during: true, dispatches: 1},
		{name: "no longer entitled", replaced: "not available", change: func(_ *fakeReviewSliceRunner, e *switchEntitlement) {
			e.mu.Lock()
			defer e.mu.Unlock()
			e.res.Review = nil
		}},
		{name: "gate refused", replaced: "entitlement was not confirmed", change: func(_ *fakeReviewSliceRunner, e *switchEntitlement) {
			e.mu.Lock()
			defer e.mu.Unlock()
			e.res = EntitlementResult{ReasonCode: "tier_required"}
		}},
		{name: "now a duplicate", replaced: "duplicates or conflicts", change: func(r *fakeReviewSliceRunner, _ *switchEntitlement) {
			r.mu.Lock()
			defer r.mu.Unlock()
			r.suiteResult = SuiteResult{ShortCircuitedByDedup: true}
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			gh := &draftGitHub{}
			if tc.during {
				gh.entered, gh.release = make(chan struct{}), make(chan struct{})
			}
			runner := &fakeReviewSliceRunner{suiteResult: suite}
			runner.suiteResult.Verify.Degraded = []string{"not cached"}
			ent := &switchEntitlement{res: EntitlementResult{Allowed: true, Review: &ReviewEntitlement{
				Allowed:        true,
				BudgetEnvelope: BudgetEnvelope{MaxSpendNanoUSD: 1, EnvelopeToken: "t"},
				EgressConsent:  EgressConsent{Approved: true, Provider: EgressProviderAWSBedrock},
			}}}
			var mu sync.Mutex
			dispatches := 0
			srv := NewServer(ServerConfig{
				WebhookSecret: "s", GitHub: gh, Entitlements: ent, Runner: runner,
				ReviewDispatcher: reviewDispatchFunc(func(context.Context, ReviewDispatchRequest) error {
					mu.Lock()
					defer mu.Unlock()
					dispatches++
					return nil
				}),
				ReviewCallbackSecret: "cb", ReviewCallbackURL: "https://app.devcouncil.example/callbacks/manvi-review",
			})
			defer srv.Shutdown(context.Background())
			send := func(id, action string, draft bool) {
				t.Helper()
				raw, _ := json.Marshal(PullRequestEvent{
					Action: action, Number: 42,
					PullRequest: PullRequestBody{
						Number: 42, Draft: draft,
						Base: GitCommitRef{Ref: "main", SHA: base},
						Head: GitCommitRef{Ref: "f", SHA: head, Repo: &RepositoryBody{ID: 1, FullName: "o/r"}},
					},
					Repository:   RepositoryBody{ID: 1, Name: "r", FullName: "o/r", Private: true, Visibility: "private", Owner: AccountOwner{ID: 2, Login: "o"}},
					Installation: InstallationRef{ID: 3},
				})
				req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(raw))
				req.Header.Set("X-GitHub-Event", "pull_request")
				req.Header.Set("X-GitHub-Delivery", id)
				req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature("s", raw))
				rec := httptest.NewRecorder()
				srv.Handler().ServeHTTP(rec, req)
				if rec.Code != http.StatusAccepted {
					t.Fatalf("%s: got %d %s", action, rec.Code, rec.Body)
				}
			}

			send("1", "opened", true)
			if tc.during {
				<-gh.entered
			} else if err := srv.WaitIdle(context.Background()); err != nil {
				t.Fatal(err)
			}
			if tc.change != nil {
				tc.change(runner, ent)
			}
			send("2", "ready_for_review", false)
			if tc.during {
				time.Sleep(50 * time.Millisecond) // let the ready job reach the draft's check
				close(gh.release)
			}
			if err := srv.WaitIdle(context.Background()); err != nil {
				t.Fatal(err)
			}

			if dispatches != tc.dispatches {
				t.Fatalf("%d review(s) dispatched, want %d", dispatches, tc.dispatches)
			}
			gh.mu.Lock()
			defer gh.mu.Unlock()
			var last CheckRunRequest
			for _, c := range gh.createdChecks {
				if c.Name == ManviReviewCheckRunName {
					last = c
				}
			}
			for _, u := range gh.updatedChecks {
				if u.Req.Name == ManviReviewCheckRunName {
					last = u.Req
				}
			}
			if last.Conclusion == "action_required" || !strings.Contains(last.Output.Summary, tc.replaced) {
				t.Fatalf("the ready pull request's review check is %+v", last)
			}
		})
	}
}
