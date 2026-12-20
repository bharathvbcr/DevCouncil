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
	// DefaultCacheMaxBytes caps total disk usage across all warm bare git mirrors
	// under CacheRoot (16 GiB).
	DefaultCacheMaxBytes int64 = 16 << 30
	// DefaultCacheJanitorInterval is the background cadence for RepoCacheManager.StartJanitor.
	DefaultCacheJanitorInterval = 5 * time.Minute
)

// RepoCacheConfig configures persistent per-repository warm bare git mirrors
// under CacheRoot. BaseSHA DevMap snapshots are managed separately by
// SnapshotCache under --snapshot-cache-max-bytes.
type RepoCacheConfig struct {
	CacheRoot  string
	MaxMirrors int
	// MaxBytes caps total disk bytes across all warm bare git mirrors under
	// CacheRoot. Defaults to DefaultCacheMaxBytes when <= 0.
	MaxBytes int64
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
	sizeBytes int64
}

// RepoCacheManager manages bounded, tenant-isolated warm bare git mirrors per
// (installationID, owner, repo).
type RepoCacheManager struct {
	root        string
	maxMirrors  int
	maxBytes    int64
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
	maxBytes := cfg.MaxBytes
	if maxBytes <= 0 {
		maxBytes = DefaultCacheMaxBytes
	}
	m := &RepoCacheManager{
		root:          absRoot,
		maxMirrors:    maxMirrors,
		maxBytes:      maxBytes,
		toolVersion:   strings.TrimSpace(cfg.ToolVersion),
		now:           time.Now,
		mirrors:       make(map[string]*mirrorEntry),
		probedVersion: make(map[string]string),
	}
	if err := m.RunJanitor(context.Background()); err != nil {
		return nil, err
	}
	return m, nil
}

// StartJanitor launches a background goroutine that periodically runs RunJanitor
// until ctx is cancelled.
func (m *RepoCacheManager) StartJanitor(ctx context.Context, interval time.Duration) {
	if m == nil {
		return
	}
	if interval <= 0 {
		interval = DefaultCacheJanitorInterval
	}
	go func() {
		ticker := time.NewTicker(interval)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				_ = m.RunJanitor(ctx)
			}
		}
	}()
}

// RunJanitor scans <CacheRoot>/repos/, removes leftover legacy bases/ directories
// and orphaned tenant directories without mirror.git, runs `git worktree prune`
// on each discovered mirror, refreshes disk sizes, and enforces both MaxMirrors
// and MaxBytes via LRU eviction.
func (m *RepoCacheManager) RunJanitor(ctx context.Context) error {
	if m == nil {
		return nil
	}
	reposRoot := filepath.Join(m.root, "repos")
	dirEntries, err := os.ReadDir(reposRoot)
	if err != nil {
		if os.IsNotExist(err) {
			return nil
		}
		return fmt.Errorf("scan cache repos dir: %w", err)
	}
	noAuthEnv := startupNoAuthGitEnv()
	seen := make(map[string]struct{}, len(dirEntries))
	for _, de := range dirEntries {
		if ctx.Err() != nil {
			return ctx.Err()
		}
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
			m.mu.Lock()
			entry, exists := m.mirrors[tenantKey]
			pinned := exists && entry.pins > 0
			if !pinned {
				delete(m.mirrors, tenantKey)
			}
			m.mu.Unlock()
			if !pinned {
				// Remove orphaned tenant directory that has no mirror.git.
				removeAllWritable(repoDir)
			}
			continue
		}

		m.mu.Lock()
		entry, ok := m.mirrors[tenantKey]
		if !ok {
			lastUsed := info.ModTime()
			if lastUsed.IsZero() {
				lastUsed = m.now()
			}
			entry = &mirrorEntry{
				tenantKey: tenantKey,
				repoDir:   repoDir,
				mirrorDir: mirrorDir,
				lastUsed:  lastUsed,
			}
			m.mirrors[tenantKey] = entry
		}
		m.mu.Unlock()

		// Prune stale worktrees under the per-mirror mutex (never holding m.mu).
		pruneCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
		entry.mu.Lock()
		_, _ = runHardenedGit(pruneCtx, mirrorDir, noAuthEnv, "worktree", "prune")
		sizeBytes := dirSizeBytes(repoDir)
		entry.mu.Unlock()
		cancel()

		m.mu.Lock()
		if cur, stillThere := m.mirrors[tenantKey]; stillThere && cur == entry {
			cur.sizeBytes = sizeBytes
		}
		m.mu.Unlock()
		seen[tenantKey] = struct{}{}
	}

	m.mu.Lock()
	for k, e := range m.mirrors {
		if _, ok := seen[k]; !ok && e.pins == 0 {
			if _, statErr := os.Stat(e.mirrorDir); os.IsNotExist(statErr) {
				delete(m.mirrors, k)
			}
		}
	}
	evicted := m.evictMirrorsLocked()
	m.mu.Unlock()
	m.cleanupEvictedMirrors(evicted)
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

// MaxBytes returns the configured disk byte budget for warm bare git mirrors.
func (m *RepoCacheManager) MaxBytes() int64 {
	if m == nil {
		return 0
	}
	return m.maxBytes
}

// TotalBytes returns the tracked total disk bytes across all warm bare git mirrors.
func (m *RepoCacheManager) TotalBytes() int64 {
	if m == nil {
		return 0
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.totalBytesLocked()
}

func (m *RepoCacheManager) totalBytesLocked() int64 {
	var total int64
	for _, e := range m.mirrors {
		total += e.sizeBytes
	}
	return total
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
	entry := l.entry
	entry.mu.Lock()
	sizeBytes := dirSizeBytes(entry.repoDir)
	entry.mu.Unlock()

	l.mgr.mu.Lock()
	if entry.pins > 0 {
		entry.pins--
	}
	entry.lastUsed = l.mgr.now()
	entry.sizeBytes = sizeBytes
	evicted := l.mgr.evictMirrorsLocked()
	l.mgr.mu.Unlock()
	l.mgr.cleanupEvictedMirrors(evicted)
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
	evicted := m.evictMirrorsLocked()
	m.mu.Unlock()
	m.cleanupEvictedMirrors(evicted)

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
	m.mu.Lock()
	entry.sizeBytes = 0
	m.mu.Unlock()
}

func (m *RepoCacheManager) evictMirrorsLocked() []*mirrorEntry {
	overCount := len(m.mirrors) > m.maxMirrors
	overBytes := m.maxBytes > 0 && m.totalBytesLocked() > m.maxBytes
	if !overCount && !overBytes {
		return nil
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
	var evicted []*mirrorEntry
	for _, c := range cands {
		if len(m.mirrors) <= m.maxMirrors && (m.maxBytes <= 0 || m.totalBytesLocked() <= m.maxBytes) {
			break
		}
		delete(m.mirrors, c.key)
		evicted = append(evicted, c.entry)
	}
	return evicted
}

func (m *RepoCacheManager) cleanupEvictedMirrors(evicted []*mirrorEntry) {
	for _, entry := range evicted {
		entry.mu.Lock()
		removeAllWritable(entry.repoDir)
		entry.mu.Unlock()
	}
}

// dirSizeBytes sums the sizes of regular files under root without following symlinks.
func dirSizeBytes(root string) int64 {
	var total int64
	_ = filepath.Walk(root, func(path string, info os.FileInfo, err error) error {
		if err != nil || info == nil {
			return nil
		}
		if info.Mode().IsRegular() {
			total += info.Size()
		}
		return nil
	})
	return total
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
