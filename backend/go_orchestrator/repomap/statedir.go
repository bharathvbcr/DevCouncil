package repomap

import (
	"crypto/sha256"
	"encoding/hex"
	"os"
	"path/filepath"
	"strings"
)

// The state-directory rule is DevMap's, and its owner is
// rust/devmap-extract/src/paths.rs (`resolve_state_dir`). This is a port of that
// one function, not a second definition: the rule is a pure function of the
// environment and of which directories exist — the Rust docs say so precisely so
// that a host with no shared config loader can answer identically — and the
// constants below are the ones that file defines. When the rule changes there,
// it changes here; TestResolveStateDirPrecedence pins the four rungs.
//
// Hard-coding `.devcouncil/graph/code_graph.json` instead is the failure the
// rule exists to prevent: a repository that has migrated to `.devmap/`, or that
// sets $DEVMAP_HOME, would be read from a directory the producer no longer
// writes, and the gate would consult a stale graph — or none, reported as an
// index that was never built.
const (
	// DevmapHomeEnv overrides the state directory. An absolute path is scoped
	// per canonical worktree under `<DEVMAP_HOME>/worktrees/<leaf-slug>-<sha256-prefix>`;
	// a relative path is joined directly onto the repository root.
	DevmapHomeEnv = "DEVMAP_HOME"
	// WorktreesDir is the subdirectory under an absolute DEVMAP_HOME that holds
	// per-worktree state directories.
	WorktreesDir = "worktrees"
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

// ResolveStateDir is the precedence itself, with the environment value and the
// filesystem passed in so it can be tested without process-wide state:
//
//  1. home, when non-empty — an absolute path is scoped per canonical worktree
//     under `<home>/worktrees/<leaf-slug>-<sha256-prefix>`, while a relative
//     path is joined onto root; an empty value counts as unset;
//  2. <root>/.devmap when it is a directory;
//  3. <root>/.devcouncil when it is a directory;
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

// StateDir resolves the state directory for root from $DEVMAP_HOME and the
// filesystem.
func StateDir(root string) string {
	return ResolveStateDir(root, os.Getenv(DevmapHomeEnv), func(p string) bool {
		info, err := os.Stat(p)
		return err == nil && info.IsDir()
	})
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
