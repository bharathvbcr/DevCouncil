package prgateapp

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func writeFakeConcurrentDevMap(t *testing.T, baseDiffFile string) string {
	t.Helper()
	binPath := filepath.Join(t.TempDir(), "fake-devmap")
	script := fmt.Sprintf(`#!/bin/sh
set -e
sub=""
since=""
out_path=""
for arg in "$@"; do
  case "$arg" in
    --json|--allow-degraded|--allow-plaintext|--allow-foreign-repo|--require-git-head|--progress=*) ;;
    --since=*) since="${arg#--since=}" ;;
    --out=*) out_path="${arg#--out=}" ;;
    --depth=*|--base-ref=*|--max-targets=*|--external-conflict=*|--in=*|--timeout=*) ;;
    -*) ;;
    *)
      if [ -z "$sub" ]; then
        sub="$arg"
      elif [ "$sub" = "cache" ] && [ -z "$cache_sub" ]; then
        cache_sub="$arg"
      fi
      ;;
  esac
done

# Handle positional --out <path> and --since <sha>
prev=""
for arg in "$@"; do
  if [ "$prev" = "--out" ]; then out_path="$arg"; fi
  if [ "$prev" = "--since" ]; then since="$arg"; fi
  prev="$arg"
done

case "$sub" in
  manifest)
    echo "Usage: devmap manifest --graph-output <PATH>"
    ;;
  status)
    db="$PWD/.devmap/codeintel/devmap.sqlite"
    printf '{"db_path":"%%s","generation_id":1,"node_count":10,"edge_count":4,"pending_count":0,"quarantined_count":0,"is_fresh":true,"degraded_reason":null,"schema_version":30,"expected_schema_version":30,"host_contract_version":1,"binary_version":"0.1.0-fake","schema_relation":"compatible","reader_ready":true,"query_ready":true}\n' "$db"
    ;;
  build)
    mkdir -p "$PWD/.devmap/codeintel"
    printf 'SQLite format 3\0' > "$PWD/.devmap/codeintel/devmap.sqlite"
    printf '{"generation_id":1,"files_indexed":2,"symbols_indexed":4}\n'
    ;;
  cache)
    if [ "$cache_sub" = "pack" ] && [ -n "$out_path" ]; then
      mkdir -p "$(dirname "$out_path")"
      printf 'fake-archive\n' > "$out_path"
    fi
    printf '{}\n'
    ;;
  blast)
    head_sha="$(git rev-parse HEAD)"
    printf '{"change":"%%s..%%s","complete":true,"changed_files":[{"path":"%%s","status":{"kind":"modified"}}],"seeds":[{"file_path":"%%s","qualified_name":"billing.charge","start_line":1,"end_line":2}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]}\n' "$since" "$head_sha" %q %q
    ;;
  neighbors)
    printf '{"neighbors":[{"target":%q,"callers":{"items":[],"hidden":0},"callees":{"items":[],"hidden":0}}]}\n'
    ;;
  merge-queue-plan)
    head_sha="$(git rev-parse HEAD)"
    printf '{"status":"clean","verified":true,"csr_graph_available":true,"base_head_sha":"%%s","has_conflicts":false,"targets_requested":2,"targets_analyzed":2,"truncated":false}\n' "$head_sha"
    ;;
  *)
    echo "unexpected fake-devmap subcommand: $sub ($*)" >&2
    exit 1
    ;;
esac
`, baseDiffFile, baseDiffFile, baseDiffFile)
	if err := os.WriteFile(binPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}
	return binPath
}

func TestCLIRunnerConcurrentWarmMirrorStage4AndCleanRebaseReuse(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	_ = fx.commitFile("auth.py", "def verify_token(token):\n    return False\n", "base1 auth")
	base1 := fx.commitFile("billing.py", "def charge(amount):\n    return amount\n", "base1 billing")

	// PR on base1 modifies auth.py.
	runGit(t, fx.workDir, "checkout", "-b", "pr-auth", base1)
	head1 := fx.commitFile("auth.py", "def verify_token(token):\n    return token == 'ok'\n", "pr auth")

	// Advance main with a disjoint edit to billing.py, then rebase PR onto base2.
	runGit(t, fx.workDir, "checkout", "main")
	base2 := fx.commitFile("billing.py", "def charge(amount):\n    return amount + 1\n", "base2 billing")
	runGit(t, fx.workDir, "checkout", "-b", "pr-auth-rebased", base2)
	runGit(t, fx.workDir, "cherry-pick", head1)
	head2 := runGit(t, fx.workDir, "rev-parse", "HEAD")

	// Sibling PR on base2 editing a separate file.
	runGit(t, fx.workDir, "checkout", "-b", "sib-other", base2)
	sibSHA := fx.commitFile("other.py", "def helper():\n    return 42\n", "sib other")
	fx.pushAll()

	repoCache, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  t.TempDir(),
		MaxMirrors: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	snapCache, err := NewSnapshotCache(t.TempDir(), 64<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}

	fakeDevMap := writeFakeConcurrentDevMap(t, "billing.py")
	runner := &CLIRunner{
		DevMapBin:     fakeDevMap,
		BuildIndex:    true,
		Timeout:       time.Minute,
		Cache:         repoCache,
		SnapshotCache: snapCache,
	}

	const instID int64 = 777
	publishBaseSnapshotForTest(t, runner, fx.workDir, base2, instID, "acme", "concurrent-repo")

	// Compute exact diff digest for head2 on base2 and seed VerdictCache with a
	// complete cached verdict from (base1, head1) so tryPatchIDVerdictReuse
	// exercises verifyBaseDriftDisjointWithDevMap against base1..base2.
	diffDigest, err := computeExactDiffDigest(context.Background(), fx.workDir, os.Environ(), base2, head2)
	if err != nil {
		t.Fatalf("computeExactDiffDigest: %v", err)
	}
	verdictCache := NewVerdictCache(time.Hour, 64)
	verdictCache.Put(VerdictCommitKey{
		InstallationID: instID,
		Owner:          "acme",
		Repo:           "concurrent-repo",
		BaseSHA:        base1,
		HeadSHA:        head1,
		ToolVersion:    "test-v1",
	}, VerdictPatchKey{
		InstallationID:  instID,
		Owner:           "acme",
		Repo:            "concurrent-repo",
		BaseRef:         "main",
		ExactDiffDigest: diffDigest,
		ToolVersion:     "test-v1",
	}, CachedVerdict{
		BaseSHA:       base1,
		HeadSHA:       head1,
		ChangedFiles:  []string{"auth.py"},
		BlastComplete: true,
		PRGate: prgate.Report{
			Schema:   prgate.SchemaVersion,
			Outcome:  prgate.OutcomeSuccess,
			ExitCode: prgate.ExitPass,
			BaseSHA:  base1,
			HeadSHA:  head1,
			// head1 forks at base1. Reuse is refused for a cached report
			// that does not name the merge-base it was evaluated against.
			MergeBaseSHA: base1,
			Blast:        prgate.BlastQualification{Complete: true},
		},
		Verify: VerifyReport{
			BaseSHA: base1,
			HeadSHA: head1,
			Verdict: VerifyVerdictPassed,
			Passed:  true,
		},
	})

	req := RunRequest{
		InstallationID: instID,
		Owner:          "acme",
		Repo:           "concurrent-repo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        base2,
		HeadSHA:        head2,
		PullNumber:     101,
		EventType:      "pull_request",
		Siblings:       []SiblingPR{{Number: 102, BaseSHA: base2, HeadSHA: sibSHA}},
		VerdictCache:   verdictCache,
		ToolVersion:    "test-v1",
	}

	// Warm the mirror once to also get its on-disk mirrorDir path.
	warmLease, err := repoCache.AcquireRepo(instID, "acme", "concurrent-repo")
	if err != nil {
		t.Fatalf("AcquireRepo: %v", err)
	}
	mirrorDir := warmLease.MirrorDir()
	warmLease.Release()

	const workers = 6
	const iterations = 3
	start := make(chan struct{})
	errCh := make(chan error, workers*iterations*2)

	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func(workerID int) {
			defer wg.Done()
			<-start
			ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
			defer cancel()

			for iter := 0; iter < iterations; iter++ {
				checkout, err := runner.prepareCheckout(ctx, req)
				if err != nil {
					errCh <- fmt.Errorf("worker %d iter %d prepareCheckout: %w", workerID, iter, err)
					return
				}

				_, _, _, hit := runner.tryPatchIDVerdictReuse(ctx, checkout, req, base2, diffDigest)
				if !hit {
					checkout.cleanup()
					errCh <- fmt.Errorf("worker %d iter %d expected clean-rebase verdict cache hit, got miss", workerID, iter)
					return
				}

				plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req, DedupReport{})
				if plan == nil || !plan.Verified || plan.Status == "degraded" {
					checkout.cleanup()
					errCh <- fmt.Errorf("worker %d iter %d degraded Stage 4 plan: %+v", workerID, iter, plan)
					return
				}
				if plan.BaseHeadSHA != base2 {
					checkout.cleanup()
					errCh <- fmt.Errorf("worker %d iter %d plan.BaseHeadSHA=%q, want %q", workerID, iter, plan.BaseHeadSHA, base2)
					return
				}

				repoHead, err := runHardenedGit(ctx, checkout.repoDir, checkout.noAuthGitEnv, "rev-parse", "HEAD")
				if err != nil || repoHead != head2 {
					checkout.cleanup()
					errCh <- fmt.Errorf("worker %d iter %d checkout.repoDir HEAD=%q (err=%v), want %q", workerID, iter, repoHead, err, head2)
					return
				}

				checkout.cleanup()
			}
		}(w)
	}

	close(start)
	wg.Wait()
	close(errCh)

	for err := range errCh {
		t.Error(err)
	}

	// Assert zero leftover worktree admin entries in mirror.git/worktrees/.
	if entries, readErr := os.ReadDir(filepath.Join(mirrorDir, "worktrees")); readErr == nil && len(entries) != 0 {
		names := make([]string, 0, len(entries))
		for _, e := range entries {
			names = append(names, e.Name())
		}
		t.Fatalf("expected zero leftover entries in %s/worktrees, got %d: %v", mirrorDir, len(entries), names)
	}
}

func TestEphemeralCheckoutCleanupPrunesAfterWorkDirDeletion(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("a.txt", "base\n", "base")
	runGit(t, fx.workDir, "checkout", "-b", "pr", baseSHA)
	headSHA := fx.commitFile("a.txt", "head\n", "head")
	fx.pushAll()

	repoCache, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  t.TempDir(),
		MaxMirrors: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	runner := &CLIRunner{
		Cache:   repoCache,
		Timeout: time.Minute,
	}

	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()

	req := RunRequest{
		InstallationID: 888,
		Owner:          "acme",
		Repo:           "cleanup-order",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
		PullNumber:     1,
		EventType:      "pull_request",
	}

	checkout, err := runner.prepareCheckout(ctx, req)
	if err != nil {
		t.Fatalf("prepareCheckout: %v", err)
	}
	mirrorDir := checkout.mirrorDir
	workDir := checkout.workDir

	// Attach two auxiliary worktrees; delete one manually on disk to simulate
	// an unexpected partial state before cleanup().
	wt1, err := checkout.addAuxiliaryWorktree(ctx, "base-worktree", baseSHA)
	if err != nil {
		checkout.cleanup()
		t.Fatalf("addAuxiliaryWorktree wt1: %v", err)
	}
	wt2, err := checkout.addAuxiliaryWorktree(ctx, "reuse-base-worktree", baseSHA)
	if err != nil {
		checkout.cleanup()
		t.Fatalf("addAuxiliaryWorktree wt2: %v", err)
	}
	if filepath.Base(wt1) == filepath.Base(wt2) {
		checkout.cleanup()
		t.Fatalf("expected unique auxiliary worktree names, both got %q", filepath.Base(wt1))
	}
	if !strings.HasPrefix(filepath.Base(wt1), "base-worktree-") {
		checkout.cleanup()
		t.Fatalf("expected base-worktree- prefix, got %q", filepath.Base(wt1))
	}
	// Remove wt2 from disk behind git's back so only prune-after-workDir-delete
	// can clean it if RemoveWorktree fails.
	_ = forceRemoveAll(wt2)

	checkout.cleanup()

	if _, err := os.Stat(workDir); !os.IsNotExist(err) {
		t.Fatalf("expected workDir %q to be deleted, stat err=%v", workDir, err)
	}
	if entries, readErr := os.ReadDir(filepath.Join(mirrorDir, "worktrees")); readErr == nil && len(entries) != 0 {
		names := make([]string, 0, len(entries))
		for _, e := range entries {
			names = append(names, e.Name())
		}
		t.Fatalf("expected zero leftover entries in %s/worktrees after cleanup, got %d: %v", mirrorDir, len(entries), names)
	}
}
