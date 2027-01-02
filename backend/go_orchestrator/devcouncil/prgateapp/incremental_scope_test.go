package prgateapp

import (
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// checkRecordingGitHub is threadCapableMockGitHub that keeps the final checks.
type checkRecordingGitHub struct {
	*threadCapableMockGitHub
	checks []CheckRunRequest
}

func (g *checkRecordingGitHub) UpdateCheckRun(ctx context.Context, token, owner, repo string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	g.checks = append(g.checks, req)
	return g.threadCapableMockGitHub.UpdateCheckRun(ctx, token, owner, repo, id, req)
}

// shapedSliceRunner answers for one commit with raw `devmap slice-pr` output.
type shapedSliceRunner struct {
	recordingSliceRunner
	since string
	raw   string
}

func (r *shapedSliceRunner) RunReviewSlice(ctx context.Context, req RunRequest, opts devmap.SlicePROptions) (InternalReviewSlice, error) {
	out, err := r.recordingSliceRunner.RunReviewSlice(ctx, req, opts)
	if r.since == "" || opts.Since != r.since {
		return out, err
	}
	slice, err := devmap.DecodeSlicePR([]byte(r.raw))
	return InternalReviewSlice{Slice: slice}, err
}

// incrementalHarness takes one pull request through pushes and review results.
type incrementalHarness struct {
	*callbackHarness
	gh     *checkRecordingGitHub
	runner *shapedSliceRunner
	disp   *recordingDispatcher
	events int
}

func newIncrementalHarness(t *testing.T) *incrementalHarness {
	h := &incrementalHarness{
		gh:     &checkRecordingGitHub{threadCapableMockGitHub: &threadCapableMockGitHub{}},
		runner: &shapedSliceRunner{}, disp: &recordingDispatcher{},
	}
	h.callbackHarness = newCallbackHarness(t, func(c *ServerConfig) {
		c.GitHub, c.Runner, c.ReviewDispatcher = h.gh, h.runner, h.disp
		c.Entitlements, c.EnableInlineReviewComments, c.WorkerCount = allowAllEntitlements{}, true, 1
	})
	return h
}

// push sends a webhook and returns the review that it started.
func (h *incrementalHarness) push(action string, base GitCommitRef, head string) ReviewDispatchRequest {
	h.t.Helper()
	h.gh.mu.Lock()
	h.gh.headSHA = head
	h.gh.mu.Unlock()
	h.events++
	raw, _ := json.Marshal(PullRequestEvent{
		Action: action, Number: 42, Changes: &PullRequestChanges{Base: &struct{}{}},
		PullRequest:  PullRequestBody{Number: 42, State: "open", Base: base, Head: GitCommitRef{SHA: head, Ref: "feat"}},
		Repository:   RepositoryBody{ID: 1, Name: "widget", FullName: "acme/widget", Private: true, Owner: AccountOwner{Login: "acme"}},
		Installation: InstallationRef{ID: 99},
	})
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(raw))
	req.Header.Set("X-GitHub-Event", "pull_request")
	req.Header.Set("X-GitHub-Delivery", fmt.Sprint("delivery-", h.events))
	req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(testSecret, raw))
	rec := httptest.NewRecorder()
	h.srv.Handler().ServeHTTP(rec, req)
	if err := h.srv.WaitIdle(context.Background()); err != nil || len(h.disp.reqs) != h.events {
		h.t.Fatalf("push %d: %d %s, %d reviews, %v", h.events, rec.Code, rec.Body.String(), len(h.disp.reqs), err)
	}
	return h.disp.reqs[h.events-1]
}

// finish delivers a whole result for the review in req, which change can edit
// first, and returns the check it made.
func (h *incrementalHarness) finish(req ReviewDispatchRequest, verdict dc.ReviewVerdict, findings []dc.ReviewFinding, change func(*ReviewCallbackPayload)) CheckRunRequest {
	h.t.Helper()
	rec := makeSignedReviewRecord(h.t, "worker-1", h.priv, verdict, findings)
	rec.SubjectHash, rec.CriterionSHA256 = testReviewDigests(req.BaseSHA, req.HeadSHA)
	if err := rec.Sign("worker-1", h.priv); err != nil {
		h.t.Fatal(err)
	}
	payload := ReviewCallbackPayload{
		Schema: ReviewCallbackSchema, JobID: req.JobID, InstallationID: 99, CheckRunID: req.CheckRunID,
		Owner: "acme", Repo: "widget", PullNumber: 42, BaseSHA: req.BaseSHA, HeadSHA: req.HeadSHA, Redaction: "dcredact",
		IncrementalFromSHA: req.LastReviewedSHA, FilesReviewed: []string{"file01.go"}, ReviewRecord: rec,
	}
	if change != nil {
		change(&payload)
	}
	if rr := h.post(payload); rr.Code != http.StatusOK {
		h.t.Fatalf("callback: %d %s", rr.Code, rr.Body.String())
	}
	return h.gh.checks[len(h.gh.checks)-1]
}

var (
	mainBase = GitCommitRef{SHA: strings.Repeat("a", 40), Ref: "main"}
	head1    = strings.Repeat("1", 40)
	head2    = strings.Repeat("2", 40)
	head3    = strings.Repeat("3", 40)
)

// A follow-up push that is reviewed only from the blocked commit on would pass,
// although the blocker is still there.
func TestAFailingPullRequestKeepsGettingFullReviews(t *testing.T) {
	blocker := finding("B1", dc.SeverityBlocker, "file01.go:3", "SQL injection")
	major := finding("M1", dc.SeverityMajor, "file01.go:3", "unchecked error")
	nit := finding("N1", dc.SeverityNit, "file01.go:3", "odd name")
	fixed := blocker
	fixed.Resolution = dc.ResolutionFixed
	for name, tc := range map[string]struct {
		verdict  dc.ReviewVerdict
		findings []dc.ReviewFinding
		want     string
	}{
		"open blocker":       {dc.VerdictFailed, []dc.ReviewFinding{blocker}, ""},
		"passed, open major": {dc.VerdictPassed, []dc.ReviewFinding{major}, ""},
		"failed, no finding": {dc.VerdictFailed, nil, ""},
		"passed, only a nit": {dc.VerdictPassed, []dc.ReviewFinding{nit, fixed}, head1},
	} {
		t.Run(name, func(t *testing.T) {
			h := newIncrementalHarness(t)
			h.finish(h.push("opened", mainBase, head1), tc.verdict, tc.findings, nil)
			second := h.push("synchronize", mainBase, head2)
			if since := h.runner.sliceCalls[1].Since; second.LastReviewedSHA != tc.want || since != cmp.Or(tc.want, mainBase.SHA) {
				t.Errorf("last reviewed = %q, slice since %q, want %q", second.LastReviewedSHA, since, tc.want)
			}
		})
	}

	t.Run("a failed incremental review ends it", func(t *testing.T) {
		h := newIncrementalHarness(t)
		h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, nil)
		h.finish(h.push("synchronize", mainBase, head2), dc.VerdictFailed, []dc.ReviewFinding{blocker}, nil)
		if third := h.push("synchronize", mainBase, head3); third.LastReviewedSHA != "" {
			t.Errorf("last reviewed = %q after a blocker, want a full review", third.LastReviewedSHA)
		}
	})

	// Reviews of older pushes are not stopped, so results can overlap. The second
	// review was full, and what it finds can be in what the first one passed.
	for name, order := range map[string][]string{
		"the older one passes last":  {"second", "first"},
		"the older one passes first": {"first", "second"},
	} {
		t.Run(name, func(t *testing.T) {
			h := newIncrementalHarness(t)
			first := h.push("opened", mainBase, head1)
			second := h.push("synchronize", mainBase, head2)
			for _, which := range order {
				if which == "first" {
					h.finish(first, dc.VerdictPassed, nil, nil)
				} else {
					h.finish(second, dc.VerdictFailed, []dc.ReviewFinding{blocker}, nil)
				}
			}
			if third := h.push("synchronize", mainBase, head3); third.LastReviewedSHA != "" {
				t.Errorf("last reviewed = %q after a blocker, want a full review", third.LastReviewedSHA)
			}
		})
	}

	t.Run("a push while an older review runs", func(t *testing.T) {
		h := newIncrementalHarness(t)
		first := h.push("opened", mainBase, head1)
		second := h.push("synchronize", mainBase, head2)
		h.finish(first, dc.VerdictPassed, nil, nil)
		if third := h.push("synchronize", mainBase, head3); third.LastReviewedSHA != "" {
			t.Errorf("last reviewed = %q while a full review runs, want a full review", third.LastReviewedSHA)
		}
		h.finish(second, dc.VerdictFailed, []dc.ReviewFinding{blocker}, nil)
	})
}

func TestTheCheckSaysWhatTheReviewCovered(t *testing.T) {
	h := newIncrementalHarness(t)
	if check := h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, nil); strings.Contains(check.Output.Summary, "**Scope:**") {
		t.Errorf("a full review names a scope:\n%s", check.Output.Summary)
	}
	check := h.finish(h.push("synchronize", mainBase, head2), dc.VerdictPassed, nil, nil)
	if want := "- **Scope:** incremental, only the changes since `" + head1 + "`"; !strings.Contains(check.Output.Summary, want) {
		t.Errorf("summary lacks %q:\n%s", want, check.Output.Summary)
	}
	check = h.finish(h.push("synchronize", mainBase, head3), dc.VerdictPassed, nil, func(p *ReviewCallbackPayload) { p.IncrementalFromSHA = "" })
	if want := "- **Scope:** uncertain. Asked for: incremental, only the changes since `" + head2 + "`. Reported: the whole pull request."; !strings.Contains(check.Output.Summary, want) {
		t.Errorf("summary lacks %q:\n%s", want, check.Output.Summary)
	}
}

// DevMap does not fail when a commit is gone after a force-push. It exits 0 and
// says so in its answer, which is what raw has here.
func TestAnUnreadableIncrementalSliceFallsBackToAFullReview(t *testing.T) {
	const raw = `{"change":"%s..%s","head_sha":"%[2]s","budget":8000,"depth":2,"max_hunks":16,"resolution":"%s","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":0,"complete":false,"hunks":[],"symbols":[],"callers":[],"callees":[],"unattributed":[],"unavailable":[%s]}`
	for name, tc := range map[string]struct{ resolution, unavailable string }{
		"both":              {"unavailable", `{"kind":"change_unreadable","reason":"fatal: bad object"}`},
		"resolution":        {"unavailable", ""},
		"change_unreadable": {"indexed", `{"kind":"change_unreadable","reason":"fatal: bad object"}`},
	} {
		t.Run(name, func(t *testing.T) {
			h := newIncrementalHarness(t)
			h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, nil)
			h.runner.since, h.runner.raw = head1, fmt.Sprintf(raw, head1, head2, tc.resolution, tc.unavailable)
			got := h.push("synchronize", mainBase, head2)
			calls := h.runner.sliceCalls
			if got.LastReviewedSHA != "" || len(got.DevMapSlices) == 0 || len(calls) != 3 || calls[1].Since != head1 || calls[2].Since != mainBase.SHA {
				t.Errorf("last reviewed = %q, %d slices, calls %+v", got.LastReviewedSHA, len(got.DevMapSlices), calls)
			}
		})
	}
}

func TestARetargetedPullRequestIsReviewedInFull(t *testing.T) {
	movedMain := GitCommitRef{SHA: strings.Repeat("d", 40), Ref: "main"}
	other := GitCommitRef{SHA: strings.Repeat("e", 40), Ref: "release"}

	h := newIncrementalHarness(t)
	h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, nil)
	h.push("edited", other, head1) // its review never finishes
	if got := h.push("synchronize", other, head2); got.LastReviewedSHA != "" || h.runner.sliceCalls[2].Since != other.SHA {
		t.Errorf("after a retarget: last reviewed = %q, slices %+v", got.LastReviewedSHA, h.runner.sliceCalls)
	}

	h = newIncrementalHarness(t)
	h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, nil)
	if got := h.push("synchronize", movedMain, head2); got.LastReviewedSHA != head1 {
		t.Errorf("the same branch moved on: last reviewed = %q, want %q", got.LastReviewedSHA, head1)
	}
}

// Neither may a result with a gap become the start of the next review, nor may it
// resolve a thread. All of these pass and name no finding.
func TestAResultWithAGapNeitherAdvancesNorResolves(t *testing.T) {
	for name, tc := range map[string]struct {
		change   func(*ReviewCallbackPayload)
		resolves bool
	}{
		"files omitted":            {func(p *ReviewCallbackPayload) { p.FilesOmitted = []OmittedFile{{Path: "big.go", Reason: "budget"}} }, false},
		"files skipped":            {func(p *ReviewCallbackPayload) { p.FilesSkipped = []string{"big.go"} }, false},
		"findings over the cap":    {func(p *ReviewCallbackPayload) { p.FindingsOverCap = 32 }, false},
		"a reviewer at the cap":    {func(p *ReviewCallbackPayload) { p.ReviewersAtCap = 1 }, false},
		"a changed file is absent": {func(p *ReviewCallbackPayload) { p.FilesReviewed = []string{"file02.go"} }, false},
		"no list of files":         {func(p *ReviewCallbackPayload) { p.FilesReviewed = nil }, true},
		"claims to be incremental": {func(p *ReviewCallbackPayload) { p.IncrementalFromSHA = head3 }, false},
	} {
		t.Run(name, func(t *testing.T) {
			h := newIncrementalHarness(t)
			h.gh.threads = []prgate.ReviewThread{botThread("old", "file01.go")}
			h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, tc.change)
			if got := len(h.gh.resolvedIDs) > 0; got != tc.resolves {
				t.Errorf("resolved %v", h.gh.resolvedIDs)
			}
			if got := h.push("synchronize", mainBase, head2); got.LastReviewedSHA != "" {
				t.Errorf("last reviewed = %q, want a full review", got.LastReviewedSHA)
			}
		})
	}
}

// A review that was not isolated, or had too few reviewers, is not a review. The
// next push must not go green on its own small change.
func TestAReviewThatDoesNotCountNeitherAdvancesNorResolves(t *testing.T) {
	run := func(persona string, status dc.ReviewerStatus) dc.ReviewerRun {
		return dc.ReviewerRun{ID: persona, Persona: persona, Model: "m", Status: status}
	}
	security, correctness := run("security", dc.ReviewerCompleted), run("correctness", dc.ReviewerCompleted)
	failed, triage := run("tests", dc.ReviewerFailed), run(prgate.ManviTriagePersona, dc.ReviewerCompleted)
	for name, tc := range map[string]struct {
		probe      dc.IsolationProbe
		reviewers  []dc.ReviewerRun
		conclusion string
		// The commit that the review after an earlier valid one starts from, and
		// whether the thread is resolved.
		next     string
		resolves bool
	}{
		"isolation failed":         {dc.IsolationFailed, []dc.ReviewerRun{security, correctness}, "failure", "", false},
		"isolation not run":        {dc.IsolationNotRun, []dc.ReviewerRun{security, correctness}, "failure", "", false},
		"one reviewer":             {dc.IsolationPassed, []dc.ReviewerRun{security}, "failure", "", false},
		"triage only":              {dc.IsolationPassed, []dc.ReviewerRun{triage}, "failure", "", false},
		"triage and one reviewer":  {dc.IsolationPassed, []dc.ReviewerRun{triage, security}, "failure", "", false},
		"triage, one of two":       {dc.IsolationPassed, []dc.ReviewerRun{triage, security, failed}, "failure", "", false},
		"two of three":             {dc.IsolationPassed, []dc.ReviewerRun{security, correctness, failed}, "action_required", head1, false},
		"triage and two reviewers": {dc.IsolationPassed, []dc.ReviewerRun{triage, security, correctness}, "success", head2, true},
		"failed triage, two more":  {dc.IsolationPassed, []dc.ReviewerRun{run(prgate.ManviTriagePersona, dc.ReviewerFailed), security, correctness}, "action_required", head1, false},
	} {
		t.Run(name, func(t *testing.T) {
			change := func(h *incrementalHarness) func(*ReviewCallbackPayload) {
				return func(p *ReviewCallbackPayload) {
					p.ReviewRecord.Isolation.Probe, p.ReviewRecord.Reviewers = tc.probe, tc.reviewers
					if err := p.ReviewRecord.Sign("worker-1", h.priv); err != nil {
						t.Fatal(err)
					}
				}
			}

			// As the first review of the pull request.
			h := newIncrementalHarness(t)
			h.gh.threads = []prgate.ReviewThread{botThread("old", "file01.go")}
			if check := h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, change(h)); check.Conclusion != tc.conclusion {
				t.Errorf("conclusion = %q, want %q", check.Conclusion, tc.conclusion)
			}
			if got := len(h.gh.resolvedIDs) > 0; got != tc.resolves {
				t.Errorf("resolved %v", h.gh.resolvedIDs)
			}
			want := ""
			if tc.next == head2 {
				want = head1
			}
			second := h.push("synchronize", mainBase, head2)
			if since := h.runner.sliceCalls[1].Since; second.LastReviewedSHA != want || since != cmp.Or(want, mainBase.SHA) {
				t.Errorf("last reviewed = %q, slice since %q, want %q", second.LastReviewedSHA, since, want)
			}

			// After a valid one.
			h = newIncrementalHarness(t)
			h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, nil)
			h.gh.threads = []prgate.ReviewThread{botThread("old", "file01.go")}
			h.finish(h.push("synchronize", mainBase, head2), dc.VerdictPassed, nil, change(h))
			if got := len(h.gh.resolvedIDs) > 0; got != tc.resolves {
				t.Errorf("incremental: resolved %v", h.gh.resolvedIDs)
			}
			if third := h.push("synchronize", mainBase, head3); third.LastReviewedSHA != tc.next {
				t.Errorf("incremental: last reviewed = %q, want %q", third.LastReviewedSHA, tc.next)
			}
		})
	}
}

func botThread(id, path string) prgate.ReviewThread {
	return prgate.ReviewThread{ID: id, Path: path, BotAuthored: true, IsOutdated: true,
		RootBody: "Old\n\n" + prgate.FindingMarker(prgate.FindingFingerprint(path, "bug", id))}
}

// The field is optional, so a worker that does not know it says nothing, though it
// read only the slices since the last reviewed commit.
func TestAResultForAnotherScopeThanAskedForIsNotTrusted(t *testing.T) {
	for name, tc := range map[string]struct {
		reported string
		want     []string
		next     string
	}{
		"as asked for": {head1, []string{"old"}, head2},
		"absent":       {"", nil, head1},
		"another":      {strings.Repeat("9", 40), nil, head1},
	} {
		t.Run(name, func(t *testing.T) {
			h := newIncrementalHarness(t)
			h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, nil)
			h.gh.threads = []prgate.ReviewThread{botThread("old", "file01.go")}
			h.finish(h.push("synchronize", mainBase, head2), dc.VerdictPassed, nil, func(p *ReviewCallbackPayload) { p.IncrementalFromSHA = tc.reported })
			if !slices.Equal(h.gh.resolvedIDs, tc.want) {
				t.Errorf("resolved %v, want %v", h.gh.resolvedIDs, tc.want)
			}
			if got := h.push("synchronize", mainBase, head3); got.LastReviewedSHA != tc.next {
				t.Errorf("last reviewed = %q, want %q", got.LastReviewedSHA, tc.next)
			}
		})
	}

	// After a restart this server does not know what it asked for.
	t.Run("unknown review", func(t *testing.T) {
		h := newIncrementalHarness(t)
		h.gh.headSHA, h.gh.threads = head1, []prgate.ReviewThread{botThread("old", "file01.go")}
		h.finish(ReviewDispatchRequest{JobID: "j", CheckRunID: 5, BaseSHA: mainBase.SHA, HeadSHA: head1}, dc.VerdictPassed, nil, nil)
		if got := h.push("synchronize", mainBase, head2); len(h.gh.resolvedIDs) != 0 || got.LastReviewedSHA != "" {
			t.Errorf("resolved %v, last reviewed = %q", h.gh.resolvedIDs, got.LastReviewedSHA)
		}
	})
}

func TestAFindingThatComesBackIsPostedAgain(t *testing.T) {
	f := finding("F1", dc.SeverityMajor, "file01.go:3", "off by one")
	fp := prgate.FindingFingerprint("file01.go", f.Category, f.Quote)
	body := prgate.RenderInlineFinding(prgate.InlineFinding{Severity: string(f.Severity), Body: "off by one"}) + "\n\n" + prgate.FindingMarker(fp)
	for resolved, want := range map[bool]string{
		true:  "1 posted, 0 already open",
		false: "0 posted, 1 already open",
	} {
		h := newIncrementalHarness(t)
		h.gh.ownComments = []prgate.ExistingReviewComment{{ID: 5, NodeID: "PRRC_5", Path: "file01.go", Line: 3, Body: body}}
		h.gh.threads = []prgate.ReviewThread{{ID: "T", IsResolved: resolved, Path: "file01.go", BotAuthored: true, RootBody: body, RootNodeID: "PRRC_5"}}
		check := h.finish(h.push("opened", mainBase, head1), dc.VerdictFailed, []dc.ReviewFinding{f}, nil)
		if !strings.Contains(check.Output.Summary, want) {
			t.Errorf("resolved %v: summary lacks %q:\n%s", resolved, want, check.Output.Summary)
		}
	}
}

// GitHub refuses the mutation in an HTTP 200, and reports the number of comments.
func TestHostedThreadsWithRepliesAndRefusedTokens(t *testing.T) {
	mutations := 0
	node := func(id string, total int) map[string]any {
		return map[string]any{"id": id, "path": "a.go", "comments": map[string]any{"totalCount": total, "nodes": []any{map[string]any{
			"id": "C-" + id, "body": botThread(id, "a.go").RootBody, "author": map[string]any{"__typename": "Bot", "login": "app"}}}}}
	}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct{ Query string }
		_ = json.NewDecoder(r.Body).Decode(&req)
		if strings.HasPrefix(req.Query, "mutation") {
			mutations++
			_, _ = w.Write([]byte(`{"data":{"resolveReviewThread":null},"errors":[{"type":"FORBIDDEN","message":"Resource not accessible by integration"}]}`))
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"data": map[string]any{"repository": map[string]any{"pullRequest": map[string]any{
			"reviewThreads": map[string]any{"nodes": []any{node("replied", 2), node("one", 1), node("two", 1), node("three", 1)}}}}}})
	}))
	defer srv.Close()
	client := &HTTPGitHubClient{APIBase: srv.URL, HTTPClient: srv.Client(), botLogin: "app[bot]"}
	adapter := threadManagerAdapter{mgr: client, token: "tok"}
	threads, err := adapter.ListPullRequestReviewThreads(t.Context(), "acme", "widget", 42)
	if err != nil || len(threads) != 4 || !threads[0].HasReplies || threads[1].HasReplies || threads[1].RootNodeID != "C-one" {
		t.Fatalf("threads = %+v, %v", threads, err)
	}
	n, err := prgate.ResolveAddressedThreads(t.Context(), adapter, adapter, "acme", "widget", 42, nil, prgate.ThreadReconciliationScope{FullPR: true})
	if n != 0 || mutations != 1 || err == nil || !strings.Contains(err.Error(), "thread one:") || !strings.Contains(err.Error(), "2 more thread(s) not tried") {
		t.Errorf("resolved %d with %d mutations: %v", n, mutations, err)
	}
}

func TestIncompleteCoverageCheckRunFailsClosedWithActionRequired(t *testing.T) {
	run := func(persona string, status dc.ReviewerStatus) dc.ReviewerRun {
		return dc.ReviewerRun{ID: persona, Persona: persona, Model: "m", Status: status}
	}
	security := run("security", dc.ReviewerCompleted)
	correctness := run("correctness", dc.ReviewerCompleted)
	failedReviewer := run("tests", dc.ReviewerFailed)
	failedTriage := run(prgate.ManviTriagePersona, dc.ReviewerFailed)

	for name, tc := range map[string]struct {
		change         func(*incrementalHarness, *ReviewCallbackPayload)
		wantSummarySub []string
	}{
		"files omitted": {
			change: func(_ *incrementalHarness, p *ReviewCallbackPayload) {
				p.FilesReviewed = []string{"file01.go", "file02.go"}
				p.FilesOmitted = []OmittedFile{{Path: "big.go", Reason: "budget"}}
			},
			wantSummarySub: []string{
				"#### Coverage",
				"- **Coverage:** incomplete; findings may be missing and human review is needed",
				"- **Files:** 2 reviewed, 1 not reviewed or only in part",
			},
		},
		"files skipped": {
			change: func(_ *incrementalHarness, p *ReviewCallbackPayload) {
				p.FilesReviewed = []string{"file01.go"}
				p.FilesSkipped = []string{"gen1.go", "gen2.go"}
			},
			wantSummarySub: []string{
				"#### Coverage",
				"- **Coverage:** incomplete; findings may be missing and human review is needed",
				"- **Files:** 1 reviewed, 2 not reviewed or only in part",
			},
		},
		"findings over cap": {
			change: func(_ *incrementalHarness, p *ReviewCallbackPayload) {
				p.FindingsOverCap = 12
			},
			wantSummarySub: []string{
				"#### Coverage",
				"- **Coverage:** incomplete; findings may be missing and human review is needed",
				"- **Over the limit:** 12 finding(s) were left out and 0 reviewer(s) reached the limit, so findings may be missing",
				"- **Files:** 1 reviewed, 0 not reviewed or only in part",
			},
		},
		"reviewers at cap": {
			change: func(_ *incrementalHarness, p *ReviewCallbackPayload) {
				p.ReviewersAtCap = 2
			},
			wantSummarySub: []string{
				"#### Coverage",
				"- **Coverage:** incomplete; findings may be missing and human review is needed",
				"- **Over the limit:** 0 finding(s) were left out and 2 reviewer(s) reached the limit, so findings may be missing",
				"- **Files:** 1 reviewed, 0 not reviewed or only in part",
			},
		},
		"failed third reviewer with quorum met": {
			change: func(h *incrementalHarness, p *ReviewCallbackPayload) {
				p.ReviewRecord.Reviewers = []dc.ReviewerRun{security, correctness, failedReviewer}
				if err := p.ReviewRecord.Sign("worker-1", h.priv); err != nil {
					h.t.Fatal(err)
				}
			},
			wantSummarySub: []string{
				"#### Coverage",
				"- **Coverage:** incomplete; findings may be missing and human review is needed",
				"- **Reviewer completion:** not every reviewer run completed",
				"- **Files:** 1 reviewed, 0 not reviewed or only in part",
			},
		},
		"failed triage run with quorum met": {
			change: func(h *incrementalHarness, p *ReviewCallbackPayload) {
				p.ReviewRecord.Reviewers = []dc.ReviewerRun{failedTriage, security, correctness}
				if err := p.ReviewRecord.Sign("worker-1", h.priv); err != nil {
					h.t.Fatal(err)
				}
			},
			wantSummarySub: []string{
				"#### Coverage",
				"- **Coverage:** incomplete; findings may be missing and human review is needed",
				"- **Reviewer completion:** not every reviewer run completed",
				"- **Files:** 1 reviewed, 0 not reviewed or only in part",
			},
		},
	} {
		t.Run(name, func(t *testing.T) {
			h := newIncrementalHarness(t)
			check := h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, func(p *ReviewCallbackPayload) {
				// Use an oversized summary to ensure coverage disclosures appear before
				// payload.Summary and are never truncated by enforceMaxSummaryBytes.
				p.Summary = strings.Repeat("verbose narrative line.\n", 4000)
				tc.change(h, p)
			})
			if check.Conclusion != "action_required" {
				t.Errorf("conclusion = %q, want %q", check.Conclusion, "action_required")
			}
			if !strings.Contains(strings.ToLower(check.Output.Title), "incomplete coverage") {
				t.Errorf("title = %q, want incomplete coverage indicator", check.Output.Title)
			}
			for _, want := range tc.wantSummarySub {
				if !strings.Contains(check.Output.Summary, want) {
					t.Errorf("summary lacks %q:\n%s", want, check.Output.Summary)
				}
			}
			covIdx := strings.Index(check.Output.Summary, "#### Coverage")
			sumIdx := strings.Index(check.Output.Summary, "#### Summary")
			if covIdx < 0 || sumIdx < 0 || covIdx > sumIdx {
				t.Errorf("expected #### Coverage before #### Summary (cov=%d, sum=%d)", covIdx, sumIdx)
			}
		})
	}
}

func TestCheckRunNeverLeaksSecretPathsFromOmittedOrSkippedFiles(t *testing.T) {
	h := newIncrementalHarness(t)
	check := h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, func(p *ReviewCallbackPayload) {
		p.FilesReviewed = []string{"file01.go"}
		p.FilesOmitted = []OmittedFile{
			{Path: ".env.production", Reason: "secret"},
			{Path: "secrets/signing.key", Reason: "budget"},
		}
		p.FilesSkipped = []string{".env.local", "config/prod.pem"}
	})
	if check.Conclusion != "action_required" {
		t.Errorf("conclusion = %q, want action_required", check.Conclusion)
	}
	if want := "- **Files:** 1 reviewed, 4 not reviewed or only in part"; !strings.Contains(check.Output.Summary, want) {
		t.Errorf("summary lacks %q:\n%s", want, check.Output.Summary)
	}
	published := check.Output.Title + "\n" + check.Output.Summary + "\n" + check.Output.Text
	for _, ann := range check.Output.Annotations {
		published += "\n" + ann.Path + " " + ann.Title + " " + ann.Message
	}
	for _, secret := range []string{".env.production", "secrets/signing.key", ".env.local", "config/prod.pem"} {
		if strings.Contains(published, secret) {
			t.Errorf("Check Run output leaked secret path %q:\n%s", secret, published)
		}
	}
}

func TestWholeCleanReviewConcludesSuccessWithFileCountsAndNoGapWarnings(t *testing.T) {
	h := newIncrementalHarness(t)
	check := h.finish(h.push("opened", mainBase, head1), dc.VerdictPassed, nil, func(p *ReviewCallbackPayload) {
		p.FilesReviewed = []string{"file01.go", "file02.go", "file03.go"}
	})
	if check.Conclusion != "success" {
		t.Errorf("conclusion = %q, want success", check.Conclusion)
	}
	if !strings.Contains(check.Output.Title, "passed (2 of 2 reviewer(s) completed)") {
		t.Errorf("title = %q, want passed title", check.Output.Title)
	}
	for _, want := range []string{
		"#### Coverage",
		"- **Files:** 3 reviewed, 0 not reviewed or only in part",
	} {
		if !strings.Contains(check.Output.Summary, want) {
			t.Errorf("summary lacks %q:\n%s", want, check.Output.Summary)
		}
	}
	for _, forbid := range []string{
		"- **Coverage:** incomplete",
		"- **Reviewer completion:**",
		"- **Over the limit:**",
	} {
		if strings.Contains(check.Output.Summary, forbid) {
			t.Errorf("clean whole review summary should not contain %q:\n%s", forbid, check.Output.Summary)
		}
	}
}
