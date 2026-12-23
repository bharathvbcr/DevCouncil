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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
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
		CacheRoot:  cacheRoot,
		MaxMirrors: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	snapCache, err := NewSnapshotCache(t.TempDir(), 256<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}

	devmapLog := filepath.Join(t.TempDir(), "devmap-calls.log")
	bundleOut := filepath.Join(t.TempDir(), "bundle.json")
	devmapWrapper := writeWarmCacheCountingDevMapWrapper(t, realDevMap, devmapLog, bundleOut)

	runner := &CLIRunner{
		DevMapBin:     devmapWrapper,
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
		Cache:         cacheMgr,
		SnapshotCache: snapCache,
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

	// Run 1: cold mirror + Stage 3 cold build + Stage 4 builds BaseSHA and
	// publishes it into SnapshotCache. No legacy bases/ dir is created under cacheRoot.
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

	if builds := countLinesMatching(t, devmapLog, "build"); builds != 2 {
		t.Fatalf("expected 2 devmap builds on cold run #1 (Stage 3 + Stage 4 BaseSHA publish), got %d", builds)
	}
	if snapCache.Len() != 1 {
		t.Fatalf("expected 1 BaseSHA snapshot published to SnapshotCache, got %d", snapCache.Len())
	}
	if bundles := countLinesMatching(t, devmapLog, "prgate-bundle"); bundles != 1 {
		t.Fatalf("expected 1 prgate-bundle invocation on run #1, got %d", bundles)
	}
	tenantDir := filepath.Join(cacheRoot, "repos", repoTenantKey(1001, "acme", "demo"))
	if _, statErr := os.Stat(filepath.Join(tenantDir, "bases")); !os.IsNotExist(statErr) {
		t.Fatalf("expected RepoCacheManager not to create legacy bases/ dir, statErr=%v", statErr)
	}

	// Run 2 (same repo, fresh ephemeral worktree, no verdict cache attached to runner):
	// Stage 3 restores BaseSHA from SnapshotCache and runs 1 incremental build,
	// Stage 4 reuses BaseSHA from SnapshotCache with 0 builds, AND `prgate-bundle`
	// records a breaking range cache hit from the persistent per-mirror breaking-cache.sqlite.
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
	if builds := countLinesMatching(t, devmapLog, "build"); builds != 3 {
		t.Fatalf("expected total devmap builds to be 3 across run #2 (Stage 3 incremental only; Stage 4 reused SnapshotCache), got %d", builds)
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
	fx, baseSHA, headSHA, sibConflictSHA, _ := setupShiftedOffsetMergeQueueFixture(t)

	cacheRoot := t.TempDir()
	t.Cleanup(func() { removeAllWritable(cacheRoot) })
	cacheMgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  cacheRoot,
		MaxMirrors: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	snapRoot := t.TempDir()
	snapCache, err := NewSnapshotCache(snapRoot, 256<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}

	devmapLog := filepath.Join(t.TempDir(), "devmap-calls.log")
	devmapWrapper := writeWarmCacheCountingDevMapWrapper(t, realDevMap, devmapLog, "")

	runner := &CLIRunner{
		DevMapBin:     devmapWrapper,
		DCVerifyBin:   writeFakeDCVerify(t, ""),
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
		Cache:         cacheMgr,
		SnapshotCache: snapCache,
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
		Siblings: []SiblingPR{
			{Number: 21, BaseSHA: baseSHA, HeadSHA: sibConflictSHA},
		},
		InspectedSiblings: 1,
	}

	// Run 1: populates SnapshotCache via Stage 4.
	if _, err := runner.RunSuite(context.Background(), req); err != nil {
		t.Fatalf("RunSuite #1: %v", err)
	}
	if snapCache.Len() != 1 {
		t.Fatalf("expected 1 cached base snapshot after run #1, got %d", snapCache.Len())
	}

	// Corrupt every cached devmap.sqlite under snapRoot.
	corrupted := 0
	err = filepath.Walk(snapRoot, func(path string, info os.FileInfo, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if !info.IsDir() && info.Name() == "devmap.sqlite" {
			_ = os.Chmod(path, 0o600)
			if err := os.WriteFile(path, []byte("corrupted-sqlite-header-bytes"), 0o444); err != nil {
				return err
			}
			corrupted++
		}
		return nil
	})
	if err != nil {
		t.Fatalf("walk snapRoot: %v", err)
	}
	if corrupted == 0 {
		t.Fatalf("expected at least one cached base devmap.sqlite to corrupt")
	}

	// Run 2: must detect corrupt snapshot in SnapshotCache, evict it, and fall
	// back to a clean standalone build without failing the job.
	res2, err := runner.RunSuite(context.Background(), req)
	if err != nil {
		t.Fatalf("RunSuite #2 after corruption: %v", err)
	}
	if res2.PRGateErr != nil || res2.PRGate.Outcome == prgate.OutcomeError {
		t.Fatalf("expected clean fallback after base corruption, got outcome=%q err=%v", res2.PRGate.Outcome, res2.PRGateErr)
	}
	if res2.Dedup.MergeQueuePlan == nil || !res2.Dedup.MergeQueuePlan.Verified {
		t.Fatalf("expected verified Stage 4 plan after corrupt snapshot recovery, got %+v", res2.Dedup.MergeQueuePlan)
	}
}

func TestVerdictCacheCleanRebasePatchIDReuseAndOverlapInvalidation(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	base1 := fx.commitFile("src/feature.rs", "pub fn calc() -> i32 {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 5;\n    a + b + c + d + e\n}\n", "base1")
	_ = fx.commitFile("src/unrelated.rs", "pub fn unrelated() -> i32 { 1 }\n", "base1 unrelated")
	base1 = runGit(t, fx.workDir, "rev-parse", "HEAD")

	// PR branch modifies src/feature.rs near the bottom.
	runGit(t, fx.workDir, "checkout", "-b", "pr-v1", base1)
	head1 := fx.commitFile("src/feature.rs", "pub fn calc() -> i32 {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 50;\n    a + b + c + d + e\n}\n", "pr change e=50")

	// Advance main to base2 touching ONLY a disjoint indexed file (src/unrelated.rs).
	runGit(t, fx.workDir, "checkout", "main")
	base2 := fx.commitFile("src/unrelated.rs", "pub fn unrelated() -> i32 { 42 }\n", "base2 unrelated")

	// Clean rebase of PR onto base2 (identical exact diff digest).
	runGit(t, fx.workDir, "checkout", "-b", "pr-v2", base2)
	runGit(t, fx.workDir, "cherry-pick", head1)
	head2 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Advance main to base3 touching the OVERLAPPING file src/feature.rs (top line).
	runGit(t, fx.workDir, "checkout", "main")
	base3 := fx.commitFile("src/feature.rs", "pub fn calc() -> i32 {\n    let a = 100;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 5;\n    a + b + c + d + e\n}\n", "base3 overlapping feature.rs")

	// Rebase PR onto base3 (clean cherry-pick, overlapping base file changed!).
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
	snapCache, err := NewSnapshotCache(t.TempDir(), 256<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	verdicts := NewVerdictCache(30*time.Minute, 128)
	devmapLog := filepath.Join(t.TempDir(), "devmap-calls.log")
	devmapWrapper := writeWarmCacheCountingDevMapWrapper(t, realDevMap, devmapLog, "")

	runner := &CLIRunner{
		DevMapBin:     devmapWrapper,
		DCVerifyBin:   writeFakeDCVerify(t, ""),
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
		Cache:         cacheMgr,
		SnapshotCache: snapCache,
	}
	publishBaseSnapshotForTest(t, runner, fx.workDir, base2, 3003, "acme", "rebase-demo")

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
	if res1.ExactDiffDigest == "" || !res1.BlastComplete {
		t.Fatalf("expected non-empty ExactDiffDigest and BlastComplete=true, got digest=%q blastComplete=%t", res1.ExactDiffDigest, res1.BlastComplete)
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
			InstallationID:  3003,
			Owner:           "acme",
			Repo:            "rebase-demo",
			BaseRef:         "main",
			ExactDiffDigest: res1.ExactDiffDigest,
			ToolVersion:     toolVer,
		},
		CachedVerdict{
			PRGate:         res1.PRGate,
			Verify:         res1.Verify,
			Dedup:          res1.Dedup,
			DedupValid:     true,
			BaseSHA:        base1,
			HeadSHA:        head1,
			ChangedFiles:   []string{"src/feature.rs"},
			BlastComplete:  res1.BlastComplete,
			ImpactedFiles:  res1.ImpactedFiles,
			TouchedSymbols: res1.TouchedSymbols,
		},
	)

	// Run 2: clean rebase (base2, head2) where base1..base2 only touched disjoint
	// indexed src/unrelated.rs and base2 snapshot is present in SnapshotCache
	// -> exact-diff cache HIT, Stage 3 NOT invoked (count stays 1).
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
	if res2.ExactDiffDigest != res1.ExactDiffDigest {
		t.Fatalf("expected identical exact diff digest on clean rebase: %q vs %q", res2.ExactDiffDigest, res1.ExactDiffDigest)
	}
	if calls := countLinesMatching(t, devmapLog, "prgate-bundle"); calls != 1 {
		t.Fatalf("expected clean-rebase exact-diff cache hit to skip Stage 3, got %d invocations", calls)
	}

	// Run 3: rebase onto base3 where base2..base3 modified src/feature.rs (overlapping!)
	// -> must MISS cache and re-run Stage 3 (count becomes 2).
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
		t.Fatalf("expected overlapping base change to invalidate cache reuse (want 2 Stage 3 invocations), got %d", calls)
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
			"head": map[string]any{
				"ref": "feat", "sha": headSHA,
				"repo": map[string]any{"id": 1, "full_name": "acme/demo"},
			},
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
			"head": map[string]any{
				"ref": "feat", "sha": headSHA,
				"repo": map[string]any{"id": 1, "full_name": "acme/demo"},
			},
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
			"head": map[string]any{
				"ref": "feat", "sha": headSHA,
				"repo": map[string]any{"id": 1, "full_name": "acme/demo"},
			},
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
			InstallationID:  inst,
			Owner:           "acme",
			Repo:            "demo",
			BaseRef:         "main",
			ExactDiffDigest: patch,
			ToolVersion:     ver,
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

	// A report produced by prgate.Evaluate with an otherwise clean Range and Blast
	// but a stage-level PreviewsErr must be classified as degraded and rejected
	// from VerdictCache insertion.
	cleanEvalInput := prgate.EvalInput{
		Mode:         "enforce",
		BaseSHA:      baseSHA,
		HeadSHA:      strings.Repeat("9", 40),
		MergeBaseSHA: baseSHA,
		Range: verify.RangeResult{
			Status:       "verified",
			Passed:       true,
			ChangedFiles: []string{"app.go"},
		},
		Blast: &devmap.Blast{
			Change:   baseSHA + ".." + strings.Repeat("9", 40),
			Complete: true,
			ChangedFiles: []devmap.BlastChangedFile{
				{Path: "app.go", Status: "modified"},
			},
			Seeds: []devmap.BlastSeed{
				{FilePath: "app.go", QualifiedName: "app.Hello", StartLine: 1, EndLine: 3},
			},
		},
	}
	cleanRep := prgate.Evaluate(cleanEvalInput)
	if isPRGateReportDegraded(cleanRep) {
		t.Fatalf("expected clean baseline report not to be degraded, got outcome=%q degraded=%+v blast=%+v", cleanRep.Outcome, cleanRep.Degraded, cleanRep.Blast)
	}
	previewErrInput := cleanEvalInput
	previewErrInput.PreviewsErr = fmt.Errorf("preview worker crashed")
	previewErrRep := prgate.Evaluate(previewErrInput)
	if !isPRGateReportDegraded(previewErrRep) {
		t.Fatalf("expected isPRGateReportDegraded=true for PreviewsErr report, got false (outcome=%q degraded=%+v)", previewErrRep.Outcome, previewErrRep.Degraded)
	}
	if !isPRGateReportDegraded(previewErrRep) {
		cache.Put(
			VerdictCommitKey{InstallationID: 1, Owner: "acme", Repo: "demo", BaseSHA: baseSHA, HeadSHA: strings.Repeat("9", 40), ToolVersion: "v1"},
			VerdictPatchKey{InstallationID: 1, Owner: "acme", Repo: "demo", BaseRef: "main", ExactDiffDigest: "p9", ToolVersion: "v1"},
			CachedVerdict{PRGate: previewErrRep, BaseSHA: baseSHA, HeadSHA: strings.Repeat("9", 40)},
		)
	}
	if cache.Len() != 0 {
		t.Fatalf("expected PreviewsErr report not to enter VerdictCache, got len=%d", cache.Len())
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
	if _, ok := cache.GetByPatchID(VerdictPatchKey{InstallationID: 1, Owner: "acme", Repo: "demo", BaseRef: "main", ExactDiffDigest: "p3", ToolVersion: "v1"}); ok {
		t.Fatalf("expected expired patch-id entry to miss")
	}
}

func TestRepoCacheManagerTenantIsolationAndLRUEviction(t *testing.T) {
	now := time.Date(2026, 12, 19, 12, 0, 0, 0, time.UTC)
	mgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  t.TempDir(),
		MaxMirrors: 2,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	mgr.SetNow(func() time.Time { return now })

	// Same owner/repo under different installation IDs must get distinct mirror dirs.
	l1, err := mgr.AcquireRepo(1, "acme", "demo")
	if err != nil {
		t.Fatalf("AcquireRepo 1: %v", err)
	}
	dir1 := l1.MirrorDir()
	l1.Release()

	now = now.Add(time.Minute)
	l2, err := mgr.AcquireRepo(2, "acme", "demo")
	if err != nil {
		t.Fatalf("AcquireRepo 2: %v", err)
	}
	dir2 := l2.MirrorDir()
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

func TestRestartRecoveryCleansLegacyBasesPrunesWorktreesAndBoundsSnapshotCache(t *testing.T) {
	cacheRoot := t.TempDir()
	t.Cleanup(func() { removeAllWritable(cacheRoot) })

	// 1. Seed a real bare mirror with a stale worktree entry AND a read-only
	// legacy bases/ directory, plus an orphaned tenant dir with only bases/.
	tenant1 := repoTenantKey(101, "acme", "repo-one")
	repo1Dir := filepath.Join(cacheRoot, "repos", tenant1)
	mirror1Dir := filepath.Join(repo1Dir, "mirror.git")
	if err := os.MkdirAll(mirror1Dir, 0o700); err != nil {
		t.Fatalf("mkdir mirror1: %v", err)
	}
	runGit(t, mirror1Dir, "init", "--bare", "--quiet")

	// Push one commit into mirror1Dir so we can attach a worktree and then
	// orphan it to simulate a crash/restart leaving stale worktree metadata.
	seedWork := t.TempDir()
	runGit(t, seedWork, "init", "-b", "main", "--quiet")
	runGit(t, seedWork, "config", "user.email", "test@example.com")
	runGit(t, seedWork, "config", "user.name", "Test")
	if err := os.WriteFile(filepath.Join(seedWork, "hello.txt"), []byte("hi\n"), 0o600); err != nil {
		t.Fatalf("write hello.txt: %v", err)
	}
	runGit(t, seedWork, "add", ".")
	runGit(t, seedWork, "commit", "-m", "init", "--quiet")
	runGit(t, seedWork, "push", mirror1Dir, "HEAD:refs/heads/main", "--quiet")
	headSHA := runGit(t, seedWork, "rev-parse", "HEAD")

	staleWT := filepath.Join(t.TempDir(), "stale-wt")
	runGit(t, mirror1Dir, "worktree", "add", "--detach", "--force", staleWT, headSHA)
	if err := os.RemoveAll(staleWT); err != nil {
		t.Fatalf("remove stale worktree dir: %v", err)
	}
	wtAdminEntries, err := os.ReadDir(filepath.Join(mirror1Dir, "worktrees"))
	if err != nil || len(wtAdminEntries) == 0 {
		t.Fatalf("expected stale worktree admin entry before restart, entries=%v err=%v", wtAdminEntries, err)
	}

	// Create a read-only legacy bases/<ver>/<sha>/devmap.sqlite under tenant1.
	legacyBasesDir := filepath.Join(repo1Dir, "bases", "deadbeef", headSHA)
	if err := os.MkdirAll(legacyBasesDir, 0o700); err != nil {
		t.Fatalf("mkdir legacy bases: %v", err)
	}
	legacyDB := filepath.Join(legacyBasesDir, "devmap.sqlite")
	if err := os.WriteFile(legacyDB, []byte("legacy-snapshot-bytes"), 0o444); err != nil {
		t.Fatalf("write legacy db: %v", err)
	}
	if err := os.Chmod(legacyBasesDir, 0o555); err != nil {
		t.Fatalf("chmod legacy bases dir: %v", err)
	}

	// Create a second mirror (older) and a third mirror (newest) to verify
	// startup hydration + MaxMirrors=2 LRU eviction.
	tenant2 := repoTenantKey(102, "acme", "repo-two")
	mirror2Dir := filepath.Join(cacheRoot, "repos", tenant2, "mirror.git")
	if err := os.MkdirAll(mirror2Dir, 0o700); err != nil {
		t.Fatalf("mkdir mirror2: %v", err)
	}
	runGit(t, mirror2Dir, "init", "--bare", "--quiet")

	tenant3 := repoTenantKey(103, "acme", "repo-three")
	mirror3Dir := filepath.Join(cacheRoot, "repos", tenant3, "mirror.git")
	if err := os.MkdirAll(mirror3Dir, 0o700); err != nil {
		t.Fatalf("mkdir mirror3: %v", err)
	}
	runGit(t, mirror3Dir, "init", "--bare", "--quiet")

	// Set deterministic mtimes so tenant2 is oldest and gets evicted when MaxMirrors=2.
	oldTime := time.Now().Add(-3 * time.Hour)
	midTime := time.Now().Add(-2 * time.Hour)
	newTime := time.Now().Add(-1 * time.Hour)
	_ = os.Chtimes(mirror2Dir, oldTime, oldTime)
	_ = os.Chtimes(mirror1Dir, midTime, midTime)
	_ = os.Chtimes(mirror3Dir, newTime, newTime)

	// Orphaned tenant directory with only legacy bases/ and no mirror.git.
	orphanDir := filepath.Join(cacheRoot, "repos", repoTenantKey(104, "acme", "orphan"))
	if err := os.MkdirAll(filepath.Join(orphanDir, "bases", "v1"), 0o700); err != nil {
		t.Fatalf("mkdir orphan bases: %v", err)
	}

	// 2. Restart RepoCacheManager over existing cacheRoot with MaxMirrors=2.
	restartedRepoCache, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  cacheRoot,
		MaxMirrors: 2,
	})
	if err != nil {
		t.Fatalf("restart NewRepoCacheManager: %v", err)
	}
	if restartedRepoCache.MirrorCount() != 2 {
		t.Fatalf("expected hydrated & bounded MirrorCount=2 after restart, got %d", restartedRepoCache.MirrorCount())
	}
	if _, statErr := os.Stat(filepath.Join(repo1Dir, "bases")); !os.IsNotExist(statErr) {
		t.Fatalf("expected legacy bases/ dir to be removed on restart, statErr=%v", statErr)
	}
	if _, statErr := os.Stat(orphanDir); !os.IsNotExist(statErr) {
		t.Fatalf("expected orphaned tenant dir without mirror.git to be removed on restart, statErr=%v", statErr)
	}
	if _, statErr := os.Stat(filepath.Join(cacheRoot, "repos", tenant2)); !os.IsNotExist(statErr) {
		t.Fatalf("expected oldest hydrated mirror (tenant2) to be evicted under MaxMirrors=2, statErr=%v", statErr)
	}
	// Verify `git worktree prune` cleaned stale worktree admin metadata in mirror1Dir.
	if entries, readErr := os.ReadDir(filepath.Join(mirror1Dir, "worktrees")); readErr == nil && len(entries) != 0 {
		t.Fatalf("expected stale worktrees to be pruned on startup, remaining=%d", len(entries))
	}

	// 3. Populate SnapshotCache with 3 snapshots, then restart with a tighter
	// --snapshot-cache-max-bytes cap that fits only 1 snapshot.
	snapRoot := t.TempDir()
	initialSnap, err := NewSnapshotCache(snapRoot, 10<<20)
	if err != nil {
		t.Fatalf("initial NewSnapshotCache: %v", err)
	}
	src1 := makeFakeSQLiteStoreDir(t, strings.Repeat("1", 8192), false)
	src2 := makeFakeSQLiteStoreDir(t, strings.Repeat("2", 8192), false)
	src3 := makeFakeSQLiteStoreDir(t, strings.Repeat("3", 8192), false)

	baseKey := SnapshotKey{
		InstallationID: 101,
		Owner:          "acme",
		Repo:           "repo-one",
		BaseSHA:        strings.Repeat("a", 40),
		DevMapVersion:  "0.1.0",
		SchemaVersion:  30,
	}
	k1 := baseKey
	k2 := baseKey
	k2.BaseSHA = strings.Repeat("b", 40)
	k3 := baseKey
	k3.BaseSHA = strings.Repeat("c", 40)

	if err := initialSnap.Put(k1, src1); err != nil {
		t.Fatalf("Put k1: %v", err)
	}
	oneEntryBytes := initialSnap.TotalBytes()
	if err := initialSnap.Put(k2, src2); err != nil {
		t.Fatalf("Put k2: %v", err)
	}
	if err := initialSnap.Put(k3, src3); err != nil {
		t.Fatalf("Put k3: %v", err)
	}
	if initialSnap.Len() != 3 {
		t.Fatalf("expected 3 snapshots before restart, got %d", initialSnap.Len())
	}

	// Restart SnapshotCache with maxBytes = oneEntryBytes + 512 (fits only 1 entry).
	tightBudget := oneEntryBytes + 512
	restartedSnap, err := NewSnapshotCache(snapRoot, tightBudget)
	if err != nil {
		t.Fatalf("restart NewSnapshotCache: %v", err)
	}
	if restartedSnap.TotalBytes() > tightBudget {
		t.Fatalf("restarted SnapshotCache TotalBytes=%d exceeds tightBudget=%d", restartedSnap.TotalBytes(), tightBudget)
	}
	if restartedSnap.Len() != 1 {
		t.Fatalf("expected restarted SnapshotCache to evict down to 1 entry, got %d", restartedSnap.Len())
	}
}

func TestRepoCacheManagerRestartJanitorEnforcesByteCapAndPrunesWorktrees(t *testing.T) {
	cacheRoot := t.TempDir()
	t.Cleanup(func() { removeAllWritable(cacheRoot) })

	// Create two bare mirrors with sizeable pack/blob payloads so together they
	// exceed MaxBytes while each individually fits.
	makeMirror := func(instID int64, repo string, modTime time.Time) (string, string) {
		tenantKey := repoTenantKey(instID, "acme", repo)
		repoDir := filepath.Join(cacheRoot, "repos", tenantKey)
		mirrorDir := filepath.Join(repoDir, "mirror.git")
		if err := os.MkdirAll(mirrorDir, 0o700); err != nil {
			t.Fatalf("mkdir mirror: %v", err)
		}
		runGit(t, mirrorDir, "init", "--bare", "--quiet")
		payload := make([]byte, 64*1024)
		for i := range payload {
			payload[i] = 'X'
		}
		if err := os.WriteFile(filepath.Join(mirrorDir, "objects", "pack-blob.bin"), payload, 0o600); err != nil {
			t.Fatalf("write payload: %v", err)
		}
		if err := os.Chtimes(mirrorDir, modTime, modTime); err != nil {
			t.Fatalf("chtimes mirror: %v", err)
		}
		return repoDir, mirrorDir
	}

	oldRepoDir, _ := makeMirror(501, "old-repo", time.Now().Add(-2*time.Hour))
	newRepoDir, newMirrorDir := makeMirror(502, "new-repo", time.Now().Add(-1*time.Minute))

	oneMirrorBytes := dirSizeBytes(newRepoDir)
	maxBytes := oneMirrorBytes + 4*1024

	mgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  cacheRoot,
		MaxMirrors: 16, // high count cap so eviction must come from MaxBytes
		MaxBytes:   maxBytes,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	if mgr.MaxBytes() != maxBytes {
		t.Fatalf("expected MaxBytes=%d, got %d", maxBytes, mgr.MaxBytes())
	}
	if mgr.TotalBytes() > maxBytes {
		t.Fatalf("expected TotalBytes=%d <= MaxBytes=%d", mgr.TotalBytes(), maxBytes)
	}
	if mgr.MirrorCount() != 1 {
		t.Fatalf("expected 1 mirror retained under byte cap, got %d", mgr.MirrorCount())
	}
	if _, statErr := os.Stat(oldRepoDir); !os.IsNotExist(statErr) {
		t.Fatalf("expected oldest mirror %s to be evicted under MaxBytes, statErr=%v", oldRepoDir, statErr)
	}
	if _, statErr := os.Stat(newMirrorDir); statErr != nil {
		t.Fatalf("expected newest mirror %s to be retained, statErr=%v", newMirrorDir, statErr)
	}

	// Verify StartJanitor runs cleanly and stops on context cancellation.
	ctx, cancel := context.WithCancel(context.Background())
	mgr.StartJanitor(ctx, 10*time.Millisecond)
	time.Sleep(25 * time.Millisecond)
	cancel()
}

// publishBaseSnapshotForTest builds a standalone DevMap index at baseSHA in a
// detached worktree, packs its portable cache archive, and publishes it into
// runner.SnapshotCache — matching Stage 4's BaseSHA snapshot publication.
func publishBaseSnapshotForTest(t *testing.T, runner *CLIRunner, repoWorkDir, baseSHA string, instID int64, owner, repo string) {
	t.Helper()
	if runner == nil || runner.SnapshotCache == nil || strings.TrimSpace(runner.DevMapBin) == "" {
		t.Fatalf("publishBaseSnapshotForTest requires runner with DevMapBin and SnapshotCache")
	}
	wtDir := filepath.Join(t.TempDir(), "snap-wt")
	runGit(t, repoWorkDir, "worktree", "add", "--detach", "--force", wtDir, baseSHA)
	defer func() {
		runGit(t, repoWorkDir, "worktree", "remove", "--force", wtDir)
		_ = forceRemoveAll(wtDir)
	}()

	ctx := context.Background()
	baseEnv := os.Environ()
	client := devmap.New(runner.DevMapBin, wtDir)
	client.Timeout = time.Minute
	client.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	if _, err := client.Build(ctx, time.Minute); err != nil {
		t.Fatalf("devmap build for snapshot %s: %v", baseSHA, err)
	}
	binVer, schemaVer, ok := runner.devmapIdentity(ctx, runner.DevMapBin, baseEnv, t.TempDir())
	if !ok {
		t.Fatalf("devmapIdentity failed for %s", runner.DevMapBin)
	}
	storeDir := filepath.Dir(devmap.StorePath(wtDir))
	archivePath := filepath.Join(storeDir, snapshotArchiveFileName)
	if err := runDevMapCachePack(ctx, runner.DevMapBin, wtDir, baseEnv, archivePath); err != nil {
		t.Fatalf("devmap cache pack for %s: %v", baseSHA, err)
	}
	key := SnapshotKey{
		InstallationID: instID,
		Owner:          owner,
		Repo:           repo,
		BaseSHA:        baseSHA,
		DevMapVersion:  binVer,
		SchemaVersion:  schemaVer,
	}
	if err := runner.SnapshotCache.Put(key, storeDir); err != nil {
		t.Fatalf("SnapshotCache.Put(%s): %v", baseSHA, err)
	}
	_ = os.Remove(archivePath)
}

func TestRebaseVerdictReuseRejectsWhitespaceEditAndCrossFileBaseDrift(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	_ = fx.commitFile("auth.py", "def verify_token(token):\n    if token == \"admin\":\n        return False\n    return False\n", "base1 auth")
	_ = fx.commitFile("caller.py", "def run():\n    return 1\n", "base1 caller")
	_ = fx.commitFile("services/billing/billing.py", "def charge(amount):\n    return amount\n", "base1 billing")
	_ = fx.commitFile("docs/notes.txt", "initial notes\n", "base1 docs")
	base1 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// PR v1 on base1: modifies auth.py (keeps return True indented inside if).
	runGit(t, fx.workDir, "checkout", "-b", "pr-auth", base1)
	head1 := fx.commitFile("auth.py", "def verify_token(token):\n    if token == \"admin\":\n        return True\n    return False\n", "pr auth return True")

	// PR v2 on the SAME base1: whitespace-significant Python indentation edit
	// (identical `git patch-id --stable`, different exact diff digest).
	runGit(t, fx.workDir, "checkout", "-b", "pr-auth-pure-indent", base1)
	headPureIndent := fx.commitFile("auth.py", "def verify_token(token):\n    if token == \"admin\":\n     return True\n    return False\n", "pr auth pure indentation edit")

	// Advance main linearly so each rebase step has cached.BaseSHA as direct ancestor:
	// 1) baseBillingSnap: disjoint indexed services/billing/billing.py (WITH complete snapshot -> HIT).
	runGit(t, fx.workDir, "checkout", "main")
	baseBillingSnap := fx.commitFile("services/billing/billing.py", "def charge(amount):\n    return amount + 2\n", "base edits billing with snapshot")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-billing-snap", baseBillingSnap)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headBillingSnap := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// 2) baseBillingNoSnap: disjoint indexed services/billing/billing.py (NO snapshot -> FAIL CLOSED).
	runGit(t, fx.workDir, "checkout", "main")
	baseBillingNoSnap := fx.commitFile("services/billing/billing.py", "def charge(amount):\n    return amount + 3\n", "base edits billing without snapshot")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-billing-nosnap", baseBillingNoSnap)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headBillingNoSnap := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// 3) baseUnindexed: unindexed docs/notes.txt (WITH snapshot -> FAIL CLOSED).
	runGit(t, fx.workDir, "checkout", "main")
	baseUnindexed := fx.commitFile("docs/notes.txt", "updated notes\n", "base edits unindexed docs/notes.txt")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-unindexed", baseUnindexed)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headUnindexed := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// 4) basePolicy: policy file .devcouncil.yaml (WITH snapshot -> FAIL CLOSED).
	runGit(t, fx.workDir, "checkout", "main")
	basePolicy := fx.commitFile(".devcouncil.yaml", "mode: enforce\n", "base edits .devcouncil.yaml")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-policy", basePolicy)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headPolicy := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// 5) baseCaller: caller.py imports and calls auth.py::verify_token (WITH snapshot -> FAIL CLOSED).
	runGit(t, fx.workDir, "checkout", "main")
	baseCaller := fx.commitFile("caller.py", "from auth import verify_token\n\ndef run():\n    return verify_token(\"admin\")\n", "base adds caller of auth.verify_token")
	runGit(t, fx.workDir, "checkout", "-b", "pr-on-caller", baseCaller)
	runGit(t, fx.workDir, "cherry-pick", head1)
	headCaller := runGit(t, fx.workDir, "rev-parse", "HEAD")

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

	const instID int64 = 9090
	// Publish complete snapshots for baseBillingSnap, baseUnindexed, basePolicy,
	// and baseCaller. Intentionally do NOT publish a snapshot for baseBillingNoSnap.
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, baseBillingSnap, instID, "acme", "py-monorepo")
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, baseUnindexed, instID, "acme", "py-monorepo")
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, basePolicy, instID, "acme", "py-monorepo")
	publishBaseSnapshotForTest(t, cliRunner, fx.workDir, baseCaller, instID, "acme", "py-monorepo")

	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        cliRunner,
		ToolVersion:   "test-tool-v2",
	})
	defer func() { _ = srv.Shutdown(context.Background()) }()

	repo := RepositoryBody{
		ID:         909,
		Name:       "py-monorepo",
		FullName:   "acme/py-monorepo",
		Visibility: "public",
		CloneURL:   fx.cloneURL,
		Owner:      AccountOwner{ID: 100, Login: "acme"},
	}

	runPR := func(delivery, action, baseSHA, headSHA string) {
		t.Helper()
		rec := sendSignedWebhook(t, srv.Handler(), "pull_request", delivery, PullRequestEvent{
			Action:       action,
			Number:       42,
			PullRequest:  PullRequestBody{Number: 42, Base: GitCommitRef{SHA: baseSHA, Ref: "main"}, Head: GitCommitRef{SHA: headSHA, Ref: "pr-auth"}},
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

	// 1. Initial PR run on (base1, head1) -> cold run (Stage 2=1, Stage 3=1).
	runPR("reb-1", "opened", base1, head1)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 1 || gotB != 1 {
		t.Fatalf("after initial run: dcverify=%d prgate-bundle=%d, want 1, 1", gotV, gotB)
	}

	// 2. Whitespace-significant Python indentation edit on same base1 -> MUST MISS cache!
	runPR("reb-2-indent", "synchronize", base1, headPureIndent)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 2 || gotB != 2 {
		t.Fatalf("Python indentation edit must miss verdict cache: dcverify=%d prgate-bundle=%d, want 2, 2", gotV, gotB)
	}

	// 3. Rebase onto baseBillingSnap (disjoint indexed services/billing/billing.py WITH complete snapshot) -> MUST HIT cache!
	runPR("reb-3-disjoint-hit", "synchronize", baseBillingSnap, headBillingSnap)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 2 || gotB != 2 {
		t.Fatalf("clean rebase over disjoint indexed package with complete snapshot should reuse cached verdict: dcverify=%d prgate-bundle=%d, want 2, 2", gotV, gotB)
	}

	// 4. Rebase onto baseBillingNoSnap (disjoint indexed package, but NO snapshot) -> MUST FAIL CLOSED (MISS)!
	runPR("reb-4-nosnap", "synchronize", baseBillingNoSnap, headBillingNoSnap)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 3 || gotB != 3 {
		t.Fatalf("rebase without req.BaseSHA DevMap snapshot must fail closed: dcverify=%d prgate-bundle=%d, want 3, 3", gotV, gotB)
	}

	// 5. Rebase onto baseUnindexed where unindexed docs/notes.txt changed -> MUST FAIL CLOSED (MISS)!
	runPR("reb-5-unindexed", "synchronize", baseUnindexed, headUnindexed)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 4 || gotB != 4 {
		t.Fatalf("base edit to unindexed file must fail closed: dcverify=%d prgate-bundle=%d, want 4, 4", gotV, gotB)
	}

	// 6. Rebase onto basePolicy where .devcouncil.yaml changed -> MUST MISS cache!
	runPR("reb-6-policy", "synchronize", basePolicy, headPolicy)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 5 || gotB != 5 {
		t.Fatalf("base edit to .devcouncil.yaml must miss verdict cache: dcverify=%d prgate-bundle=%d, want 5, 5", gotV, gotB)
	}

	// 7. Rebase onto baseCaller where caller.py imports and calls auth.py -> MUST MISS cache!
	runPR("reb-7-caller", "synchronize", baseCaller, headCaller)
	if gotV, gotB := readDCVerifyCount(), countLinesMatching(t, devmapLog, "prgate-bundle"); gotV != 6 || gotB != 6 {
		t.Fatalf("base edit adding caller.py -> auth.py must miss verdict cache: dcverify=%d prgate-bundle=%d, want 6, 6", gotV, gotB)
	}
}

// A PR that is behind its base is evaluated on a head tree that lacks the
// commits between its fork point and the base. Rebasing it brings those commits
// in, so reuse has to check them even when the base SHA itself did not move.
func TestRebaseVerdictReuseChecksMergeBaseDrift(t *testing.T) {
	const (
		authBase   = "def verify_token(token):\n    if token == \"admin\":\n        return False\n    return False\n"
		authPR     = "def verify_token(token):\n    if token == \"admin\":\n        return True\n    return False\n"
		callerEdit = "from auth import verify_token\n\ndef run():\n    return verify_token(\"admin\")\n"
		policyEdit = "mode: enforce\n"
		instID     = int64(9191)
		toolVer    = "merge-base-drift-v1"
	)
	fx := newGitHTTPFixture(t, "")
	_ = fx.commitFile("auth.py", authBase, "base1 auth")
	_ = fx.commitFile("services/ledger/ledger.py", "def post(amount):\n    return amount\n", "base1 ledger")
	base1 := fx.commitFile("services/billing/billing.py", "def charge(amount):\n    return amount\n", "base1 billing")

	runGit(t, fx.workDir, "checkout", "-b", "pr-fork", base1)
	forkHead := fx.commitFile("auth.py", authPR, "pr auth return True")

	// Each line is base1 -> base2 -> base3: base2 carries the edit under test and
	// base3 a later edit to an unrelated package.
	type baseLine struct{ base2, base3, headOn2, headOn3 string }
	rebaseOnto := func(branch, base string) string {
		runGit(t, fx.workDir, "checkout", "-b", branch, base)
		runGit(t, fx.workDir, "cherry-pick", forkHead)
		return runGit(t, fx.workDir, "rev-parse", "HEAD")
	}
	newLine := func(name, path, content string) baseLine {
		runGit(t, fx.workDir, "checkout", "-b", "base-"+name, base1)
		var l baseLine
		l.base2 = fx.commitFile(path, content, "base2 edits "+path)
		l.base3 = fx.commitFile("services/ledger/ledger.py", "def post(amount):\n    return amount + 3\n", "base3 edits ledger")
		l.headOn2 = rebaseOnto("pr-"+name+"-on-2", l.base2)
		l.headOn3 = rebaseOnto("pr-"+name+"-on-3", l.base3)
		return l
	}
	policy := newLine("policy", ".devcouncil.yaml", policyEdit)
	caller := newLine("caller", "caller.py", callerEdit)
	disjoint := newLine("disjoint", "services/billing/billing.py", "def charge(amount):\n    return amount + 2\n")
	fx.pushAll()

	devMapBin := testsupport.Devmap(t)
	snapCache, err := NewSnapshotCache(t.TempDir(), 256<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	// With every base snapshot present, a miss can only come from the drift itself.
	publisher := &CLIRunner{DevMapBin: devMapBin, SnapshotCache: snapCache}
	for _, l := range []baseLine{policy, caller, disjoint} {
		publishBaseSnapshotForTest(t, publisher, fx.workDir, l.base2, instID, "acme", "drift-demo")
		publishBaseSnapshotForTest(t, publisher, fx.workDir, l.base3, instID, "acme", "drift-demo")
	}

	cases := []struct {
		name             string
		cachedBase       string // base the un-rebased PR was first evaluated against
		newBase, newHead string
		cachedMergeBase  *string // overrides the cached report's merge-base
		wantReuse        bool
		wantMergeBase    string
	}{
		{name: "policy edit already on cached base", cachedBase: policy.base2, newBase: policy.base2, newHead: policy.headOn2},
		{name: "caller added on cached base", cachedBase: caller.base2, newBase: caller.base2, newHead: caller.headOn2},
		{name: "policy edit before a disjoint base move", cachedBase: policy.base2, newBase: policy.base3, newHead: policy.headOn3},
		{name: "caller added before a disjoint base move", cachedBase: caller.base2, newBase: caller.base3, newHead: caller.headOn3},
		{name: "fork point moved short of the base", cachedBase: disjoint.base3, newBase: disjoint.base3, newHead: disjoint.headOn2},
		{name: "cached merge-base missing", cachedBase: disjoint.base2, newBase: disjoint.base2, newHead: disjoint.headOn2, cachedMergeBase: new(string)},
		{name: "disjoint edit on cached base", cachedBase: disjoint.base2, newBase: disjoint.base2, newHead: disjoint.headOn2, wantReuse: true, wantMergeBase: disjoint.base2},
		{name: "disjoint edits across both ranges", cachedBase: disjoint.base2, newBase: disjoint.base3, newHead: disjoint.headOn3, wantReuse: true, wantMergeBase: disjoint.base3},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			countFile := filepath.Join(t.TempDir(), "dcverify.count")
			freshRuns := func() int {
				b, err := os.ReadFile(countFile)
				if err != nil {
					return 0
				}
				return len(strings.Fields(string(b)))
			}
			runner := &CLIRunner{
				DevMapBin:     devMapBin,
				DCVerifyBin:   writeFakeDCVerify(t, countFile),
				BuildIndex:    true,
				Timeout:       2 * time.Minute,
				SnapshotCache: snapCache,
			}
			verdicts := NewVerdictCache(30*time.Minute, 16)
			run := func(baseSHA, headSHA string) SuiteResult {
				t.Helper()
				res, err := runner.RunSuite(context.Background(), RunRequest{
					InstallationID: instID,
					Owner:          "acme",
					Repo:           "drift-demo",
					CloneURL:       fx.cloneURL,
					BaseRef:        "main",
					BaseSHA:        baseSHA,
					HeadSHA:        headSHA,
					PullNumber:     42,
					EventType:      "pull_request",
					VerdictCache:   verdicts,
					ToolVersion:    toolVer,
				})
				if err != nil || res.PRGateErr != nil {
					t.Fatalf("RunSuite(%s, %s): err=%v prgateErr=%v", baseSHA, headSHA, err, res.PRGateErr)
				}
				return res
			}

			first := run(tc.cachedBase, forkHead)
			if first.PRGate.MergeBaseSHA != base1 || !first.BlastComplete || first.ExactDiffDigest == "" {
				t.Fatalf("first run is not a reusable verdict at fork point %s: merge_base=%q blastComplete=%t digest=%q",
					base1, first.PRGate.MergeBaseSHA, first.BlastComplete, first.ExactDiffDigest)
			}
			cachedReport := first.PRGate
			if tc.cachedMergeBase != nil {
				cachedReport.MergeBaseSHA = *tc.cachedMergeBase
			}
			verdicts.Put(
				VerdictCommitKey{InstallationID: instID, Owner: "acme", Repo: "drift-demo", BaseSHA: tc.cachedBase, HeadSHA: forkHead, ToolVersion: toolVer},
				VerdictPatchKey{InstallationID: instID, Owner: "acme", Repo: "drift-demo", BaseRef: "main", ExactDiffDigest: first.ExactDiffDigest, ToolVersion: toolVer},
				CachedVerdict{
					PRGate:         cachedReport,
					Verify:         first.Verify,
					BaseSHA:        tc.cachedBase,
					HeadSHA:        forkHead,
					ChangedFiles:   []string{"auth.py"},
					BlastComplete:  first.BlastComplete,
					ImpactedFiles:  first.ImpactedFiles,
					TouchedSymbols: first.TouchedSymbols,
				},
			)

			second := run(tc.newBase, tc.newHead)
			if second.ExactDiffDigest != first.ExactDiffDigest {
				t.Fatalf("rebase changed the exact diff digest: %q vs %q", second.ExactDiffDigest, first.ExactDiffDigest)
			}
			wantRuns := 2
			if tc.wantReuse {
				wantRuns = 1
				if second.PRGate.MergeBaseSHA != tc.wantMergeBase {
					t.Fatalf("reused report merge_base_sha = %q, want %q", second.PRGate.MergeBaseSHA, tc.wantMergeBase)
				}
			}
			if got := freshRuns(); got != wantRuns {
				t.Fatalf("fresh verification runs = %d, want %d (reuse=%t)", got, wantRuns, tc.wantReuse)
			}
		})
	}
}

func TestRebaseInvalidatingBasePaths(t *testing.T) {
	mustInvalidate := []string{
		".devcouncil.yaml",
		".devcouncil.yml",
		".devcouncil/config.toml",
		".github/workflows/ci.yml",
		"go.mod",
		"backend/go_orchestrator/go.mod",
		"Cargo.toml",
		"rust/Cargo.toml",
		"package.json",
		"pyproject.toml",
		"requirements.txt",
		"requirements-dev.txt",
		"Makefile",
		"Dockerfile",
		"tests/conftest.py",
	}
	for _, p := range mustInvalidate {
		if !isRebaseInvalidatingBasePath(p) {
			t.Errorf("isRebaseInvalidatingBasePath(%q) = false, want true", p)
		}
	}

	mustAllow := []string{
		"services/billing/billing.py",
		"src/unrelated.rs",
		"backend/go_orchestrator/devcouncil/prgateapp/runner.go",
		"packages/ui/button.tsx",
	}
	for _, p := range mustAllow {
		if isRebaseInvalidatingBasePath(p) {
			t.Errorf("isRebaseInvalidatingBasePath(%q) = true, want false", p)
		}
	}
}
