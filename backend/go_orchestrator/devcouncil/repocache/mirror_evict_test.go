package repocache

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"
)

func newTestManager(t testing.TB, maxMirrors int) *RepoCacheManager {
	t.Helper()
	m, err := NewRepoCacheManager(RepoCacheConfig{CacheRoot: t.TempDir(), MaxMirrors: maxMirrors})
	if err != nil {
		t.Fatal(err)
	}
	return m
}

func TestEvictionSparesMirrorPinnedAfterSelection(t *testing.T) {
	m := newTestManager(t, 1)
	old, err := m.AcquireRepo(1, "acme", "old")
	if err != nil {
		t.Fatal(err)
	}
	initBareMirrorWithCommit(t, old.MirrorDir())
	old.Release()

	// Over the limit, "old" is chosen for eviction; before its files are
	// deleted, another job pins and fills the same tenant.
	m.mu.Lock()
	m.mirrors["other"] = &mirrorEntry{tenantKey: "other", repoDir: filepath.Join(m.root, "repos", "other"), pins: 1, lastUsed: time.Now()}
	evicted := m.evictMirrorsLocked()
	m.mu.Unlock()
	if len(evicted) != 1 {
		t.Fatalf("evicted %d mirrors, want 1", len(evicted))
	}
	lease, err := m.AcquireRepo(1, "acme", "old")
	if err != nil {
		t.Fatal(err)
	}
	defer lease.Release()
	if err := os.MkdirAll(lease.MirrorDir(), 0o700); err != nil {
		t.Fatal(err)
	}
	m.cleanupEvictedMirrors(evicted)
	if _, err := os.Stat(lease.MirrorDir()); err != nil {
		t.Fatalf("eviction deleted a pinned mirror: %v", err)
	}
	if left, _ := os.ReadDir(filepath.Join(m.root, "trash")); len(left) != 0 {
		t.Fatalf("%d evicted directories were not deleted", len(left))
	}
}

func TestJanitorSparesTenantPinnedDuringScan(t *testing.T) {
	m := newTestManager(t, 0)
	for i := range 60 {
		tenant := TenantKey(1, "acme", "race")
		dir := filepath.Join(m.root, "repos", tenant)
		// Many files widen the window in which the orphan is being deleted.
		for j := range 20 {
			if err := os.MkdirAll(filepath.Join(dir, fmt.Sprint(j)), 0o700); err != nil {
				t.Fatal(err)
			}
		}
		var wg sync.WaitGroup
		wg.Go(func() { _ = m.RunJanitor(context.Background()) })
		time.Sleep(time.Duration(i%30) * 10 * time.Microsecond)
		lease, err := m.AcquireRepo(1, "acme", "race")
		if err != nil {
			t.Fatal(err)
		}
		mkErr := os.MkdirAll(lease.MirrorDir(), 0o700)
		wg.Wait()
		if _, err := os.Stat(lease.MirrorDir()); mkErr != nil || err != nil {
			t.Fatalf("iteration %d: janitor deleted a pinned tenant (mkdir %v, stat %v)", i, mkErr, err)
		}
		_ = os.RemoveAll(dir)
		lease.Release()
	}
}

func TestManagerStartupClearsTrash(t *testing.T) {
	root := t.TempDir()
	left := filepath.Join(root, "trash", "evicted-1", "tenant")
	if err := os.MkdirAll(left, 0o700); err != nil {
		t.Fatal(err)
	}
	if _, err := NewRepoCacheManager(RepoCacheConfig{CacheRoot: root}); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(left); !os.IsNotExist(err) {
		t.Fatalf("leftover trash was not removed (stat err %v)", err)
	}
}
