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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func listMirrorWorktreeNames(t *testing.T, mirrorDir string) []string {
	t.Helper()
	wtDir := filepath.Join(mirrorDir, "worktrees")
	entries, err := os.ReadDir(wtDir)
	if err != nil {
		if os.IsNotExist(err) {
			return nil
		}
		t.Fatalf("read mirror worktrees dir %q: %v", wtDir, err)
	}
	names := make([]string, 0, len(entries))
	for _, entry := range entries {
		names = append(names, entry.Name())
	}
	return names
}

func TestStandaloneAlternatesBaseCheckoutWarmMirrorAndEphemeral(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	fx, baseSHA, headSHA, sibConflictSHA, sibDisjointSHA := setupShiftedOffsetMergeQueueFixture(t)

	for _, mode := range []struct {
		name       string
		warmMirror bool
	}{
		{name: "warm_mirror", warmMirror: true},
		{name: "ephemeral", warmMirror: false},
	} {
		t.Run(mode.name, func(t *testing.T) {
			var cacheMgr *RepoCacheManager
			if mode.warmMirror {
				cacheRoot := t.TempDir()
				t.Cleanup(func() { removeAllWritable(cacheRoot) })
				var err error
				cacheMgr, err = NewRepoCacheManager(RepoCacheConfig{
					CacheRoot:  cacheRoot,
					MaxMirrors: 4,
				})
				if err != nil {
					t.Fatalf("NewRepoCacheManager: %v", err)
				}
			}

			runner := &CLIRunner{
				DevMapBin:   devmapBin,
				DCVerifyBin: writeFakeDCVerify(t, ""),
				BuildIndex:  true,
				Timeout:     2 * time.Minute,
				Cache:       cacheMgr,
			}

			req := RunRequest{
				InstallationID: 4101,
				Owner:          "acme",
				Repo:           "alternates-" + mode.name,
				CloneURL:       fx.cloneURL,
				BaseRef:        "main",
				BaseSHA:        baseSHA,
				HeadSHA:        headSHA,
				PullNumber:     41,
				EventType:      "pull_request",
				Siblings: []SiblingPR{
					{Number: 42, BaseSHA: baseSHA, HeadSHA: sibConflictSHA},
					{Number: 43, BaseSHA: baseSHA, HeadSHA: sibDisjointSHA},
				},
			}

			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
			defer cancel()

			checkout, err := runner.prepareCheckout(ctx, req)
			if err != nil {
				t.Fatalf("prepareCheckout: %v", err)
			}
			workDir := checkout.workDir
			mirrorDir := checkout.mirrorDir

			plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req, DedupReport{})
			if plan == nil || !plan.Verified || plan.Status != "conflicts" {
				checkout.cleanup()
				t.Fatalf("expected verified conflicts Stage 4 plan, got %+v", plan)
			}

			baseWorktrees, err := filepath.Glob(filepath.Join(workDir, "base-worktree-*"))
			if err != nil || len(baseWorktrees) != 1 {
				checkout.cleanup()
				t.Fatalf("expected 1 base-worktree-* dir under %q, got %v (err=%v)", workDir, baseWorktrees, err)
			}
			baseWorktreeDir := baseWorktrees[0]
			dotGitInfo, err := os.Stat(filepath.Join(baseWorktreeDir, ".git"))
			if err != nil || !dotGitInfo.IsDir() {
				checkout.cleanup()
				t.Fatalf("expected standalone .git directory in %q, stat err=%v isDir=%v", baseWorktreeDir, err, dotGitInfo != nil && dotGitInfo.IsDir())
			}

			altRaw, err := os.ReadFile(filepath.Join(baseWorktreeDir, ".git", "objects", "info", "alternates"))
			if err != nil {
				checkout.cleanup()
				t.Fatalf("read alternates file: %v", err)
			}
			var wantObjectsDir string
			if mode.warmMirror {
				wantObjectsDir = filepath.Join(mirrorDir, "objects")
			} else {
				wantObjectsDir = filepath.Join(checkout.repoDir, ".git", "objects")
			}
			wantAbsObjectsDir, err := filepath.Abs(wantObjectsDir)
			if err != nil {
				checkout.cleanup()
				t.Fatalf("abs objects dir: %v", err)
			}
			if got := strings.TrimSpace(string(altRaw)); got != filepath.Clean(wantAbsObjectsDir) {
				checkout.cleanup()
				t.Fatalf("alternates = %q, want %q", got, filepath.Clean(wantAbsObjectsDir))
			}

			// Verify base-worktree resolves HEAD, base, head, and all fetched sibling SHAs.
			if gotHead := runGit(t, baseWorktreeDir, "rev-parse", "HEAD"); gotHead != baseSHA {
				checkout.cleanup()
				t.Fatalf("base-worktree HEAD = %q, want %q", gotHead, baseSHA)
			}
			for _, sha := range []string{baseSHA, headSHA, sibConflictSHA, sibDisjointSHA} {
				runGit(t, baseWorktreeDir, "cat-file", "-e", sha+"^{commit}")
			}

			if mode.warmMirror {
				duringNames := listMirrorWorktreeNames(t, mirrorDir)
				for _, name := range duringNames {
					if strings.HasPrefix(name, "base-worktree") || strings.HasPrefix(name, "reuse-base-worktree") {
						checkout.cleanup()
						t.Fatalf("mirror.git/worktrees/ must not contain auxiliary base entries during Stage 4, found %v", duringNames)
					}
				}
			}

			checkout.cleanup()

			if _, err := os.Stat(workDir); !os.IsNotExist(err) {
				t.Fatalf("expected workDir %q to be deleted by cleanup, stat err=%v", workDir, err)
			}
			if mode.warmMirror {
				if afterNames := listMirrorWorktreeNames(t, mirrorDir); len(afterNames) != 0 {
					t.Fatalf("expected empty mirror.git/worktrees/ after cleanup, found %v", afterNames)
				}
			}
		})
	}
}

func TestVerifyBaseDriftDisjointUsesAlternatesWithoutMirrorWorktreeEntries(t *testing.T) {
	realDevMap := testsupport.Devmap(t)
	fx := newGitHTTPFixture(t, "")
	_ = fx.commitFile("src/feature.rs", "pub fn calc() -> i32 {\n    let a = 1;\n    a + 1\n}\n", "base1 feature")
	base1 := fx.commitFile("src/unrelated.rs", "pub fn unrelated() -> i32 { 1 }\n", "base1 unrelated")

	runGit(t, fx.workDir, "checkout", "-b", "pr-branch", base1)
	head1 := fx.commitFile("src/feature.rs", "pub fn calc() -> i32 {\n    let a = 10;\n    a + 1\n}\n", "pr change")

	runGit(t, fx.workDir, "checkout", "main")
	base2 := fx.commitFile("src/unrelated.rs", "pub fn unrelated() -> i32 { 42 }\n", "base2 unrelated")

	runGit(t, fx.workDir, "checkout", "-b", "pr-rebased", base2)
	runGit(t, fx.workDir, "cherry-pick", head1)
	head2 := runGit(t, fx.workDir, "rev-parse", "HEAD")
	fx.pushAll()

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

	const installID = int64(4202)
	const owner = "acme"
	const repo = "rebase-alternates"

	// Wrap devmap to snapshot mirror.git/worktrees/ while devmap runs inside reuse-base-worktree.
	probeOut := filepath.Join(t.TempDir(), "worktrees-during-reuse.txt")
	mirrorWorktreesDir := filepath.Join(cacheRoot, "repos", repoTenantKey(installID, owner, repo), "mirror.git", "worktrees")
	wrapperDir := t.TempDir()
	devmapWrapper := filepath.Join(wrapperDir, "devmap")
	script := fmt.Sprintf(`#!/bin/sh
set -eu
case "$PWD" in
  */reuse-base-worktree*)
    if [ -d %q ]; then
      ls -A %q >> %q || true
    fi
    ;;
esac
exec %q "$@"
`, mirrorWorktreesDir, mirrorWorktreesDir, probeOut, realDevMap)
	if err := os.WriteFile(devmapWrapper, []byte(script), 0o755); err != nil {
		t.Fatalf("write devmap wrapper: %v", err)
	}

	runner := &CLIRunner{
		DevMapBin:     devmapWrapper,
		DCVerifyBin:   writeFakeDCVerify(t, ""),
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
		Cache:         cacheMgr,
		SnapshotCache: snapCache,
	}
	publishBaseSnapshotForTest(t, runner, fx.workDir, base2, installID, owner, repo)

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	// Warm the mirror with base1 so cachedBaseSHA is present alongside base2/head2.
	checkout1, err := runner.prepareCheckout(ctx, RunRequest{
		InstallationID: installID,
		Owner:          owner,
		Repo:           repo,
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        base1,
		HeadSHA:        head1,
		PullNumber:     50,
		EventType:      "pull_request",
	})
	if err != nil {
		t.Fatalf("prepareCheckout #1: %v", err)
	}
	checkout1.cleanup()

	req2 := RunRequest{
		InstallationID: installID,
		Owner:          owner,
		Repo:           repo,
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        base2,
		HeadSHA:        head2,
		PullNumber:     50,
		EventType:      "pull_request",
	}
	checkout2, err := runner.prepareCheckout(ctx, req2)
	if err != nil {
		t.Fatalf("prepareCheckout #2: %v", err)
	}
	mirrorDir := checkout2.mirrorDir

	disjoint := runner.verifyBaseDriftDisjointWithDevMap(
		ctx,
		checkout2,
		req2,
		base1,
		[]string{"src/unrelated.rs"},
		[]string{"src/feature.rs"},
		[]string{"calc"},
	)
	if !disjoint {
		checkout2.cleanup()
		t.Fatalf("expected verifyBaseDriftDisjointWithDevMap to return true for disjoint base drift")
	}

	reuseDirs, err := filepath.Glob(filepath.Join(checkout2.workDir, "reuse-base-worktree*"))
	if err != nil || len(reuseDirs) != 0 {
		checkout2.cleanup()
		t.Fatalf("expected reuse-base-worktree* dirs to be removed after verification, found %v (err=%v)", reuseDirs, err)
	}

	if rawProbe, err := os.ReadFile(probeOut); err == nil {
		for _, line := range strings.Split(strings.TrimSpace(string(rawProbe)), "\n") {
			name := strings.TrimSpace(line)
			if strings.HasPrefix(name, "reuse-base-worktree") || strings.HasPrefix(name, "base-worktree") {
				checkout2.cleanup()
				t.Fatalf("mirror.git/worktrees/ contained %q during verifyBaseDriftDisjointWithDevMap", name)
			}
		}
	}

	checkout2.cleanup()

	if afterNames := listMirrorWorktreeNames(t, mirrorDir); len(afterNames) != 0 {
		t.Fatalf("expected empty mirror.git/worktrees/ after cleanup, found %v", afterNames)
	}
}

func TestConcurrentFourWorkerWarmMirrorStage4AndCleanup(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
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

	runner := &CLIRunner{
		DevMapBin:     devmapBin,
		DCVerifyBin:   writeFakeDCVerify(t, ""),
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
		Cache:         cacheMgr,
		SnapshotCache: snapCache,
	}

	const (
		workers   = 4
		installID = int64(4303)
		owner     = "acme"
		repo      = "concurrent-warm-mirror"
	)

	startCh := make(chan struct{})
	var readyWG sync.WaitGroup
	var doneWG sync.WaitGroup
	errs := make([]error, workers)

	for i := 0; i < workers; i++ {
		readyWG.Add(1)
		doneWG.Add(1)
		go func(workerID int) {
			defer doneWG.Done()
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
			defer cancel()

			req := RunRequest{
				InstallationID: installID,
				Owner:          owner,
				Repo:           repo,
				CloneURL:       fx.cloneURL,
				BaseRef:        "main",
				BaseSHA:        baseSHA,
				HeadSHA:        headSHA,
				PullNumber:     100 + workerID,
				EventType:      "pull_request",
				Siblings: []SiblingPR{
					{Number: 201, BaseSHA: baseSHA, HeadSHA: sibConflictSHA},
					{Number: 202, BaseSHA: baseSHA, HeadSHA: sibDisjointSHA},
				},
			}

			checkout, err := runner.prepareCheckout(ctx, req)
			if err != nil {
				readyWG.Done()
				errs[workerID] = fmt.Errorf("worker %d prepareCheckout: %w", workerID, err)
				return
			}
			defer checkout.cleanup()

			// Synchronize all 4 workers so Stage 4 base checkout creation and
			// devmap execution run simultaneously against the shared warm mirror.
			readyWG.Done()
			<-startCh

			plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req, DedupReport{})
			if plan == nil {
				errs[workerID] = fmt.Errorf("worker %d: nil Stage 4 plan", workerID)
				return
			}
			if !plan.Verified || plan.Status != "conflicts" {
				errs[workerID] = fmt.Errorf("worker %d: degraded Stage 4 plan: status=%q verified=%v reason=%q",
					workerID, plan.Status, plan.Verified, plan.DegradedReason)
				return
			}
		}(i)
	}

	readyWG.Wait()
	close(startCh)
	doneWG.Wait()

	for _, err := range errs {
		if err != nil {
			t.Fatal(err)
		}
	}

	mirrorDir := filepath.Join(cacheRoot, "repos", repoTenantKey(installID, owner, repo), "mirror.git")
	if afterNames := listMirrorWorktreeNames(t, mirrorDir); len(afterNames) != 0 {
		t.Fatalf("expected empty mirror.git/worktrees/ after 4 concurrent workers cleaned up, found %v", afterNames)
	}
}
