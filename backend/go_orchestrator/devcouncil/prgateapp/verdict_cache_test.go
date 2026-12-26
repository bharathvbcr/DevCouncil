package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

type trackingSuiteRunner struct {
	mu          sync.Mutex
	suiteCalls  []RunRequest
	dedupCalls  []RunRequest
	suiteResult SuiteResult
	suiteErr    error
	dedupResult DedupReport
	dedupErr    error
}

func (r *trackingSuiteRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	res, err := r.RunSuite(ctx, req)
	if err != nil {
		return prgate.Report{}, err
	}
	return res.PRGate, res.PRGateErr
}

func (r *trackingSuiteRunner) RunSuite(_ context.Context, req RunRequest) (SuiteResult, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.suiteCalls = append(r.suiteCalls, req)
	return r.suiteResult, r.suiteErr
}

func (r *trackingSuiteRunner) RunDedupOnly(_ context.Context, req RunRequest) (DedupReport, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.dedupCalls = append(r.dedupCalls, req)
	return r.dedupResult, r.dedupErr
}

func (r *trackingSuiteRunner) counts() (suite int, dedup int) {
	r.mu.Lock()
	defer r.mu.Unlock()
	return len(r.suiteCalls), len(r.dedupCalls)
}

func sendSignedWebhook(t *testing.T, handler http.Handler, eventType, deliveryID string, payload any) *httptest.ResponseRecorder {
	t.Helper()
	body, err := json.Marshal(payload)
	if err != nil {
		t.Fatalf("marshal webhook payload: %v", err)
	}
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", strings.NewReader(string(body)))
	req.Header.Set("X-GitHub-Event", eventType)
	req.Header.Set("X-GitHub-Delivery", deliveryID)
	req.Header.Set("X-Hub-Signature-256", ComputeWebhookSignature(testSecret, body))
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	return rec
}

func sampleCleanSuite(baseSHA, headSHA, baseRef, patchID string, changedFiles []string) SuiteResult {
	return SuiteResult{
		PRGate: prgate.Report{
			Schema:       "devcouncil.pr_gate/v1",
			Outcome:      prgate.OutcomeSuccess,
			ExitCode:     0,
			Mode:         "enforce",
			BaseSHA:      baseSHA,
			HeadSHA:      headSHA,
			MergeBaseSHA: baseSHA,
			Summary: prgate.SummaryCounts{
				ChangedFiles: len(changedFiles),
			},
		},
		Verify: VerifyReport{
			BaseSHA:      baseSHA,
			HeadSHA:      headSHA,
			Verdict:      VerifyVerdictPassed,
			Passed:       true,
			ChangedFiles: changedFiles,
		},
		Dedup: DedupReport{
			BaseRef:       baseRef,
			BaseSHA:       baseSHA,
			HeadSHA:       headSHA,
			TargetPatchID: patchID,
		},
	}
}

// upgradedRunner reports the version of a tool that is replaced while its first
// run is in progress.
type upgradedRunner struct {
	trackingSuiteRunner
	version string
}

func (r *upgradedRunner) ToolVersion() string { return r.version }

func (r *upgradedRunner) RunSuite(ctx context.Context, req RunRequest) (SuiteResult, error) {
	r.version = "v2"
	return r.trackingSuiteRunner.RunSuite(ctx, req)
}

func TestVerdictCacheMissesAfterToolUpgradeInPlace(t *testing.T) {
	runner := &upgradedRunner{version: "v1"}
	runner.suiteResult = sampleCleanSuite(testBaseSHA, testHeadSHA, "main", "aaaa111122223333444455556666777788889999", []string{"src/app.go"})
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: &fakeGitHub{}, Runner: runner})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, false, "public")
	// The first verdict belongs to v1, so the second run is needed; the third
	// has a v2 verdict to reuse.
	for i, wantRuns := range []int{1, 2, 2} {
		rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), fmt.Sprintf("delivery-upgrade-%d", i), "pull_request")
		if rec.Code != http.StatusAccepted {
			t.Fatalf("delivery %d: status %d", i, rec.Code)
		}
		waitIdle(t, srv)
		if got, _ := runner.counts(); got != wantRuns {
			t.Fatalf("after delivery %d: %d suite runs, want %d", i, got, wantRuns)
		}
	}
	if first, second := runner.suiteCalls[0].ToolVersion, runner.suiteCalls[1].ToolVersion; first != "v1" || second != "v2" {
		t.Fatalf("runs were given versions %q and %q, want v1 and v2", first, second)
	}
}

func TestVerdictCacheRetriesDedupAfterAdvisoryReport(t *testing.T) {
	gh := &fakeGitHub{
		openPRs: []OpenPullRequest{
			{Number: 42, Base: GitCommitRef{SHA: testBaseSHA, Ref: "main"}, Head: GitCommitRef{SHA: testHeadSHA}},
			{Number: 9, Base: GitCommitRef{SHA: testBaseSHA, Ref: "main"}, Head: GitCommitRef{SHA: strings.Repeat("3", 40)}},
		},
		prFiles: map[int][]PullRequestFile{42: {{Filename: "src/app.py"}}, 9: {{Filename: "src/app.py"}}},
	}
	suite := sampleCleanSuite(testBaseSHA, testHeadSHA, "main", "aaaa111122223333444455556666777788889999", []string{"src/app.py"})
	complete := suite.Dedup
	suite.Dedup.Advisory = []string{"sibling_fingerprint_failed_pr_9"}
	runner := &trackingSuiteRunner{suiteResult: suite, dedupResult: suite.Dedup}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: runner, ToolVersion: "v1"})
	defer srv.Shutdown(context.Background())

	event := PullRequestEvent{
		Action: "opened",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat-1"},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 555},
	}
	// The retry fails again on the second delivery and completes on the third,
	// so only the fourth has a full comparison to reuse.
	for i, wantDedup := range []int{0, 1, 2, 2} {
		if i == 2 {
			runner.mu.Lock()
			runner.dedupResult = complete
			runner.mu.Unlock()
		}
		rec := sendSignedWebhook(t, srv.Handler(), "pull_request", fmt.Sprintf("delivery-advisory-%d", i), event)
		if rec.Code != http.StatusAccepted {
			t.Fatalf("delivery %d: status %d", i, rec.Code)
		}
		waitIdle(t, srv)
		if got := len(runner.suiteCalls[0].Siblings); got != 1 {
			t.Fatalf("the suite was given %d siblings, want 1", got)
		}
		if sc, dc := runner.counts(); sc != 1 || dc != wantDedup {
			t.Fatalf("after delivery %d: suiteCalls=%d dedupCalls=%d, want 1, %d", i, sc, dc, wantDedup)
		}
	}
}

func TestVerdictCacheExactHitOnReopenAndMergeGroup(t *testing.T) {
	gh := &fakeGitHub{}
	runner := &trackingSuiteRunner{
		suiteResult: sampleCleanSuite(testBaseSHA, testHeadSHA, "main", "aaaa111122223333444455556666777788889999", []string{"src/app.go"}),
		dedupResult: DedupReport{
			BaseRef: "main",
			BaseSHA: testBaseSHA,
			HeadSHA: testHeadSHA,
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		ToolVersion:   "v1.0.0",
	})
	defer srv.Shutdown(context.Background())

	repo := RepositoryBody{
		ID:         42,
		Name:       "widget",
		FullName:   "acme/widget",
		Private:    false,
		Visibility: "public",
		CloneURL:   "https://github.com/acme/widget.git",
		Owner:      AccountOwner{ID: 1001, Login: "acme"},
	}

	// 1. Initial pull_request opened -> cache miss, runs full SuiteRunner.
	rec := sendSignedWebhook(t, srv.Handler(), "pull_request", "deliv-open-1", PullRequestEvent{
		Action: "opened",
		Number: 10,
		PullRequest: PullRequestBody{
			Number: 10,
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat-1"},
		},
		Repository:   repo,
		Installation: InstallationRef{ID: 555},
	})
	if rec.Code != http.StatusAccepted {
		t.Fatalf("opened status = %d, want 202", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}
	if sc, dc := runner.counts(); sc != 1 || dc != 0 {
		t.Fatalf("after opened: suiteCalls=%d dedupCalls=%d, want 1, 0", sc, dc)
	}

	// 2. pull_request reopened with same (baseSHA, headSHA) and unchanged siblings ->
	//    exact cache hit! Zero additional RunSuite or RunDedupOnly calls.
	rec = sendSignedWebhook(t, srv.Handler(), "pull_request", "deliv-reopen-2", PullRequestEvent{
		Action: "reopened",
		Number: 10,
		PullRequest: PullRequestBody{
			Number: 10,
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat-1"},
		},
		Repository:   repo,
		Installation: InstallationRef{ID: 555},
	})
	if rec.Code != http.StatusAccepted {
		t.Fatalf("reopened status = %d, want 202", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}
	if sc, dc := runner.counts(); sc != 1 || dc != 0 {
		t.Fatalf("after reopened: suiteCalls=%d dedupCalls=%d, want 1, 0", sc, dc)
	}

	// 3. merge_group checks_requested with same (baseSHA, headSHA) and 0 siblings ->
	//    exact cache hit! Publishes Check Runs without invoking RunSuite or RunDedupOnly.
	rec = sendSignedWebhook(t, srv.Handler(), "merge_group", "deliv-mg-3", MergeGroupEvent{
		Action: "checks_requested",
		MergeGroup: MergeGroupBody{
			BaseRef: "refs/heads/main",
			BaseSHA: testBaseSHA,
			HeadSHA: testHeadSHA,
			HeadRef: "refs/heads/gh-readonly-queue/main/pr-10-abc",
		},
		Repository:   repo,
		Installation: InstallationRef{ID: 555},
	})
	if rec.Code != http.StatusAccepted {
		t.Fatalf("merge_group status = %d, want 202", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}
	if sc, dc := runner.counts(); sc != 1 || dc != 0 {
		t.Fatalf("after merge_group (no siblings): suiteCalls=%d dedupCalls=%d, want 1, 0", sc, dc)
	}

	// Verify all three deliveries published completed Check Runs.
	if got := len(gh.finalCheckRuns()); got != 3 {
		t.Fatalf("expected 3 completed pr-gate Check Runs, got %d", got)
	}

	// 4. Now add an overlapping open sibling PR and send another reopen ->
	//    sibling set changed, so RunDedupOnly runs while RunSuite is STILL skipped!
	sibSHA := "3333333333333333333333333333333333333333"
	gh.mu.Lock()
	gh.openPRs = []OpenPullRequest{
		{Number: 10, Base: GitCommitRef{SHA: testBaseSHA, Ref: "main"}, Head: GitCommitRef{SHA: testHeadSHA}},
		{Number: 11, Base: GitCommitRef{SHA: testBaseSHA, Ref: "main"}, Head: GitCommitRef{SHA: sibSHA}},
	}
	gh.prFiles = map[int][]PullRequestFile{
		10: {{Filename: "src/app.go"}},
		11: {{Filename: "src/app.go"}},
	}
	gh.mu.Unlock()

	rec = sendSignedWebhook(t, srv.Handler(), "pull_request", "deliv-reopen-sib-4", PullRequestEvent{
		Action: "reopened",
		Number: 10,
		PullRequest: PullRequestBody{
			Number: 10,
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat-1"},
		},
		Repository:   repo,
		Installation: InstallationRef{ID: 555},
	})
	if rec.Code != http.StatusAccepted {
		t.Fatalf("reopen with new sibling status = %d, want 202", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}
	if sc, dc := runner.counts(); sc != 1 || dc != 1 {
		t.Fatalf("after sibling change: suiteCalls=%d dedupCalls=%d, want 1, 1", sc, dc)
	}
}

func TestVerdictCacheTenantIsolationAndBounds(t *testing.T) {
	now := time.Date(2026, 12, 19, 12, 0, 0, 0, time.UTC)
	cache := NewVerdictCache(time.Hour, 2)
	cache.now = func() time.Time { return now }

	k1 := VerdictCommitKey{InstallationID: 100, Owner: "acme", Repo: "app", BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, ToolVersion: "v1"}
	p1 := VerdictPatchKey{InstallationID: 100, Owner: "acme", Repo: "app", BaseRef: "main", ExactDiffDigest: "digest-1", ToolVersion: "v1"}
	v1 := CachedVerdict{
		PRGate:         prgate.Report{Outcome: prgate.OutcomeSuccess, BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, Blast: prgate.BlastQualification{Complete: true}},
		Verify:         VerifyReport{Verdict: VerifyVerdictPassed, Passed: true, ChangedFiles: []string{"a.go"}},
		BaseSHA:        testBaseSHA,
		HeadSHA:        testHeadSHA,
		ChangedFiles:   []string{"a.go"},
		BlastComplete:  true,
		ImpactedFiles:  []string{"b.go", "a_test.go"},
		TouchedSymbols: []string{"a.go::Foo"},
	}
	cache.Put(k1, p1, v1)
	if got, ok := cache.GetByPatchID(p1); !ok || !got.BlastComplete || len(got.ImpactedFiles) != 2 || len(got.TouchedSymbols) != 1 {
		t.Fatalf("expected complete blast metadata to be retained in CachedVerdict, got ok=%t verdict=%+v", ok, got)
	}

	// Incomplete Blast must NOT retain ImpactedFiles or TouchedSymbols.
	kIncomplete := VerdictCommitKey{InstallationID: 100, Owner: "acme", Repo: "app", BaseSHA: testBaseSHA, HeadSHA: "5555555555555555555555555555555555555555", ToolVersion: "v1"}
	cache.Put(kIncomplete, VerdictPatchKey{}, CachedVerdict{
		PRGate:         prgate.Report{Outcome: prgate.OutcomeSuccess, BaseSHA: testBaseSHA, HeadSHA: kIncomplete.HeadSHA, Blast: prgate.BlastQualification{Complete: false}},
		Verify:         VerifyReport{Verdict: VerifyVerdictPassed, Passed: true, ChangedFiles: []string{"a.go"}},
		BaseSHA:        testBaseSHA,
		HeadSHA:        kIncomplete.HeadSHA,
		ChangedFiles:   []string{"a.go"},
		BlastComplete:  true,
		ImpactedFiles:  []string{"b.go"},
		TouchedSymbols: []string{"a.go::Foo"},
	})
	if got, ok := cache.GetByCommit(kIncomplete); !ok || got.BlastComplete || len(got.ImpactedFiles) != 0 || len(got.TouchedSymbols) != 0 {
		t.Fatalf("expected incomplete blast to clear BlastComplete/ImpactedFiles/TouchedSymbols, got ok=%t verdict=%+v", ok, got)
	}
	// Reset cache to test bounded LRU eviction with maxEntries = 2 cleanly.
	cache = NewVerdictCache(time.Hour, 2)
	cache.now = func() time.Time { return now }
	cache.Put(k1, p1, v1)

	// Different installationID must NOT see tenant 100's verdict.
	otherTenant := k1
	otherTenant.InstallationID = 200
	if _, ok := cache.GetByCommit(otherTenant); ok {
		t.Fatalf("cross-installation commit cache leak")
	}
	otherPatch := p1
	otherPatch.InstallationID = 200
	if _, ok := cache.GetByPatchID(otherPatch); ok {
		t.Fatalf("cross-installation patch cache leak")
	}

	// Different toolVersion must NOT hit.
	otherTool := k1
	otherTool.ToolVersion = "v2"
	if _, ok := cache.GetByCommit(otherTool); ok {
		t.Fatalf("toolVersion mismatch must not hit verdict cache")
	}

	// Bounded LRU eviction with maxEntries = 2.
	k2 := k1
	k2.HeadSHA = "3333333333333333333333333333333333333333"
	k3 := k1
	k3.HeadSHA = "4444444444444444444444444444444444444444"
	cache.Put(k2, VerdictPatchKey{}, v1)
	// Touch k1 so k2 becomes LRU.
	if _, ok := cache.GetByCommit(k1); !ok {
		t.Fatalf("expected k1 hit")
	}
	cache.Put(k3, VerdictPatchKey{}, v1)
	if cache.Len() != 2 {
		t.Fatalf("cache.Len() = %d, want 2", cache.Len())
	}
	if _, ok := cache.GetByCommit(k2); ok {
		t.Fatalf("expected LRU entry k2 to be evicted")
	}
	if _, ok := cache.GetByCommit(k1); !ok {
		t.Fatalf("expected MRU entry k1 to remain")
	}

	// TTL expiration.
	now = now.Add(2 * time.Hour)
	if _, ok := cache.GetByCommit(k1); ok {
		t.Fatalf("expected expired entry k1 to miss")
	}
	if _, ok := cache.GetByPatchID(p1); ok {
		t.Fatalf("expected expired patch entry p1 to miss")
	}
}

func TestVerdictCacheDoesNotCacheDegradedResults(t *testing.T) {
	gh := &fakeGitHub{}
	degradedSuite := sampleCleanSuite(testBaseSHA, testHeadSHA, "main", "patch-deg", []string{"a.go"})
	degradedSuite.PRGate.Outcome = prgate.OutcomeError
	degradedSuite.PRGate.Degraded = []prgate.DegradedItem{{Code: "devmap_timeout", Message: "timed out"}}

	runner := &trackingSuiteRunner{suiteResult: degradedSuite}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		ToolVersion:   "v1",
	})
	defer srv.Shutdown(context.Background())

	repo := RepositoryBody{ID: 1, Name: "r", FullName: "o/r", Visibility: "public", Owner: AccountOwner{ID: 1, Login: "o"}}
	ev := PullRequestEvent{
		Action:       "opened",
		Number:       5,
		PullRequest:  PullRequestBody{Number: 5, Base: GitCommitRef{SHA: testBaseSHA, Ref: "main"}, Head: GitCommitRef{SHA: testHeadSHA}},
		Repository:   repo,
		Installation: InstallationRef{ID: 77},
	}

	sendSignedWebhook(t, srv.Handler(), "pull_request", "deg-1", ev)
	_ = srv.WaitIdle(context.Background())
	ev.Action = "reopened"
	sendSignedWebhook(t, srv.Handler(), "pull_request", "deg-2", ev)
	_ = srv.WaitIdle(context.Background())

	if sc, _ := runner.counts(); sc != 2 {
		t.Fatalf("degraded result must not be cached; got suiteCalls=%d, want 2", sc)
	}
}

func TestCleanRebasePatchIDVerdictCacheHitAndOverlapFallback(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseShared := "pub fn alpha() -> i32 { 1 }\n\n// line 1\n// line 2\n// line 3\n// line 4\n// line 5\n\npub fn beta() -> i32 { 0 }\n"
	_ = fx.commitFile("src/shared.rs", baseShared, "base 1")
	_ = fx.commitFile("src/other.rs", "pub fn other() -> i32 { 0 }\n", "add other")
	base1 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// PR branch edits alpha() in src/shared.rs on top of base1.
	runGit(t, fx.workDir, "checkout", "-b", "pr-1", base1)
	head1 := fx.commitFile("src/shared.rs", strings.Replace(baseShared, "alpha() -> i32 { 1 }", "alpha() -> i32 { 2 }", 1), "pr edits alpha")

	// Advance main to base2 editing ONLY src/other.rs (disjoint from PR's src/shared.rs).
	runGit(t, fx.workDir, "checkout", "main")
	base2 := fx.commitFile("src/other.rs", "pub fn other() -> i32 { 42 }\n", "main edits unrelated other.rs")

	// Cleanly rebase pr-1 onto base2 -> head2 has identical git patch-id --stable.
	runGit(t, fx.workDir, "checkout", "-b", "pr-1-rebased-clean", base2)
	runGit(t, fx.workDir, "cherry-pick", head1)
	head2 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Advance main to base3 editing beta() in src/shared.rs (overlapping file, non-conflicting hunk).
	runGit(t, fx.workDir, "checkout", "main")
	base3 := fx.commitFile("src/shared.rs", strings.Replace(baseShared, "beta() -> i32 { 0 }", "beta() -> i32 { 9 }", 1), "main edits shared.rs")

	// Rebase pr-1 onto base3 -> head3 has identical patch-id, but base1..base3 modified src/shared.rs!
	runGit(t, fx.workDir, "checkout", "-b", "pr-1-rebased-overlap", base3)
	runGit(t, fx.workDir, "cherry-pick", head1)
	head3 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	fx.pushAll()

	// Stage 3 is the in-process PR gate pipeline; a counting fake dcverify
	// observes how many times it runs fresh.
	countFile := filepath.Join(t.TempDir(), "stage3.count")
	readCount := func() int {
		b, err := os.ReadFile(countFile)
		if err != nil {
			return 0
		}
		return len(strings.Fields(string(b)))
	}

	gh := &fakeGitHub{}
	snapCache, err := NewSnapshotCache(t.TempDir(), 256<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	// A report without DevMap's blast analysis is degraded and never cached, so
	// the pipeline gets a real devmap to produce cacheable verdicts.
	cliRunner := &CLIRunner{
		DevMapBin:     testsupport.Devmap(t),
		DCVerifyBin:   writeFakeDCVerify(t, countFile),
		BuildIndex:    true,
		Timeout:       time.Minute,
		SnapshotCache: snapCache,
	}
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, base2, 888, "acme", "rebase-demo")
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        cliRunner,
		ToolVersion:   "test-tool-v1",
	})
	defer srv.Shutdown(context.Background())

	repo := RepositoryBody{
		ID:         77,
		Name:       "rebase-demo",
		FullName:   "acme/rebase-demo",
		Visibility: "public",
		CloneURL:   fx.cloneURL,
		Owner:      AccountOwner{ID: 100, Login: "acme"},
	}

	// 1. Initial PR run on (base1, head1) -> cold run, Stage 3 runs once.
	rec := sendSignedWebhook(t, srv.Handler(), "pull_request", "rebase-1", PullRequestEvent{
		Action:       "opened",
		Number:       1,
		PullRequest:  PullRequestBody{Number: 1, Base: GitCommitRef{SHA: base1, Ref: "main"}, Head: GitCommitRef{SHA: head1}},
		Repository:   repo,
		Installation: InstallationRef{ID: 888},
	})
	if rec.Code != http.StatusAccepted {
		t.Fatalf("run 1 status = %d", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle 1: %v", err)
	}
	if got := readCount(); got != 1 {
		t.Fatalf("after initial run: Stage 3 count = %d, want 1", got)
	}

	// 2. Clean rebase onto base2 (disjoint base diff) -> targetPatchID hit! Stage 3 skipped!
	rec = sendSignedWebhook(t, srv.Handler(), "pull_request", "rebase-2", PullRequestEvent{
		Action:       "synchronize",
		Number:       1,
		PullRequest:  PullRequestBody{Number: 1, Base: GitCommitRef{SHA: base2, Ref: "main"}, Head: GitCommitRef{SHA: head2}},
		Repository:   repo,
		Installation: InstallationRef{ID: 888},
	})
	if rec.Code != http.StatusAccepted {
		t.Fatalf("run 2 status = %d", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle 2: %v", err)
	}
	if got := readCount(); got != 1 {
		t.Fatalf("after clean disjoint rebase: Stage 3 count = %d, want 1 (cached verdict reused)", got)
	}

	// 3. Rebase onto base3 (overlapping modification to src/shared.rs) -> MUST fall through to fresh run!
	rec = sendSignedWebhook(t, srv.Handler(), "pull_request", "rebase-3", PullRequestEvent{
		Action:       "synchronize",
		Number:       1,
		PullRequest:  PullRequestBody{Number: 1, Base: GitCommitRef{SHA: base3, Ref: "main"}, Head: GitCommitRef{SHA: head3}},
		Repository:   repo,
		Installation: InstallationRef{ID: 888},
	})
	if rec.Code != http.StatusAccepted {
		t.Fatalf("run 3 status = %d", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle 3: %v", err)
	}
	if got := readCount(); got != 2 {
		t.Fatalf("after overlapping rebase: Stage 3 count = %d, want 2 (fallback to fresh run)", got)
	}
}

func TestIsBaseBlastDisjointFromPRFailClosedCases(t *testing.T) {
	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	prFiles := map[string]struct{}{
		"auth.py":      {},
		"caller.py":    {},
		"test_auth.py": {},
	}
	prSymbols := map[string]struct{}{
		"auth.py::verify_token": {},
	}
	baseDiff := []string{"billing.py"}

	cleanBlast := func() *devmap.Blast {
		return &devmap.Blast{
			Change:   baseSHA + ".." + headSHA,
			Complete: true,
			ChangedFiles: []devmap.BlastChangedFile{
				{Path: "billing.py", Status: "modified"},
			},
			Seeds: []devmap.BlastSeed{
				{FilePath: "billing.py", QualifiedName: "billing.py::charge", StartLine: 1, EndLine: 2},
			},
			Impacted: []devmap.BlastImpact{
				{Distance: 1, FilePath: "invoice.py", QualifiedName: "invoice.py::send", Confidence: 1.0},
			},
			Tests: []devmap.BlastTest{
				{Distance: 1, Path: "test_billing.py"},
			},
		}
	}

	if !isBaseBlastDisjointFromPR(cleanBlast(), headSHA, baseDiff, prFiles, prSymbols) {
		t.Fatalf("expected clean disjoint devmap.Blast to allow reuse")
	}

	// Complete == false must fail closed.
	incomplete := cleanBlast()
	incomplete.Complete = false
	if isBaseBlastDisjointFromPR(incomplete, headSHA, baseDiff, prFiles, prSymbols) {
		t.Fatalf("expected Complete=false to fail closed")
	}

	// A cut answer must fail closed though Complete is true and what survived is
	// disjoint: the elements that were cut are the ones that could intersect.
	cut := cleanBlast()
	cut.Truncation = &devmap.BlastTruncation{ArraysTotal: 1, Arrays: []devmap.BlastTruncatedArray{{Pointer: "/impacted", Kept: 1, Total: 9}}}
	if isBaseBlastDisjointFromPR(cut, headSHA, baseDiff, prFiles, prSymbols) {
		t.Fatalf("expected a truncated blast to fail closed")
	}

	// Non-empty Unavailable must fail closed even if Complete is erroneously true.
	withUnavailable := cleanBlast()
	withUnavailable.Unavailable = []devmap.BlastUnavailable{{Kind: "impact_incomplete"}}
	if isBaseBlastDisjointFromPR(withUnavailable, headSHA, baseDiff, prFiles, prSymbols) {
		t.Fatalf("expected non-empty Unavailable to fail closed")
	}

	// Non-empty Unattributed (including outside_every_symbol) must fail closed.
	withUnattributed := cleanBlast()
	withUnattributed.Unattributed = []devmap.BlastUnattributed{{Path: "billing.py", Reason: "outside_every_symbol"}}
	if isBaseBlastDisjointFromPR(withUnattributed, headSHA, baseDiff, prFiles, prSymbols) {
		t.Fatalf("expected non-empty Unattributed to fail closed")
	}

	// Intersecting Impacted file must fail closed.
	hitImpacted := cleanBlast()
	hitImpacted.Impacted = append(hitImpacted.Impacted, devmap.BlastImpact{Distance: 1, FilePath: "caller.py", QualifiedName: "caller.py::run", Confidence: 1.0})
	if isBaseBlastDisjointFromPR(hitImpacted, headSHA, baseDiff, prFiles, prSymbols) {
		t.Fatalf("expected intersecting Impacted file to fail closed")
	}

	// Intersecting Test file must fail closed.
	hitTest := cleanBlast()
	hitTest.Tests = append(hitTest.Tests, devmap.BlastTest{Distance: 1, Path: "test_auth.py"})
	if isBaseBlastDisjointFromPR(hitTest, headSHA, baseDiff, prFiles, prSymbols) {
		t.Fatalf("expected intersecting Tests file to fail closed")
	}

	// Head SHA mismatch must fail closed.
	if isBaseBlastDisjointFromPR(cleanBlast(), strings.Repeat("c", 40), baseDiff, prFiles, prSymbols) {
		t.Fatalf("expected mismatched Head SHA to fail closed")
	}
}

func TestExactDiffDigestAndDevMapRebaseReuseIntegration(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	_ = fx.commitFile("auth.py", "def verify_token(token):\n    if token == \"admin\":\n        return False\n    return False\n", "base auth")
	_ = fx.commitFile("mid.py", "from auth import verify_token\n\ndef check(token):\n    return verify_token(token)\n", "base mid")
	_ = fx.commitFile("caller.py", "from mid import check\n\ndef entry():\n    return check(\"admin\")\n", "base caller")
	_ = fx.commitFile("config.yaml", "rules:\n  allow: false\n  nested: false\n", "base yaml")
	_ = fx.commitFile("services/billing/billing.py", "def charge(amount):\n    return amount\n", "base billing")
	_ = fx.commitFile("go.mod", "module example.com/demo\n\ngo 1.22\n", "base go.mod")
	base1 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// PR branch v1: edits indexed auth.py so DevMap Blast is complete and cacheable.
	runGit(t, fx.workDir, "checkout", "-b", "pr-v1", base1)
	head1 := fx.commitFile("auth.py", "def verify_token(token):\n    if token == \"admin\":\n        return True\n    return False\n", "pr auth")

	// PR branch v2 (same base1): Python indentation edit (same git patch-id --stable, different ExactDiffDigest).
	runGit(t, fx.workDir, "checkout", "-b", "pr-py-indent", base1)
	headPyIndent := fx.commitFile("auth.py", "def verify_token(token):\n    if token == \"admin\":\n     return True\n    return False\n", "pr auth indent")

	// PR branches for YAML indentation edit (same git patch-id --stable, different ExactDiffDigest).
	runGit(t, fx.workDir, "checkout", "-b", "pr-yaml-v1", base1)
	headYaml1 := fx.commitFile("config.yaml", "rules:\n  allow: true\n  nested: false\n", "pr yaml v1")
	runGit(t, fx.workDir, "checkout", "-b", "pr-yaml-indent", base1)
	headYamlIndent := fx.commitFile("config.yaml", "rules:\n    allow: true\n  nested: false\n", "pr yaml indent")

	// Verify ExactDiffDigest differs for both Python and YAML indentation edits while git patch-id --stable collides.
	ctx := context.Background()
	env := os.Environ()
	d1, err := computeExactDiffDigest(ctx, fx.workDir, env, base1, head1)
	if err != nil || d1 == "" {
		t.Fatalf("computeExactDiffDigest head1: %q err=%v", d1, err)
	}
	dPy, err := computeExactDiffDigest(ctx, fx.workDir, env, base1, headPyIndent)
	if err != nil || dPy == "" || dPy == d1 {
		t.Fatalf("expected Python indentation edit to produce distinct ExactDiffDigest: d1=%q dPy=%q err=%v", d1, dPy, err)
	}
	dYaml1, err := computeExactDiffDigest(ctx, fx.workDir, env, base1, headYaml1)
	if err != nil || dYaml1 == "" {
		t.Fatalf("computeExactDiffDigest headYaml1: %q err=%v", dYaml1, err)
	}
	dYaml2, err := computeExactDiffDigest(ctx, fx.workDir, env, base1, headYamlIndent)
	if err != nil || dYaml2 == "" || dYaml2 == dYaml1 {
		t.Fatalf("expected YAML indentation edit to produce distinct ExactDiffDigest: dYaml1=%q dYaml2=%q err=%v", dYaml1, dYaml2, err)
	}

	// Base 2: independent subsystem edit (services/billing/billing.py) -> SHOULD REUSE.
	runGit(t, fx.workDir, "checkout", "main")
	baseIndependent := fx.commitFile("services/billing/billing.py", "def charge(amount):\n    return amount + 5\n", "base independent billing")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-independent", baseIndependent)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headIndependent := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Base 3: transitive caller edit (caller.py -> mid.py -> auth.py) -> MUST MISS.
	runGit(t, fx.workDir, "checkout", "main")
	baseTransitiveCaller := fx.commitFile("caller.py", "from mid import check\n\ndef entry():\n    return check(\"user\")\n", "base edits transitive caller.py")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-caller", baseTransitiveCaller)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headTransitiveCaller := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Base 4: go.mod edit -> MUST MISS.
	runGit(t, fx.workDir, "checkout", "main")
	baseGoMod := fx.commitFile("go.mod", "module example.com/demo\n\ngo 1.23\n", "base edits go.mod")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-gomod", baseGoMod)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headGoMod := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Base 5: .devcouncil.yaml edit -> MUST MISS.
	runGit(t, fx.workDir, "checkout", "main")
	basePolicy := fx.commitFile(".devcouncil.yaml", "mode: enforce\n", "base edits .devcouncil.yaml")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-policy", basePolicy)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headPolicy := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Base 6: path rejected by gitrev.CheckRepoPath (contains backslash) -> MUST MISS.
	runGit(t, fx.workDir, "checkout", "main")
	badPath := `bad\path.txt`
	if err := os.WriteFile(filepath.Join(fx.workDir, badPath), []byte("bad\n"), 0o600); err != nil {
		t.Fatalf("write backslash path: %v", err)
	}
	runGit(t, fx.workDir, "add", "--", badPath)
	runGit(t, fx.workDir, "commit", "-m", "base adds backslash path")
	baseBadPath := runGit(t, fx.workDir, "rev-parse", "HEAD")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-badpath", baseBadPath)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headBadPath := runGit(t, fx.workDir, "rev-parse", "HEAD")

	fx.pushAll()

	realDevMap := testsupport.Devmap(t)
	devmapLog := filepath.Join(t.TempDir(), "devmap-calls.log")
	devmapWrapper := writeWarmCacheCountingDevMapWrapper(t, realDevMap, devmapLog, "")

	dcverifyCountFile := filepath.Join(t.TempDir(), "dcverify.count")
	readDCVerifyCount := func() int {
		b, err := os.ReadFile(dcverifyCountFile)
		if err != nil {
			return 0
		}
		return len(strings.Fields(string(b)))
	}

	snapCache, err := NewSnapshotCache(t.TempDir(), 256<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	cliRunner := &CLIRunner{
		DevMapBin:     devmapWrapper,
		DCVerifyBin:   writeFakeDCVerify(t, dcverifyCountFile),
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
		SnapshotCache: snapCache,
	}

	const instID int64 = 7771
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, baseIndependent, instID, "acme", "exact-diff-demo")
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, baseTransitiveCaller, instID, "acme", "exact-diff-demo")
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, baseGoMod, instID, "acme", "exact-diff-demo")
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, basePolicy, instID, "acme", "exact-diff-demo")
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, baseBadPath, instID, "acme", "exact-diff-demo")

	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        cliRunner,
		ToolVersion:   "exact-diff-v1",
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	repo := RepositoryBody{
		ID:         771,
		Name:       "exact-diff-demo",
		FullName:   "acme/exact-diff-demo",
		Visibility: "public",
		CloneURL:   fx.cloneURL,
		Owner:      AccountOwner{ID: 100, Login: "acme"},
	}

	runPR := func(delivery, action, baseSHA, headSHA string) {
		t.Helper()
		rec := sendSignedWebhook(t, srv.Handler(), "pull_request", delivery, PullRequestEvent{
			Action:       action,
			Number:       7,
			PullRequest:  PullRequestBody{Number: 7, Base: GitCommitRef{SHA: baseSHA, Ref: "main"}, Head: GitCommitRef{SHA: headSHA, Ref: "pr-v1"}},
			Repository:   repo,
			Installation: InstallationRef{ID: instID},
		})
		if rec.Code != http.StatusAccepted {
			t.Fatalf("%s status = %d, want 202", delivery, rec.Code)
		}
		if err := srv.WaitIdle(context.Background()); err != nil {
			t.Fatalf("%s WaitIdle: %v", delivery, err)
		}
	}

	// 1. Initial run on (base1, head1) -> Stage 2=1, Stage 3=1.
	runPR("ed-1-init", "opened", base1, head1)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 1 || gotB != 1 {
		t.Fatalf("after init: dcverify=%d prgate-bundle=%d, want 1, 1", gotV, gotB)
	}

	// 2. Python indentation edit -> MUST MISS (Stage 2=2, Stage 3=2).
	runPR("ed-2-py-indent", "synchronize", base1, headPyIndent)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 2 || gotB != 2 {
		t.Fatalf("Python indentation edit must miss cache: dcverify=%d prgate-bundle=%d, want 2, 2", gotV, gotB)
	}

	// 3. YAML indentation edit -> MUST MISS (Stage 2=3, Stage 3=3).
	runPR("ed-3-yaml-indent", "synchronize", base1, headYamlIndent)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 3 || gotB != 3 {
		t.Fatalf("YAML indentation edit must miss cache: dcverify=%d prgate-bundle=%d, want 3, 3", gotV, gotB)
	}

	// 4. Clean rebase onto independent subsystem (services/billing/billing.py) -> MUST HIT (counts stay 3, 3).
	runPR("ed-4-independent-hit", "synchronize", baseIndependent, headIndependent)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 3 || gotB != 3 {
		t.Fatalf("independent subsystem rebase should hit cache: dcverify=%d prgate-bundle=%d, want 3, 3", gotV, gotB)
	}

	// 5. Rebase onto transitive caller edit (caller.py) -> MUST MISS (counts become 4, 4).
	runPR("ed-5-transitive-caller", "synchronize", baseTransitiveCaller, headTransitiveCaller)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 4 || gotB != 4 {
		t.Fatalf("transitive caller.py base edit must miss cache: dcverify=%d prgate-bundle=%d, want 4, 4", gotV, gotB)
	}

	// 6. Rebase onto go.mod edit -> MUST MISS (counts become 5, 5).
	runPR("ed-6-gomod", "synchronize", baseGoMod, headGoMod)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 5 || gotB != 5 {
		t.Fatalf("go.mod base edit must miss cache: dcverify=%d prgate-bundle=%d, want 5, 5", gotV, gotB)
	}

	// 7. Rebase onto .devcouncil.yaml edit -> MUST MISS (counts become 6, 6).
	runPR("ed-7-policy", "synchronize", basePolicy, headPolicy)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 6 || gotB != 6 {
		t.Fatalf(".devcouncil.yaml base edit must miss cache: dcverify=%d prgate-bundle=%d, want 6, 6", gotV, gotB)
	}

	// 8. Rebase onto path rejected by gitrev.CheckRepoPath -> MUST MISS (counts become 7, 7).
	runPR("ed-8-badpath", "synchronize", baseBadPath, headBadPath)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 7 || gotB != 7 {
		t.Fatalf("CheckRepoPath-rejected base path must miss cache: dcverify=%d prgate-bundle=%d, want 7, 7", gotV, gotB)
	}
}

func TestRebaseGraphCheckTimeoutFallsBackCleanly(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	_ = fx.commitFile("src/a.rs", "pub fn alpha() -> i32 { 1 }\n", "base a")
	_ = fx.commitFile("src/b.rs", "pub fn beta() -> i32 { 1 }\n", "base b")
	base1 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	runGit(t, fx.workDir, "checkout", "-b", "pr-timeout", base1)
	head1 := fx.commitFile("src/a.rs", "pub fn alpha() -> i32 { 2 }\n", "pr a")

	runGit(t, fx.workDir, "checkout", "main")
	base2 := fx.commitFile("src/b.rs", "pub fn beta() -> i32 { 99 }\n", "base b2")
	runGit(t, fx.workDir, "checkout", "-b", "pr-timeout-rebased", base2)
	runGit(t, fx.workDir, "cherry-pick", head1)
	head2 := runGit(t, fx.workDir, "rev-parse", "HEAD")
	fx.pushAll()

	realDevMap := testsupport.Devmap(t)
	// Wrapper sleeps only on `blast` subcommand so rebase graph check times out
	// while normal `build` / `prgate-bundle` runs cleanly within CLIRunner.Timeout.
	slowBlastWrapper := filepath.Join(t.TempDir(), "devmap-slow-blast")
	script := fmt.Sprintf(`#!/bin/sh
set -eu
for arg in "$@"; do
  if [ "$arg" = "blast" ]; then
    sleep 3
    break
  fi
done
exec %q "$@"
`, realDevMap)
	if err := os.WriteFile(slowBlastWrapper, []byte(script), 0o755); err != nil {
		t.Fatalf("write slow blast wrapper: %v", err)
	}

	dcverifyCountFile := filepath.Join(t.TempDir(), "dcverify.count")
	readDCVerifyCount := func() int {
		b, err := os.ReadFile(dcverifyCountFile)
		if err != nil {
			return 0
		}
		return len(strings.Fields(string(b)))
	}

	snapCache, err := NewSnapshotCache(t.TempDir(), 256<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	cliRunner := &CLIRunner{
		DevMapBin:               slowBlastWrapper,
		DCVerifyBin:             writeFakeDCVerify(t, dcverifyCountFile),
		BuildIndex:              true,
		Timeout:                 time.Minute,
		RebaseGraphCheckTimeout: 500 * time.Millisecond,
		SnapshotCache:           snapCache,
	}
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, base2, 5050, "acme", "timeout-demo")

	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        cliRunner,
		ToolVersion:   "timeout-v1",
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	repo := RepositoryBody{
		ID:         505,
		Name:       "timeout-demo",
		FullName:   "acme/timeout-demo",
		Visibility: "public",
		CloneURL:   fx.cloneURL,
		Owner:      AccountOwner{ID: 100, Login: "acme"},
	}

	// 1. Initial run populates cache.
	sendSignedWebhook(t, srv.Handler(), "pull_request", "to-1", PullRequestEvent{
		Action:       "opened",
		Number:       1,
		PullRequest:  PullRequestBody{Number: 1, Base: GitCommitRef{SHA: base1, Ref: "main"}, Head: GitCommitRef{SHA: head1, Ref: "pr-timeout"}},
		Repository:   repo,
		Installation: InstallationRef{ID: 5050},
	})
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle 1: %v", err)
	}
	if got := readDCVerifyCount(); got != 1 {
		t.Fatalf("after init: dcverify=%d, want 1", got)
	}

	// 2. Rebase onto base2: slow `devmap blast` exceeds RebaseGraphCheckTimeout,
	//    fails closed without exhausting CLIRunner.Timeout, and runs Stage 2+3 cleanly.
	sendSignedWebhook(t, srv.Handler(), "pull_request", "to-2", PullRequestEvent{
		Action:       "synchronize",
		Number:       1,
		PullRequest:  PullRequestBody{Number: 1, Base: GitCommitRef{SHA: base2, Ref: "main"}, Head: GitCommitRef{SHA: head2, Ref: "pr-timeout"}},
		Repository:   repo,
		Installation: InstallationRef{ID: 5050},
	})
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle 2: %v", err)
	}
	if got := readDCVerifyCount(); got != 2 {
		t.Fatalf("slow devmap blast must fail closed and run fresh verification: dcverify=%d, want 2", got)
	}
}

// A pull request moved to a branch at the same base commit reuses the verdict,
// but the report must name the branch it targets now.
func TestVerdictCacheNamesTheBranchAfterARetarget(t *testing.T) {
	gh := &fakeGitHub{}
	suite := sampleCleanSuite(testBaseSHA, testHeadSHA, "main", "aaaa111122223333444455556666777788889999", []string{"src/app.py"})
	runner := &trackingSuiteRunner{suiteResult: suite, dedupResult: suite.Dedup}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: runner, ToolVersion: "v1"})
	defer srv.Shutdown(context.Background())

	event := PullRequestEvent{
		Action: "opened",
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			Base:   GitCommitRef{SHA: testBaseSHA, Ref: "main"},
			Head:   GitCommitRef{SHA: testHeadSHA, Ref: "feat-1"},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 555},
	}
	for i, branch := range []string{"main", "release"} {
		event.PullRequest.Base.Ref = branch
		if i > 0 {
			event.Action = "reopened"
		}
		rec := sendSignedWebhook(t, srv.Handler(), "pull_request", fmt.Sprintf("delivery-retarget-%d", i), event)
		if rec.Code != http.StatusAccepted {
			t.Fatalf("delivery %d: status %d", i, rec.Code)
		}
		waitIdle(t, srv)
	}
	if sc, dc := runner.counts(); sc != 1 || dc != 0 {
		t.Fatalf("got %d suite and %d dedup runs, want the second delivery to reuse the first", sc, dc)
	}
	var named []string
	gh.mu.Lock()
	defer gh.mu.Unlock()
	for _, run := range gh.createCalls {
		if _, rest, ok := strings.Cut(run.Output.Summary, "**Base branch:** `"); ok {
			branch, _, _ := strings.Cut(rest, "`")
			named = append(named, branch)
		}
	}
	if want := []string{"main", "release"}; !slices.Equal(named, want) {
		t.Fatalf("dedup checks named base branches %q, want %q", named, want)
	}
}
