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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// DefaultMaxCachedMirrors caps the number of warm per-repo git mirrors kept on disk.
	DefaultMaxCachedMirrors = 64
	// DefaultMaxBaseSnapshots caps the total number of warm BaseSHA DevMap stores kept on disk.
	DefaultMaxBaseSnapshots = 128
	// DefaultMaxCacheBytes caps total on-disk bytes across warm BaseSHA snapshots (10 GiB).
	DefaultMaxCacheBytes int64 = 10 << 30
)

// ErrCorruptBaseSnapshot indicates a cached base snapshot failed validation
// (corrupt SQLite, wrong HEAD, missing store, or locked) and was discarded so
// the caller can fail closed to a clean standalone build.
var ErrCorruptBaseSnapshot = errors.New("cached base snapshot corrupted or unavailable; discarded")

// RepoCacheConfig configures persistent per-repository warm git mirrors and
// warm BaseSHA DevMap snapshots under CacheRoot.
type RepoCacheConfig struct {
	CacheRoot        string
	MaxMirrors       int
	MaxBaseSnapshots int
	// MaxCacheBytes caps total on-disk bytes across warm BaseSHA snapshots.
	// When <= 0, DefaultMaxCacheBytes is used.
	MaxCacheBytes int64
	// ToolVersion salts base snapshot directories with binary version + DevMap
	// schema version so upgrades automatically invalidate stale snapshots.
	// When empty, ResolveToolVersion probes `devmap --version`.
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

type baseSnapshotEntry struct {
	key         string // tenantKey + "\x00" + versionHash + "\x00" + baseSHA
	tenantKey   string
	versionHash string
	baseSHA     string
	dir         string
	mirrorDir   string
	sizeBytes   int64
	buildMu     sync.Mutex // serializes initial build/validation for this snapshot
	pins        int
	lastUsed    time.Time
}

type evictedSnapshot struct {
	dir       string
	mirrorDir string
	mirror    *mirrorEntry
}

// RepoCacheManager manages bounded, tenant-isolated warm git mirrors and warm
// BaseSHA DevMap snapshots per (installationID, owner, repo).
type RepoCacheManager struct {
	root             string
	maxMirrors       int
	maxBaseSnapshots int
	maxCacheBytes    int64
	toolVersion      string

	mu        sync.Mutex
	now       func() time.Time
	mirrors   map[string]*mirrorEntry
	snapshots map[string]*baseSnapshotEntry

	versionMu     sync.Mutex
	probedVersion map[string]string // devmapBin -> version string
}

// NewRepoCacheManager constructs a RepoCacheManager rooted at cfg.CacheRoot.
func NewRepoCacheManager(cfg RepoCacheConfig) (*RepoCacheManager, error) {
	root := strings.TrimSpace(cfg.CacheRoot)
	if root == "" {
		return nil, errors.New("cache root directory is required")
	}
	absRoot, err := filepath.Abs(root)
	if err != nil {
		return nil, fmt.Errorf("resolve cache root: %w", err)
	}
	if err := os.MkdirAll(filepath.Join(absRoot, "repos"), 0o700); err != nil {
		return nil, fmt.Errorf("create cache root: %w", err)
	}
	maxMirrors := cfg.MaxMirrors
	if maxMirrors <= 0 {
		maxMirrors = DefaultMaxCachedMirrors
	}
	maxSnapshots := cfg.MaxBaseSnapshots
	if maxSnapshots <= 0 {
		maxSnapshots = DefaultMaxBaseSnapshots
	}
	maxCacheBytes := cfg.MaxCacheBytes
	if maxCacheBytes <= 0 {
		maxCacheBytes = DefaultMaxCacheBytes
	}
	m := &RepoCacheManager{
		root:             absRoot,
		maxMirrors:       maxMirrors,
		maxBaseSnapshots: maxSnapshots,
		maxCacheBytes:    maxCacheBytes,
		toolVersion:      strings.TrimSpace(cfg.ToolVersion),
		now:              time.Now,
		mirrors:          make(map[string]*mirrorEntry),
		snapshots:        make(map[string]*baseSnapshotEntry),
		probedVersion:    make(map[string]string),
	}
	m.recoverFromDisk()
	return m, nil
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

// BaseSnapshotCount returns the number of tracked warm base snapshots.
func (m *RepoCacheManager) BaseSnapshotCount() int {
	if m == nil {
		return 0
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	return len(m.snapshots)
}

// BaseSnapshotBytes returns the total tracked on-disk bytes across warm base snapshots.
func (m *RepoCacheManager) BaseSnapshotBytes() int64 {
	if m == nil {
		return 0
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	var total int64
	for _, snap := range m.snapshots {
		total += snap.sizeBytes
	}
	return total
}

// MaxCacheBytes returns the configured byte budget for warm base snapshots.
func (m *RepoCacheManager) MaxCacheBytes() int64 {
	if m == nil {
		return 0
	}
	return m.maxCacheBytes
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

func versionSaltHash(toolVersion string) string {
	v := strings.TrimSpace(toolVersion)
	if v == "" {
		v = "unknown"
	}
	sum := sha256.Sum256([]byte(v))
	return hex.EncodeToString(sum[:8]) // 16 lowercase hex chars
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

// DiscardMirror removes a corrupted mirror directory and all its associated
// base snapshots so the next request rebuilds cleanly.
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
	for k, snap := range m.snapshots {
		if snap.tenantKey == entry.tenantKey && snap.pins == 0 {
			delete(m.snapshots, k)
		}
	}
	m.mu.Unlock()
}

// EnsureBaseSnapshot returns a pinned, validated warm detached worktree at
// baseSHA with a built DevMap store.
//
// Fail-closed corruption recovery: if a cached base snapshot directory already
// exists on disk but fails HEAD or `devmap status` validation, the corrupt
// snapshot is discarded and ErrCorruptBaseSnapshot is returned so the caller
// falls back to a clean standalone build.
func (m *RepoCacheManager) EnsureBaseSnapshot(
	ctx context.Context,
	lease *repoLease,
	baseSHA string,
	devmapBin string,
	toolVersion string,
	baseEnv []string,
	noAuthGitEnv []string,
	buildTimeout time.Duration,
) (warmBaseDir string, release func(), built bool, err error) {
	if m == nil || lease == nil || lease.entry == nil {
		return "", func() {}, false, errors.New("repo lease is unavailable")
	}
	if !gitrev.IsSHA40(baseSHA) {
		return "", func() {}, false, errors.New("invalid base SHA for base snapshot")
	}
	if strings.TrimSpace(devmapBin) == "" {
		return "", func() {}, false, errors.New("devmap binary not configured")
	}

	verHash := versionSaltHash(toolVersion)
	snapKey := fmt.Sprintf("%s\x00%s\x00%s", lease.entry.tenantKey, verHash, baseSHA)
	snapDir := filepath.Join(lease.entry.repoDir, "bases", verHash, baseSHA)

	m.mu.Lock()
	snap, ok := m.snapshots[snapKey]
	if !ok {
		snap = &baseSnapshotEntry{
			key:         snapKey,
			tenantKey:   lease.entry.tenantKey,
			versionHash: verHash,
			baseSHA:     baseSHA,
			dir:         snapDir,
			mirrorDir:   lease.entry.mirrorDir,
		}
		m.snapshots[snapKey] = snap
	}
	snap.pins++
	snap.lastUsed = m.now()
	m.mu.Unlock()

	unpin := func() {
		m.mu.Lock()
		if snap.pins > 0 {
			snap.pins--
		}
		snap.lastUsed = m.now()
		evicted := m.evictSnapshotsLocked()
		m.mu.Unlock()
		m.cleanupEvictedSnapshots(evicted)
	}

	// Prune any unpinned snapshots for this tenant from older tool versions.
	var staleVersionEvicted []evictedSnapshot
	m.mu.Lock()
	for k, existing := range m.snapshots {
		if existing.tenantKey == lease.entry.tenantKey && existing.versionHash != verHash && existing.pins == 0 {
			delete(m.snapshots, k)
			staleVersionEvicted = append(staleVersionEvicted, evictedSnapshot{
				dir:       existing.dir,
				mirrorDir: existing.mirrorDir,
				mirror:    lease.entry,
			})
		}
	}
	m.mu.Unlock()
	m.cleanupEvictedSnapshots(staleVersionEvicted)

	snap.buildMu.Lock()
	defer snap.buildMu.Unlock()

	// Check if a cached snapshot already exists on disk.
	if _, statErr := os.Stat(snapDir); statErr == nil {
		if err := validateWarmBaseSnapshot(ctx, snapDir, baseSHA, devmapBin, baseEnv, noAuthGitEnv); err == nil {
			sizeBytes := dirSizeBytes(snapDir)
			now := m.now()
			_ = os.Chtimes(snapDir, now, now)
			m.mu.Lock()
			snap.sizeBytes = sizeBytes
			snap.lastUsed = now
			evicted := m.evictSnapshotsLocked()
			m.mu.Unlock()
			m.cleanupEvictedSnapshots(evicted)
			return snapDir, unpin, false, nil
		}
		// Cached snapshot is corrupt, locked, or missing its store: discard it
		// and fail closed so the caller falls back to a clean standalone build.
		m.discardSnapshotLocked(lease.entry, snap, noAuthGitEnv)
		unpin()
		return "", func() {}, false, ErrCorruptBaseSnapshot
	}

	// Cold miss: attach a detached worktree at baseSHA from mirror.git and build once.
	if err := os.MkdirAll(filepath.Dir(snapDir), 0o700); err != nil {
		unpin()
		return "", func() {}, false, fmt.Errorf("create base snapshot parent dir: %w", err)
	}

	lease.entry.mu.Lock()
	_, wtErr := runHardenedGit(ctx, lease.entry.mirrorDir, noAuthGitEnv, "worktree", "add", "--detach", "--force", snapDir, baseSHA)
	lease.entry.mu.Unlock()
	if wtErr != nil {
		_ = os.RemoveAll(snapDir)
		unpin()
		return "", func() {}, false, fmt.Errorf("attach warm base worktree: %w", wtErr)
	}

	actualHead, headErr := runHardenedGit(ctx, snapDir, noAuthGitEnv, "rev-parse", "HEAD")
	if headErr != nil || actualHead != baseSHA {
		m.discardSnapshotLocked(lease.entry, snap, noAuthGitEnv)
		unpin()
		return "", func() {}, false, fmt.Errorf("warm base worktree HEAD mismatch: got %q, want %q", actualHead, baseSHA)
	}

	if buildTimeout <= 0 {
		buildTimeout = defaultBaseIndexBuildTimeout
	}
	client := devmap.New(devmapBin, snapDir)
	client.Timeout = buildTimeout
	client.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	if _, buildErr := client.Build(ctx, buildTimeout); buildErr != nil {
		m.discardSnapshotLocked(lease.entry, snap, noAuthGitEnv)
		unpin()
		return "", func() {}, false, fmt.Errorf("warm base devmap build: %w", buildErr)
	}

	if valErr := validateWarmBaseSnapshot(ctx, snapDir, baseSHA, devmapBin, baseEnv, noAuthGitEnv); valErr != nil {
		m.discardSnapshotLocked(lease.entry, snap, noAuthGitEnv)
		unpin()
		return "", func() {}, false, fmt.Errorf("warm base snapshot validation failed: %w", valErr)
	}

	sizeBytes := dirSizeBytes(snapDir)
	now := m.now()
	_ = os.Chtimes(snapDir, now, now)
	m.mu.Lock()
	snap.sizeBytes = sizeBytes
	snap.lastUsed = now
	evicted := m.evictSnapshotsLocked()
	m.mu.Unlock()
	m.cleanupEvictedSnapshots(evicted)
	return snapDir, unpin, true, nil
}

// DiscardBaseSnapshot removes a cached base snapshot after a downstream error
// (such as a failed `devmap seed --stacked`) so subsequent runs do not reuse it.
func (m *RepoCacheManager) DiscardBaseSnapshot(lease *repoLease, toolVersion, baseSHA string, noAuthGitEnv []string) {
	if m == nil || lease == nil || lease.entry == nil {
		return
	}
	verHash := versionSaltHash(toolVersion)
	snapKey := fmt.Sprintf("%s\x00%s\x00%s", lease.entry.tenantKey, verHash, baseSHA)

	m.mu.Lock()
	snap, ok := m.snapshots[snapKey]
	m.mu.Unlock()
	if !ok {
		return
	}
	snap.buildMu.Lock()
	defer snap.buildMu.Unlock()
	m.discardSnapshotLocked(lease.entry, snap, noAuthGitEnv)
}

func (m *RepoCacheManager) discardSnapshotLocked(repo *mirrorEntry, snap *baseSnapshotEntry, noAuthGitEnv []string) {
	if repo != nil {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		repo.mu.Lock()
		_, _ = runHardenedGit(ctx, repo.mirrorDir, noAuthGitEnv, "worktree", "remove", "--force", snap.dir)
		_, _ = runHardenedGit(ctx, repo.mirrorDir, noAuthGitEnv, "worktree", "prune")
		repo.mu.Unlock()
		cancel()
	}
	removeAllWritable(snap.dir)

	m.mu.Lock()
	delete(m.snapshots, snap.key)
	m.mu.Unlock()
}

func validateWarmBaseSnapshot(
	ctx context.Context,
	snapDir string,
	expectedBaseSHA string,
	devmapBin string,
	baseEnv []string,
	noAuthGitEnv []string,
) error {
	actualHead, err := runHardenedGit(ctx, snapDir, noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return fmt.Errorf("rev-parse HEAD: %w", err)
	}
	if actualHead != expectedBaseSHA {
		return fmt.Errorf("HEAD %q != expected %q", actualHead, expectedBaseSHA)
	}
	client := devmap.New(devmapBin, snapDir)
	client.Timeout = 15 * time.Second
	client.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	st, err := client.Status(ctx)
	if err != nil {
		return fmt.Errorf("devmap status: %w", err)
	}
	if !st.QueryReady || st.GenerationID <= 0 || strings.TrimSpace(st.DBPath) == "" {
		return fmt.Errorf("base store not query-ready (ready=%t gen=%d db=%q)", st.QueryReady, st.GenerationID, st.DBPath)
	}
	info, statErr := os.Stat(st.DBPath)
	if statErr != nil || info.IsDir() || info.Size() == 0 {
		return fmt.Errorf("base store file missing or empty at %q", st.DBPath)
	}
	return nil
}

func (m *RepoCacheManager) evictSnapshotsLocked() []evictedSnapshot {
	var totalBytes int64
	for _, s := range m.snapshots {
		totalBytes += s.sizeBytes
	}
	overCount := len(m.snapshots) > m.maxBaseSnapshots
	overBytes := m.maxCacheBytes > 0 && totalBytes > m.maxCacheBytes
	if !overCount && !overBytes {
		return nil
	}
	type cand struct {
		key      string
		snap     *baseSnapshotEntry
		lastUsed time.Time
	}
	cands := make([]cand, 0, len(m.snapshots))
	for k, s := range m.snapshots {
		if s.pins == 0 {
			cands = append(cands, cand{key: k, snap: s, lastUsed: s.lastUsed})
		}
	}
	sort.Slice(cands, func(i, j int) bool {
		if !cands[i].lastUsed.Equal(cands[j].lastUsed) {
			return cands[i].lastUsed.Before(cands[j].lastUsed)
		}
		return cands[i].key < cands[j].key
	})
	var evicted []evictedSnapshot
	for _, c := range cands {
		if len(m.snapshots) <= m.maxBaseSnapshots && (m.maxCacheBytes <= 0 || totalBytes <= m.maxCacheBytes) {
			break
		}
		delete(m.snapshots, c.key)
		totalBytes -= c.snap.sizeBytes
		evicted = append(evicted, evictedSnapshot{
			dir:       c.snap.dir,
			mirrorDir: c.snap.mirrorDir,
			mirror:    m.mirrors[c.snap.tenantKey],
		})
	}
	return evicted
}

func (m *RepoCacheManager) cleanupEvictedSnapshots(evicted []evictedSnapshot) {
	if len(evicted) == 0 {
		return
	}
	mirrorsToPrune := make(map[string]*mirrorEntry)
	for _, item := range evicted {
		removeAllWritable(item.dir)
		// Best-effort remove now-empty versionSaltHash parent directory.
		if parent := filepath.Dir(item.dir); parent != "" {
			_ = os.Remove(parent)
		}
		if item.mirrorDir != "" {
			if _, ok := mirrorsToPrune[item.mirrorDir]; !ok {
				mirrorsToPrune[item.mirrorDir] = item.mirror
			}
		}
	}
	for mirrorDir, entry := range mirrorsToPrune {
		pruneMirrorWorktrees(mirrorDir, entry)
	}
}

func pruneMirrorWorktrees(mirrorDir string, entry *mirrorEntry) {
	info, err := os.Stat(mirrorDir)
	if err != nil || !info.IsDir() {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	env := append(os.Environ(),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)
	if entry != nil {
		entry.mu.Lock()
		_, _ = runHardenedGit(ctx, mirrorDir, env, "worktree", "prune")
		entry.mu.Unlock()
		return
	}
	_, _ = runHardenedGit(ctx, mirrorDir, env, "worktree", "prune")
}

func (m *RepoCacheManager) recoverFromDisk() {
	reposDir := filepath.Join(m.root, "repos")
	tenantEntries, err := os.ReadDir(reposDir)
	if err != nil {
		return
	}

	activeVerHash := ""
	if m.toolVersion != "" {
		activeVerHash = versionSaltHash(m.toolVersion)
	}

	var pruneTargets []struct {
		mirrorDir string
		entry     *mirrorEntry
	}

	for _, te := range tenantEntries {
		tenantKey := te.Name()
		repoDir := filepath.Join(reposDir, tenantKey)
		if !te.IsDir() || !isLowerHex(tenantKey, 32) {
			removeAllWritable(repoDir)
			continue
		}

		info, infoErr := te.Info()
		mirrorLastUsed := m.now()
		if infoErr == nil {
			mirrorLastUsed = info.ModTime()
		}
		mirrorDir := filepath.Join(repoDir, "mirror.git")
		entry := &mirrorEntry{
			tenantKey: tenantKey,
			repoDir:   repoDir,
			mirrorDir: mirrorDir,
			lastUsed:  mirrorLastUsed,
		}
		m.mirrors[tenantKey] = entry

		basesDir := filepath.Join(repoDir, "bases")
		basesInfo, basesErr := os.Lstat(basesDir)
		if basesErr != nil {
			continue
		}
		if !basesInfo.IsDir() {
			removeAllWritable(basesDir)
			continue
		}

		needsPrune := false
		verEntries, readErr := os.ReadDir(basesDir)
		if readErr != nil {
			continue
		}
		for _, ve := range verEntries {
			verHash := ve.Name()
			verDir := filepath.Join(basesDir, verHash)
			if !ve.IsDir() || !isLowerHex(verHash, 16) {
				removeAllWritable(verDir)
				needsPrune = true
				continue
			}
			if activeVerHash != "" && verHash != activeVerHash {
				removeAllWritable(verDir)
				needsPrune = true
				continue
			}

			shaEntries, shaReadErr := os.ReadDir(verDir)
			if shaReadErr != nil {
				continue
			}
			for _, se := range shaEntries {
				baseSHA := se.Name()
				snapDir := filepath.Join(verDir, baseSHA)
				if !se.IsDir() || !gitrev.IsSHA40(baseSHA) {
					removeAllWritable(snapDir)
					needsPrune = true
					continue
				}
				snapInfo, snapInfoErr := se.Info()
				snapLastUsed := mirrorLastUsed
				if snapInfoErr == nil {
					snapLastUsed = snapInfo.ModTime()
				}
				if snapLastUsed.After(entry.lastUsed) {
					entry.lastUsed = snapLastUsed
				}
				snapKey := fmt.Sprintf("%s\x00%s\x00%s", tenantKey, verHash, baseSHA)
				m.snapshots[snapKey] = &baseSnapshotEntry{
					key:         snapKey,
					tenantKey:   tenantKey,
					versionHash: verHash,
					baseSHA:     baseSHA,
					dir:         snapDir,
					mirrorDir:   mirrorDir,
					sizeBytes:   dirSizeBytes(snapDir),
					lastUsed:    snapLastUsed,
				}
			}
		}

		if needsPrune {
			pruneTargets = append(pruneTargets, struct {
				mirrorDir string
				entry     *mirrorEntry
			}{mirrorDir: mirrorDir, entry: entry})
		}
	}

	for _, target := range pruneTargets {
		pruneMirrorWorktrees(target.mirrorDir, target.entry)
	}

	m.mu.Lock()
	evicted := m.evictSnapshotsLocked()
	m.evictMirrorsLocked()
	m.mu.Unlock()
	m.cleanupEvictedSnapshots(evicted)
}

func isLowerHex(s string, wantLen int) bool {
	if len(s) != wantLen {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
			return false
		}
	}
	return true
}

func dirSizeBytes(root string) int64 {
	var total int64
	_ = filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.Type().IsRegular() {
			if info, infoErr := d.Info(); infoErr == nil {
				total += info.Size()
			}
		}
		return nil
	})
	return total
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
		if e.pins == 0 && !m.hasPinnedSnapshotLocked(k) {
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
		for sk, snap := range m.snapshots {
			if snap.tenantKey == c.key {
				delete(m.snapshots, sk)
			}
		}
		removeAllWritable(c.entry.repoDir)
	}
}

func (m *RepoCacheManager) hasPinnedSnapshotLocked(tenantKey string) bool {
	for _, snap := range m.snapshots {
		if snap.tenantKey == tenantKey && snap.pins > 0 {
			return true
		}
	}
	return false
}

// removeAllWritable restores owner write bits before os.RemoveAll so read-only
// immutable stacked base directories (chmod 0555/0444 by `devmap seed --stacked`)
// can be cleanly evicted or discarded.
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
