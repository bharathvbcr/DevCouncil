package prgateapp

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestFailingCheckRunAttachesAutoFixIntentAndNotifiesRelay(t *testing.T) {
	var mu sync.Mutex
	var received []AutoFixIntent
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != DefaultAutoFixNotifyPath {
			t.Errorf("unexpected notify path: %q", r.URL.Path)
			w.WriteHeader(http.StatusNotFound)
			return
		}
		raw, _ := io.ReadAll(r.Body)
		ts := r.Header.Get(HeaderAppTimestamp)
		sig := r.Header.Get(HeaderAppSignature)
		if !VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, ts, raw, sig) {
			t.Errorf("invalid relay notifier HMAC signature")
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		var intent AutoFixIntent
		if err := json.Unmarshal(raw, &intent); err != nil {
			t.Errorf("decode intent: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		mu.Lock()
		received = append(received, intent)
		mu.Unlock()
		w.WriteHeader(http.StatusAccepted)
	}))
	defer relaySrv.Close()

	ev := PullRequestEvent{
		Action: "synchronize",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head: GitCommitRef{
				SHA: testHeadSHA,
				Ref: "feat/fix-billing",
				Repo: &RepositoryBody{
					ID:       42,
					FullName: "acme/widget",
				},
			},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 99},
	}
	body, err := json.Marshal(ev)
	if err != nil {
		t.Fatal(err)
	}
	sig := ComputeWebhookSignature(testSecret, body)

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
			Message:  "Unimplemented stub detected",
		},
	}

	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        &fakeRunner{report: rep},
		Notifier: &HTTPRelayNotifier{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
		},
	})
	defer srv.Shutdown(context.Background())

	rec := postWebhook(srv.Handler(), body, sig, "delivery-autofix-fail", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected 1 final check run, got %d", len(finals))
	}
	cr := finals[0]
	if cr.Conclusion != "failure" {
		t.Fatalf("expected failure conclusion, got %q", cr.Conclusion)
	}
	intent, found, err := ParseAutoFixIntentBlock(cr.Output.Summary)
	if err != nil {
		t.Fatalf("ParseAutoFixIntentBlock error: %v", err)
	}
	if !found {
		t.Fatalf("expected structured autofix intent block in failing check run summary: %q", cr.Output.Summary)
	}
	if intent.Schema != AutoFixIntentSchema {
		t.Fatalf("schema = %q, want %q", intent.Schema, AutoFixIntentSchema)
	}
	if intent.Owner != "acme" || intent.Repo != "widget" || intent.PullNumber != 42 {
		t.Fatalf("unexpected repo/pr identity: %+v", intent)
	}
	if intent.HeadSHA != testHeadSHA || intent.HeadRef != "feat/fix-billing" {
		t.Fatalf("unexpected head ref/sha: %+v", intent)
	}
	if intent.IsCrossRepository {
		t.Fatalf("same-repo PR must have is_cross_repository=false")
	}
	if intent.BlockingFindings != 1 || len(intent.Findings) != 1 || intent.Findings[0].Path != "pkg/billing/calc.go" {
		t.Fatalf("unexpected findings in intent: %+v", intent)
	}

	mu.Lock()
	defer mu.Unlock()
	if len(received) != 1 {
		t.Fatalf("expected 1 relay notification, got %d", len(received))
	}
	if received[0].HeadSHA != testHeadSHA || received[0].HeadRef != "feat/fix-billing" {
		t.Fatalf("unexpected notified intent: %+v", received[0])
	}
}

func TestPassingCheckRunOmitsAutoFixIntentAndSkipsRelayNotification(t *testing.T) {
	called := false
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		called = true
		w.WriteHeader(http.StatusAccepted)
	}))
	defer relaySrv.Close()

	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        &fakeRunner{report: passingReport()},
		Notifier: &HTTPRelayNotifier{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
		},
	})
	defer srv.Shutdown(context.Background())

	rec := postWebhook(srv.Handler(), body, sig, "delivery-autofix-pass", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	cr := gh.finalCheckRuns()[0]
	if cr.Conclusion != "success" {
		t.Fatalf("expected success, got %q", cr.Conclusion)
	}
	if _, found, err := ParseAutoFixIntentBlock(cr.Output.Summary); err != nil || found {
		t.Fatalf("passing check run must not emit autofix intent (found=%v err=%v)", found, err)
	}
	if called {
		t.Fatalf("passing check run must not notify relay")
	}
}

func TestCreateInstallationTokenRemainsStrictlyReadOnlyContents(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	var gotPerms map[string]string
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body struct {
			Permissions map[string]string `json:"permissions"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Errorf("decode token request: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		gotPerms = body.Permissions
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"token":"ghs_readonly_test"}`))
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "12345",
		PrivateKey: key,
		APIBase:    ghSrv.URL,
	}
	tok, err := client.CreateInstallationToken(context.Background(), 99, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if tok != "ghs_readonly_test" {
		t.Fatalf("unexpected token: %q", tok)
	}
	if gotPerms["contents"] != "read" {
		t.Fatalf("contents permission = %q, must stay strictly \"read\"", gotPerms["contents"])
	}
	if gotPerms["checks"] != "write" {
		t.Fatalf("checks permission = %q, want \"write\"", gotPerms["checks"])
	}
	// #342 deliberately adds read-only pull_requests for sibling PR dedup.
	if gotPerms["pull_requests"] != "read" {
		t.Fatalf("pull_requests permission = %q, must stay strictly \"read\"", gotPerms["pull_requests"])
	}
	if len(gotPerms) != 3 {
		t.Fatalf("unexpected extra permissions requested: %+v", gotPerms)
	}
}

func TestForkPRMarksCrossRepositoryInIntent(t *testing.T) {
	ev := PullRequestEvent{
		Number: 17,
		PullRequest: PullRequestBody{
			Number: 17,
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head: GitCommitRef{
				SHA: testHeadSHA,
				Ref: "patch-1",
				Repo: &RepositoryBody{
					ID:       9999,
					FullName: "outsider/widget",
				},
			},
		},
		Repository: RepositoryBody{
			ID:       42,
			Name:     "widget",
			FullName: "acme/widget",
		},
	}
	if !ev.IsCrossRepository() {
		t.Fatal("expected fork PR to report IsCrossRepository() == true")
	}
	intent := BuildAutoFixIntent(prGateJob{owner: "acme", repoName: "widget", pullNumber: ev.PullRequest.Number, baseSHA: ev.PullRequest.Base.SHA, headSHA: ev.PullRequest.Head.SHA, headRef: ev.PullRequest.Head.Ref, crossRepository: ev.IsCrossRepository()}, CheckRunRequest{Conclusion: "failure"}, nil, time.Date(2026, 12, 12, 0, 0, 0, 0, time.UTC))
	if !intent.IsCrossRepository {
		t.Fatal("expected intent.IsCrossRepository == true for fork PR")
	}
	summary := AppendAutoFixIntentSummary("PR Gate failed", intent)
	if !strings.Contains(summary, AutoFixIntentSchema) {
		t.Fatalf("summary missing schema marker: %q", summary)
	}
}

func TestHTTPRelayNotifierScrubsBeforeHMACSigningAndFailsClosed(t *testing.T) {
	awsKey, ghpTok, antKey, _ := seededTestSecrets()

	t.Run("scrubs_seeded_secrets_before_hmac_signing_and_preserves_shas", func(t *testing.T) {
		var receivedRaw string
		var receivedIntent AutoFixIntent
		var sigValid bool
		relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			raw, _ := io.ReadAll(r.Body)
			receivedRaw = string(raw)
			ts := r.Header.Get(HeaderAppTimestamp)
			sig := r.Header.Get(HeaderAppSignature)
			sigValid = VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, ts, raw, sig)
			if err := json.Unmarshal(raw, &receivedIntent); err != nil {
				t.Errorf("decode intent: %v", err)
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			w.WriteHeader(http.StatusAccepted)
		}))
		defer relaySrv.Close()

		notifier := &HTTPRelayNotifier{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
			Scrubber:     &redact.Scrubber{},
		}
		intent := AutoFixIntent{
			Schema:       AutoFixIntentSchema,
			Owner:        "acme",
			Repo:         "widget",
			PullNumber:   42,
			BaseSHA:      testBaseSHA,
			HeadSHA:      testHeadSHA,
			HeadRef:      "feat/" + antKey,
			CheckRunName: CheckRunName,
			Conclusion:   "failure",
			Findings: []AutoFixFindingSummary{
				{
					Path:     "pkg/" + awsKey + "/auth.go",
					Line:     12,
					GapType:  "stub_or_placeholder",
					Severity: "high",
					Blocking: true,
					Message:  "leaked token " + ghpTok,
				},
			},
			GeneratedAt: "2026-12-18T00:00:00Z",
		}
		if err := notifier.NotifyAutoFixIntent(context.Background(), intent); err != nil {
			t.Fatalf("NotifyAutoFixIntent error: %v", err)
		}
		if !sigValid {
			t.Fatal("HMAC signature must be computed over the scrubbed payload")
		}
		for _, secret := range []string{awsKey, ghpTok, antKey} {
			if strings.Contains(receivedRaw, secret) {
				t.Fatalf("relay payload leaked secret %q: %s", secret, receivedRaw)
			}
		}
		if receivedIntent.Schema != AutoFixIntentSchema || receivedIntent.BaseSHA != testBaseSHA || receivedIntent.HeadSHA != testHeadSHA {
			t.Fatalf("allowlisted fields corrupted: %+v", receivedIntent)
		}
	})

	t.Run("aborts_without_http_request_on_scrubber_error", func(t *testing.T) {
		called := false
		relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			called = true
			w.WriteHeader(http.StatusAccepted)
		}))
		defer relaySrv.Close()

		badScrubber := &redact.Scrubber{RequireBinary: true}
		if runtime.GOOS != "windows" {
			crashBin := filepath.Join(t.TempDir(), "dcredact-crash")
			if err := os.WriteFile(crashBin, []byte("#!/bin/sh\necho boom >&2\nexit 1\n"), 0o755); err != nil {
				t.Fatal(err)
			}
			badScrubber = &redact.Scrubber{Client: redact.New(crashBin), RequireBinary: true}
		}

		notifier := &HTTPRelayNotifier{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
			Scrubber:     badScrubber,
		}
		err := notifier.NotifyAutoFixIntent(context.Background(), AutoFixIntent{
			Schema:  AutoFixIntentSchema,
			BaseSHA: testBaseSHA,
			HeadSHA: testHeadSHA,
			HeadRef: "feat/" + ghpTok,
		})
		if err == nil {
			t.Fatal("expected fail-closed error when scrubber fails")
		}
		if called {
			t.Fatal("HTTPRelayNotifier must not send HTTP request when scrubber fails")
		}
	})

	t.Run("new_server_wraps_notifier_with_server_scrubber", func(t *testing.T) {
		called := false
		relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			called = true
			w.WriteHeader(http.StatusAccepted)
		}))
		defer relaySrv.Close()

		// Pass HTTPRelayNotifier with nil Scrubber, but ServerConfig with failing Scrubber.
		// NewServer must wrap Notifier with ScrubbingRelayNotifier using cfg.Scrubber.
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        &fakeGitHub{},
			Runner:        &fakeRunner{report: passingReport()},
			Scrubber:      &redact.Scrubber{RequireBinary: true},
			Notifier: &HTTPRelayNotifier{
				BaseURL:      relaySrv.URL,
				ServiceToken: testAppSecret,
			},
		})
		defer srv.Shutdown(context.Background())

		if _, ok := srv.cfg.Notifier.(*ScrubbingRelayNotifier); !ok {
			t.Fatalf("expected NewServer to wrap Notifier in *ScrubbingRelayNotifier, got %T", srv.cfg.Notifier)
		}
		if err := srv.cfg.Notifier.NotifyAutoFixIntent(context.Background(), AutoFixIntent{
			Schema:  AutoFixIntentSchema,
			BaseSHA: testBaseSHA,
			HeadSHA: testHeadSHA,
			HeadRef: "feat/" + awsKey,
		}); err == nil {
			t.Fatal("expected wrapped notifier to fail closed when server scrubber requires missing binary")
		}
		if called {
			t.Fatal("relay server must not be called when wrapped scrubber fails")
		}
	})
}

func TestPullRequestEventIsCrossRepositoryFailsClosed(t *testing.T) {
	base := RepositoryBody{ID: 42, FullName: "acme/widget"}
	for _, tc := range []struct {
		name string
		base RepositoryBody
		head *RepositoryBody
		want bool
	}{
		{"same repository", base, &RepositoryBody{ID: 42, FullName: "acme/widget"}, false},
		{"same id after rename", base, &RepositoryBody{ID: 42, FullName: "acme/old-name"}, false},
		{"same name, no head id", base, &RepositoryBody{FullName: "ACME/Widget"}, false},
		{"fork", base, &RepositoryBody{ID: 99, FullName: "outsider/widget"}, true},
		{"fork id under the base name", base, &RepositoryBody{ID: 99, FullName: "acme/widget"}, true},
		{"fork name, no head id", base, &RepositoryBody{FullName: "outsider/widget"}, true},
		{"deleted head repository", base, nil, true},
		{"head repository without identity", base, &RepositoryBody{}, true},
		{"no comparable field", RepositoryBody{FullName: "acme/widget"}, &RepositoryBody{ID: 42}, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ev := PullRequestEvent{
				Repository:  tc.base,
				PullRequest: PullRequestBody{Head: GitCommitRef{Repo: tc.head}},
			}
			if got := ev.IsCrossRepository(); got != tc.want {
				t.Fatalf("IsCrossRepository() = %v, want %v", got, tc.want)
			}
		})
	}
}

// TestDeletedHeadRepositoryWebhookEmitsCrossRepositoryIntent sends the
// `"repo": null` GitHub reports for a deleted fork through the webhook handler.
func TestDeletedHeadRepositoryWebhookEmitsCrossRepositoryIntent(t *testing.T) {
	var payload map[string]any
	if err := json.Unmarshal(makePRPayload(t, false, "public"), &payload); err != nil {
		t.Fatal(err)
	}
	payload["pull_request"].(map[string]any)["head"].(map[string]any)["repo"] = nil
	body, err := json.Marshal(payload)
	if err != nil {
		t.Fatal(err)
	}

	rep := passingReport()
	rep.Outcome = prgate.OutcomeFailure
	rep.Summary.BlockingFindings = 1
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: &fakeRunner{report: rep}})
	defer srv.Shutdown(context.Background())

	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-deleted-fork", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected 1 final check run, got %d", len(finals))
	}
	intent, found, err := ParseAutoFixIntentBlock(finals[0].Output.Summary)
	if err != nil || !found {
		t.Fatalf("expected an auto-fix intent (found=%v, err=%v)", found, err)
	}
	if !intent.IsCrossRepository {
		t.Fatal("a PR whose head repository is null must be marked cross-repository")
	}
}

// A relay that hangs or errors must cost the job nothing but the notification:
// every Check Run is already published when the relay is first contacted, their
// conclusions are what the gate decided, and a hung relay is cut off by the job
// deadline.
func TestUnhealthyRelayCannotFailOrOutliveTheJob(t *testing.T) {
	for _, tc := range []struct {
		name       string
		hang       bool
		jobTimeout time.Duration
	}{
		{name: "hangs", hang: true, jobTimeout: 2 * time.Second},
		{name: "errors", jobTimeout: time.Minute},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rep := passingReport()
			rep.Outcome = prgate.OutcomeFailure
			rep.Summary.BlockingFindings = 1
			gh := &fakeGitHub{}
			release := make(chan struct{})
			publishedFirst := make(chan int, 1)
			relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				publishedFirst <- len(gh.allCompletedCheckRuns())
				if tc.hang {
					<-release
				}
				w.WriteHeader(http.StatusInternalServerError)
			}))
			defer relaySrv.Close()
			defer close(release)

			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Runner:        &fakeRunner{report: rep},
				JobTimeout:    tc.jobTimeout,
				Notifier:      &HTTPRelayNotifier{BaseURL: relaySrv.URL, ServiceToken: testAppSecret},
			})
			defer srv.Shutdown(context.Background())

			body := makePRPayload(t, false, "public")
			rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-relay-"+tc.name, "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("webhook status = %d, want 202", rec.Code)
			}
			waitCtx, cancel := context.WithTimeout(context.Background(), 9*time.Second)
			defer cancel()
			if err := srv.WaitIdle(waitCtx); err != nil {
				t.Fatalf("job outlived its %s deadline waiting on the relay: %v", tc.jobTimeout, err)
			}
			select {
			case n := <-publishedFirst:
				if n != 3 {
					t.Fatalf("the relay was contacted with %d of 3 Check Runs published", n)
				}
			default:
				t.Fatal("the relay was never contacted, so this proves nothing")
			}
			finals := gh.finalCheckRuns()
			if len(finals) == 0 || finals[0].Conclusion != "failure" {
				t.Fatalf("final check runs = %+v, want the gate's own failure", finals)
			}
		})
	}
}

func TestAppendAutoFixIntentSummaryTruncatesOnRuneBoundary(t *testing.T) {
	intent := AutoFixIntent{Schema: AutoFixIntentSchema}
	block, err := FormatAutoFixIntentBlock(intent)
	if err != nil {
		t.Fatal(err)
	}
	room := MaxCheckRunSummaryBytes - len(block) - len("\n\n")
	// Both branches: room for the truncation marker, and (with an oversized
	// repository name padding the block) room for only a few bytes of prose.
	tiny := intent
	tiny.Repo = strings.Repeat("r", room-5)
	for name, tc := range map[string]AutoFixIntent{"marker": intent, "tiny budget": tiny} {
		// Offsetting by 0..3 bytes puts a 4-byte rune across the cut.
		for pad := 0; pad < 4; pad++ {
			summary := strings.Repeat("a", pad) + strings.Repeat("\U0001F600", MaxCheckRunSummaryBytes/4)
			got := AppendAutoFixIntentSummary(summary, tc)
			if !utf8.ValidString(got) {
				t.Fatalf("%s pad=%d: summary is not valid UTF-8", name, pad)
			}
			if len(got) > MaxCheckRunSummaryBytes {
				t.Fatalf("%s pad=%d: %d bytes", name, pad, len(got))
			}
			if _, ok, err := ParseAutoFixIntentBlock(got); err != nil || !ok {
				t.Fatalf("%s pad=%d: intent block lost: ok=%v err=%v", name, pad, ok, err)
			}
		}
	}
}
