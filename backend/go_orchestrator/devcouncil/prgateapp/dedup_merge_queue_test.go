package prgateapp

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

type fakeSuiteRunner struct {
	calls  []RunRequest
	result SuiteResult
	err    error
}

func (f *fakeSuiteRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	res, err := f.RunSuite(ctx, req)
	if err != nil {
		return prgate.Report{}, err
	}
	return res.PRGate, res.PRGateErr
}

func (f *fakeSuiteRunner) RunSuite(_ context.Context, req RunRequest) (SuiteResult, error) {
	f.calls = append(f.calls, req)
	return f.result, f.err
}

func TestCreateInstallationTokenIncludesPullRequestsReadAndListAPIs(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate RSA key: %v", err)
	}

	var gotPermissions map[string]string
	var gotBaseQuery string
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			var body struct {
				Permissions map[string]string `json:"permissions"`
			}
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
				t.Errorf("decode token body: %v", err)
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			gotPermissions = body.Permissions
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_scoped_with_pr_read"}`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls":
			gotBaseQuery = r.URL.Query().Get("base")
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[{"number":10,"state":"open","base":{"ref":"main","sha":"1111111111111111111111111111111111111111"},"head":{"ref":"feat-a","sha":"3333333333333333333333333333333333333333"}}]`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls/10/files":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[{"filename":"pkg/auth/login.go","status":"modified"}]`))

		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "123456",
		PrivateKey: privKey,
		APIBase:    ghSrv.URL,
		Now:        func() time.Time { return time.Unix(1_700_000_000, 0) },
	}
	token, err := client.CreateInstallationToken(context.Background(), 777, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if gotPermissions["contents"] != "read" || gotPermissions["checks"] != "write" || gotPermissions["pull_requests"] != "read" {
		t.Fatalf("expected contents:read, checks:write, pull_requests:read; got %+v", gotPermissions)
	}

	prs, err := client.ListOpenPullRequests(context.Background(), token, "acme", "widget", "refs/heads/main", 50)
	if err != nil {
		t.Fatalf("ListOpenPullRequests: %v", err)
	}
	if gotBaseQuery != "main" {
		t.Fatalf("expected normalized base=main query, got %q", gotBaseQuery)
	}
	if len(prs) != 1 || prs[0].Number != 10 {
		t.Fatalf("unexpected open PRs: %+v", prs)
	}

	files, err := client.ListPullRequestFiles(context.Background(), token, "acme", "widget", 10, 100)
	if err != nil {
		t.Fatalf("ListPullRequestFiles: %v", err)
	}
	if len(files) != 1 || files[0].Filename != "pkg/auth/login.go" {
		t.Fatalf("unexpected PR files: %+v", files)
	}
}

func TestMergeGroupChecksRequestedPublishesAllThreeCheckRuns(t *testing.T) {
	mgEvent := MergeGroupEvent{
		Action: "checks_requested",
		MergeGroup: MergeGroupBody{
			BaseRef: "refs/heads/main",
			BaseSHA: testBaseSHA,
			HeadRef: "refs/heads/gh-readonly-queue/main/pr-42",
			HeadSHA: testHeadSHA,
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
	body, err := json.Marshal(mgEvent)
	if err != nil {
		t.Fatalf("marshal merge_group: %v", err)
	}
	sig := ComputeWebhookSignature(testSecret, body)

	gh := &fakeGitHub{
		openPRs: []OpenPullRequest{
			{
				Number: 17,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: testBaseSHA},
				Head:   GitCommitRef{Ref: "feat/other", SHA: "3333333333333333333333333333333333333333"},
			},
		},
	}
	runner := &fakeSuiteRunner{
		result: SuiteResult{
			PRGate: passingReport(),
			Verify: VerifyReport{
				BaseSHA:      testBaseSHA,
				HeadSHA:      testHeadSHA,
				Verdict:      VerifyVerdictPassed,
				Passed:       true,
				ChangedFiles: []string{"pkg/core.go"},
				GatesRun:     []string{"secret_scan", "stub_detection"},
			},
			Dedup: DedupReport{
				BaseRef:           "main",
				BaseSHA:           testBaseSHA,
				HeadSHA:           testHeadSHA,
				InspectedSiblings: 1,
				FetchedSiblings:   1,
			},
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	rec := postWebhook(srv.Handler(), body, sig, "delivery-mg-1", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted for merge_group checks_requested, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	if len(runner.calls) != 1 {
		t.Fatalf("expected 1 suite runner call, got %d", len(runner.calls))
	}
	if runner.calls[0].EventType != "merge_group" || runner.calls[0].BaseRef != "main" || runner.calls[0].HeadSHA != testHeadSHA {
		t.Fatalf("unexpected RunRequest: %+v", runner.calls[0])
	}
	if len(runner.calls[0].Siblings) != 1 || runner.calls[0].Siblings[0].Number != 17 {
		t.Fatalf("expected sibling PR #17 passed to merge_group run, got %+v", runner.calls[0].Siblings)
	}

	completed := gh.allCompletedCheckRuns()
	for _, wantName := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
		cr, ok := completed[wantName]
		if !ok {
			t.Fatalf("missing Check Run %q; got %+v", wantName, completed)
		}
		if cr.HeadSHA != testHeadSHA {
			t.Fatalf("Check Run %q HeadSHA=%q, want %q", wantName, cr.HeadSHA, testHeadSHA)
		}
		if cr.Conclusion != "success" {
			t.Fatalf("Check Run %q Conclusion=%q, want success", wantName, cr.Conclusion)
		}
	}
}

func TestDegradedVerifyAndDedupAlwaysConcludeFailureNeverNeutral(t *testing.T) {
	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)

	gh := &fakeGitHub{
		openPRsErr: errors.New("github rate limit"),
	}
	runner := &fakeSuiteRunner{
		result: SuiteResult{
			PRGate: passingReport(),
			Verify: VerifyReport{
				BaseSHA:  testBaseSHA,
				HeadSHA:  testHeadSHA,
				Verdict:  VerifyVerdictDegraded,
				Passed:   false,
				Degraded: []string{"dcverify_missing"},
			},
			Dedup: DedupReport{
				BaseSHA:  testBaseSHA,
				HeadSHA:  testHeadSHA,
				Degraded: []string{"list_open_prs_failed"},
			},
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	rec := postWebhook(srv.Handler(), body, sig, "delivery-deg-verify-dedup", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	completed := gh.allCompletedCheckRuns()
	if completed[VerifyCheckRunName].Conclusion != "failure" {
		t.Fatalf("degraded devcouncil/verify MUST conclude failure, got %q", completed[VerifyCheckRunName].Conclusion)
	}
	if completed[DedupCheckRunName].Conclusion != "failure" {
		t.Fatalf("degraded devcouncil/pr-dedup MUST conclude failure, got %q", completed[DedupCheckRunName].Conclusion)
	}
}

func TestRunLocalDedupDetectsDuplicatePatchAndThreeWayConflict(t *testing.T) {
	repoDir := t.TempDir()
	gitExec := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = repoDir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=Test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=Test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
		}
		return strings.TrimSpace(string(out))
	}

	gitExec("init", "-b", "main")
	if err := os.WriteFile(filepath.Join(repoDir, "shared.txt"), []byte("line1\nline2\nline3\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("add", "shared.txt")
	gitExec("commit", "-m", "base")
	baseSHA := gitExec("rev-parse", "HEAD")

	// Target PR: changes line2 -> line2-target
	gitExec("checkout", "-b", "pr-target", baseSHA)
	if err := os.WriteFile(filepath.Join(repoDir, "shared.txt"), []byte("line1\nline2-target\nline3\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("commit", "-am", "target change")
	targetSHA := gitExec("rev-parse", "HEAD")

	// Sibling PR #101: identical patch with different commit message (duplicate patch-id!)
	gitExec("checkout", "-b", "pr-dup", baseSHA)
	if err := os.WriteFile(filepath.Join(repoDir, "shared.txt"), []byte("line1\nline2-target\nline3\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("commit", "-am", "duplicate patch different message")
	dupSHA := gitExec("rev-parse", "HEAD")

	// Sibling PR #102: conflicting edit on line2 -> line2-conflict
	gitExec("checkout", "-b", "pr-conflict", baseSHA)
	if err := os.WriteFile(filepath.Join(repoDir, "shared.txt"), []byte("line1\nline2-conflict\nline3\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("commit", "-am", "conflicting change")
	conflictSHA := gitExec("rev-parse", "HEAD")

	gitExec("checkout", "--detach", targetSHA)

	noAuthEnv := append(allowlistedSubprocessEnv(t.TempDir(), t.TempDir()),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)
	report := runLocalDedup(
		context.Background(),
		repoDir,
		noAuthEnv,
		baseSHA,
		targetSHA,
		"main",
		[]SiblingPR{
			{Number: 101, HeadSHA: dupSHA, OverlappingPaths: []string{"shared.txt"}},
			{Number: 102, HeadSHA: conflictSHA, OverlappingPaths: []string{"shared.txt"}},
		},
		2,
		nil,
	)

	if len(report.Degraded) != 0 {
		t.Fatalf("expected clean non-degraded local dedup, got degraded=%v", report.Degraded)
	}
	if !report.HasBlockingCollision() {
		t.Fatalf("expected blocking collision")
	}
	if len(report.Overlaps) != 2 {
		t.Fatalf("expected 2 sibling overlaps, got %+v", report.Overlaps)
	}
	if report.Overlaps[0].Number != 101 || !report.Overlaps[0].DuplicatePatch {
		t.Fatalf("expected PR #101 to be flagged as DuplicatePatch, got %+v", report.Overlaps[0])
	}
	if report.Overlaps[1].Number != 102 || !report.Overlaps[1].HasConflict || len(report.Overlaps[1].ConflictPaths) != 1 || report.Overlaps[1].ConflictPaths[0] != "shared.txt" {
		t.Fatalf("expected PR #102 to be flagged as 3-way conflict on shared.txt, got %+v", report.Overlaps[1])
	}

	// Render check run and verify PR numbers & paths appear without leaking raw diff lines.
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	cr := srv.buildDedupCheckRun(context.Background(), targetSHA, report)
	if cr.Name != DedupCheckRunName || cr.Conclusion != "failure" {
		t.Fatalf("expected failing devcouncil/pr-dedup check run, got %+v", cr)
	}
	if !strings.Contains(cr.Output.Summary, "#101") || !strings.Contains(cr.Output.Summary, "#102") || !strings.Contains(cr.Output.Summary, "shared.txt") {
		t.Fatalf("summary must name conflicting PR numbers and paths:\n%s", cr.Output.Summary)
	}
	if strings.Contains(cr.Output.Summary, "line2-target") || strings.Contains(cr.Output.Summary, "line2-conflict") {
		t.Fatalf("summary must NEVER leak source snippets:\n%s", cr.Output.Summary)
	}
}

func TestRunManviVerifyStageFailsClosedWithoutDCVerify(t *testing.T) {
	repoDir := t.TempDir()
	gitExec := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = repoDir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=Test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=Test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
		}
		return strings.TrimSpace(string(out))
	}

	gitExec("init", "-b", "main")
	if err := os.WriteFile(filepath.Join(repoDir, "app.go"), []byte("package app\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("add", "app.go")
	gitExec("commit", "-m", "base")
	baseSHA := gitExec("rev-parse", "HEAD")

	if err := os.WriteFile(filepath.Join(repoDir, "app.go"), []byte("package app\nfunc Hello() string { return \"ok\" }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("commit", "-am", "add hello")
	headSHA := gitExec("rev-parse", "HEAD")

	rep := runManviVerifyStage(context.Background(), repoDir, baseSHA, headSHA, "")
	if rep.Passed {
		t.Fatalf("expected fail-closed non-pass when dcverify is unconfigured, got %+v", rep)
	}
	if rep.Verdict != VerifyVerdictDegraded && rep.Verdict != VerifyVerdictFailed {
		t.Fatalf("expected degraded or failed verdict, got %q", rep.Verdict)
	}
	if len(rep.Degraded) == 0 {
		t.Fatalf("expected degraded reasons recorded when dcverify is missing, got %+v", rep)
	}

	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	cr := srv.buildVerifyCheckRun(context.Background(), headSHA, rep)
	if cr.Name != VerifyCheckRunName || cr.Conclusion != "failure" {
		t.Fatalf("degraded devcouncil/verify MUST conclude failure (never neutral/success), got %+v", cr)
	}
}

func TestGraphQLBatchedMergeQueueExcludesAllQueuedPRsAndSucceeds(t *testing.T) {
	fx := newGitHTTPFixture(t, "ghs_mq_test_token")
	baseSHA := fx.commitFile("shared.go", "package app\n\nconst Version = 1\n", "base commit")

	// Queued PR #42 edits a.go.
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-42", baseSHA)
	pr42SHA := fx.commitFile("a.go", "package app\n\nfunc A() int { return 42 }\n", "pr 42")

	// Queued PR #43 edits b.go.
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-43", baseSHA)
	pr43SHA := fx.commitFile("b.go", "package app\n\nfunc B() int { return 43 }\n", "pr 43")

	// Unqueued open sibling PR #17 edits c.go (non-conflicting).
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-17", baseSHA)
	pr17SHA := fx.commitFile("c.go", "package app\n\nfunc C() int { return 17 }\n", "pr 17")

	// Batched synthetic merge_group commit includes PR #42 and PR #43 changes.
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "gh-readonly-queue/main/pr-43", baseSHA)
	_ = fx.commitFile("a.go", "package app\n\nfunc A() int { return 42 }\n", "batch pr 42")
	mergeGroupHeadSHA := fx.commitFile("b.go", "package app\n\nfunc B() int { return 43 }\n", "batch pr 43")
	fx.pushAll()

	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate RSA key: %v", err)
	}

	var (
		graphqlCalls atomic.Int64
		restPRCalls  atomic.Int64
		checkMu      sync.Mutex
		checkRuns    = make(map[string]CheckRunRequest)
	)
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_mq_test_token"}`))

		case r.Method == http.MethodPost && r.URL.Path == "/graphql":
			graphqlCalls.Add(1)
			w.Header().Set("Content-Type", "application/json")
			resp := map[string]any{
				"data": map[string]any{
					"repository": map[string]any{
						"mergeQueue": map[string]any{
							"entries": map[string]any{
								"nodes": []map[string]any{
									{"pullRequest": map[string]any{"number": 42}},
									{"pullRequest": map[string]any{"number": 43}},
								},
								"pageInfo": map[string]any{"hasNextPage": false},
							},
						},
						"pullRequests": map[string]any{
							"nodes": []map[string]any{
								{
									"number":     42,
									"headRefOid": pr42SHA,
									"baseRefOid": baseSHA,
									"files": map[string]any{
										"nodes":    []map[string]any{{"path": "a.go"}},
										"pageInfo": map[string]any{"hasNextPage": false},
									},
								},
								{
									"number":     43,
									"headRefOid": pr43SHA,
									"baseRefOid": baseSHA,
									"files": map[string]any{
										"nodes":    []map[string]any{{"path": "b.go"}},
										"pageInfo": map[string]any{"hasNextPage": false},
									},
								},
								{
									"number":     17,
									"headRefOid": pr17SHA,
									"baseRefOid": baseSHA,
									"files": map[string]any{
										"nodes":    []map[string]any{{"path": "c.go"}},
										"pageInfo": map[string]any{"hasNextPage": false},
									},
								},
							},
							"pageInfo": map[string]any{"hasNextPage": false},
						},
					},
				},
			}
			_ = json.NewEncoder(w).Encode(resp)

		case strings.HasPrefix(r.URL.Path, "/repos/acme/widget/pulls"):
			restPRCalls.Add(1)
			w.WriteHeader(http.StatusInternalServerError)

		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/check-runs":
			var req CheckRunRequest
			_ = json.NewDecoder(r.Body).Decode(&req)
			checkMu.Lock()
			if req.Status == "completed" {
				checkRuns[req.Name] = req
			}
			id := int64(len(checkRuns) + 1)
			checkMu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(CheckRunResponse{ID: id})

		case r.Method == http.MethodPatch && strings.HasPrefix(r.URL.Path, "/repos/acme/widget/check-runs/"):
			var req CheckRunRequest
			_ = json.NewDecoder(r.Body).Decode(&req)
			checkMu.Lock()
			if req.Status == "completed" {
				checkRuns[req.Name] = req
			}
			checkMu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(CheckRunResponse{ID: 1})

		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	ghClient := &HTTPGitHubClient{
		AppID:      "123456",
		PrivateKey: privKey,
		APIBase:    ghSrv.URL,
		Now:        func() time.Time { return time.Unix(1_700_000_000, 0) },
	}
	fakeDevMap := filepath.Join(t.TempDir(), "fake-devmap")
	if err := os.WriteFile(fakeDevMap, []byte("#!/bin/sh\nprintf '{\"status\":\"clean\",\"verified\":true,\"csr_graph_available\":true,\"has_conflicts\":false,\"targets_requested\":2,\"targets_analyzed\":2}'\n"), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}
	cliRunner := &CLIRunner{
		DevCouncilBin: writeFakeDevCouncil(t),
		DevMapBin:     fakeDevMap,
		Timeout:       30 * time.Second,
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        ghClient,
		Runner:        cliRunner,
	})
	defer srv.Shutdown(context.Background())

	mgEvent := MergeGroupEvent{
		Action: "checks_requested",
		MergeGroup: MergeGroupBody{
			BaseRef: "refs/heads/main",
			BaseSHA: baseSHA,
			HeadRef: "refs/heads/gh-readonly-queue/main/pr-43-deadbeef",
			HeadSHA: mergeGroupHeadSHA,
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   fx.cloneURL,
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 777},
	}
	body, err := json.Marshal(mgEvent)
	if err != nil {
		t.Fatalf("marshal merge_group: %v", err)
	}
	sig := ComputeWebhookSignature(testSecret, body)
	rec := postWebhook(srv.Handler(), body, sig, "delivery-mg-batched-1", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	if got := graphqlCalls.Load(); got != 1 {
		t.Fatalf("expected exactly 1 GraphQL call, got %d", got)
	}
	if got := restPRCalls.Load(); got != 0 {
		t.Fatalf("expected 0 REST /pulls calls, got %d", got)
	}

	checkMu.Lock()
	dedupCR, ok := checkRuns[DedupCheckRunName]
	checkMu.Unlock()
	if !ok {
		t.Fatalf("missing %s check run", DedupCheckRunName)
	}
	if dedupCR.Conclusion != "success" {
		t.Fatalf("expected batched merge_group devcouncil/pr-dedup conclusion=success, got %q (title=%q, summary=%s)",
			dedupCR.Conclusion, dedupCR.Output.Title, dedupCR.Output.Summary)
	}
	if !strings.Contains(dedupCR.Output.Summary, "Open sibling PRs inspected:** 1") {
		t.Fatalf("expected only unqueued PR #17 inspected (1), got summary:\n%s", dedupCR.Output.Summary)
	}
}

func TestGraphQLMergeQueueFallbackWhenNullOrUnsupportedSchema(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate RSA key: %v", err)
	}

	t.Run("merge_queue_null_uses_head_ref_fallback", func(t *testing.T) {
		ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == "/graphql" {
				w.Header().Set("Content-Type", "application/json")
				_, _ = w.Write([]byte(`{
					"data": {
						"repository": {
							"mergeQueue": null,
							"pullRequests": {
								"nodes": [
									{"number": 42, "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "baseRefOid": "1111111111111111111111111111111111111111", "files": {"nodes": [{"path": "a.go"}], "pageInfo": {"hasNextPage": false}}},
									{"number": 17, "headRefOid": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "baseRefOid": "1111111111111111111111111111111111111111", "files": {"nodes": [{"path": "b.go"}], "pageInfo": {"hasNextPage": false}}}
								],
								"pageInfo": {"hasNextPage": false}
							}
						}
					}
				}`))
				return
			}
			w.WriteHeader(http.StatusNotFound)
		}))
		defer ghSrv.Close()

		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub: &HTTPGitHubClient{
				AppID:      "123",
				PrivateKey: privKey,
				APIBase:    ghSrv.URL,
			},
		})
		defer srv.Shutdown(context.Background())

		siblings, inspected, degraded := srv.discoverSiblingPRs(context.Background(), "ghs_tok", prGateJob{
			eventType: "merge_group",
			owner:     "acme",
			repoName:  "widget",
			baseRef:   "main",
			baseSHA:   testBaseSHA,
			headSHA:   testHeadSHA,
			headRef:   "refs/heads/gh-readonly-queue/main/pr-42-abcdef",
		})
		if len(degraded) != 0 {
			t.Fatalf("unexpected degraded=%v", degraded)
		}
		if inspected != 1 || len(siblings) != 1 || siblings[0].Number != 17 {
			t.Fatalf("expected PR #42 excluded via HeadRef fallback and PR #17 kept; got inspected=%d siblings=%+v", inspected, siblings)
		}
	})

	t.Run("merge_queue_field_undefined_retries_without_merge_queue", func(t *testing.T) {
		var queryCount atomic.Int64
		ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path != "/graphql" {
				w.WriteHeader(http.StatusNotFound)
				return
			}
			queryCount.Add(1)
			var req struct {
				Query string `json:"query"`
			}
			_ = json.NewDecoder(r.Body).Decode(&req)
			w.Header().Set("Content-Type", "application/json")
			if strings.Contains(req.Query, "mergeQueue") {
				_, _ = w.Write([]byte(`{
					"errors": [{"type": "FIELD_UNDEFINED", "message": "Field 'mergeQueue' doesn't exist on type 'Repository'"}]
				}`))
				return
			}
			_, _ = w.Write([]byte(`{
				"data": {
					"repository": {
						"pullRequests": {
							"nodes": [
								{"number": 42, "headRefOid": "2222222222222222222222222222222222222222", "baseRefOid": "1111111111111111111111111111111111111111", "files": {"nodes": [{"path": "shared.go"}], "pageInfo": {"hasNextPage": false}}},
								{"number": 17, "headRefOid": "3333333333333333333333333333333333333333", "baseRefOid": "1111111111111111111111111111111111111111", "files": {"nodes": [{"path": "shared.go"}], "pageInfo": {"hasNextPage": false}}}
							],
							"pageInfo": {"hasNextPage": false}
						}
					}
				}
			}`))
		}))
		defer ghSrv.Close()

		srv := NewServer(ServerConfig{
			WebhookSecret: testSecret,
			GitHub: &HTTPGitHubClient{
				AppID:      "123",
				PrivateKey: privKey,
				APIBase:    ghSrv.URL,
			},
		})
		defer srv.Shutdown(context.Background())

		// Verify pull_request webhook succeeds cleanly without failing or degrading.
		siblings, inspected, degraded := srv.discoverSiblingPRs(context.Background(), "ghs_tok", prGateJob{
			eventType:  "pull_request",
			pullNumber: 42,
			owner:      "acme",
			repoName:   "widget",
			baseRef:    "main",
			baseSHA:    testBaseSHA,
			headSHA:    testHeadSHA,
		})
		if len(degraded) != 0 {
			t.Fatalf("pull_request should not degrade on older GHES without mergeQueue; got %v", degraded)
		}
		if inspected != 1 || len(siblings) != 1 || siblings[0].Number != 17 {
			t.Fatalf("expected sibling PR #17, got inspected=%d siblings=%+v", inspected, siblings)
		}
		if queryCount.Load() != 2 {
			t.Fatalf("expected 2 GraphQL calls (initial + fallback), got %d", queryCount.Load())
		}

		// Verify merge_group also succeeds via HeadRef fallback.
		mgSibs, mgInspected, mgDegraded := srv.discoverSiblingPRs(context.Background(), "ghs_tok", prGateJob{
			eventType: "merge_group",
			owner:     "acme",
			repoName:  "widget",
			baseRef:   "main",
			baseSHA:   testBaseSHA,
			headSHA:   testHeadSHA,
			headRef:   "refs/heads/gh-readonly-queue/main/pr-42",
		})
		if len(mgDegraded) != 0 {
			t.Fatalf("merge_group fallback should not degrade; got %v", mgDegraded)
		}
		if mgInspected != 1 || len(mgSibs) != 1 || mgSibs[0].Number != 17 {
			t.Fatalf("expected PR #42 excluded and PR #17 kept; got inspected=%d siblings=%+v", mgInspected, mgSibs)
		}
	})
}

func TestIdenticalSHADistinctPRsFailWithDuplicatePatch(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("shared.go", "package app\n\nconst V = 1\n", "base")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feat-dup", baseSHA)
	sharedHeadSHA := fx.commitFile("shared.go", "package app\n\nconst V = 2\n", "identical commit")
	fx.pushAll()

	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate RSA key: %v", err)
	}

	var (
		checkMu   sync.Mutex
		checkRuns = make(map[string]CheckRunRequest)
	)
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_dup_tok"}`))

		case r.Method == http.MethodPost && r.URL.Path == "/graphql":
			w.Header().Set("Content-Type", "application/json")
			resp := map[string]any{
				"data": map[string]any{
					"repository": map[string]any{
						"mergeQueue": nil,
						"pullRequests": map[string]any{
							"nodes": []map[string]any{
								{
									"number":     42,
									"headRefOid": sharedHeadSHA,
									"baseRefOid": baseSHA,
									"files": map[string]any{
										"nodes":    []map[string]any{{"path": "shared.go"}},
										"pageInfo": map[string]any{"hasNextPage": false},
									},
								},
								{
									"number":     43,
									"headRefOid": sharedHeadSHA,
									"baseRefOid": baseSHA,
									"files": map[string]any{
										"nodes":    []map[string]any{{"path": "shared.go"}},
										"pageInfo": map[string]any{"hasNextPage": false},
									},
								},
							},
							"pageInfo": map[string]any{"hasNextPage": false},
						},
					},
				},
			}
			_ = json.NewEncoder(w).Encode(resp)

		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/check-runs":
			var req CheckRunRequest
			_ = json.NewDecoder(r.Body).Decode(&req)
			checkMu.Lock()
			if req.Status == "completed" {
				checkRuns[req.Name] = req
			}
			id := int64(len(checkRuns) + 1)
			checkMu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(CheckRunResponse{ID: id})

		case r.Method == http.MethodPatch && strings.HasPrefix(r.URL.Path, "/repos/acme/widget/check-runs/"):
			var req CheckRunRequest
			_ = json.NewDecoder(r.Body).Decode(&req)
			checkMu.Lock()
			if req.Status == "completed" {
				checkRuns[req.Name] = req
			}
			checkMu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(CheckRunResponse{ID: 1})

		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	cliRunner := &CLIRunner{
		DevCouncilBin: writeFakeDevCouncil(t),
		Timeout:       30 * time.Second,
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub: &HTTPGitHubClient{
			AppID:      "123456",
			PrivateKey: privKey,
			APIBase:    ghSrv.URL,
		},
		Runner: cliRunner,
	})
	defer srv.Shutdown(context.Background())

	ev := PullRequestEvent{
		Action: "opened",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
			Head:   GitCommitRef{Ref: "feat-42", SHA: sharedHeadSHA},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   fx.cloneURL,
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 777},
	}
	body, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal pr event: %v", err)
	}
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-dup-sha-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d", rec.Code)
	}
	waitIdle(t, srv)

	checkMu.Lock()
	dedupCR, ok := checkRuns[DedupCheckRunName]
	checkMu.Unlock()
	if !ok {
		t.Fatalf("missing %s check run", DedupCheckRunName)
	}
	if dedupCR.Conclusion != "failure" {
		t.Fatalf("expected identical-SHA distinct PR #43 to fail devcouncil/pr-dedup, got %q (%s)", dedupCR.Conclusion, dedupCR.Output.Summary)
	}
	if !strings.Contains(dedupCR.Output.Title, "duplicate patch") || !strings.Contains(dedupCR.Output.Summary, "#43") {
		t.Fatalf("expected duplicate patch failure referencing #43; title=%q summary:\n%s", dedupCR.Output.Title, dedupCR.Output.Summary)
	}
}

func TestGraphQLTruncationAndSiblingFetchCapFailClosed(t *testing.T) {
	cases := []struct {
		name         string
		job          prGateJob
		gh           *fakeGitHub
		wantDegraded string
	}{
		{
			name: "open_prs_truncated",
			job:  prGateJob{eventType: "pull_request", pullNumber: 42, owner: "acme", repoName: "widget", baseRef: "main", baseSHA: testBaseSHA, headSHA: testHeadSHA},
			gh: &fakeGitHub{
				openPRsHasNextPage: true,
				openPRs: []OpenPullRequest{
					{Number: 42, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: testHeadSHA}},
				},
				prFiles: map[int][]PullRequestFile{42: {{Filename: "a.go"}}},
			},
			wantDegraded: "open_prs_truncated",
		},
		{
			name: "merge_queue_entries_truncated",
			job:  prGateJob{eventType: "merge_group", owner: "acme", repoName: "widget", baseRef: "main", baseSHA: testBaseSHA, headSHA: testHeadSHA, headRef: "refs/heads/gh-readonly-queue/main/pr-42"},
			gh: &fakeGitHub{
				mergeQueueAvailable:   true,
				mergeQueuePRNumbers:   []int{42},
				mergeQueueHasNextPage: true,
				openPRs: []OpenPullRequest{
					{Number: 42, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: testHeadSHA}},
				},
			},
			wantDegraded: "merge_queue_entries_truncated",
		},
		{
			name: "target_pr_files_truncated",
			job:  prGateJob{eventType: "pull_request", pullNumber: 42, owner: "acme", repoName: "widget", baseRef: "main", baseSHA: testBaseSHA, headSHA: testHeadSHA},
			gh: &fakeGitHub{
				openPRs: []OpenPullRequest{
					{Number: 42, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: testHeadSHA}},
					{Number: 17, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: "3333333333333333333333333333333333333333"}},
				},
				prFiles: map[int][]PullRequestFile{
					42: {{Filename: "a.go"}},
					17: {{Filename: "b.go"}},
				},
				prFilesHasNextPage: map[int]bool{42: true},
			},
			wantDegraded: "target_pr_files_truncated",
		},
		{
			name: "sibling_files_truncated",
			job:  prGateJob{eventType: "pull_request", pullNumber: 42, owner: "acme", repoName: "widget", baseRef: "main", baseSHA: testBaseSHA, headSHA: testHeadSHA},
			gh: &fakeGitHub{
				openPRs: []OpenPullRequest{
					{Number: 42, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: testHeadSHA}},
					{Number: 17, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: "3333333333333333333333333333333333333333"}},
				},
				prFiles: map[int][]PullRequestFile{
					42: {{Filename: "a.go"}},
					17: {{Filename: "b.go"}},
				},
				prFilesHasNextPage: map[int]bool{17: true},
			},
			wantDegraded: "sibling_files_truncated_pr_17",
		},
	}

	// Add MaxSiblingFetches truncation cases for both pull_request and merge_group.
	var manyPRs []OpenPullRequest
	manyFiles := map[int][]PullRequestFile{
		42: {{Filename: "shared.go"}},
	}
	manyPRs = append(manyPRs, OpenPullRequest{Number: 42, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: testHeadSHA}})
	for i := 1; i <= MaxSiblingFetches+1; i++ {
		num := 100 + i
		sha := fmt.Sprintf("%040x", num)
		manyPRs = append(manyPRs, OpenPullRequest{Number: num, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: sha}})
		manyFiles[num] = []PullRequestFile{{Filename: "shared.go"}}
	}
	cases = append(cases,
		struct {
			name         string
			job          prGateJob
			gh           *fakeGitHub
			wantDegraded string
		}{
			name: "sibling_fetches_truncated_pull_request",
			job:  prGateJob{eventType: "pull_request", pullNumber: 42, owner: "acme", repoName: "widget", baseRef: "main", baseSHA: testBaseSHA, headSHA: testHeadSHA},
			gh: &fakeGitHub{
				openPRs: manyPRs,
				prFiles: manyFiles,
			},
			wantDegraded: "sibling_fetches_truncated",
		},
		struct {
			name         string
			job          prGateJob
			gh           *fakeGitHub
			wantDegraded string
		}{
			name: "sibling_fetches_truncated_merge_group",
			job:  prGateJob{eventType: "merge_group", owner: "acme", repoName: "widget", baseRef: "main", baseSHA: testBaseSHA, headSHA: testHeadSHA, headRef: "refs/heads/gh-readonly-queue/main/pr-42"},
			gh: &fakeGitHub{
				mergeQueueAvailable: true,
				mergeQueuePRNumbers: []int{42},
				openPRs:             manyPRs,
				prFiles:             manyFiles,
			},
			wantDegraded: "sibling_fetches_truncated",
		},
	)

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        tc.gh,
			})
			defer srv.Shutdown(context.Background())

			_, _, degraded := srv.discoverSiblingPRs(context.Background(), "ghs_tok", tc.job)
			if !slices.Contains(degraded, tc.wantDegraded) {
				t.Fatalf("expected degraded to contain %q, got %v", tc.wantDegraded, degraded)
			}
			cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, DedupReport{
				BaseSHA:  testBaseSHA,
				HeadSHA:  testHeadSHA,
				Degraded: degraded,
			})
			if cr.Conclusion != "failure" {
				t.Fatalf("expected fail-closed conclusion=failure for %q, got %q", tc.wantDegraded, cr.Conclusion)
			}
		})
	}

	t.Run("sibling_fetches_truncated_cli_runner", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitFile("base.txt", "base\n", "base")
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "target", baseSHA)
		headSHA := fx.commitFile("target.txt", "target\n", "target")

		var siblings []SiblingPR
		for i := 1; i <= MaxSiblingFetches+1; i++ {
			branch := fmt.Sprintf("sib-%d", i)
			runGit(t, fx.workDir, "checkout", "--quiet", "-b", branch, baseSHA)
			sibSHA := fx.commitFile(fmt.Sprintf("sib_%d.txt", i), fmt.Sprintf("sib %d\n", i), branch)
			siblings = append(siblings, SiblingPR{Number: 200 + i, BaseSHA: baseSHA, HeadSHA: sibSHA})
		}
		fx.pushAll()

		runner := &CLIRunner{
			DevCouncilBin: writeFakeDevCouncil(t),
			Timeout:       30 * time.Second,
		}
		suite, err := runner.RunSuite(context.Background(), RunRequest{
			Owner:    "acme",
			Repo:     "widget",
			CloneURL: fx.cloneURL,
			BaseRef:  "main",
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
			Siblings: siblings,
		})
		if err != nil {
			t.Fatalf("RunSuite failed: %v", err)
		}
		if !slices.Contains(suite.Dedup.Degraded, "sibling_fetches_truncated") {
			t.Fatalf("expected sibling_fetches_truncated in Dedup.Degraded, got %v", suite.Dedup.Degraded)
		}
		if suite.Dedup.FetchedSiblings != MaxSiblingFetches {
			t.Fatalf("expected FetchedSiblings=%d, got %d", MaxSiblingFetches, suite.Dedup.FetchedSiblings)
		}
	})
}

func TestStaleSiblingBranchUsesOwnMergeBaseWithZeroFalseConflicts(t *testing.T) {
	t.Run("local_dedup_stale_sibling_no_false_conflict", func(t *testing.T) {
		repoDir := t.TempDir()
		gitExec := func(args ...string) string {
			t.Helper()
			cmd := exec.Command("git", args...)
			cmd.Dir = repoDir
			cmd.Env = append(os.Environ(),
				"GIT_AUTHOR_NAME=Test",
				"GIT_AUTHOR_EMAIL=test@example.com",
				"GIT_COMMITTER_NAME=Test",
				"GIT_COMMITTER_EMAIL=test@example.com",
			)
			out, err := cmd.CombinedOutput()
			if err != nil {
				t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
			}
			return strings.TrimSpace(string(out))
		}

		gitExec("init", "-b", "main")
		if err := os.WriteFile(filepath.Join(repoDir, "shared.go"), []byte("package app\n\nconst Version = 1\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		gitExec("add", "shared.go")
		gitExec("commit", "-m", "c0 base")
		c0SHA := gitExec("rev-parse", "HEAD")

		// Stale sibling PR #20 branches from C0 and edits only sibling_only.go.
		gitExec("checkout", "-b", "pr-stale-sibling", c0SHA)
		if err := os.WriteFile(filepath.Join(repoDir, "sibling_only.go"), []byte("package app\n\nfunc Sibling() {}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		gitExec("add", "sibling_only.go")
		gitExec("commit", "-m", "stale sibling change")
		sibHeadSHA := gitExec("rev-parse", "HEAD")

		// Main advances to C1 and updates shared.go (v1 -> v2).
		gitExec("checkout", "main")
		if err := os.WriteFile(filepath.Join(repoDir, "shared.go"), []byte("package app\n\nconst Version = 2\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		gitExec("commit", "-am", "main advances shared.go to v2")
		mainHeadSHA := gitExec("rev-parse", "HEAD")

		// Target PR #30 branches from updated main (C1) and updates shared.go (v2 -> v3).
		gitExec("checkout", "-b", "pr-target", mainHeadSHA)
		if err := os.WriteFile(filepath.Join(repoDir, "shared.go"), []byte("package app\n\nconst Version = 3\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		gitExec("commit", "-am", "target updates shared.go to v3")
		targetHeadSHA := gitExec("rev-parse", "HEAD")
		gitExec("checkout", "--detach", targetHeadSHA)

		noAuthEnv := append(allowlistedSubprocessEnv(t.TempDir(), t.TempDir()),
			"GIT_TERMINAL_PROMPT=0",
			"GIT_CONFIG_NOSYSTEM=1",
			"GIT_CONFIG_GLOBAL=/dev/null",
		)

		// Verify both when SiblingPR.BaseSHA is historical C0 and when GitHub
		// reports updated main tip (mainHeadSHA) as baseRefOid.
		for _, baseChoice := range []struct {
			label string
			sha   string
		}{
			{"historical_base", c0SHA},
			{"updated_main_baseRefOid", mainHeadSHA},
		} {
			report := runLocalDedup(
				context.Background(),
				repoDir,
				noAuthEnv,
				mainHeadSHA,
				targetHeadSHA,
				"main",
				[]SiblingPR{
					{Number: 20, BaseSHA: baseChoice.sha, HeadSHA: sibHeadSHA},
				},
				1,
				nil,
			)
			if len(report.Degraded) != 0 {
				t.Fatalf("[%s] expected clean non-degraded dedup, got degraded=%v", baseChoice.label, report.Degraded)
			}
			if report.HasBlockingCollision() {
				t.Fatalf("[%s] stale sibling must NOT trigger false conflict/duplicate: %+v", baseChoice.label, report.Overlaps)
			}
			if len(report.Overlaps) != 0 {
				t.Fatalf("[%s] stale sibling must NOT report unrelated file overlap on shared.go: %+v", baseChoice.label, report.Overlaps)
			}
		}
	})

	t.Run("cli_runner_deepens_stale_sibling_and_degrades_on_unresolved_merge_base", func(t *testing.T) {
		const token = "ghs_stale_sibling_token"
		fx := newGitHTTPFixture(t, token)
		c0SHA := fx.commitFile("shared.go", "package app\n\nconst Version = 1\n", "c0 base")

		// Stale sibling PR #20 branches from C0.
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-stale", c0SHA)
		sibHeadSHA := fx.commitFile("sibling_only.go", "package app\n\nfunc Sibling() {}\n", "stale sibling")

		// Main advances 10 commits ahead of C0 (exceeding InitialFetchDepth=3) and edits shared.go.
		runGit(t, fx.workDir, "checkout", "--quiet", "main")
		_ = fx.commitN(9, "main_advance")
		mainHeadSHA := fx.commitFile("shared.go", "package app\n\nconst Version = 2\n", "main updates shared.go")

		// Target PR branches from updated main and edits shared.go.
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-target", mainHeadSHA)
		targetHeadSHA := fx.commitFile("shared.go", "package app\n\nconst Version = 3\n", "target updates shared.go")

		// Orphan sibling PR #99 has unrelated history so merge-base cannot resolve.
		runGit(t, fx.workDir, "checkout", "--quiet", "--orphan", "pr-orphan")
		runGit(t, fx.workDir, "rm", "-rf", "--quiet", ".")
		orphanHeadSHA := fx.commitFile("orphan.go", "package orphan\n", "orphan commit")
		fx.pushAll()

		fakeDevMap := writeFakeStage4DevMap(t)
		runner := &CLIRunner{
			DevCouncilBin:     writeFakeDevCouncil(t),
			DevMapBin:         fakeDevMap,
			Timeout:           30 * time.Second,
			InitialFetchDepth: 3,
			MaxFetchDepth:     50,
			MaxDeepenAttempts: 6,
		}

		// Case 1: Stale sibling resolves via bounded deepening with zero false conflicts.
		cleanSuite, err := runner.RunSuite(context.Background(), RunRequest{
			Owner:        "acme",
			Repo:         "widget",
			CloneURL:     fx.cloneURL,
			InstallToken: token,
			BaseRef:      "main",
			BaseSHA:      mainHeadSHA,
			HeadSHA:      targetHeadSHA,
			Private:      true,
			Siblings: []SiblingPR{
				{Number: 20, BaseSHA: c0SHA, HeadSHA: sibHeadSHA},
			},
		})
		if err != nil {
			t.Fatalf("RunSuite (stale sibling) failed: %v", err)
		}
		if len(cleanSuite.Dedup.Degraded) != 0 {
			t.Fatalf("expected clean dedup after bounded deepening, got degraded=%v", cleanSuite.Dedup.Degraded)
		}
		if cleanSuite.Dedup.HasBlockingCollision() || len(cleanSuite.Dedup.Overlaps) != 0 {
			t.Fatalf("expected zero false conflicts/overlaps for stale sibling, got %+v", cleanSuite.Dedup.Overlaps)
		}
		if !fx.authVerified.Load() {
			t.Fatal("expected HTTP Basic auth token to be used during fetch/deepen")
		}

		// Case 2: Orphan sibling with unresolved merge-base degrades fail-closed.
		degradedSuite, err := runner.RunSuite(context.Background(), RunRequest{
			Owner:        "acme",
			Repo:         "widget",
			CloneURL:     fx.cloneURL,
			InstallToken: token,
			BaseRef:      "main",
			BaseSHA:      mainHeadSHA,
			HeadSHA:      targetHeadSHA,
			Private:      true,
			Siblings: []SiblingPR{
				{Number: 99, BaseSHA: mainHeadSHA, HeadSHA: orphanHeadSHA},
			},
		})
		if err != nil {
			t.Fatalf("RunSuite (orphan sibling) should degrade dedup rather than abort suite: %v", err)
		}
		if !slices.Contains(degradedSuite.Dedup.Degraded, "sibling_merge_base_failed_pr_99") {
			t.Fatalf("expected sibling_merge_base_failed_pr_99 in Dedup.Degraded, got %v", degradedSuite.Dedup.Degraded)
		}
		srv := NewServer(ServerConfig{WebhookSecret: testSecret})
		defer srv.Shutdown(context.Background())
		cr := srv.buildDedupCheckRun(context.Background(), targetHeadSHA, degradedSuite.Dedup)
		if cr.Conclusion != "failure" {
			t.Fatalf("expected unresolved sibling merge-base to conclude failure, got %q", cr.Conclusion)
		}
	})
}

func TestWebhookCheckRunsPublishMergeQueuePlanForPullRequestAndMergeGroup(t *testing.T) {
	hasConflicts := true
	plan := &devmap.MergeQueuePlanReport{
		Status:            "conflicts",
		Verified:          true,
		CSRGraphAvailable: true,
		HasConflicts:      &hasConflicts,
		TargetsRequested:  3,
		TargetsAnalyzed:   3,
		Targets: []devmap.MergeQueueTargetRisk{
			{Target: testHeadSHA, RiskScore: 10, RiskTier: "low", BlastRadius: 1, ConflictDegree: 0, TouchedSymbols: 1, BatchIndex: 0, Rank: 1},
			{Target: "3333333333333333333333333333333333333333", RiskScore: 35, RiskTier: "medium", BlastRadius: 1, ConflictDegree: 1, TouchedSymbols: 1, BatchIndex: 0, Rank: 2},
			{Target: "4444444444444444444444444444444444444444", RiskScore: 45, RiskTier: "medium", BlastRadius: 2, ConflictDegree: 1, TouchedSymbols: 1, BatchIndex: 1, Rank: 3},
		},
		RecommendedOrder: []string{testHeadSHA, "3333333333333333333333333333333333333333", "4444444444444444444444444444444444444444"},
		ConflictMatrix: []devmap.MergeQueueConflictEdge{
			{
				TargetA:             "3333333333333333333333333333333333333333",
				TargetB:             "4444444444444444444444444444444444444444",
				Relation:            "caller_callee_1hop",
				CallerCalleeLinks:   1,
				DependencyDirection: "a_calls_b",
			},
		},
		CompatibleBatches: []devmap.CompatibleBatch{
			{BatchIndex: 0, Targets: []string{testHeadSHA, "3333333333333333333333333333333333333333"}, MaxRiskScore: 35, TotalRiskScore: 45},
			{BatchIndex: 1, Targets: []string{"4444444444444444444444444444444444444444"}, MaxRiskScore: 45, TotalRiskScore: 45},
		},
	}
	labels := map[string]string{
		testHeadSHA: "pr-42",
		"3333333333333333333333333333333333333333": "pr-17",
		"4444444444444444444444444444444444444444": "pr-18",
	}

	mgBody, err := json.Marshal(MergeGroupEvent{
		Action: "checks_requested",
		MergeGroup: MergeGroupBody{
			BaseRef: "refs/heads/main",
			BaseSHA: testBaseSHA,
			HeadRef: "refs/heads/gh-readonly-queue/main/pr-42",
			HeadSHA: testHeadSHA,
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
	})
	if err != nil {
		t.Fatalf("marshal merge_group: %v", err)
	}

	for _, tc := range []struct {
		name      string
		eventType string
		payload   []byte
	}{
		{"pull_request", "pull_request", makePRPayload(t, false, "public")},
		{"merge_group", "merge_group", mgBody},
	} {
		t.Run(tc.name, func(t *testing.T) {
			sig := ComputeWebhookSignature(testSecret, tc.payload)
			gh := &fakeGitHub{}
			runner := &fakeSuiteRunner{
				result: SuiteResult{
					PRGate: passingReport(),
					Verify: VerifyReport{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, Verdict: VerifyVerdictPassed, Passed: true},
					Dedup: DedupReport{
						BaseRef:           "main",
						BaseSHA:           testBaseSHA,
						HeadSHA:           testHeadSHA,
						InspectedSiblings: 2,
						FetchedSiblings:   2,
						MergeQueuePlan:    plan,
						MergeQueueLabels:  labels,
					},
				},
			}
			srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: runner})
			defer srv.Shutdown(context.Background())

			rec := postWebhook(srv.Handler(), tc.payload, sig, "delivery-mq-"+tc.name, tc.eventType)
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
			}
			waitIdle(t, srv)

			completed := gh.allCompletedCheckRuns()
			for _, wantName := range []string{CheckRunName, VerifyCheckRunName} {
				if completed[wantName].Conclusion != "success" {
					t.Fatalf("%s conclusion=%q, want success", wantName, completed[wantName].Conclusion)
				}
			}
			if completed[DedupCheckRunName].Conclusion != "failure" {
				t.Fatalf("%s conclusion=%q, want failure on conflicting merge-queue plan", DedupCheckRunName, completed[DedupCheckRunName].Conclusion)
			}
			summary := completed[DedupCheckRunName].Output.Summary
			for _, want := range []string{
				"#### DevMap Merge Queue Plan",
				"Recommended Merge Order",
				"Semantic Conflict Matrix",
				"caller_callee_1hop",
				"Compatible Batches",
				"Batch 1",
				"Batch 2",
				"pr-42",
				"pr-17",
			} {
				if !strings.Contains(summary, want) {
					t.Fatalf("expected %q in %s summary, got:\n%s", want, DedupCheckRunName, summary)
				}
			}
		})
	}

	// Degraded plan renders explicit degraded status and verified=false.
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	degradedCR := srv.buildDedupCheckRun(context.Background(), testHeadSHA, DedupReport{
		BaseRef: "main",
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		MergeQueuePlan: &devmap.MergeQueuePlanReport{
			Status:         "degraded",
			Verified:       false,
			DegradedReason: "CSR graph sidecar unavailable",
		},
	})
	if degradedCR.Conclusion != "failure" {
		t.Fatalf("expected degraded planner to conclude failure, got %q", degradedCR.Conclusion)
	}
	if !strings.Contains(degradedCR.Output.Summary, "`degraded` (verified: `false`)") {
		t.Fatalf("expected degraded planner banner in summary, got:\n%s", degradedCR.Output.Summary)
	}
}

// writeFakeStage4DevMap writes a devmap stand-in that answers each command
// Stage 4 runs against the base worktree: the client's capability probe
// (`manifest --help` must name --graph-output), `build` (an unchanged build
// reports no counts, so no status read-back follows) and `merge-queue-plan`,
// which reports a clean, verified plan. A stub that printed the plan for
// every command failed the probe, so the base index build degraded and the
// degraded plan blocked as a collision.
func writeFakeStage4DevMap(t *testing.T) string {
	t.Helper()
	const script = `#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    merge-queue-plan)
      printf '%s' '{"status":"clean","verified":true,"csr_graph_available":true,"has_conflicts":false,"targets_requested":2,"targets_analyzed":2}'
      exit 0 ;;
    build)
      printf '{}'
      exit 0 ;;
    --help)
      echo 'Usage: devmap manifest [OPTIONS]'
      echo '      --graph-output <PATH>'
      exit 0 ;;
  esac
done
echo "fake devmap: unexpected command: $*" >&2
exit 2
`
	path := filepath.Join(t.TempDir(), "fake-devmap")
	if err := os.WriteFile(path, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}
	return path
}
