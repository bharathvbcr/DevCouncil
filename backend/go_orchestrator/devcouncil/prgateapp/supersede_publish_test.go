package prgateapp

import (
	"context"
	"encoding/json"
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// supersedeOnFinalGitHub holds the final verdict update for one head SHA
// until the job context is cancelled, then fails it with the context error:
// the job is superseded while its last publish is in flight. Like a real
// client, it fails any other update whose context is already cancelled, so
// the cancelled completion only lands when the cleanup uses a context of its
// own rather than the cancelled job context.
type supersedeOnFinalGitHub struct {
	*fakeGitHub
	sha          string
	finalStarted chan struct{}
	once         sync.Once
}

func (g *supersedeOnFinalGitHub) UpdateCheckRun(ctx context.Context, token, owner, repo string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	if req.HeadSHA == g.sha && req.Conclusion != "cancelled" {
		g.once.Do(func() { close(g.finalStarted) })
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(5 * time.Second):
			return nil, context.DeadlineExceeded
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return g.fakeGitHub.UpdateCheckRun(ctx, token, owner, repo, id, req)
}

// TestSupersededDuringFinalPublishCompletesTheRunAsCancelled pins that a job
// superseded while its final Check Run update is in flight still completes
// its in_progress run as cancelled. That update fails on the cancelled job
// context; without the cleanup the replaced commit kept a run that stayed
// "running". No verdict is published for it and PRStateStore keeps the newer
// commit.
func TestSupersededDuringFinalPublishCompletesTheRunAsCancelled(t *testing.T) {
	gh := &supersedeOnFinalGitHub{fakeGitHub: &fakeGitHub{}, sha: testHeadSHA, finalStarted: make(chan struct{})}
	store := NewMemoryPRStateStore()
	runner := &cancellingRunner{
		started:     map[string]chan struct{}{},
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

	body1 := makeSyncPayload(t, "opened", 42, testBaseSHA, testHeadSHA, "", "")
	if rec := postWebhook(srv.Handler(), body1, ComputeWebhookSignature(testSecret, body1), "deliv-final-1", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	select {
	case <-gh.finalStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for the first job's final publish")
	}

	body2 := makeSyncPayload(t, "synchronize", 42, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	if rec := postWebhook(srv.Handler(), body2, ComputeWebhookSignature(testSecret, body2), "deliv-final-2", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	gh.mu.Lock()
	var firstRunID int64
	for i, cr := range gh.createCalls {
		if cr.HeadSHA == testHeadSHA && cr.Status == "in_progress" {
			firstRunID = int64(101 + i)
			break
		}
	}
	var cancelledIDs []int64
	for i, cr := range gh.updateCalls {
		if cr.Conclusion == "cancelled" {
			if cr.HeadSHA != testHeadSHA || cr.Status != "completed" {
				t.Errorf("unexpected cancelled completion %+v", cr)
			}
			cancelledIDs = append(cancelledIDs, gh.updateIDs[i])
		}
	}
	gh.mu.Unlock()
	if firstRunID == 0 {
		t.Fatalf("the first job posted no in_progress run for %s", testHeadSHA)
	}
	if len(cancelledIDs) != 1 || cancelledIDs[0] != firstRunID {
		t.Fatalf("expected the superseded run %d completed as cancelled once, got %v", firstRunID, cancelledIDs)
	}

	verdicts, _ := gh.verdictCheckRuns()
	if len(verdicts) != 1 || verdicts[0].HeadSHA != testHeadSHA2 || verdicts[0].Conclusion != "success" {
		t.Fatalf("expected one verdict, for %s, got %+v", testHeadSHA2, verdicts)
	}
	st, ok, err := store.Get(context.Background(), PRKey{Owner: "acme", Repo: "widget", PullNumber: 42})
	if err != nil || !ok || st.LastReviewedSHA != testHeadSHA2 {
		t.Fatalf("PRStateStore = %+v (ok=%v err=%v), want last_reviewed_sha %s", st, ok, err, testHeadSHA2)
	}
}

// TestSupersededDuringDeniedPublishCompletesTheRunAsCancelled is the same
// race on the entitlement-denied branch: a private repository with no
// entitlement checker publishes a denied check, and that publish fails on the
// cancelled job context when a newer push supersedes the job.
func TestSupersededDuringDeniedPublishCompletesTheRunAsCancelled(t *testing.T) {
	gh := &supersedeOnFinalGitHub{fakeGitHub: &fakeGitHub{}, sha: testHeadSHA, finalStarted: make(chan struct{})}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: &fakeRunner{}, WorkerCount: 2})
	defer srv.Shutdown(context.Background())
	post := func(body []byte, id string) {
		var ev PullRequestEvent
		if err := json.Unmarshal(body, &ev); err != nil {
			t.Fatal(err)
		}
		ev.Repository.Private, ev.Repository.Visibility = true, "private"
		body, _ = json.Marshal(ev)
		if rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), id, "pull_request"); rec.Code != http.StatusAccepted {
			t.Fatalf("expected 202, got %d", rec.Code)
		}
	}
	post(makeSyncPayload(t, "opened", 42, testBaseSHA, testHeadSHA, "", ""), "deliv-denied-1")
	select {
	case <-gh.finalStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for the first job's denied publish")
	}
	post(makeSyncPayload(t, "synchronize", 42, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2), "deliv-denied-2")
	waitIdle(t, srv)
	gh.mu.Lock()
	defer gh.mu.Unlock()
	var cancelled []string
	for _, cr := range gh.updateCalls {
		if cr.Conclusion == "cancelled" {
			cancelled = append(cancelled, cr.HeadSHA)
		}
	}
	if len(cancelled) != 1 || cancelled[0] != testHeadSHA {
		t.Fatalf("expected the superseded run for %s completed as cancelled once, got %v", testHeadSHA, cancelled)
	}
}
