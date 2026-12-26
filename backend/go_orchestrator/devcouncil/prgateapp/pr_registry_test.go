package prgateapp

import (
	"context"
	"encoding/json"
	"net/http"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	shaA = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	shaB = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
	shaC = "cccccccccccccccccccccccccccccccccccccccc"
)

func TestRegistrySupersedesOnlyWhatIsCertainlyOlder(t *testing.T) {
	const (
		early = "2026-12-25T10:00:00Z"
		late  = "2026-12-25T10:00:01Z"
	)
	type event struct {
		sha, at string
		pr      int
		install int64
		repo    string
		kind    string
		base    string
	}
	on := func(sha, at string) event { return event{sha, at, 42, 777, "widget", "pull_request", "main"} }
	with := func(e event, f func(*event)) event { f(&e); return e }
	for _, tc := range []struct {
		name          string
		first, second event
		firstStopped  bool
		secondStopped bool
	}{
		{"newer push", on(shaA, early), on(shaB, late), true, false},
		{"older push delivered late", on(shaB, late), on(shaA, early), false, true},
		{"same second", on(shaA, early), on(shaB, early), false, false},
		{"no time on the new event", on(shaA, early), on(shaB, ""), false, false},
		{"no time on the old event", on(shaA, ""), on(shaB, late), false, false},
		{"unreadable time", on(shaA, early), on(shaB, "tomorrow"), false, false},
		{"same commit, for example reopened", on(shaA, early), on(shaA, late), false, false},
		{"moved to another base branch", on(shaA, early), with(on(shaA, late), func(e *event) { e.base = "release" }), true, false},
		{"base branch move delivered late", with(on(shaA, late), func(e *event) { e.base = "release" }), on(shaA, early), false, true},
		{"another pull request", on(shaA, early), with(on(shaB, late), func(e *event) { e.pr = 43 }), false, false},
		{"another installation", on(shaA, early), with(on(shaB, late), func(e *event) { e.install = 1 }), false, false},
		{"another repository", on(shaA, early), with(on(shaB, late), func(e *event) { e.repo = "gadget" }), false, false},
		{"same repository in another case", on(shaA, early), with(on(shaB, late), func(e *event) { e.repo = "Widget" }), true, false},
		{"merge group", on(shaA, early), with(on(shaB, late), func(e *event) { e.kind, e.pr = "merge_group", 0 }), false, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			g := newPRRegistry()
			admit := func(e event) *prRun {
				run := newPRRun(context.Background(), prGateJob{
					eventType: e.kind, pullNumber: e.pr, headSHA: e.sha, baseRef: e.base, owner: "acme", repoName: e.repo,
					installation: InstallationRef{ID: e.install},
				}, e.at)
				if !g.admit(run, func() bool { return true }) {
					t.Fatal("admit refused")
				}
				return run
			}
			first, second := admit(tc.first), admit(tc.second)
			if by, stopped := first.supersededBy(); stopped != tc.firstStopped || (stopped && by != tc.second.sha) {
				t.Errorf("first stopped=%v by %q, want %v", stopped, by, tc.firstStopped)
			}
			if by, stopped := second.supersededBy(); stopped != tc.secondStopped || (stopped && by != tc.first.sha) {
				t.Errorf("second stopped=%v by %q, want %v", stopped, by, tc.secondStopped)
			}
			g.release(first)
			g.release(second)
			if len(g.runs) != 0 {
				t.Errorf("runs left behind: %+v", g.runs)
			}
			// Ending normally must not look like being replaced.
			if _, stopped := first.supersededBy(); stopped != tc.firstStopped {
				t.Error("release changed whether the run was superseded")
			}
		})
	}
}

func TestRegistryKeepsTheOldRunWhenTheNewOneIsRefused(t *testing.T) {
	g := newPRRegistry()
	job := prGateJob{eventType: "pull_request", pullNumber: 42, headSHA: shaA, owner: "acme", repoName: "widget"}
	old := newPRRun(context.Background(), job, "2026-12-25T10:00:00Z")
	g.admit(old, func() bool { return true })
	job.headSHA = shaB
	refused := newPRRun(context.Background(), job, "2026-12-25T10:00:09Z")
	if g.admit(refused, func() bool { return false }) {
		t.Fatal("admit must report a full queue")
	}
	if _, stopped := old.supersededBy(); stopped {
		t.Fatal("the running job was stopped for one that will never run")
	}
	if refused.ctx.Err() == nil {
		t.Fatal("the refused run's context leaks")
	}
	g.release(old)
	if len(g.runs) != 0 {
		t.Fatalf("runs left behind: %+v", g.runs)
	}
}

// funcRunner runs a function as the gate.
type funcRunner func(ctx context.Context, req RunRequest) (prgate.Report, error)

func (f funcRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	return f(ctx, req)
}

func prEvent(t *testing.T, number int, headSHA, updatedAt string) []byte {
	t.Helper()
	var ev PullRequestEvent
	if err := json.Unmarshal(makePRPayload(t, false, "public"), &ev); err != nil {
		t.Fatal(err)
	}
	ev.Action, ev.Number, ev.PullRequest.Number = "synchronize", number, number
	ev.PullRequest.Head.SHA, ev.PullRequest.UpdatedAt = headSHA, updatedAt
	raw, err := json.Marshal(ev)
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

func mustAccept(t *testing.T, srv *Server, body []byte, delivery, event string) {
	t.Helper()
	if rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), delivery, event); rec.Code != http.StatusAccepted {
		t.Fatalf("%s: got %d (%s)", delivery, rec.Code, rec.Body.String())
	}
}

func TestNewerPushCancelsTheRunningJob(t *testing.T) {
	before := runtime.NumGoroutine()
	gh := &fakeGitHub{}
	started := make(chan struct{})
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner: funcRunner(func(ctx context.Context, req RunRequest) (prgate.Report, error) {
			report := passingReport()
			report.HeadSHA = req.HeadSHA
			if req.HeadSHA == shaA {
				close(started)
				<-ctx.Done()
				// A runner that was stopped can still hand back a clean report.
			}
			return report, nil
		}),
	})
	mustAccept(t, srv, prEvent(t, 42, shaA, "2026-12-25T10:00:00Z"), "push-a", "pull_request")
	<-started
	mustAccept(t, srv, prEvent(t, 42, shaB, "2026-12-25T10:00:05Z"), "push-b", "pull_request")
	waitIdle(t, srv)

	gh.mu.Lock()
	var forA []CheckRunRequest
	for _, c := range append(append([]CheckRunRequest(nil), gh.createCalls...), gh.updateCalls...) {
		if c.HeadSHA == shaA && c.Status == "completed" {
			forA = append(forA, c)
		}
	}
	gh.mu.Unlock()
	if len(forA) != 1 || forA[0].Name != CheckRunName || forA[0].Conclusion != "cancelled" {
		t.Fatalf("the replaced commit must end with one cancelled pr-gate check, got %+v", forA)
	}
	if out := forA[0].Output; !strings.Contains(out.Title, "a newer commit replaced this run") ||
		!strings.Contains(out.Summary, shaB[:12]) || !strings.Contains(out.Summary, "not a pass") {
		t.Errorf("unclear cancelled check: %+v", out)
	}
	if got := gh.allCompletedCheckRuns()[CheckRunName]; got.HeadSHA != shaB && got.HeadSHA != shaA {
		t.Errorf("unexpected check %+v", got)
	}
	key := func(head string) VerdictCommitKey {
		return VerdictCommitKey{InstallationID: 777, Owner: "acme", Repo: "widget", BaseSHA: testBaseSHA, HeadSHA: head, ToolVersion: srv.currentToolVersion()}
	}
	if _, hit := srv.verdicts.GetByCommit(key(shaA)); hit {
		t.Error("the stopped job cached a verdict")
	}
	if _, hit := srv.verdicts.GetByCommit(key(shaB)); !hit {
		t.Error("the newer job cached nothing, so the check above proves nothing")
	}
	if len(srv.runs.runs) != 0 {
		t.Errorf("runs left behind: %+v", srv.runs.runs)
	}
	if err := srv.Shutdown(context.Background()); err != nil {
		t.Fatal(err)
	}
	for deadline := time.Now().Add(5 * time.Second); runtime.NumGoroutine() > before; time.Sleep(time.Millisecond) {
		if time.Now().After(deadline) {
			t.Fatalf("goroutines left behind: %d, had %d", runtime.NumGoroutine(), before)
		}
	}
}

// A retarget keeps the head commit, so both runs report on it. The old run must
// not leave a pass for the branch the pull request no longer targets.
func TestMovingToAnotherBaseBranchCancelsTheRunningJob(t *testing.T) {
	gh := &fakeGitHub{}
	started := make(chan struct{})
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner: funcRunner(func(ctx context.Context, req RunRequest) (prgate.Report, error) {
			if req.BaseSHA == testBaseSHA {
				close(started)
				<-ctx.Done()
			}
			report := passingReport()
			report.HeadSHA = req.HeadSHA
			return report, nil
		}),
	})
	mustAccept(t, srv, prEvent(t, 42, shaA, "2026-12-25T10:00:00Z"), "opened", "pull_request")
	<-started

	var ev map[string]any
	if err := json.Unmarshal(prEvent(t, 42, shaA, "2026-12-25T10:00:05Z"), &ev); err != nil {
		t.Fatal(err)
	}
	ev["action"] = "edited"
	ev["changes"] = map[string]any{"base": map[string]any{"ref": map[string]any{"from": "main"}}}
	base := ev["pull_request"].(map[string]any)["base"].(map[string]any)
	base["ref"], base["sha"] = "release", shaC
	moved, err := json.Marshal(ev)
	if err != nil {
		t.Fatal(err)
	}
	mustAccept(t, srv, moved, "retargeted", "pull_request")
	waitIdle(t, srv)

	gh.mu.Lock()
	defer gh.mu.Unlock()
	var cancelled, passed int
	for _, c := range append(append([]CheckRunRequest(nil), gh.createCalls...), gh.updateCalls...) {
		if c.Name != CheckRunName || c.Status != "completed" {
			continue
		}
		switch c.Conclusion {
		case "cancelled":
			cancelled++
			if !strings.Contains(c.Output.Title, "the base branch changed") || !strings.Contains(c.Output.Summary, "not a pass") {
				t.Errorf("unclear cancelled check: %+v", c.Output)
			}
		case "success":
			passed++
		}
	}
	if cancelled != 1 || passed != 1 {
		t.Fatalf("want the old run cancelled and the new one passed, got %d cancelled and %d passed", cancelled, passed)
	}
}

func TestNewerPushDropsTheQueuedJob(t *testing.T) {
	gh := &fakeGitHub{}
	started, finish := make(chan struct{}), make(chan struct{})
	var mu sync.Mutex
	var ran []string
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret, GitHub: gh, WorkerCount: 1,
		Runner: funcRunner(func(_ context.Context, req RunRequest) (prgate.Report, error) {
			mu.Lock()
			ran = append(ran, req.HeadSHA)
			mu.Unlock()
			if req.PullNumber == 7 {
				close(started)
				<-finish
			}
			return passingReport(), nil
		}),
	})
	defer srv.Shutdown(context.Background())
	mustAccept(t, srv, prEvent(t, 7, shaC, ""), "other-pr", "pull_request")
	<-started
	mustAccept(t, srv, prEvent(t, 42, shaA, "2026-12-25T10:00:00Z"), "push-a", "pull_request")
	mustAccept(t, srv, prEvent(t, 42, shaB, "2026-12-25T10:00:05Z"), "push-b", "pull_request")
	mustAccept(t, srv, makeMergeGroupPayload(t, "checks_requested", false, "public"), "queue", "merge_group")
	close(finish)
	waitIdle(t, srv)

	if got := strings.Join(ran, " "); got != strings.Join([]string{shaC, shaB, testHeadSHA}, " ") {
		t.Fatalf("ran %s, want the other pull request, the newer push and the merge group", got)
	}
	gh.mu.Lock()
	defer gh.mu.Unlock()
	for _, c := range append(gh.createCalls, gh.updateCalls...) {
		if c.HeadSHA == shaA {
			t.Errorf("a job that never started wrote a check: %+v", c)
		}
	}
}

// headGitHub is a fake that also knows the pull request's head.
type headGitHub struct {
	*fakeGitHub
	head func() (string, error)
}

func (g headGitHub) PullRequestHeadSHA(context.Context, string, string, string, int) (string, error) {
	return g.head()
}

func dispatchJob(headSHA string) (prGateJob, *EntitlementResult) {
	return prGateJob{
		deliveryID: "delivery-dispatch", eventType: "pull_request", baseSHA: testBaseSHA, headSHA: headSHA, pullNumber: 42,
		owner: "acme", repoName: "widget", installation: InstallationRef{ID: 777}, repository: RepositoryBody{FullName: "acme/widget"},
	}, &EntitlementResult{Allowed: true, Review: &ReviewEntitlement{
		Allowed:        true,
		BudgetEnvelope: BudgetEnvelope{MaxSpendNanoUSD: 1, EnvelopeToken: "gpbe_signed"},
		EgressConsent:  EgressConsent{Approved: true, Provider: EgressProviderAWSBedrock},
	}}
}

func (f *fakeGitHub) manviChecks() []CheckRunRequest {
	f.mu.Lock()
	defer f.mu.Unlock()
	var out []CheckRunRequest
	for _, c := range append(append([]CheckRunRequest(nil), f.createCalls...), f.updateCalls...) {
		if c.Name == ManviReviewCheckRunName {
			out = append(out, c)
		}
	}
	return out
}

func TestPaidDispatchIsForTheLiveHeadAndOnce(t *testing.T) {
	gh := &fakeGitHub{}
	head, headErr := shaB, error(nil)
	var sent []string
	var sendErr error
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        headGitHub{gh, func() (string, error) { return head, headErr }},
		ReviewDispatcher: reviewDispatchFunc(func(_ context.Context, req ReviewDispatchRequest) error {
			sent = append(sent, req.HeadSHA)
			return sendErr
		}),
	})
	defer srv.Shutdown(context.Background())
	dispatch := func(sha string) {
		t.Helper()
		job, ent := dispatchJob(sha)
		srv.maybeDispatchManviReview(context.Background(), "tok", job, ent)
	}

	dispatch(shaA)
	if len(sent) != 0 || len(gh.manviChecks()) != 0 {
		t.Fatalf("paid for a commit that is no longer the head: sent=%v checks=%+v", sent, gh.manviChecks())
	}
	head = shaA // pushed back
	dispatch(shaA)
	if len(sent) != 1 {
		t.Fatalf("a skipped commit must stay reviewable, sent=%v", sent)
	}
	dispatch(shaA)
	if len(sent) != 1 || len(gh.manviChecks()) != 1 {
		t.Fatalf("the same change was dispatched twice: %v", sent)
	}
	headErr = context.DeadlineExceeded
	sendErr = context.DeadlineExceeded
	dispatch(shaB)
	if len(sent) != 2 {
		t.Fatalf("an unknown head must not stop the review, sent=%v", sent)
	}
	sendErr = nil
	dispatch(shaB)
	if len(sent) != 3 {
		t.Fatalf("a failed dispatch must be possible again, sent=%v", sent)
	}
}

func TestEntitledReviewThatCannotStartSaysWhy(t *testing.T) {
	const secretish = "exec failed: /srv/checkout/42"
	for _, tc := range []struct {
		name     string
		sliceErr error
		leaseErr error
		entitled bool
		want     string
	}{
		{"slice", context.DeadlineExceeded, nil, true, "could not be mapped"},
		{"lease", nil, errorString(secretish), true, "could not be prepared"},
		{"slice, not entitled", context.DeadlineExceeded, nil, false, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			gh := &fakeGitHub{}
			runner := &fakeReviewSliceRunner{sliceErr: tc.sliceErr}
			leaser := &fakeRepoCacheLeaser{err: tc.leaseErr}
			sent := 0
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret, GitHub: ctxGitHub{gh}, Runner: runner, RepoCache: leaser,
				ReviewDispatcher: reviewDispatchFunc(func(context.Context, ReviewDispatchRequest) error { sent++; return nil }),
			})
			defer srv.Shutdown(context.Background())
			job, ent := dispatchJob(shaA)
			if !tc.entitled {
				ent.Review.Allowed = false
			}
			// A job that has run out of time is the usual reason for either.
			expired, cancel := context.WithCancel(context.Background())
			cancel()
			srv.maybeDispatchManviReview(expired, "tok", job, ent)

			checks := gh.manviChecks()
			if sent != 0 {
				t.Fatal("dispatched anyway")
			}
			if tc.want == "" {
				if len(checks) != 0 {
					t.Fatalf("a repository without reviews got a check: %+v", checks)
				}
				return
			}
			if len(checks) != 1 || checks[0].Status != "completed" || checks[0].Conclusion != "failure" || !strings.Contains(checks[0].Output.Summary, tc.want) {
				t.Fatalf("checks = %+v, want one completed failure saying %q", checks, tc.want)
			}
			if strings.Contains(checks[0].Output.Summary, secretish) {
				t.Errorf("the check repeats the error: %s", checks[0].Output.Summary)
			}
			if srv.dispatched.SeenOrRecord(reviewDispatchKey(777, "acme", "widget", 42, testBaseSHA, shaA)) {
				t.Error("a review that never started counts as dispatched")
			}
		})
	}
}

type errorString string

func (e errorString) Error() string { return string(e) }

// supersedingSliceRunner replaces the run while its slice is being built.
type supersedingSliceRunner struct {
	fakeReviewSliceRunner
	run *prRun
}

func (r *supersedingSliceRunner) RunReviewSlice(ctx context.Context, _ RunRequest, _ devmap.SlicePROptions) (InternalReviewSlice, error) {
	r.run.cancel(supersededError{shaB})
	return InternalReviewSlice{}, ctx.Err()
}

func TestSupersededReviewIsSilent(t *testing.T) {
	gh := &fakeGitHub{}
	job, ent := dispatchJob(shaA)
	job.run = newPRRun(context.Background(), job, "")
	sent := 0
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret, GitHub: gh, Runner: &supersedingSliceRunner{run: job.run},
		ReviewDispatcher: reviewDispatchFunc(func(context.Context, ReviewDispatchRequest) error { sent++; return nil }),
	})
	defer srv.Shutdown(context.Background())
	srv.maybeDispatchManviReview(job.run.ctx, "tok", job, ent)
	if checks := gh.manviChecks(); sent != 0 || len(checks) != 0 {
		t.Fatalf("sent=%d checks=%+v, want nothing for a replaced commit", sent, checks)
	}
}
