package prgateapp

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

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
	p1 := VerdictPatchKey{InstallationID: 100, Owner: "acme", Repo: "app", BaseRef: "main", DiffDigest: "digest-1", ToolVersion: "v1"}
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
