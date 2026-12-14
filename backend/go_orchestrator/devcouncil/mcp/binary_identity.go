package mcp

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

// binaryIdentity snapshots both the symlink-preserving launch path (from
// os.Args[0]) and the resolved executable path (from os.Executable()) so that
// both in-place replacements and Linux symlink-flip upgrades are detected.
type binaryIdentity struct {
	launchPath   string
	launchTarget string
	launchSize   int64
	launchMod    time.Time
	launchOK     bool

	exePath   string
	exeTarget string
	exeSize   int64
	exeMod    time.Time
	exeOK     bool

	known bool
}

var (
	initialLaunchOnce sync.Once
	initialLaunchPath string
)

// resolveInitialLaunchPath resolves os.Args[0] without dereferencing symlinks.
// It is resolved once at startup so later working-directory changes do not
// drift a relative argv[0].
func resolveInitialLaunchPath() string {
	initialLaunchOnce.Do(func() {
		initialLaunchPath = resolveLaunchPathFrom(os.Args, os.Executable)
	})
	return initialLaunchPath
}

func resolveLaunchPathFrom(args []string, exeFn func() (string, error)) string {
	if len(args) == 0 || strings.TrimSpace(args[0]) == "" {
		return ""
	}
	raw := args[0]
	var candidate string
	if strings.ContainsRune(raw, filepath.Separator) || strings.ContainsRune(raw, '/') {
		abs, err := filepath.Abs(raw)
		if err != nil {
			return ""
		}
		candidate = abs
	} else {
		found, err := exec.LookPath(raw)
		if err != nil {
			return ""
		}
		abs, err := filepath.Abs(found)
		if err != nil {
			return ""
		}
		candidate = abs
	}
	// Only watch argv[0] when it actually resolves to the same canonical file
	// as os.Executable() at startup; a synthetic argv[0] must not cause false
	// refusals.
	candTarget, err := filepath.EvalSymlinks(candidate)
	if err != nil {
		return ""
	}
	exe, err := exeFn()
	if err != nil {
		return candidate
	}
	exeTarget, err := filepath.EvalSymlinks(exe)
	if err != nil {
		return candidate
	}
	if candTarget != exeTarget {
		return ""
	}
	return candidate
}

func currentBinaryIdentity() binaryIdentity {
	exe, _ := os.Executable()
	return identityForPaths(resolveInitialLaunchPath(), exe)
}

func identityForPaths(launchPath, exePath string) binaryIdentity {
	var id binaryIdentity
	if launchPath != "" {
		id.launchPath = launchPath
		if target, err := filepath.EvalSymlinks(launchPath); err == nil {
			if info, err := os.Stat(launchPath); err == nil {
				id.launchTarget = target
				id.launchSize = info.Size()
				id.launchMod = info.ModTime()
				id.launchOK = true
			}
		}
	}
	if exePath != "" {
		id.exePath = exePath
		if target, err := filepath.EvalSymlinks(exePath); err == nil {
			if info, err := os.Stat(exePath); err == nil {
				id.exeTarget = target
				id.exeSize = info.Size()
				id.exeMod = info.ModTime()
				id.exeOK = true
			}
		}
	}
	id.known = id.launchOK || id.exeOK
	return id
}

// shouldRefuseForNewBinary returns true when the binary identity has changed
// since startup. Two undeterminable identities (!known) never trigger a
// refusal, matching devmap-serve's policy.
func shouldRefuseForNewBinary(started, current binaryIdentity) bool {
	if !started.known && !current.known {
		return false
	}
	if started.launchOK != current.launchOK {
		return true
	}
	if started.launchOK {
		if started.launchTarget != current.launchTarget ||
			started.launchSize != current.launchSize ||
			!started.launchMod.Equal(current.launchMod) {
			return true
		}
	}
	if started.exeOK != current.exeOK {
		return true
	}
	if started.exeOK {
		if started.exeTarget != current.exeTarget ||
			started.exeSize != current.exeSize ||
			!started.exeMod.Equal(current.exeMod) {
			return true
		}
	}
	return false
}

func (id binaryIdentity) displayExecutable() string {
	if id.launchPath != "" {
		return id.launchPath
	}
	if id.exePath != "" {
		return id.exePath
	}
	return "the devcouncil executable"
}

func binaryReplacedMessage(started binaryIdentity) string {
	return fmt.Sprintf(
		"binary_replaced: %s changed on disk after this DevCouncil MCP server (pid %d) started, "+
			"so its answers would come from the binary that was replaced. "+
			"Restart the MCP host, or reconnect its devcouncil server, to load the installed binary.",
		started.displayExecutable(),
		os.Getpid(),
	)
}
