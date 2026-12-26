package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"runtime"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// newWatchedReview dispatches one review of shaA..shaB and returns its check ID.
func newWatchedReview(t *testing.T, sent *int) (*callbackHarness, int64) {
	t.Helper()
	h := newCallbackHarness(t, func(c *ServerConfig) {
		c.ReviewDispatcher = reviewDispatchFunc(func(context.Context, ReviewDispatchRequest) error { *sent++; return nil })
	})
	h.dispatch()
	h.srv.reviews.mu.Lock()
	defer h.srv.reviews.mu.Unlock()
	if len(h.srv.reviews.pending) != 1 {
		t.Fatalf("pending = %+v, want the dispatched review", h.srv.reviews.pending)
	}
	for id := range h.srv.reviews.pending {
		return h, id
	}
	return nil, 0
}

func (h *callbackHarness) dispatch() {
	job, ent := dispatchJob(shaB)
	job.baseSHA = shaA
	h.srv.maybeDispatchManviReview(context.Background(), "tok", job, ent)
}

func TestWatchdogCompletesAnOverdueReviewAndALateResultReplacesIt(t *testing.T) {
	sent := 0
	h, checkID := newWatchedReview(t, &sent)
	h.now = h.now.Add(DefaultReviewDeadline - time.Second)
	h.srv.expireOverdueReviews()
	if got := h.gh.finalCheckRuns(); len(got) != 0 {
		t.Fatalf("completed before the deadline: %+v", got)
	}
	h.now = h.now.Add(time.Second)
	h.srv.expireOverdueReviews()
	h.srv.expireOverdueReviews()
	got := h.gh.finalCheckRuns()
	if len(got) != 1 || got[0].Name != ManviReviewCheckRunName || got[0].Status != "completed" || got[0].Conclusion != "failure" ||
		!strings.Contains(got[0].Output.Title, "timed out") || !strings.Contains(got[0].Output.Summary, "1h0m0s") {
		t.Fatalf("updates = %+v, want one timed-out failure", got)
	}
	if len(h.srv.reviews.pending) != 0 {
		t.Error("the overdue review is still tracked")
	}

	late := h.payload(finding("F1", dc.SeverityNit, "a.go:3", "late but useful"))
	late.CheckRunID = checkID
	if check := h.mustPost(late); strings.Contains(check.Output.Title, "timed out") || len(check.Output.Annotations) != 1 {
		t.Fatalf("the late result did not replace the timeout: %+v", check)
	}
	// The late result paid for this change after all.
	h.dispatch()
	if sent != 1 {
		t.Errorf("dispatched %d times, want once", sent)
	}
}

func TestWatchdogLeavesAFinishedReviewAlone(t *testing.T) {
	sent := 0
	h, checkID := newWatchedReview(t, &sent)
	payload := h.payload()
	payload.CheckRunID = checkID
	h.mustPost(payload)
	h.now = h.now.Add(2 * DefaultReviewDeadline)
	h.srv.expireOverdueReviews()
	if got := h.gh.finalCheckRuns(); len(got) != 1 || strings.Contains(got[0].Output.Title, "timed out") {
		t.Fatalf("updates = %+v, want only the result", got)
	}
	if len(h.srv.reviews.pending) != 0 {
		t.Error("the finished review is still tracked")
	}
}

func TestWatchdogTriesAgainAndThenGivesUp(t *testing.T) {
	sent := 0
	h, _ := newWatchedReview(t, &sent)
	h.gh.mu.Lock()
	h.gh.tokenErr = errors.New("github 500")
	h.gh.mu.Unlock()
	h.now = h.now.Add(DefaultReviewDeadline)
	calls := h.gh.tokenCalls
	h.srv.expireOverdueReviews()
	h.srv.expireOverdueReviews()
	if got := h.gh.tokenCalls - calls; got != 1 {
		t.Fatalf("%d attempts in a row, want one and then a pause", got)
	}
	for range 2 * maxReviewExpiryAttempts {
		h.now = h.now.Add(24 * time.Hour)
		h.srv.expireOverdueReviews()
	}
	if got := h.gh.tokenCalls - calls; got != maxReviewExpiryAttempts || len(h.srv.reviews.pending) != 0 {
		t.Fatalf("%d attempts and %d still tracked, want %d and none", got, len(h.srv.reviews.pending), maxReviewExpiryAttempts)
	}
}

func TestCallbackCannotCompleteAnotherReviewsCheck(t *testing.T) {
	sent := 0
	h, checkID := newWatchedReview(t, &sent)
	payload := h.payload()
	payload.CheckRunID, payload.Repo = checkID, "gadget"
	if rec := h.post(payload); rec.Code != http.StatusUnprocessableEntity || !strings.Contains(rec.Body.String(), "review_target_mismatch") {
		t.Fatalf("got %d %s", rec.Code, rec.Body.String())
	}
	if len(h.gh.finalCheckRuns()) != 0 || len(h.srv.reviews.pending) != 1 {
		t.Fatal("a refused callback changed something")
	}
}

func TestFailedReviewCanBeDispatchedAgain(t *testing.T) {
	sent := 0
	h, checkID := newWatchedReview(t, &sent)
	h.mustPost(ReviewCallbackPayload{
		Schema: ReviewCallbackSchema, JobID: "job-1", InstallationID: 777, CheckRunID: checkID, Owner: "acme", Repo: "widget",
		PullNumber: 42, BaseSHA: shaA, HeadSHA: shaB, Error: "worker crashed, ask @octocat",
	})
	if got := h.gh.finalCheckRuns(); got[0].Conclusion != "failure" || strings.Contains(got[0].Output.Summary, " @octocat") {
		t.Errorf("check = %+v", got[0])
	}
	h.dispatch()
	if sent != 2 {
		t.Errorf("dispatched %d times, want a second try", sent)
	}
}

// TestLateWorkerErrorLeavesAFinishedReviewAlone: a second worker that took the
// same job can fail after the first one's result has arrived.
func TestLateWorkerErrorLeavesAFinishedReviewAlone(t *testing.T) {
	failure := func(checkID int64) ReviewCallbackPayload {
		return ReviewCallbackPayload{
			Schema: ReviewCallbackSchema, JobID: "job-2", InstallationID: 777, CheckRunID: checkID, Owner: "Acme", Repo: "widget",
			PullNumber: 42, BaseSHA: shaA, HeadSHA: shaB, Error: "checkout lease expired",
		}
	}
	verify := func(t *testing.T, h *callbackHarness, sent *int, late *httptest.ResponseRecorder) {
		t.Helper()
		if late.Code != http.StatusOK || !strings.Contains(late.Body.String(), "already_completed") {
			t.Errorf("late error: %d %s", late.Code, late.Body.String())
		}
		updates := h.gh.finalCheckRuns()
		if last := updates[len(updates)-1]; !strings.Contains(last.Output.Title, "blocked (1 blocker") {
			t.Errorf("the check now says %q", last.Output.Title)
		}
		h.dispatch()
		if *sent != 1 {
			t.Errorf("dispatched %d times, want once", *sent)
		}
	}

	t.Run("afterwards", func(t *testing.T) {
		sent := 0
		h, checkID := newWatchedReview(t, &sent)
		result := h.payload(finding("F1", dc.SeverityBlocker, "a.go:3", "off by one"))
		result.CheckRunID = checkID
		h.mustPost(failure(checkID)) // an error first does not count as a result
		h.mustPost(result)
		verify(t, h, &sent, h.post(failure(checkID)))
	})
	t.Run("at the same time", func(t *testing.T) {
		sent := 0
		h, checkID := newWatchedReview(t, &sent)
		result := h.payload(finding("F1", dc.SeverityBlocker, "a.go:3", "off by one"))
		result.CheckRunID = checkID
		pending := h.srv.reviews.get(checkID)
		pending.mu.Lock() // as the first callback does while it writes
		late := make(chan *httptest.ResponseRecorder)
		go func() { late <- h.post(failure(checkID)) }()
		time.Sleep(20 * time.Millisecond) // the error is now waiting for the lock
		h.srv.reviewed.SeenOrRecord(reviewCheckKey(result))
		pending.done = true
		pending.mu.Unlock()
		if got := <-late; !strings.Contains(got.Body.String(), "already_completed") {
			t.Errorf("late error: %d %s", got.Code, got.Body.String())
		}
		if got := h.gh.finalCheckRuns(); len(got) != 0 {
			t.Errorf("the late error wrote %+v", got)
		}
	})
}

// onUpdateGitHub calls after once a check has been updated.
type onUpdateGitHub struct {
	*callbackGitHub
	after func()
}

func (g *onUpdateGitHub) UpdateCheckRun(ctx context.Context, token, owner, repo string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	resp, err := g.callbackGitHub.UpdateCheckRun(ctx, token, owner, repo, id, req)
	g.after()
	return resp, err
}

// TestAResultIsRecordedBeforeItsReviewIsForgotten: a late error that finds no
// pending review takes no lock, so by then it has to see that there is a result.
func TestAResultIsRecordedBeforeItsReviewIsForgotten(t *testing.T) {
	sent := 0
	h, checkID := newWatchedReview(t, &sent)
	result := h.payload(finding("F1", dc.SeverityBlocker, "a.go:3", "off by one"))
	result.CheckRunID = checkID
	dispatchKey := reviewDispatchKey(result.InstallationID, result.Owner, result.Repo, result.PullNumber, result.BaseSHA, result.HeadSHA)
	h.srv.dispatched.Remove(dispatchKey) // as after a restart
	watch := h.srv.reviews
	written := make(chan struct{})
	h.srv.cfg.GitHub = &onUpdateGitHub{h.gh, func() {
		watch.mu.Lock() // so that the callback cannot forget the review yet
		close(written)
	}}
	done := make(chan *httptest.ResponseRecorder, 1)
	go func() { done <- h.post(result) }()
	<-written
	recorded := func() bool {
		return h.srv.reviewed.Seen(reviewCheckKey(result)) && h.srv.dispatched.Seen(dispatchKey)
	}
	for deadline := time.Now().Add(time.Second); !recorded() && time.Now().Before(deadline); {
		time.Sleep(time.Millisecond)
	}
	ok := recorded()
	watch.mu.Unlock()
	if got := <-done; got.Code != http.StatusOK {
		t.Fatalf("result: %d %s", got.Code, got.Body.String())
	}
	if !ok {
		t.Error("the review is forgotten before its result is recorded")
	}
	if len(watch.pending) != 0 {
		t.Error("the finished review is still tracked")
	}
}

// TestWatchdogRunsOnItsOwnAndStops uses the real loop and clock.
func TestWatchdogRunsOnItsOwnAndStops(t *testing.T) {
	before := runtime.NumGoroutine()
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret, GitHub: gh, ReviewDeadline: 20 * time.Millisecond,
		ReviewDispatcher: reviewDispatchFunc(func(context.Context, ReviewDispatchRequest) error { return nil }),
	})
	job, ent := dispatchJob(shaA)
	srv.maybeDispatchManviReview(context.Background(), "tok", job, ent)
	gh.waitForUpdate(t, "no result arrived within")

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.Shutdown(ctx); err != nil {
		t.Fatalf("Shutdown: %v", err)
	}
	if err := srv.Shutdown(ctx); err != nil {
		t.Fatalf("second Shutdown: %v", err)
	}
	for deadline := time.Now().Add(5 * time.Second); runtime.NumGoroutine() > before; time.Sleep(time.Millisecond) {
		if time.Now().After(deadline) {
			t.Fatalf("goroutines left behind: %d, had %d", runtime.NumGoroutine(), before)
		}
	}
}

// slowGitHub takes longer than the server's write timeout to update a check.
type slowGitHub struct{ *callbackGitHub }

func (g slowGitHub) UpdateCheckRun(ctx context.Context, token, owner, repo string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	time.Sleep(40 * time.Millisecond)
	return g.callbackGitHub.UpdateCheckRun(ctx, token, owner, repo, id, req)
}

// TestSlowCallbackStillAnswers: without its answer the relay would send the
// result again.
func TestSlowCallbackStillAnswers(t *testing.T) {
	h := newCallbackHarness(t, func(c *ServerConfig) { c.GitHub = slowGitHub{c.GitHub.(*callbackGitHub)} })
	ts := httptest.NewUnstartedServer(h.srv.Handler())
	ts.Config.WriteTimeout = 10 * time.Millisecond
	ts.Start()
	defer ts.Close()
	raw, err := json.Marshal(h.payload())
	if err != nil {
		t.Fatal(err)
	}
	stamp := strconv.FormatInt(h.now.Unix(), 10)
	req, err := http.NewRequest(http.MethodPost, ts.URL+DefaultReviewCallbackPath, bytes.NewReader(raw))
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set(HeaderAppTimestamp, stamp)
	req.Header.Set(HeaderAppSignature, ComputeAppServiceSignature(testCallbackSecret, http.MethodPost, DefaultReviewCallbackPath, stamp, raw))
	resp, err := ts.Client().Do(req)
	if err != nil {
		t.Fatalf("no answer: %v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("status = %d", resp.StatusCode)
	}
}

func TestTimedOutReviewCanBeDispatchedAgain(t *testing.T) {
	sent := 0
	h, _ := newWatchedReview(t, &sent)
	h.now = h.now.Add(DefaultReviewDeadline)
	h.srv.expireOverdueReviews()
	h.dispatch()
	if sent != 2 {
		t.Fatalf("dispatched %d times, want a second try after the timeout", sent)
	}
}
