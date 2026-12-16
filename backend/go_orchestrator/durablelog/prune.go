package durablelog

import (
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"sync"
	"time"
)

// Policy bounds what Prune keeps. Zero fields take the package defaults.
type Policy struct {
	RetentionDays int
	MaxDirBytes   int64
}

// Summary reports what a Prune pass saw and removed.
type Summary struct {
	Examined     int      // owned archives considered
	Removed      []string // file names removed
	RemovedBytes int64
	KeptBytes    int64 // owned archive bytes left
}

var archiveRE = sync.OnceValue(func() *regexp.Regexp {
	return regexp.MustCompile(`^(.+?)\.(\d{4}-\d{2}-\d{2}T\d{6}Z)(?:\.(\d+))?\.log$`)
})

// Prune removes owned archives (<stem>.<timestamp>[.n].log) whose mtime is
// more than RetentionDays before now, then the oldest owned archives until the
// owned archives total at most MaxDirBytes. Only regular files are considered
// (a symlink is never followed, so its target survives), only stems in
// ownedStems are touched, live files, lock sidecars, other tools' files and the
// directory itself are never removed. A missing dir is not an error.
func Prune(dir string, ownedStems []string, now time.Time, policy Policy) (Summary, error) {
	var sum Summary
	if policy.RetentionDays <= 0 {
		policy.RetentionDays = DefaultRetentionDays
	}
	if policy.MaxDirBytes <= 0 {
		policy.MaxDirBytes = DefaultMaxDirBytes
	}
	owned := map[string]bool{}
	for _, s := range ownedStems {
		owned[s] = true
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			return sum, nil
		}
		return sum, err
	}
	type arc struct {
		name string
		size int64
		mod  time.Time
	}
	var arcs []arc
	for _, e := range entries {
		if !e.Type().IsRegular() {
			continue
		}
		m := archiveRE().FindStringSubmatch(e.Name())
		if m == nil || !owned[m[1]] {
			continue
		}
		info, err := e.Info()
		if err != nil || !info.Mode().IsRegular() {
			continue
		}
		arcs = append(arcs, arc{e.Name(), info.Size(), info.ModTime()})
	}
	sum.Examined = len(arcs)
	sort.Slice(arcs, func(i, j int) bool {
		if !arcs[i].mod.Equal(arcs[j].mod) {
			return arcs[i].mod.Before(arcs[j].mod)
		}
		return arcs[i].name < arcs[j].name
	})
	cutoff := now.Add(-time.Duration(policy.RetentionDays) * 24 * time.Hour)
	var total int64
	for _, a := range arcs {
		total += a.size
	}
	var firstErr error
	for _, a := range arcs {
		if !a.mod.Before(cutoff) && total <= policy.MaxDirBytes {
			continue
		}
		if err := os.Remove(filepath.Join(dir, a.name)); err != nil && !errors.Is(err, fs.ErrNotExist) {
			if firstErr == nil {
				firstErr = err
			}
			continue
		}
		total -= a.size
		sum.Removed = append(sum.Removed, a.name)
		sum.RemovedBytes += a.size
	}
	sum.KeptBytes = total
	return sum, firstErr
}
