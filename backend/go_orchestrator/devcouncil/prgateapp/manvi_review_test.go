package prgateapp

import (
	"bufio"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"io"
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
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func makeSignedPRReviewResult(t *testing.T, headSHA, summary string, comments []PRInlineComment, autoFix *PRAutoFixResult) PRReviewResult {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}
	rubricSum := sha256.Sum256([]byte("test rubric"))
	critSum := sha256.Sum256([]byte("pr-review:" + testBaseSHA + ".." + headSHA))
	subjSum := sha256.Sum256([]byte(headSHA))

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
			Detail: "isolated single-turn read-only personas",
		},
		Reviewers: []dc.ReviewerRun{
			{ID: "security-auditor-1", Persona: "security-auditor", Model: "bedrock-flex", Status: dc.ReviewerCompleted},
			{ID: "correctness-reviewer-1", Persona: "correctness-reviewer", Model: "bedrock-flex", Status: dc.ReviewerCompleted},
		},
	}
	if err := rec.Sign("manvi-test-key", priv); err != nil {
		t.Fatalf("sign review record: %v", err)
	}
	return PRReviewResult{
		OK:               true,
		ReviewRecord:     rec,
		SigningPublicKey: base64.StdEncoding.EncodeToString(pub),
		Comments:         comments,
		Summary:          summary,
		ReviewedHeadSHA:  headSHA,
		FilesReviewed:    []string{"pkg/billing/calc.go"},
		Budget: PRReviewBudgetSummary{
			CeilingNanoUSD: 500_000_000,
			SettledNanoUSD: 12_000_000,
			SettledCalls:   2,
			InputTokens:    800,
			OutputTokens:   200,
			InferenceTier:  "flex",
		},
		AutoFix: autoFix,
	}
}

type fakeReviewBudget struct {
	mu    sync.Mutex
	calls []ReviewBudgetRequest
	env   PRReviewBudgetEnvelope
	err   error
}

func (f *fakeReviewBudget) FetchReviewBudget(_ context.Context, req ReviewBudgetRequest) (PRReviewBudgetEnvelope, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.env, f.err
}

type fakeManvi struct {
	mu     sync.Mutex
	calls  []PRReviewParams
	result PRReviewResult
	err    error
}

func (f *fakeManvi) ReviewPR(_ context.Context, params PRReviewParams) (PRReviewResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, params)
	return f.result, f.err
}

type fakeWorkspaceRunner struct {
	mu           sync.Mutex
	runCalls     []RunRequest
	pushCalls    []AutoFixPushRequest
	report       prgate.Report
	repoDir      string
	pushedSHA    string
	pushErr      error
}

func (f *fakeWorkspaceRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	return f.RunWithWorkspace(ctx, req, nil)
}

func (f *fakeWorkspaceRunner) RunWithWorkspace(ctx context.Context, req RunRequest, afterGate func(ctx context.Context, repoDir string, report prgate.Report) error) (prgate.Report, error) {
	f.mu.Lock()
	f.runCalls = append(f.runCalls, req)
	rep := f.report
	dir := f.repoDir
	if dir == "" {
		dir = "/tmp/fake-checkout"
	}
	f.mu.Unlock()
	if afterGate != nil {
		_ = afterGate(ctx, dir, rep)
	}
	return rep, nil
}

func (f *fakeWorkspaceRunner) ApplyAndPushAutoFix(_ context.Context, req AutoFixPushRequest) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.pushCalls = append(f.pushCalls, req)
	if f.pushErr != nil {
		return "", f.pushErr
	}
	if f.pushedSHA != "" {
		return f.pushedSHA, nil
	}
	return "3333333333333333333333333333333333333333", nil
}

func makeIssueCommentPayload(t *testing.T, body, assoc, userLogin, userType string, isPR, private bool) []byte {
	t.Helper()
	var prRef *IssuePullRequestRef
	if isPR {
		prRef = &IssuePullRequestRef{URL: "https://api.github.com/repos/acme/widget/pulls/42"}
	}
	vis := "public"
	if private {
		vis = "private"
	}
	ev := IssueCommentEvent{
		Action: "created",
		Issue: IssueBody{
			Number:      42,
			State:       "open",
			Title:       "Fix billing calc",
			PullRequest: prRef,
		},
		Comment: CommentBody{
			ID:                901,
			Body:              body,
			AuthorAssociation: assoc,
			User: CommentAuthor{
				ID:    55,
				Login: userLogin,
				Type:  userType,
			},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    private,
			Visibility: vis,
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 777},
	}
	raw, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal issue_comment payload: %v", err)
	}
	return raw
}

func TestManviClientStdioCorrelationAndZeroSecretLeakage(t *testing.T) {
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_leak_check")
	t.Setenv("GITPULSE_PR_GATE_APP_SECRET", "relay_leak_check")
	t.Setenv("DEVCOUNCIL_APP_PRIVATE_KEY_FILE", "/etc/secret.pem")
	t.Setenv("GITHUB_TOKEN", "ghs_leak_check")
	t.Setenv("GH_TOKEN", "ghp_leak_check")
	t.Setenv("AWS_REGION", "us-east-1")

	checkoutDir := t.TempDir()
	binDir := t.TempDir()
	envDumpPath := filepath.Join(binDir, "env.txt")
	signed := makeSignedPRReviewResult(t, testHeadSHA, "Reviewed over stdio", nil, nil)
	signedJSON, err := json.Marshal(signed)
	if err != nil {
		t.Fatalf("marshal signed result: %v", err)
	}
	resultFile := filepath.Join(binDir, "result.json")
	if err := os.WriteFile(resultFile, signedJSON, 0o600); err != nil {
		t.Fatalf("write result json: %v", err)
	}

	fakeManviPath := filepath.Join(binDir, "manvi")
	script := fmt.Sprintf(`#!/bin/sh
set -eu
env > %q
while IFS= read -r line; do
  id=$(printf '%%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  op=$(printf '%%s' "$line" | sed -n 's/.*"op":"\([^"]*\)".*/\1/p')
  if [ "$op" = "hello" ]; then
    printf '{"id":"%%s","ok":true,"result":{"protocol":1,"ops":["work.review.pr"]}}\n' "$id"
  elif [ "$op" = "work.review.pr" ]; then
    printf '{"id":"%%s","ok":true,"result":' "$id"
    cat %q
    printf '}\n'
  fi
done
`, envDumpPath, resultFile)
	if err := os.WriteFile(fakeManviPath, []byte(script), 0o700); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	client := &ManviClient{
		Binary:  fakeManviPath,
		Timeout: 10 * time.Second,
	}

	// Zero budget must be refused before spawning manvi.
	if _, err := client.ReviewPR(context.Background(), PRReviewParams{
		CheckoutPath: checkoutDir,
		BaseSHA:      testBaseSHA,
		HeadSHA:      testHeadSHA,
	}); err == nil {
		t.Fatal("expected unbudgeted ReviewPR call to be refused")
	}

	// Binary inside untrusted checkout must be refused.
	insideBin := filepath.Join(checkoutDir, "manvi")
	_ = os.WriteFile(insideBin, []byte("#!/bin/sh\nexit 0\n"), 0o700)
	badClient := &ManviClient{Binary: insideBin}
	if _, err := badClient.ReviewPR(context.Background(), PRReviewParams{
		CheckoutPath:   checkoutDir,
		BaseSHA:        testBaseSHA,
		HeadSHA:        testHeadSHA,
		BudgetEnvelope: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 1000},
	}); err == nil {
		t.Fatal("expected manvi binary inside checkout directory to be refused")
	}

	res, err := client.ReviewPR(context.Background(), PRReviewParams{
		CheckoutPath:   checkoutDir,
		BaseSHA:        testBaseSHA,
		HeadSHA:        testHeadSHA,
		BudgetEnvelope: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 500_000_000, EnvelopeToken: "env_tok_1"},
	})
	if err != nil {
		t.Fatalf("ReviewPR stdio failed: %v", err)
	}
	if !res.OK || res.Summary != "Reviewed over stdio" {
		t.Fatalf("unexpected stdio result: %+v", res)
	}
	if err := res.ReviewRecord.VerifyWithPublicKey(res.SigningPublicKey); err != nil {
		t.Fatalf("Ed25519 verification failed: %v", err)
	}

	envBytes, err := os.ReadFile(envDumpPath)
	if err != nil {
		t.Fatalf("read dumped env: %v", err)
	}
	envText := string(envBytes)
	for _, forbidden := range []string{
		"DEVCOUNCIL_WEBHOOK_SECRET", "whsec_leak_check",
		"GITPULSE_PR_GATE_APP_SECRET", "relay_leak_check",
		"DEVCOUNCIL_APP_PRIVATE_KEY_FILE",
		"GITHUB_TOKEN", "ghs_leak_check",
		"GH_TOKEN", "ghp_leak_check",
		"GIT_ASKPASS",
	} {
		if strings.Contains(envText, forbidden) {
			t.Fatalf("manvi serve subprocess env leaked %q:\n%s", forbidden, envText)
		}
	}
	if !strings.Contains(envText, "AWS_REGION=us-east-1") {
		t.Fatalf("expected AWS_REGION preserved for Bedrock flex inference, got:\n%s", envText)
	}
}

func TestManviClientUnixSocketMultiplexedCorrelation(t *testing.T) {
	// Use short temp dir under /tmp to stay well below 108-byte Unix socket limit.
	sockDir, err := os.MkdirTemp("", "mvs-*")
	if err != nil {
		t.Fatalf("mkdir temp: %v", err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(sockDir) })
	sockPath := filepath.Join(sockDir, "s.sock")

	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen unix: %v", err)
	}
	defer ln.Close()

	var connCount int
	var connMu sync.Mutex
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			connMu.Lock()
			connCount++
			connMu.Unlock()
			go func(c net.Conn) {
				defer c.Close()
				var writeMu sync.Mutex
				scanner := bufio.NewScanner(c)
				scanner.Buffer(make([]byte, 64*1024), maxNDJSONLineBytes)
				for scanner.Scan() {
					var req ndjsonRequest
					if err := json.Unmarshal(scanner.Bytes(), &req); err != nil {
						continue
					}
					go func(r ndjsonRequest) {
						var resp ndjsonResponse
						resp.ID = r.ID
						resp.OK = true
						if r.Op == OpManviHello {
							resp.Result = json.RawMessage(`{"protocol":1}`)
						} else {
							var p PRReviewParams
							_ = json.Unmarshal(r.Params, &p)
							// Deliberately delay task-1 so task-2 returns first (out-of-order correlation test).
							if p.TaskID == "task-1" {
								time.Sleep(40 * time.Millisecond)
							}
							res := PRReviewResult{
								OK:              true,
								Summary:         "summary-for-" + p.TaskID,
								ReviewedHeadSHA: p.HeadSHA,
							}
							resp.Result, _ = json.Marshal(res)
						}
						line, _ := json.Marshal(resp)
						writeMu.Lock()
						_, _ = c.Write(append(line, '\n'))
						writeMu.Unlock()
					}(req)
				}
			}(conn)
		}
	}()

	client := &ManviClient{
		SocketPath: sockPath,
		Timeout:    5 * time.Second,
	}
	defer client.Close()

	var wg sync.WaitGroup
	errs := make(chan error, 2)
	for _, taskID := range []string{"task-1", "task-2"} {
		wg.Add(1)
		go func(tid string) {
			defer wg.Done()
			res, err := client.ReviewPR(context.Background(), PRReviewParams{
				CheckoutPath:   sockDir,
				BaseSHA:        testBaseSHA,
				HeadSHA:        testHeadSHA,
				TaskID:         tid,
				BudgetEnvelope: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 1_000_000},
			})
			if err != nil {
				errs <- fmt.Errorf("%s: %w", tid, err)
				return
			}
			want := "summary-for-" + tid
			if res.Summary != want {
				errs <- fmt.Errorf("%s: got summary %q, want %q", tid, res.Summary, want)
			}
		}(taskID)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatal(err)
	}

	connMu.Lock()
	gotConns := connCount
	connMu.Unlock()
	if gotConns != 1 {
		t.Fatalf("expected 1 multiplexed controller connection on Unix socket, got %d", gotConns)
	}
}

func TestRelayEntitlementClientFetchReviewBudget(t *testing.T) {
	var mu sync.Mutex
	status := http.StatusOK
	respBody := `{"allowed":true,"max_spend_nano_usd":250000000,"envelope_token":"env_tok_abc","run_id":"run-1"}`

	relay := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != DefaultReviewBudgetPath {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		raw, _ := io.ReadAll(r.Body)
		if !VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, r.Header.Get(HeaderAppTimestamp), raw, r.Header.Get(HeaderAppSignature)) {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		mu.Lock()
		st, pl := status, respBody
		mu.Unlock()
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(st)
		_, _ = w.Write([]byte(pl))
	}))
	defer relay.Close()

	client := &RelayEntitlementClient{
		BaseURL:      relay.URL,
		ServiceToken: testAppSecret,
	}

	env, err := client.FetchReviewBudget(context.Background(), ReviewBudgetRequest{
		HeadSHA:        testHeadSHA,
		InstallationID: 777,
		RepositoryName: "acme/widget",
		PullNumber:     42,
	})
	if err != nil {
		t.Fatalf("FetchReviewBudget failed: %v", err)
	}
	if env.MaxSpendNanoUSD != 250_000_000 || env.EnvelopeToken != "env_tok_abc" {
		t.Fatalf("unexpected budget envelope: %+v", env)
	}

	// Zero budget must fail closed.
	mu.Lock()
	respBody = `{"allowed":true,"max_spend_nano_usd":0}`
	mu.Unlock()
	if _, err := client.FetchReviewBudget(context.Background(), ReviewBudgetRequest{HeadSHA: testHeadSHA}); err == nil {
		t.Fatal("expected zero max_spend_nano_usd to fail closed")
	}

	// 402 Payment Required must fail closed.
	mu.Lock()
	status = http.StatusPaymentRequired
	respBody = `{"allowed":false,"error":"budget_exhausted"}`
	mu.Unlock()
	if _, err := client.FetchReviewBudget(context.Background(), ReviewBudgetRequest{HeadSHA: testHeadSHA}); err == nil {
		t.Fatal("expected HTTP 402 to fail closed")
	}
}

func TestHTTPGitHubClientScopedTokensAndPRReviewGuardrail(t *testing.T) {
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
		t.Fatalf("parse key: %v", err)
	}

	var gotPerms []map[string]string
	var gotReview PullRequestReviewRequest
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			var body struct {
				Permissions map[string]string `json:"permissions"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			gotPerms = append(gotPerms, body.Permissions)
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_scoped"}`))
		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/pulls/42/reviews":
			_ = json.NewDecoder(r.Body).Decode(&gotReview)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"id":888}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{AppID: "123", PrivateKey: parsedKey, APIBase: ghSrv.URL}

	if _, err := client.CreateScopedInstallationToken(context.Background(), 777, "widget", TokenScopeReview); err != nil {
		t.Fatalf("CreateScopedInstallationToken(review): %v", err)
	}
	if _, err := client.CreateScopedInstallationToken(context.Background(), 777, "widget", TokenScopeAutoFix); err != nil {
		t.Fatalf("CreateScopedInstallationToken(autofix): %v", err)
	}
	if len(gotPerms) != 2 {
		t.Fatalf("expected 2 token requests, got %d", len(gotPerms))
	}
	if gotPerms[0]["contents"] != "read" || gotPerms[0]["checks"] != "write" || gotPerms[0]["pull_requests"] != "write" {
		t.Fatalf("unexpected review scope permissions: %+v", gotPerms[0])
	}
	if gotPerms[1]["contents"] != "write" || gotPerms[1]["pull_requests"] != "write" || gotPerms[1]["checks"] != "" {
		t.Fatalf("unexpected autofix scope permissions: %+v", gotPerms[1])
	}

	// Guardrail: APPROVE must be refused.
	if _, err := client.CreatePullRequestReview(context.Background(), "ghs_scoped", "acme", "widget", 42, PullRequestReviewRequest{
		Event: "APPROVE",
	}); err == nil {
		t.Fatal("expected APPROVE pull request review event to be strictly refused")
	}

	// COMMENT must succeed.
	resp, err := client.CreatePullRequestReview(context.Background(), "ghs_scoped", "acme", "widget", 42, PullRequestReviewRequest{
		CommitID: testHeadSHA,
		Event:    "COMMENT",
		Comments: []PullRequestReviewComment{{Path: "pkg/a.go", Line: 10, Side: "RIGHT", Body: "check nil"}},
	})
	if err != nil || resp.ID != 888 || gotReview.Event != "COMMENT" {
		t.Fatalf("unexpected PR review result: resp=%+v err=%v req=%+v", resp, err, gotReview)
	}
}

func TestIssueCommentWebhookSlashCommandsAndGuards(t *testing.T) {
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
	})
	defer srv.Shutdown(context.Background())

	// Bot author must be ignored (prevent feedback loops).
	botBody := makeIssueCommentPayload(t, "/review", "OWNER", "devcouncil[bot]", "Bot", true, false)
	rec := postWebhook(srv.Handler(), botBody, ComputeWebhookSignature(testSecret, botBody), "ic-bot", "issue_comment")
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "ignored_bot_author") {
		t.Fatalf("expected bot comment ignored, got %d %s", rec.Code, rec.Body.String())
	}

	// Non-PR issue comment must be ignored.
	issueBody := makeIssueCommentPayload(t, "/review", "OWNER", "alice", "User", false, false)
	rec = postWebhook(srv.Handler(), issueBody, ComputeWebhookSignature(testSecret, issueBody), "ic-not-pr", "issue_comment")
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "ignored_not_pull_request") {
		t.Fatalf("expected non-PR issue comment ignored, got %d %s", rec.Code, rec.Body.String())
	}

	// Unauthorized commenter (CONTRIBUTOR / NONE) must be ignored.
	unauthBody := makeIssueCommentPayload(t, "/autofix", "CONTRIBUTOR", "mallory", "User", true, false)
	rec = postWebhook(srv.Handler(), unauthBody, ComputeWebhookSignature(testSecret, unauthBody), "ic-unauth", "issue_comment")
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "ignored_unauthorized") {
		t.Fatalf("expected unauthorized commenter ignored, got %d %s", rec.Code, rec.Body.String())
	}

	// Quoted slash command must be ignored.
	quotedBody := makeIssueCommentPayload(t, "> /review\nthanks!", "OWNER", "alice", "User", true, false)
	rec = postWebhook(srv.Handler(), quotedBody, ComputeWebhookSignature(testSecret, quotedBody), "ic-quoted", "issue_comment")
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "ignored_no_command") {
		t.Fatalf("expected quoted command ignored, got %d %s", rec.Code, rec.Body.String())
	}

	// Authorized COLLABORATOR with /ask must return 202 Accepted within 1 second.
	askBody := makeIssueCommentPayload(t, "/ask Why is this lock needed?", "COLLABORATOR", "bob", "User", true, false)
	start := time.Now()
	rec = postWebhook(srv.Handler(), askBody, ComputeWebhookSignature(testSecret, askBody), "ic-ask-1", "issue_comment")
	elapsed := time.Since(start)
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted for authorized /ask, got %d %s", rec.Code, rec.Body.String())
	}
	if elapsed >= time.Second {
		t.Fatalf("webhook handler took %v (>= 1s)", elapsed)
	}
	waitIdle(t, srv)
}

func TestServerPROpenedAndIncrementalRepushWithStickyComment(t *testing.T) {
	gh := &fakeGitHub{}
	rep := passingReport()
	rep.Blast.AffectedTests = []string{"pkg/billing/calc_test.go"}
	rep.SensitivePaths = []string{"pkg/billing/calc.go"}
	runner := &fakeWorkspaceRunner{report: rep, repoDir: "/tmp/shared-checkout"}
	budget := &fakeReviewBudget{
		env: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 500_000_000, EnvelopeToken: "env_tok_pr"},
	}
	manvi := &fakeManvi{
		result: makeSignedPRReviewResult(t, testHeadSHA, "Looks solid, one guard needed. ghp_abcdefghijklmnopqrstuvwxyz0123456789", []PRInlineComment{
			{Path: "pkg/billing/calc.go", Line: 18, Side: "RIGHT", Severity: "major", Persona: "security-auditor", Body: "Check overflow on line 18"},
		}, nil),
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		ReviewBudget:  budget,
		Runner:        runner,
		Manvi:         manvi,
	})
	defer srv.Shutdown(context.Background())

	// 1. Initial PR open: posts static Check Run + inline PR Review + creates sticky comment.
	body := makePRPayload(t, false, "public")
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "pr-open-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(gh.finalCheckRuns()) != 1 || gh.finalCheckRuns()[0].Conclusion != "success" {
		t.Fatalf("expected passing static check run, got %+v", gh.finalCheckRuns())
	}
	if len(manvi.calls) != 1 {
		t.Fatalf("expected 1 manvi work.review.pr call, got %d", len(manvi.calls))
	}
	if manvi.calls[0].CheckoutPath != "/tmp/shared-checkout" {
		t.Fatalf("expected shared checkout path, got %q", manvi.calls[0].CheckoutPath)
	}
	if len(manvi.calls[0].DevMapSlices) == 0 || manvi.calls[0].DevMapSlices[0].Path != "pkg/billing/calc.go" {
		t.Fatalf("expected DevMapSlices mapped from report, got %+v", manvi.calls[0].DevMapSlices)
	}
	if len(gh.prReviews) != 1 || gh.prReviews[0].Event != "COMMENT" || len(gh.prReviews[0].Comments) != 1 {
		t.Fatalf("expected 1 inline PR review comment, got %+v", gh.prReviews)
	}
	if len(gh.createdComments) != 1 {
		t.Fatalf("expected 1 sticky summary comment created, got %d", len(gh.createdComments))
	}
	stickyBody := gh.createdComments[0]
	if !strings.Contains(stickyBody, StickyReviewMarker) || ExtractLastReviewedSHA(stickyBody) != testHeadSHA {
		t.Fatalf("sticky comment missing marker or SHA:\n%s", stickyBody)
	}
	if strings.Contains(stickyBody, "ghp_abcdefghijklmnopqrstuvwxyz0123456789") {
		t.Fatalf("egress scrubber failed to redact token from sticky comment:\n%s", stickyBody)
	}

	// 2. Re-push: existing bot sticky comment provides last_reviewed_sha, and non-bot spoofed comment is ignored.
	newHeadSHA := "4444444444444444444444444444444444444444"
	gh.mu.Lock()
	gh.existingComments = []IssueComment{
		{ID: 501, Body: stickyBody, User: CommentAuthor{Login: "devcouncil[bot]", Type: "Bot"}},
		{ID: 502, Body: StickyReviewMarker + "\n<!-- devcouncil:last_reviewed_sha=9999999999999999999999999999999999999999 -->", User: CommentAuthor{Login: "attacker", Type: "User"}},
	}
	gh.mu.Unlock()
	manvi.mu.Lock()
	manvi.result = makeSignedPRReviewResult(t, newHeadSHA, "Incremental delta looks clean", nil, nil)
	manvi.result.IncrementalFromSHA = testHeadSHA
	manvi.mu.Unlock()

	var ev PullRequestEvent
	_ = json.Unmarshal(body, &ev)
	ev.Action = "synchronize"
	ev.PullRequest.Head.SHA = newHeadSHA
	syncBody, _ := json.Marshal(ev)

	rec = postWebhook(srv.Handler(), syncBody, ComputeWebhookSignature(testSecret, syncBody), "pr-sync-2", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 on sync, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(manvi.calls) != 2 {
		t.Fatalf("expected 2nd manvi call on re-push, got %d", len(manvi.calls))
	}
	if manvi.calls[1].LastReviewedSHA != testHeadSHA {
		t.Fatalf("expected LastReviewedSHA=%s from bot sticky comment, got %q", testHeadSHA, manvi.calls[1].LastReviewedSHA)
	}
	if _, updated := gh.updatedComments[501]; !updated {
		t.Fatalf("expected existing sticky comment 501 to be updated in place, got %+v", gh.updatedComments)
	}
}

func TestServerBlocksPublicationOnInvalidEd25519OrScrubFailure(t *testing.T) {
	// 1. Tampered Ed25519 signature must block review publication.
	tampered := makeSignedPRReviewResult(t, testHeadSHA, "Tampered summary", []PRInlineComment{
		{Path: "pkg/a.go", Line: 5, Side: "RIGHT", Severity: "major", Persona: "security-auditor", Body: "finding"},
	}, nil)
	tampered.ReviewRecord.TaskID = "forged-task-id"

	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		ReviewBudget:  &fakeReviewBudget{env: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 1000}},
		Runner:        &fakeWorkspaceRunner{report: passingReport()},
		Manvi:         &fakeManvi{result: tampered},
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, false, "public")
	_ = postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "tampered-1", "pull_request")
	waitIdle(t, srv)
	if len(gh.prReviews) != 0 || len(gh.createdComments) != 0 {
		t.Fatalf("invalid Ed25519 signature MUST block review publication, got reviews=%d comments=%d", len(gh.prReviews), len(gh.createdComments))
	}

	// 2. Failed egress scrubber (RequireBinary: true with nil Client) must block review publication.
	gh2 := &fakeGitHub{}
	valid := makeSignedPRReviewResult(t, testHeadSHA, "Valid signed review", nil, nil)
	srv2 := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh2,
		ReviewBudget:  &fakeReviewBudget{env: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 1000}},
		Runner:        &fakeWorkspaceRunner{report: passingReport()},
		Manvi:         &fakeManvi{result: valid},
		Scrubber:      &redact.Scrubber{RequireBinary: true},
	})
	defer srv2.Shutdown(context.Background())

	_ = postWebhook(srv2.Handler(), body, ComputeWebhookSignature(testSecret, body), "scrub-fail-1", "pull_request")
	waitIdle(t, srv2)
	if len(gh2.prReviews) != 0 || len(gh2.createdComments) != 0 {
		t.Fatalf("failed egress redaction MUST block review publication, got reviews=%d comments=%d", len(gh2.prReviews), len(gh2.createdComments))
	}
}

func TestServerUnentitledOrZeroBudgetRunsStaticGateOnlyNeverCallsManvi(t *testing.T) {
	gh := &fakeGitHub{}
	manvi := &fakeManvi{result: makeSignedPRReviewResult(t, testHeadSHA, "should never run", nil, nil)}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		ReviewBudget:  &fakeReviewBudget{env: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 0}},
		Runner:        &fakeWorkspaceRunner{report: passingReport()},
		Manvi:         manvi,
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, false, "public")
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "zero-budget-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	if len(gh.finalCheckRuns()) != 1 || gh.finalCheckRuns()[0].Conclusion != "success" {
		t.Fatalf("expected deterministic static check run to succeed, got %+v", gh.finalCheckRuns())
	}
	if len(manvi.calls) != 0 {
		t.Fatalf("zero-budget repo MUST NEVER invoke Manvi/Bedrock, got %d calls", len(manvi.calls))
	}
}

func TestServerSlashCommandsAndForkSafeAutoFix(t *testing.T) {
	// Non-fork /autofix with AutoFix.Verified == true mints TokenScopeAutoFix on demand and pushes.
	t.Run("non_fork_autofix_verified", func(t *testing.T) {
		sameRepo := &RepositoryBody{ID: 42, FullName: "acme/widget"}
		gh := &fakeGitHub{
			prToReturn: &PullRequestBody{
				Number: 42,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: testBaseSHA, Repo: sameRepo},
				Head:   GitCommitRef{Ref: "feat/fix", SHA: testHeadSHA, Repo: sameRepo},
			},
		}
		wsRunner := &fakeWorkspaceRunner{report: passingReport(), repoDir: "/tmp/nonfork-wt"}
		manvi := &fakeManvi{
			result: makeSignedPRReviewResult(t, testHeadSHA, "Fixed issue", nil, &PRAutoFixResult{
				Requested:     true,
				Verified:      true,
				PatchDiff:     "--- a/pkg/a.go\n+++ b/pkg/a.go\n",
				FilesChanged:  []string{"pkg/a.go"},
				CommitMessage: "fix: guard nil",
				VerifySummary: "dcverify:passed",
			}),
		}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        gh,
			ReviewBudget:  &fakeReviewBudget{env: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 500_000_000}},
			Runner:        wsRunner,
			Manvi:         manvi,
		})
		defer srv.Shutdown(context.Background())

		body := makeIssueCommentPayload(t, "/autofix", "OWNER", "alice", "User", true, false)
		rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "af-nonfork-1", "issue_comment")
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)

		if len(manvi.calls) != 1 || manvi.calls[0].AutoFix == nil || !manvi.calls[0].AutoFix.Enabled || manvi.calls[0].AutoFix.IsFork {
			t.Fatalf("unexpected autofix params: %+v", manvi.calls)
		}
		if len(wsRunner.pushCalls) != 1 || wsRunner.pushCalls[0].HeadRef != "feat/fix" || wsRunner.pushCalls[0].AutoFixToken != "ghs_test_autofix_token" {
			t.Fatalf("expected verified autofix push with scoped autofix token, got %+v", wsRunner.pushCalls)
		}
		hasAutoFixScope := false
		for _, sc := range gh.scopedTokenCalls {
			if sc == TokenScopeAutoFix {
				hasAutoFixScope = true
			}
		}
		if !hasAutoFixScope {
			t.Fatalf("expected TokenScopeAutoFix minted on demand, got %+v", gh.scopedTokenCalls)
		}
		if len(gh.createdComments) != 1 || !strings.Contains(gh.createdComments[0], "Verified Auto-Fix Applied") {
			t.Fatalf("expected autofix confirmation comment, got %+v", gh.createdComments)
		}
	})

	// Fork /autofix passes is_fork: true, NEVER mints TokenScopeAutoFix, never pushes, and posts fork refusal note.
	t.Run("fork_autofix_refused", func(t *testing.T) {
		baseRepo := &RepositoryBody{ID: 42, FullName: "acme/widget"}
		forkRepo := &RepositoryBody{ID: 9999, FullName: "contrib/widget"}
		gh := &fakeGitHub{
			prToReturn: &PullRequestBody{
				Number: 42,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: testBaseSHA, Repo: baseRepo},
				Head:   GitCommitRef{Ref: "fork-branch", SHA: testHeadSHA, Repo: forkRepo},
			},
		}
		wsRunner := &fakeWorkspaceRunner{report: passingReport(), repoDir: "/tmp/fork-wt"}
		manvi := &fakeManvi{
			result: makeSignedPRReviewResult(t, testHeadSHA, "Suggested fix in summary", nil, &PRAutoFixResult{
				Requested:     true,
				Verified:      false,
				SkippedReason: "fork pull requests are not eligible for auto-fix",
			}),
		}
		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub:        gh,
			ReviewBudget:  &fakeReviewBudget{env: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 500_000_000}},
			Runner:        wsRunner,
			Manvi:         manvi,
		})
		defer srv.Shutdown(context.Background())

		body := makeIssueCommentPayload(t, "/autofix", "OWNER", "alice", "User", true, false)
		rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "af-fork-1", "issue_comment")
		if rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
		waitIdle(t, srv)

		if len(manvi.calls) != 1 || manvi.calls[0].AutoFix == nil || !manvi.calls[0].AutoFix.IsFork {
			t.Fatalf("expected is_fork: true passed to work.review.pr, got %+v", manvi.calls)
		}
		if len(wsRunner.pushCalls) != 0 {
			t.Fatalf("fork PR MUST NEVER push autofix commits, got %d pushes", len(wsRunner.pushCalls))
		}
		for _, sc := range gh.scopedTokenCalls {
			if sc == TokenScopeAutoFix {
				t.Fatalf("fork PR MUST NEVER mint TokenScopeAutoFix")
			}
		}
		if len(gh.createdComments) != 1 || !strings.Contains(gh.createdComments[0], "Fork Pull Request") {
			t.Fatalf("expected fork refusal comment, got %+v", gh.createdComments)
		}
	})

	// /describe and /ask run flex-tier personas and post scrubbed comments.
	for _, tc := range []struct {
		name     string
		cmd      string
		wantText string
	}{
		{name: "describe", cmd: "/describe", wantText: "DevCouncil PR Description"},
		{name: "ask", cmd: "/ask Is this race-free?", wantText: "DevCouncil Answer"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			gh := &fakeGitHub{}
			manvi := &fakeManvi{result: makeSignedPRReviewResult(t, testHeadSHA, "Detailed response", nil, nil)}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				ReviewBudget:  &fakeReviewBudget{env: PRReviewBudgetEnvelope{MaxSpendNanoUSD: 200_000_000}},
				Runner:        &fakeWorkspaceRunner{report: passingReport()},
				Manvi:         manvi,
			})
			defer srv.Shutdown(context.Background())

			body := makeIssueCommentPayload(t, tc.cmd, "MEMBER", "carol", "User", true, false)
			rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "cmd-"+tc.name, "issue_comment")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d", rec.Code)
			}
			waitIdle(t, srv)

			if len(manvi.calls) != 1 || len(manvi.calls[0].Personas) < 2 {
				t.Fatalf("expected >=2 independent personas, got %+v", manvi.calls)
			}
			for _, p := range manvi.calls[0].Personas {
				if p.InferenceTier != "flex" {
					t.Fatalf("expected flex inference tier, got %q", p.InferenceTier)
				}
			}
			if len(gh.createdComments) != 1 || !strings.Contains(gh.createdComments[0], tc.wantText) {
				t.Fatalf("expected comment containing %q, got %+v", tc.wantText, gh.createdComments)
			}
		})
	}
}

func TestCLIRunnerSharedCheckoutPurgesTokensBeforeManviAndPushesAutoFix(t *testing.T) {
	const token = "ghs_shared_checkout_token"
	fx := newGitHTTPFixture(t, token)
	runGit(t, fx.bareDir, "config", "http.receivepack", "true")

	baseSHA := fx.commitFile("hello.txt", "line1\n", "base commit")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-branch")
	headSHA := fx.commitFile("hello.txt", "line1\nbuggy\n", "pr commit")
	fx.pushAll()

	fakeBin := writeFakeDevCouncil(t)
	runner := &CLIRunner{
		DevCouncilBin: fakeBin,
		Timeout:       30 * time.Second,
	}

	patch := "--- a/hello.txt\n+++ b/hello.txt\n@@ -1,2 +1,2 @@\n line1\n-buggy\n+fixed\n"
	var sawRepoDir string
	var pushedSHA string

	report, err := runner.RunWithWorkspace(context.Background(), RunRequest{
		Owner:        "acme",
		Repo:         "widget",
		CloneURL:     fx.cloneURL,
		InstallToken: token,
		BaseSHA:      baseSHA,
		HeadSHA:      headSHA,
		PullNumber:   7,
		Private:      true,
	}, func(ctx context.Context, repoDir string, report prgate.Report) error {
		sawRepoDir = repoDir
		workDir := filepath.Dir(repoDir)
		// Verify purgeAuthFiles() already removed token and askpass.sh before Manvi runs.
		if _, err := os.Stat(filepath.Join(workDir, "token")); !os.IsNotExist(err) {
			t.Errorf("token file still exists during Manvi phase")
		}
		if _, err := os.Stat(filepath.Join(workDir, "askpass.sh")); !os.IsNotExist(err) {
			t.Errorf("askpass.sh still exists during Manvi phase")
		}
		sha, pushErr := runner.ApplyAndPushAutoFix(ctx, AutoFixPushRequest{
			RepoDir:       repoDir,
			CloneURL:      fx.cloneURL,
			HeadSHA:       headSHA,
			HeadRef:       "pr-branch",
			AutoFixToken:  token,
			PatchDiff:     patch,
			CommitMessage: "fix: replace buggy line",
		})
		if pushErr != nil {
			t.Errorf("ApplyAndPushAutoFix failed: %v", pushErr)
			return pushErr
		}
		pushedSHA = sha
		return nil
	})
	if err != nil {
		t.Fatalf("RunWithWorkspace failed: %v", err)
	}
	if report.Outcome != prgate.OutcomeSuccess {
		t.Fatalf("expected passing report, got %+v", report)
	}
	if sawRepoDir == "" {
		t.Fatal("afterGate callback was not invoked")
	}
	if pushedSHA == "" || pushedSHA == headSHA {
		t.Fatalf("expected new autofix commit SHA pushed, got %q", pushedSHA)
	}
	gotRemoteHead := runGit(t, fx.bareDir, "rev-parse", "refs/heads/pr-branch")
	if gotRemoteHead != pushedSHA {
		t.Fatalf("remote pr-branch HEAD = %s, want %s", gotRemoteHead, pushedSHA)
	}
}
