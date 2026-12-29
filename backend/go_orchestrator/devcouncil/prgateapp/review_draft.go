package prgateapp

import (
	"context"
	"sync"
)

// maxDraftReviews bounds the memory of draftReviews. The oldest entry goes
// first: one a job is still using lost to it could leave the draft's check above
// the review's, and an old one costs at most a check that names the wrong reason.
const maxDraftReviews = 4096

// draftReviews keeps the review check of a draft in step with the review that
// starts when the same commit is marked ready. Both jobs can run at once, and
// GitHub shows the newest check of a name, so a draft's check posted after the
// review began would hide it.
type draftReviews struct {
	mu    sync.Mutex
	m     map[string]*draftReview
	order []string // the keys of m, oldest first
}

type draftReview struct {
	mu         sync.Mutex // held while the draft's check is posted
	ready      bool       // a ready job has been here: no draft check from now on
	checkRunID int64      // the draft's check, 0 when there is none
}

func (d *draftReviews) entry(key string) *draftReview {
	d.mu.Lock()
	defer d.mu.Unlock()
	if e := d.m[key]; e != nil {
		return e
	}
	if d.m == nil {
		d.m = map[string]*draftReview{}
	}
	if len(d.m) >= maxDraftReviews {
		delete(d.m, d.order[0])
		d.order = d.order[1:]
	}
	e := &draftReview{}
	d.m[key] = e
	d.order = append(d.order, key)
	return e
}

// markReady stops draft checks for key and returns the one already posted, or
// 0. It waits for one that is being posted.
func (d *draftReviews) markReady(key string) int64 {
	e := d.entry(key)
	e.mu.Lock()
	defer e.mu.Unlock()
	id := e.checkRunID
	e.ready, e.checkRunID = true, 0
	return id
}

// postDraftReviewCheck says on a draft that its paid review waits until it is
// ready. A draft is still being written, and each push to it would buy another
// whole review of work its author has not offered for one. The deterministic
// gate has run all the same. An installation without paid reviews gets no
// check, as on any other pull request.
func (s *Server) postDraftReviewCheck(ctx context.Context, installToken string, job prGateJob, privateEnt *EntitlementResult) {
	if !s.resolveReviewEntitlement(ctx, job, privateEnt).IsAuthorized() {
		return
	}
	e := s.drafts.entry(job.reviewKey())
	e.mu.Lock()
	defer e.mu.Unlock()
	if _, superseded := job.run.supersededBy(); superseded || e.ready || e.checkRunID != 0 {
		return
	}
	pubCtx, cancel := s.publishContext()
	defer cancel()
	resp, err := s.cfg.GitHub.CreateCheckRun(pubCtx, installToken, job.owner, job.repoName, buildDraftManviReviewCheckRun(job.headSHA))
	if err != nil || resp == nil {
		s.logger().Warn("draft review check not posted", "owner", job.owner, "repo", job.repoName, "pull_number", job.pullNumber, "error", err)
		return
	}
	e.checkRunID = resp.ID
}

// replaceDraftReviewCheck corrects a draft's check on a pull request that is
// ready and still gets no review: the check told its author to mark it ready.
func (s *Server) replaceDraftReviewCheck(installToken string, job prGateJob, checkRunID int64, reason string) {
	if checkRunID == 0 {
		return
	}
	pubCtx, cancel := s.publishContext()
	defer cancel()
	if _, err := s.cfg.GitHub.UpdateCheckRun(pubCtx, installToken, job.owner, job.repoName, checkRunID, buildSkippedManviReviewCheckRun(job.headSHA, reason)); err != nil {
		s.logger().Warn("draft review check not replaced", "owner", job.owner, "repo", job.repoName, "pull_number", job.pullNumber, "error", err)
	}
}
