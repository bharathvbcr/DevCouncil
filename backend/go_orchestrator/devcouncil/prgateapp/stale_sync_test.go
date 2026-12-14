package prgateapp

import (
	"context"
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// A delayed synchronize delivery for an older head must not cancel the job
// already running for the head that replaced it.
func TestLateSynchronizeForOlderHeadDoesNotSupersedeNewerHead(t *testing.T) {
	gh := &fakeGitHub{}
	newerStarted := make(chan struct{})
	releaseNewer := make(chan struct{})

	var mu sync.Mutex
	ran := map[string]bool{}
	canceled := map[string]bool{}
	runner := runnerFunc(func(ctx context.Context, req RunRequest) (prgate.Report, error) {
		mu.Lock()
		ran[req.HeadSHA] = true
		mu.Unlock()
		if req.HeadSHA == testHeadSHA3 {
			close(newerStarted)
			select {
			case <-releaseNewer:
			case <-ctx.Done():
				mu.Lock()
				canceled[req.HeadSHA] = true
				mu.Unlock()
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

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		WorkerCount:   2,
	})
	defer srv.Shutdown(context.Background())

	// Newer push H2 -> H3 arrives first and starts running.
	bNew := makeSyncPayload(t, "synchronize", 7, testBaseSHA, testHeadSHA3, testHeadSHA2, testHeadSHA3)
	if rec := postWebhook(srv.Handler(), bNew, ComputeWebhookSignature(testSecret, bNew), "deliv-late-new", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for newer head, got %d", rec.Code)
	}
	select {
	case <-newerStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for newer head job to start")
	}

	// The delayed delivery for the older push H1 -> H2 arrives afterwards.
	bOld := makeSyncPayload(t, "synchronize", 7, testBaseSHA, testHeadSHA2, testHeadSHA, testHeadSHA2)
	if rec := postWebhook(srv.Handler(), bOld, ComputeWebhookSignature(testSecret, bOld), "deliv-late-old", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for late older head, got %d", rec.Code)
	}

	// Give a wrongly-superseding enqueue time to cancel the newer job.
	time.Sleep(100 * time.Millisecond)
	close(releaseNewer)
	waitIdle(t, srv)

	mu.Lock()
	defer mu.Unlock()
	if canceled[testHeadSHA3] {
		t.Fatalf("late synchronize for %s canceled the job for newer head %s", testHeadSHA2, testHeadSHA3)
	}
	if ran[testHeadSHA2] {
		t.Fatalf("stale synchronize for replaced head %s should have been dropped", testHeadSHA2)
	}
	finals := gh.finalCheckRuns()
	if len(finals) != 1 || finals[0].HeadSHA != testHeadSHA3 || finals[0].Conclusion != "success" {
		t.Fatalf("expected one successful final check run for %s, got %+v", testHeadSHA3, finals)
	}
}

// A force-push back to an earlier head (H3 -> H2) is a genuine successor of
// the running job and must still supersede it.
func TestSynchronizeResetToEarlierHeadStillSupersedes(t *testing.T) {
	gh := &fakeGitHub{}
	firstStarted := make(chan struct{})
	runner := &cancellingRunner{
		started:     map[string]chan struct{}{testHeadSHA3: firstStarted},
		canceled:    map[string]bool{},
		reportBySHA: map[string]prgate.Report{},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		WorkerCount:   2,
	})
	defer srv.Shutdown(context.Background())

	b1 := makeSyncPayload(t, "synchronize", 7, testBaseSHA, testHeadSHA3, testHeadSHA2, testHeadSHA3)
	if rec := postWebhook(srv.Handler(), b1, ComputeWebhookSignature(testSecret, b1), "deliv-reset-1", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	select {
	case <-firstStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for first job to start")
	}
	b2 := makeSyncPayload(t, "synchronize", 7, testBaseSHA, testHeadSHA2, testHeadSHA3, testHeadSHA2)
	if rec := postWebhook(srv.Handler(), b2, ComputeWebhookSignature(testSecret, b2), "deliv-reset-2", "pull_request"); rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	runner.mu.Lock()
	wasCanceled := runner.canceled[testHeadSHA3]
	runner.mu.Unlock()
	if !wasCanceled {
		t.Fatalf("reset push from %s to %s should supersede the running job", testHeadSHA3, testHeadSHA2)
	}
	finals, cancelled := gh.verdictCheckRuns()
	if len(cancelled) != 1 || cancelled[0].HeadSHA != testHeadSHA3 {
		t.Fatalf("expected the superseded run for %s completed as cancelled, got %+v", testHeadSHA3, cancelled)
	}
	if len(finals) != 1 || finals[0].HeadSHA != testHeadSHA2 {
		t.Fatalf("expected one final check run for %s, got %+v", testHeadSHA2, finals)
	}
}
