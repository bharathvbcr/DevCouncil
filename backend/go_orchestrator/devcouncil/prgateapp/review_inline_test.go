package prgateapp

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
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
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

type fakeSuiteRunnerWithSlice struct {
	mu       sync.Mutex
	lastReq  RunRequest
	suite    SuiteResult
	suiteErr error
}

func (f *fakeSuiteRunnerWithSlice) Run(_ context.Context, req RunRequest) (prgate.Report, error) {
	f.mu.Lock()
	f.lastReq = req
	f.mu.Unlock()
	if f.suiteErr != nil {
		return prgate.Report{}, f.suiteErr
	}
	return f.suite.PRGate, f.suite.PRGateErr
}

func (f *fakeSuiteRunnerWithSlice) RunSuite(_ context.Context, req RunRequest) (SuiteResult, error) {
	f.mu.Lock()
	f.lastReq = req
	f.mu.Unlock()
	return f.suite, f.suiteErr
}

type fakeManviReviewer struct {
	mu      sync.Mutex
	calls   int
	lastReq ManviReviewRequest
	res     ManviReviewResult
	err     error
}

func (f *fakeManviReviewer) ReviewPR(_ context.Context, req ManviReviewRequest) (ManviReviewResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls++
	f.lastReq = req
	if f.err != nil {
		return ManviReviewResult{}, f.err
	}
	return f.res, nil
}

func makeSignedTestReviewRecord(t *testing.T, keyID string, priv ed25519.PrivateKey, findings []dc.ReviewFinding) dc.ReviewRecord {
	t.Helper()
	rubricSum := sha256.Sum256([]byte("rubric-v1"))
	critSum := sha256.Sum256([]byte("criterion-v1"))
	treeSum := sha256.Sum256([]byte("tree-v1"))
	rec := dc.ReviewRecord{
		Schema:                dc.ReviewRecordSchema,
		TaskID:                "pr-42",
		AcceptanceCriterionID: "ac-review-1",
		SubjectHash:           "tree-sha256:" + hex.EncodeToString(treeSum[:]),
		CriterionSHA256:       hex.EncodeToString(critSum[:]),
		Harness:               "manvi/work.review.pr",
		Rubric: dc.ReviewRubric{
			Path:   ".devcouncil/pr_review_rubric.md",
			SHA256: hex.EncodeToString(rubricSum[:]),
		},
		Isolation: dc.ReviewIsolation{
			Probe:  dc.IsolationPassed,
			Detail: "fresh context verified",
		},
		Reviewers: []dc.ReviewerRun{
			{ID: "rev-1", Persona: "correctness", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
			{ID: "rev-2", Persona: "security", Model: "claude-sonnet", Status: dc.ReviewerCompleted},
		},
		Findings: findings,
	}
	if priv != nil {
		if err := rec.Sign(keyID, priv); err != nil {
			t.Fatalf("sign ReviewRecord: %v", err)
		}
	}
	return rec
}

func TestHTTPGitHubClientCreateInstallationTokenPullRequestsPermission(t *testing.T) {
	priv, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}

	for _, tc := range []struct {
		name                string
		enableInlineReviews bool
		wantPRPerm          string
	}{
		{name: "default read-only pull_requests", enableInlineReviews: false, wantPRPerm: "read"},
		{name: "inline reviews enabled escalates to write", enableInlineReviews: true, wantPRPerm: "write"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var gotPerms map[string]string
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var body struct {
					Permissions map[string]string `json:"permissions"`
				}
				if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
					t.Errorf("decode body: %v", err)
				}
				gotPerms = body.Permissions
				w.Header().Set("Content-Type", "application/json")
				_, _ = w.Write([]byte(`{"token":"ghs_test_perm_token"}`))
			}))
			defer srv.Close()

			client := &HTTPGitHubClient{
				AppID:               "12345",
				PrivateKey:          priv,
				APIBase:             srv.URL,
				EnableInlineReviews: tc.enableInlineReviews,
			}
			tok, err := client.CreateInstallationToken(context.Background(), 99, "widget")
			if err != nil {
				t.Fatalf("CreateInstallationToken: %v", err)
			}
			if tok != "ghs_test_perm_token" {
				t.Fatalf("unexpected token %q", tok)
			}
			if gotPerms["contents"] != "read" || gotPerms["checks"] != "write" || gotPerms["pull_requests"] != tc.wantPRPerm {
				t.Fatalf("unexpected permissions: %+v (want pull_requests=%s)", gotPerms, tc.wantPRPerm)
			}
		})
	}
}

func TestHTTPGitHubClientCreatePullRequestReview(t *testing.T) {
	var (
		gotMethod string
		gotPath   string
		gotAuth   string
		gotReq    PullRequestReviewRequest
	)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotMethod = r.Method
		gotPath = r.URL.Path
		gotAuth = r.Header.Get("Authorization")
		if err := json.NewDecoder(r.Body).Decode(&gotReq); err != nil {
			t.Errorf("decode review request: %v", err)
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"id":9001,"html_url":"https://github.com/acme/widget/pull/42#pullrequestreview-9001","state":"COMMENTED"}`))
	}))
	defer srv.Close()

	client := &HTTPGitHubClient{APIBase: srv.URL}
	resp, err := client.CreatePullRequestReview(context.Background(), "ghs_tok", "acme", "widget", 42, PullRequestReviewRequest{
		CommitID: testHeadSHA,
		Body:     "Review summary",
		Event:    "COMMENT",
		Comments: []PullRequestReviewComment{
			{Path: "pkg/api.go", Line: 42, Side: "RIGHT", Body: "Signature changed"},
		},
	})
	if err != nil {
		t.Fatalf("CreatePullRequestReview: %v", err)
	}
	if gotMethod != http.MethodPost || gotPath != "/repos/acme/widget/pulls/42/reviews" {
		t.Fatalf("unexpected request %s %s", gotMethod, gotPath)
	}
	if gotAuth != "Bearer ghs_tok" {
		t.Fatalf("unexpected Authorization header %q", gotAuth)
	}
	if resp.ID != 9001 || resp.State != "COMMENTED" {
		t.Fatalf("unexpected response %+v", resp)
	}
	if len(gotReq.Comments) != 1 || gotReq.Comments[0].Path != "pkg/api.go" || gotReq.Comments[0].Line != 42 {
		t.Fatalf("unexpected comments payload: %+v", gotReq.Comments)
	}
}

func TestServerSignedManviReviewAndInlineComments(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}
	trusted, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{"manvi-k1": pub})
	if err != nil {
		t.Fatalf("NewReviewSigners: %v", err)
	}

	rawToken := "ghp_1234567890abcdefghij1234567890"
	slice := &InternalReviewSlice{
		Owner:      "acme",
		Repo:       "widget",
		PullNumber: 42,
		BaseSHA:    testBaseSHA,
		HeadSHA:    testHeadSHA,
		Slice: &devmap.SlicePRResult{
			Change:  testBaseSHA + ".." + testHeadSHA,
			HeadSHA: testHeadSHA,
			Hunks: []devmap.SliceHunk{
				{
					FilePath: "pkg/api.go",
					OldStart: 40,
					OldLines: 4,
					NewStart: 40,
					NewLines: 6,
					Header:   "@@ -40,4 +40,6 @@",
					Patch:    " func Charge() {\n+  // line 41\n+  // line 42 token=" + rawToken + "\n+  // line 43\n+  // line 44\n+  // line 45\n }",
				},
				{
					FilePath: ".env.production",
					OldStart: 1,
					OldLines: 1,
					NewStart: 1,
					NewLines: 2,
					Header:   "@@ -1,1 +1,2 @@",
					Patch:    "+SECRET_PROD_VALUE=super-secret-do-not-egress",
				},
			},
			Symbols: []devmap.SliceSymbol{
				{
					QualifiedName: "pkg/api.go::Charge",
					FilePath:      "pkg/api.go",
					StartLine:     40,
					EndLine:       46,
					Body:          "func Charge() { /* " + rawToken + " */ }",
				},
			},
		},
	}

	rec := makeSignedTestReviewRecord(t, "manvi-k1", priv, []dc.ReviewFinding{
		{
			ID:         "f-in-diff",
			Severity:   dc.SeverityMajor,
			Summary:    "Unhandled error near token " + rawToken,
			Location:   "pkg/api.go:42",
			Resolution: dc.ResolutionOpen,
		},
		{
			ID:         "f-non-diff",
			Severity:   dc.SeverityNit,
			Summary:    "Consider updating README docs",
			Location:   "pkg/other.go:10",
			Resolution: dc.ResolutionOpen,
		},
		{
			ID:         "f-secret-path",
			Severity:   dc.SeverityMajor,
			Summary:    "Secret env file touched",
			Location:   ".env.production:2",
			Resolution: dc.ResolutionOpen,
		},
	})

	runner := &fakeSuiteRunnerWithSlice{
		suite: SuiteResult{
			PRGate: prgate.Report{
				Schema:   prgate.SchemaVersion,
				Outcome:  prgate.OutcomeFailure,
				ExitCode: prgate.ExitFail,
				Summary:  prgate.SummaryCounts{ChangedFiles: 1, BlockingFindings: 1},
				Findings: []prgate.FindingItem{
					{
						ID:              "bc-1",
						GapType:         "breaking_change",
						Severity:        "blocking",
						Blocking:        true,
						Path:            "pkg/api.go",
						Line:            45,
						Symbol:          "pkg/api.go::Charge",
						Callers:         []string{"pkg/checkout.go:18"},
						EvidenceSummary: "signature changed; broken_callers=1",
					},
				},
			},
			Verify:      VerifyReport{Verdict: VerifyVerdictFailed, Passed: false},
			Dedup:       DedupReport{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA},
			ReviewSlice: slice,
		},
	}
	reviewer := &fakeManviReviewer{
		res: ManviReviewResult{
			OK:              true,
			ReviewRecord:    rec,
			Summary:         "Found 1 major issue in pkg/api.go and 1 non-diff note.",
			ReviewedHeadSHA: testHeadSHA,
		},
	}
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		PRReview: &PRReviewConfig{
			Enabled:              true,
			PublishInlineReviews: true,
			ConsentedRepos:       []string{"acme/widget"},
			Reviewer:             reviewer,
			TrustedSigners:       trusted,
			BudgetEnvelope:       PRReviewBudgetEnvelope{MaxSpendNanoUSD: 50_000_000},
		},
		WorkerCount: 1,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	payload := makePRPayload(t, false, "public")
	recHTTP := postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), "deliv-review-1", "pull_request")
	if recHTTP.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d: %s", recHTTP.Code, recHTTP.Body.String())
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}

	// Verify runner was asked for review slice.
	if !runner.lastReq.IncludeReviewSlice {
		t.Fatal("expected IncludeReviewSlice=true for consented repo")
	}

	// Verify Manvi request was redacted and secret path withheld.
	if reviewer.calls != 1 {
		t.Fatalf("expected 1 Manvi ReviewPR call, got %d", reviewer.calls)
	}
	if strings.Contains(reviewer.lastReq.Diff, rawToken) {
		t.Fatalf("raw token leaked into ManviReviewRequest.Diff: %q", reviewer.lastReq.Diff)
	}
	if strings.Contains(reviewer.lastReq.Diff, ".env.production") || strings.Contains(reviewer.lastReq.Diff, "SECRET_PROD_VALUE") {
		t.Fatalf("secret path leaked into ManviReviewRequest.Diff: %q", reviewer.lastReq.Diff)
	}

	// Verify inline GitHub PR review was posted with proper anchoring and scrubbing.
	reviews := gh.postedReviews()
	if len(reviews) != 1 {
		t.Fatalf("expected 1 posted PR review, got %d", len(reviews))
	}
	rev := reviews[0]
	if rev.CommitID != testHeadSHA {
		t.Fatalf("expected CommitID=%s, got %s", testHeadSHA, rev.CommitID)
	}
	// Expect 2 inline comments: pkg/api.go:42 (manvi-review) and pkg/api.go:45 (devmap/breaking_change).
	if len(rev.Comments) != 2 {
		t.Fatalf("expected 2 inline comments, got %d: %+v", len(rev.Comments), rev.Comments)
	}
	for _, c := range rev.Comments {
		if strings.Contains(c.Body, rawToken) {
			t.Fatalf("raw token leaked into inline comment: %q", c.Body)
		}
		if c.Path == ".env.production" || c.Path == "pkg/other.go" {
			t.Fatalf("unexpected inline comment on non-diff or secret path: %+v", c)
		}
	}
	if strings.Contains(rev.Body, rawToken) || strings.Contains(rev.Body, ".env.production") {
		t.Fatalf("raw token or secret path leaked into review body: %s", rev.Body)
	}
	if !strings.Contains(rev.Body, "pkg/other.go:10") {
		t.Fatalf("expected non-diff finding pkg/other.go:10 in review body:\n%s", rev.Body)
	}
	if !strings.Contains(rev.Body, policy.WithheldSecretPath) {
		t.Fatalf("expected withheld secret path marker in review body:\n%s", rev.Body)
	}
}

func TestServerPRReviewRequiresExplicitConsent(t *testing.T) {
	pub, _, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}
	trusted, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{"manvi-k1": pub})
	if err != nil {
		t.Fatalf("NewReviewSigners: %v", err)
	}

	runner := &fakeSuiteRunnerWithSlice{
		suite: SuiteResult{
			PRGate: prgate.Report{Schema: prgate.SchemaVersion, Outcome: prgate.OutcomeSuccess, ExitCode: prgate.ExitPass},
			Verify: VerifyReport{Verdict: VerifyVerdictPassed, Passed: true},
			Dedup:  DedupReport{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA},
		},
	}
	reviewer := &fakeManviReviewer{}
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		PRReview: &PRReviewConfig{
			Enabled:              true,
			PublishInlineReviews: true,
			ConsentedRepos:       []string{"acme/other-consented-repo"},
			Reviewer:             reviewer,
			TrustedSigners:       trusted,
		},
		WorkerCount: 1,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	payload := makePRPayload(t, false, "public")
	recHTTP := postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), "deliv-no-consent", "pull_request")
	if recHTTP.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", recHTTP.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}

	if runner.lastReq.IncludeReviewSlice {
		t.Fatal("IncludeReviewSlice must be false when repository has not consented")
	}
	if reviewer.calls != 0 {
		t.Fatalf("expected 0 Manvi calls without consent, got %d", reviewer.calls)
	}
	if len(gh.postedReviews()) != 0 {
		t.Fatalf("expected 0 posted reviews without consent, got %d", len(gh.postedReviews()))
	}
	completed := gh.allCompletedCheckRuns()
	if completed[CheckRunName].Conclusion != "success" {
		t.Fatalf("expected pr-gate success for unconsented clean PR, got %q", completed[CheckRunName].Conclusion)
	}
}

func TestServerPRReviewFailsClosedOnInvalidOrTamperedSignatureOrErrors(t *testing.T) {
	pubTrusted, privTrusted, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate trusted key: %v", err)
	}
	_, privUntrusted, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate untrusted key: %v", err)
	}
	trusted, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{"manvi-k1": pubTrusted})
	if err != nil {
		t.Fatalf("NewReviewSigners: %v", err)
	}

	makeSlice := func() *InternalReviewSlice {
		return &InternalReviewSlice{
			Owner:      "acme",
			Repo:       "widget",
			PullNumber: 42,
			BaseSHA:    testBaseSHA,
			HeadSHA:    testHeadSHA,
			Slice: &devmap.SlicePRResult{
				Change:  testBaseSHA + ".." + testHeadSHA,
				HeadSHA: testHeadSHA,
				Hunks: []devmap.SliceHunk{
					{FilePath: "pkg/api.go", OldStart: 1, OldLines: 1, NewStart: 1, NewLines: 2, Header: "@@ -1,1 +1,2 @@", Patch: "+line"},
				},
			},
		}
	}

	tamperedRec := makeSignedTestReviewRecord(t, "manvi-k1", privTrusted, []dc.ReviewFinding{
		{ID: "f1", Severity: dc.SeverityNit, Summary: "original summary", Location: "pkg/api.go:1", Resolution: dc.ResolutionOpen},
	})
	tamperedRec.Findings[0].Summary = "tampered summary after signing"

	cases := []struct {
		name     string
		reviewer *fakeManviReviewer
		scrubber *redact.Scrubber
	}{
		{
			name: "unsigned record fails closed",
			reviewer: &fakeManviReviewer{
				res: ManviReviewResult{
					OK:              true,
					ReviewRecord:    makeSignedTestReviewRecord(t, "manvi-k1", nil, nil),
					ReviewedHeadSHA: testHeadSHA,
				},
			},
		},
		{
			name: "untrusted signer key fails closed",
			reviewer: &fakeManviReviewer{
				res: ManviReviewResult{
					OK:              true,
					ReviewRecord:    makeSignedTestReviewRecord(t, "rogue-key", privUntrusted, nil),
					ReviewedHeadSHA: testHeadSHA,
				},
			},
		},
		{
			name: "tampered signature fails closed",
			reviewer: &fakeManviReviewer{
				res: ManviReviewResult{
					OK:              true,
					ReviewRecord:    tamperedRec,
					ReviewedHeadSHA: testHeadSHA,
				},
			},
		},
		{
			name: "work.review.pr error fails closed",
			reviewer: &fakeManviReviewer{
				err: errors.New("manvi upstream timeout"),
			},
		},
		{
			name: "egress scrub failure fails closed",
			reviewer: &fakeManviReviewer{
				res: ManviReviewResult{
					OK:              true,
					ReviewRecord:    makeSignedTestReviewRecord(t, "manvi-k1", privTrusted, nil),
					ReviewedHeadSHA: testHeadSHA,
				},
			},
			scrubber: &redact.Scrubber{
				Client:        redact.New("/nonexistent/dcredact-binary-fail-closed"),
				RequireBinary: true,
			},
		},
	}

	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			runner := &fakeSuiteRunnerWithSlice{
				suite: SuiteResult{
					PRGate:      prgate.Report{Schema: prgate.SchemaVersion, Outcome: prgate.OutcomeSuccess, ExitCode: prgate.ExitPass},
					Verify:      VerifyReport{Verdict: VerifyVerdictPassed, Passed: true},
					Dedup:       DedupReport{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA},
					ReviewSlice: makeSlice(),
				},
			}
			gh := &fakeGitHub{}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Runner:        runner,
				Scrubber:      tc.scrubber,
				PRReview: &PRReviewConfig{
					Enabled:              true,
					PublishInlineReviews: true,
					ConsentedRepos:       []string{"acme/widget"},
					Reviewer:             tc.reviewer,
					TrustedSigners:       trusted,
				},
				WorkerCount: 1,
			})
			defer func() { _ = srv.Shutdown(context.Background()) }()

			payload := makePRPayload(t, false, "public")
			recHTTP := postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), "deliv-fail-closed-"+string(rune('a'+i)), "pull_request")
			if recHTTP.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d", recHTTP.Code)
			}
			if err := srv.WaitIdle(context.Background()); err != nil {
				t.Fatalf("WaitIdle: %v", err)
			}

			completed := gh.allCompletedCheckRuns()
			if completed[CheckRunName].Conclusion != "failure" {
				t.Fatalf("expected fail-closed conclusion=failure, got %q", completed[CheckRunName].Conclusion)
			}
			if len(gh.postedReviews()) != 0 {
				t.Fatalf("expected 0 posted reviews on fail-closed error, got %d", len(gh.postedReviews()))
			}
		})
	}
}

func TestCLIRunnerRunSuiteRunsVerifyOnceAndSupportsReviewSlice(t *testing.T) {
	fix := newGitHTTPFixture(t, "ghs_test_runner_tok")
	baseSHA := fix.commitFile("a.go", "package p\nfunc A() {}\n", "base")
	headSHA := fix.commitFile("a.go", "package p\nfunc A(x int) {}\n", "head")
	runGit(t, fix.workDir, "push", "--quiet", fix.bareDir, "main:refs/heads/main")

	tmp := t.TempDir()

	// Stub dcverify that increments a counter file each time it is invoked.
	dcverifyCountFile := filepath.Join(tmp, "dcverify_count.txt")
	dcverifyStub := filepath.Join(tmp, "dcverify-stub.sh")
	if err := os.WriteFile(dcverifyStub, []byte("#!/bin/sh\necho 1 >> "+dcverifyCountFile+"\nexit 0\n"), 0o755); err != nil {
		t.Fatalf("write dcverify stub: %v", err)
	}

	// Stub devcouncil that invokes --dcverify once (simulating `devcouncil pr-gate`'s
	// single verify.RunRange call) and emits a valid prgate.Report JSON to --json-out.
	devcouncilStub := filepath.Join(tmp, "devcouncil-stub.sh")
	dcScript := `#!/bin/sh
json_out=""
dcverify_bin=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --json-out) json_out="$2"; shift 2 ;;
    --dcverify) dcverify_bin="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ -n "$dcverify_bin" ]; then
  "$dcverify_bin" >/dev/null 2>&1 || true
fi
cat > "$json_out" <<'EOF'
{
  "schema_version": "devcouncil.pr_gate/v1",
  "mode": "enforce",
  "outcome": "success",
  "exit_code": 0,
  "gates_run": ["dcverify", "secret_scan"],
  "summary": {"changed_files": 1, "blocking_findings": 0, "advisory_findings": 0, "degraded": 0},
  "findings": []
}
EOF
exit 0
`
	if err := os.WriteFile(devcouncilStub, []byte(dcScript), 0o755); err != nil {
		t.Fatalf("write devcouncil stub: %v", err)
	}

	// Stub devmap supporting `status --json` and `slice-pr --json`.
	devmapStub := filepath.Join(tmp, "devmap-stub.sh")
	dmScript := `#!/bin/sh
case "$*" in
  *status*)
    cat <<'EOF'
{"db_path":"/tmp/devmap.sqlite","generation_id":7,"host_contract_version":2,"schema_relation":"current","reader_ready":true,"query_ready":true,"capabilities":{"slice_pr":true}}
EOF
    exit 0
    ;;
  *slice-pr*)
    cat <<'EOF'
{
  "change": "` + baseSHA + `..` + headSHA + `",
  "head_sha": "` + headSHA + `",
  "budget": 8000,
  "depth": 2,
  "max_hunks": 100,
  "resolution": "indexed",
  "shown": 1,
  "total": 1,
  "hidden": 0,
  "truncated": false,
  "tokens_used": 25,
  "complete": true,
  "hunks": [{"file_path":"a.go","old_start":1,"old_lines":2,"new_start":1,"new_lines":2,"deletion_only":false,"header":"@@ -1,2 +1,2 @@","patch":" package p\n-func A() {}\n+func A(x int) {}","tokens":10}],
  "symbols": [],
  "callers": [],
  "callees": [],
  "unattributed": [],
  "unavailable": []
}
EOF
    exit 0
    ;;
esac
exit 0
`
	if err := os.WriteFile(devmapStub, []byte(dmScript), 0o755); err != nil {
		t.Fatalf("write devmap stub: %v", err)
	}

	runner := &CLIRunner{
		DevCouncilBin: devcouncilStub,
		DevMapBin:     devmapStub,
		DCVerifyBin:   dcverifyStub,
		BuildIndex:    false,
		Timeout:       30 * time.Second,
	}
	res, err := runner.RunSuite(context.Background(), RunRequest{
		Owner:              "acme",
		Repo:               "widget",
		CloneURL:           fix.cloneURL,
		InstallToken:       "ghs_test_runner_tok",
		BaseRef:            "main",
		BaseSHA:            baseSHA,
		HeadSHA:            headSHA,
		PullNumber:         42,
		EventType:          "pull_request",
		IncludeReviewSlice: true,
	})
	if err != nil {
		t.Fatalf("RunSuite: %v", err)
	}
	if res.PRGateErr != nil {
		t.Fatalf("PRGateErr: %v", res.PRGateErr)
	}
	if res.Verify.Verdict != VerifyVerdictPassed || !res.Verify.Passed {
		t.Fatalf("expected derived VerifyReport passed, got %+v", res.Verify)
	}

	// Verify dcverify was invoked EXACTLY ONCE (no redundant runManviVerifyStage).
	countBytes, err := os.ReadFile(dcverifyCountFile)
	if err != nil {
		t.Fatalf("read dcverify count file: %v", err)
	}
	lines := strings.Split(strings.TrimSpace(string(countBytes)), "\n")
	if len(lines) != 1 {
		t.Fatalf("expected dcverify to execute exactly once per PR, got %d invocations", len(lines))
	}

	// Verify ReviewSlice was collected on the same ephemeral checkout.
	if res.ReviewSliceErr != nil {
		t.Fatalf("ReviewSliceErr: %v", res.ReviewSliceErr)
	}
	if res.ReviewSlice == nil || res.ReviewSlice.Slice == nil || len(res.ReviewSlice.Slice.Hunks) != 1 {
		t.Fatalf("expected populated ReviewSlice with 1 hunk, got %+v", res.ReviewSlice)
	}

	// Privacy invariant: SuiteResult JSON must NEVER serialize InternalReviewSlice.
	encoded, err := json.Marshal(res)
	if err != nil {
		t.Fatalf("marshal SuiteResult: %v", err)
	}
	if strings.Contains(string(encoded), "ReviewSlice") || strings.Contains(string(encoded), "func A(x int)") {
		t.Fatalf("SuiteResult JSON leaked InternalReviewSlice: %s", string(encoded))
	}
}
