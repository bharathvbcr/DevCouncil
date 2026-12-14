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

	prs, prsTruncated, err := client.ListOpenPullRequests(context.Background(), token, "acme", "widget", "refs/heads/main", 50)
	if err != nil {
		t.Fatalf("ListOpenPullRequests: %v", err)
	}
	if prsTruncated {
		t.Fatalf("expected prsTruncated=false without Link header")
	}
	if gotBaseQuery != "main" {
		t.Fatalf("expected normalized base=main query, got %q", gotBaseQuery)
	}
	if len(prs) != 1 || prs[0].Number != 10 {
		t.Fatalf("unexpected open PRs: %+v", prs)
	}

	files, filesTruncated, err := client.ListPullRequestFiles(context.Background(), token, "acme", "widget", 10, 100)
	if err != nil {
		t.Fatalf("ListPullRequestFiles: %v", err)
	}
	if filesTruncated {
		t.Fatalf("expected filesTruncated=false without Link header")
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

func TestParseMergeGroupPullNumber(t *testing.T) {
	cases := []struct {
		ref  string
		want int
	}{
		{ref: "refs/heads/gh-readonly-queue/main/pr-42-1234567890abcdef", want: 42},
		{ref: "refs/heads/gh-readonly-queue/main/pr-42", want: 42},
		{ref: "refs/heads/gh-readonly-queue/release/v2.0/pr-105-deadbeef", want: 105},
		{ref: "pr-7", want: 7},
		{ref: "pr-99-abcdef", want: 99},
		{ref: "refs/heads/main", want: 0},
		{ref: "refs/heads/gh-readonly-queue/main/pr-0", want: 0},
		{ref: "refs/heads/gh-readonly-queue/main/pr-42foo", want: 0},
		{ref: "", want: 0},
	}
	for _, tc := range cases {
		if got := parseMergeGroupPullNumber(tc.ref); got != tc.want {
			t.Errorf("parseMergeGroupPullNumber(%q) = %d, want %d", tc.ref, got, tc.want)
		}
	}
}

func TestMergeGroupRealCLIRunnerExcludesQueuedAndBatchedPRs(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("app.go", "package app\n\nfunc Base() {}\n", "base commit")

	// Queued PR #42: edits feature42.go
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-42", baseSHA)
	pr42Head := fx.commitFile("feature42.go", "package app\n\nfunc F42() {}\n", "feat: add F42")

	// Batched queued PR #43: edits feature43.go (also in the merge group!)
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-43", baseSHA)
	pr43Head := fx.commitFile("feature43.go", "package app\n\nfunc F43() {}\n", "feat: add F43")

	// External unrelated open sibling PR #99: edits other.go (no conflict, no duplicate)
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-99", baseSHA)
	pr99Head := fx.commitFile("other.go", "package app\n\nfunc Other() {}\n", "feat: unrelated sibling")

	// Synthetic merge_group branch batching PR #43 (merged, so pr43Head is an ancestor
	// AND commit message mentions #43) plus PR #42 (squashed/cherry-picked so its
	// SHA differs from pr42Head while having the identical patch-id — the exact
	// self-blocking scenario when PR #42 is not excluded by MergeGroup.HeadRef!).
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "gh-readonly-queue/main/pr-42", baseSHA)
	runGit(t, fx.workDir, "merge", "--quiet", "--no-ff", "pr-43", "-m", "Merge pull request #43 from acme/pr-43")
	runGit(t, fx.workDir, "cherry-pick", "--no-commit", pr42Head)
	runGit(t, fx.workDir, "commit", "--quiet", "-m", "Synthetic merge queue commit for pr-42")
	mgHeadSHA := runGit(t, fx.workDir, "rev-parse", "HEAD")

	fx.pushAll()

	fakeBin := writeFakeDevCouncil(t)
	gh := &fakeGitHub{
		openPRs: []OpenPullRequest{
			{
				Number: 42,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
				Head:   GitCommitRef{Ref: "pr-42", SHA: pr42Head},
			},
			{
				Number: 43,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
				Head:   GitCommitRef{Ref: "pr-43", SHA: pr43Head},
			},
			{
				Number: 99,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
				Head:   GitCommitRef{Ref: "pr-99", SHA: pr99Head},
			},
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner: &CLIRunner{
			DevCouncilBin: fakeBin,
			Timeout:       30 * time.Second,
		},
	})
	defer srv.Shutdown(context.Background())

	mgEvent := MergeGroupEvent{
		Action: "checks_requested",
		MergeGroup: MergeGroupBody{
			BaseRef: "refs/heads/main",
			BaseSHA: baseSHA,
			HeadRef: "refs/heads/gh-readonly-queue/main/pr-42-" + mgHeadSHA[:8],
			HeadSHA: mgHeadSHA,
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
	rec := postWebhook(srv.Handler(), body, sig, "delivery-mg-real-1", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	completed := gh.allCompletedCheckRuns()
	dedupCR, ok := completed[DedupCheckRunName]
	if !ok {
		t.Fatalf("missing %s check run; got %+v", DedupCheckRunName, completed)
	}
	if dedupCR.Conclusion != "success" {
		t.Fatalf("expected %s conclusion=success (queued PR #42 and batched PR #43 must be excluded), got %q\ntitle: %s\nsummary:\n%s",
			DedupCheckRunName, dedupCR.Conclusion, dedupCR.Output.Title, dedupCR.Output.Summary)
	}
	if strings.Contains(dedupCR.Output.Summary, "#42") || strings.Contains(dedupCR.Output.Summary, "#43") {
		t.Fatalf("queued PRs #42 and #43 must not appear as overlaps/conflicts:\n%s", dedupCR.Output.Summary)
	}
}

func TestIdenticalHeadSHADistinctSiblingTriggersDuplicatePatchFailure(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("shared.go", "package app\n\nfunc V() int { return 1 }\n", "base")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feat-shared", baseSHA)
	sharedHeadSHA := fx.commitFile("shared.go", "package app\n\nfunc V() int { return 2 }\n", "change V to 2")
	fx.pushAll()

	fakeBin := writeFakeDevCouncil(t)
	gh := &fakeGitHub{
		openPRs: []OpenPullRequest{
			{
				Number: 42,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
				Head:   GitCommitRef{Ref: "feat-shared", SHA: sharedHeadSHA},
			},
			{
				Number: 43,
				State:  "open",
				Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
				Head:   GitCommitRef{Ref: "feat-shared-dup", SHA: sharedHeadSHA},
			},
		},
		prFiles: map[int][]PullRequestFile{
			42: {{Filename: "shared.go", Status: "modified"}},
			43: {{Filename: "shared.go", Status: "modified"}},
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner: &CLIRunner{
			DevCouncilBin: fakeBin,
			Timeout:       30 * time.Second,
		},
	})
	defer srv.Shutdown(context.Background())

	ev := PullRequestEvent{
		Action: "opened",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{Ref: "main", SHA: baseSHA},
			Head:   GitCommitRef{Ref: "feat-shared", SHA: sharedHeadSHA},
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
		t.Fatalf("marshal pull_request: %v", err)
	}
	sig := ComputeWebhookSignature(testSecret, body)
	rec := postWebhook(srv.Handler(), body, sig, "delivery-ident-sha-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	completed := gh.allCompletedCheckRuns()
	dedupCR, ok := completed[DedupCheckRunName]
	if !ok {
		t.Fatalf("missing %s check run; got %+v", DedupCheckRunName, completed)
	}
	if dedupCR.Conclusion != "failure" {
		t.Fatalf("identical-SHA distinct sibling PR #43 MUST conclude failure, got %q\ntitle: %s\nsummary:\n%s",
			dedupCR.Conclusion, dedupCR.Output.Title, dedupCR.Output.Summary)
	}
	if !strings.Contains(dedupCR.Output.Title, "duplicate patch") || !strings.Contains(dedupCR.Output.Summary, "#43") {
		t.Fatalf("expected duplicate patch finding referencing #43; title=%q summary:\n%s",
			dedupCR.Output.Title, dedupCR.Output.Summary)
	}
}

func TestHTTPGitHubClientLinkHeaderPaginationSetsTruncated(t *testing.T) {
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/repos/acme/widget/pulls":
			w.Header().Set("Content-Type", "application/json")
			w.Header().Set("Link", `<https://api.github.com/repos/acme/widget/pulls?page=2>; rel="next", <https://api.github.com/repos/acme/widget/pulls?page=5>; rel="last"`)
			_, _ = w.Write([]byte(`[{"number":10,"state":"open","base":{"ref":"main","sha":"1111111111111111111111111111111111111111"},"head":{"ref":"feat-a","sha":"3333333333333333333333333333333333333333"}}]`))
		case "/repos/acme/widget/pulls/10/files":
			w.Header().Set("Content-Type", "application/json")
			w.Header().Set("Link", `<https://api.github.com/repos/acme/widget/pulls/10/files?page=2>; rel="next"`)
			_, _ = w.Write([]byte(`[{"filename":"pkg/a.go","status":"modified"}]`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{APIBase: ghSrv.URL}
	prs, prsTruncated, err := client.ListOpenPullRequests(context.Background(), "ghs_tok", "acme", "widget", "main", 50)
	if err != nil {
		t.Fatalf("ListOpenPullRequests: %v", err)
	}
	if !prsTruncated || len(prs) != 1 {
		t.Fatalf("expected prsTruncated=true and len=1, got truncated=%v len=%d", prsTruncated, len(prs))
	}

	files, filesTruncated, err := client.ListPullRequestFiles(context.Background(), "ghs_tok", "acme", "widget", 10, 100)
	if err != nil {
		t.Fatalf("ListPullRequestFiles: %v", err)
	}
	if !filesTruncated || len(files) != 1 {
		t.Fatalf("expected filesTruncated=true and len=1, got truncated=%v len=%d", filesTruncated, len(files))
	}
}

func TestPaginationAndCapTruncationsFailClosedWithDegradedReasons(t *testing.T) {
	makeSHA := func(n int) string {
		return fmt.Sprintf("%040x", n)
	}

	cases := []struct {
		name         string
		eventType    string
		setupGH      func() *fakeGitHub
		wantDegraded string
	}{
		{
			name:      "open_prs_next_page_truncated",
			eventType: "pull_request",
			setupGH: func() *fakeGitHub {
				return &fakeGitHub{
					openPRsTruncated: true,
					openPRs: []OpenPullRequest{
						{Number: 10, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: makeSHA(10)}},
					},
					prFiles: map[int][]PullRequestFile{
						42: {{Filename: "a.go"}},
						10: {{Filename: "b.go"}},
					},
				}
			},
			wantDegraded: "open_prs_truncated",
		},
		{
			name:      "open_prs_exceeds_max_sibling_prs",
			eventType: "pull_request",
			setupGH: func() *fakeGitHub {
				prs := make([]OpenPullRequest, 0, MaxSiblingPRs+2)
				for i := 1; i <= MaxSiblingPRs+2; i++ {
					prs = append(prs, OpenPullRequest{
						Number: 100 + i,
						Base:   GitCommitRef{SHA: testBaseSHA},
						Head:   GitCommitRef{SHA: makeSHA(100 + i)},
					})
				}
				return &fakeGitHub{
					openPRs: prs,
					prFiles: map[int][]PullRequestFile{
						42: {{Filename: "a.go"}},
					},
				}
			},
			wantDegraded: "open_prs_truncated",
		},
		{
			name:      "target_pr_files_truncated",
			eventType: "pull_request",
			setupGH: func() *fakeGitHub {
				return &fakeGitHub{
					openPRs: []OpenPullRequest{
						{Number: 10, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: makeSHA(10)}},
					},
					prFiles: map[int][]PullRequestFile{
						42: {{Filename: "a.go"}},
						10: {{Filename: "b.go"}},
					},
					prFilesTruncated: map[int]bool{42: true},
				}
			},
			wantDegraded: "target_pr_files_truncated",
		},
		{
			name:      "sibling_files_truncated",
			eventType: "pull_request",
			setupGH: func() *fakeGitHub {
				return &fakeGitHub{
					openPRs: []OpenPullRequest{
						{Number: 10, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: makeSHA(10)}},
					},
					prFiles: map[int][]PullRequestFile{
						42: {{Filename: "a.go"}},
						10: {{Filename: "b.go"}},
					},
					prFilesTruncated: map[int]bool{10: true},
				}
			},
			wantDegraded: "sibling_files_truncated_pr_10",
		},
		{
			name:      "pull_request_sibling_fetches_truncated",
			eventType: "pull_request",
			setupGH: func() *fakeGitHub {
				prs := make([]OpenPullRequest, 0, MaxSiblingFetches+2)
				files := map[int][]PullRequestFile{42: {{Filename: "shared.go"}}}
				for i := 1; i <= MaxSiblingFetches+2; i++ {
					num := 100 + i
					prs = append(prs, OpenPullRequest{
						Number: num,
						Base:   GitCommitRef{SHA: testBaseSHA},
						Head:   GitCommitRef{SHA: makeSHA(num)},
					})
					files[num] = []PullRequestFile{{Filename: "shared.go"}}
				}
				return &fakeGitHub{openPRs: prs, prFiles: files}
			},
			wantDegraded: "sibling_fetches_truncated",
		},
		{
			name:      "merge_group_sibling_fetches_truncated",
			eventType: "merge_group",
			setupGH: func() *fakeGitHub {
				prs := make([]OpenPullRequest, 0, MaxSiblingFetches+2)
				for i := 1; i <= MaxSiblingFetches+2; i++ {
					num := 200 + i
					prs = append(prs, OpenPullRequest{
						Number: num,
						Base:   GitCommitRef{SHA: testBaseSHA},
						Head:   GitCommitRef{SHA: makeSHA(num)},
					})
				}
				return &fakeGitHub{openPRs: prs}
			},
			wantDegraded: "sibling_fetches_truncated",
		},
		{
			name:      "invalid_sibling_head_sha_degraded",
			eventType: "pull_request",
			setupGH: func() *fakeGitHub {
				return &fakeGitHub{
					openPRs: []OpenPullRequest{
						{Number: 15, Base: GitCommitRef{SHA: testBaseSHA}, Head: GitCommitRef{SHA: ""}},
					},
				}
			},
			wantDegraded: "invalid_sibling_sha_pr_15",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			gh := tc.setupGH()
			// Use legacy fakeRunner so Server propagates discoverSiblingPRs's
			// dedupDegraded directly into fallbackDedup -> buildDedupCheckRun.
			runner := &fakeRunner{report: passingReport()}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        gh,
				Runner:        runner,
			})
			defer srv.Shutdown(context.Background())

			var body []byte
			if tc.eventType == "merge_group" {
				mg := MergeGroupEvent{
					Action: "checks_requested",
					MergeGroup: MergeGroupBody{
						BaseRef: "refs/heads/main",
						BaseSHA: testBaseSHA,
						HeadRef: "refs/heads/gh-readonly-queue/main/pr-42",
						HeadSHA: testHeadSHA,
					},
					Repository: RepositoryBody{
						ID: 42, Name: "widget", FullName: "acme/widget",
						Visibility: "public", CloneURL: "https://github.com/acme/widget.git",
						Owner: AccountOwner{ID: 1001, Login: "acme"},
					},
					Installation: InstallationRef{ID: 777},
				}
				var err error
				body, err = json.Marshal(mg)
				if err != nil {
					t.Fatal(err)
				}
			} else {
				body = makePRPayload(t, false, "public")
			}

			sig := ComputeWebhookSignature(testSecret, body)
			rec := postWebhook(srv.Handler(), body, sig, "delivery-cap-"+tc.name, tc.eventType)
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
			}
			waitIdle(t, srv)

			completed := gh.allCompletedCheckRuns()
			dedupCR, ok := completed[DedupCheckRunName]
			if !ok {
				t.Fatalf("missing %s check run", DedupCheckRunName)
			}
			if dedupCR.Conclusion != "failure" {
				t.Fatalf("expected conclusion=failure on %s, got %q\nsummary:\n%s",
					tc.wantDegraded, dedupCR.Conclusion, dedupCR.Output.Summary)
			}
			if !strings.Contains(dedupCR.Output.Summary, tc.wantDegraded) {
				t.Fatalf("expected degraded reason %q in summary:\n%s", tc.wantDegraded, dedupCR.Output.Summary)
			}
		})
	}
}

func TestStaleBranchSiblingResolvesPerSiblingMergeBaseWithCLIRunner(t *testing.T) {
	fx := newGitHTTPFixture(t, "")

	// Base commit M0 on main with a multi-section shared.go.
	initialShared := strings.Join([]string{
		"package app",
		"",
		"// Section A (top)",
		"func Top() string { return \"top-v0\" }",
		"",
		"// Padding",
		"const pad1 = 1",
		"const pad2 = 2",
		"const pad3 = 3",
		"const pad4 = 4",
		"",
		"// Section B (middle)",
		"func Mid() string { return \"mid-v0\" }",
		"",
		"// Padding",
		"const pad5 = 5",
		"const pad6 = 6",
		"const pad7 = 7",
		"const pad8 = 8",
		"",
		"// Section C (bottom)",
		"func Bot() string { return \"bot-v0\" }",
		"",
	}, "\n")
	m0SHA := fx.commitFile("shared.go", initialShared, "M0: initial shared.go")

	// Stale sibling PR #20 branches from M0 and edits ONLY Section A (top) of shared.go.
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "stale-sib-20", m0SHA)
	sibShared := strings.Replace(initialShared, `"top-v0"`, `"top-sib"`, 1)
	sibHeadSHA := fx.commitFile("shared.go", sibShared, "PR #20: update Top()")

	// Meanwhile main advances by 8 commits (forcing shallow deepening when InitialFetchDepth=3),
	// editing unrelated.go and Section C (bottom) of shared.go.
	runGit(t, fx.workDir, "checkout", "--quiet", "main")
	mainShared := strings.Replace(initialShared, `"bot-v0"`, `"bot-main"`, 1)
	fx.commitFile("shared.go", mainShared, "main: update Bot()")
	for i := 1; i <= 7; i++ {
		fx.commitFile("unrelated.go", fmt.Sprintf("package app\nconst MainStep = %d\n", i), fmt.Sprintf("main unrelated %d", i))
	}
	mainHeadSHA := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Target PR #30 branches from mainHeadSHA and edits ONLY Section B (middle) of shared.go
	// and also touches unrelated.go (which main touched, NOT sibling #20!).
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "target-pr-30", mainHeadSHA)
	targetShared := strings.Replace(mainShared, `"mid-v0"`, `"mid-target"`, 1)
	fx.commitFile("shared.go", targetShared, "PR #30: update Mid()")
	targetHeadSHA := fx.commitFile("unrelated.go", "package app\nconst MainStep = 99\n", "PR #30: update unrelated.go")

	fx.pushAll()

	fakeBin := writeFakeDevCouncil(t)
	runner := &CLIRunner{
		DevCouncilBin:     fakeBin,
		Timeout:           30 * time.Second,
		InitialFetchDepth: 3, // Forces bounded sibling deepening to reach M0!
		MaxFetchDepth:     50,
		MaxDeepenAttempts: 6,
	}

	suite, err := runner.RunSuite(context.Background(), RunRequest{
		Owner:      "acme",
		Repo:       "widget",
		CloneURL:   fx.cloneURL,
		BaseRef:    "main",
		BaseSHA:    mainHeadSHA,
		HeadSHA:    targetHeadSHA,
		PullNumber: 30,
		EventType:  "pull_request",
		Siblings: []SiblingPR{
			{
				Number:  20,
				BaseSHA: m0SHA,
				HeadSHA: sibHeadSHA,
			},
		},
		InspectedSiblings: 1,
	})
	if err != nil {
		t.Fatalf("CLIRunner.RunSuite failed: %v", err)
	}
	if len(suite.Dedup.Degraded) != 0 {
		t.Fatalf("expected clean non-degraded dedup for stale sibling, got degraded=%v", suite.Dedup.Degraded)
	}
	if suite.Dedup.HasBlockingCollision() {
		t.Fatalf("stale sibling with disjoint hunks must NOT trigger conflict or duplicate, got overlaps=%+v", suite.Dedup.Overlaps)
	}
	if len(suite.Dedup.Overlaps) != 1 || suite.Dedup.Overlaps[0].Number != 20 {
		t.Fatalf("expected 1 overlap entry for sibling PR #20, got %+v", suite.Dedup.Overlaps)
	}
	gotPaths := suite.Dedup.Overlaps[0].OverlappingPaths
	if len(gotPaths) != 1 || gotPaths[0] != "shared.go" {
		t.Fatalf("expected OverlappingPaths=[shared.go] (without unrelated.go contamination), got %v", gotPaths)
	}
}

func TestCLIRunnerMarksSiblingFetchesTruncatedWhenExceedingCap(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("base.txt", "base\n", "base")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "target", baseSHA)
	targetHeadSHA := fx.commitFile("target.txt", "target\n", "target")

	siblings := make([]SiblingPR, 0, MaxSiblingFetches+1)
	for i := 1; i <= MaxSiblingFetches+1; i++ {
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", fmt.Sprintf("sib-%d", i), baseSHA)
		sha := fx.commitFile(fmt.Sprintf("sib-%d.txt", i), fmt.Sprintf("sib %d\n", i), fmt.Sprintf("sib %d", i))
		siblings = append(siblings, SiblingPR{Number: 500 + i, BaseSHA: baseSHA, HeadSHA: sha})
	}
	fx.pushAll()

	fakeBin := writeFakeDevCouncil(t)
	runner := &CLIRunner{DevCouncilBin: fakeBin, Timeout: 30 * time.Second}
	suite, err := runner.RunSuite(context.Background(), RunRequest{
		Owner:      "acme",
		Repo:       "widget",
		CloneURL:   fx.cloneURL,
		BaseRef:    "main",
		BaseSHA:    baseSHA,
		HeadSHA:    targetHeadSHA,
		PullNumber: 1,
		EventType:  "pull_request",
		Siblings:   siblings,
	})
	if err != nil {
		t.Fatalf("CLIRunner.RunSuite failed: %v", err)
	}
	found := false
	for _, code := range suite.Dedup.Degraded {
		if code == "sibling_fetches_truncated" {
			found = true
			break
		}
	}
	if !found {
		t.Fatalf("expected sibling_fetches_truncated in Dedup.Degraded, got %v", suite.Dedup.Degraded)
	}
}
