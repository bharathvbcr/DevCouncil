package prgateapp

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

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
	if gotPermissions["contents"] != "read" || gotPermissions["checks"] != "write" || gotPermissions["pull_requests"] != "write" || gotPermissions["issues"] != "write" {
		t.Fatalf("expected contents:read, checks:write, pull_requests:write, issues:write; got %+v", gotPermissions)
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
