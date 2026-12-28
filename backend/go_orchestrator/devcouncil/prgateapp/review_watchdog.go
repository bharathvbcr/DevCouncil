package prgateapp

import (
	"cmp"
	"fmt"
	"slices"
	"sync"
	"time"
)

const (
	// DefaultReviewDeadline is how long a dispatched Manvi review may take before
	// its check is completed as a failure. It has to be longer than the worker's
	// own budget plus the time a job may wait in the relay's queue.
	DefaultReviewDeadline = 60 * time.Minute

	maxReviewSweepInterval = 30 * time.Second
	// A timed-out check that GitHub does not accept is tried again after 1, 2,
	// 4... minutes, so for about four hours in all.
	reviewExpiryRetryBase   = time.Minute
	maxReviewExpiryAttempts = 9
)

// pendingReview is a dispatched review whose result has not arrived.
type pendingReview struct {
	// mu is held while this review's check is being completed, so that a result
	// and the timeout cannot overtake each other on their way to GitHub.
	mu   sync.Mutex
	done bool // the check shows a result; guarded by mu

	installationID int64
	owner, repo    string
	headSHA        string
	checkRunID     int64
	dispatchKey    string

	// What the review was asked for, to compare its result with.
	lastReviewedSHA string // it starts from here; empty for a full review
	baseRef         string
	changedFiles    []string // the changed files that are known, maybe not all

	due      time.Time // guarded by reviewWatch.mu
	attempts int       // guarded by reviewWatch.mu
}

// reviewWatch holds the reviews that are waiting for a result. It is in memory:
// a restart forgets them, and the note in the check then says what happened.
type reviewWatch struct {
	mu      sync.Mutex
	pending map[int64]*pendingReview // by check run ID
}

func newReviewWatch() *reviewWatch {
	return &reviewWatch{pending: make(map[int64]*pendingReview)}
}

func (w *reviewWatch) add(p *pendingReview) {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.pending[p.checkRunID] = p
}

func (w *reviewWatch) get(checkRunID int64) *pendingReview {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.pending[checkRunID]
}

// remove forgets p, unless another review has taken its place.
func (w *reviewWatch) remove(p *pendingReview) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.pending[p.checkRunID] == p {
		delete(w.pending, p.checkRunID)
	}
}

func (w *reviewWatch) overdue(now time.Time) []*pendingReview {
	w.mu.Lock()
	defer w.mu.Unlock()
	var out []*pendingReview
	for _, p := range w.pending {
		if !now.Before(p.due) {
			out = append(out, p)
		}
	}
	slices.SortFunc(out, func(a, b *pendingReview) int { return cmp.Compare(a.checkRunID, b.checkRunID) })
	return out
}

// postpone schedules the next attempt to complete p, or gives up on it.
func (w *reviewWatch) postpone(p *pendingReview, now time.Time) {
	w.mu.Lock()
	defer w.mu.Unlock()
	p.attempts++
	if p.attempts >= maxReviewExpiryAttempts {
		if w.pending[p.checkRunID] == p {
			delete(w.pending, p.checkRunID)
		}
		return
	}
	p.due = now.Add(reviewExpiryRetryBase << (p.attempts - 1))
}

// reviewWatchdogLoop completes overdue reviews until Shutdown begins.
func (s *Server) reviewWatchdogLoop() {
	defer s.wg.Done()
	ticker := time.NewTicker(min(max(s.reviewDeadline/10, time.Millisecond), maxReviewSweepInterval))
	defer ticker.Stop()
	for {
		select {
		case <-s.stopWatchdog:
			return
		case <-ticker.C:
			s.expireOverdueReviews()
		}
	}
}

// expireOverdueReviews completes the check of every review past its deadline.
func (s *Server) expireOverdueReviews() {
	for _, p := range s.reviews.overdue(s.now()) {
		select {
		case <-s.stopWatchdog:
			return
		default:
			s.expireReview(p)
		}
	}
}

func (s *Server) expireReview(p *pendingReview) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.done {
		return
	}
	ctx, cancel := s.publishContext()
	defer cancel()
	token, err := s.cfg.GitHub.CreateInstallationToken(ctx, p.installationID, p.repo)
	if err == nil {
		_, err = s.cfg.GitHub.UpdateCheckRun(ctx, token, p.owner, p.repo, p.checkRunID,
			buildTimedOutManviReviewCheckRun(p.headSHA, s.reviewDeadline))
	}
	if err != nil {
		s.logger().Warn("could not complete an overdue review check", "owner", p.owner, "repo", p.repo, "check_run_id", p.checkRunID, "error", err)
		s.reviews.postpone(p, s.now())
		return
	}
	p.done = true
	s.reviews.remove(p)
	// The review produced nothing, so the same commit may be reviewed again.
	s.dispatched.Remove(p.dispatchKey)
}

func buildTimedOutManviReviewCheckRun(headSHA string, deadline time.Duration) CheckRunRequest {
	return CheckRunRequest{
		Name:       ManviReviewCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure",
		Output: CheckRunOutput{
			Title: "DevCouncil Manvi Review: timed out (failing closed)",
			Summary: fmt.Sprintf("### DevCouncil Manvi PR Review\n\n- **Outcome:** `failure`\n- **Detail:** no result arrived within %s. "+
				"This is not a pass. If the result still arrives, it replaces this one.", deadline.Round(time.Second)),
		},
	}
}
