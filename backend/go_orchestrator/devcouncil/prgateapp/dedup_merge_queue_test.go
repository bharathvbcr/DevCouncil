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

func TestFallbackDedupLegacyRunnerFailsClosed(t *testing.T) {
	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)
	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	rec := postWebhook(srv.Handler(), body, sig, "delivery-legacy-fallback-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	completed := gh.allCompletedCheckRuns()
	dedupCR, ok := completed[DedupCheckRunName]
	if !ok {
		t.Fatalf("missing %s check run; got %+v", DedupCheckRunName, completed)
	}
	if dedupCR.Conclusion != "failure" {
		t.Fatalf("legacy Runner fallbackDedup MUST fail closed (conclusion=failure), got %q", dedupCR.Conclusion)
	}
	if !strings.Contains(dedupCR.Output.Summary, "legacy_runner_local_dedup_skipped") {
		t.Fatalf("expected degraded reason legacy_runner_local_dedup_skipped in summary:\n%s", dedupCR.Output.Summary)
	}
}

func TestSiblingTruncationFailsClosed(t *testing.T) {
	t.Run("max_sibling_prs_50", func(t *testing.T) {
		openPRs := make([]OpenPullRequest, 0, MaxSiblingPRs+1)
		for i := 1; i <= MaxSiblingPRs+1; i++ {
			openPRs = append(openPRs, OpenPullRequest{
				Number: i,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: testBaseSHA},
				Head:   GitCommitRef{Ref: fmt.Sprintf("feat-%d", i), SHA: fmt.Sprintf("%040x", i+1000)},
			})
		}
		gh := &fakeGitHub{
			openPRs: openPRs,
			prFiles: map[int][]PullRequestFile{
				999: {{Filename: "pkg/target.go", Status: "modified"}},
			},
		}
		srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh})
		defer srv.Shutdown(context.Background())

		job := prGateJob{
			eventType:  "pull_request",
			baseRef:    "main",
			baseSHA:    testBaseSHA,
			headSHA:    testHeadSHA,
			pullNumber: 999,
			owner:      "acme",
			repoName:   "widget",
		}
		_, _, degraded := srv.discoverSiblingPRs(context.Background(), "tok", job)
		cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, DedupReport{
			BaseRef:  "main",
			BaseSHA:  testBaseSHA,
			HeadSHA:  testHeadSHA,
			Degraded: degraded,
		})
		if cr.Conclusion != "failure" {
			t.Fatalf("MaxSiblingPRs truncation MUST fail closed, got conclusion=%q degraded=%v", cr.Conclusion, degraded)
		}
		if !strings.Contains(cr.Output.Summary, "max_sibling_prs_truncated") {
			t.Fatalf("expected max_sibling_prs_truncated in summary, got degraded=%v\n%s", degraded, cr.Output.Summary)
		}
	})

	t.Run("max_sibling_fetches_10", func(t *testing.T) {
		const total = MaxSiblingFetches + 2
		openPRs := make([]OpenPullRequest, 0, total)
		prFiles := map[int][]PullRequestFile{
			999: {{Filename: "pkg/shared.go", Status: "modified"}},
		}
		for i := 1; i <= total; i++ {
			openPRs = append(openPRs, OpenPullRequest{
				Number: i,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: testBaseSHA},
				Head:   GitCommitRef{Ref: fmt.Sprintf("feat-%d", i), SHA: fmt.Sprintf("%040x", i+2000)},
			})
			prFiles[i] = []PullRequestFile{{Filename: "pkg/shared.go", Status: "modified"}}
		}
		gh := &fakeGitHub{
			openPRs: openPRs,
			prFiles: prFiles,
		}
		srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh})
		defer srv.Shutdown(context.Background())

		job := prGateJob{
			eventType:  "pull_request",
			baseRef:    "main",
			baseSHA:    testBaseSHA,
			headSHA:    testHeadSHA,
			pullNumber: 999,
			owner:      "acme",
			repoName:   "widget",
		}
		siblings, _, degraded := srv.discoverSiblingPRs(context.Background(), "tok", job)
		if len(siblings) != MaxSiblingFetches {
			t.Fatalf("expected %d bounded siblings, got %d", MaxSiblingFetches, len(siblings))
		}
		cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, DedupReport{
			BaseRef:  "main",
			BaseSHA:  testBaseSHA,
			HeadSHA:  testHeadSHA,
			Degraded: degraded,
		})
		if cr.Conclusion != "failure" {
			t.Fatalf("MaxSiblingFetches truncation MUST fail closed, got conclusion=%q degraded=%v", cr.Conclusion, degraded)
		}
		if !strings.Contains(cr.Output.Summary, "max_sibling_fetches_truncated") {
			t.Fatalf("expected max_sibling_fetches_truncated in summary, got degraded=%v\n%s", degraded, cr.Output.Summary)
		}
	})

	t.Run("cli_runner_sibling_fetch_cap", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitFile("base.txt", "base\n", "base")

		runGit(t, fx.workDir, "checkout", "-b", "target", baseSHA)
		headSHA := fx.commitFile("target.txt", "target\n", "target")

		siblings := make([]SiblingPR, 0, MaxSiblingFetches+2)
		for i := 1; i <= MaxSiblingFetches+2; i++ {
			branch := fmt.Sprintf("sib-%d", i)
			runGit(t, fx.workDir, "checkout", "-b", branch, baseSHA)
			sha := fx.commitFile(fmt.Sprintf("sib-%d.txt", i), fmt.Sprintf("sib %d\n", i), branch)
			siblings = append(siblings, SiblingPR{Number: i, HeadSHA: sha})
		}
		fx.pushAll()

		fakeDevCouncil := filepath.Join(t.TempDir(), "fake-devcouncil.sh")
		script := "#!/bin/sh\njson_out=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--json-out\" ]; then shift; json_out=\"$1\"; fi\n  shift\ndone\ncat > \"$json_out\" <<'EOF'\n{\"schema_version\":\"devcouncil.pr_gate/v1\",\"outcome\":\"success\",\"summary\":{\"changed_files\":1,\"blocking_findings\":0}}\nEOF\nexit 0\n"
		if err := os.WriteFile(fakeDevCouncil, []byte(script), 0o700); err != nil {
			t.Fatal(err)
		}

		runner := &CLIRunner{
			DevCouncilBin: fakeDevCouncil,
			Timeout:       30 * time.Second,
		}
		suite, err := runner.RunSuite(context.Background(), RunRequest{
			Owner:             "acme",
			Repo:              "widget",
			CloneURL:          fx.cloneURL,
			BaseRef:           "main",
			BaseSHA:           baseSHA,
			HeadSHA:           headSHA,
			PullNumber:        99,
			EventType:         "pull_request",
			Siblings:          siblings,
			InspectedSiblings: len(siblings),
		})
		if err != nil {
			t.Fatalf("RunSuite: %v", err)
		}
		srv := NewServer(ServerConfig{WebhookSecret: testSecret})
		defer srv.Shutdown(context.Background())
		cr := srv.buildDedupCheckRun(context.Background(), headSHA, suite.Dedup)
		if cr.Conclusion != "failure" {
			t.Fatalf("CLIRunner sibling fetch truncation MUST fail closed, got conclusion=%q degraded=%v", cr.Conclusion, suite.Dedup.Degraded)
		}
		if !strings.Contains(cr.Output.Summary, "max_sibling_fetches_truncated") {
			t.Fatalf("expected max_sibling_fetches_truncated in summary, got degraded=%v\n%s", suite.Dedup.Degraded, cr.Output.Summary)
		}
	})
}

func TestMergeGroupFiltersByFileOverlap(t *testing.T) {
	const total = MaxSiblingFetches + 2
	openPRs := make([]OpenPullRequest, 0, total)
	prFiles := make(map[int][]PullRequestFile, total)
	for i := 1; i <= total; i++ {
		openPRs = append(openPRs, OpenPullRequest{
			Number: i,
			State:  "open",
			Base:   GitCommitRef{Ref: "main", SHA: testBaseSHA},
			Head:   GitCommitRef{Ref: fmt.Sprintf("feat-%d", i), SHA: fmt.Sprintf("%040x", i+3000)},
		})
		if i == total {
			prFiles[i] = []PullRequestFile{{Filename: "pkg/shared.go", Status: "modified"}}
		} else {
			prFiles[i] = []PullRequestFile{{Filename: fmt.Sprintf("pkg/unrelated_%d.go", i), Status: "modified"}}
		}
	}

	gh := &fakeGitHub{
		openPRs:      openPRs,
		prFiles:      prFiles,
		compareFiles: []PullRequestFile{{Filename: "pkg/shared.go", Status: "modified"}},
	}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh})
	defer srv.Shutdown(context.Background())

	// Note: PR #12 is the ONLY overlapping PR on pkg/shared.go, while PRs #1..#11 are unrelated.
	// On baseline main, merge_group blindly takes candidates[:10] (PRs #1..#10) and drops PR #12!
	job := prGateJob{
		eventType:  "merge_group",
		baseRef:    "main",
		baseSHA:    testBaseSHA,
		headSHA:    testHeadSHA,
		pullNumber: 0,
		owner:      "acme",
		repoName:   "widget",
	}
	siblings, _, degraded := srv.discoverSiblingPRs(context.Background(), "tok", job)
	foundOverlapping := false
	for _, sib := range siblings {
		if sib.Number == total {
			foundOverlapping = true
			break
		}
	}
	if !foundOverlapping {
		t.Fatalf("merge_group MUST select overlapping PR #%d instead of blindly taking first %d by number; got %+v", total, MaxSiblingFetches, siblings)
	}
	if len(degraded) == 0 {
		t.Fatalf("expected truncation degraded code when %d > %d siblings exist for merge_group", total, MaxSiblingFetches)
	}
}

func TestOneHopCrossFileSemanticConflictFailsClosed(t *testing.T) {
	fx := newGitHTTPFixture(t, "ghs_secret_install_token_for_semantic_test")
	baseSHA := fx.commitFile("callee.go", "package app\n\nfunc Helper(x int) int {\n\treturn x + 1\n}\n", "add callee")
	baseSHA = fx.commitFile("caller.go", "package app\n\nfunc Run() int {\n\treturn Helper(1)\n}\n", "add caller")

	// Target PR modifies callee.go (changes Helper signature)
	runGit(t, fx.workDir, "checkout", "-b", "pr-target", baseSHA)
	headSHA := fx.commitFile("callee.go", "package app\n\nfunc Helper(x, y int) int {\n\treturn x + y\n}\n", "change Helper signature")

	// Sibling PR #201 modifies caller.go (different file: 0 lexical overlap, clean 3-way merge!)
	runGit(t, fx.workDir, "checkout", "-b", "pr-sibling", baseSHA)
	sibSHA := fx.commitFile("caller.go", "package app\n\nfunc Run() int {\n\treturn Helper(42)\n}\n", "update caller")
	fx.pushAll()

	binDir := t.TempDir()
	fakeDevCouncil := filepath.Join(binDir, "fake-devcouncil.sh")
	dcScript := "#!/bin/sh\njson_out=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--json-out\" ]; then shift; json_out=\"$1\"; fi\n  shift\ndone\ncat > \"$json_out\" <<'EOF'\n{\"schema_version\":\"devcouncil.pr_gate/v1\",\"outcome\":\"success\",\"summary\":{\"changed_files\":1,\"blocking_findings\":0}}\nEOF\nexit 0\n"
	if err := os.WriteFile(fakeDevCouncil, []byte(dcScript), 0o700); err != nil {
		t.Fatal(err)
	}

	fakeDevMap := filepath.Join(binDir, "fake-devmap.sh")
	dmScript := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  manifest)
    echo "Usage: devmap manifest --graph-output"
    exit 0
    ;;
  status)
    echo '{"db_path":"/tmp/devmap.sqlite","generation_id":1,"host_contract_version":2,"schema_relation":"current","reader_ready":true,"query_ready":true,"capabilities":{"semantic_conflicts":true}}'
    exit 0
    ;;
  build)
    echo '{"ok":true}'
    exit 0
    ;;
  semantic-conflicts)
    echo '{"target_a":"` + headSHA + `","target_b":"` + sibSHA + `","base_head_sha":"` + baseSHA + `","csr_graph_available":true,"csr_generation":1,"degraded_reason":null,"has_conflicts":true,"relation":"caller_callee_1hop","direct_dirty_node_overlap":0,"caller_callee_linked_nodes":1,"direct_symbols":[],"caller_callee_links":[{"caller_file":"caller.go","caller_symbol":"app.Run","caller_line":3,"callee_file":"callee.go","callee_symbol":"app.Helper","callee_line":3}],"diagnostics_truncated":false,"truncated":false}'
    exit 0
    ;;
  *)
    echo "unexpected devmap args: $*" >&2
    exit 2
    ;;
esac
`
	if err := os.WriteFile(fakeDevMap, []byte(dmScript), 0o700); err != nil {
		t.Fatal(err)
	}

	runner := &CLIRunner{
		DevCouncilBin: fakeDevCouncil,
		DevMapBin:     fakeDevMap,
		BuildIndex:    true,
		Timeout:       30 * time.Second,
	}
	suite, err := runner.RunSuite(context.Background(), RunRequest{
		Owner:             "acme",
		Repo:              "widget",
		CloneURL:          fx.cloneURL,
		InstallToken:      "ghs_secret_install_token_for_semantic_test",
		BaseRef:           "main",
		BaseSHA:           baseSHA,
		HeadSHA:           headSHA,
		PullNumber:        200,
		EventType:         "pull_request",
		Siblings:          []SiblingPR{{Number: 201, HeadSHA: sibSHA}},
		InspectedSiblings: 1,
	})
	if err != nil {
		t.Fatalf("RunSuite: %v", err)
	}
	if !suite.Dedup.HasBlockingCollision() {
		t.Fatalf("1-hop cross-file semantic conflict MUST be a blocking collision; got %+v", suite.Dedup)
	}

	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	cr := srv.buildDedupCheckRun(context.Background(), headSHA, suite.Dedup)
	if cr.Conclusion != "failure" {
		t.Fatalf("1-hop cross-file semantic conflict MUST fail devcouncil/pr-dedup, got conclusion=%q", cr.Conclusion)
	}
	for _, want := range []string{"caller.go:3", "callee.go:3", "app.Run", "app.Helper"} {
		if !strings.Contains(cr.Output.Summary, want) {
			t.Fatalf("expected summary to cite %q:\n%s", want, cr.Output.Summary)
		}
	}
	if len(cr.Output.Annotations) == 0 || cr.Output.Annotations[0].AnnotationLevel != "failure" {
		t.Fatalf("expected failure annotation for semantic conflict, got %+v", cr.Output.Annotations)
	}
}

func TestSemanticConflictDegradedCSRFailsClosed(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("a.go", "package app\nfunc A() {}\n", "base")
	runGit(t, fx.workDir, "checkout", "-b", "pr-target", baseSHA)
	headSHA := fx.commitFile("a.go", "package app\nfunc A() { _ = 1 }\n", "target")
	runGit(t, fx.workDir, "checkout", "-b", "pr-sib", baseSHA)
	sibSHA := fx.commitFile("b.go", "package app\nfunc B() {}\n", "sib")
	fx.pushAll()

	binDir := t.TempDir()
	fakeDevCouncil := filepath.Join(binDir, "fake-devcouncil.sh")
	dcScript := "#!/bin/sh\njson_out=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--json-out\" ]; then shift; json_out=\"$1\"; fi\n  shift\ndone\ncat > \"$json_out\" <<'EOF'\n{\"schema_version\":\"devcouncil.pr_gate/v1\",\"outcome\":\"success\",\"summary\":{\"changed_files\":1,\"blocking_findings\":0}}\nEOF\nexit 0\n"
	if err := os.WriteFile(fakeDevCouncil, []byte(dcScript), 0o700); err != nil {
		t.Fatal(err)
	}

	fakeDevMap := filepath.Join(binDir, "fake-devmap.sh")
	dmScript := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  manifest)
    echo "Usage: devmap manifest --graph-output"
    exit 0
    ;;
  status)
    echo '{"db_path":"/tmp/devmap.sqlite","generation_id":1,"host_contract_version":2,"schema_relation":"current","reader_ready":true,"query_ready":true,"capabilities":{"semantic_conflicts":true}}'
    exit 0
    ;;
  build)
    echo '{"ok":true}'
    exit 0
    ;;
  semantic-conflicts)
    echo '{"target_a":"` + headSHA + `","target_b":"` + sibSHA + `","base_head_sha":"` + baseSHA + `","csr_graph_available":false,"csr_generation":null,"degraded_reason":"CSR graph sidecar unavailable","has_conflicts":false,"relation":null,"direct_dirty_node_overlap":0,"caller_callee_linked_nodes":0,"direct_symbols":[],"caller_callee_links":[],"diagnostics_truncated":false,"truncated":false}'
    exit 0
    ;;
  *)
    exit 2
    ;;
esac
`
	if err := os.WriteFile(fakeDevMap, []byte(dmScript), 0o700); err != nil {
		t.Fatal(err)
	}

	runner := &CLIRunner{
		DevCouncilBin: fakeDevCouncil,
		DevMapBin:     fakeDevMap,
		BuildIndex:    true,
		Timeout:       30 * time.Second,
	}
	suite, err := runner.RunSuite(context.Background(), RunRequest{
		Owner:             "acme",
		Repo:              "widget",
		CloneURL:          fx.cloneURL,
		BaseRef:           "main",
		BaseSHA:           baseSHA,
		HeadSHA:           headSHA,
		PullNumber:        300,
		EventType:         "pull_request",
		Siblings:          []SiblingPR{{Number: 301, HeadSHA: sibSHA}},
		InspectedSiblings: 1,
	})
	if err != nil {
		t.Fatalf("RunSuite: %v", err)
	}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	cr := srv.buildDedupCheckRun(context.Background(), headSHA, suite.Dedup)
	if cr.Conclusion != "failure" {
		t.Fatalf("degraded CSR MUST fail closed, got conclusion=%q degraded=%v", cr.Conclusion, suite.Dedup.Degraded)
	}
	if !strings.Contains(cr.Output.Summary, "semantic_conflicts_csr_degraded_pr_301") {
		t.Fatalf("expected semantic_conflicts_csr_degraded_pr_301 in summary:\n%s", cr.Output.Summary)
	}
}

func TestRealDevMapOneHopCrossFileSemanticConflict(t *testing.T) {
	devmapBin := strings.TrimSpace(os.Getenv("DEVMAP_BIN"))
	if devmapBin == "" {
		candidate, err := filepath.Abs(filepath.Join("..", "..", "..", "..", "rust", "target", "debug", "devmap"))
		if err == nil {
			if _, statErr := os.Stat(candidate); statErr == nil {
				devmapBin = candidate
			}
		}
	}
	if devmapBin == "" {
		t.Skip("real devmap binary not built at rust/target/debug/devmap and DEVMAP_BIN unset")
	}

	fx := newGitHTTPFixture(t, "ghs_real_devmap_token_123")
	_ = fx.commitFile("go.mod", "module example.com/app\n\ngo 1.22\n", "init go.mod")
	_ = fx.commitFile("callee.go", "package app\n\nfunc Helper(x int) int {\n\treturn x + 1\n}\n", "add callee")
	baseSHA := fx.commitFile("caller.go", "package app\n\nfunc Run() int {\n\treturn Helper(1)\n}\n", "add caller")

	runGit(t, fx.workDir, "checkout", "-b", "pr-target", baseSHA)
	headSHA := fx.commitFile("callee.go", "package app\n\nfunc Helper(x, y int) int {\n\treturn x + y\n}\n", "change Helper signature")

	runGit(t, fx.workDir, "checkout", "-b", "pr-sibling", baseSHA)
	sibSHA := fx.commitFile("caller.go", "package app\n\nfunc Run() int {\n\treturn Helper(42)\n}\n", "update Run caller")
	fx.pushAll()

	fakeDevCouncil := filepath.Join(t.TempDir(), "fake-devcouncil.sh")
	dcScript := "#!/bin/sh\njson_out=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--json-out\" ]; then shift; json_out=\"$1\"; fi\n  shift\ndone\ncat > \"$json_out\" <<'EOF'\n{\"schema_version\":\"devcouncil.pr_gate/v1\",\"outcome\":\"success\",\"summary\":{\"changed_files\":1,\"blocking_findings\":0}}\nEOF\nexit 0\n"
	if err := os.WriteFile(fakeDevCouncil, []byte(dcScript), 0o700); err != nil {
		t.Fatal(err)
	}

	runner := &CLIRunner{
		DevCouncilBin: fakeDevCouncil,
		DevMapBin:     devmapBin,
		BuildIndex:    true,
		Timeout:       60 * time.Second,
	}
	suite, err := runner.RunSuite(context.Background(), RunRequest{
		Owner:             "acme",
		Repo:              "widget",
		CloneURL:          fx.cloneURL,
		InstallToken:      "ghs_real_devmap_token_123",
		BaseRef:           "main",
		BaseSHA:           baseSHA,
		HeadSHA:           headSHA,
		PullNumber:        400,
		EventType:         "pull_request",
		Siblings:          []SiblingPR{{Number: 401, HeadSHA: sibSHA}},
		InspectedSiblings: 1,
	})
	if err != nil {
		t.Fatalf("RunSuite with real devmap: %v", err)
	}
	if len(suite.Dedup.Degraded) != 0 {
		t.Fatalf("expected non-degraded real devmap semantic conflict run, got degraded=%v", suite.Dedup.Degraded)
	}
	if !suite.Dedup.HasBlockingCollision() {
		t.Fatalf("expected real devmap to detect 1-hop cross-file semantic conflict, got %+v", suite.Dedup)
	}
	if len(suite.Dedup.Overlaps) != 1 || !suite.Dedup.Overlaps[0].HasSemanticConflict {
		t.Fatalf("expected semantic conflict overlap for PR #401, got %+v", suite.Dedup.Overlaps)
	}
	ov := suite.Dedup.Overlaps[0]
	if len(ov.CallerCalleeLinks) == 0 {
		t.Fatalf("expected at least one caller_callee_link from real devmap, got %+v", ov)
	}
	link := ov.CallerCalleeLinks[0]
	if link.CallerFile != "caller.go" || link.CalleeFile != "callee.go" || link.CallerLine <= 0 || link.CalleeLine <= 0 {
		t.Fatalf("expected caller.go:line -> callee.go:line citation, got %+v", link)
	}

	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	cr := srv.buildDedupCheckRun(context.Background(), headSHA, suite.Dedup)
	if cr.Conclusion != "failure" {
		t.Fatalf("expected failure conclusion, got %q", cr.Conclusion)
	}
	if !strings.Contains(cr.Output.Summary, "caller.go:") || !strings.Contains(cr.Output.Summary, "callee.go:") {
		t.Fatalf("expected file:line citations in summary:\n%s", cr.Output.Summary)
	}
}


