package prgateapp

import (
	"context"
	"net/http"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// A job superseded after it posted its in_progress Check Run must complete that
// run as cancelled, or it stays "running" on the replaced commit forever.
func TestSupersededJobCompletesItsInProgressCheckRunAsCancelled(t *testing.T) {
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

	b1 := makeSyncPayload(t, "opened", 42, testBaseSHA, testHeadSHA, "", "")
	if rec := postWebhook(srv.Handler(), b1, ComputeWebhookSignature(testSecret, b1), "deliv-cancel-1", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	select {
	case <-firstStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for first job to start")
	}
	gh.mu.Lock()
	if len(gh.createCalls) != 1 || gh.createCalls[0].Status != "in_progress" || gh.createCalls[0].HeadSHA != testHeadSHA {
		gh.mu.Unlock()
		t.Fatalf("expected one in_progress check run for %s, got %+v", testHeadSHA, gh.createCalls)
	}
	gh.mu.Unlock()
	const firstRunID = 101 // fakeGitHub numbers created runs from 101

	b2 := makeSyncPayload(t, "synchronize", 42, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	if rec := postWebhook(srv.Handler(), b2, ComputeWebhookSignature(testSecret, b2), "deliv-cancel-2", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	gh.mu.Lock()
	ids := append([]int64(nil), gh.updateIDs...)
	updates := append([]CheckRunRequest(nil), gh.updateCalls...)
	gh.mu.Unlock()

	var firstRunUpdates []CheckRunRequest
	for i, id := range ids {
		if id == firstRunID {
			firstRunUpdates = append(firstRunUpdates, updates[i])
		}
	}
	if len(firstRunUpdates) != 1 {
		t.Fatalf("superseded check run %d: want exactly one completing update, got %+v (all updates %v %+v)", firstRunID, firstRunUpdates, ids, updates)
	}
	got := firstRunUpdates[0]
	if got.Status != "completed" || got.Conclusion != "cancelled" || got.HeadSHA != testHeadSHA {
		t.Fatalf("superseded check run must complete as cancelled on %s, got %+v", testHeadSHA, got)
	}

	// The superseded job publishes nothing else and never advances the baseline.
	st, ok, err := store.Get(context.Background(), PRKey{Owner: "acme", Repo: "widget", PullNumber: 42})
	if err != nil || !ok || st.LastReviewedSHA != testHeadSHA2 {
		t.Fatalf("baseline must come from the successor %s only, got %+v ok=%v err=%v", testHeadSHA2, st, ok, err)
	}
}
