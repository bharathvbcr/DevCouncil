package prgateapp

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	testHeadSHA2 = "3333333333333333333333333333333333333333"
	testHeadSHA3 = "4444444444444444444444444444444444444444"
	testMergeMB  = "5555555555555555555555555555555555555555"
)

func makeSyncPayload(t *testing.T, action string, prNum int, baseSHA, headSHA, beforeSHA, afterSHA string) []byte {
	t.Helper()
	ev := PullRequestEvent{
		Action: action,
		Number: prNum,
		Before: beforeSHA,
		After:  afterSHA,
		PullRequest: PullRequestBody{
			Number: prNum,
			State:  "open",
			Base:   GitCommitRef{SHA: baseSHA},
			Head:   GitCommitRef{SHA: headSHA},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner: AccountOwner{
				ID:    1001,
				Login: "acme",
				Type:  "Organization",
			},
		},
		Installation: InstallationRef{ID: 777},
	}
	b, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal payload: %v", err)
	}
	return b
}

func TestPullRequestEventBeforeAfterUnmarshalAndValidation(t *testing.T) {
	gh := &fakeGitHub{}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
	})
	defer srv.Shutdown(context.Background())

	// Invalid before SHA -> 400
	badBefore := makeSyncPayload(t, "synchronize", 42, testBaseSHA, testHeadSHA2, "not-a-sha", testHeadSHA2)
	rec := postWebhook(srv.Handler(), badBefore, ComputeWebhookSignature(testSecret, badBefore), "deliv-bad-before", "pull_request")
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for invalid before SHA, got %d (%s)", rec.Code, rec.Body.String())
	}

	// Invalid after SHA -> 400
	badAfter := makeSyncPayload(t, "synchronize", 42, testBaseSHA, testHeadSHA2, testHeadSHA, "--option")
	rec = postWebhook(srv.Handler(), badAfter, ComputeWebhookSignature(testSecret, badAfter), "deliv-bad-after", "pull_request")
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for invalid after SHA, got %d (%s)", rec.Code, rec.Body.String())
	}

	// Valid before & after SHAs -> 202 and passed through RunRequest
	goodSync := makeSyncPayload(t, "synchronize", 42, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	rec = postWebhook(srv.Handler(), goodSync, ComputeWebhookSignature(testSecret, goodSync), "deliv-good-sync", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for valid synchronize payload, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	runner.mu.Lock()
	defer runner.mu.Unlock()
	if len(runner.calls) != 1 {
		t.Fatalf("expected 1 runner call, got %d", len(runner.calls))
	}
	if runner.calls[0].BeforeSHA != testHeadSHA {
		t.Fatalf("expected BeforeSHA=%s, got %q", testHeadSHA, runner.calls[0].BeforeSHA)
	}
	if runner.calls[0].HeadSHA != testHeadSHA2 {
		t.Fatalf("expected HeadSHA=%s, got %q", testHeadSHA2, runner.calls[0].HeadSHA)
	}
}

type cancellingRunner struct {
	mu          sync.Mutex
	started     map[string]chan struct{}
	canceled    map[string]bool
	calls       []RunRequest
	reportBySHA map[string]prgate.Report
}

func (r *cancellingRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	r.mu.Lock()
	r.calls = append(r.calls, req)
	startCh := r.started[req.HeadSHA]
	rep, hasRep := r.reportBySHA[req.HeadSHA]
	r.mu.Unlock()

	if startCh != nil {
		close(startCh)
		<-ctx.Done()
		r.mu.Lock()
		r.canceled[req.HeadSHA] = errors.Is(ctx.Err(), context.Canceled)
		r.mu.Unlock()
		return prgate.Report{}, ctx.Err()
	}
	if hasRep {
		return rep, nil
	}
	return prgate.Report{
		Schema:       prgate.SchemaVersion,
		Outcome:      prgate.OutcomeSuccess,
		Mode:         "enforce",
		BaseSHA:      req.BaseSHA,
		HeadSHA:      req.HeadSHA,
		MergeBaseSHA: testMergeMB,
		Summary:      prgate.SummaryCounts{ChangedFiles: 1},
		Blast:        prgate.BlastQualification{Available: true, Complete: true},
	}, nil
}

func TestSynchronizeCancelsInFlightJobAndPreservesState(t *testing.T) {
	gh := &fakeGitHub{}
	store := NewMemoryPRStateStore()
	firstStarted := make(chan struct{})
	runner := &cancellingRunner{
		started:     map[string]chan struct{}{testHeadSHA: firstStarted},
		canceled:    map[string]bool{},
		reportBySHA: map[string]prgate.Report{},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		StateStore:    store,
		WorkerCount:   2,
	})
	defer srv.Shutdown(context.Background())

	// 1. First webhook starts and blocks in Runner.Run.
	body1 := makeSyncPayload(t, "opened", 42, testBaseSHA, testHeadSHA, "", "")
	rec := postWebhook(srv.Handler(), body1, ComputeWebhookSignature(testSecret, body1), "deliv-sync-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	select {
	case <-firstStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for first job to start")
	}

	// 2. Second synchronize webhook for the same PR cancels the first job.
	body2 := makeSyncPayload(t, "synchronize", 42, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	rec = postWebhook(srv.Handler(), body2, ComputeWebhookSignature(testSecret, body2), "deliv-sync-2", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}

	waitIdle(t, srv)

	// Verify first runner context was canceled.
	runner.mu.Lock()
	wasCanceled := runner.canceled[testHeadSHA]
	runner.mu.Unlock()
	if !wasCanceled {
		t.Fatalf("expected in-flight Runner.Run context for %s to be canceled on synchronize", testHeadSHA)
	}

	// Verify no degraded failure Check Run was published for the superseded commit,
	// and only the newer commit published a completed Check Run.
	finals := gh.finalCheckRuns()
	if len(finals) != 1 {
		t.Fatalf("expected exactly 1 final check run (for latest commit), got %d: %+v", len(finals), finals)
	}
	if finals[0].HeadSHA != testHeadSHA2 || finals[0].Conclusion != "success" {
		t.Fatalf("unexpected final check run: %+v", finals[0])
	}

	// Verify PRStateStore holds the second commit, never overwritten by the stale first commit.
	st, ok, err := store.Get(context.Background(), PRKey{Owner: "acme", Repo: "widget", PullNumber: 42})
	if err != nil || !ok {
		t.Fatalf("expected persisted state for PR #42, ok=%v err=%v", ok, err)
	}
	if st.LastReviewedSHA != testHeadSHA2 {
		t.Fatalf("last_reviewed_sha = %s, want %s", st.LastReviewedSHA, testHeadSHA2)
	}
	if st.LastMergeBaseSHA != testMergeMB {
		t.Fatalf("last_merge_base_sha = %s, want %s", st.LastMergeBaseSHA, testMergeMB)
	}
	if st.LastCheckRunID == 0 || st.UpdatedAt.IsZero() {
		t.Fatalf("expected non-zero check_run_id and updated_at, got %+v", st)
	}
}

func TestQueuedSupersededJobIsDiscardedBeforeRunning(t *testing.T) {
	gh := &fakeGitHub{}
	blockerStarted := make(chan struct{})
	releaseBlocker := make(chan struct{})
	otherPRHead := "6666666666666666666666666666666666666666"

	var mu sync.Mutex
	var calls []RunRequest
	runner := runnerFunc(func(ctx context.Context, req RunRequest) (prgate.Report, error) {
		mu.Lock()
		calls = append(calls, req)
		mu.Unlock()
		if req.HeadSHA == otherPRHead {
			close(blockerStarted)
			select {
			case <-releaseBlocker:
			case <-ctx.Done():
				return prgate.Report{}, ctx.Err()
			}
		}
		return prgate.Report{
			Schema:       prgate.SchemaVersion,
			Outcome:      prgate.OutcomeSuccess,
			Mode:         "enforce",
			BaseSHA:      req.BaseSHA,
			HeadSHA:      req.HeadSHA,
			MergeBaseSHA: testMergeMB,
			Summary:      prgate.SummaryCounts{ChangedFiles: 1},
			Blast:        prgate.BlastQualification{Available: true, Complete: true},
		}, nil
	})

	// Single worker occupied by PR #999 ensures PR #7 job 2 stays queued in
	// s.jobs when PR #7 job 3 arrives and supersedes it.
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		WorkerCount:   1,
		QueueCapacity: 8,
	})
	defer srv.Shutdown(context.Background())

	bBlock := makeSyncPayload(t, "opened", 999, testBaseSHA, otherPRHead, "", "")
	if rec := postWebhook(srv.Handler(), bBlock, ComputeWebhookSignature(testSecret, bBlock), "deliv-qblock", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for blocker job, got %d", rec.Code)
	}
	select {
	case <-blockerStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for blocker job to occupy worker")
	}

	// Enqueue PR #7 job 2 (sits in s.jobs) and immediately supersede it with job 3.
	b2 := makeSyncPayload(t, "synchronize", 7, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	if rec := postWebhook(srv.Handler(), b2, ComputeWebhookSignature(testSecret, b2), "deliv-q2", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for job 2, got %d", rec.Code)
	}
	b3 := makeSyncPayload(t, "synchronize", 7, testBaseSHA, testHeadSHA3, testHeadSHA2, testHeadSHA3)
	if rec := postWebhook(srv.Handler(), b3, ComputeWebhookSignature(testSecret, b3), "deliv-q3", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for job 3, got %d", rec.Code)
	}

	close(releaseBlocker)
	waitIdle(t, srv)

	mu.Lock()
	gotCalls := append([]RunRequest(nil), calls...)
	mu.Unlock()
	for _, c := range gotCalls {
		if c.HeadSHA == testHeadSHA2 {
			t.Fatalf("superseded queued job %s should have been discarded before Runner.Run", testHeadSHA2)
		}
	}
	var pr7Finals []CheckRunRequest
	for _, cr := range gh.finalCheckRuns() {
		if cr.HeadSHA != otherPRHead {
			pr7Finals = append(pr7Finals, cr)
		}
	}
	if len(pr7Finals) != 1 || pr7Finals[0].HeadSHA != testHeadSHA3 {
		t.Fatalf("expected only latest PR #7 commit %s to publish final check run, got %+v", testHeadSHA3, pr7Finals)
	}
}

type runnerFunc func(ctx context.Context, req RunRequest) (prgate.Report, error)

func (f runnerFunc) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	return f(ctx, req)
}

func TestFilePRStateStorePersistsAcrossRestartsAndSkipsDegradedRuns(t *testing.T) {
	statePath := filepath.Join(t.TempDir(), "state", "pr-state.json")

	// Server 1: clean run advances last_reviewed_sha.
	store1, err := NewFilePRStateStore(statePath)
	if err != nil {
		t.Fatalf("NewFilePRStateStore #1: %v", err)
	}
	gh1 := &fakeGitHub{}
	rep1 := passingReport()
	rep1.MergeBaseSHA = testMergeMB
	runner1 := &fakeRunner{report: rep1}
	srv1 := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh1,
		Runner:        runner1,
		StateStore:    store1,
	})

	body1 := makeSyncPayload(t, "opened", 99, testBaseSHA, testHeadSHA, "", "")
	if rec := postWebhook(srv1.Handler(), body1, ComputeWebhookSignature(testSecret, body1), "deliv-restart-1", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv1)
	if err := srv1.Shutdown(context.Background()); err != nil {
		t.Fatalf("shutdown srv1: %v", err)
	}

	// Server 2 (simulated restart): reloads state from disk, passes LastReviewedSHA to Runner.
	// Return a degraded report -> must conclude failure and must NOT advance last_reviewed_sha.
	store2, err := NewFilePRStateStore(statePath)
	if err != nil {
		t.Fatalf("NewFilePRStateStore #2: %v", err)
	}
	gh2 := &fakeGitHub{}
	degradedRep := prgate.Report{
		Schema:  prgate.SchemaVersion,
		Outcome: prgate.OutcomeError,
		Mode:    "enforce",
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA2,
		Summary: prgate.SummaryCounts{Degraded: 1},
		Degraded: []prgate.DegradedItem{
			{Code: "blast_incomplete", Message: "incomplete"},
		},
	}
	runner2 := &fakeRunner{report: degradedRep}
	srv2 := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh2,
		Runner:        runner2,
		StateStore:    store2,
	})

	body2 := makeSyncPayload(t, "synchronize", 99, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	if rec := postWebhook(srv2.Handler(), body2, ComputeWebhookSignature(testSecret, body2), "deliv-restart-2", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv2)
	if err := srv2.Shutdown(context.Background()); err != nil {
		t.Fatalf("shutdown srv2: %v", err)
	}

	// Verify Server 2 received persisted LastReviewedSHA from Server 1.
	runner2.mu.Lock()
	if len(runner2.calls) != 1 || runner2.calls[0].LastReviewedSHA != testHeadSHA {
		runner2.mu.Unlock()
		t.Fatalf("expected Server 2 runner to receive LastReviewedSHA=%s, got %+v", testHeadSHA, runner2.calls)
	}
	runner2.mu.Unlock()

	// Verify degraded run concluded failure (never neutral/success).
	finals2 := gh2.finalCheckRuns()
	if len(finals2) != 1 || finals2[0].Conclusion != "failure" {
		t.Fatalf("expected degraded check run failure, got %+v", finals2)
	}

	// Server 3 (another restart): verify state STILL holds testHeadSHA, not testHeadSHA2.
	store3, err := NewFilePRStateStore(statePath)
	if err != nil {
		t.Fatalf("NewFilePRStateStore #3: %v", err)
	}
	st, ok, err := store3.Get(context.Background(), PRKey{Owner: "acme", Repo: "widget", PullNumber: 99})
	if err != nil || !ok {
		t.Fatalf("expected persisted state after restart, ok=%v err=%v", ok, err)
	}
	if st.LastReviewedSHA != testHeadSHA {
		t.Fatalf("degraded run must not advance last_reviewed_sha: got %s, want %s", st.LastReviewedSHA, testHeadSHA)
	}
}

func TestCLIRunnerPassesLastReviewedSHAAndPurgesAuthBeforeCLI(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}

	// Create a bare git repository with 3 commits (base -> reviewed -> head)
	// and serve it over loopback HTTP using git-http-backend or dumb HTTP.
	bareDir := t.TempDir()
	workDir := t.TempDir()
	runGit := func(dir string, args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v in %s: %v\n%s", args, dir, err, out)
		}
		return strings.TrimSpace(string(out))
	}

	runGit(bareDir, "init", "--bare", "-b", "main")
	runGit(workDir, "init", "-b", "main")
	if err := os.WriteFile(filepath.Join(workDir, "a.go"), []byte("package a\nfunc A() int { return 1 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(workDir, "add", ".")
	runGit(workDir, "commit", "-m", "base")
	baseSHA := runGit(workDir, "rev-parse", "HEAD")

	if err := os.WriteFile(filepath.Join(workDir, "a.go"), []byte("package a\nfunc A() int { return 2 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(workDir, "add", ".")
	runGit(workDir, "commit", "-m", "reviewed")
	reviewedSHA := runGit(workDir, "rev-parse", "HEAD")

	if err := os.WriteFile(filepath.Join(workDir, "b.go"), []byte("package a\nfunc B() int { return 3 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(workDir, "add", ".")
	runGit(workDir, "commit", "-m", "head")
	headSHA := runGit(workDir, "rev-parse", "HEAD")

	runGit(workDir, "remote", "add", "origin", bareDir)
	runGit(workDir, "push", "origin", "main")
	runGit(bareDir, "update-server-info")

	// Serve bareDir over loopback HTTP (dumb HTTP protocol).
	gitSrv := httptest.NewServer(http.FileServer(http.Dir(bareDir)))
	defer gitSrv.Close()

	// Create a fake `devcouncil` binary outside repo that records its args,
	// checks that token/askpass files were purged (C3), and writes a valid JSON report.
	binDir := t.TempDir()
	argsFile := filepath.Join(binDir, "recorded-args.txt")
	fakeBin := filepath.Join(binDir, "devcouncil")
	script := `#!/bin/sh
set -eu
printf '%s\n' "$@" > ` + argsFile + `
# Verify C3 security invariant: token and askpass.sh must be purged before CLI runs.
if [ -e "./token" ] || [ -e "./askpass.sh" ]; then
  echo "C3 VIOLATION: auth files still exist" >&2
  exit 99
fi
json_out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--json-out" ]; then
    json_out="$arg"
  fi
  prev="$arg"
done
printf '{"schema":"devcouncil.pr_gate/v1","outcome":"success","exit_code":0,"mode":"enforce","base_sha":"` + baseSHA + `","head_sha":"` + headSHA + `","merge_base_sha":"` + baseSHA + `","last_reviewed_sha":"` + reviewedSHA + `","analysis_mode":"incremental","summary":{"changed_files":1},"blast":{"available":true,"complete":true}}\n' > "$json_out"
`
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	runner := &CLIRunner{
		DevCouncilBin: fakeBin,
		Timeout:       30 * time.Second,
	}
	rep, err := runner.Run(context.Background(), RunRequest{
		Owner:           "acme",
		Repo:            "widget",
		CloneURL:        gitSrv.URL,
		InstallToken:    "ghs_ephemeral_secret_token",
		BaseSHA:         baseSHA,
		HeadSHA:         headSHA,
		LastReviewedSHA: reviewedSHA,
		BeforeSHA:       reviewedSHA,
		PullNumber:      42,
	})
	if err != nil {
		t.Fatalf("CLIRunner.Run failed: %v", err)
	}
	if rep.Outcome != prgate.OutcomeSuccess || rep.LastReviewedSHA != reviewedSHA {
		t.Fatalf("unexpected report: %+v", rep)
	}

	gotArgsBytes, err := os.ReadFile(argsFile)
	if err != nil {
		t.Fatalf("read recorded args: %v", err)
	}
	gotArgs := string(gotArgsBytes)
	if !strings.Contains(gotArgs, "--last-reviewed-sha\n"+reviewedSHA+"\n") {
		t.Fatalf("expected --last-reviewed-sha %s in CLI args, got:\n%s", reviewedSHA, gotArgs)
	}
}
