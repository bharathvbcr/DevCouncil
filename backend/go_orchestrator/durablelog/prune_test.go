package durablelog

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

func put(t *testing.T, dir, name string, size int, age time.Duration, now time.Time) {
	t.Helper()
	p := filepath.Join(dir, name)
	if err := os.WriteFile(p, make([]byte, size), 0o600); err != nil {
		t.Fatal(err)
	}
	m := now.Add(-age)
	if err := os.Chtimes(p, m, m); err != nil {
		t.Fatal(err)
	}
}

func exists(dir, name string) bool { _, err := os.Lstat(filepath.Join(dir, name)); return err == nil }

func TestPruneByAge(t *testing.T) {
	dir, now := t.TempDir(), time.Now()
	put(t, dir, "devcouncil.2026-01-01T000000Z.log", 10, 8*24*time.Hour, now)
	put(t, dir, "devcouncil.2026-01-05T000000Z.log", 10, 6*24*time.Hour, now)
	put(t, dir, "devcouncil-hook.2026-01-01T000000Z.log", 10, 9*24*time.Hour, now)
	sum, err := Prune(dir, []string{"devcouncil", "devcouncil-hook"}, now, Policy{})
	if err != nil {
		t.Fatal(err)
	}
	if exists(dir, "devcouncil.2026-01-01T000000Z.log") || exists(dir, "devcouncil-hook.2026-01-01T000000Z.log") {
		t.Error("archives older than 7 days survived")
	}
	if !exists(dir, "devcouncil.2026-01-05T000000Z.log") {
		t.Error("a 6-day-old archive was removed")
	}
	if len(sum.Removed) != 2 || sum.Examined != 3 {
		t.Errorf("summary = %+v", sum)
	}
}

func TestPruneDirectoryCapRemovesOldestFirst(t *testing.T) {
	dir, now := t.TempDir(), time.Now()
	put(t, dir, "devcouncil.2026-01-01T000000Z.log", 40, 3*time.Hour, now)
	put(t, dir, "devcouncil.2026-01-02T000000Z.log", 40, 2*time.Hour, now)
	put(t, dir, "devcouncil.2026-01-03T000000Z.log", 40, time.Hour, now)
	if _, err := Prune(dir, []string{"devcouncil"}, now, Policy{MaxDirBytes: 90}); err != nil {
		t.Fatal(err)
	}
	if exists(dir, "devcouncil.2026-01-01T000000Z.log") || !exists(dir, "devcouncil.2026-01-02T000000Z.log") || !exists(dir, "devcouncil.2026-01-03T000000Z.log") {
		t.Error("the cap must remove the single oldest archive and stop")
	}
}

func TestPruneNeverTouchesSymlinksForeignStemsLiveFilesOrTheDir(t *testing.T) {
	dir, now := t.TempDir(), time.Now()
	outside := t.TempDir()
	victim := filepath.Join(outside, "victim.log")
	if err := os.WriteFile(victim, []byte("precious"), 0o600); err != nil {
		t.Fatal(err)
	}
	old := now.Add(-30 * 24 * time.Hour)
	_ = os.Chtimes(victim, old, old)
	link := "devcouncil.2026-01-01T000000Z.log"
	if err := os.Symlink(victim, filepath.Join(dir, link)); err != nil {
		t.Skip("symlinks unavailable:", err)
	}
	foreign := []string{"devmap.log", "devmap.2026-01-01T000000Z.log", "devmapx.2026-01-01T000000Z.log", "manvi.2026-01-01T000000Z.log", "devcouncil.log", "devcouncil.log.lock", "notes.txt"}
	for _, f := range foreign {
		put(t, dir, f, 10, 30*24*time.Hour, now)
	}
	sum, err := Prune(dir, []string{"devcouncil", "devcouncil-hook"}, now, Policy{MaxDirBytes: 1})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(victim); err != nil {
		t.Error("the symlink target was removed")
	}
	for _, f := range foreign {
		if !exists(dir, f) {
			t.Errorf("%s was removed", f)
		}
	}
	if len(sum.Removed) != 0 {
		t.Errorf("removed %v", sum.Removed)
	}
	if _, err := os.Stat(dir); err != nil {
		t.Error("the directory is gone")
	}
	if _, err := Prune(filepath.Join(dir, "missing"), []string{"devcouncil"}, now, Policy{}); err != nil {
		t.Errorf("missing dir: %v", err)
	}
}

func TestOnlyAPruningLoggerPrunes(t *testing.T) {
	for _, prune := range []bool{false, true} {
		dir := t.TempDir()
		now := time.Now()
		put(t, dir, "devcouncil.2026-01-01T000000Z.log", 10, 20*24*time.Hour, now)
		put(t, dir, "devmap.2026-01-01T000000Z.log", 10, 20*24*time.Hour, now)
		o := opts(dir, newClock(now))
		o.Prune = prune
		o.Lazy = true
		l, _ := Open(o)
		l.Slog().Info("x")
		closeLog(t, l)
		if prune {
			waitFor(t, func() bool { return !exists(dir, "devcouncil.2026-01-01T000000Z.log") })
		} else {
			time.Sleep(100 * time.Millisecond)
			if !exists(dir, "devcouncil.2026-01-01T000000Z.log") {
				t.Error("a logger without Prune pruned")
			}
		}
		if !exists(dir, "devmap.2026-01-01T000000Z.log") {
			t.Error("a foreign stem was pruned")
		}
	}
}
