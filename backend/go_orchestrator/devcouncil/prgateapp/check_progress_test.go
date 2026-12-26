package prgateapp

import (
	"context"
	"errors"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func (f *fakeGitHub) waitForUpdate(t *testing.T, text string) {
	t.Helper()
	for deadline := time.Now().Add(10 * time.Second); ; time.Sleep(time.Millisecond) {
		for _, u := range f.finalCheckRuns() {
			if strings.Contains(u.Output.Summary, text) {
				return
			}
		}
		if time.Now().After(deadline) {
			t.Fatalf("no update showed %q; got %+v", text, f.finalCheckRuns())
		}
	}
}

func TestGateCheckShowsStagesUntilTheResult(t *testing.T) {
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: funcRunner(func(_ context.Context, req RunRequest) (prgate.Report, error) {
		req.OnStage(prgate.StageRigor)
		gh.waitForUpdate(t, "**Verify the changed lines** (running)")
		req.OnStage(prgate.StageMap)
		gh.waitForUpdate(t, "**Map callers and affected tests** (running)")
		req.OnStage(prgate.StageDuplicates) // late, and ignored
		return passingReport(), nil
	})})
	defer srv.Shutdown(context.Background())
	srv.progressInterval = time.Millisecond
	mustAccept(t, srv, makePRPayload(t, false, "public"), "delivery-stages", "pull_request")
	waitIdle(t, srv)

	created := gh.createCalls[0]
	for _, want := range []string{"<picture>", "gate-working-dark.svg", "**Prepare the checkout** (running)", testHeadSHA[:12]} {
		if created.Status != "in_progress" || !strings.Contains(created.Output.Summary, want) {
			t.Errorf("the new check lacks %q: %+v", want, created)
		}
	}
	updates := gh.finalCheckRuns()
	if len(updates) != 3 {
		t.Fatalf("%d updates, want two stages and the result: %+v", len(updates), updates)
	}
	for i, u := range updates {
		if last := i == len(updates)-1; last != (u.Status == "completed") {
			t.Errorf("update %d has status %s; only the last may complete the check", i, u.Status)
		}
	}
	if final := updates[2]; final.Conclusion != "success" || strings.Contains(final.Output.Summary, "<picture>") {
		t.Errorf("the result still shows progress: %+v", final)
	}
}

// brokenProgressGitHub fails every update that is not a result.
type brokenProgressGitHub struct {
	*fakeGitHub
	tried chan struct{}
}

func (g brokenProgressGitHub) UpdateCheckRun(ctx context.Context, token, owner, repo string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	if req.Status != "completed" {
		select {
		case g.tried <- struct{}{}:
		default:
		}
		return nil, errors.New("github 500")
	}
	return g.fakeGitHub.UpdateCheckRun(ctx, token, owner, repo, id, req)
}

func TestBrokenProgressChangesNothing(t *testing.T) {
	gh := brokenProgressGitHub{&fakeGitHub{}, make(chan struct{}, 1)}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: funcRunner(func(_ context.Context, req RunRequest) (prgate.Report, error) {
		req.OnStage(prgate.StageRigor)
		<-gh.tried
		return passingReport(), nil
	})})
	defer srv.Shutdown(context.Background())
	srv.progressInterval = time.Millisecond
	mustAccept(t, srv, makePRPayload(t, false, "public"), "delivery-broken", "pull_request")
	waitIdle(t, srv)
	if completed := gh.allCompletedCheckRuns(); len(completed) != 3 || completed[CheckRunName].Conclusion != "success" {
		t.Fatalf("completed = %+v, want the usual three", completed)
	}
	if !srv.deliveries.SeenOrRecord("delivery-broken") {
		t.Error("a failed progress write released the delivery")
	}
}

// TestUnscrubbableProgressDoesNotEndTheCheck: the fail-closed replacement is a
// completed failure, which is right for a result and wrong for progress.
func TestUnscrubbableProgressDoesNotEndTheCheck(t *testing.T) {
	inner := &fakeGitHub{}
	c := &ScrubbingGitHubClient{Inner: inner, Scrubber: &redact.Scrubber{RequireBinary: true}}
	for _, status := range []string{"in_progress", "queued"} {
		if _, err := c.UpdateCheckRun(context.Background(), "tok", "acme", "widget", 7, CheckRunRequest{Name: CheckRunName, Status: status, Output: CheckRunOutput{Summary: "x"}}); err == nil {
			t.Errorf("%s: want an error", status)
		}
	}
	if len(inner.updateCalls) != 0 {
		t.Fatalf("something was published: %+v", inner.updateCalls)
	}
	if _, err := c.UpdateCheckRun(context.Background(), "tok", "acme", "widget", 7, CheckRunRequest{Name: CheckRunName, Status: "completed", Conclusion: "success"}); err != nil {
		t.Fatal(err)
	}
	if got := inner.updateCalls; len(got) != 1 || got[0].Conclusion != "failure" {
		t.Fatalf("a result must still fail closed, got %+v", got)
	}
}

func TestManviCheckShowsTheAgentAtWork(t *testing.T) {
	gh := &fakeGitHub{}
	c := &ScrubbingGitHubClient{Inner: gh}
	req := buildInProgressManviReviewCheckRun(testHeadSHA)
	if _, err := c.CreateCheckRun(context.Background(), "tok", "acme", "widget", req); err != nil {
		t.Fatal(err)
	}
	got := gh.createCalls[0]
	if got.Status != "in_progress" || got.Output.Summary != req.Output.Summary {
		t.Fatalf("scrubbing changed the progress text: %+v", got)
	}
	for _, want := range []string{"agent-working-light.svg", "**Agent review** (running)", "Publish the result (waiting)"} {
		if !strings.Contains(got.Output.Summary, want) {
			t.Errorf("missing %q in %s", want, got.Output.Summary)
		}
	}
	if bad := buildInProgressManviReviewCheckRun("not-a-sha"); !strings.Contains(bad.Output.Summary, "in progress") {
		t.Errorf("no fallback text: %q", bad.Output.Summary)
	}
}

// TestCLIRunnerReportsItsStages runs the real pipeline. It needs no devmap: a
// stage is announced when it starts, whether or not it succeeds.
func TestCLIRunnerReportsItsStages(t *testing.T) {
	fixture := newGitHTTPFixture(t, "ghs_stage_token")
	defer fixture.server.Close()
	req := RunRequest{
		Owner: "acme", Repo: "demo", PullNumber: 5, CloneURL: fixture.cloneURL, InstallToken: "ghs_stage_token", BaseRef: "main",
		BaseSHA: fixture.commitFile("main.go", "package main\n", "base"), HeadSHA: fixture.commitFile("main.go", "package main\n\nfunc A() int { return 2 }\n", "head"),
	}
	runGit(t, fixture.workDir, "push", fixture.bareDir, "main:refs/heads/main")
	var got []prgate.ProgressStage
	req.OnStage = func(s prgate.ProgressStage) { got = append(got, s) }

	runner := &CLIRunner{}
	if _, err := runner.RunSuite(context.Background(), req); err != nil {
		t.Fatal(err)
	}
	if want := gateProgressPlan[1:]; !slices.Equal(got, want) {
		t.Errorf("RunSuite reported %v, want %v", got, want)
	}
	got = nil
	if _, err := runner.RunDedupOnly(context.Background(), req); err != nil {
		t.Fatal(err)
	}
	if want := []prgate.ProgressStage{prgate.StageDuplicates}; !slices.Equal(got, want) {
		t.Errorf("RunDedupOnly reported %v, want %v", got, want)
	}
}

// overlapGitHub is slow to apply progress and notices a result sent meanwhile.
type overlapGitHub struct {
	*fakeGitHub
	started  chan struct{}
	writing  atomic.Bool
	overlaps atomic.Int32
}

func (g *overlapGitHub) UpdateCheckRun(ctx context.Context, token, owner, repo string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	if req.Status == "completed" {
		if g.writing.Load() {
			g.overlaps.Add(1)
		}
		return g.fakeGitHub.UpdateCheckRun(ctx, token, owner, repo, id, req)
	}
	g.writing.Store(true)
	defer g.writing.Store(false)
	close(g.started)
	time.Sleep(30 * time.Millisecond)
	return g.fakeGitHub.UpdateCheckRun(ctx, token, owner, repo, id, req)
}

func TestResultWaitsForTheProgressWriteInFlight(t *testing.T) {
	gh := &overlapGitHub{fakeGitHub: &fakeGitHub{}, started: make(chan struct{})}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: funcRunner(func(_ context.Context, req RunRequest) (prgate.Report, error) {
		req.OnStage(prgate.StageRigor)
		<-gh.started
		return passingReport(), nil
	})})
	defer srv.Shutdown(context.Background())
	srv.progressInterval = time.Millisecond
	mustAccept(t, srv, makePRPayload(t, false, "public"), "delivery-overlap", "pull_request")
	waitIdle(t, srv)
	updates := gh.finalCheckRuns()
	if gh.overlaps.Load() != 0 || len(updates) != 2 || updates[1].Status != "completed" {
		t.Fatalf("the result overtook a progress write: overlaps=%d updates=%+v", gh.overlaps.Load(), updates)
	}
}
