package prgateapp

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

type egressSuiteRunner struct {
	suite SuiteResult
	err   error
}

func (f *egressSuiteRunner) Run(_ context.Context, _ RunRequest) (prgate.Report, error) {
	return f.suite.PRGate, f.err
}

func (f *egressSuiteRunner) RunSuite(_ context.Context, _ RunRequest) (SuiteResult, error) {
	return f.suite, f.err
}

// seededTestSecrets constructs synthetic high-confidence secret tokens via
// concatenation so static secret scanners do not flag test fixtures.
func seededTestSecrets() (awsKey, ghpTok, antKey, stripeKey string) {
	awsKey = "AKIA" + "IOSFODNN7EXAMPLE"
	ghpTok = "ghp_" + "1234567890abcdefghij1234567890abcdef"
	antKey = "sk-ant-" + "api03-abcdefghijklmnop123456"
	stripeKey = "sk_live_" + "1234567890abcdef1234"
	return awsKey, ghpTok, antKey, stripeKey
}

func assertNoSeededSecretsInCheckRun(t *testing.T, cr CheckRunRequest, secrets []string) {
	t.Helper()
	for _, secret := range secrets {
		if strings.Contains(cr.Output.Title, secret) {
			t.Errorf("check %q leaked secret %q in Output.Title: %q", cr.Name, secret, cr.Output.Title)
		}
		if strings.Contains(cr.Output.Summary, secret) {
			t.Errorf("check %q leaked secret %q in Output.Summary", cr.Name, secret)
		}
		for i, ann := range cr.Output.Annotations {
			if strings.Contains(ann.Path, secret) {
				t.Errorf("check %q leaked secret %q in Output.Annotations[%d].Path: %q", cr.Name, secret, i, ann.Path)
			}
			if strings.Contains(ann.Title, secret) {
				t.Errorf("check %q leaked secret %q in Output.Annotations[%d].Title: %q", cr.Name, secret, i, ann.Title)
			}
			if strings.Contains(ann.Message, secret) {
				t.Errorf("check %q leaked secret %q in Output.Annotations[%d].Message: %q", cr.Name, secret, i, ann.Message)
			}
		}
	}
}

// TestEgressScrubbingAllCheckRunSurfaces verifies that seeded secret tokens
// cannot leak through AutoFixIntent JSON, CheckRunAnnotation fields, or
// nil-scrubber verify/dedup summaries across all three Check Run surfaces.
func TestEgressScrubbingAllCheckRunSurfaces(t *testing.T) {
	awsKey, ghpTok, antKey, stripeKey := seededTestSecrets()
	allSecrets := []string{awsKey, ghpTok, antKey, stripeKey}

	cases := []struct {
		name     string
		scrubber *redact.Scrubber
	}{
		{name: "nil_scrubber_uses_fallback", scrubber: nil},
		{name: "configured_fallback_scrubber", scrubber: &redact.Scrubber{}},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			suite := SuiteResult{
				PRGate: prgate.Report{
					Schema:  prgate.SchemaVersion,
					Outcome: prgate.OutcomeFailure,
					Mode:    "enforce",
					BaseSHA: testBaseSHA,
					HeadSHA: testHeadSHA,
					Summary: prgate.SummaryCounts{
						ChangedFiles:     2,
						BlockingFindings: 1,
					},
					Blast: prgate.BlastQualification{Available: true, Complete: true},
					Findings: []prgate.FindingItem{
						{
							ID:       "f-secret",
							GapType:  "stub_or_placeholder",
							Severity: "high",
							Blocking: true,
							Path:     "pkg/" + awsKey + "/handler.go",
							Line:     12,
							Message:  "leaked token " + ghpTok + " in finding message",
						},
						{
							ID:       "f-clean-path",
							GapType:  "stub_or_placeholder",
							Severity: "high",
							Blocking: true,
							Path:     "pkg/clean/service.go",
							Line:     42,
							Message:  "secret in message " + antKey,
						},
					},
					Degraded: []prgate.DegradedItem{
						{
							Code:    "devmap_unavailable",
							Path:    "pkg/clean/degraded.go",
							Message: "degraded detail " + stripeKey,
						},
					},
				},
				Verify: VerifyReport{
					BaseSHA:      testBaseSHA,
					HeadSHA:      testHeadSHA,
					Verdict:      VerifyVerdictFailed,
					Passed:       false,
					ChangedFiles: []string{"pkg/" + awsKey + "/handler.go"},
					Gaps: []VerifyGap{
						{
							ID:       "v-1",
							GapType:  "stub_or_placeholder",
							Severity: "high",
							Blocking: true,
							Path:     "pkg/" + awsKey + "/handler.go",
							Line:     12,
						},
						{
							ID:       "v-clean",
							GapType:  "stub_or_placeholder",
							Severity: "high",
							Blocking: true,
							Path:     "pkg/clean/verify.go",
							Line:     19,
						},
					},
				},
				Dedup: DedupReport{
					BaseRef:           "main",
					BaseSHA:           testBaseSHA,
					HeadSHA:           testHeadSHA,
					InspectedSiblings: 1,
					FetchedSiblings:   1,
					Overlaps: []SiblingOverlap{
						{
							Number:           99,
							HeadSHA:          testHeadSHA,
							HasConflict:      true,
							ConflictPaths:    []string{"pkg/" + ghpTok + "/conflict.go", "pkg/clean/conflict.go"},
							OverlappingPaths: []string{"pkg/" + ghpTok + "/conflict.go", "pkg/clean/conflict.go"},
						},
					},
				},
			}

			gh := &fakeGitHub{}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Runner:        &egressSuiteRunner{suite: suite},
				Scrubber:      tc.scrubber,
			})
			defer srv.Shutdown(context.Background())

			ev := PullRequestEvent{
				Action: "opened",
				Number: 42,
				PullRequest: PullRequestBody{
					Number: 42,
					State:  "open",
					Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
					Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat/" + stripeKey},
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
			body, err := json.Marshal(ev)
			if err != nil {
				t.Fatalf("marshal payload: %v", err)
			}
			sig := ComputeWebhookSignature(testSecret, body)
			rec := postWebhook(srv.Handler(), body, sig, "delivery-egress-"+tc.name, "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
			}
			waitIdle(t, srv)

			completed := gh.allCompletedCheckRuns()
			for _, checkName := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
				cr, ok := completed[checkName]
				if !ok {
					t.Fatalf("missing completed check run %q", checkName)
				}
				assertNoSeededSecretsInCheckRun(t, cr, allSecrets)
			}

			// Verify AutoFixIntent block is still parseable after scrubbing and has 0 raw secrets.
			prGateCR := completed[CheckRunName]
			intent, found, err := ParseAutoFixIntentBlock(prGateCR.Output.Summary)
			if err != nil {
				t.Fatalf("ParseAutoFixIntentBlock failed after scrubbing: %v", err)
			}
			if !found {
				t.Fatalf("expected autofix intent block in failing pr-gate summary")
			}
			intentJSON, _ := json.Marshal(intent)
			for _, secret := range allSecrets {
				if strings.Contains(string(intentJSON), secret) {
					t.Errorf("AutoFixIntent JSON leaked secret %q: %s", secret, string(intentJSON))
				}
			}

			// Verify annotations with redacted paths were dropped while clean-path annotations survived.
			for _, checkName := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
				cr := completed[checkName]
				hasClean := false
				for _, ann := range cr.Output.Annotations {
					if strings.Contains(ann.Path, "[REDACTED") {
						t.Errorf("check %q retained annotation with redacted path %q", checkName, ann.Path)
					}
					if strings.HasPrefix(ann.Path, "pkg/clean/") {
						hasClean = true
					}
				}
				if !hasClean {
					t.Errorf("check %q dropped valid clean-path annotation; got %+v", checkName, cr.Output.Annotations)
				}
			}
		})
	}
}

func TestScrubbingGitHubClientScrubsCreateAndUpdateFields(t *testing.T) {
	awsKey, ghpTok, antKey, stripeKey := seededTestSecrets()
	allSecrets := []string{awsKey, ghpTok, antKey, stripeKey}

	inner := &fakeGitHub{}
	client := &ScrubbingGitHubClient{Inner: inner, Scrubber: nil}

	origAnns := []CheckRunAnnotation{
		{
			Path:            "pkg/clean/ok.go",
			StartLine:       10,
			EndLine:         10,
			AnnotationLevel: "failure",
			Title:           "finding " + awsKey,
			Message:         "token " + ghpTok,
		},
		{
			Path:            "pkg/" + antKey + "/secret.go",
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "failure",
			Title:           "secret path",
			Message:         "should be dropped",
		},
		{
			Path:            "[withheld-secret-path]",
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "warning",
			Title:           "withheld",
			Message:         "should be dropped",
		},
		{
			Path:            "pkg/[REDACTED:aws-key]/x.go",
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "warning",
			Title:           "already redacted",
			Message:         "should be dropped",
		},
		{
			Path:            "../escape.go",
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "warning",
			Title:           "invalid path",
			Message:         "should be dropped",
		},
		{
			Path:            "",
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "warning",
			Title:           "empty path",
			Message:         "should be dropped",
		},
	}

	req := CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    testHeadSHA,
		Status:     "completed",
		Conclusion: "failure",
		Output: CheckRunOutput{
			Title:       "Title with " + awsKey,
			Summary:     "Summary with " + ghpTok,
			Text:        "Extended text with " + stripeKey,
			Annotations: origAnns,
		},
	}

	if _, err := client.CreateCheckRun(context.Background(), "tok", "acme", "widget", req); err != nil {
		t.Fatalf("CreateCheckRun error: %v", err)
	}
	if _, err := client.UpdateCheckRun(context.Background(), "tok", "acme", "widget", 101, req); err != nil {
		t.Fatalf("UpdateCheckRun error: %v", err)
	}

	// Verify caller's slice was not mutated.
	if origAnns[0].Title != "finding "+awsKey {
		t.Fatalf("ScrubbingGitHubClient mutated caller annotations slice")
	}

	if len(inner.createCalls) != 1 || len(inner.updateCalls) != 1 {
		t.Fatalf("expected 1 create and 1 update call, got %d create, %d update", len(inner.createCalls), len(inner.updateCalls))
	}
	for _, cr := range []CheckRunRequest{inner.createCalls[0], inner.updateCalls[0]} {
		assertNoSeededSecretsInCheckRun(t, cr, allSecrets)
		for _, secret := range allSecrets {
			if strings.Contains(cr.Output.Text, secret) {
				t.Errorf("Output.Text leaked secret %q: %q", secret, cr.Output.Text)
			}
		}
		if !strings.Contains(cr.Output.Text, "[REDACTED:stripe-key]") {
			t.Errorf("expected redacted marker in Output.Text, got %q", cr.Output.Text)
		}
		if len(cr.Output.Annotations) != 1 {
			t.Fatalf("expected 1 surviving annotation, got %d: %+v", len(cr.Output.Annotations), cr.Output.Annotations)
		}
		if cr.Output.Annotations[0].Path != "pkg/clean/ok.go" {
			t.Errorf("unexpected surviving annotation path: %q", cr.Output.Annotations[0].Path)
		}
		if !strings.Contains(cr.Output.Annotations[0].Title, "[REDACTED:aws-key]") {
			t.Errorf("expected redacted title, got %q", cr.Output.Annotations[0].Title)
		}
		if !strings.Contains(cr.Output.Annotations[0].Message, "[REDACTED:github-token]") {
			t.Errorf("expected redacted message, got %q", cr.Output.Annotations[0].Message)
		}
	}
}

func TestScrubbingGitHubClientReEnforcesMaxSummaryBytes(t *testing.T) {
	// sk_live_0123456789 is 18 bytes; replacement [REDACTED:stripe-key] is 21 bytes,
	// so scrubbing expands the summary beyond MaxCheckRunSummaryBytes.
	shortStripe := "sk_live_" + "0123456789"
	unit := " " + shortStripe
	reps := MaxCheckRunSummaryBytes / len(unit)
	summary := strings.Repeat(unit, reps)
	if len(summary) > MaxCheckRunSummaryBytes {
		t.Fatalf("test setup error: initial summary len %d > %d", len(summary), MaxCheckRunSummaryBytes)
	}

	inner := &fakeGitHub{}
	client := &ScrubbingGitHubClient{Inner: inner, Scrubber: nil}
	_, err := client.CreateCheckRun(context.Background(), "tok", "acme", "widget", CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    testHeadSHA,
		Status:     "completed",
		Conclusion: "failure",
		Output: CheckRunOutput{
			Title:   "Max bytes test",
			Summary: summary,
		},
	})
	if err != nil {
		t.Fatalf("CreateCheckRun error: %v", err)
	}
	got := inner.createCalls[0].Output.Summary
	if len(got) > MaxCheckRunSummaryBytes {
		t.Fatalf("scrubbed summary exceeded MaxCheckRunSummaryBytes: got %d > %d", len(got), MaxCheckRunSummaryBytes)
	}
	if strings.Contains(got, shortStripe) {
		t.Fatalf("scrubbed summary leaked raw secret")
	}
	if !strings.HasSuffix(got, "\n\n_(truncated)_") {
		t.Fatalf("expected truncated suffix on oversized scrubbed summary")
	}
}

func TestScrubbingGitHubClientFailsClosedOnScrubberError(t *testing.T) {
	awsKey, ghpTok, antKey, stripeKey := seededTestSecrets()
	allSecrets := []string{awsKey, ghpTok, antKey, stripeKey}

	failingScrubbers := []struct {
		name     string
		scrubber *redact.Scrubber
	}{
		{
			name:     "require_binary_missing",
			scrubber: &redact.Scrubber{RequireBinary: true},
		},
	}

	if runtime.GOOS != "windows" {
		tmpDir := t.TempDir()
		badBin := filepath.Join(tmpDir, "fake-dcredact-fail")
		if err := os.WriteFile(badBin, []byte("#!/bin/sh\nexit 1\n"), 0o755); err != nil {
			t.Fatalf("write fake failing binary: %v", err)
		}
		failingScrubbers = append(failingScrubbers, struct {
			name     string
			scrubber *redact.Scrubber
		}{
			name:     "subprocess_exit_1",
			scrubber: &redact.Scrubber{Client: redact.New(badBin), RequireBinary: true},
		})
	}

	for _, tc := range failingScrubbers {
		t.Run(tc.name, func(t *testing.T) {
			inner := &fakeGitHub{}
			client := &ScrubbingGitHubClient{Inner: inner, Scrubber: tc.scrubber}

			req := CheckRunRequest{
				Name:       VerifyCheckRunName,
				HeadSHA:    testHeadSHA,
				Status:     "completed",
				Conclusion: "success",
				Output: CheckRunOutput{
					Title:   "Passed " + awsKey,
					Summary: "Summary " + ghpTok,
					Text:    "Text " + antKey,
					Annotations: []CheckRunAnnotation{
						{
							Path:            "pkg/clean/a.go",
							StartLine:       1,
							EndLine:         1,
							AnnotationLevel: "notice",
							Title:           "ok",
							Message:         "msg " + stripeKey,
						},
					},
				},
			}

			if _, err := client.CreateCheckRun(context.Background(), "tok", "acme", "widget", req); err != nil {
				t.Fatalf("CreateCheckRun error: %v", err)
			}
			if _, err := client.UpdateCheckRun(context.Background(), "tok", "acme", "widget", 101, req); err != nil {
				t.Fatalf("UpdateCheckRun error: %v", err)
			}

			for _, cr := range []CheckRunRequest{inner.createCalls[0], inner.updateCalls[0]} {
				if cr.Status != "completed" {
					t.Errorf("expected Status=completed on scrub error, got %q", cr.Status)
				}
				if cr.Conclusion != "failure" {
					t.Errorf("expected Conclusion=failure on scrub error, got %q", cr.Conclusion)
				}
				if cr.Output.Annotations != nil {
					t.Errorf("expected Annotations=nil on scrub error, got %+v", cr.Output.Annotations)
				}
				if cr.Output.Text != "" {
					t.Errorf("expected empty Text on scrub error, got %q", cr.Output.Text)
				}
				assertNoSeededSecretsInCheckRun(t, cr, allSecrets)
			}
		})
	}

	// End-to-end Server check with failing scrubber: all 3 Check Runs fail closed.
	t.Run("server_end_to_end_fail_closed", func(t *testing.T) {
		suite := SuiteResult{
			PRGate: passingReport(),
			Verify: VerifyReport{
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
				Verdict: VerifyVerdictPassed,
				Passed:  true,
			},
			Dedup: DedupReport{
				BaseRef: "main",
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
			},
		}
		suite.PRGate.Findings = []prgate.FindingItem{
			{Path: "pkg/clean/a.go", Line: 1, Message: "secret " + awsKey},
		}

		gh := &fakeGitHub{}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        gh,
			Runner:        &egressSuiteRunner{suite: suite},
			Scrubber:      &redact.Scrubber{RequireBinary: true},
		})
		defer srv.Shutdown(context.Background())

		body := makePRPayload(t, false, "public")
		sig := ComputeWebhookSignature(testSecret, body)
		rec := postWebhook(srv.Handler(), body, sig, "delivery-scrub-err", "pull_request")
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)

		completed := gh.allCompletedCheckRuns()
		for _, checkName := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
			cr, ok := completed[checkName]
			if !ok {
				t.Fatalf("missing completed check run %q", checkName)
			}
			if cr.Conclusion != "failure" {
				t.Errorf("check %q: expected Conclusion=failure, got %q", checkName, cr.Conclusion)
			}
			if cr.Output.Annotations != nil {
				t.Errorf("check %q: expected Annotations=nil, got %+v", checkName, cr.Output.Annotations)
			}
			assertNoSeededSecretsInCheckRun(t, cr, allSecrets)
		}
	})
}

func TestScrubbingGitHubClientPassesThroughReadMethods(t *testing.T) {
	inner := &fakeGitHub{
		tokenToReturn: "ghs_exact_passthrough_token",
		openPRs: []OpenPullRequest{
			{Number: 7, Title: "Sibling PR", Head: GitCommitRef{SHA: testHeadSHA}},
		},
		prFiles: map[int][]PullRequestFile{
			7: {{Filename: "pkg/foo.go", Status: "modified"}},
		},
	}
	client := &ScrubbingGitHubClient{Inner: inner, Scrubber: &redact.Scrubber{RequireBinary: true}}

	tok, err := client.CreateInstallationToken(context.Background(), 777, "widget")
	if err != nil || tok != "ghs_exact_passthrough_token" {
		t.Fatalf("CreateInstallationToken = (%q, %v), want exact passthrough", tok, err)
	}
	prs, err := client.ListOpenPullRequests(context.Background(), tok, "acme", "widget", "main", 10)
	if err != nil || len(prs) != 1 || prs[0].Number != 7 {
		t.Fatalf("ListOpenPullRequests = (%+v, %v), want exact passthrough", prs, err)
	}
	files, err := client.ListPullRequestFiles(context.Background(), tok, "acme", "widget", 7, 10)
	if err != nil || len(files) != 1 || files[0].Filename != "pkg/foo.go" {
		t.Fatalf("ListPullRequestFiles = (%+v, %v), want exact passthrough", files, err)
	}
}

func TestNewServerPreservesNilGitHubClientCheck(t *testing.T) {
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: nil})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)
	rec := postWebhook(srv.Handler(), body, sig, "delivery-nil-gh", "pull_request")
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("expected 503 when GitHub client is nil, got %d (%s)", rec.Code, rec.Body.String())
	}
}

func TestStageBuildersScrubSummariesWhenScrubberIsNil(t *testing.T) {
	awsKey, ghpTok, _, _ := seededTestSecrets()
	srv := &Server{cfg: ServerConfig{Scrubber: nil}}

	verifyCR := srv.buildVerifyCheckRun(context.Background(), testHeadSHA, VerifyReport{
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		Verdict: VerifyVerdictFailed,
		Gaps: []VerifyGap{
			{ID: "g1", GapType: "stub_or_placeholder", Severity: "high", Blocking: true, Path: "pkg/" + awsKey + "/a.go", Line: 1},
		},
	})
	if strings.Contains(verifyCR.Output.Summary, awsKey) {
		t.Errorf("buildVerifyCheckRun leaked secret in summary with nil scrubber")
	}

	dedupCR := srv.buildDedupCheckRun(context.Background(), testHeadSHA, DedupReport{
		BaseRef: "main",
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		Overlaps: []SiblingOverlap{
			{Number: 12, HasConflict: true, ConflictPaths: []string{"pkg/" + ghpTok + "/b.go"}},
		},
	})
	if strings.Contains(dedupCR.Output.Summary, ghpTok) {
		t.Errorf("buildDedupCheckRun leaked secret in summary with nil scrubber")
	}
}

func newTestRelayServer(t *testing.T, handler func(w http.ResponseWriter, r *http.Request, body []byte)) *httptest.Server {
	t.Helper()
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		if err != nil {
			t.Errorf("read relay body: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		handler(w, r, body)
	}))
}

type recordingRelayNotifier struct {
	calls []AutoFixIntent
}

func (r *recordingRelayNotifier) NotifyAutoFixIntent(_ context.Context, intent AutoFixIntent) error {
	r.calls = append(r.calls, intent)
	return nil
}

// TestRelayNotifierScrubsAutoFixIntentAndFailsClosed verifies that both
// HTTPRelayNotifier and NewServer's ScrubbingRelayNotifier scrub AutoFixIntent
// before JSON marshaling and HMAC signing, withhold secret-bearing paths, and
// abort fail-closed without sending any HTTP request when scrubbing fails.
func TestRelayNotifierScrubsAutoFixIntentAndFailsClosed(t *testing.T) {
	awsKey, ghpTok, antKey, stripeKey := seededTestSecrets()
	allSecrets := []string{awsKey, ghpTok, antKey, stripeKey}

	rawIntent := AutoFixIntent{
		Schema:           AutoFixIntentSchema,
		Owner:            "acme",
		Repo:             "widget",
		PullNumber:       42,
		BaseSHA:          testBaseSHA,
		HeadSHA:          testHeadSHA,
		HeadRef:          "feat/" + stripeKey,
		CheckRunName:     CheckRunName,
		Conclusion:       "failure",
		BlockingFindings: 2,
		Findings: []AutoFixFindingSummary{
			{
				Path:     "pkg/" + awsKey + "/leak.go",
				Line:     12,
				GapType:  "stub_or_placeholder",
				Severity: "high",
				Blocking: true,
				Message:  "leaked token " + ghpTok + " in finding",
			},
			{
				Path:     "pkg/clean/service.go",
				Line:     42,
				GapType:  "stub_or_placeholder",
				Severity: "high",
				Blocking: true,
				Message:  "secret " + antKey + " in clean path finding",
			},
		},
		GeneratedAt: "2026-01-01T00:00:00Z",
	}

	t.Run("http_relay_notifier_scrubs_and_signs_redacted_json", func(t *testing.T) {
		var receivedBody []byte
		var receivedIntent AutoFixIntent
		calls := 0
		relaySrv := newTestRelayServer(t, func(w http.ResponseWriter, r *http.Request, body []byte) {
			calls++
			receivedBody = body
			ts := r.Header.Get(HeaderAppTimestamp)
			sig := r.Header.Get(HeaderAppSignature)
			if !VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, ts, body, sig) {
				t.Errorf("invalid HMAC signature over redacted AutoFixIntent payload")
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			if err := json.Unmarshal(body, &receivedIntent); err != nil {
				t.Errorf("unmarshal redacted intent: %v", err)
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			w.WriteHeader(http.StatusAccepted)
		})
		defer relaySrv.Close()

		notifier := &HTTPRelayNotifier{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
			Scrubber:     &redact.Scrubber{},
		}
		if err := notifier.NotifyAutoFixIntent(context.Background(), rawIntent); err != nil {
			t.Fatalf("NotifyAutoFixIntent failed: %v", err)
		}
		if calls != 1 {
			t.Fatalf("expected 1 HTTP POST, got %d", calls)
		}
		for _, secret := range allSecrets {
			if strings.Contains(string(receivedBody), secret) {
				t.Errorf("relay POST body leaked secret %q: %s", secret, string(receivedBody))
			}
		}
		if len(receivedIntent.Findings) != 2 {
			t.Fatalf("expected 2 findings, got %d", len(receivedIntent.Findings))
		}
		if receivedIntent.Findings[0].Path != "" {
			t.Errorf("expected secret-bearing finding path to be withheld, got %q", receivedIntent.Findings[0].Path)
		}
		if receivedIntent.Findings[1].Path != "pkg/clean/service.go" {
			t.Errorf("expected clean finding path to survive, got %q", receivedIntent.Findings[1].Path)
		}
		if !strings.Contains(receivedIntent.HeadRef, "[REDACTED") {
			t.Errorf("expected redacted HeadRef, got %q", receivedIntent.HeadRef)
		}
	})

	t.Run("http_relay_notifier_fails_closed_on_scrubber_error", func(t *testing.T) {
		calls := 0
		relaySrv := newTestRelayServer(t, func(w http.ResponseWriter, _ *http.Request, _ []byte) {
			calls++
			w.WriteHeader(http.StatusAccepted)
		})
		defer relaySrv.Close()

		notifier := &HTTPRelayNotifier{
			BaseURL:      relaySrv.URL,
			ServiceToken: testAppSecret,
			Scrubber:     &redact.Scrubber{RequireBinary: true}, // nil Client -> fails closed
		}
		err := notifier.NotifyAutoFixIntent(context.Background(), rawIntent)
		if err == nil {
			t.Fatalf("expected NotifyAutoFixIntent to fail closed when scrubber fails")
		}
		if calls != 0 {
			t.Fatalf("expected 0 HTTP POSTs when scrubbing fails, got %d", calls)
		}
		for _, secret := range allSecrets {
			if strings.Contains(err.Error(), secret) {
				t.Errorf("scrubber error leaked secret %q: %v", secret, err)
			}
		}
	})

	t.Run("new_server_wraps_notifier_in_scrubbing_relay_notifier", func(t *testing.T) {
		inner := &recordingRelayNotifier{}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        &fakeGitHub{},
			Notifier:      inner,
			Scrubber:      &redact.Scrubber{},
		})
		defer srv.Shutdown(context.Background())

		if _, ok := srv.cfg.Notifier.(*ScrubbingRelayNotifier); !ok {
			t.Fatalf("expected NewServer to wrap Notifier in *ScrubbingRelayNotifier, got %T", srv.cfg.Notifier)
		}
		if err := srv.cfg.Notifier.NotifyAutoFixIntent(context.Background(), rawIntent); err != nil {
			t.Fatalf("ScrubbingRelayNotifier.NotifyAutoFixIntent failed: %v", err)
		}
		if len(inner.calls) != 1 {
			t.Fatalf("expected 1 delegated call, got %d", len(inner.calls))
		}
		encoded, _ := json.Marshal(inner.calls[0])
		for _, secret := range allSecrets {
			if strings.Contains(string(encoded), secret) {
				t.Errorf("ScrubbingRelayNotifier leaked secret %q to Inner: %s", secret, string(encoded))
			}
		}
	})

	t.Run("scrubbing_relay_notifier_aborts_on_crashing_dcredact", func(t *testing.T) {
		if runtime.GOOS == "windows" {
			t.Skip("shell script fake dcredact requires unix")
		}
		crashBin := filepath.Join(t.TempDir(), "dcredact")
		script := "#!/bin/sh\necho 'RAW_CRASH_SECRET_" + awsKey + "'\nexit 1\n"
		if err := os.WriteFile(crashBin, []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
		inner := &recordingRelayNotifier{}
		wrapped := &ScrubbingRelayNotifier{
			Inner:    inner,
			Scrubber: &redact.Scrubber{Client: redact.New(crashBin), RequireBinary: true},
		}
		err := wrapped.NotifyAutoFixIntent(context.Background(), rawIntent)
		if err == nil {
			t.Fatalf("expected ScrubbingRelayNotifier to fail closed on crashing dcredact")
		}
		if len(inner.calls) != 0 {
			t.Fatalf("expected 0 delegated calls on scrubber failure, got %d", len(inner.calls))
		}
		for _, secret := range append(allSecrets, "RAW_CRASH_SECRET") {
			if strings.Contains(err.Error(), secret) {
				t.Errorf("crashing dcredact error leaked %q: %v", secret, err)
			}
		}
	})
}
