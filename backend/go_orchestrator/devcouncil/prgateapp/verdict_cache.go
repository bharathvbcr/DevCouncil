package prgateapp

import (
	"container/list"
	"fmt"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// DefaultVerdictCacheTTL bounds how long cached deterministic verdicts remain valid.
	DefaultVerdictCacheTTL = 30 * time.Minute
	// DefaultVerdictCacheMaxEntries bounds memory usage of the verdict cache.
	DefaultVerdictCacheMaxEntries = 2048
)

// VerdictCacheEntry stores public deterministic verification verdicts for a
// pull request or merge group.
//
// Privacy invariant: VerdictCacheEntry MUST NEVER store InternalReviewSlice or
// raw source code payloads.
type VerdictCacheEntry struct {
	InstallationID int64
	Owner          string
	Repo           string
	BaseRef        string
	BaseSHA        string
	HeadSHA        string
	TargetPatchID  string
	ToolVersion    string
	PRGate         prgate.Report
	Verify         VerifyReport
	// TouchedFiles records the union of changed files and blast-affected files
	// so clean-rebase patch-ID hits can verify that no overlapping base files
	// changed between the cached BaseSHA and the rebased BaseSHA.
	TouchedFiles []string
	CreatedAt    time.Time
	ExpiresAt    time.Time
}

type verdictCacheItem struct {
	shaKey   string
	patchKey string
	entry    VerdictCacheEntry
}

// VerdictCache is a concurrency-safe, bounded, TTL-scoped LRU cache for public
// deterministic PR Gate and Verify verdicts.
//
// Tenant isolation: all keys are partitioned by (installationID, owner, repo)
// and salted with ToolVersion (binary version + DevMap schema version).
type VerdictCache struct {
	mu         sync.Mutex
	ttl        time.Duration
	maxEntries int
	now        func() time.Time
	lru        *list.List
	bySHA      map[string]*list.Element
	byPatchID  map[string]*list.Element
}

// NewVerdictCache constructs a bounded, TTL-scoped VerdictCache.
func NewVerdictCache(ttl time.Duration, maxEntries int) *VerdictCache {
	if ttl <= 0 {
		ttl = DefaultVerdictCacheTTL
	}
	if maxEntries <= 0 {
		maxEntries = DefaultVerdictCacheMaxEntries
	}
	return &VerdictCache{
		ttl:        ttl,
		maxEntries: maxEntries,
		now:        time.Now,
		lru:        list.New(),
		bySHA:      make(map[string]*list.Element),
		byPatchID:  make(map[string]*list.Element),
	}
}

func verdictSHAKey(installationID int64, owner, repo, baseSHA, headSHA, toolVersion string) string {
	return fmt.Sprintf(
		"%d\x00%s\x00%s\x00%s\x00%s\x00%s",
		installationID,
		strings.ToLower(strings.TrimSpace(owner)),
		strings.ToLower(strings.TrimSpace(repo)),
		strings.TrimSpace(baseSHA),
		strings.TrimSpace(headSHA),
		strings.TrimSpace(toolVersion),
	)
}

func verdictPatchKey(installationID int64, owner, repo, baseRef, patchID, toolVersion string) string {
	patchID = strings.TrimSpace(patchID)
	if patchID == "" {
		return ""
	}
	return fmt.Sprintf(
		"%d\x00%s\x00%s\x00%s\x00%s\x00%s",
		installationID,
		strings.ToLower(strings.TrimSpace(owner)),
		strings.ToLower(strings.TrimSpace(repo)),
		normalizeBranchRef(baseRef),
		patchID,
		strings.TrimSpace(toolVersion),
	)
}

func cloneVerdictEntry(e VerdictCacheEntry) VerdictCacheEntry {
	out := e
	if len(e.TouchedFiles) > 0 {
		out.TouchedFiles = append([]string(nil), e.TouchedFiles...)
	}
	return out
}

// LookupBySHA returns a non-expired cached verdict matching the exact
// (installationID, owner, repo, baseSHA, headSHA, toolVersion) tuple.
func (c *VerdictCache) LookupBySHA(installationID int64, owner, repo, baseSHA, headSHA, toolVersion string) (VerdictCacheEntry, bool) {
	if c == nil {
		return VerdictCacheEntry{}, false
	}
	key := verdictSHAKey(installationID, owner, repo, baseSHA, headSHA, toolVersion)

	c.mu.Lock()
	defer c.mu.Unlock()

	now := c.now()
	elem, ok := c.bySHA[key]
	if !ok {
		return VerdictCacheEntry{}, false
	}
	item := elem.Value.(*verdictCacheItem)
	if !now.Before(item.entry.ExpiresAt) {
		c.removeElementLocked(elem)
		return VerdictCacheEntry{}, false
	}
	c.lru.MoveToFront(elem)
	return cloneVerdictEntry(item.entry), true
}

// LookupByPatchID returns a non-expired cached verdict matching
// (installationID, owner, repo, baseRef, targetPatchID, toolVersion).
func (c *VerdictCache) LookupByPatchID(installationID int64, owner, repo, baseRef, targetPatchID, toolVersion string) (VerdictCacheEntry, bool) {
	if c == nil {
		return VerdictCacheEntry{}, false
	}
	key := verdictPatchKey(installationID, owner, repo, baseRef, targetPatchID, toolVersion)
	if key == "" {
		return VerdictCacheEntry{}, false
	}

	c.mu.Lock()
	defer c.mu.Unlock()

	now := c.now()
	elem, ok := c.byPatchID[key]
	if !ok {
		return VerdictCacheEntry{}, false
	}
	item := elem.Value.(*verdictCacheItem)
	if !now.Before(item.entry.ExpiresAt) {
		c.removeElementLocked(elem)
		return VerdictCacheEntry{}, false
	}
	c.lru.MoveToFront(elem)
	return cloneVerdictEntry(item.entry), true
}

// Store records a public deterministic verdict into the cache.
// Degraded or error PRGate outcomes are never cached (fail-closed).
func (c *VerdictCache) Store(entry VerdictCacheEntry) {
	if c == nil {
		return
	}
	if strings.TrimSpace(entry.Owner) == "" || strings.TrimSpace(entry.Repo) == "" {
		return
	}
	if strings.TrimSpace(entry.BaseSHA) == "" || strings.TrimSpace(entry.HeadSHA) == "" {
		return
	}
	if entry.PRGate.Outcome == prgate.OutcomeError ||
		entry.PRGate.Outcome == "" ||
		len(entry.PRGate.Degraded) > 0 ||
		entry.PRGate.Summary.Degraded > 0 ||
		len(entry.PRGate.Blast.Degraded) > 0 ||
		entry.PRGate.Blast.Error {
		return
	}

	shaKey := verdictSHAKey(entry.InstallationID, entry.Owner, entry.Repo, entry.BaseSHA, entry.HeadSHA, entry.ToolVersion)
	patchKey := verdictPatchKey(entry.InstallationID, entry.Owner, entry.Repo, entry.BaseRef, entry.TargetPatchID, entry.ToolVersion)

	c.mu.Lock()
	defer c.mu.Unlock()

	now := c.now()
	c.evictExpiredLocked(now)

	entry.CreatedAt = now
	entry.ExpiresAt = now.Add(c.ttl)
	if len(entry.TouchedFiles) > 0 {
		entry.TouchedFiles = dedupAndSortStrings(entry.TouchedFiles)
	}
	stored := cloneVerdictEntry(entry)

	if existing, ok := c.bySHA[shaKey]; ok {
		c.removeElementLocked(existing)
	}
	if patchKey != "" {
		if existing, ok := c.byPatchID[patchKey]; ok {
			// Keep the previous SHA entry intact if it was a different commit,
			// just repoint byPatchID to the newest commit for this patch-id.
			prevItem := existing.Value.(*verdictCacheItem)
			if prevItem.patchKey == patchKey {
				prevItem.patchKey = ""
			}
			delete(c.byPatchID, patchKey)
		}
	}

	for c.lru.Len() >= c.maxEntries {
		oldest := c.lru.Back()
		if oldest == nil {
			break
		}
		c.removeElementLocked(oldest)
	}

	item := &verdictCacheItem{
		shaKey:   shaKey,
		patchKey: patchKey,
		entry:    stored,
	}
	elem := c.lru.PushFront(item)
	c.bySHA[shaKey] = elem
	if patchKey != "" {
		c.byPatchID[patchKey] = elem
	}
}

// Len returns the current number of entries held in the cache.
func (c *VerdictCache) Len() int {
	if c == nil {
		return 0
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.lru.Len()
}

func (c *VerdictCache) removeElementLocked(elem *list.Element) {
	item := elem.Value.(*verdictCacheItem)
	if cur, ok := c.bySHA[item.shaKey]; ok && cur == elem {
		delete(c.bySHA, item.shaKey)
	}
	if item.patchKey != "" {
		if cur, ok := c.byPatchID[item.patchKey]; ok && cur == elem {
			delete(c.byPatchID, item.patchKey)
		}
	}
	c.lru.Remove(elem)
}

func (c *VerdictCache) evictExpiredLocked(now time.Time) {
	for elem := c.lru.Back(); elem != nil; {
		prev := elem.Prev()
		item := elem.Value.(*verdictCacheItem)
		if !now.Before(item.entry.ExpiresAt) {
			c.removeElementLocked(elem)
		}
		elem = prev
	}
}

// collectReportTouchedFiles returns the sorted unique set of files touched or
// affected by a PRGate report so clean-rebase cache lookups can verify that
// none of those files changed on the base branch.
func collectReportTouchedFiles(report prgate.Report, extraPaths []string) []string {
	seen := make(map[string]struct{}, len(extraPaths)+len(report.Findings))
	add := func(p string) {
		p = strings.TrimSpace(p)
		if p != "" {
			seen[p] = struct{}{}
		}
	}
	for _, p := range extraPaths {
		add(p)
	}
	for _, f := range report.Findings {
		add(f.Path)
	}
	if len(seen) == 0 {
		return nil
	}
	out := make([]string, 0, len(seen))
	for p := range seen {
		out = append(out, p)
	}
	sort.Strings(out)
	return out
}
