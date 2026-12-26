package prgateapp

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"
)

// prKey identifies a pull request within one installation.
type prKey struct {
	installationID int64
	repo           string // lower-case owner/name
	number         int
}

// supersededError is the reason a run was cancelled: a newer push, or a move to
// another base branch, which keeps the head commit.
type supersededError struct{ headSHA string }

func (e supersededError) Error() string { return "superseded by " + e.headSHA }

// prRun is one accepted pull request job, from when it is queued until it ends.
// A nil *prRun is a run that nothing supersedes, such as a merge group's.
type prRun struct {
	key       prKey
	headSHA   string
	baseRef   string
	updatedAt time.Time // when GitHub says the pull request changed; zero if unknown
	ctx       context.Context
	cancel    context.CancelCauseFunc
}

// newPRRun returns the run for job, or nil if it is not for a pull request. A
// merge group is its own commit: a push to one of its pull requests removes it
// from the queue on GitHub's side, not here.
func newPRRun(base context.Context, job prGateJob, updatedAt string) *prRun {
	if job.eventType != "pull_request" || job.pullNumber <= 0 {
		return nil
	}
	// An unreadable time stays zero, which never decides an order.
	at, _ := time.Parse(time.RFC3339, strings.TrimSpace(updatedAt))
	ctx, cancel := context.WithCancelCause(base)
	return &prRun{
		key: prKey{
			installationID: job.installation.ID,
			repo:           strings.ToLower(job.owner + "/" + job.repoName),
			number:         job.pullNumber,
		},
		headSHA:   job.headSHA,
		baseRef:   job.baseRef,
		updatedAt: at,
		ctx:       ctx,
		cancel:    cancel,
	}
}

// context returns the context to work under, which ends if the run is superseded.
func (r *prRun) context(base context.Context) context.Context {
	if r == nil {
		return base
	}
	return r.ctx
}

// supersededBy returns the head commit of the run that replaced this one, if one
// did. It is this run's own commit when only the base branch changed.
func (r *prRun) supersededBy() (string, bool) {
	var newer supersededError
	if r == nil || !errors.As(context.Cause(r.ctx), &newer) {
		return "", false
	}
	return newer.headSHA, true
}

// prRegistry knows the queued and running jobs of every pull request, so that a
// new push can stop the work on the commit it replaced. Moving the pull request
// to another base branch replaces the run too: both runs report on the same
// commit, so an old one that ended last would leave the old branch's verdict.
type prRegistry struct {
	mu   sync.Mutex
	runs map[prKey][]*prRun
}

func newPRRegistry() *prRegistry {
	return &prRegistry{runs: make(map[prKey][]*prRun)}
}

// admit queues run with enqueue, which must not block, and then stops the runs
// that a newer event has replaced. If the queue is full nothing is stopped: the
// new job will not run, so the old one still has to.
//
// Deliveries can arrive out of order, so "newer" is GitHub's own time for the
// pull request and not the order of arrival; a late older push is stopped in
// favour of the newer one already here. When the times do not say, both run,
// which costs time but never drops the current commit.
func (g *prRegistry) admit(run *prRun, enqueue func() bool) bool {
	if run == nil {
		return enqueue()
	}
	// Held across enqueue so that release, called when a worker is done with
	// the run, cannot come before it is recorded here.
	g.mu.Lock()
	defer g.mu.Unlock()
	if !enqueue() {
		run.cancel(nil)
		return false
	}
	for _, other := range g.runs[run.key] {
		sameChange := other.headSHA == run.headSHA && other.baseRef == run.baseRef
		if sameChange || other.updatedAt.IsZero() || run.updatedAt.IsZero() {
			continue
		}
		switch {
		case run.updatedAt.After(other.updatedAt):
			other.cancel(supersededError{run.headSHA})
		case other.updatedAt.After(run.updatedAt):
			run.cancel(supersededError{other.headSHA})
		}
	}
	g.runs[run.key] = append(g.runs[run.key], run)
	return true
}

// release forgets a run that has ended and frees its context.
func (g *prRegistry) release(run *prRun) {
	if run == nil {
		return
	}
	run.cancel(nil)
	g.mu.Lock()
	defer g.mu.Unlock()
	kept := g.runs[run.key][:0]
	for _, other := range g.runs[run.key] {
		if other != run {
			kept = append(kept, other)
		}
	}
	if len(kept) == 0 {
		delete(g.runs, run.key)
		return
	}
	clear(g.runs[run.key][len(kept):]) // let the removed run be collected
	g.runs[run.key] = kept
}

// buildSupersededCheckRun ends a check whose commit is no longer the head, or,
// when newerSHA is headSHA, whose base branch is no longer the target.
// "cancelled" does not satisfy a required check, so it can never read as a pass.
func buildSupersededCheckRun(name, label, headSHA, newerSHA string) CheckRunRequest {
	title := label + ": cancelled, a newer commit replaced this run"
	summary := fmt.Sprintf("Commit `%.12s` was pushed to this pull request before this run finished, so it was stopped.\n\n"+
		"This is not a pass. The result for the newer commit is on that commit.", newerSHA)
	if newerSHA == headSHA {
		title = label + ": cancelled, the base branch changed"
		summary = "This pull request was moved to another base branch before this run finished, so it was stopped.\n\n" +
			"This is not a pass. The result for the new base branch is in a separate check on this commit."
	}
	return CheckRunRequest{
		Name:       name,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "cancelled",
		Output: CheckRunOutput{
			Title:   title,
			Summary: summary,
		},
	}
}
