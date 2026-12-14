package components

import (
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"sort"
	"strings"
	"sync/atomic"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
)

const (
	// minRetainedReleases guarantees offline rollback always has at least the
	// active release and the immediately preceding release on disk.
	minRetainedReleases = 2
	// defaultRetainedReleases bounds disk usage while keeping a short history.
	defaultRetainedReleases = 3
)

var releaseSeq atomic.Uint64

// ReleasesDir returns the directory holding versioned release trees under prefix:
// <prefix>/releases.
func ReleasesDir(prefix string) string {
	return filepath.Join(prefix, "releases")
}

// ReleaseDir returns the root directory for a specific release ID:
// <prefix>/releases/<releaseID>.
func ReleaseDir(prefix, releaseID string) string {
	return filepath.Join(ReleasesDir(prefix), releaseID)
}

// ReleaseBinDir returns the bin directory for a specific release ID:
// <prefix>/releases/<releaseID>/bin.
func ReleaseBinDir(prefix, releaseID string) string {
	return filepath.Join(ReleaseDir(prefix, releaseID), "bin")
}

// CurrentLink returns the active release pointer path: <prefix>/current.
func CurrentLink(prefix string) string {
	return filepath.Join(prefix, "current")
}

// ActiveBinDir returns the authoritative active bin directory:
// <prefix>/current/bin.
func ActiveBinDir(prefix string) string {
	return filepath.Join(CurrentLink(prefix), "bin")
}

// NewReleaseID produces a unique, lexically sortable release identifier.
func NewReleaseID() string {
	v := strings.TrimSpace(version.Version)
	if v == "" {
		v = "dev"
	}
	v = sanitizeReleaseFragment(v)
	ts := time.Now().UTC().Format("20060102T150405.000000000Z")
	seq := releaseSeq.Add(1)
	return fmt.Sprintf("v%s-%s-%d", v, ts, seq)
}

func sanitizeReleaseFragment(s string) string {
	var b strings.Builder
	for _, r := range s {
		if (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || r == '.' || r == '_' || r == '-' {
			b.WriteRune(r)
		} else {
			b.WriteByte('-')
		}
	}
	if b.Len() == 0 {
		return "dev"
	}
	return b.String()
}

// StageRelease creates <prefix>/releases/<releaseID>/bin and carries forward
// any existing binaries and symlinks from <prefix>/current/bin so partial
// component installs do not lose sibling binaries already active in current.
func StageRelease(prefix, releaseID string) (string, error) {
	binDir := ReleaseBinDir(prefix, releaseID)
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		return "", fmt.Errorf("create staged release bin dir: %w", err)
	}
	prevBin := ActiveBinDir(prefix)
	if err := carryForwardBinDir(prevBin, binDir); err != nil {
		_ = os.RemoveAll(ReleaseDir(prefix, releaseID))
		return "", fmt.Errorf("carry forward active release binaries: %w", err)
	}
	return binDir, nil
}

// carryForwardBinDir copies regular files and symlinks from srcDir into dstDir.
// A missing srcDir is a fresh install and succeeds with no work.
func carryForwardBinDir(srcDir, dstDir string) error {
	entries, err := os.ReadDir(srcDir)
	if err != nil {
		if os.IsNotExist(err) {
			return nil
		}
		return err
	}
	for _, entry := range entries {
		name := entry.Name()
		if strings.Contains(name, asideMarker) || strings.HasPrefix(name, ".tmp-") {
			continue
		}
		srcPath := filepath.Join(srcDir, name)
		dstPath := filepath.Join(dstDir, name)
		info, err := os.Lstat(srcPath)
		if err != nil {
			return err
		}
		if info.IsDir() && info.Mode()&os.ModeSymlink == 0 {
			continue
		}
		if info.Mode()&os.ModeSymlink != 0 {
			target, err := os.Readlink(srcPath)
			if err != nil {
				return err
			}
			if err := os.Symlink(target, dstPath); err != nil {
				return err
			}
			continue
		}
		if info.Mode().IsRegular() {
			if err := installAtomic(srcPath, dstPath); err != nil {
				return err
			}
		}
	}
	return nil
}

// CurrentReleaseID returns the release directory name currently pointed to by
// <prefix>/current, or "" if no active pointer exists.
func CurrentReleaseID(prefix string) string {
	link := CurrentLink(prefix)
	resolved, err := filepath.EvalSymlinks(link)
	if err != nil {
		return ""
	}
	releasesRoot := ReleasesDir(prefix)
	if resolvedRoot, err := filepath.EvalSymlinks(releasesRoot); err == nil {
		releasesRoot = resolvedRoot
	}
	rel, err := filepath.Rel(releasesRoot, resolved)
	if err != nil || rel == "." || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		return ""
	}
	if strings.ContainsRune(rel, filepath.Separator) {
		return ""
	}
	return rel
}

// ListReleases returns verified release IDs under <prefix>/releases sorted
// newest first (by directory modtime, breaking ties lexically descending).
func ListReleases(prefix string) ([]string, error) {
	entries, err := os.ReadDir(ReleasesDir(prefix))
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, err
	}
	type item struct {
		name    string
		modTime time.Time
	}
	var items []item
	for _, e := range entries {
		if !e.IsDir() || strings.HasPrefix(e.Name(), ".") {
			continue
		}
		if st, err := os.Stat(ReleaseBinDir(prefix, e.Name())); err != nil || !st.IsDir() {
			continue
		}
		info, err := e.Info()
		var mt time.Time
		if err == nil {
			mt = info.ModTime()
		}
		items = append(items, item{name: e.Name(), modTime: mt})
	}
	sort.Slice(items, func(i, j int) bool {
		if !items[i].modTime.Equal(items[j].modTime) {
			return items[i].modTime.After(items[j].modTime)
		}
		return items[i].name > items[j].name
	})
	out := make([]string, 0, len(items))
	for _, it := range items {
		out = append(out, it.name)
	}
	return out, nil
}

// PruneReleases removes old release directories under <prefix>/releases while
// retaining at least max(keepCount, minRetainedReleases) newest releases and
// never removing any ID in pinnedIDs.
func PruneReleases(prefix string, keepCount int, pinnedIDs ...string) ([]string, error) {
	if keepCount < minRetainedReleases {
		keepCount = minRetainedReleases
	}
	all, err := ListReleases(prefix)
	if err != nil {
		return nil, err
	}
	keep := map[string]bool{}
	for _, id := range pinnedIDs {
		if strings.TrimSpace(id) != "" {
			keep[id] = true
		}
	}
	for i, id := range all {
		if i < keepCount {
			keep[id] = true
		}
	}
	var pruned []string
	for _, id := range all {
		if keep[id] {
			continue
		}
		if err := os.RemoveAll(ReleaseDir(prefix, id)); err != nil {
			return pruned, fmt.Errorf("prune release %s: %w", id, err)
		}
		pruned = append(pruned, id)
	}
	return pruned, nil
}

// LegacyCopy describes a conflicting older binary found in a legacy bin dir.
type LegacyCopy struct {
	Name string `json:"name"`
	Path string `json:"path"`
	Dir  string `json:"dir"`
}

// LegacyBinDirs returns the legacy directories where DevCouncil, Cargo, Go,
// and Waylode previously placed binaries.
func LegacyBinDirs(home string) []string {
	if strings.TrimSpace(home) == "" {
		var err error
		home, err = os.UserHomeDir()
		if err != nil || home == "" {
			return nil
		}
	}
	dirs := []string{
		filepath.Join(home, ".local", "bin"),
		filepath.Join(home, ".cargo", "bin"),
		filepath.Join(home, "go", "bin"),
	}
	switch runtime.GOOS {
	case "darwin":
		dirs = append(dirs, filepath.Join(home, "Library", "Application Support", "com.gitpulse.app", "bin"))
	case "windows":
		if appData := strings.TrimSpace(os.Getenv("APPDATA")); appData != "" {
			dirs = append(dirs, filepath.Join(appData, "com.gitpulse.app", "bin"))
		} else {
			dirs = append(dirs, filepath.Join(home, "AppData", "Roaming", "com.gitpulse.app", "bin"))
		}
	default:
		if xdg := strings.TrimSpace(os.Getenv("XDG_DATA_HOME")); xdg != "" {
			dirs = append(dirs, filepath.Join(xdg, "com.gitpulse.app", "bin"))
		} else {
			dirs = append(dirs, filepath.Join(home, ".local", "share", "com.gitpulse.app", "bin"))
		}
	}
	return dirs
}

// DetectLegacyBinaries scans legacy bin directories for copies of names that
// are distinct from activeBinDir.
func DetectLegacyBinaries(activeBinDir string, names []string, home string) []LegacyCopy {
	var found []LegacyCopy
	seen := map[string]bool{}
	for _, dir := range LegacyBinDirs(home) {
		for _, name := range names {
			candidate := filepath.Join(dir, name)
			info, err := os.Lstat(candidate)
			if err != nil || (info.IsDir() && info.Mode()&os.ModeSymlink == 0) {
				continue
			}
			active := filepath.Join(activeBinDir, name)
			if samePath(candidate, active) {
				continue
			}
			clean := filepath.Clean(candidate)
			if seen[clean] {
				continue
			}
			seen[clean] = true
			found = append(found, LegacyCopy{
				Name: name,
				Path: clean,
				Dir:  dir,
			})
		}
	}
	return found
}

// CleanLegacyBinaries removes detected legacy copies and returns the paths removed.
func CleanLegacyBinaries(copies []LegacyCopy, dryRun bool) ([]string, error) {
	var removed []string
	for _, c := range copies {
		if dryRun {
			removed = append(removed, c.Path)
			continue
		}
		if err := os.Remove(c.Path); err != nil && !os.IsNotExist(err) {
			return removed, fmt.Errorf("remove legacy binary %s: %w", c.Path, err)
		}
		removed = append(removed, c.Path)
	}
	return removed, nil
}

// recordReleaseHistory prepends releaseID to history, de-duplicating and
// bounding the slice length.
func recordReleaseHistory(history []string, releaseID string) []string {
	if releaseID == "" {
		return history
	}
	out := make([]string, 0, len(history)+1)
	out = append(out, releaseID)
	for _, id := range history {
		if id == "" || id == releaseID || slices.Contains(out, id) {
			continue
		}
		out = append(out, id)
		if len(out) >= 16 {
			break
		}
	}
	return out
}
