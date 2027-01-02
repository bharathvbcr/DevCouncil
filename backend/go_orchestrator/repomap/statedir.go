package repomap

import (
	"crypto/sha256"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// The state-directory rule is DevMap's, and its owner is
// rust/devmap-extract/src/paths.rs (`resolve_state_dir_with_state_root`). This
// is a port of that one function, not a second definition: the rule is a pure
// function of the environment and of which directories exist — the Rust docs
// say so precisely so that a host with no shared config loader can answer
// identically — and the constants below are the ones that file defines. When
// the rule changes there, it changes here; TestResolveStateDirPrecedence pins
// the five rungs.
//
// Hard-coding `.devcouncil/graph/code_graph.json` instead is the failure the
// rule exists to prevent: a repository that has migrated to `.devmap/`, or that
// sets $DEVMAP_HOME or $DEVMAP_STATE_ROOT, would be read from a directory the
// producer no longer writes, and the gate would consult a stale graph — or
// none, reported as an index that was never built.
const (
	// DevmapHomeEnv overrides the state directory. Absolute is used as given;
	// relative is joined onto the repository root.
	DevmapHomeEnv = "DEVMAP_HOME"
	// DevmapStateRootEnv sets a scoped external volume root for per-worktree
	// DevMap state directories when non-empty and absolute.
	DevmapStateRootEnv = "DEVMAP_STATE_ROOT"
	// ScopedWorktreesSubdir is the subdirectory under DEVMAP_STATE_ROOT that
	// holds per-worktree state directories.
	ScopedWorktreesSubdir = "worktrees"
	// StandaloneStateDir is what a repository with neither directory gets.
	StandaloneStateDir = ".devmap"
	// LegacyStateDir is the directory DevMap shares with DevCouncil when a
	// repository already has one.
	LegacyStateDir = ".devcouncil"
	// CodeGraphRelPath is the symbol-level graph, relative to the state dir.
	CodeGraphRelPath = "graph/code_graph.json"
	// RepoMapRelPath is the authoritative subsystem manifest, relative to the state dir.
	// It is not beside the graph: paths.rs (REPO_MAP_RELPATH) puts it at the top
	// of the state dir, as every producer before it did.
	RepoMapRelPath = "repo_map.json"
	// StoreRelPath is the canonical relative path of the DevMap SQLite store
	// within the resolved DevMap state directory.
	StoreRelPath = "codeintel/devmap.sqlite"
	// artifactStampSuffix is what artifacts.rs (`artifact_stamp_path`) appends to
	// a store's path to name its stamp.
	artifactStampSuffix = ".artifacts.json"

	maxLeafSlugLen  = 32
	scopedHashBytes = 8
)

// ResolveStateDir is the four-rung precedence without DEVMAP_STATE_ROOT,
// preserved for backward compatibility with existing callers and tests.
func ResolveStateDir(root, home string, isDir func(string) bool) string {
	return ResolveStateDirWithRoot(root, home, "", isDir)
}

// ResolveStateDirWithRoot is the full five-rung precedence, with environment
// values and the filesystem passed in so it can be tested without process-wide
// state:
//
//  1. home (DEVMAP_HOME), when non-empty (absolute as given; relative joined
//     onto root);
//  2. stateRoot (DEVMAP_STATE_ROOT), when non-empty and absolute — scoped under
//     <stateRoot>/worktrees/<leaf-slug>-<sha256-prefix>;
//  3. <root>/.devmap when it is a directory;
//  4. <root>/.devcouncil when it is a directory;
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
	abs = stripVerbatimPrefix(abs)
	slashed := filepath.ToSlash(abs)
	if len(slashed) > 1 {
		slashed = strings.TrimRight(slashed, "/")
		if slashed == "" {
			slashed = "/"
		}
	}
	return slashed
}

func stripVerbatimPrefix(p string) string {
	const verbatim, verbatimUNC = `\\?\`, `\\?\UNC\`
	switch {
	case strings.HasPrefix(p, verbatimUNC) && len(p) > len(verbatimUNC):
		return `\\` + p[len(verbatimUNC):]
	case strings.HasPrefix(p, verbatim) && len(p) >= len(verbatim)+2 &&
		p[len(verbatim)+1] == ':' &&
		((p[len(verbatim)] >= 'a' && p[len(verbatim)] <= 'z') ||
			(p[len(verbatim)] >= 'A' && p[len(verbatim)] <= 'Z')):
		return p[len(verbatim):]
	}
	return p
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

// StateDir resolves the state directory for root from $DEVMAP_HOME,
// $DEVMAP_STATE_ROOT, and the filesystem.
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

// CodeGraphPath is where DevMap writes root's code graph.
func CodeGraphPath(root string) string {
	return filepath.Join(StateDir(root), filepath.FromSlash(CodeGraphRelPath))
}

// RepoMapPath is where DevMap writes root's authoritative subsystem manifest.
func RepoMapPath(root string) string {
	return filepath.Join(StateDir(root), filepath.FromSlash(RepoMapRelPath))
}

// StorePath returns the canonical DevMap SQLite store path for root resolved
// through StateDir(root) ($DEVMAP_HOME > .devmap > .devcouncil).
func StorePath(root string) string {
	return filepath.Join(StateDir(root), filepath.FromSlash(StoreRelPath))
}

// ArtifactStampPath is where DevMap records which files root's store last wrote.
func ArtifactStampPath(root string) string {
	return StorePath(root) + artifactStampSuffix
}
