package proc

import (
	"os"
	"path/filepath"
	"strings"
)

// CargoTargetDir is where a cargo build run in workspace puts its output: the
// workspace's own target/ unless CARGO_TARGET_DIR moves it. A relative value
// is resolved against workspace, as cargo resolves it against the directory it
// runs in. Lanes export CARGO_TARGET_DIR (one target directory per lane), so
// anything that reads, locks or installs cargo's output asks here rather than
// joining "target" itself: a reader that assumed <workspace>/target found
// nothing, or a stale binary, after a build that had succeeded elsewhere.
// A build.target-dir set in a cargo config file is not consulted.
func CargoTargetDir(workspace string) string {
	if v := strings.TrimSpace(os.Getenv("CARGO_TARGET_DIR")); v != "" {
		if filepath.IsAbs(v) {
			return v
		}
		return filepath.Join(workspace, v)
	}
	return filepath.Join(workspace, "target")
}
