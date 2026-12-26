package repocache

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"sync"
	"testing"
	"time"
)

func initBareMirrorWithCommit(t *testing.T, mirrorDir string) string {
	t.Helper()
	ctx := context.Background()
	env := StartupNoAuthGitEnv()

	srcDir := t.TempDir()
	mustGit := func(dir string, args ...string) string {
		t.Helper()
		out, err := RunHardenedGit(ctx, dir, env, args...)
		if err != nil {
			t.Fatalf("git %v in %s failed: %v", args, dir, err)
		}
		return out
	}

	mustGit(srcDir, "init", "--quiet")
	mustGit(srcDir, "config", "user.name", "Test User")
	mustGit(srcDir, "config", "user.email", "test@example.com")
	if err := os.WriteFile(filepath.Join(srcDir, "main.txt"), []byte("hello\n"), 0o600); err != nil {
		t.Fatalf("write main.txt: %v", err)
	}
	mustGit(srcDir, "add", "main.txt")
	mustGit(srcDir, "commit", "-m", "initial")
	headSHA := mustGit(srcDir, "rev-parse", "HEAD")

	if err := os.MkdirAll(mirrorDir, 0o700); err != nil {
		t.Fatalf("mkdir mirrorDir: %v", err)
	}
	mustGit(mirrorDir, "init", "--bare", "--quiet")
	if _, err := runLocalMirrorGit(ctx, mirrorDir, env, "fetch", "--no-tags", srcDir, headSHA); err != nil {
		t.Fatalf("fetch commit into bare mirror: %v", err)
	}
	return headSHA
}

func TestRepoLeaseWorktreeLifecycleConcurrent(t *testing.T) {
	mgr, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  t.TempDir(),
		MaxMirrors: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}

	seedLease, err := mgr.AcquireRepo(42, "acme", "demo")
	if err != nil {
		t.Fatalf("AcquireRepo: %v", err)
	}
	mirrorDir := seedLease.MirrorDir()
	headSHA := initBareMirrorWithCommit(t, mirrorDir)
	seedLease.Release()

	// Validation on nil/released lease.
	var nilLease *RepoLease
	if err := nilLease.AddDetachedWorktree(context.Background(), nil, t.TempDir(), headSHA); err == nil {
		t.Fatalf("expected error on nil lease AddDetachedWorktree")
	}
	if err := seedLease.RemoveWorktree(context.Background(), nil, t.TempDir()); err == nil {
		t.Fatalf("expected error on released lease RemoveWorktree")
	}
	if err := seedLease.PruneWorktrees(context.Background(), nil); err == nil {
		t.Fatalf("expected error on released lease PruneWorktrees")
	}

	const workers = 6
	const iterations = 4
	start := make(chan struct{})
	errCh := make(chan error, workers*iterations)

	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func(workerID int) {
			defer wg.Done()
			<-start
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			env := StartupNoAuthGitEnv()

			for iter := 0; iter < iterations; iter++ {
				lease, err := mgr.AcquireRepo(42, "acme", "demo")
				if err != nil {
					errCh <- fmt.Errorf("worker %d iter %d acquire: %w", workerID, iter, err)
					return
				}
				workDir := t.TempDir()
				wtDir := filepath.Join(workDir, fmt.Sprintf("base-worktree-w%d-i%d", workerID, iter))
				if err := lease.AddDetachedWorktree(ctx, env, wtDir, headSHA); err != nil {
					lease.Release()
					errCh <- fmt.Errorf("worker %d iter %d add worktree: %w", workerID, iter, err)
					return
				}
				gotHead, err := RunHardenedGit(ctx, wtDir, env, "rev-parse", "HEAD")
				if err != nil || gotHead != headSHA {
					_ = lease.RemoveWorktree(ctx, env, wtDir)
					_ = os.RemoveAll(workDir)
					_ = lease.PruneWorktrees(ctx, env)
					lease.Release()
					errCh <- fmt.Errorf("worker %d iter %d rev-parse HEAD = %q (err=%v), want %q", workerID, iter, gotHead, err, headSHA)
					return
				}
				if iter%2 == 0 {
					if err := lease.RemoveWorktree(ctx, env, wtDir); err != nil {
						_ = os.RemoveAll(workDir)
						_ = lease.PruneWorktrees(ctx, env)
						lease.Release()
						errCh <- fmt.Errorf("worker %d iter %d remove worktree: %w", workerID, iter, err)
						return
					}
				}
				// Always delete workDir before PruneWorktrees so even unremoved
				// worktrees are pruned cleanly.
				_ = os.RemoveAll(workDir)
				if err := lease.PruneWorktrees(ctx, env); err != nil {
					lease.Release()
					errCh <- fmt.Errorf("worker %d iter %d prune worktrees: %w", workerID, iter, err)
					return
				}
				lease.Release()
			}
		}(w)
	}

	close(start)
	wg.Wait()
	close(errCh)

	for err := range errCh {
		t.Error(err)
	}

	if entries, readErr := os.ReadDir(filepath.Join(mirrorDir, "worktrees")); readErr == nil && len(entries) != 0 {
		names := make([]string, 0, len(entries))
		for _, e := range entries {
			names = append(names, e.Name())
		}
		t.Fatalf("expected zero leftover entries in mirror.git/worktrees, got %d: %v", len(entries), names)
	}
}

func TestMirrorGitIsNotTheRepositorys(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("the planted git is a shell script")
	}
	repo := t.TempDir()
	if _, err := RunHardenedGit(t.Context(), repo, StartupNoAuthGitEnv(), "init", "--quiet"); err != nil {
		t.Fatal(err)
	}
	bin := filepath.Join(repo, "bin")
	if err := os.Mkdir(bin, 0o755); err != nil {
		t.Fatal(err)
	}
	// #nosec G306 -- an executable stand-in; the execute bit is the point.
	if err := os.WriteFile(filepath.Join(bin, "git"), []byte("#!/bin/sh\necho made up\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	got, err := RunHardenedGit(t.Context(), repo, StartupNoAuthGitEnv(), "rev-parse", "--is-inside-work-tree")
	if err != nil || got != "true" {
		t.Fatalf("git said %q (%v), want true", got, err)
	}
}

// A cleanup that waited for the mirror lock past its own deadline still
// removes the worktree, so a long fetch by another worker leaks no entry.
func TestRepoLeaseCleanupOutlivesTheWaitForTheMirrorLock(t *testing.T) {
	mgr, err := NewRepoCacheManager(RepoCacheConfig{CacheRoot: t.TempDir(), MaxMirrors: 4})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	lease, err := mgr.AcquireRepo(43, "acme", "demo")
	if err != nil {
		t.Fatalf("AcquireRepo: %v", err)
	}
	defer lease.Release()
	headSHA := initBareMirrorWithCommit(t, lease.MirrorDir())
	worktreeDir := filepath.Join(t.TempDir(), "leased")
	if err := lease.AddDetachedWorktree(context.Background(), nil, worktreeDir, headSHA); err != nil {
		t.Fatalf("AddDetachedWorktree: %v", err)
	}

	lease.Lock()
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	removed := make(chan error, 1)
	go func() { removed <- lease.RemoveWorktree(ctx, nil, worktreeDir) }()
	<-ctx.Done()
	lease.Unlock()

	if err := <-removed; err != nil {
		t.Fatalf("RemoveWorktree after the deadline passed: %v", err)
	}
	if _, err := os.Stat(worktreeDir); !os.IsNotExist(err) {
		t.Fatalf("worktree survived cleanup: %v", err)
	}
	if err := lease.PruneWorktrees(ctx, nil); err != nil {
		t.Fatalf("PruneWorktrees with a done context: %v", err)
	}
}
