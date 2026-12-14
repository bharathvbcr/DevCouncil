package prgateapp

import (
	"context"
	"net/http"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// A published, non-degraded but blocking (failure) verdict must not become the
// incremental baseline: the next run has to re-evaluate merge_base..head so
// the unresolved blocker stays effective. Only a success advances it.
func TestBlockingVerdictDoesNotAdvanceIncrementalBaseline(t *testing.T) {
	store := NewMemoryPRStateStore()
	key := PRKey{Owner: "acme", Repo: "widget", PullNumber: 7}

	blocking := passingReport()
	blocking.Outcome = prgate.OutcomeFailure
	blocking.Summary.BlockingFindings = 1
	blocking.MergeBaseSHA = testMergeMB
	gh1 := &fakeGitHub{}
	runner1 := &fakeRunner{report: blocking}
	srv1 := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh1, Runner: runner1, StateStore: store})
	body1 := makeSyncPayload(t, "opened", 7, testBaseSHA, testHeadSHA, "", "")
	if rec := postWebhook(srv1.Handler(), body1, ComputeWebhookSignature(testSecret, body1), "deliv-block-1", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv1)
	if err := srv1.Shutdown(context.Background()); err != nil {
		t.Fatalf("shutdown srv1: %v", err)
	}
	if finals := gh1.finalCheckRuns(); len(finals) != 1 || finals[0].Conclusion != "failure" {
		t.Fatalf("expected a failure check run, got %+v", finals)
	}
	if st, ok, err := store.Get(context.Background(), key); err != nil || (ok && st.LastReviewedSHA == testHeadSHA) {
		t.Fatalf("blocking verdict advanced last_reviewed_sha: state=%+v ok=%v err=%v", st, ok, err)
	}

	// Follow-up commit: the runner must not be told to narrow to the failed head.
	gh2 := &fakeGitHub{}
	rep2 := passingReport()
	rep2.HeadSHA = testHeadSHA2
	runner2 := &fakeRunner{report: rep2}
	srv2 := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh2, Runner: runner2, StateStore: store})
	body2 := makeSyncPayload(t, "synchronize", 7, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	if rec := postWebhook(srv2.Handler(), body2, ComputeWebhookSignature(testSecret, body2), "deliv-block-2", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv2)
	if err := srv2.Shutdown(context.Background()); err != nil {
		t.Fatalf("shutdown srv2: %v", err)
	}
	runner2.mu.Lock()
	calls := append([]RunRequest(nil), runner2.calls...)
	runner2.mu.Unlock()
	if len(calls) != 1 || calls[0].LastReviewedSHA != "" {
		t.Fatalf("run after a blocking verdict must evaluate the full range, got %+v", calls)
	}

	// The successful run does become the baseline.
	st, ok, err := store.Get(context.Background(), key)
	if err != nil || !ok || st.LastReviewedSHA != testHeadSHA2 {
		t.Fatalf("successful verdict must advance last_reviewed_sha to %s: state=%+v ok=%v err=%v", testHeadSHA2, st, ok, err)
	}
}
