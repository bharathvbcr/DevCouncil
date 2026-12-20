package prgateapp

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// DefaultMaxCachedMirrors caps the number of warm per-repo git mirrors kept on disk.
	DefaultMaxCachedMirrors = 64
)

// RepoCacheConfig configures persistent per-repository warm bare git mirrors
// under CacheRoot. BaseSHA DevMap snapshots are managed separately by
// SnapshotCache under --snapshot-cache-max-bytes.
type RepoCacheConfig struct {
	CacheRoot  string
	MaxMirrors int
	// ToolVersion optionally overrides `devmap --version` probing when
	// ResolveToolVersion is called.
	ToolVersion string
}

type mirrorEntry struct {
	tenantKey string
	repoDir   string
	mirrorDir string
	mu        sync.Mutex // serializes mutating git ops on mirror.git
	pins      int
	lastUsed  time.Time
}

// RepoCacheManager manages bounded, tenant-isolated warm bare git mirrors per
// (installationID, owner, repo).
type RepoCacheManager struct {
	root        string
	maxMirrors  int
	toolVersion string

	mu      sync.Mutex
	now     func() time.Time
	mirrors map[string]*mirrorEntry

	versionMu     sync.Mutex
	probedVersion map[string]string // devmapBin -> version string
}

// NewRepoCacheManager constructs a RepoCacheManager rooted at cfg.CacheRoot,
// hydrating existing mirrors from <CacheRoot>/repos/, removing any leftover
// legacy bases/ directories, and running `git worktree prune` on each
// discovered mirror.
func NewRepoCacheManager(cfg RepoCacheConfig) (*RepoCacheManager, error) {
	root := strings.TrimSpace(cfg.CacheRoot)
	if root == "" {
		return nil, errors.New("cache root directory is required")
	}
	absRoot, err := filepath.Abs(root)
	if err != nil {
		return nil, fmt.Errorf("resolve cache root: %w", err)
	}
	reposRoot := filepath.Join(absRoot, "repos")
	if err := os.MkdirAll(reposRoot, 0o700); err != nil {
		return nil, fmt.Errorf("create cache root: %w", err)
	}
	maxMirrors := cfg.MaxMirrors
	if maxMirrors <= 0 {
		maxMirrors = DefaultMaxCachedMirrors
	}
	m := &RepoCacheManager{
		root:          absRoot,
		maxMirrors:    maxMirrors,
		toolVersion:   strings.TrimSpace(cfg.ToolVersion),
		now:           time.Now,
		mirrors:       make(map[string]*mirrorEntry),
		probedVersion: make(map[string]string),
	}
	if err := m.scanExistingMirrors(reposRoot); err != nil {
		return nil, err
	}
	return m, nil
}

func (m *RepoCacheManager) scanExistingMirrors(reposRoot string) error {
	dirEntries, err := os.ReadDir(reposRoot)
	if err != nil {
		return fmt.Errorf("scan cache repos dir: %w", err)
	}
	noAuthEnv := startupNoAuthGitEnv()
	for _, de := range dirEntries {
		if !de.IsDir() {
			continue
		}
		tenantKey := de.Name()
		repoDir := filepath.Join(reposRoot, tenantKey)
		// Clean up any leftover legacy BaseSHA warm worktree snapshots.
		legacyBasesDir := filepath.Join(repoDir, "bases")
		if _, statErr := os.Stat(legacyBasesDir); statErr == nil {
			removeAllWritable(legacyBasesDir)
		}

		mirrorDir := filepath.Join(repoDir, "mirror.git")
		info, statErr := os.Stat(mirrorDir)
		if statErr != nil || !info.IsDir() {
			// Remove orphaned tenant directory that has no mirror.git.
			removeAllWritable(repoDir)
			continue
		}

		pruneCtx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		_, _ = runHardenedGit(pruneCtx, mirrorDir, noAuthEnv, "worktree", "prune")
		cancel()

		lastUsed := info.ModTime()
		if lastUsed.IsZero() {
			lastUsed = m.now()
		}
		m.mirrors[tenantKey] = &mirrorEntry{
			tenantKey: tenantKey,
			repoDir:   repoDir,
			mirrorDir: mirrorDir,
			lastUsed:  lastUsed,
		}
	}
	m.evictMirrorsLocked()
	return nil
}

func startupNoAuthGitEnv() []string {
	env := []string{
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	}
	for _, key := range []string{"PATH", "LANG", "LC_ALL", "LC_CTYPE", "TZ"} {
		if v := os.Getenv(key); v != "" {
			env = append(env, key+"="+v)
		}
	}
	return env
}

// Root returns the absolute cache root directory.
func (m *RepoCacheManager) Root() string {
	if m == nil {
		return ""
	}
	return m.root
}

// MirrorCount returns the number of tracked warm repository mirrors.
func (m *RepoCacheManager) MirrorCount() int {
	if m == nil {
		return 0
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	return len(m.mirrors)
}

// repoTenantKey computes a collision-resistant, path-safe tenant partition key
// for (installationID, owner, repo).
func repoTenantKey(installationID int64, owner, repo string) string {
	raw := fmt.Sprintf(
		"%d\x00%s\x00%s",
		installationID,
		strings.ToLower(strings.TrimSpace(owner)),
		strings.ToLower(strings.TrimSpace(repo)),
	)
	sum := sha256.Sum256([]byte(raw))
	return hex.EncodeToString(sum[:16]) // 32 lowercase hex chars
}

// ResolveToolVersion returns the configured ToolVersion or probes
// `devmap --version` (which includes package version, DevMap store schema
// version, extraction schema, and stack lease format) and caches the result.
func (m *RepoCacheManager) ResolveToolVersion(ctx context.Context, devmapBin string, env []string) string {
	if m != nil && m.toolVersion != "" {
		return m.toolVersion
	}
	bin := strings.TrimSpace(devmapBin)
	if bin == "" {
		return "devmap-unconfigured"
	}
	if m != nil {
		m.versionMu.Lock()
		if cached, ok := m.probedVersion[bin]; ok {
			m.versionMu.Unlock()
			return cached
		}
		m.versionMu.Unlock()
	}

	probeCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	cmd := exec.CommandContext(probeCtx, bin, "--version")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	if len(env) > 0 {
		cmd.Env = env
	}
	var stdout bytes.Buffer
	cmd.Stdout = &stdout
	err, timedOut := proc.RunBounded(probeCtx, cmd.Run)
	ver := strings.TrimSpace(stdout.String())
	if err != nil || timedOut || ver == "" {
		// Fall back to binary path + mtime so upgrades still invalidate caches.
		if st, statErr := os.Stat(bin); statErr == nil {
			ver = fmt.Sprintf("%s@%d:%d", bin, st.Size(), st.ModTime().UnixNano())
		} else {
			ver = bin
		}
	}
	if m != nil {
		m.versionMu.Lock()
		m.probedVersion[bin] = ver
		m.versionMu.Unlock()
	}
	return ver
}

type repoLease struct {
	mgr   *RepoCacheManager
	entry *mirrorEntry
}

func (l *repoLease) Release() {
	if l == nil || l.mgr == nil || l.entry == nil {
		return
	}
	l.mgr.mu.Lock()
	if l.entry.pins > 0 {
		l.entry.pins--
	}
	l.entry.lastUsed = l.mgr.now()
	l.mgr.evictMirrorsLocked()
	l.mgr.mu.Unlock()
	l.entry = nil
}

// AcquireRepo pins and returns the tenant-isolated mirror entry for
// (installationID, owner, repo).
func (m *RepoCacheManager) AcquireRepo(installationID int64, owner, repo string) (*repoLease, error) {
	if m == nil {
		return nil, errors.New("repo cache manager is nil")
	}
	tenantKey := repoTenantKey(installationID, owner, repo)
	repoDir := filepath.Join(m.root, "repos", tenantKey)
	mirrorDir := filepath.Join(repoDir, "mirror.git")
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		return nil, fmt.Errorf("create tenant cache dir: %w", err)
	}

	m.mu.Lock()
	entry, ok := m.mirrors[tenantKey]
	if !ok {
		entry = &mirrorEntry{
			tenantKey: tenantKey,
			repoDir:   repoDir,
			mirrorDir: mirrorDir,
		}
		m.mirrors[tenantKey] = entry
	}
	entry.pins++
	entry.lastUsed = m.now()
	m.evictMirrorsLocked()
	m.mu.Unlock()

	return &repoLease{mgr: m, entry: entry}, nil
}

// DiscardMirror removes a corrupted mirror directory so the next request
// rebuilds cleanly.
func (m *RepoCacheManager) DiscardMirror(lease *repoLease) {
	if m == nil || lease == nil || lease.entry == nil {
		return
	}
	entry := lease.entry
	entry.mu.Lock()
	removeAllWritable(entry.mirrorDir)
	removeAllWritable(filepath.Join(entry.repoDir, "bases"))
	entry.mu.Unlock()
}

func (m *RepoCacheManager) evictMirrorsLocked() {
	if len(m.mirrors) <= m.maxMirrors {
		return
	}
	type cand struct {
		key      string
		entry    *mirrorEntry
		lastUsed time.Time
	}
	cands := make([]cand, 0, len(m.mirrors))
	for k, e := range m.mirrors {
		if e.pins == 0 {
			cands = append(cands, cand{key: k, entry: e, lastUsed: e.lastUsed})
		}
	}
	sort.Slice(cands, func(i, j int) bool {
		return cands[i].lastUsed.Before(cands[j].lastUsed)
	})
	for _, c := range cands {
		if len(m.mirrors) <= m.maxMirrors {
			break
		}
		delete(m.mirrors, c.key)
		removeAllWritable(c.entry.repoDir)
	}
}

// removeAllWritable restores owner write bits before os.RemoveAll so read-only
// directories (such as legacy chmod 0555/0444 stacked base directories) can be
// cleanly evicted or discarded.
func removeAllWritable(root string) {
	if root == "" {
		return
	}
	if err := os.RemoveAll(root); err == nil {
		return
	}
	_ = filepath.Walk(root, func(path string, info os.FileInfo, err error) error {
		if err != nil {
			return nil
		}
		if info.IsDir() {
			_ = os.Chmod(path, 0o700)
		} else {
			_ = os.Chmod(path, 0o600)
		}
		return nil
	})
	_ = os.RemoveAll(root)
}
