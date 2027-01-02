package devmap

import (
	"crypto/sha256"
	"encoding/hex"
	"os"
	"path/filepath"
	"strings"
)

const (
	// DevmapHomeEnv overrides the DevMap state directory, matching
	// rust/devmap-extract/src/paths.rs (`DEVMAP_HOME`).
	DevmapHomeEnv = "DEVMAP_HOME"
	// WorktreesDir is the subdirectory under an absolute DEVMAP_HOME that holds
	// per-worktree state directories.
	WorktreesDir = "worktrees"
	// StandaloneStateDir is the default DevMap state directory name.
	StandaloneStateDir = ".devmap"
	// LegacyStateDir is the legacy shared DevCouncil state directory name.
	LegacyStateDir = ".devcouncil"

	// StoreRelPath is the canonical DevMap SQLite store path relative to StateDir.
	StoreRelPath = "codeintel/devmap.sqlite"
	// StackDeltaRelPath is the stacked worktree delta SQLite overlay relative to StateDir.
	StackDeltaRelPath = "codeintel/delta.sqlite"
	// StackLeaseRelPath is the stacked worktree lease metadata relative to StateDir.
	StackLeaseRelPath = "codeintel/stack_lease.json"

	worktreeHashPrefixLen = 16
	maxLeafSlugLen        = 32
)

// ScopedHomeStateDir resolves the per-worktree state directory under an
// absolute DEVMAP_HOME: `<home>/worktrees/<leaf-slug>-<sha256-prefix>`.
// It matches rust/devmap-extract/src/paths.rs (`scoped_home_state_dir`) byte for byte.
func ScopedHomeStateDir(home, root string) string {
	canonical := canonicalRootPath(root)
	slug := leafSlug(canonical)
	sum := sha256.Sum256([]byte(canonical))
	prefix := hex.EncodeToString(sum[:])[:worktreeHashPrefixLen]
	return filepath.Join(home, WorktreesDir, slug+"-"+prefix)
}

func canonicalRootPath(root string) string {
	abs, err := filepath.Abs(root)
	if err != nil {
		abs = filepath.Clean(root)
	}
	if resolved, err := filepath.EvalSymlinks(abs); err == nil {
		return filepath.Clean(resolved)
	}
	return abs
}

func leafSlug(canonicalRoot string) string {
	raw := filepath.Base(canonicalRoot)
	var b strings.Builder
	lastDash := true
	for i := 0; i < len(raw); i++ {
		c := raw[i]
		if c >= 'A' && c <= 'Z' {
			c += 'a' - 'A'
		}
		if (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') {
			b.WriteByte(c)
			lastDash = false
		} else if !lastDash {
			b.WriteByte('-')
			lastDash = true
		}
		if b.Len() >= maxLeafSlugLen {
			break
		}
	}
	slug := strings.TrimRight(b.String(), "-")
	if slug == "" {
		return "worktree"
	}
	return slug
}

// ResolveStateDir resolves the DevMap state directory using the same four-rung
// precedence as rust/devmap-extract/src/paths.rs (`resolve_state_dir`):
//
//  1. home, when non-empty (absolute scoped per canonical worktree under
//     `<home>/worktrees/<leaf-slug>-<sha256-prefix>`; relative joined onto root);
//  2. <root>/.devmap when it is an existing directory;
//  3. <root>/.devcouncil when it is an existing directory;
//  4. <root>/.devmap.
func ResolveStateDir(root, home string, isDir func(string) bool) string {
	if home != "" {
		if filepath.IsAbs(home) {
			return ScopedHomeStateDir(home, root)
		}
		return filepath.Join(root, home)
	}
	if standalone := filepath.Join(root, StandaloneStateDir); isDir(standalone) {
		return standalone
	}
	if legacy := filepath.Join(root, LegacyStateDir); isDir(legacy) {
		return legacy
	}
	return filepath.Join(root, StandaloneStateDir)
}

// StateDir resolves the active DevMap state directory for root from
// $DEVMAP_HOME and the local filesystem.
func StateDir(root string) string {
	return ResolveStateDir(root, os.Getenv(DevmapHomeEnv), func(p string) bool {
		info, err := os.Stat(p)
		return err == nil && info.IsDir()
	})
}

// StorePath returns the canonical DevMap SQLite store path for root:
// `<stateDir>/codeintel/devmap.sqlite`.
func StorePath(root string) string {
	return filepath.Join(StateDir(root), filepath.FromSlash(StoreRelPath))
}

// StackDeltaPath returns the stacked worktree delta SQLite path for root:
// `<stateDir>/codeintel/delta.sqlite`.
func StackDeltaPath(root string) string {
	return filepath.Join(StateDir(root), filepath.FromSlash(StackDeltaRelPath))
}

// StackLeasePath returns the stacked worktree lease metadata path for root:
// `<stateDir>/codeintel/stack_lease.json`.
func StackLeasePath(root string) string {
	return filepath.Join(StateDir(root), filepath.FromSlash(StackLeaseRelPath))
}

// StoreCandidatePaths returns the canonical DevMap store artifact paths for
// root in priority order: standalone `devmap.sqlite`, stacked worktree
// `delta.sqlite`, and stacked worktree `stack_lease.json`.
func StoreCandidatePaths(root string) []string {
	if root == "" {
		return nil
	}
	stateDir := StateDir(root)
	return []string{
		filepath.Join(stateDir, filepath.FromSlash(StoreRelPath)),
		filepath.Join(stateDir, filepath.FromSlash(StackDeltaRelPath)),
		filepath.Join(stateDir, filepath.FromSlash(StackLeaseRelPath)),
	}
}

// ResolveExistingStorePath returns the first canonical DevMap store artifact
// (standalone `devmap.sqlite` or stacked worktree delta/lease file) that exists
// as a regular (non-directory) file on disk without creating or mutating state.
func ResolveExistingStorePath(root string) (string, bool) {
	for _, p := range StoreCandidatePaths(root) {
		if info, err := os.Stat(p); err == nil && !info.IsDir() {
			return p, true
		}
	}
	return "", false
}

// HasStore reports whether root has a canonical DevMap store artifact on disk
// (`<stateDir>/codeintel/devmap.sqlite` or a stacked worktree delta/lease).
func HasStore(root string) bool {
	_, ok := ResolveExistingStorePath(root)
	return ok
}
