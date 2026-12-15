package prgateapp

import (
	"bufio"
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prslice"
)

const testHeadSHA2 = "3333333333333333333333333333333333333333"

func makeSignedPRReviewResult(t *testing.T, keyID string, priv ed25519.PrivateKey, baseSHA, headSHA, recommendation string, comments []PRInlineComment, summary string) PRReviewResult {
	t.Helper()
	pub := priv.Public().(ed25519.PublicKey)

	critSum := sha256.Sum256([]byte("pr-review:" + baseSHA + ".." + headSHA))
	subjSum := sha256.Sum256([]byte(headSHA))
	rubricSum := sha256.Sum256([]byte("default-rubric"))

	rec := dc.ReviewRecord{
		Schema:                dc.ReviewRecordSchema,
		TaskID:                "pr-42",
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
			Detail: "Each reviewer executed in a fresh single-turn read-only context.",
		},
		Reviewers: []dc.ReviewerRun{
			{ID: "security-auditor-1", Persona: "security-auditor", Model: "amazon.nova-pro-v1:0", Status: dc.ReviewerCompleted},
			{ID: "correctness-reviewer-1", Persona: "correctness-reviewer", Model: "amazon.nova-pro-v1:0", Status: dc.ReviewerCompleted},
		},
		Findings: []dc.ReviewFinding{
			{ID: "f-1", Severity: dc.SeverityMajor, Summary: "Check nil pointer", Location: "pkg/app.go:12", Resolution: dc.ResolutionOpen},
		},
	}
	if err := rec.Sign(keyID, priv); err != nil {
		t.Fatalf("sign review record: %v", err)
	}

	gate := prgate.Report{
		Schema:       prgate.SchemaVersion,
		Mode:         "enforce",
		BaseSHA:      baseSHA,
		MergeBaseSHA: baseSHA,
		HeadSHA:      headSHA,
		Outcome:      prgate.OutcomeSuccess,
	}
	digest, err := prGateReportDigest(gate)
	if err != nil {
		t.Fatalf("prGateReportDigest: %v", err)
	}

	verdict := PRReviewVerdict{
		Recommendation: recommendation,
		DecidedBy:      []string{"reviewers"},
	}
	att := PRReviewAttestation{
		Schema:             PRReviewAttestationSchema,
		RecordSignature:    rec.Signature,
		Repository:         "acme/widget",
		PullNumber:         42,
		BaseSHA:            baseSHA,
		MergeBaseSHA:       baseSHA,
		HeadSHA:            headSHA,
		PRGateSHA256:       digest,
		PRGateOutcome:      gate.Outcome,
		Verdict:            verdict,
		FilesOmitted:       nil,
		UnanchoredFindings: nil,
		FindingsOverCap:    0,
		ReviewersAtCap:     0,
		IncrementalFromSHA: "",
		FilesSkipped:       []string{},
		KeyID:              keyID,
	}
	msg, err := attestationSigningBytes(att)
	if err != nil {
		t.Fatalf("attestationSigningBytes: %v", err)
	}
	att.Signature = base64.StdEncoding.EncodeToString(ed25519.Sign(priv, msg))

	return PRReviewResult{
		OK:               true,
		ReviewRecord:     rec,
		SigningPublicKey: base64.StdEncoding.EncodeToString(pub),
		Comments:         comments,
		Summary:          summary,
		ReviewedHeadSHA:  headSHA,
		FilesReviewed:    []string{"pkg/app.go"},
		PRGate:           &gate,
		Verdict:          &verdict,
		Attestation:      &att,
		Budget: PRReviewBudgetSummary{
			CeilingNanoUSD: 500_000_000,
			SettledNanoUSD: 12_000_000,
			SettledCalls:   2,
			InferenceTier:  "flex",
		},
	}
}

type fakeAgenticReviewer struct {
	mu     sync.Mutex
	calls  []PRReviewParams
	result func(PRReviewParams) (PRReviewResult, error)
}

func (f *fakeAgenticReviewer) ReviewPR(_ context.Context, params PRReviewParams) (PRReviewResult, error) {
	f.mu.Lock()
	f.calls = append(f.calls, params)
	fn := f.result
	f.mu.Unlock()
	return fn(params)
}

func (f *fakeAgenticReviewer) recordedCalls() []PRReviewParams {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]PRReviewParams, len(f.calls))
	copy(out, f.calls)
	return out
}

func TestHTTPGitHubClientPullRequestReviewsAndScopeRestriction(t *testing.T) {
	rsaKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}

	var (
		gotPerms      map[string]string
		gotReviewBody PullRequestReviewRequest
		mergeCalled   bool
	)
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.Contains(r.URL.Path, "/merge") {
			mergeCalled = true
			http.Error(w, "merge must never be called", http.StatusForbidden)
			return
		}
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/77/access_tokens":
			var req struct {
				Permissions map[string]string `json:"permissions"`
			}
			_ = json.NewDecoder(r.Body).Decode(&req)
			gotPerms = req.Permissions
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(map[string]string{"token": "ghs_flex_test"})

		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/pulls/42/reviews":
			_ = json.NewDecoder(r.Body).Decode(&gotReviewBody)
			w.WriteHeader(http.StatusOK)
			_ = json.NewEncoder(w).Encode(PullRequestReviewResponse{
				ID:       9001,
				State:    gotReviewBody.Event,
				CommitID: gotReviewBody.CommitID,
			})

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls/42/reviews":
			_ = json.NewEncoder(w).Encode([]PullRequestReview{
				{ID: 1, Body: "human comment"},
				{ID: 2, Body: "summary\n\n" + FormatReviewMetaMarker(testHeadSHA)},
			})

		default:
			http.NotFound(w, r)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "42",
		PrivateKey: rsaKey,
		APIBase:    ghSrv.URL,
	}

	tok, err := client.CreateInstallationToken(context.Background(), 77, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if len(gotPerms) != 3 || gotPerms["contents"] != "read" || gotPerms["checks"] != "write" || gotPerms["pull_requests"] != "write" {
		t.Fatalf("unexpected token permissions: %+v", gotPerms)
	}

	// APPROVE must be rejected fail-closed before hitting GitHub.
	if _, err := client.CreatePullRequestReview(context.Background(), tok, "acme", "widget", 42, PullRequestReviewRequest{
		CommitID: testHeadSHA,
		Body:     "looks good",
		Event:    "APPROVE",
	}); err == nil {
		t.Fatalf("expected APPROVE review event to be rejected fail-closed")
	}

	// COMMENT and REQUEST_CHANGES are permitted.
	resp, err := client.CreatePullRequestReview(context.Background(), tok, "acme", "widget", 42, PullRequestReviewRequest{
		CommitID: testHeadSHA,
		Body:     "review summary",
		Event:    ReviewEventRequestChanges,
		Comments: []PullRequestReviewComment{
			{Path: "pkg/app.go", Line: 12, Side: "RIGHT", Body: "fix nil check"},
		},
	})
	if err != nil {
		t.Fatalf("CreatePullRequestReview: %v", err)
	}
	if resp.ID != 9001 || gotReviewBody.Event != ReviewEventRequestChanges || len(gotReviewBody.Comments) != 1 {
		t.Fatalf("unexpected review response/body: resp=%+v body=%+v", resp, gotReviewBody)
	}

	revs, err := client.ListPullRequestReviews(context.Background(), tok, "acme", "widget", 42, 50)
	if err != nil {
		t.Fatalf("ListPullRequestReviews: %v", err)
	}
	gotSHA := ExtractLastReviewedSHA(revs, testBaseSHA, testHeadSHA2)
	if gotSHA != testHeadSHA {
		t.Fatalf("ExtractLastReviewedSHA = %q, want %q", gotSHA, testHeadSHA)
	}
	if mergeCalled {
		t.Fatalf("merge endpoint was unexpectedly called")
	}
}

func TestRelayEntitlementClientAuthorizeAgenticReview(t *testing.T) {
	var (
		gotSig       string
		gotTS        string
		gotPath      string
		gotBody      []byte
		responseBody map[string]any
		statusCode   = http.StatusOK
	)
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		gotSig = r.Header.Get(HeaderAppSignature)
		gotTS = r.Header.Get(HeaderAppTimestamp)
		var buf bytes.Buffer
		_, _ = buf.ReadFrom(r.Body)
		gotBody = buf.Bytes()
		w.WriteHeader(statusCode)
		_ = json.NewEncoder(w).Encode(responseBody)
	}))
	defer relaySrv.Close()

	client := &RelayEntitlementClient{
		BaseURL:      relaySrv.URL,
		ServiceToken: testAppSecret,
		Now:          func() time.Time { return time.Unix(1_700_000_000, 0) },
	}

	req := AgenticReviewEntitlementRequest{
		HeadSHA:              testHeadSHA,
		BaseSHA:              testBaseSHA,
		PullNumber:           42,
		InstallationID:       77,
		RepositoryID:         "1001",
		RepositoryName:       "acme/widget",
		RepositoryOwnerID:    99,
		RepositoryVisibility: "private",
	}

	// Allowed with positive BudgetEnvelope succeeds and carries valid HMAC signature.
	responseBody = map[string]any{
		"allowed": true,
		"tier":    "labs_geek_squad",
		"budget_envelope": map[string]any{
			"max_spend_nano_usd": 250_000_000,
			"run_id":             "run-123",
			"envelope_token":     "env-tok-abc",
		},
	}
	res, err := client.AuthorizeAgenticReview(context.Background(), req)
	if err != nil {
		t.Fatalf("AuthorizeAgenticReview: %v", err)
	}
	if !res.Allowed || res.BudgetEnvelope == nil || res.BudgetEnvelope.MaxSpendNanoUSD != 250_000_000 {
		t.Fatalf("unexpected authorized result: %+v", res)
	}
	if gotPath != DefaultAgenticReviewEntitlementPath {
		t.Fatalf("path = %q, want %q", gotPath, DefaultAgenticReviewEntitlementPath)
	}
	if !VerifyAppServiceSignature(testAppSecret, http.MethodPost, gotPath, gotTS, gotBody, gotSig) {
		t.Fatalf("relay HMAC signature did not verify")
	}

	// Allowed=true with zero/missing BudgetEnvelope fails closed.
	responseBody = map[string]any{
		"allowed": true,
		"tier":    "labs_geek",
		"budget_envelope": map[string]any{
			"max_spend_nano_usd": 0,
		},
	}
	res, err = client.AuthorizeAgenticReview(context.Background(), req)
	if err != nil {
		t.Fatalf("AuthorizeAgenticReview zero budget: %v", err)
	}
	if res.Allowed || res.ReasonCode != "missing_budget_envelope" {
		t.Fatalf("expected fail-closed missing_budget_envelope, got %+v", res)
	}
}

func TestFlexReviewEndToEndIncrementalAndGuardrails(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}
	const pinnedKeyID = "prod-pr-review-1"

	t.Run("opened then synchronize passes last_reviewed_sha and posts anchored inline comments", func(t *testing.T) {
		gh := &fakeGitHub{}
		ent := &fakeEntitlement{
			result: EntitlementResult{Allowed: true, Tier: "labs_geek_squad"},
			agenticResult: AgenticReviewEntitlementResult{
				Allowed: true,
				Tier:    "labs_geek_squad",
				BudgetEnvelope: &PRReviewBudgetEnvelope{
					MaxSpendNanoUSD: 500_000_000,
					RunID:           "run-1",
				},
			},
		}
		runner := &fakeRunner{
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Mode:    "enforce",
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
				Outcome: prgate.OutcomeSuccess,
			},
		}
		reviewer := &fakeAgenticReviewer{
			result: func(p PRReviewParams) (PRReviewResult, error) {
				return makeSignedPRReviewResult(t, pinnedKeyID, priv, p.BaseSHA, p.HeadSHA, "changes_required", []PRInlineComment{
					{Path: "pkg/app.go", Line: 12, Side: "RIGHT", Severity: "major", Persona: "security-auditor", Body: "**[security-auditor · major]** Validate input"},
					{Path: "pkg/app.go", Line: 28, Side: "RIGHT", Severity: "nit", Persona: "correctness-reviewer", Body: "**[correctness-reviewer · nit]** Check error return"},
				}, "Completed 2/2 independent reviewer personas."), nil
			},
		}

		srv := NewServer(ServerConfig{
			WebhookSecret:          testSecret,
			GitHub:                 gh,
			Entitlements:           ent,
			Runner:                 runner,
			Reviewer:               reviewer,
			ReviewSigningPublicKey: pub,
			ReviewSigningKeyID:     pinnedKeyID,
		})
		defer srv.Shutdown(context.Background())

		// Push 1: opened
		payload1 := signedPRWebhook(t, "opened", testBaseSHA, testHeadSHA, 42, true)
		rec1 := postFlexWebhook(srv, "delivery-flex-1", "pull_request", payload1)
		if rec1.Code != http.StatusAccepted {
			t.Fatalf("push 1 status = %d, want 202", rec1.Code)
		}
		if err := srv.WaitIdle(context.Background()); err != nil {
			t.Fatalf("WaitIdle 1: %v", err)
		}

		checks := gh.allCompletedCheckRuns()
		for _, name := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
			if _, ok := checks[name]; !ok {
				t.Fatalf("missing deterministic check run %q", name)
			}
		}
		reviews := gh.postedReviews()
		if len(reviews) != 1 {
			t.Fatalf("expected 1 PR review after push 1, got %d", len(reviews))
		}
		if reviews[0].Event != ReviewEventRequestChanges {
			t.Fatalf("review event = %q, want %q", reviews[0].Event, ReviewEventRequestChanges)
		}
		if len(reviews[0].Comments) != 2 {
			t.Fatalf("expected 2 inline comments, got %d", len(reviews[0].Comments))
		}
		if sha, ok := ParseReviewMetaMarker(reviews[0].Body); !ok || sha != testHeadSHA {
			t.Fatalf("review body missing metadata marker for %s: %q", testHeadSHA, reviews[0].Body)
		}

		// Push 2: synchronize with new head SHA -> must extract last_reviewed_sha!
		payload2 := signedPRWebhook(t, "synchronize", testBaseSHA, testHeadSHA2, 42, true)
		rec2 := postFlexWebhook(srv, "delivery-flex-2", "pull_request", payload2)
		if rec2.Code != http.StatusAccepted {
			t.Fatalf("push 2 status = %d, want 202", rec2.Code)
		}
		if err := srv.WaitIdle(context.Background()); err != nil {
			t.Fatalf("WaitIdle 2: %v", err)
		}

		calls := reviewer.recordedCalls()
		if len(calls) != 2 {
			t.Fatalf("expected 2 reviewer calls, got %d", len(calls))
		}
		if calls[0].LastReviewedSHA != "" {
			t.Fatalf("push 1 LastReviewedSHA = %q, want empty", calls[0].LastReviewedSHA)
		}
		if calls[1].LastReviewedSHA != testHeadSHA {
			t.Fatalf("push 2 LastReviewedSHA = %q, want %q", calls[1].LastReviewedSHA, testHeadSHA)
		}
	})

	t.Run("without positive BudgetEnvelope skips work.review.pr and still publishes 3 deterministic check runs", func(t *testing.T) {
		gh := &fakeGitHub{}
		ent := &fakeEntitlement{
			result: EntitlementResult{Allowed: true, Tier: "base"},
			agenticResult: AgenticReviewEntitlementResult{
				Allowed:        false,
				ReasonCode:     "credits_exhausted",
				BudgetEnvelope: nil,
			},
		}
		runner := &fakeRunner{
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Mode:    "enforce",
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
				Outcome: prgate.OutcomeSuccess,
			},
		}
		reviewer := &fakeAgenticReviewer{
			result: func(p PRReviewParams) (PRReviewResult, error) {
				t.Fatalf("work.review.pr must not be called without a positive BudgetEnvelope")
				return PRReviewResult{}, nil
			},
		}
		srv := NewServer(ServerConfig{
			WebhookSecret:          testSecret,
			GitHub:                 gh,
			Entitlements:           ent,
			Runner:                 runner,
			Reviewer:               reviewer,
			ReviewSigningPublicKey: pub,
			ReviewSigningKeyID:     pinnedKeyID,
		})
		defer srv.Shutdown(context.Background())

		payload := signedPRWebhook(t, "opened", testBaseSHA, testHeadSHA, 42, true)
		rec := postFlexWebhook(srv, "delivery-no-budget", "pull_request", payload)
		if rec.Code != http.StatusAccepted {
			t.Fatalf("status = %d, want 202", rec.Code)
		}
		if err := srv.WaitIdle(context.Background()); err != nil {
			t.Fatalf("WaitIdle: %v", err)
		}

		checks := gh.allCompletedCheckRuns()
		for _, name := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
			if _, ok := checks[name]; !ok {
				t.Fatalf("missing deterministic check run %q", name)
			}
		}
		if len(reviewer.recordedCalls()) != 0 {
			t.Fatalf("expected 0 reviewer calls without positive BudgetEnvelope")
		}
		if len(gh.postedReviews()) != 0 {
			t.Fatalf("expected 0 posted reviews without positive BudgetEnvelope")
		}
	})

	t.Run("tampered Verdict, tampered PRGate, or ephemeral signing key posts zero comments", func(t *testing.T) {
		cases := []struct {
			name   string
			tamper func(*PRReviewResult)
			keyID  string
		}{
			{
				name:  "tampered Verdict",
				keyID: pinnedKeyID,
				tamper: func(r *PRReviewResult) {
					r.Verdict.Recommendation = "no_concerns_found"
				},
			},
			{
				name:  "tampered PRGate",
				keyID: pinnedKeyID,
				tamper: func(r *PRReviewResult) {
					r.PRGate.Outcome = prgate.OutcomeError
				},
			},
			{
				name:   "ephemeral signing key",
				keyID:  EphemeralSigningKeyID,
				tamper: func(r *PRReviewResult) {},
			},
		}

		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				gh := &fakeGitHub{}
				ent := &fakeEntitlement{
					result: EntitlementResult{Allowed: true},
					agenticResult: AgenticReviewEntitlementResult{
						Allowed:        true,
						BudgetEnvelope: &PRReviewBudgetEnvelope{MaxSpendNanoUSD: 100_000_000},
					},
				}
				runner := &fakeRunner{
					report: prgate.Report{Schema: prgate.SchemaVersion, Mode: "enforce", BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, Outcome: prgate.OutcomeSuccess},
				}
				reviewer := &fakeAgenticReviewer{
					result: func(p PRReviewParams) (PRReviewResult, error) {
						res := makeSignedPRReviewResult(t, tc.keyID, priv, p.BaseSHA, p.HeadSHA, "changes_required", []PRInlineComment{
							{Path: "pkg/app.go", Line: 10, Body: "finding"},
						}, "summary")
						tc.tamper(&res)
						return res, nil
					},
				}
				srv := NewServer(ServerConfig{
					WebhookSecret:          testSecret,
					GitHub:                 gh,
					Entitlements:           ent,
					Runner:                 runner,
					Reviewer:               reviewer,
					ReviewSigningPublicKey: pub,
				})
				defer srv.Shutdown(context.Background())

				payload := signedPRWebhook(t, "opened", testBaseSHA, testHeadSHA, 42, false)
				rec := postFlexWebhook(srv, "delivery-tamper-"+tc.name, "pull_request", payload)
				if rec.Code != http.StatusAccepted {
					t.Fatalf("status = %d, want 202", rec.Code)
				}
				if err := srv.WaitIdle(context.Background()); err != nil {
					t.Fatalf("WaitIdle: %v", err)
				}
				if len(gh.postedReviews()) != 0 {
					t.Fatalf("%s: expected 0 posted reviews on tampered/ephemeral payload, got %d", tc.name, len(gh.postedReviews()))
				}
			})
		}
	})

	t.Run("scrubber failure fails closed and posts zero reviews", func(t *testing.T) {
		gh := &fakeGitHub{}
		ent := &fakeEntitlement{
			result: EntitlementResult{Allowed: true},
			agenticResult: AgenticReviewEntitlementResult{
				Allowed:        true,
				BudgetEnvelope: &PRReviewBudgetEnvelope{MaxSpendNanoUSD: 100_000_000},
			},
		}
		runner := &fakeRunner{
			report: prgate.Report{Schema: prgate.SchemaVersion, Mode: "enforce", BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, Outcome: prgate.OutcomeSuccess},
		}
		reviewer := &fakeAgenticReviewer{
			result: func(p PRReviewParams) (PRReviewResult, error) {
				return makeSignedPRReviewResult(t, pinnedKeyID, priv, p.BaseSHA, p.HeadSHA, "needs_review", []PRInlineComment{
					{Path: "pkg/app.go", Line: 10, Body: "secret ghp_123456789012345678901234567890123456"},
				}, "summary"), nil
			},
		}
		// RequireBinary=true with a missing binary forces redact.Scrubber.Scrub to fail closed.
		failingScrubber := &redact.Scrubber{
			Client:        redact.New("/nonexistent/dcredact-binary"),
			RequireBinary: true,
		}
		srv := NewServer(ServerConfig{
			WebhookSecret:          testSecret,
			GitHub:                 gh,
			Entitlements:           ent,
			Runner:                 runner,
			Reviewer:               reviewer,
			ReviewSigningPublicKey: pub,
			ReviewSigningKeyID:     pinnedKeyID,
			Scrubber:               failingScrubber,
		})
		defer srv.Shutdown(context.Background())

		payload := signedPRWebhook(t, "opened", testBaseSHA, testHeadSHA, 42, false)
		rec := postFlexWebhook(srv, "delivery-scrub-fail", "pull_request", payload)
		if rec.Code != http.StatusAccepted {
			t.Fatalf("status = %d, want 202", rec.Code)
		}
		if err := srv.WaitIdle(context.Background()); err != nil {
			t.Fatalf("WaitIdle: %v", err)
		}
		if len(gh.postedReviews()) != 0 {
			t.Fatalf("expected 0 posted reviews when scrubber fails closed, got %d", len(gh.postedReviews()))
		}
	})
}

func TestManviServeClientUnixSocketRoundTrip(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}

	// Short temp dir to stay well under Unix domain socket 108-byte sun_path limit.
	sockDir, err := os.MkdirTemp("", "ms-*")
	if err != nil {
		t.Fatalf("MkdirTemp: %v", err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(sockDir) })
	sockPath := filepath.Join(sockDir, "serve.sock")

	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen unix: %v", err)
	}
	defer ln.Close()

	var gotParams PRReviewParams
	done := make(chan error, 1)
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			done <- err
			return
		}
		defer conn.Close()
		sc := bufio.NewScanner(conn)
		for sc.Scan() {
			var req struct {
				ID     string          `json:"id"`
				Op     string          `json:"op"`
				Params json.RawMessage `json:"params"`
			}
			if err := json.Unmarshal(sc.Bytes(), &req); err != nil {
				done <- err
				return
			}
			var resp manviWireResponse
			resp.ID = req.ID
			switch req.Op {
			case OpManviHello:
				resp.OK = true
				resp.Result = json.RawMessage(`{"protocol":1}`)
			case OpManviWorkReviewPR:
				if err := json.Unmarshal(req.Params, &gotParams); err != nil {
					done <- err
					return
				}
				res := makeSignedPRReviewResult(t, "socket-key-1", priv, gotParams.BaseSHA, gotParams.HeadSHA, "needs_review", []PRInlineComment{
					{Path: "pkg/app.go", Line: 5, Side: "RIGHT", Severity: "major", Persona: "security-auditor", Body: "check bounds"},
				}, "Completed 2/2 personas.")
				raw, _ := json.Marshal(res)
				resp.OK = true
				resp.Result = raw
			}
			line, _ := json.Marshal(resp)
			_, _ = conn.Write(append(line, '\n'))
		}
		done <- nil
	}()

	client := &ManviServeClient{SocketPath: sockPath, Timeout: 10 * time.Second}
	res, err := client.ReviewPR(context.Background(), PRReviewParams{
		CheckoutPath:    sockDir,
		BaseSHA:         testBaseSHA,
		HeadSHA:         testHeadSHA,
		LastReviewedSHA: testBaseSHA,
		Repository:      "acme/widget",
		PullNumber:      42,
		DevMapSlices: []PRDevMapSlice{
			{Path: "pkg/app.go", ImpactedSymbols: []string{"pkg/app.go::Run"}},
		},
		BudgetEnvelope: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 250_000_000},
	})
	if err != nil {
		t.Fatalf("ManviServeClient.ReviewPR: %v", err)
	}
	if err := <-done; err != nil {
		t.Fatalf("mock manvi serve goroutine: %v", err)
	}
	if err := VerifyPRReviewResult(res, testBaseSHA, testHeadSHA, pub, "socket-key-1"); err != nil {
		t.Fatalf("VerifyPRReviewResult: %v", err)
	}
	if len(gotParams.DevMapSlices) != 1 || gotParams.DevMapSlices[0].Path != "pkg/app.go" {
		t.Fatalf("unexpected devmap slices received by sidecar: %+v", gotParams.DevMapSlices)
	}
}

func TestConvertSlicesToPRDevMapSlices(t *testing.T) {
	prSlice := &prslice.Slice{
		Definitions: []prslice.SymbolDefinition{
			{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::Foo", Source: "func Foo() {}"},
		},
		Callers: []prslice.CallerSnippet{
			{TargetFile: "pkg/a.go", TargetSymbol: "pkg/a.go::Foo", SourceFile: "cmd/main.go", SourceSymbol: "main"},
		},
	}
	got := ConvertPRSliceToDevMapSlices(prSlice)
	if len(got) != 1 || got[0].Path != "pkg/a.go" || len(got[0].Callers) != 1 || got[0].Callers[0] != "cmd/main.go::main" {
		t.Fatalf("ConvertPRSliceToDevMapSlices unexpected: %+v", got)
	}

	slicePR := &devmap.SlicePRResult{
		Symbols: []devmap.SliceSymbol{
			{FilePath: "pkg/b.go", QualifiedName: "pkg/b.go::Bar", Body: "func Bar() {}"},
		},
		Callers: []devmap.SliceContextSymbol{
			{FilePath: "cmd/app.go", QualifiedName: "Run"},
		},
	}
	got2 := ConvertSlicePRResultToDevMapSlices(slicePR)
	if len(got2) != 1 || got2[0].Path != "pkg/b.go" || len(got2[0].Callers) != 1 || got2[0].Callers[0] != "cmd/app.go::Run" {
		t.Fatalf("ConvertSlicePRResultToDevMapSlices unexpected: %+v", got2)
	}
}

func signedPRWebhook(t *testing.T, action, baseSHA, headSHA string, pullNumber int, private bool) []byte {
	t.Helper()
	vis := "public"
	if private {
		vis = "private"
	}
	ev := PullRequestEvent{
		Action: action,
		Number: pullNumber,
		PullRequest: PullRequestBody{
			Number: pullNumber,
			State:  "open",
			Title:  "Fix handler",
			Body:   "Fixes nil check",
			Base:   GitCommitRef{SHA: baseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: headSHA, Ref: "fix-branch"},
		},
		Repository: RepositoryBody{
			ID:         1001,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    private,
			Visibility: vis,
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 99, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 77},
	}
	raw, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal PR webhook: %v", err)
	}
	return raw
}

func postFlexWebhook(srv *Server, deliveryID, eventType string, body []byte) *httptest.ResponseRecorder {
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(body))
	req.Header.Set("X-GitHub-Delivery", deliveryID)
	req.Header.Set("X-GitHub-Event", eventType)
	req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(testSecret, body))
	rec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec, req)
	return rec
}
