package prgateapp

import (
	"context"
	"encoding/json"
	"errors"
	"go/ast"
	"go/parser"
	"go/token"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestPreFlightEstimateFlexAndBatchPricing(t *testing.T) {
	report := prgate.Report{
		Schema:  prgate.SchemaVersion,
		Outcome: prgate.OutcomeSuccess,
		Summary: prgate.SummaryCounts{ChangedFiles: 4},
		Blast: prgate.BlastQualification{
			Available:         true,
			Complete:          true,
			ChangedFilesCount: 4,
			SeedsCount:        5,
			ImpactedCount:     10,
			AffectedTests:     []string{"a_test.go", "b_test.go"},
		},
	}

	flexEst, err := EstimatePromptCost(report, PreFlightOptions{
		Model:           DefaultAgenticModel,
		ServiceTier:     ServiceTierFlex,
		MaxOutputTokens: 2048,
	})
	if err != nil {
		t.Fatalf("EstimatePromptCost(flex): %v", err)
	}
	batchEst, err := EstimatePromptCost(report, PreFlightOptions{
		Model:           DefaultAgenticModel,
		ServiceTier:     ServiceTierBatch,
		MaxOutputTokens: 2048,
	})
	if err != nil {
		t.Fatalf("EstimatePromptCost(batch): %v", err)
	}
	if flexEst.TotalEstimatedNanoUSD <= batchEst.TotalEstimatedNanoUSD {
		t.Fatalf("expected flex (%d) > batch (%d)", flexEst.TotalEstimatedNanoUSD, batchEst.TotalEstimatedNanoUSD)
	}

	// Verify exact ReserveForTier arithmetic matches Manvi/manvi/llm/budget/prices.go:
	// Claude Sonnet 4.5 flex: CacheWrite=2813, Output=11250
	// Claude Sonnet 4.5 batch: CacheWrite=1875, Output=7500
	wantFlex := int64(flexEst.EstimatedPromptTokens)*2813 + int64(2048)*11250
	if flexEst.PerTurnNanoUSD != wantFlex {
		t.Fatalf("flex PerTurnNanoUSD = %d, want %d", flexEst.PerTurnNanoUSD, wantFlex)
	}
	wantBatch := int64(batchEst.EstimatedPromptTokens)*1875 + int64(2048)*7500
	if batchEst.PerTurnNanoUSD != wantBatch {
		t.Fatalf("batch PerTurnNanoUSD = %d, want %d", batchEst.PerTurnNanoUSD, wantBatch)
	}

	// Unknown model fails closed.
	if _, err := EstimatePromptCost(report, PreFlightOptions{Model: "unknown.model-v1"}); err == nil {
		t.Fatal("expected error for unknown model")
	}
}

func TestPreFlightRejectsOversizedPromptBeforeBedrockInvocation(t *testing.T) {
	var turnCalls atomic.Int32
	brokerSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(io.LimitReader(r.Body, 256*1024))
		if !VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, r.Header.Get(HeaderAppTimestamp), body, r.Header.Get(HeaderAppSignature)) {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		if r.URL.Path == DefaultBrokerSessionPath {
			if r.Header.Get(HeaderMeteredComputeConsent) != "2026-11-23-v1" {
				w.WriteHeader(http.StatusForbidden)
				_, _ = w.Write([]byte(`{"type":"error","error":{"type":"metered_compute_consent_required","message":"consent required"}}`))
				return
			}
			w.Header().Set("Content-Type", "application/json")
			// Tiny remaining balance: 1,000 nano-USD (far below any real prompt estimate).
			_, _ = w.Write([]byte(`{"session_id":"s1","session_token":"wbs_secret_session_token_value","expires_at_unix":1800000000,"remaining_nano_usd":1000,"cap_nano_usd":20000000000}`))
			return
		}
		turnCalls.Add(1)
		w.WriteHeader(http.StatusOK)
	}))
	defer brokerSrv.Close()

	reviewer := &MeteredAgenticReviewer{
		Broker: &HTTPBrokerClient{
			BaseURL:      brokerSrv.URL,
			ServiceToken: testAppSecret,
			HTTPClient:   brokerSrv.Client(),
			Now:          func() time.Time { return time.Unix(1700000000, 0) },
		},
		ConsentVersion: "2026-11-23-v1",
		Model:          DefaultAgenticModel,
		ServiceTier:    ServiceTierFlex,
		MaxOutput:      4096,
	}

	_, err := reviewer.Review(context.Background(), AgenticReviewRequest{
		Owner:            "acme",
		Repo:             "widget",
		RepositoryID:     "42",
		AccountID:        "gh-owner-1001",
		HeadSHA:          testHeadSHA,
		PullNumber:       42,
		Report:           passingReport(),
		ExtraPromptBytes: 100_000,
		PromptContent:    "SENSITIVE_PROMPT_SHOULD_NEVER_LEAK",
	})
	var pfErr *PreFlightBudgetError
	if !errors.As(err, &pfErr) {
		t.Fatalf("expected *PreFlightBudgetError, got %v", err)
	}
	if turnCalls.Load() != 0 {
		t.Fatalf("Bedrock /v1/messages was called %d times, want 0 on pre-flight rejection", turnCalls.Load())
	}
}

func TestTwoStageExecutionPreservesDeterministicCheckOn402And503AndDegraded(t *testing.T) {
	cases := []struct {
		name           string
		report         prgate.Report
		wantConclusion string
		brokerStatus   int
		brokerErrType  string
		wantNoticeSub  string
	}{
		{
			name:           "DeterministicSuccess_MidRun402",
			report:         passingReport(),
			wantConclusion: "success",
			brokerStatus:   http.StatusPaymentRequired,
			brokerErrType:  "credit_exhausted",
			wantNoticeSub:  "Credit Cap Reached",
		},
		{
			name: "DeterministicFailure_MidRun402",
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Outcome: prgate.OutcomeFailure,
				Mode:    "enforce",
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
				Summary: prgate.SummaryCounts{ChangedFiles: 1, BlockingFindings: 1},
				Blast:   prgate.BlastQualification{Available: true, Complete: true},
			},
			wantConclusion: "failure",
			brokerStatus:   http.StatusPaymentRequired,
			brokerErrType:  "credit_exhausted",
			wantNoticeSub:  "Credit Cap Reached",
		},
		{
			name:           "DeterministicSuccess_LedgerOutage503",
			report:         passingReport(),
			wantConclusion: "success",
			brokerStatus:   http.StatusServiceUnavailable,
			brokerErrType:  "ledger_unavailable",
			wantNoticeSub:  "Service Unavailable",
		},
		{
			name: "DegradedDeterministic_NeverNeutralOrSuccess_EvenWhenBrokerSucceeds",
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Outcome: prgate.OutcomeSuccess, // even if outcome says success, Degraded MUST force failure!
				Mode:    "enforce",
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
				Summary: prgate.SummaryCounts{ChangedFiles: 1, Degraded: 1},
				Degraded: []prgate.DegradedItem{
					{Code: "devmap_unavailable", Message: "devmap index incomplete"},
				},
			},
			wantConclusion: "failure",
			brokerStatus:   http.StatusOK,
			wantNoticeSub:  "Metered agentic review completed",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var turnHits atomic.Int32
			const secretSessionToken = "wbs_super_secret_broker_token_999"
			brokerSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path == DefaultBrokerSessionPath {
					w.Header().Set("Content-Type", "application/json")
					_ = json.NewEncoder(w).Encode(BrokerSession{
						SessionID:        "sess-1",
						SessionToken:     secretSessionToken,
						ExpiresAtUnix:    time.Now().Add(5 * time.Minute).Unix(),
						RemainingNanoUSD: 20_000_000_000,
						CapNanoUSD:       20_000_000_000,
						ConsentVersion:   "2026-11-23-v1",
					})
					return
				}
				turnHits.Add(1)
				w.Header().Set("Content-Type", "application/json")
				if tc.brokerStatus != http.StatusOK {
					w.WriteHeader(tc.brokerStatus)
					_, _ = w.Write([]byte(`{"type":"error","error":{"type":"` + tc.brokerErrType + `","message":"refused"}}`))
					return
				}
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte(`{"service_tier":"flex","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":50,"output_tokens":10}}`))
			}))
			defer brokerSrv.Close()

			gh := &fakeGitHub{}
			ent := &fakeEntitlement{result: EntitlementResult{Allowed: true, Tier: "pro", Unlimited: true}}
			runner := &fakeRunner{report: tc.report}
			reviewer := &MeteredAgenticReviewer{
				Broker: &HTTPBrokerClient{
					BaseURL:      brokerSrv.URL,
					ServiceToken: testAppSecret,
					HTTPClient:   brokerSrv.Client(),
				},
				ConsentVersion: "2026-11-23-v1",
				Model:          DefaultAgenticModel,
				ServiceTier:    ServiceTierFlex,
				MaxTurns:       3, // Even with MaxTurns=3, 402/503 MUST halt on turn 1 with zero retries!
			}

			srv := NewServer(ServerConfig{
				WebhookSecret:   testSecret,
				GitHub:          gh,
				Entitlements:    ent,
				Runner:          runner,
				AgenticReviewer: reviewer,
			})
			defer srv.Shutdown(context.Background())

			body := makePRPayload(t, true, "private")
			rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "deliv-"+tc.name, "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("webhook status = %d, want 202", rec.Code)
			}
			waitIdle(t, srv)

			finals := gh.finalCheckRuns()
			if len(finals) != 1 {
				t.Fatalf("final check runs = %d, want 1", len(finals))
			}
			final := finals[0]
			if final.Conclusion != tc.wantConclusion {
				t.Fatalf("conclusion = %q, want %q", final.Conclusion, tc.wantConclusion)
			}
			if !strings.Contains(final.Output.Summary, tc.wantNoticeSub) {
				t.Fatalf("summary missing %q:\n%s", tc.wantNoticeSub, final.Output.Summary)
			}
			if strings.Contains(final.Output.Summary, secretSessionToken) {
				t.Fatalf("broker session token leaked into Check Run summary!")
			}
			if tc.brokerStatus != http.StatusOK && turnHits.Load() != 1 {
				t.Fatalf("turn hits on HTTP %d = %d, want 1 (zero retries)", tc.brokerStatus, turnHits.Load())
			}
		})
	}
}

func TestRejectionUnbilledMatchesLabsAdapterContract(t *testing.T) {
	for _, s := range []int{400, 401, 402, 403, 404, 413, 429, 503} {
		if !RejectionUnbilled(s) {
			t.Fatalf("RejectionUnbilled(%d) = false, want true", s)
		}
	}
	for _, s := range []int{200, 500, 502, 504} {
		if RejectionUnbilled(s) {
			t.Fatalf("RejectionUnbilled(%d) = true, want false", s)
		}
	}
}

// TestOSSPRGateHasZeroBillingOrProxyLogic enforces the guardrail that
// `devcouncil/prgate` OSS CLI remains 100% independent of billing, proxy, or
// credit accounting logic.
func TestOSSPRGateHasZeroBillingOrProxyLogic(t *testing.T) {
	prgateDir := filepath.Join("..", "prgate")
	entries, err := os.ReadDir(prgateDir)
	if err != nil {
		t.Fatalf("read prgate dir: %v", err)
	}
	forbiddenTokens := []string{
		"prgateapp",
		"waylode-bedrock-proxy",
		"CreditExhausted",
		"LedgerUnavailable",
		"MeteredComputeConsent",
		"BrokerClient",
		"NanoUSD",
		"gitpulse-relay",
	}
	fset := token.NewFileSet()
	checkedFiles := 0
	for _, entry := range entries {
		if entry.IsDir() || !strings.HasSuffix(entry.Name(), ".go") || strings.HasSuffix(entry.Name(), "_test.go") {
			continue
		}
		path := filepath.Join(prgateDir, entry.Name())
		raw, err := os.ReadFile(path)
		if err != nil {
			t.Fatalf("read %s: %v", path, err)
		}
		file, err := parser.ParseFile(fset, path, raw, parser.ImportsOnly)
		if err != nil {
			t.Fatalf("parse %s: %v", path, err)
		}
		for _, imp := range file.Imports {
			if strings.Contains(imp.Path.Value, "prgateapp") || strings.Contains(imp.Path.Value, "billing") || strings.Contains(imp.Path.Value, "broker") {
				t.Fatalf("OSS prgate file %s imports forbidden package %s", entry.Name(), imp.Path.Value)
			}
		}
		// Verify AST identifiers and string literals contain no billing/proxy coupling.
		fullFile, err := parser.ParseFile(fset, path, raw, 0)
		if err != nil {
			t.Fatalf("parse full %s: %v", path, err)
		}
		ast.Inspect(fullFile, func(n ast.Node) bool {
			switch x := n.(type) {
			case *ast.Ident:
				for _, bad := range forbiddenTokens {
					if strings.Contains(x.Name, bad) {
						t.Errorf("OSS prgate file %s contains forbidden identifier %q", entry.Name(), x.Name)
					}
				}
			case *ast.BasicLit:
				for _, bad := range forbiddenTokens {
					if strings.Contains(x.Value, bad) {
						t.Errorf("OSS prgate file %s contains forbidden literal %s", entry.Name(), x.Value)
					}
				}
			}
			return true
		})
		checkedFiles++
	}
	if checkedFiles == 0 {
		t.Fatal("expected to inspect at least one Go file in devcouncil/prgate")
	}
}
