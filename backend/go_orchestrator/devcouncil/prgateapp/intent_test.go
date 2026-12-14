package prgateapp

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestRelayIntentPublisherSignsAndScrubsFailingNonDegradedRun(t *testing.T) {
	var (
		mu         sync.Mutex
		gotPath    string
		gotMethod  string
		gotTS      string
		gotSig     string
		gotRawBody []byte
		gotIntent  AutoFixIntent
		calls      int
	)

	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		if err != nil {
			http.Error(w, "read failed", http.StatusBadRequest)
			return
		}
		mu.Lock()
		defer mu.Unlock()
		calls++
		gotMethod = r.Method
		gotPath = r.URL.Path
		gotTS = r.Header.Get(HeaderAppTimestamp)
		gotSig = r.Header.Get(HeaderAppSignature)
		gotRawBody = body
		if err := json.Unmarshal(body, &gotIntent); err != nil {
			http.Error(w, "invalid json", http.StatusBadRequest)
			return
		}
		w.WriteHeader(http.StatusAccepted)
		_, _ = w.Write([]byte(`{"status":"queued"}`))
	}))
	defer relaySrv.Close()

	gh := &fakeGitHub{}
	runner := &fakeRunner{
		report: prgate.Report{
			Schema:  prgate.SchemaVersion,
			Outcome: prgate.OutcomeFailure,
			Mode:    "blocking",
			HeadSHA: testHeadSHA,
			Summary: prgate.SummaryCounts{
				ChangedFiles:     1,
				BlockingFindings: 1,
			},
			Findings: []prgate.FindingItem{
				{
					ID:       "f-1",
					GapType:  "stub",
					Severity: "high",
					Blocking: true,
					Path:     "pkg/billing.go",
					Line:     42,
					Message:  "Unimplemented stub referencing ghp_abcdefghijklmnopqrstuvwxyz1234567890",
				},
			},
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		IntentPublisher: &RelayIntentPublisher{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
		},
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	ev := PullRequestEvent{
		Action: "synchronize",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat/fix-billing"},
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
	payload, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal payload: %v", err)
	}
	sig := ComputeWebhookSignature(testSecret, payload)
	rec := postWebhook(srv.Handler(), payload, sig, "delivery-intent-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d: %s", rec.Code, rec.Body.String())
	}

	waitCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.WaitIdle(waitCtx); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}

	mu.Lock()
	defer mu.Unlock()
	if calls != 1 {
		t.Fatalf("expected 1 relay intent push, got %d", calls)
	}
	if gotMethod != http.MethodPost || gotPath != DefaultAutoFixIntentsPath {
		t.Fatalf("unexpected relay request %s %s", gotMethod, gotPath)
	}
	if !VerifyAppServiceSignature(testAppSecret, gotMethod, gotPath, gotTS, gotRawBody, gotSig) {
		t.Fatalf("relay HMAC signature did not verify (ts=%q sig=%q)", gotTS, gotSig)
	}
	if gotIntent.Schema != AutoFixIntentSchema {
		t.Fatalf("unexpected schema %q", gotIntent.Schema)
	}
	if gotIntent.Owner != "acme" || gotIntent.Repo != "widget" || gotIntent.PullNumber != 42 {
		t.Fatalf("unexpected repo/pr fields: %+v", gotIntent)
	}
	if gotIntent.HeadRef != "feat/fix-billing" || gotIntent.HeadSHA != testHeadSHA {
		t.Fatalf("unexpected head fields: %+v", gotIntent)
	}
	if gotIntent.IsCrossRepository {
		t.Fatalf("expected non-fork PR")
	}
	if len(gotIntent.Findings) != 1 {
		t.Fatalf("expected 1 finding, got %d", len(gotIntent.Findings))
	}
	if strings.Contains(gotIntent.Findings[0].Message, "ghp_abcdefghijklmnopqrstuvwxyz1234567890") {
		t.Fatalf("finding message was not scrubbed before egress: %q", gotIntent.Findings[0].Message)
	}

	// Check Run Markdown must remain clean with NO hidden autofix_intent HTML comments.
	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected 1 final check run, got %d", len(finals))
	}
	if finals[0].Conclusion != "failure" {
		t.Fatalf("expected failure conclusion, got %q", finals[0].Conclusion)
	}
	if strings.Contains(finals[0].Output.Summary, AutoFixIntentSchema) {
		t.Fatalf("Check Run summary must not embed hidden autofix_intent JSON blocks: %s", finals[0].Output.Summary)
	}
}

func TestRelayIntentPublisherSkipsPassingAndDegradedRuns(t *testing.T) {
	cases := []struct {
		name   string
		report prgate.Report
	}{
		{
			name: "passing",
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Outcome: prgate.OutcomeSuccess,
				Mode:    "blocking",
				HeadSHA: testHeadSHA,
				Summary: prgate.SummaryCounts{ChangedFiles: 1},
			},
		},
		{
			name: "degraded",
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Outcome: prgate.OutcomeFailure,
				Mode:    "blocking",
				HeadSHA: testHeadSHA,
				Summary: prgate.SummaryCounts{ChangedFiles: 1, BlockingFindings: 1, Degraded: 1},
				Degraded: []prgate.DegradedItem{
					{Code: "blast_timeout", Message: "timed out"},
				},
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var calls int
			relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				calls++
				w.WriteHeader(http.StatusAccepted)
			}))
			defer relaySrv.Close()

			gh := &fakeGitHub{}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Runner:        &fakeRunner{report: tc.report},
				IntentPublisher: &RelayIntentPublisher{
					BaseURL:      relaySrv.URL,
					ServiceToken: testAppSecret,
				},
			})
			defer func() { _ = srv.Shutdown(context.Background()) }()

			payload := makePRPayload(t, false, "public")
			sig := ComputeWebhookSignature(testSecret, payload)
			rec := postWebhook(srv.Handler(), payload, sig, "delivery-"+tc.name, "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d", rec.Code)
			}
			waitCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			if err := srv.WaitIdle(waitCtx); err != nil {
				t.Fatalf("WaitIdle: %v", err)
			}
			if calls != 0 {
				t.Fatalf("expected 0 intent pushes for %s run, got %d", tc.name, calls)
			}
		})
	}
}

func TestRelayOutageDegradesGracefullyForPublicRepoCheckRun(t *testing.T) {
	// Relay returns 503 Service Unavailable.
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		http.Error(w, "relay down", http.StatusServiceUnavailable)
	}))
	defer relaySrv.Close()

	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner: &fakeRunner{
			report: prgate.Report{
				Schema:  prgate.SchemaVersion,
				Outcome: prgate.OutcomeFailure,
				Mode:    "blocking",
				HeadSHA: testHeadSHA,
				Summary: prgate.SummaryCounts{ChangedFiles: 1, BlockingFindings: 1},
				Findings: []prgate.FindingItem{
					{ID: "f-1", GapType: "stub", Severity: "high", Blocking: true, Path: "main.go", Line: 10, Message: "stub"},
				},
			},
		},
		IntentPublisher: &RelayIntentPublisher{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
		},
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	payload := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, payload)
	rec := postWebhook(srv.Handler(), payload, sig, "delivery-outage-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.WaitIdle(waitCtx); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}

	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected Check Run to still publish when relay is down, got %d", len(finals))
	}
	if finals[0].Conclusion != "failure" {
		t.Fatalf("expected failure conclusion, got %q", finals[0].Conclusion)
	}
}
