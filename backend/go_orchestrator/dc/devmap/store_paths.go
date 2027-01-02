package devmap

import (
	"crypto/sha256"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

const (
	// DevmapHomeEnv overrides the DevMap state directory, matching
	// rust/devmap-extract/src/paths.rs (`DEVMAP_HOME`).
	DevmapHomeEnv = "DEVMAP_HOME"
	// DevmapStateRootEnv sets a scoped external volume root for per-worktree
	// DevMap state directories when non-empty and absolute.
	DevmapStateRootEnv = "DEVMAP_STATE_ROOT"
	// ScopedWorktreesSubdir is the subdirectory under DEVMAP_STATE_ROOT holding
	// per-worktree scoped state directories.
	ScopedWorktreesSubdir = "worktrees"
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

	maxLeafSlugLen  = 32
	scopedHashBytes = 8
)

// ResolveStateDir resolves the DevMap state directory using the four-rung
// precedence without DEVMAP_STATE_ROOT, preserved for backward compatibility.
func ResolveStateDir(root, home string, isDir func(string) bool) string {
	return ResolveStateDirWithRoot(root, home, "", isDir)
}

// ResolveStateDirWithRoot resolves the DevMap state directory using the same
// five-rung precedence as rust/devmap-extract/src/paths.rs
// (`resolve_state_dir_with_state_root`):
//
//  1. home (DEVMAP_HOME), when non-empty (absolute as given; relative joined
//     onto root);
//  2. stateRoot (DEVMAP_STATE_ROOT), when non-empty and absolute — scoped under
//     <stateRoot>/worktrees/<leaf-slug>-<sha256-prefix>;
//  3. <root>/.devmap when it is an existing directory;
//  4. <root>/.devcouncil when it is an existing directory;
//  5. <root>/.devmap.
func ResolveStateDirWithRoot(root, home, stateRoot string, isDir func(string) bool) string {
	if home != "" {
		if filepath.IsAbs(home) {
			return home
		}
		return filepath.Join(root, home)
	}
	if scoped, ok := ScopedStateDir(root, stateRoot); ok {
		return scoped
	}
	if standalone := filepath.Join(root, StandaloneStateDir); isDir(standalone) {
		return standalone
	}
	if legacy := filepath.Join(root, LegacyStateDir); isDir(legacy) {
		return legacy
	}
	return filepath.Join(root, StandaloneStateDir)
}

// ScopedStateDir computes the deterministic per-worktree directory under
// stateRoot, returning ("", false) if stateRoot is empty or relative.
func ScopedStateDir(root, stateRoot string) (string, bool) {
	if stateRoot == "" || !filepath.IsAbs(stateRoot) {
		return "", false
	}
	return filepath.Join(stateRoot, ScopedWorktreesSubdir, ScopedWorktreeDirName(root)), true
}

// ScopedWorktreeDirName derives `<leaf-slug>-<sha256-prefix>` from the
// canonicalized root path, matching Rust's `scoped_worktree_dir_name`
// byte-for-byte.
func ScopedWorktreeDirName(root string) string {
	canonical := canonicalRootForScoping(root)
	slug := leafSlugFromCanonical(canonical)
	sum := sha256.Sum256([]byte(canonical))
	return fmt.Sprintf("%s-%x", slug, sum[:scopedHashBytes])
}

func canonicalRootForScoping(root string) string {
	abs, err := filepath.Abs(root)
	if err != nil {
		abs = filepath.Clean(root)
	}
	if resolved, err := filepath.EvalSymlinks(abs); err == nil {
		abs = resolved
	} else {
		abs = filepath.Clean(abs)
	}
	abs = PlainPath(abs)
	slashed := filepath.ToSlash(abs)
	if len(slashed) > 1 {
		slashed = strings.TrimRight(slashed, "/")
		if slashed == "" {
			slashed = "/"
		}
	}
	return slashed
}

func leafSlugFromCanonical(canonicalSlashPath string) string {
	var leaf string
	parts := strings.Split(canonicalSlashPath, "/")
	for i := len(parts) - 1; i >= 0; i-- {
		if parts[i] != "" {
			leaf = parts[i]
			break
		}
	}
	var b strings.Builder
	prevDash := false
	for _, r := range leaf {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') {
			b.WriteRune(r)
			prevDash = false
		} else if r >= 'A' && r <= 'Z' {
			b.WriteRune(r + ('a' - 'A'))
			prevDash = false
		} else if b.Len() > 0 && !prevDash {
			b.WriteByte('-')
			prevDash = true
		}
	}
	slug := strings.TrimRight(b.String(), "-")
	if len(slug) > maxLeafSlugLen {
		slug = strings.TrimRight(slug[:maxLeafSlugLen], "-")
	}
	if slug == "" {
		return "root"
	}
	return slug
}

// StateDir resolves the active DevMap state directory for root from
// $DEVMAP_HOME, $DEVMAP_STATE_ROOT, and the local filesystem.
func StateDir(root string) string {
	return ResolveStateDirWithRoot(
		root,
		os.Getenv(DevmapHomeEnv),
		os.Getenv(DevmapStateRootEnv),
		func(p string) bool {
			info, err := os.Stat(p)
			return err == nil && info.IsDir()
		},
	)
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
