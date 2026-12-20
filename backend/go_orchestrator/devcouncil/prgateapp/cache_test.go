package prgateapp

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// writeWarmCacheCountingDevMapWrapper wraps the real devmap binary and logs
// every top-level subcommand invocation (e.g. "build", "seed", "prgate-bundle",
// "merge-queue-plan") to logFile so tests can assert exact invocation counts.
// When bundleOutFile is non-empty and the subcommand is "prgate-bundle", its
// stdout JSON is also captured to bundleOutFile.
func writeWarmCacheCountingDevMapWrapper(t *testing.T, realDevMap, logFile, bundleOutFile string) string {
	t.Helper()
	dir := t.TempDir()
	wrapper := filepath.Join(dir, "devmap")
	script := fmt.Sprintf(`#!/bin/sh
set -eu
sub=""
for arg in "$@"; do
  case "$arg" in
    --json|--version) ;;
    -*) ;;
    *) sub="$arg"; break ;;
  esac
done
if [ -n "$sub" ]; then
  printf '%%s\n' "$sub" >> %q
fi
if [ "$sub" = "prgate-bundle" ] && [ -n %q ]; then
  out="$(%q "$@")"
  printf '%%s' "$out" > %q
  printf '%%s' "$out"
  exit 0
fi
exec %q "$@"
`, logFile, bundleOutFile, realDevMap, bundleOutFile, realDevMap)
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatalf("write counting devmap wrapper: %v", err)
	}
	return wrapper
}

func countLinesMatching(t *testing.T, path, want string) int {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return 0
		}
		t.Fatalf("read %s: %v", path, err)
	}
	count := 0
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if strings.TrimSpace(line) == want {
			count++
		}
	}
	return count
}

func TestWarmMirrorStackedSeedingStage4ReuseAndBreakingCachePersistence(t *testing.T) {
	realDevMap := testsupport.Devmap(t)
	fx, baseSHA, headSHA, sibConflictSHA, sibDisjointSHA := setupShiftedOffsetMergeQueueFixture(t)

	cacheRoot := t.TempDir()
	t.Cleanup(func() { removeAllWritable(cacheRoot) })
	cacheMgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:        cacheRoot,
		MaxMirrors:       4,
		MaxBaseSnapshots: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}

	devmapLog := filepath.Join(t.TempDir(), "devmap-calls.log")
	bundleOut := filepath.Join(t.TempDir(), "bundle.json")
	devmapWrapper := writeWarmCacheCountingDevMapWrapper(t, realDevMap, devmapLog, bundleOut)

	runner := &CLIRunner{
		DevMapBin:  devmapWrapper,
		BuildIndex: true,
		Timeout:    2 * time.Minute,
		Cache:      cacheMgr,
	}

	req := RunRequest{
		InstallationID: 1001,
		Owner:          "acme",
		Repo:           "demo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
		PullNumber:     10,
		EventType:      "pull_request",
		Siblings: []SiblingPR{
			{Number: 11, BaseSHA: baseSHA, HeadSHA: sibConflictSHA},
			{Number: 12, BaseSHA: baseSHA, HeadSHA: sibDisjointSHA},
		},
		InspectedSiblings: 2,
	}

	// Run 1: cold mirror + builds warm BaseSHA snapshot once + stacked seed +
	// Stage 3 queries stacked store (--build-index=false) + Stage 4 reuses warm
	// BaseSHA store directly without a second `devmap build`.
	res1, err := runner.RunSuite(context.Background(), req)
	if err != nil {
		t.Fatalf("RunSuite #1 failed: %v", err)
	}
	if res1.PRGateErr != nil {
		t.Fatalf("RunSuite #1 PRGateErr: %v", res1.PRGateErr)
	}
	if res1.Dedup.MergeQueuePlan == nil || !res1.Dedup.MergeQueuePlan.Verified || res1.Dedup.MergeQueuePlan.Status != "conflicts" {
		t.Fatalf("RunSuite #1 Stage 4 MergeQueuePlan not verified: %+v", res1.Dedup.MergeQueuePlan)
	}

	if builds := countLinesMatching(t, devmapLog, "build"); builds != 1 {
		t.Fatalf("expected exactly 1 devmap build (warm BaseSHA snapshot only), got %d", builds)
	}
	if seeds := countLinesMatching(t, devmapLog, "seed"); seeds != 1 {
		t.Fatalf("expected 1 devmap seed invocation on run #1, got %d", seeds)
	}
	if bundles := countLinesMatching(t, devmapLog, "prgate-bundle"); bundles != 1 {
		t.Fatalf("expected 1 prgate-bundle invocation on run #1, got %d", bundles)
	}

	// Run 2 (same repo, fresh ephemeral worktree, no verdict cache attached to runner):
	// must NOT invoke `devmap build` at all (warm BaseSHA snapshot reused for both
	// stacked seeding and Stage 4), AND `prgate-bundle` must record a breaking
	// range cache hit from the persistent per-mirror breaking-cache.sqlite.
	res2, err := runner.RunSuite(context.Background(), req)
	if err != nil {
		t.Fatalf("RunSuite #2 failed: %v", err)
	}
	if res2.PRGateErr != nil {
		t.Fatalf("RunSuite #2 PRGateErr: %v", res2.PRGateErr)
	}
	if res2.Dedup.MergeQueuePlan == nil || !res2.Dedup.MergeQueuePlan.Verified || res2.Dedup.MergeQueuePlan.Status != "conflicts" {
		t.Fatalf("RunSuite #2 Stage 4 MergeQueuePlan not verified: %+v", res2.Dedup.MergeQueuePlan)
	}
	if builds := countLinesMatching(t, devmapLog, "build"); builds != 1 {
		t.Fatalf("expected total devmap builds to remain 1 across run #2 (warm BaseSHA reused), got %d", builds)
	}

	bundleRaw, err := os.ReadFile(bundleOut)
	if err != nil {
		t.Fatalf("read bundle.json: %v", err)
	}
	var bundle struct {
		BreakingCheckError *string `json:"breaking_check_error"`
		DiffCheckError     *string `json:"diff_check_error"`
		BreakingCheck      struct {
			Verdict    string `json:"verdict"`
			CacheStats struct {
				RangeCacheHit bool `json:"range_cache_hit"`
				FileCacheHits int  `json:"file_cache_hits"`
			} `json:"cache_stats"`
		} `json:"breaking_check"`
	}
	if err := json.Unmarshal(bundleRaw, &bundle); err != nil {
		t.Fatalf("decode bundle.json: %v (raw=%s)", err, string(bundleRaw))
	}
	if bundle.BreakingCheckError != nil {
		t.Fatalf("unexpected breaking_check_error: %s", *bundle.BreakingCheckError)
	}
	if bundle.DiffCheckError != nil {
		t.Fatalf("unexpected diff_check_error: %s", *bundle.DiffCheckError)
	}
	if bundle.BreakingCheck.Verdict == "" {
		t.Fatalf("expected non-empty breaking_check.verdict")
	}
	if !bundle.BreakingCheck.CacheStats.RangeCacheHit && bundle.BreakingCheck.CacheStats.FileCacheHits == 0 {
		t.Fatalf("expected non-zero breaking cache hit on consecutive run, got %+v", bundle.BreakingCheck.CacheStats)
	}
}

func TestWarmBaseCorruptionRecoveryFallsBackClosed(t *testing.T) {
	realDevMap := testsupport.Devmap(t)
	fx, baseSHA, headSHA, _, _ := setupShiftedOffsetMergeQueueFixture(t)

	cacheRoot := t.TempDir()
	t.Cleanup(func() { removeAllWritable(cacheRoot) })
	cacheMgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:        cacheRoot,
		MaxMirrors:       4,
		MaxBaseSnapshots: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}

	devmapLog := filepath.Join(t.TempDir(), "devmap-calls.log")
	devmapWrapper := writeWarmCacheCountingDevMapWrapper(t, realDevMap, devmapLog, "")

	runner := &CLIRunner{
		DevMapBin:   devmapWrapper,
		DCVerifyBin: writeFakeDCVerify(t, ""),
		BuildIndex:  true,
		Timeout:     2 * time.Minute,
		Cache:       cacheMgr,
	}
	req := RunRequest{
		InstallationID: 2002,
		Owner:          "acme",
		Repo:           "corrupt-demo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
		PullNumber:     20,
		EventType:      "pull_request",
	}

	// Run 1: populates warm BaseSHA snapshot (1 build) and seeds stacked store (1 seed).
	if _, err := runner.RunSuite(context.Background(), req); err != nil {
		t.Fatalf("RunSuite #1: %v", err)
	}
	if builds := countLinesMatching(t, devmapLog, "build"); builds != 1 {
		t.Fatalf("expected 1 devmap build on run #1, got %d", builds)
	}
	if seeds := countLinesMatching(t, devmapLog, "seed"); seeds != 1 {
		t.Fatalf("expected 1 devmap seed on run #1, got %d", seeds)
	}

	// Corrupt every cached devmap.sqlite under cacheRoot.
	corrupted := 0
	err = filepath.Walk(cacheRoot, func(path string, info os.FileInfo, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if !info.IsDir() && info.Name() == "devmap.sqlite" {
			if err := os.WriteFile(path, []byte("corrupted-sqlite-header-bytes"), 0o600); err != nil {
				return err
			}
			corrupted++
		}
		return nil
	})
	if err != nil {
		t.Fatalf("walk cacheRoot: %v", err)
	}
	if corrupted == 0 {
		t.Fatalf("expected at least one cached base devmap.sqlite to corrupt")
	}

	// Run 2: must detect corrupt base snapshot, discard it, and fall back to a
	// clean standalone build without failing the job.
	res2, err := runner.RunSuite(context.Background(), req)
	if err != nil {
		t.Fatalf("RunSuite #2 after corruption: %v", err)
	}
	if res2.PRGateErr != nil || res2.PRGate.Outcome == prgate.OutcomeError {
		t.Fatalf("expected clean fallback after base corruption, got outcome=%q err=%v", res2.PRGate.Outcome, res2.PRGateErr)
	}
	if builds := countLinesMatching(t, devmapLog, "build"); builds != 2 {
		t.Fatalf("expected run #2 to fall back to standalone build (total builds=2), got %d", builds)
	}
	if cacheMgr.BaseSnapshotCount() != 0 {
		t.Fatalf("expected corrupt base snapshot to be discarded from tracker, got count=%d", cacheMgr.BaseSnapshotCount())
	}
}

func TestVerdictCacheCleanRebasePatchIDReuseAndOverlapInvalidation(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	base1 := fx.commitFile("src/feature.rs", "pub fn calc() -> i32 {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 5;\n    a + b + c + d + e\n}\n", "base1")
	_ = fx.commitFile("docs/readme.md", "hello\n", "base1 docs")
	base1 = runGit(t, fx.workDir, "rev-parse", "HEAD")

	// PR branch modifies src/feature.rs near the bottom.
	runGit(t, fx.workDir, "checkout", "-b", "pr-v1", base1)
	head1 := fx.commitFile("src/feature.rs", "pub fn calc() -> i32 {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 50;\n    a + b + c + d + e\n}\n", "pr change e=50")

	// Advance main to base2 touching ONLY an unrelated file (docs/readme.md).
	runGit(t, fx.workDir, "checkout", "main")
	base2 := fx.commitFile("docs/readme.md", "hello updated\n", "base2 unrelated docs")

	// Clean rebase of PR onto base2 (identical git patch-id --stable).
	runGit(t, fx.workDir, "checkout", "-b", "pr-v2", base2)
	runGit(t, fx.workDir, "cherry-pick", head1)
	head2 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Advance main to base3 touching the OVERLAPPING file src/feature.rs (top line).
	runGit(t, fx.workDir, "checkout", "main")
	base3 := fx.commitFile("src/feature.rs", "pub fn calc() -> i32 {\n    let a = 100;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 5;\n    a + b + c + d + e\n}\n", "base3 overlapping feature.rs")

	// Rebase PR onto base3 (clean cherry-pick, identical patch-id, but overlapping base file changed!).
	runGit(t, fx.workDir, "checkout", "-b", "pr-v3", base3)
	runGit(t, fx.workDir, "cherry-pick", head1)
	head3 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	fx.pushAll()

	realDevMap := testsupport.Devmap(t)
	cacheRoot := t.TempDir()
	t.Cleanup(func() { removeAllWritable(cacheRoot) })
	cacheMgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot: cacheRoot,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	verdicts := NewVerdictCache(30*time.Minute, 128)
	devmapLog := filepath.Join(t.TempDir(), "devmap-calls.log")
	devmapWrapper := writeWarmCacheCountingDevMapWrapper(t, realDevMap, devmapLog, "")

	runner := &CLIRunner{
		DevMapBin:   devmapWrapper,
		DCVerifyBin: writeFakeDCVerify(t, ""),
		BuildIndex:  true,
		Timeout:     2 * time.Minute,
		Cache:       cacheMgr,
	}

	const toolVer = "v1.0.0-schema6"

	// Run 1: (base1, head1) -> cache miss, runs Stage 3 (prgate-bundle count = 1).
	res1, err := runner.RunSuite(context.Background(), RunRequest{
		InstallationID: 3003,
		Owner:          "acme",
		Repo:           "rebase-demo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        base1,
		HeadSHA:        head1,
		PullNumber:     30,
		EventType:      "pull_request",
		VerdictCache:   verdicts,
		ToolVersion:    toolVer,
	})
	if err != nil || res1.PRGateErr != nil {
		t.Fatalf("RunSuite #1 failed: err=%v prgateErr=%v", err, res1.PRGateErr)
	}
	if res1.Dedup.TargetPatchID == "" {
		t.Fatalf("expected non-empty TargetPatchID")
	}
	if calls := countLinesMatching(t, devmapLog, "prgate-bundle"); calls != 1 {
		t.Fatalf("expected 1 Stage 3 prgate-bundle invocation after run #1, got %d", calls)
	}
	// Populate the verdict cache just as Server.processJob does after RunSuite.
	verdicts.Put(
		VerdictCommitKey{
			InstallationID: 3003,
			Owner:          "acme",
			Repo:           "rebase-demo",
			BaseSHA:        base1,
			HeadSHA:        head1,
			ToolVersion:    toolVer,
		},
		VerdictPatchKey{
			InstallationID: 3003,
			Owner:          "acme",
			Repo:           "rebase-demo",
			BaseRef:        "main",
			TargetPatchID:  res1.Dedup.TargetPatchID,
			ToolVersion:    toolVer,
		},
		CachedVerdict{
			PRGate:       res1.PRGate,
			Verify:       res1.Verify,
			Dedup:        res1.Dedup,
			DedupValid:   true,
			BaseSHA:      base1,
			HeadSHA:      head1,
			ChangedFiles: []string{"src/feature.rs"},
		},
	)

	// Run 2: clean rebase (base2, head2) where base1..base2 only touched docs/readme.md
	// -> patch-ID cache HIT, Stage 3 NOT invoked (count stays 1).
	res2, err := runner.RunSuite(context.Background(), RunRequest{
		InstallationID: 3003,
		Owner:          "acme",
		Repo:           "rebase-demo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        base2,
		HeadSHA:        head2,
		PullNumber:     30,
		EventType:      "pull_request",
		VerdictCache:   verdicts,
		ToolVersion:    toolVer,
	})
	if err != nil || res2.PRGateErr != nil {
		t.Fatalf("RunSuite #2 failed: err=%v prgateErr=%v", err, res2.PRGateErr)
	}
	if res2.Dedup.TargetPatchID != res1.Dedup.TargetPatchID {
		t.Fatalf("expected identical patch-id on clean rebase: %q vs %q", res2.Dedup.TargetPatchID, res1.Dedup.TargetPatchID)
	}
	if calls := countLinesMatching(t, devmapLog, "prgate-bundle"); calls != 1 {
		t.Fatalf("expected clean-rebase patch-ID cache hit to skip Stage 3, got %d invocations", calls)
	}

	// Run 3: rebase onto base3 where base2..base3 modified src/feature.rs (overlapping!)
	// -> must MISS patch-ID cache and re-run Stage 3 (count becomes 2).
	res3, err := runner.RunSuite(context.Background(), RunRequest{
		InstallationID: 3003,
		Owner:          "acme",
		Repo:           "rebase-demo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        base3,
		HeadSHA:        head3,
		PullNumber:     30,
		EventType:      "pull_request",
		VerdictCache:   verdicts,
		ToolVersion:    toolVer,
	})
	if err != nil || res3.PRGateErr != nil {
		t.Fatalf("RunSuite #3 failed: err=%v prgateErr=%v", err, res3.PRGateErr)
	}
	if calls := countLinesMatching(t, devmapLog, "prgate-bundle"); calls != 2 {
		t.Fatalf("expected overlapping base change to invalidate patch-ID reuse (want 2 Stage 3 invocations), got %d", calls)
	}
}

type mockVerdictSuiteRunner struct {
	suiteCalls atomic.Int64
	dedupCalls atomic.Int64
}

func (m *mockVerdictSuiteRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	res, err := m.RunSuite(ctx, req)
	return res.PRGate, err
}

func (m *mockVerdictSuiteRunner) RunSuite(ctx context.Context, req RunRequest) (SuiteResult, error) {
	m.suiteCalls.Add(1)
	return SuiteResult{
		PRGate: prgate.Report{
			Schema:  "devcouncil.pr_gate/v1",
			Outcome: prgate.OutcomeSuccess,
			BaseSHA: req.BaseSHA,
			HeadSHA: req.HeadSHA,
		},
		Verify: VerifyReport{
			BaseSHA: req.BaseSHA,
			HeadSHA: req.HeadSHA,
			Verdict: VerifyVerdictPassed,
			Passed:  true,
		},
		Dedup: DedupReport{
			BaseRef:       req.BaseRef,
			BaseSHA:       req.BaseSHA,
			HeadSHA:       req.HeadSHA,
			TargetPatchID: "patch-123",
		},
	}, nil
}

func (m *mockVerdictSuiteRunner) RunDedupOnly(ctx context.Context, req RunRequest) (DedupReport, error) {
	m.dedupCalls.Add(1)
	return DedupReport{
		BaseRef:           req.BaseRef,
		BaseSHA:           req.BaseSHA,
		HeadSHA:           req.HeadSHA,
		TargetPatchID:     "patch-123",
		InspectedSiblings: len(req.Siblings),
	}, nil
}

func TestServerExactSHAVerdictCacheHitReopenedAndMergeGroup(t *testing.T) {
	const secret = "test-webhook-secret"
	gh := &fakeGitHub{tokenToReturn: "ghs_test"}
	runner := &mockVerdictSuiteRunner{}
	verdicts := NewVerdictCache(30*time.Minute, 64)

	srv := NewServer(ServerConfig{
		WebhookSecret: secret,
		GitHub:        gh,
		Runner:        runner,
		Verdicts:      verdicts,
		ToolVersion:   "v1-schema6",
		WorkerCount:   1,
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)

	postWebhook := func(event, delivery string, payload map[string]any) {
		t.Helper()
		raw, err := json.Marshal(payload)
		if err != nil {
			t.Fatalf("marshal payload: %v", err)
		}
		req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(raw))
		req.Header.Set("X-GitHub-Event", event)
		req.Header.Set("X-GitHub-Delivery", delivery)
		mac := hmac.New(sha256.New, []byte(secret))
		_, _ = mac.Write(raw)
		req.Header.Set("X-Hub-Signature-256", "sha256="+hex.EncodeToString(mac.Sum(nil)))
		rr := httptest.NewRecorder()
		srv.Handler().ServeHTTP(rr, req)
		if rr.Code != http.StatusAccepted {
			t.Fatalf("webhook %s/%s: got status %d body=%s", event, delivery, rr.Code, rr.Body.String())
		}
		waitCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := srv.WaitIdle(waitCtx); err != nil {
			t.Fatalf("WaitIdle: %v", err)
		}
	}

	// 1. pull_request opened -> cache miss, RunSuite called once.
	postWebhook("pull_request", "del-1", map[string]any{
		"action":       "opened",
		"number":       7,
		"installation": map[string]any{"id": 42},
		"repository": map[string]any{
			"id": 1, "name": "demo", "full_name": "acme/demo",
			"visibility": "public", "clone_url": "https://github.com/acme/demo.git",
			"owner": map[string]any{"id": 1, "login": "acme"},
		},
		"pull_request": map[string]any{
			"number": 7,
			"base":   map[string]any{"ref": "main", "sha": baseSHA},
			"head":   map[string]any{"ref": "feat", "sha": headSHA},
		},
	})
	if runner.suiteCalls.Load() != 1 {
		t.Fatalf("expected 1 RunSuite call after opened, got %d", runner.suiteCalls.Load())
	}

	// 2. pull_request reopened (same SHA, no siblings) -> exact-SHA cache HIT,
	// neither RunSuite nor RunDedupOnly called.
	postWebhook("pull_request", "del-2", map[string]any{
		"action":       "reopened",
		"number":       7,
		"installation": map[string]any{"id": 42},
		"repository": map[string]any{
			"id": 1, "name": "demo", "full_name": "acme/demo",
			"visibility": "public", "clone_url": "https://github.com/acme/demo.git",
			"owner": map[string]any{"id": 1, "login": "acme"},
		},
		"pull_request": map[string]any{
			"number": 7,
			"base":   map[string]any{"ref": "main", "sha": baseSHA},
			"head":   map[string]any{"ref": "feat", "sha": headSHA},
		},
	})
	if runner.suiteCalls.Load() != 1 {
		t.Fatalf("expected exact-SHA cache hit on reopened (suiteCalls=1), got %d", runner.suiteCalls.Load())
	}
	if runner.dedupCalls.Load() != 0 {
		t.Fatalf("expected 0 RunDedupOnly calls when no siblings exist, got %d", runner.dedupCalls.Load())
	}

	// 3. merge_group checks_requested (same SHA, with an open sibling PR) ->
	// exact-SHA cache HIT for pr-gate & verify, RunDedupOnly called once to
	// refresh sibling overlap.
	gh.mu.Lock()
	gh.openPRs = []OpenPullRequest{
		{
			Number: 99,
			Head:   GitCommitRef{SHA: strings.Repeat("c", 40)},
			Base:   GitCommitRef{SHA: baseSHA},
		},
	}
	gh.prFiles = map[int][]PullRequestFile{
		99: {{Filename: "a.go"}},
	}
	gh.mu.Unlock()

	postWebhook("merge_group", "del-3", map[string]any{
		"action":       "checks_requested",
		"installation": map[string]any{"id": 42},
		"repository": map[string]any{
			"id": 1, "name": "demo", "full_name": "acme/demo",
			"visibility": "public", "clone_url": "https://github.com/acme/demo.git",
			"owner": map[string]any{"id": 1, "login": "acme"},
		},
		"merge_group": map[string]any{
			"base_ref": "refs/heads/main",
			"base_sha": baseSHA,
			"head_sha": headSHA,
			"head_ref": "refs/heads/gh-readonly-queue/main/pr-7-abc",
		},
	})
	if runner.suiteCalls.Load() != 1 {
		t.Fatalf("expected exact-SHA cache hit on merge_group (suiteCalls=1), got %d", runner.suiteCalls.Load())
	}
	if runner.dedupCalls.Load() != 1 {
		t.Fatalf("expected RunDedupOnly to refresh sibling overlap on merge_group, got %d", runner.dedupCalls.Load())
	}

	// 4. Different tenant (installationID=99) with identical SHAs -> cache MISS.
	postWebhook("pull_request", "del-4", map[string]any{
		"action":       "opened",
		"number":       7,
		"installation": map[string]any{"id": 99},
		"repository": map[string]any{
			"id": 1, "name": "demo", "full_name": "acme/demo",
			"visibility": "public", "clone_url": "https://github.com/acme/demo.git",
			"owner": map[string]any{"id": 1, "login": "acme"},
		},
		"pull_request": map[string]any{
			"number": 7,
			"base":   map[string]any{"ref": "main", "sha": baseSHA},
			"head":   map[string]any{"ref": "feat", "sha": headSHA},
		},
	})
	if runner.suiteCalls.Load() != 2 {
		t.Fatalf("expected tenant isolation miss for installation 99 (suiteCalls=2), got %d", runner.suiteCalls.Load())
	}
}

func TestVerdictCacheBoundsTTLVersionSaltAndFailClosed(t *testing.T) {
	now := time.Date(2026, 12, 19, 12, 0, 0, 0, time.UTC)
	cache := NewVerdictCache(10*time.Minute, 2)
	cache.now = func() time.Time { return now }

	baseSHA := strings.Repeat("a", 40)
	putEntry := func(inst int64, head, patch, ver, outcome string, degraded int) {
		ck := VerdictCommitKey{
			InstallationID: inst,
			Owner:          "acme",
			Repo:           "demo",
			BaseSHA:        baseSHA,
			HeadSHA:        head,
			ToolVersion:    ver,
		}
		pk := VerdictPatchKey{
			InstallationID: inst,
			Owner:          "acme",
			Repo:           "demo",
			BaseRef:        "main",
			TargetPatchID:  patch,
			ToolVersion:    ver,
		}
		rep := prgate.Report{Outcome: outcome}
		rep.Summary.Degraded = degraded
		if isPRGateReportDegraded(rep) {
			return
		}
		cache.Put(ck, pk, CachedVerdict{
			PRGate:  rep,
			Verify:  VerifyReport{BaseSHA: baseSHA, HeadSHA: head, Passed: true},
			BaseSHA: baseSHA,
			HeadSHA: head,
		})
	}

	// Degraded / error outcomes must NEVER be cached.
	putEntry(1, strings.Repeat("1", 40), "p1", "v1", prgate.OutcomeError, 0)
	if cache.Len() != 0 {
		t.Fatalf("expected error outcome not to be cached, got len=%d", cache.Len())
	}
	putEntry(1, strings.Repeat("1", 40), "p1", "v1", prgate.OutcomeSuccess, 1)
	if cache.Len() != 0 {
		t.Fatalf("expected degraded outcome not to be cached, got len=%d", cache.Len())
	}

	// Store 2 valid entries, then a 3rd -> LRU evicts oldest (entry 2 after h1 is touched).
	h1 := strings.Repeat("1", 40)
	h2 := strings.Repeat("2", 40)
	h3 := strings.Repeat("3", 40)
	putEntry(1, h1, "p1", "v1", prgate.OutcomeSuccess, 0)
	putEntry(1, h2, "p2", "v1", prgate.OutcomeSuccess, 0)
	// Touch h1 so h2 becomes LRU.
	if _, ok := cache.GetByCommit(VerdictCommitKey{InstallationID: 1, Owner: "acme", Repo: "demo", BaseSHA: baseSHA, HeadSHA: h1, ToolVersion: "v1"}); !ok {
		t.Fatalf("expected h1 hit")
	}
	putEntry(1, h3, "p3", "v1", prgate.OutcomeSuccess, 0)
	if cache.Len() != 2 {
		t.Fatalf("expected bounded len=2, got %d", cache.Len())
	}
	if _, ok := cache.GetByCommit(VerdictCommitKey{InstallationID: 1, Owner: "acme", Repo: "demo", BaseSHA: baseSHA, HeadSHA: h2, ToolVersion: "v1"}); ok {
		t.Fatalf("expected h2 to be evicted by LRU")
	}
	// Version salt invalidation.
	if _, ok := cache.GetByCommit(VerdictCommitKey{InstallationID: 1, Owner: "acme", Repo: "demo", BaseSHA: baseSHA, HeadSHA: h1, ToolVersion: "v2"}); ok {
		t.Fatalf("expected version salt mismatch to miss")
	}
	// TTL expiration.
	now = now.Add(11 * time.Minute)
	if _, ok := cache.GetByCommit(VerdictCommitKey{InstallationID: 1, Owner: "acme", Repo: "demo", BaseSHA: baseSHA, HeadSHA: h1, ToolVersion: "v1"}); ok {
		t.Fatalf("expected expired entry to miss")
	}
	if _, ok := cache.GetByPatchID(VerdictPatchKey{InstallationID: 1, Owner: "acme", Repo: "demo", BaseRef: "main", TargetPatchID: "p3", ToolVersion: "v1"}); ok {
		t.Fatalf("expected expired patch-id entry to miss")
	}
}

func TestRepoCacheManagerTenantIsolationAndLRUEviction(t *testing.T) {
	now := time.Date(2026, 12, 19, 12, 0, 0, 0, time.UTC)
	mgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:        t.TempDir(),
		MaxMirrors:       2,
		MaxBaseSnapshots: 2,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	mgr.now = func() time.Time { return now }

	// Same owner/repo under different installation IDs must get distinct mirror dirs.
	l1, err := mgr.AcquireRepo(1, "acme", "demo")
	if err != nil {
		t.Fatalf("AcquireRepo 1: %v", err)
	}
	dir1 := l1.entry.mirrorDir
	l1.Release()

	now = now.Add(time.Minute)
	l2, err := mgr.AcquireRepo(2, "acme", "demo")
	if err != nil {
		t.Fatalf("AcquireRepo 2: %v", err)
	}
	dir2 := l2.entry.mirrorDir
	if dir1 == dir2 {
		t.Fatalf("expected distinct tenant mirror directories, both got %q", dir1)
	}
	l2.Release()

	// Acquiring a 3rd repo evicts the LRU unpinned repo (installation 1).
	now = now.Add(time.Minute)
	l3, err := mgr.AcquireRepo(3, "acme", "other")
	if err != nil {
		t.Fatalf("AcquireRepo 3: %v", err)
	}
	l3.Release()

	if mgr.MirrorCount() != 2 {
		t.Fatalf("expected bounded MirrorCount=2, got %d", mgr.MirrorCount())
	}
	if _, err := os.Stat(filepath.Dir(dir1)); !os.IsNotExist(err) {
		t.Fatalf("expected LRU evicted tenant dir %q to be removed from disk", filepath.Dir(dir1))
	}
}

func TestRepoCacheManagerStartupRecoveryByteBudgetAndWorktreePrune(t *testing.T) {
	// Set up a real source git repository with 3 commits so we can attach real
	// git worktrees under mirror.git and verify mirror.git/worktrees/ pruning.
	srcRepo := t.TempDir()
	runGit(t, srcRepo, "init", "-b", "main")
	runGit(t, srcRepo, "config", "user.name", "Test")
	runGit(t, srcRepo, "config", "user.email", "test@example.com")

	commit := func(name, content string) string {
		if err := os.WriteFile(filepath.Join(srcRepo, name), []byte(content), 0o644); err != nil {
			t.Fatalf("write %s: %v", name, err)
		}
		runGit(t, srcRepo, "add", ".")
		runGit(t, srcRepo, "commit", "-m", "commit "+name)
		return runGit(t, srcRepo, "rev-parse", "HEAD")
	}
	shaOldVer := commit("a.txt", "v1\n")
	shaOlder := commit("b.txt", "v2\n")
	shaNewer := commit("c.txt", "v3\n")

	cacheRoot := t.TempDir()
	t.Cleanup(func() { removeAllWritable(cacheRoot) })

	tenantKey := repoTenantKey(42, "acme", "gitpulse")
	repoDir := filepath.Join(cacheRoot, "repos", tenantKey)
	mirrorDir := filepath.Join(repoDir, "mirror.git")
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		t.Fatalf("mkdir repoDir: %v", err)
	}
	runGit(t, repoDir, "clone", "--bare", srcRepo, mirrorDir)

	oldVerHash := versionSaltHash("devmap 1.0.0")
	newVerHash := versionSaltHash("devmap 2.0.0")

	attachSnapshot := func(verHash, sha string, payloadBytes int, modTime time.Time) string {
		snapDir := filepath.Join(repoDir, "bases", verHash, sha)
		if err := os.MkdirAll(filepath.Dir(snapDir), 0o700); err != nil {
			t.Fatalf("mkdir verDir: %v", err)
		}
		runGit(t, mirrorDir, "worktree", "add", "--detach", "--force", snapDir, sha)
		blobPath := filepath.Join(snapDir, "devmap.sqlite")
		if err := os.WriteFile(blobPath, bytes.Repeat([]byte("x"), payloadBytes), 0o444); err != nil {
			t.Fatalf("write payload: %v", err)
		}
		if err := os.Chtimes(snapDir, modTime, modTime); err != nil {
			t.Fatalf("chtimes %s: %v", snapDir, err)
		}
		return snapDir
	}

	baseTime := time.Date(2026, 12, 19, 12, 0, 0, 0, time.UTC)
	oldVerSnap := attachSnapshot(oldVerHash, shaOldVer, 64<<10, baseTime)
	olderSnap := attachSnapshot(newVerHash, shaOlder, 64<<10, baseTime.Add(1*time.Minute))
	newerSnap := attachSnapshot(newVerHash, shaNewer, 64<<10, baseTime.Add(2*time.Minute))

	// Add malformed directories that startup recovery must clean up.
	malformedTenant := filepath.Join(cacheRoot, "repos", "not-a-valid-tenant-key")
	malformedBase := filepath.Join(repoDir, "bases", newVerHash, "not-a-sha40")
	for _, dir := range []string{malformedTenant, malformedBase} {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			t.Fatalf("mkdir malformed %s: %v", dir, err)
		}
	}

	// Verify 3 worktree registrations exist before restart.
	wtEntriesBefore, err := os.ReadDir(filepath.Join(mirrorDir, "worktrees"))
	if err != nil {
		t.Fatalf("readdir worktrees before restart: %v", err)
	}
	if len(wtEntriesBefore) != 3 {
		t.Fatalf("expected 3 registered worktrees before restart, got %d", len(wtEntriesBefore))
	}

	// Restart RepoCacheManager with ToolVersion="devmap 2.0.0" and MaxCacheBytes
	// sized to fit only 1 of the two 64 KiB snapshots (e.g. 90 KiB).
	const budgetBytes int64 = 90 << 10
	mgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:        cacheRoot,
		MaxMirrors:       4,
		MaxBaseSnapshots: 128,
		MaxCacheBytes:    budgetBytes,
		ToolVersion:      "devmap 2.0.0",
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager restart: %v", err)
	}

	// Stale version directory and malformed directories must be gone.
	for _, removed := range []string{oldVerSnap, filepath.Dir(oldVerSnap), malformedTenant, malformedBase} {
		if _, err := os.Stat(removed); !os.IsNotExist(err) {
			t.Fatalf("expected %q to be removed on startup recovery, stat err=%v", removed, err)
		}
	}

	// Byte budget LRU eviction must have removed olderSnap and kept newerSnap.
	if _, err := os.Stat(olderSnap); !os.IsNotExist(err) {
		t.Fatalf("expected older snapshot %q to be evicted by MaxCacheBytes, stat err=%v", olderSnap, err)
	}
	if _, err := os.Stat(newerSnap); err != nil {
		t.Fatalf("expected newer snapshot %q to survive startup recovery: %v", newerSnap, err)
	}
	if mgr.MirrorCount() != 1 {
		t.Fatalf("expected 1 recovered mirror, got %d", mgr.MirrorCount())
	}
	if mgr.BaseSnapshotCount() != 1 {
		t.Fatalf("expected 1 surviving snapshot after byte-budget eviction, got %d", mgr.BaseSnapshotCount())
	}
	if got := mgr.BaseSnapshotBytes(); got <= 0 || got > budgetBytes {
		t.Fatalf("expected BaseSnapshotBytes in (0, %d], got %d", budgetBytes, got)
	}

	// mirror.git/worktrees/ must have zero stale registrations (only newerSnap).
	wtEntriesAfter, err := os.ReadDir(filepath.Join(mirrorDir, "worktrees"))
	if err != nil {
		t.Fatalf("readdir worktrees after restart: %v", err)
	}
	if len(wtEntriesAfter) != 1 {
		t.Fatalf("expected exactly 1 live worktree registration after pruning, got %d", len(wtEntriesAfter))
	}

	// Restart again with a tiny budget (1 byte) so even newerSnap is evicted,
	// confirming zero stale registrations remain under mirror.git/worktrees/.
	mgr2, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:        cacheRoot,
		MaxMirrors:       4,
		MaxBaseSnapshots: 128,
		MaxCacheBytes:    1,
		ToolVersion:      "devmap 2.0.0",
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager tiny budget: %v", err)
	}
	if mgr2.BaseSnapshotCount() != 0 || mgr2.BaseSnapshotBytes() != 0 {
		t.Fatalf("expected 0 snapshots/bytes after tiny-budget eviction, got count=%d bytes=%d", mgr2.BaseSnapshotCount(), mgr2.BaseSnapshotBytes())
	}
	wtEntriesFinal, err := os.ReadDir(filepath.Join(mirrorDir, "worktrees"))
	if err != nil && !os.IsNotExist(err) {
		t.Fatalf("readdir worktrees after final eviction: %v", err)
	}
	if len(wtEntriesFinal) != 0 {
		t.Fatalf("expected 0 stale worktree registrations after full eviction, got %d", len(wtEntriesFinal))
	}
}
