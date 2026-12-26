// Package repocache implements the sandboxed repository mirror and BaseSHA
// DevMap snapshot cache service shared by `devcouncil-app` (`prgateapp`) and
// stateless `manvi-review-worker` processes.
//
// Security boundaries:
//   - Credential isolation: only the authenticated ingress endpoint
//     (`/v1/repo-cache/sync-and-lease`) accepts a GitHub installation token to
//     refresh tenant-isolated warm bare mirrors, and immediately purges
//     askpass/token files after `git fetch`.
//   - Tenant isolation: mirrors and snapshots are strictly partitioned by
//     `(installation_id, owner, repo)`. Checkout lease tokens are HMAC-signed,
//     short-lived (capped at 20m), scoped to one
//     `(installation_id, owner, repo, base_sha, head_sha)` tuple, and verified
//     fail-closed on every `/v1/repo-cache/redeem` request.
//   - Untrusted code safety: every git subprocess runs with
//     `core.hooksPath=/dev/null`, `core.fsmonitor=false`,
//     `protocol.file.allow=never` (except internal local-mirror fetches), and
//     `submodule.recurse=false`.
package repocache

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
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

	subprocessWaitDelay      = 5 * time.Second
	defaultInitialFetchDepth = 50
	defaultMaxFetchDepth     = 2000
	defaultMaxDeepenAttempts = 8

	// trashDirName is the CacheRoot subdirectory holding evicted tenant
	// directories until they are deleted. It is outside repos/, which
	// RunJanitor scans for tenants.
	trashDirName = "trash"
)

// RepoCacheConfig configures persistent per-repository warm bare git mirrors
// under CacheRoot. BaseSHA DevMap snapshots are managed separately by
// SnapshotCache.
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
	// Deletions a previous process did not finish.
	removeAllWritable(filepath.Join(absRoot, trashDirName))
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

// SetNow overrides the clock used for LRU timestamps (intended for tests).
func (m *RepoCacheManager) SetNow(now func() time.Time) {
	if m == nil || now == nil {
		return
	}
	m.mu.Lock()
	m.now = now
	m.mu.Unlock()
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
	noAuthEnv := StartupNoAuthGitEnv()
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
			trash := ""
			m.mu.Lock()
			if entry, exists := m.mirrors[tenantKey]; !exists || entry.pins == 0 {
				if moved, err := m.trashTenantLocked(repoDir); err == nil {
					trash = moved
					delete(m.mirrors, tenantKey)
				}
			}
			m.mu.Unlock()
			removeAllWritable(trash)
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
		// The clock starts with the lock held, as in cleanupContext.
		entry.mu.Lock()
		pruneCtx, cancel := context.WithTimeout(ctx, worktreeCleanupTimeout)
		_, _ = RunHardenedGit(pruneCtx, mirrorDir, noAuthEnv, "worktree", "prune")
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

// StartupNoAuthGitEnv returns a minimal non-interactive git environment without
// any GitHub or host credentials.
func StartupNoAuthGitEnv() []string {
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

// RunHardenedGit executes git in dir with hooks, fsmonitor, file:// protocol,
// submodule recursion, and symlinks disabled.
func RunHardenedGit(ctx context.Context, dir string, env []string, args ...string) (string, error) {
	hardened := append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
		"-c", "core.symlinks=false",
	}, args...)
	return runGitWithArgs(ctx, dir, env, hardened, args[0])
}

func runLocalMirrorGit(ctx context.Context, dir string, env []string, args ...string) (string, error) {
	hardened := append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=always",
		"-c", "submodule.recurse=false",
		"-c", "core.symlinks=false",
	}, args...)
	return runGitWithArgs(ctx, dir, env, hardened, args[0])
}

func runGitWithArgs(ctx context.Context, dir string, env []string, fullArgs []string, verb string) (string, error) {
	cmd, err := proc.CommandOutside(ctx, "git", dir, env, fullArgs...)
	if err != nil {
		return "", fmt.Errorf("git %s failed: %w", verb, err)
	}
	cmd.WaitDelay = subprocessWaitDelay
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return "", fmt.Errorf("git %s did not finish within the run's deadline", verb)
	}
	if err != nil {
		return "", fmt.Errorf("git %s failed: %w", verb, err)
	}
	return strings.TrimSpace(stdout.String()), nil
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

// TenantKey computes a collision-resistant, path-safe tenant partition key
// for (installationID, owner, repo).
func TenantKey(installationID int64, owner, repo string) string {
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
// `devmap --version` and caches the result.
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

// RepoLease pins a tenant-isolated warm bare mirror against eviction until
// Release is called.
type RepoLease struct {
	mgr   *RepoCacheManager
	entry *mirrorEntry
}

// MirrorDir returns the on-disk path of the pinned bare git mirror.
func (l *RepoLease) MirrorDir() string {
	if l == nil || l.entry == nil {
		return ""
	}
	return l.entry.mirrorDir
}

// RepoDir returns the tenant directory containing mirror.git.
func (l *RepoLease) RepoDir() string {
	if l == nil || l.entry == nil {
		return ""
	}
	return l.entry.repoDir
}

// FetchScratchDir returns the path reserved for History.ScratchDir. It sits
// beside mirror.git so that eviction removes both.
func (l *RepoLease) FetchScratchDir() string {
	if l == nil || l.entry == nil {
		return ""
	}
	return filepath.Join(l.entry.repoDir, "fetch.git")
}

// TenantKey returns the hashed tenant partition key for this lease.
func (l *RepoLease) TenantKey() string {
	if l == nil || l.entry == nil {
		return ""
	}
	return l.entry.tenantKey
}

// Lock acquires the per-mirror mutex serializing mutating git operations.
func (l *RepoLease) Lock() {
	if l != nil && l.entry != nil {
		l.entry.mu.Lock()
	}
}

// Unlock releases the per-mirror mutex.
func (l *RepoLease) Unlock() {
	if l != nil && l.entry != nil {
		l.entry.mu.Unlock()
	}
}

// AddDetachedWorktree attaches a detached git worktree at worktreeDir for
// commitSHA against the pinned bare mirror, serialized under the per-mirror
// mutex with hardened git flags.
func (l *RepoLease) AddDetachedWorktree(ctx context.Context, env []string, worktreeDir, commitSHA string) error {
	if l == nil || l.entry == nil || strings.TrimSpace(l.entry.mirrorDir) == "" {
		return errors.New("repo lease is not active")
	}
	if strings.TrimSpace(worktreeDir) == "" {
		return errors.New("worktree directory is required")
	}
	if strings.TrimSpace(commitSHA) == "" {
		return errors.New("commit SHA is required")
	}
	if len(env) == 0 {
		env = StartupNoAuthGitEnv()
	}
	entry := l.entry
	entry.mu.Lock()
	defer entry.mu.Unlock()
	_, err := RunHardenedGit(ctx, entry.mirrorDir, env, "worktree", "add", "--detach", "--force", worktreeDir, commitSHA)
	return err
}

// worktreeCleanupTimeout bounds one remove or prune once the mirror is locked.
const worktreeCleanupTimeout = 10 * time.Second

// cleanupContext starts the clock of a cleanup command. It is called with the
// mirror mutex held: the mutex ignores contexts, so a deadline set before
// waiting for another worker's fetch would already have passed, and the
// worktree entry would be left behind.
func cleanupContext(ctx context.Context) (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.WithoutCancel(ctx), worktreeCleanupTimeout)
}

// RemoveWorktree forcefully detaches worktreeDir from the pinned bare mirror,
// serialized under the per-mirror mutex with hardened git flags. It runs even
// when ctx is done; see cleanupContext.
func (l *RepoLease) RemoveWorktree(ctx context.Context, env []string, worktreeDir string) error {
	if l == nil || l.entry == nil || strings.TrimSpace(l.entry.mirrorDir) == "" {
		return errors.New("repo lease is not active")
	}
	if strings.TrimSpace(worktreeDir) == "" {
		return errors.New("worktree directory is required")
	}
	if len(env) == 0 {
		env = StartupNoAuthGitEnv()
	}
	entry := l.entry
	entry.mu.Lock()
	defer entry.mu.Unlock()
	ctx, cancel := cleanupContext(ctx)
	defer cancel()
	_, err := RunHardenedGit(ctx, entry.mirrorDir, env, "worktree", "remove", "--force", worktreeDir)
	return err
}

// PruneWorktrees prunes stale worktree administrative metadata from the pinned
// bare mirror, serialized under the per-mirror mutex with hardened git flags.
// Like RemoveWorktree, it runs even when ctx is done.
func (l *RepoLease) PruneWorktrees(ctx context.Context, env []string) error {
	if l == nil || l.entry == nil || strings.TrimSpace(l.entry.mirrorDir) == "" {
		return errors.New("repo lease is not active")
	}
	if len(env) == 0 {
		env = StartupNoAuthGitEnv()
	}
	entry := l.entry
	entry.mu.Lock()
	defer entry.mu.Unlock()
	ctx, cancel := cleanupContext(ctx)
	defer cancel()
	_, err := RunHardenedGit(ctx, entry.mirrorDir, env, "worktree", "prune")
	return err
}

// Release unpins the mirror, updates its tracked disk size and LRU timestamp,
// and triggers bounded eviction if needed.
func (l *RepoLease) Release() {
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
func (m *RepoCacheManager) AcquireRepo(installationID int64, owner, repo string) (*RepoLease, error) {
	if m == nil {
		return nil, errors.New("repo cache manager is nil")
	}
	tenantKey := TenantKey(installationID, owner, repo)
	repoDir := filepath.Join(m.root, "repos", tenantKey)
	mirrorDir := filepath.Join(repoDir, "mirror.git")

	m.mu.Lock()
	// Under m.mu, so an eviction cannot move the directory away before the pin.
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		m.mu.Unlock()
		return nil, fmt.Errorf("create tenant cache dir: %w", err)
	}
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

	return &RepoLease{mgr: m, entry: entry}, nil
}

// DiscardMirror removes a corrupted mirror directory so the next request
// rebuilds cleanly.
func (m *RepoCacheManager) DiscardMirror(lease *RepoLease) {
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

// SyncMirrorParams specifies the parameters for refreshing a tenant-isolated
// warm bare mirror up to (BaseSHA, HeadSHA) with a merge-base reachable.
type SyncMirrorParams struct {
	InstallationID    int64
	Owner             string
	Repo              string
	CloneURL          string
	InstallToken      string
	BaseSHA           string
	HeadSHA           string
	InitialFetchDepth int
	MaxFetchDepth     int
	MaxDeepenAttempts int
}

// SyncMirror refreshes (or initializes) the tenant-isolated warm bare mirror
// for (InstallationID, Owner, Repo) so both BaseSHA and HeadSHA and their
// merge-base are present locally. Any GitHub installation token is written to
// an ephemeral 0600 file for GIT_ASKPASS and purged immediately after fetch.
func (m *RepoCacheManager) SyncMirror(ctx context.Context, p SyncMirrorParams) error {
	if m == nil {
		return errors.New("repo cache manager is nil")
	}
	if p.InstallationID <= 0 || strings.TrimSpace(p.Owner) == "" || strings.TrimSpace(p.Repo) == "" {
		return errors.New("sync mirror requires positive installation_id, owner, and repo")
	}
	if !gitrev.IsSHA40(p.BaseSHA) || !gitrev.IsSHA40(p.HeadSHA) {
		return errors.New("sync mirror requires 40-hex base_sha and head_sha")
	}
	cloneURL := strings.TrimSpace(p.CloneURL)
	if cloneURL == "" {
		return errors.New("repository clone URL is empty")
	}
	if !strings.HasPrefix(cloneURL, "https://") && !prgate.IsLoopbackHTTPURL(cloneURL) {
		return errors.New("refusing non-HTTPS repository clone URL")
	}

	lease, err := m.AcquireRepo(p.InstallationID, p.Owner, p.Repo)
	if err != nil {
		return err
	}
	defer lease.Release()

	authDir, err := os.MkdirTemp("", "devcouncil-repocache-auth-*")
	if err != nil {
		return fmt.Errorf("create ephemeral auth dir: %w", err)
	}
	defer os.RemoveAll(authDir)

	noAuthEnv := StartupNoAuthGitEnv()
	fetchEnv := append([]string(nil), noAuthEnv...)
	if tok := strings.TrimSpace(p.InstallToken); tok != "" {
		tokenPath := filepath.Join(authDir, "token")
		askpassPath := filepath.Join(authDir, "askpass.sh")
		if err := os.WriteFile(tokenPath, []byte(tok), 0o600); err != nil {
			return err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			return err
		}
		fetchEnv = append(fetchEnv, "GIT_ASKPASS="+askpassPath)
	}

	initialDepth := p.InitialFetchDepth
	if initialDepth <= 0 {
		initialDepth = defaultInitialFetchDepth
	}
	maxDepth := p.MaxFetchDepth
	if maxDepth <= 0 {
		maxDepth = defaultMaxFetchDepth
	}
	if maxDepth < initialDepth {
		maxDepth = initialDepth
	}
	maxDeepen := p.MaxDeepenAttempts
	if maxDeepen <= 0 {
		maxDeepen = defaultMaxDeepenAttempts
	}

	lease.Lock()
	defer lease.Unlock()

	mirrorDir := lease.MirrorDir()
	mirrorGit := func(env []string, args ...string) (string, error) {
		return RunHardenedGit(ctx, mirrorDir, env, args...)
	}

	needInit := false
	if _, statErr := os.Stat(filepath.Join(mirrorDir, "HEAD")); statErr != nil {
		needInit = true
	} else if out, checkErr := mirrorGit(noAuthEnv, "rev-parse", "--is-bare-repository"); checkErr != nil || out != "true" {
		removeAllWritable(mirrorDir)
		needInit = true
	}
	if needInit {
		if err := os.MkdirAll(mirrorDir, 0o700); err != nil {
			return fmt.Errorf("create warm mirror dir: %w", err)
		}
		if _, err := mirrorGit(noAuthEnv, "init", "--bare", "--quiet"); err != nil {
			return err
		}
	}

	if _, err := mirrorGit(noAuthEnv, "remote", "get-url", "origin"); err == nil {
		if _, err := mirrorGit(noAuthEnv, "remote", "set-url", "origin", cloneURL); err != nil {
			return err
		}
	} else {
		if _, err := mirrorGit(noAuthEnv, "remote", "add", "origin", cloneURL); err != nil {
			return err
		}
	}

	h := &History{
		GitDir:            mirrorDir,
		ScratchDir:        lease.FetchScratchDir(),
		RemoteURL:         cloneURL,
		FetchEnv:          fetchEnv,
		NoAuthEnv:         noAuthEnv,
		InitialDepth:      initialDepth,
		MaxDepth:          maxDepth,
		MaxDeepenAttempts: maxDeepen,
		Maintain:          true,
	}
	return h.EnsureMergeBases(ctx, RevPair{A: p.BaseSHA, B: p.HeadSHA})
}

// ExportCheckoutArchive materializes a self-contained, credential-free git
// checkout at headSHA (with baseSHA reachable for diffing) from the warm bare
// mirror, optionally embeds a restored BaseSHA DevMap snapshot under
// `.devcouncil/devmap.sqlite`, and writes it as a gzip-compressed tar stream to w.
func (m *RepoCacheManager) ExportCheckoutArchive(
	ctx context.Context,
	w io.Writer,
	installationID int64,
	owner, repo, baseSHA, headSHA string,
	snapCache *SnapshotCache,
	snapKey *SnapshotKey,
) error {
	if m == nil {
		return errors.New("repo cache manager is nil")
	}
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return errors.New("export requires 40-hex base_sha and head_sha")
	}

	lease, err := m.AcquireRepo(installationID, owner, repo)
	if err != nil {
		return err
	}
	defer lease.Release()

	stageDir, err := os.MkdirTemp("", "devcouncil-repocache-export-*")
	if err != nil {
		return fmt.Errorf("create export staging dir: %w", err)
	}
	defer removeAllWritable(stageDir)

	repoDir := filepath.Join(stageDir, "repo")
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		return err
	}

	noAuthEnv := StartupNoAuthGitEnv()

	// Hold the per-mirror lock while reading objects out of the bare mirror.
	lease.Lock()
	mirrorDir := lease.MirrorDir()
	if _, statErr := os.Stat(filepath.Join(mirrorDir, "HEAD")); statErr != nil {
		lease.Unlock()
		return fmt.Errorf("warm mirror not found for %s/%s", owner, repo)
	}
	if !commitExists(ctx, mirrorDir, noAuthEnv, baseSHA) || !commitExists(ctx, mirrorDir, noAuthEnv, headSHA) {
		lease.Unlock()
		return fmt.Errorf("requested commits (%s, %s) are not present in warm mirror", baseSHA, headSHA)
	}
	// The mirror synced for this lease may since have been evicted and rebuilt
	// with less history, and the archive inherits its shallow boundary.
	if _, err := VerifiedMergeBase(ctx, mirrorDir, noAuthEnv, baseSHA, headSHA); err != nil {
		lease.Unlock()
		return err
	}

	if _, err := RunHardenedGit(ctx, repoDir, noAuthEnv, "init", "--quiet"); err != nil {
		lease.Unlock()
		return err
	}
	// Persisted, not only passed with -c: a symlink is checked out as a plain
	// file, and a worker's ordinary git would report each one as a type change.
	if _, err := RunHardenedGit(ctx, repoDir, noAuthEnv, "config", "core.symlinks", "false"); err != nil {
		lease.Unlock()
		return err
	}
	// Fetch only the requested commits from the local bare mirror using
	// protocol.file.allow=always (internal trusted mirror path only), with hooks
	// and submodules strictly disabled.
	if _, err := runLocalMirrorGit(ctx, repoDir, noAuthEnv, "fetch", "--no-tags", mirrorDir, baseSHA, headSHA); err != nil {
		lease.Unlock()
		return fmt.Errorf("fetch commits from warm mirror: %w", err)
	}
	lease.Unlock()

	// Detach HEAD at headSHA without any remote configured (no host paths or tokens).
	if _, err := RunHardenedGit(ctx, repoDir, noAuthEnv, "checkout", "--detach", "--quiet", headSHA); err != nil {
		return fmt.Errorf("checkout head commit: %w", err)
	}
	// Remove FETCH_HEAD which contains the local mirror path.
	_ = os.Remove(filepath.Join(repoDir, ".git", "FETCH_HEAD"))

	// Optionally embed a restored BaseSHA DevMap snapshot if available.
	if snapCache != nil && snapKey != nil && snapKey.Valid() {
		embedSnapshot(snapCache, *snapKey, filepath.Join(stageDir, "snapshot"), filepath.Join(repoDir, snapshotStoreDir), DefaultMaxSnapshotBytes)
	}

	return writeTarGzDir(w, repoDir)
}

// embedSnapshot moves the snapshot for key into dstStore, or leaves it out: a
// worker can build cold, but it cannot redeem an archive its extractor refuses,
// so a snapshot over limit is omitted. It is restored beside the checkout first,
// so that leaving it out never removes a file the repository tracks there.
func embedSnapshot(cache *SnapshotCache, key SnapshotKey, restoreDir, dstStore string, limit int64) {
	if _, err := cache.Restore(key, restoreDir); err != nil {
		// A corrupt snapshot is evicted by Restore.
		return
	}
	entries, err := os.ReadDir(restoreDir)
	if err != nil {
		return
	}
	// The extractor counts what the repository tracks there against the same
	// limit.
	total := dirSizeBytes(dstStore)
	for _, entry := range entries {
		info, err := entry.Info()
		if err != nil {
			return
		}
		total += info.Size()
		// A tracked file of the same name is part of the checkout.
		if _, err := os.Lstat(filepath.Join(dstStore, entry.Name())); !errors.Is(err, fs.ErrNotExist) {
			return
		}
	}
	if total > limit || len(entries) == 0 || os.MkdirAll(dstStore, 0o700) != nil {
		return
	}
	for _, entry := range entries {
		if os.Rename(filepath.Join(restoreDir, entry.Name()), filepath.Join(dstStore, entry.Name())) != nil {
			return
		}
	}
}

func commitExists(ctx context.Context, repoDir string, env []string, sha string) bool {
	if !gitrev.IsSHA40(sha) {
		return false
	}
	_, err := RunHardenedGit(ctx, repoDir, env, "cat-file", "-e", sha+"^{commit}")
	return err == nil
}

func writeTarGzDir(w io.Writer, rootDir string) error {
	gz := gzip.NewWriter(w)
	tw := tar.NewWriter(gz)

	err := filepath.WalkDir(rootDir, func(path string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if path == rootDir {
			return nil
		}
		rel, err := filepath.Rel(rootDir, path)
		if err != nil {
			return err
		}
		rel = filepath.ToSlash(rel)
		if rel == "." || rel == "" || strings.HasPrefix(rel, "..") {
			return nil
		}
		info, err := d.Info()
		if err != nil {
			return err
		}
		var linkTarget string
		if info.Mode()&os.ModeSymlink != 0 {
			linkTarget, err = os.Readlink(path)
			if err != nil {
				return err
			}
		} else if !info.IsDir() && !info.Mode().IsRegular() {
			// Skip special files (FIFOs, sockets, device nodes).
			return nil
		}
		hdr, err := tar.FileInfoHeader(info, linkTarget)
		if err != nil {
			return err
		}
		hdr.Name = rel
		if info.IsDir() && !strings.HasSuffix(hdr.Name, "/") {
			hdr.Name += "/"
		}
		if err := tw.WriteHeader(hdr); err != nil {
			return err
		}
		if info.Mode().IsRegular() {
			f, err := os.Open(path)
			if err != nil {
				return err
			}
			_, copyErr := io.Copy(tw, f)
			closeErr := f.Close()
			if copyErr != nil {
				return copyErr
			}
			if closeErr != nil {
				return closeErr
			}
		}
		return nil
	})
	if err != nil {
		_ = tw.Close()
		_ = gz.Close()
		return err
	}
	if err := tw.Close(); err != nil {
		_ = gz.Close()
		return err
	}
	return gz.Close()
}

// trashTenantLocked moves a tenant directory out of repos/ to a unique trash
// path, which the caller deletes after releasing m.mu. A later AcquireRepo of
// the same tenant then starts from a fresh directory instead of sharing a path
// with the deletion. A directory that is already gone returns "".
func (m *RepoCacheManager) trashTenantLocked(repoDir string) (string, error) {
	trashRoot := filepath.Join(m.root, trashDirName)
	if err := os.MkdirAll(trashRoot, 0o700); err != nil {
		return "", err
	}
	slot, err := os.MkdirTemp(trashRoot, "evicted-*")
	if err != nil {
		return "", err
	}
	if err := os.Rename(repoDir, filepath.Join(slot, filepath.Base(repoDir))); err != nil {
		_ = os.Remove(slot)
		if errors.Is(err, os.ErrNotExist) {
			return "", nil
		}
		return "", err
	}
	return slot, nil
}

// evictMirrorsLocked drops unpinned mirrors until the limits hold and returns
// their trash paths for cleanupEvictedMirrors.
func (m *RepoCacheManager) evictMirrorsLocked() []string {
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
	var evicted []string
	for _, c := range cands {
		if len(m.mirrors) <= m.maxMirrors && (m.maxBytes <= 0 || m.totalBytesLocked() <= m.maxBytes) {
			break
		}
		trash, err := m.trashTenantLocked(c.entry.repoDir)
		if err != nil {
			// Still on disk, so it stays tracked and counted.
			continue
		}
		delete(m.mirrors, c.key)
		evicted = append(evicted, trash)
	}
	return evicted
}

// cleanupEvictedMirrors deletes trash paths. It needs no lock: nothing else
// refers to them.
func (m *RepoCacheManager) cleanupEvictedMirrors(trash []string) {
	for _, p := range trash {
		removeAllWritable(p)
	}
}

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
