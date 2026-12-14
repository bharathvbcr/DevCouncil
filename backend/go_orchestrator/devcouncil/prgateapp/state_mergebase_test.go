package prgateapp

import (
	"context"
	"net/http"
	"testing"
	"time"
)

// The merge base recorded with the accepted review must reach the runner with
// the last reviewed head, so the diff scope can refuse to reuse that head once
// the merge base has moved.
func TestStoredMergeBaseIsPassedToTheRunner(t *testing.T) {
	store := NewMemoryPRStateStore()
	key := PRKey{Owner: "acme", Repo: "widget", PullNumber: 7}
	if err := store.Put(context.Background(), key, PRState{
		LastReviewedSHA:  testHeadSHA,
		LastMergeBaseSHA: testMergeMB,
		LastCheckRunID:   101,
		UpdatedAt:        time.Now().UTC(),
	}); err != nil {
		t.Fatalf("seed state: %v", err)
	}

	gh := &fakeGitHub{}
	rep := passingReport()
	rep.HeadSHA = testHeadSHA2
	runner := &fakeRunner{report: rep}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: runner, StateStore: store})
	defer srv.Shutdown(context.Background())

	body := makeSyncPayload(t, "synchronize", 7, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	if rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "deliv-mb-1", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	runner.mu.Lock()
	calls := append([]RunRequest(nil), runner.calls...)
	runner.mu.Unlock()
	if len(calls) != 1 {
		t.Fatalf("expected one run, got %+v", calls)
	}
	if calls[0].LastReviewedSHA != testHeadSHA || calls[0].LastMergeBaseSHA != testMergeMB {
		t.Fatalf("run request must carry last reviewed %s and its merge base %s, got %+v", testHeadSHA, testMergeMB, calls[0])
	}
}
