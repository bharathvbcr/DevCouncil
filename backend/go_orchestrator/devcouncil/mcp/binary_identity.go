package mcp

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"time"
)

type fileFingerprint struct {
	size    int64
	modTime time.Time
}

// binaryIdentity snapshots both the resolved executable from os.Executable()
// and the symlink-preserving launch path from os.Args[0] at server startup.
type binaryIdentity struct {
	resolvedPath string
	resolvedFP   *fileFingerprint
	launchPath   string
	launchTarget string
	launchFP     *fileFingerprint
}

func (b *binaryIdentity) isKnown() bool {
	if b == nil {
		return false
	}
	return b.resolvedFP != nil || b.launchPath != ""
}

func (b *binaryIdentity) displayPath() string {
	if b != nil {
		if b.launchPath != "" {
			return b.launchPath
		}
		if b.resolvedPath != "" {
			return b.resolvedPath
		}
	}
	return "the devcouncil executable"
}

func statFingerprint(path string) *fileFingerprint {
	if path == "" {
		return nil
	}
	info, err := os.Stat(path)
	if err != nil {
		return nil
	}
	return &fileFingerprint{
		size:    info.Size(),
		modTime: info.ModTime(),
	}
}

func sameFingerprint(a, b *fileFingerprint) bool {
	if a == nil && b == nil {
		return true
	}
	if a == nil || b == nil {
		return false
	}
	return a.size == b.size && a.modTime.Equal(b.modTime)
}

func captureBinaryIdentityForPaths(resolvedPath, launchPath string) *binaryIdentity {
	id := &binaryIdentity{
		resolvedPath: resolvedPath,
		resolvedFP:   statFingerprint(resolvedPath),
		launchPath:   launchPath,
	}
	if launchPath != "" {
		if target, err := filepath.EvalSymlinks(launchPath); err == nil {
			if abs, err := filepath.Abs(target); err == nil {
				target = abs
			}
			id.launchTarget = target
		}
		id.launchFP = statFingerprint(launchPath)
	}
	return id
}

func captureBinaryIdentity() *binaryIdentity {
	resolved := ""
	if exe, err := os.Executable(); err == nil {
		if eval, err := filepath.EvalSymlinks(exe); err == nil {
			exe = eval
		}
		if abs, err := filepath.Abs(exe); err == nil {
			exe = abs
		}
		resolved = exe
	}
	cwd, _ := os.Getwd()
	argv0 := ""
	if len(os.Args) > 0 {
		argv0 = os.Args[0]
	}
	launch := resolveLaunchPath(argv0, cwd, os.Getenv("PATH"), resolved)
	return captureBinaryIdentityForPaths(resolved, launch)
}

func resolveLaunchPath(argv0, cwd, pathEnv, resolvedExe string) string {
	if argv0 == "" {
		return ""
	}
	var candidate string
	if strings.ContainsRune(argv0, os.PathSeparator) || (runtime.GOOS == "windows" && strings.ContainsRune(argv0, '/')) {
		if filepath.IsAbs(argv0) {
			candidate = filepath.Clean(argv0)
		} else if cwd != "" {
			candidate = filepath.Clean(filepath.Join(cwd, argv0))
		}
	} else {
		candidate = findOnPathPreservingSymlinks(argv0, pathEnv)
	}
	if candidate == "" {
		return ""
	}
	if resolvedExe != "" {
		eval, err := filepath.EvalSymlinks(candidate)
		if err != nil {
			return ""
		}
		if abs, err := filepath.Abs(eval); err == nil {
			eval = abs
		}
		if eval != resolvedExe {
			return ""
		}
	}
	return candidate
}

func findOnPathPreservingSymlinks(command, pathEnv string) string {
	for _, dir := range filepath.SplitList(pathEnv) {
		if dir == "" {
			continue
		}
		cand := filepath.Join(dir, command)
		if info, err := os.Stat(cand); err == nil && !info.IsDir() {
			if abs, err := filepath.Abs(cand); err == nil {
				return abs
			}
			return cand
		}
		if runtime.GOOS == "windows" && !strings.HasSuffix(strings.ToLower(command), ".exe") {
			withExe := filepath.Join(dir, command+".exe")
			if info, err := os.Stat(withExe); err == nil && !info.IsDir() {
				if abs, err := filepath.Abs(withExe); err == nil {
					return abs
				}
				return withExe
			}
		}
	}
	return ""
}

// changed re-probes the startup resolved path and launch symlink path to
// detect in-place overwrites, deletions, or symlink-flip upgrades.
func (b *binaryIdentity) changed() bool {
	if !b.isKnown() {
		return false
	}
	cur := captureBinaryIdentityForPaths(b.resolvedPath, b.launchPath)
	if !sameFingerprint(b.resolvedFP, cur.resolvedFP) {
		return true
	}
	if b.launchPath != "" {
		if b.launchTarget != cur.launchTarget || !sameFingerprint(b.launchFP, cur.launchFP) {
			return true
		}
	}
	return false
}
