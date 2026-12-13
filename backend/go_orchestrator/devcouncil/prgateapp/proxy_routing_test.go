package prgateapp

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestRelayEntitlementClientParsesScopedProxyTokenAndFailsClosedOnInsecureProxyURL(t *testing.T) {
	t.Run("valid scoped proxy token", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path != DefaultEntitlementPath {
				t.Fatalf("unexpected path: %s", r.URL.Path)
			}
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"allowed":                    true,
				"tier":                       "pro",
				"repos_used":                 1,
				"max_repos":                  5,
				"capabilities":               []string{"private_pr_gates", "pr_gate_agentic_reviews", "pr_gate_autofix_commits"},
				"agentic_reviews_allowed":    true,
				"autofix_commits_allowed":    true,
				"inference_proxy_url":        "https://relay.waylode.dev/v1/pr-gate/inference-proxy",
				"inference_proxy_token":      "scoped.tok.abc",
				"inference_proxy_expires_at": 1760000600,
			})
		}))
		defer srv.Close()

		client := &RelayEntitlementClient{
			BaseURL:      srv.URL,
			ServiceToken: testAppSecret,
			HTTPClient:   srv.Client(),
		}
		res, err := client.CheckPrivateRepo(context.Background(), EntitlementRequest{
			HeadSHA:              testHeadSHA,
			InstallationID:       10,
			RepositoryID:         "42",
			RepositoryName:       "acme/widget",
			RepositoryOwnerID:    1001,
			RepositoryVisibility: "private",
		})
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if !res.Allowed || !res.AgenticReviewsAllowed || !res.AutofixCommitsAllowed {
			t.Fatalf("expected agentic capabilities enabled, got %+v", res)
		}
		if res.InferenceProxyURL != "https://relay.waylode.dev/v1/pr-gate/inference-proxy" || res.InferenceProxyToken != "scoped.tok.abc" {
			t.Fatalf("unexpected proxy details: %+v", res)
		}
	})

	t.Run("non-https proxy URL fails closed for agentic mode while preserving static", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"allowed":                 true,
				"tier":                    "team",
				"unlimited":               true,
				"agentic_reviews_allowed": true,
				"inference_proxy_url":     "http://evil.example/v1/pr-gate/inference-proxy",
				"inference_proxy_token":   "scoped.tok.abc",
			})
		}))
		defer srv.Close()

		client := &RelayEntitlementClient{
			BaseURL:      srv.URL,
			ServiceToken: testAppSecret,
			HTTPClient:   srv.Client(),
		}
		res, err := client.CheckPrivateRepo(context.Background(), EntitlementRequest{
			HeadSHA: testHeadSHA,
		})
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if !res.Allowed || !res.Unlimited {
			t.Fatalf("static access should remain allowed, got %+v", res)
		}
		if res.AgenticReviewsAllowed || res.AutofixCommitsAllowed || res.InferenceProxyToken != "" || res.InferenceProxyURL != "" {
			t.Fatalf("non-HTTPS proxy URL must fail closed for agentic flags/token, got %+v", res)
		}
	})
}

func TestAllowlistedSubprocessEnvNeverLeaksAWSCredentials(t *testing.T) {
	t.Setenv("AWS_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE")
	t.Setenv("AWS_SECRET_ACCESS_KEY", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY")
	t.Setenv("AWS_SESSION_TOKEN", "FwoGZXIvYXdzEBYaD...")
	t.Setenv("AWS_PROFILE", "prod-bedrock")

	env := allowlistedSubprocessEnv("/tmp/home", "/tmp/tmp")
	for _, entry := range env {
		if strings.HasPrefix(entry, "AWS_") {
			t.Fatalf("allowlistedSubprocessEnv leaked AWS credential env var: %s", entry)
		}
	}
}

func TestServerRoutesAgenticInferenceThroughRelayProxyAndDegradesCleanlyOn402(t *testing.T) {
	var proxyCalls atomic.Int32
	proxySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer scoped-token-xyz" {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		n := proxyCalls.Add(1)
		w.Header().Set("Content-Type", "application/json")
		if n == 1 {
			_ = json.NewEncoder(w).Encode(ProxyInferenceResponse{
				RequestID:  "req-1",
				ModelID:    "anthropic.claude-3-7-sonnet",
				Mode:       "flex",
				Output:     json.RawMessage(`{"summary":"step 1 ok"}`),
				CapReached: false,
			})
			return
		}
		w.WriteHeader(http.StatusPaymentRequired)
		_ = json.NewEncoder(w).Encode(map[string]string{
			"code":    ReasonCodeAgenticCapReached,
			"message": "PR Gate agentic spend cap reached",
		})
	}))
	defer proxySrv.Close()

	gh := &fakeGitHub{}
	ent := &fakeEntitlement{
		result: EntitlementResult{
			Allowed:               true,
			Tier:                  "pro",
			AgenticReviewsAllowed: true,
			AutofixCommitsAllowed: true,
			InferenceProxyURL:     proxySrv.URL + "/v1/pr-gate/inference-proxy",
			InferenceProxyToken:   "scoped-token-xyz",
		},
	}

	var capturedRunReq RunRequest
	runner := &proxyTestRunner{
		fn: func(ctx context.Context, req RunRequest) (prgate.Report, error) {
			capturedRunReq = req
			// Step 1: Deterministic static checks complete locally.
			staticReport := prgate.Report{
				Schema:  prgate.SchemaVersion,
				Outcome: prgate.OutcomeSuccess,
				Summary: prgate.SummaryCounts{ChangedFiles: 2},
				Blast:   prgate.BlastQualification{Available: true, Complete: true, ChangedFilesCount: 2},
			}
			// Step 2: Agentic review call 1 via relay proxy succeeds.
			if _, err := InvokeRelayInferenceProxy(ctx, proxySrv.Client(), req.InferenceProxyURL, req.InferenceProxyToken, ProxyInferenceRequest{
				Capability:     "pr_gate_agentic_reviews",
				Mode:           "flex",
				ModelID:        "anthropic.claude-3-7-sonnet",
				EgressRedacted: true,
				Payload:        json.RawMessage(`{"diff":"redacted"}`),
			}); err != nil {
				return staticReport, err
			}
			// Step 3: Auto-fix call 2 hits HTTP 402 (pr_gate_agentic_cap_reached).
			_, err := InvokeRelayInferenceProxy(ctx, proxySrv.Client(), req.InferenceProxyURL, req.InferenceProxyToken, ProxyInferenceRequest{
				Capability:     "pr_gate_autofix_commits",
				Mode:           "batch",
				ModelID:        "anthropic.claude-3-7-sonnet",
				EgressRedacted: true,
				Payload:        json.RawMessage(`{"fix":"redacted"}`),
			})
			var capErr *AgenticCapReachedError
			if !errors.As(err, &capErr) {
				t.Fatalf("expected *AgenticCapReachedError on HTTP 402, got %v", err)
			}
			// Stop agentic execution immediately and return preserved static report + capErr.
			return staticReport, err
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		Runner:        runner,
		WorkerCount:   1,
	})
	defer srv.Shutdown(context.Background())

	payload := makePRPayload(t, true, "private")
	rec := postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), "deliv-agentic-402", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d: %s", rec.Code, rec.Body.String())
	}

	waitIdle(t, srv)
	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected 1 final check run, got %d", len(finals))
	}
	if !capturedRunReq.AgenticReviewsAllowed || !capturedRunReq.AutofixCommitsAllowed || capturedRunReq.InferenceProxyToken != "scoped-token-xyz" {
		t.Fatalf("runner did not receive relay proxy token and capability flags: %+v", capturedRunReq)
	}
	if proxyCalls.Load() != 2 {
		t.Fatalf("expected exactly 2 proxied calls before halting, got %d", proxyCalls.Load())
	}
	final := finals[0]
	if final.Conclusion != "action_required" {
		t.Fatalf("expected action_required conclusion when static passed and agentic hit 402, got %q", final.Conclusion)
	}
	if !strings.Contains(final.Output.Summary, ReasonCodeAgenticCapReached) {
		t.Fatalf("expected summary to include %s, got:\n%s", ReasonCodeAgenticCapReached, final.Output.Summary)
	}
}

type proxyTestRunner struct {
	fn func(ctx context.Context, req RunRequest) (prgate.Report, error)
}

func (r *proxyTestRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	return r.fn(ctx, req)
}
