package prgateapp

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"go/parser"
	"go/token"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func testBudgetKey() [32]byte {
	return [32]byte{
		0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
		0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10,
		0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
		0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00,
	}
}

type fakeAgenticRunner struct {
	mu     sync.Mutex
	calls  []AgenticRunRequest
	res    AgenticRunResult
	err    error
	panicV any
}

func (f *fakeAgenticRunner) RunAgentic(ctx context.Context, req AgenticRunRequest) (AgenticRunResult, error) {
	f.mu.Lock()
	f.calls = append(f.calls, req)
	panicV := f.panicV
	res := f.res
	err := f.err
	f.mu.Unlock()
	if panicV != nil {
		panic(panicV)
	}
	if err != nil {
		return AgenticRunResult{}, err
	}
	return res, nil
}

func (f *fakeAgenticRunner) callCount() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return len(f.calls)
}

func TestBudgetEnvelopeSignVerifyAndManviWireParity(t *testing.T) {
	key := testBudgetKey()
	claims := BudgetEnvelopeClaims{
		V:                      1,
		RootTaskID:             "task-golden-1",
		RemainingDepth:         2,
		RemainingSpawns:        8,
		RemainingVerifications: 6,
		USDCeilingNano:         25_000_000_000,
		ExpiresAtMs:            2_000_000_000_000,
		Issuer:                 "gitpulse-relay",
	}
	tokenStr, err := SignBudgetEnvelope(claims, key)
	if err != nil {
		t.Fatalf("SignBudgetEnvelope: %v", err)
	}
	if !strings.HasPrefix(tokenStr, BudgetEnvelopePrefix) {
		t.Fatalf("expected prefix %q, got %q", BudgetEnvelopePrefix, tokenStr)
	}

	got, err := VerifyBudgetEnvelopeAt(tokenStr, key, 1_900_000_000_000)
	if err != nil {
		t.Fatalf("VerifyBudgetEnvelopeAt: %v", err)
	}
	if got != claims {
		t.Fatalf("claims mismatch:\n got: %+v\nwant: %+v", got, claims)
	}

	// Wrong key must fail.
	var wrongKey [32]byte
	for i := range wrongKey {
		wrongKey[i] = 0x42
	}
	if _, err := VerifyBudgetEnvelopeAt(tokenStr, wrongKey, 1_900_000_000_000); err == nil {
		t.Fatal("expected wrong key to fail verification")
	}

	// Tampered signature must fail.
	tampered := tokenStr[:len(tokenStr)-1]
	if tokenStr[len(tokenStr)-1] == 'a' {
		tampered += "b"
	} else {
		tampered += "a"
	}
	if _, err := VerifyBudgetEnvelopeAt(tampered, key, 1_900_000_000_000); err == nil {
		t.Fatal("expected tampered signature to fail verification")
	}

	// Expired token must fail.
	if _, err := VerifyBudgetEnvelopeAt(tokenStr, key, 2_000_000_000_000); err == nil {
		t.Fatal("expected expired envelope to fail verification")
	}

	// LoadBudgetKeyAt round-trip.
	keyPath := filepath.Join(t.TempDir(), "budget-envelope.key")
	if err := os.WriteFile(keyPath, []byte(hex.EncodeToString(key[:])+"\n"), 0o600); err != nil {
		t.Fatalf("write key file: %v", err)
	}
	loaded, err := LoadBudgetKeyAt(keyPath)
	if err != nil {
		t.Fatalf("LoadBudgetKeyAt: %v", err)
	}
	if loaded != key {
		t.Fatalf("loaded key mismatch")
	}
}

func TestScrubBudgetEnvelopesRedactsTokensEverywhere(t *testing.T) {
	key := testBudgetKey()
	tok, err := SignBudgetEnvelope(BudgetEnvelopeClaims{
		V:              1,
		RootTaskID:     "pr-42",
		USDCeilingNano: 1_000_000_000,
		ExpiresAtMs:    2_000_000_000_000,
		Issuer:         "gitpulse-relay",
	}, key)
	if err != nil {
		t.Fatal(err)
	}
	input := "prefix WAYLODE_BUDGET_ENVELOPE=" + tok + " middle " + tok + " suffix gpbe_short"
	scrubbed := ScrubBudgetEnvelopes(input)
	if strings.Contains(scrubbed, tok) {
		t.Fatalf("token leaked after scrub: %q", scrubbed)
	}
	if strings.Count(scrubbed, "<redacted>") != 2 {
		t.Fatalf("expected 2 redactions, got %q", scrubbed)
	}
	if !strings.HasPrefix(scrubbed, "prefix WAYLODE_BUDGET_ENVELOPE=<redacted>") || !strings.HasSuffix(scrubbed, "suffix gpbe_short") {
		t.Fatalf("unexpected scrubbed output: %q", scrubbed)
	}
}

func TestPrivatePRHTTP402MeteredExhaustedDegradesToDeterministicOnly(t *testing.T) {
	var mu sync.Mutex
	var settleCalls []SettlementRequest

	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		rawBody, _ := io.ReadAll(io.LimitReader(r.Body, 256*1024))
		if !VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, r.Header.Get(HeaderAppTimestamp), rawBody, r.Header.Get(HeaderAppSignature)) {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		switch r.URL.Path {
		case DefaultEntitlementPath:
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusPaymentRequired)
			_, _ = w.Write([]byte(`{
				"deterministic":{"allowed":true,"tier":"pro","repos_used":2,"max_repos":5,"unlimited":true},
				"metered_agentic":{"allowed":false,"credit_exhausted":true,"reservation_id":"res-unbilled-402","code":"grant_cap_reached"}
			}`))
		case DefaultSettlementPath:
			var sreq SettlementRequest
			if err := json.Unmarshal(rawBody, &sreq); err != nil {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			mu.Lock()
			settleCalls = append(settleCalls, sreq)
			mu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"settled":true,"released_nano":0}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer relaySrv.Close()

	entClient := &RelayEntitlementClient{
		BaseURL:      relaySrv.URL,
		ServiceToken: testAppSecret,
	}

	failReport := passingReport()
	failReport.Outcome = prgate.OutcomeFailure
	failReport.Summary.BlockingFindings = 1
	failReport.Findings = []prgate.FindingItem{
		{
			ID:       "f-1",
			GapType:  "stub_or_placeholder",
			Severity: "high",
			Blocking: true,
			Path:     "pkg/app.go",
			Line:     12,
			Message:  "Stub detected",
		},
	}

	cases := []struct {
		name           string
		report         prgate.Report
		wantConclusion string
	}{
		{name: "deterministic_success_on_402", report: passingReport(), wantConclusion: "success"},
		{name: "deterministic_failure_on_402", report: failReport, wantConclusion: "failure"},
	}

	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			gh := &fakeGitHub{}
			runner := &fakeRunner{report: tc.report}
			agentic := &fakeAgenticRunner{}
			key := testBudgetKey()
			srv := NewServer(ServerConfig{
				WebhookSecret:     testSecret,
				GitHub:            gh,
				Entitlements:      entClient,
				Runner:            runner,
				AgenticRunner:     agentic,
				BudgetEnvelopeKey: &key,
			})
			defer srv.Shutdown(context.Background())

			body := makePRPayload(t, true, "private")
			sig := ComputeWebhookSignature(testSecret, body)
			rec := postWebhook(srv.Handler(), body, sig, "delivery-402-"+string(rune('a'+i)), "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
			}
			waitIdle(t, srv)

			if len(runner.calls) != 1 {
				t.Fatalf("deterministic runner must run on metered 402; got %d calls", len(runner.calls))
			}
			if agentic.callCount() != 0 {
				t.Fatalf("agentic runner must NOT run on metered 402; got %d calls", agentic.callCount())
			}
			finals := gh.finalCheckRuns()
			if len(finals) != 1 {
				t.Fatalf("expected 1 completed check run, got %d", len(finals))
			}
			cr := finals[0]
			if cr.Conclusion != tc.wantConclusion {
				t.Fatalf("expected deterministic conclusion %q, got %q", tc.wantConclusion, cr.Conclusion)
			}
			if !strings.Contains(cr.Output.Summary, "Metered Agentic Review:") || !strings.Contains(cr.Output.Summary, "grant_cap_reached") {
				t.Fatalf("expected scrubbed metered billing notice in summary, got:\n%s", cr.Output.Summary)
			}
			if strings.Contains(cr.Output.Summary, "$") || strings.Contains(cr.Output.Summary, BudgetEnvelopePrefix) {
				t.Fatalf("summary must not expose dollar balances or gpbe_ tokens:\n%s", cr.Output.Summary)
			}
		})
	}

	mu.Lock()
	defer mu.Unlock()
	if len(settleCalls) != 2 {
		t.Fatalf("expected unbilled 402 reservation release for both runs, got %d settle calls", len(settleCalls))
	}
	for _, sc := range settleCalls {
		if sc.Status != SettlementStatusReleased || sc.SpendNano != 0 || sc.RetainHold {
			t.Fatalf("expected unbilled 402 release settlement, got %+v", sc)
		}
	}
}

func TestPrivatePRMissingMeteredConsentDegradesToDeterministicOnly(t *testing.T) {
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusPaymentRequired)
		_, _ = w.Write([]byte(`{
			"deterministic":{"allowed":true,"tier":"team","unlimited":true},
			"metered_agentic":{"allowed":false,"consent_required":true,"code":"metered_compute_consent_required"}
		}`))
	}))
	defer relaySrv.Close()

	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}
	agentic := &fakeAgenticRunner{}
	key := testBudgetKey()
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements: &RelayEntitlementClient{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
		},
		Runner:            runner,
		AgenticRunner:     agentic,
		BudgetEnvelopeKey: &key,
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, true, "private")
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-consent-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(runner.calls) != 1 || agentic.callCount() != 0 {
		t.Fatalf("expected deterministic=1 agentic=0, got det=%d agentic=%d", len(runner.calls), agentic.callCount())
	}
	cr := gh.finalCheckRuns()[0]
	if cr.Conclusion != "success" {
		t.Fatalf("expected deterministic conclusion success, got %q", cr.Conclusion)
	}
	if !strings.Contains(cr.Output.Summary, ReasonCodeMeteredConsentRequired) {
		t.Fatalf("expected consent required notice in summary, got:\n%s", cr.Output.Summary)
	}
}

func TestPrivatePRUnpaidBasePlanHTTP402StillFailsClosedActionRequired(t *testing.T) {
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusPaymentRequired)
		_, _ = w.Write([]byte(`{"allowed":false,"error":"feature_required","tier_required":true}`))
	}))
	defer relaySrv.Close()

	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements: &RelayEntitlementClient{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
		},
		Runner: runner,
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, true, "private")
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-unpaid-402", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(runner.calls) != 0 {
		t.Fatalf("unpaid private repo must never invoke runner")
	}
	cr := gh.finalCheckRuns()[0]
	if cr.Conclusion != "action_required" {
		t.Fatalf("expected action_required for unpaid private repo, got %q", cr.Conclusion)
	}
}

func TestTwoPhaseMeteredReservationVerifyAndExactSettlement(t *testing.T) {
	key := testBudgetKey()
	fixedNow := time.UnixMilli(1_900_000_000_000)
	const reservedNano uint64 = 500_000_000 // $0.50 hold
	const actualSpendNano uint64 = 123_456_789

	envelope, err := SignBudgetEnvelope(BudgetEnvelopeClaims{
		V:                      1,
		RootTaskID:             "pr-42-delivery-2phase-1",
		RemainingDepth:         1,
		RemainingSpawns:        1,
		RemainingVerifications: 1,
		USDCeilingNano:         reservedNano,
		ExpiresAtMs:            uint64(fixedNow.Add(15 * time.Minute).UnixMilli()),
		Issuer:                 "gitpulse-relay",
	}, key)
	if err != nil {
		t.Fatalf("SignBudgetEnvelope: %v", err)
	}

	var mu sync.Mutex
	ledgerCharges := make(map[string]uint64)
	var settledReqs []SettlementRequest

	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		rawBody, _ := io.ReadAll(io.LimitReader(r.Body, 256*1024))
		if !VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, r.Header.Get(HeaderAppTimestamp), rawBody, r.Header.Get(HeaderAppSignature)) {
			t.Errorf("HMAC verification failed for %s", r.URL.Path)
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case DefaultEntitlementPath:
			var ereq EntitlementRequest
			if err := json.Unmarshal(rawBody, &ereq); err != nil {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			if !ereq.RequestMetered || ereq.DeliveryID != "delivery-2phase-1" {
				t.Errorf("unexpected entitlement request: %+v", ereq)
			}
			w.WriteHeader(http.StatusOK)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"allowed": true,
				"tier":    "team",
				"deterministic": map[string]any{
					"allowed":   true,
					"tier":      "team",
					"unlimited": true,
				},
				"metered_agentic": map[string]any{
					"allowed":          true,
					"reservation_id":   "res-999",
					"reserved_nano":    reservedNano,
					"usd_ceiling_nano": reservedNano,
					"budget_envelope":  envelope,
					"expires_at_ms":    uint64(fixedNow.Add(15 * time.Minute).UnixMilli()),
				},
			})
		case DefaultSettlementPath:
			var sreq SettlementRequest
			if err := json.Unmarshal(rawBody, &sreq); err != nil {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			keyStr := sreq.DeliveryID + ":" + sreq.HeadSHA + ":" + sreq.ReservationID
			mu.Lock()
			settledReqs = append(settledReqs, sreq)
			_, already := ledgerCharges[keyStr]
			if !already {
				ledgerCharges[keyStr] = sreq.SpendNano
			}
			charged := ledgerCharges[keyStr]
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
			_ = json.NewEncoder(w).Encode(SettlementResult{
				Settled:      true,
				Idempotent:   already,
				ChargedNano:  charged,
				ReleasedNano: reservedNano - charged,
			})
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer relaySrv.Close()

	entClient := &RelayEntitlementClient{
		BaseURL:      relaySrv.URL,
		ServiceToken: testAppSecret,
		Now:          func() time.Time { return fixedNow },
	}
	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}
	agentic := &fakeAgenticRunner{
		res: AgenticRunResult{
			// Deliberately embed raw gpbe_ token to verify unconditional scrubbing.
			SummaryMarkdown: "Reviewed 2 files cleanly. Debug token: " + envelope,
			Annotations: []CheckRunAnnotation{
				{
					Path:            "pkg/service.go",
					StartLine:       10,
					EndLine:         10,
					AnnotationLevel: "notice",
					Title:           "agentic/review " + envelope,
					Message:         "Consider narrowing scope; token=" + envelope,
				},
			},
			InputTokens:  4200,
			OutputTokens: 850,
			SpendNano:    actualSpendNano,
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret:     testSecret,
		GitHub:            gh,
		Entitlements:      entClient,
		Runner:            runner,
		AgenticRunner:     agentic,
		BudgetEnvelopeKey: &key,
		Now:               func() time.Time { return fixedNow },
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, true, "private")
	sig := ComputeWebhookSignature(testSecret, body)
	rec1 := postWebhook(srv.Handler(), body, sig, "delivery-2phase-1", "pull_request")
	if rec1.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec1.Code)
	}
	// Duplicate webhook delivery must be ignored without double-charging.
	rec2 := postWebhook(srv.Handler(), body, sig, "delivery-2phase-1", "pull_request")
	if rec2.Code != http.StatusOK || rec2.Header().Get("X-DevCouncil-Duplicate") != "true" {
		t.Fatalf("expected duplicate_ignored on replay, got %d", rec2.Code)
	}
	waitIdle(t, srv)

	if len(runner.calls) != 1 || agentic.callCount() != 1 {
		t.Fatalf("expected 1 deterministic + 1 agentic run, got det=%d agentic=%d", len(runner.calls), agentic.callCount())
	}

	// Verify settlement payload and idempotent retry.
	mu.Lock()
	if len(settledReqs) != 1 {
		mu.Unlock()
		t.Fatalf("expected 1 settlement call, got %d", len(settledReqs))
	}
	sreq := settledReqs[0]
	mu.Unlock()

	if sreq.DeliveryID != "delivery-2phase-1" || sreq.HeadSHA != testHeadSHA || sreq.ReservationID != "res-999" {
		t.Fatalf("unexpected settlement key: %+v", sreq)
	}
	if sreq.Status != SettlementStatusCompleted || sreq.SpendNano != actualSpendNano || sreq.InputTokens != 4200 || sreq.OutputTokens != 850 || sreq.RetainHold {
		t.Fatalf("unexpected settlement values: %+v", sreq)
	}

	// Explicit settlement retry with same (delivery_id, head_sha, reservation_id) must be idempotent.
	retryRes, err := entClient.SettleMeteredRun(context.Background(), sreq)
	if err != nil {
		t.Fatalf("idempotent retry failed: %v", err)
	}
	if !retryRes.Settled || !retryRes.Idempotent || retryRes.ChargedNano != actualSpendNano {
		t.Fatalf("expected idempotent settlement result, got %+v", retryRes)
	}
	mu.Lock()
	if len(ledgerCharges) != 1 {
		mu.Unlock()
		t.Fatalf("ledger double-charged on retry: %+v", ledgerCharges)
	}
	mu.Unlock()

	// Verify combined Check Run has scrubbed all gpbe_ tokens.
	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected 1 combined Check Run, got %d", len(finals))
	}
	cr := finals[0]
	if cr.Conclusion != "success" {
		t.Fatalf("expected success conclusion, got %q", cr.Conclusion)
	}
	if !strings.Contains(cr.Output.Summary, "Metered Agentic Review") {
		t.Fatalf("expected agentic review section in combined Check Run:\n%s", cr.Output.Summary)
	}
	if strings.Contains(cr.Output.Summary, BudgetEnvelopePrefix) || strings.Contains(cr.Output.Title, BudgetEnvelopePrefix) {
		t.Fatalf("gpbe_ token leaked in Check Run output:\ntitle=%s\nsummary=%s", cr.Output.Title, cr.Output.Summary)
	}
	if len(cr.Output.Annotations) != 1 {
		t.Fatalf("expected 1 agentic annotation, got %d", len(cr.Output.Annotations))
	}
	if strings.Contains(cr.Output.Annotations[0].Title, BudgetEnvelopePrefix) || strings.Contains(cr.Output.Annotations[0].Message, BudgetEnvelopePrefix) {
		t.Fatalf("gpbe_ token leaked in annotation: %+v", cr.Output.Annotations[0])
	}
}

func TestAgenticCrashPanicAndTimeoutRetainConservativeHoldAndScrubTokens(t *testing.T) {
	key := testBudgetKey()
	fixedNow := time.UnixMilli(1_900_000_000_000)
	const reservedNano uint64 = 750_000_000

	envelope, err := SignBudgetEnvelope(BudgetEnvelopeClaims{
		V:              1,
		RootTaskID:     "pr-42-crash",
		USDCeilingNano: reservedNano,
		ExpiresAtMs:    uint64(fixedNow.Add(15 * time.Minute).UnixMilli()),
		Issuer:         "gitpulse-relay",
	}, key)
	if err != nil {
		t.Fatal(err)
	}

	cases := []struct {
		name       string
		agentic    *fakeAgenticRunner
		wantStatus SettlementStatus
	}{
		{
			name:       "agentic_error_retains_hold",
			agentic:    &fakeAgenticRunner{err: errors.New("bedrock 503 with leaked " + envelope)},
			wantStatus: SettlementStatusFailed,
		},
		{
			name:       "agentic_panic_retains_hold",
			agentic:    &fakeAgenticRunner{panicV: "unexpected panic with " + envelope},
			wantStatus: SettlementStatusFailed,
		},
		{
			name:       "agentic_timeout_retains_hold",
			agentic:    &fakeAgenticRunner{err: context.DeadlineExceeded},
			wantStatus: SettlementStatusTimedOut,
		},
	}

	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var mu sync.Mutex
			var gotSettle []SettlementRequest

			relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				rawBody, _ := io.ReadAll(io.LimitReader(r.Body, 256*1024))
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case DefaultEntitlementPath:
					w.WriteHeader(http.StatusOK)
					_ = json.NewEncoder(w).Encode(map[string]any{
						"allowed": true,
						"deterministic": map[string]any{
							"allowed":   true,
							"tier":      "enterprise",
							"unlimited": true,
						},
						"metered_agentic": map[string]any{
							"allowed":          true,
							"reservation_id":   "res-hold-1",
							"reserved_nano":    reservedNano,
							"usd_ceiling_nano": reservedNano,
							"budget_envelope":  envelope,
						},
					})
				case DefaultSettlementPath:
					var sreq SettlementRequest
					_ = json.Unmarshal(rawBody, &sreq)
					mu.Lock()
					gotSettle = append(gotSettle, sreq)
					mu.Unlock()
					w.WriteHeader(http.StatusOK)
					_ = json.NewEncoder(w).Encode(SettlementResult{
						Settled:      true,
						RetainedNano: sreq.SpendNano,
					})
				default:
					w.WriteHeader(http.StatusNotFound)
				}
			}))
			defer relaySrv.Close()

			gh := &fakeGitHub{}
			runner := &fakeRunner{report: passingReport()}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Entitlements: &RelayEntitlementClient{
					BaseURL:      relaySrv.URL,
					ServiceToken: testAppSecret,
					Now:          func() time.Time { return fixedNow },
				},
				Runner:            runner,
				AgenticRunner:     tc.agentic,
				BudgetEnvelopeKey: &key,
				Now:               func() time.Time { return fixedNow },
			})
			defer srv.Shutdown(context.Background())

			body := makePRPayload(t, true, "private")
			rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-crash-"+string(rune('a'+i)), "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d", rec.Code)
			}
			waitIdle(t, srv)

			mu.Lock()
			if len(gotSettle) != 1 {
				mu.Unlock()
				t.Fatalf("expected 1 retention settlement, got %d", len(gotSettle))
			}
			sreq := gotSettle[0]
			mu.Unlock()

			if !sreq.RetainHold || sreq.SpendNano != reservedNano || sreq.Status != tc.wantStatus {
				t.Fatalf("expected conservative hold retention (status=%q, spend=%d, retain=true), got %+v", tc.wantStatus, reservedNano, sreq)
			}

			cr := gh.finalCheckRuns()[0]
			if cr.Conclusion != "success" {
				t.Fatalf("expected deterministic conclusion preserved as success, got %q", cr.Conclusion)
			}
			if strings.Contains(cr.Output.Summary, BudgetEnvelopePrefix) {
				t.Fatalf("gpbe_ token leaked in crash check run:\n%s", cr.Output.Summary)
			}
		})
	}
}

func TestInvalidOrForgedBudgetEnvelopeRefusesAgenticAndReleasesHold(t *testing.T) {
	key := testBudgetKey()
	var wrongKey [32]byte
	for i := range wrongKey {
		wrongKey[i] = 0x99
	}
	fixedNow := time.UnixMilli(1_900_000_000_000)

	forged, err := SignBudgetEnvelope(BudgetEnvelopeClaims{
		V:              1,
		RootTaskID:     "pr-42-forged",
		USDCeilingNano: 500_000_000,
		ExpiresAtMs:    uint64(fixedNow.Add(15 * time.Minute).UnixMilli()),
		Issuer:         "attacker",
	}, wrongKey)
	if err != nil {
		t.Fatal(err)
	}

	var mu sync.Mutex
	var gotSettle []SettlementRequest

	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		rawBody, _ := io.ReadAll(io.LimitReader(r.Body, 256*1024))
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case DefaultEntitlementPath:
			w.WriteHeader(http.StatusOK)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"allowed": true,
				"deterministic": map[string]any{
					"allowed":   true,
					"tier":      "pro",
					"unlimited": true,
				},
				"metered_agentic": map[string]any{
					"allowed":          true,
					"reservation_id":   "res-forged-1",
					"reserved_nano":    500_000_000,
					"usd_ceiling_nano": 500_000_000,
					"budget_envelope":  forged,
				},
			})
		case DefaultSettlementPath:
			var sreq SettlementRequest
			_ = json.Unmarshal(rawBody, &sreq)
			mu.Lock()
			gotSettle = append(gotSettle, sreq)
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"settled":true,"released_nano":500000000}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer relaySrv.Close()

	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}
	agentic := &fakeAgenticRunner{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements: &RelayEntitlementClient{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
			Now:          func() time.Time { return fixedNow },
		},
		Runner:            runner,
		AgenticRunner:     agentic,
		BudgetEnvelopeKey: &key,
		Now:               func() time.Time { return fixedNow },
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, true, "private")
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-forged-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if agentic.callCount() != 0 {
		t.Fatalf("agentic runner must NOT run with forged gpbe_ envelope")
	}
	mu.Lock()
	if len(gotSettle) != 1 || gotSettle[0].Status != SettlementStatusReleased || gotSettle[0].SpendNano != 0 || gotSettle[0].RetainHold {
		mu.Unlock()
		t.Fatalf("expected unused hold release on invalid envelope, got %+v", gotSettle)
	}
	mu.Unlock()

	cr := gh.finalCheckRuns()[0]
	if cr.Conclusion != "success" || !strings.Contains(cr.Output.Summary, "invalid_budget_envelope") {
		t.Fatalf("unexpected check run on invalid envelope: %+v", cr)
	}
	if strings.Contains(cr.Output.Summary, BudgetEnvelopePrefix) {
		t.Fatalf("forged gpbe_ token leaked in summary:\n%s", cr.Output.Summary)
	}
}

func TestOSSPRGatePackageContainsZeroBillingOrRelayImports(t *testing.T) {
	prgateDir := filepath.Join("..", "prgate")
	entries, err := os.ReadDir(prgateDir)
	if err != nil {
		t.Fatalf("read ../prgate: %v", err)
	}
	fset := token.NewFileSet()
	checked := 0
	for _, entry := range entries {
		name := entry.Name()
		if entry.IsDir() || !strings.HasSuffix(name, ".go") || strings.HasSuffix(name, "_test.go") {
			continue
		}
		fullPath := filepath.Join(prgateDir, name)
		fileAST, err := parser.ParseFile(fset, fullPath, nil, parser.ImportsOnly)
		if err != nil {
			t.Fatalf("parse %s: %v", fullPath, err)
		}
		checked++
		for _, imp := range fileAST.Imports {
			path := strings.Trim(imp.Path.Value, `"`)
			lower := strings.ToLower(path)
			for _, forbidden := range []string{"prgateapp", "billing", "entitlement", "relay", "stripe", "budget"} {
				if strings.Contains(lower, forbidden) {
					t.Fatalf("OSS package devcouncil/prgate file %s must not import %q", name, path)
				}
			}
		}
		raw, err := os.ReadFile(fullPath)
		if err != nil {
			t.Fatalf("read %s: %v", fullPath, err)
		}
		src := string(raw)
		for _, marker := range []string{"/v1/pr-gate/app-authorize", "/v1/pr-gate/app-settle", "gpbe_", "gitpulse-relay"} {
			if strings.Contains(src, marker) {
				t.Fatalf("OSS package devcouncil/prgate file %s must not contain billing/relay marker %q", name, marker)
			}
		}
	}
	if checked == 0 {
		t.Fatal("expected to inspect at least one non-test Go file in ../prgate")
	}
}
