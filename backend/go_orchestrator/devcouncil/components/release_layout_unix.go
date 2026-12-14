//go:build !windows

package components

import (
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"time"
)

// ActivateRelease atomically points <prefix>/current at releases/<releaseID>
// by creating a sibling temporary symlink and renaming it over <prefix>/current.
func ActivateRelease(prefix, releaseID string) error {
	targetDir := ReleaseDir(prefix, releaseID)
	if info, err := os.Stat(filepath.Join(targetDir, "bin")); err != nil || !info.IsDir() {
		return fmt.Errorf("cannot activate release %s: missing bin directory", releaseID)
	}
	linkPath := CurrentLink(prefix)
	if info, err := os.Lstat(linkPath); err == nil {
		if info.IsDir() && info.Mode()&os.ModeSymlink == 0 {
			return fmt.Errorf("refusing to replace %s: it is a regular directory, not a symlink", linkPath)
		}
	}
	relTarget := filepath.Join("releases", releaseID)
	tmpLink := filepath.Join(prefix, ".current.tmp-"+strconv.FormatInt(time.Now().UnixNano(), 10)+"-"+strconv.Itoa(os.Getpid()))
	_ = os.Remove(tmpLink)
	if err := os.Symlink(relTarget, tmpLink); err != nil {
		return fmt.Errorf("create temporary release symlink: %w", err)
	}
	if err := os.Rename(tmpLink, linkPath); err != nil {
		_ = os.Remove(tmpLink)
		return fmt.Errorf("atomically switch %s -> %s: %w", linkPath, relTarget, err)
	}
	return nil
}
