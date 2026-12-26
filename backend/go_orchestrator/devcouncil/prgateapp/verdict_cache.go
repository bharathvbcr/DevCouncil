package prgateapp

import (
	"container/list"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// DefaultVerdictTTL bounds how long cached deterministic verdicts remain valid.
	DefaultVerdictTTL = 24 * time.Hour
	// DefaultVerdictMaxEntries caps memory usage of the in-memory VerdictCache.
	DefaultVerdictMaxEntries = 4_096
)

// VerdictCommitKey uniquely identifies a deterministic PR Gate + Verify verdict
// for an exact (baseSHA, headSHA) commit pair, strictly partitioned by tenant
// (installationID, owner, repo) and salted with toolVersion.
type VerdictCommitKey struct {
	InstallationID int64
	Owner          string
	Repo           string
	BaseSHA        string
	HeadSHA        string
	ToolVersion    string
}

func (k VerdictCommitKey) normalize() VerdictCommitKey {
	return VerdictCommitKey{
		InstallationID: k.InstallationID,
		Owner:          strings.ToLower(strings.TrimSpace(k.Owner)),
		Repo:           strings.ToLower(strings.TrimSpace(k.Repo)),
		BaseSHA:        strings.ToLower(strings.TrimSpace(k.BaseSHA)),
		HeadSHA:        strings.ToLower(strings.TrimSpace(k.HeadSHA)),
		ToolVersion:    strings.TrimSpace(k.ToolVersion),
	}
}

func (k VerdictCommitKey) valid() bool {
	return k.InstallationID > 0 && k.Owner != "" && k.Repo != "" &&
		k.BaseSHA != "" && k.HeadSHA != "" && k.ToolVersion != ""
}

// VerdictPatchKey uniquely identifies a deterministic verdict by an exact,
// whitespace-sensitive SHA-256 diff digest on a target base branch, strictly
// partitioned by tenant (installationID, owner, repo) and salted with
// toolVersion.
type VerdictPatchKey struct {
	InstallationID  int64
	Owner           string
	Repo            string
	BaseRef         string
	ExactDiffDigest string
	ToolVersion     string
}

func (k VerdictPatchKey) normalize() VerdictPatchKey {
	return VerdictPatchKey{
		InstallationID:  k.InstallationID,
		Owner:           strings.ToLower(strings.TrimSpace(k.Owner)),
		Repo:            strings.ToLower(strings.TrimSpace(k.Repo)),
		BaseRef:         strings.TrimSpace(k.BaseRef),
		ExactDiffDigest: strings.ToLower(strings.TrimSpace(k.ExactDiffDigest)),
		ToolVersion:     strings.TrimSpace(k.ToolVersion),
	}
}

func (k VerdictPatchKey) valid() bool {
	return k.InstallationID > 0 && k.Owner != "" && k.Repo != "" &&
		k.BaseRef != "" && k.ExactDiffDigest != "" && k.ToolVersion != ""
}

// CachedVerdict holds deterministic, non-degraded PR Gate and Verify reports
// (plus optional non-degraded Dedup metadata) for reuse on reopens, merge_group
// transitions, and clean rebases.
//
// Privacy invariant: CachedVerdict NEVER stores InternalReviewSlice source
// context or private diff hunks.
type CachedVerdict struct {
	PRGate             prgate.Report `json:"pr_gate"`
	Verify             VerifyReport  `json:"verify"`
	Dedup              DedupReport   `json:"dedup"`
	DedupValid         bool          `json:"dedup_valid"`
	BaseSHA            string        `json:"base_sha"`
	HeadSHA            string        `json:"head_sha"`
	ChangedFiles       []string      `json:"changed_files,omitempty"`
	BlastComplete      bool          `json:"blast_complete,omitempty"`
	ImpactedFiles      []string      `json:"impacted_files,omitempty"`
	TouchedSymbols     []string      `json:"touched_symbols,omitempty"`
	SiblingFingerprint string        `json:"sibling_fingerprint,omitempty"`
}

func cloneCachedVerdict(v CachedVerdict) CachedVerdict {
	raw, err := json.Marshal(v)
	if err != nil {
		return v
	}
	var out CachedVerdict
	if err := json.Unmarshal(raw, &out); err != nil {
		return v
	}
	return out
}

type verdictEntry struct {
	commitKey VerdictCommitKey
	patchKey  VerdictPatchKey
	hasPatch  bool
	verdict   CachedVerdict
	expiresAt time.Time
	elem      *list.Element
}

// VerdictCache is a concurrency-safe, bounded LRU+TTL in-memory cache of
// deterministic PR Gate verdicts partitioned by (installationID, owner, repo).
type VerdictCache struct {
	mu         sync.Mutex
	ttl        time.Duration
	maxEntries int
	now        func() time.Time
	byCommit   map[VerdictCommitKey]*verdictEntry
	byPatch    map[VerdictPatchKey]*verdictEntry
	lru        *list.List // front = most recently used
}

// NewVerdictCache constructs a bounded VerdictCache with TTL expiration and LRU
// eviction.
func NewVerdictCache(ttl time.Duration, maxEntries int) *VerdictCache {
	if ttl <= 0 {
		ttl = DefaultVerdictTTL
	}
	if maxEntries <= 0 {
		maxEntries = DefaultVerdictMaxEntries
	}
	return &VerdictCache{
		ttl:        ttl,
		maxEntries: maxEntries,
		now:        time.Now,
		byCommit:   make(map[VerdictCommitKey]*verdictEntry),
		byPatch:    make(map[VerdictPatchKey]*verdictEntry),
		lru:        list.New(),
	}
}

// GetByCommit returns a cloned CachedVerdict for an exact (baseSHA, headSHA)
// commit pair if present and unexpired.
func (c *VerdictCache) GetByCommit(key VerdictCommitKey) (CachedVerdict, bool) {
	if c == nil {
		return CachedVerdict{}, false
	}
	k := key.normalize()
	if !k.valid() {
		return CachedVerdict{}, false
	}

	c.mu.Lock()
	defer c.mu.Unlock()

	now := c.now()
	entry, ok := c.byCommit[k]
	if !ok {
		return CachedVerdict{}, false
	}
	if !now.Before(entry.expiresAt) {
		c.removeEntryLocked(entry)
		return CachedVerdict{}, false
	}
	c.lru.MoveToFront(entry.elem)
	return cloneCachedVerdict(entry.verdict), true
}

// GetByPatchID returns a cloned CachedVerdict for a (baseRef, diffDigest)
// entry if present and unexpired.
func (c *VerdictCache) GetByPatchID(key VerdictPatchKey) (CachedVerdict, bool) {
	if c == nil {
		return CachedVerdict{}, false
	}
	k := key.normalize()
	if !k.valid() {
		return CachedVerdict{}, false
	}

	c.mu.Lock()
	defer c.mu.Unlock()

	now := c.now()
	entry, ok := c.byPatch[k]
	if !ok {
		return CachedVerdict{}, false
	}
	if !now.Before(entry.expiresAt) {
		c.removeEntryLocked(entry)
		return CachedVerdict{}, false
	}
	c.lru.MoveToFront(entry.elem)
	return cloneCachedVerdict(entry.verdict), true
}

// Put stores a deterministic verdict indexed by commitKey and optionally by
// patchKey (when patchKey is valid). Existing entries for commitKey are
// replaced cleanly.
func (c *VerdictCache) Put(commitKey VerdictCommitKey, patchKey VerdictPatchKey, verdict CachedVerdict) {
	if c == nil {
		return
	}
	ck := commitKey.normalize()
	if !ck.valid() {
		return
	}
	pk := patchKey.normalize()
	hasPatch := pk.valid()

	cloned := cloneCachedVerdict(verdict)
	if len(cloned.ChangedFiles) > 0 {
		cloned.ChangedFiles = dedupAndSortStrings(cloned.ChangedFiles)
	}
	if cloned.BlastComplete && cloned.PRGate.Blast.Complete && !cloned.PRGate.Blast.Error && len(cloned.PRGate.Blast.Degraded) == 0 {
		if len(cloned.ImpactedFiles) > 0 {
			cloned.ImpactedFiles = dedupAndSortStrings(cloned.ImpactedFiles)
		}
		if len(cloned.TouchedSymbols) > 0 {
			cloned.TouchedSymbols = dedupAndSortStrings(cloned.TouchedSymbols)
		}
	} else {
		cloned.BlastComplete = false
		cloned.ImpactedFiles = nil
		cloned.TouchedSymbols = nil
	}

	c.mu.Lock()
	defer c.mu.Unlock()

	now := c.now()
	c.evictExpiredLocked(now)

	if existing, ok := c.byCommit[ck]; ok {
		c.removeEntryLocked(existing)
	}

	entry := &verdictEntry{
		commitKey: ck,
		patchKey:  pk,
		hasPatch:  hasPatch,
		verdict:   cloned,
		expiresAt: now.Add(c.ttl),
	}
	entry.elem = c.lru.PushFront(entry)
	c.byCommit[ck] = entry
	if hasPatch {
		c.byPatch[pk] = entry
	}

	for c.lru.Len() > c.maxEntries {
		back := c.lru.Back()
		if back == nil {
			break
		}
		c.removeEntryLocked(back.Value.(*verdictEntry))
	}
}

// UpdateDedup updates the cached Dedup report and sibling fingerprint on an
// existing exact commit-pair entry without disturbing its PRGate/Verify results.
func (c *VerdictCache) UpdateDedup(commitKey VerdictCommitKey, dedup DedupReport, dedupValid bool, siblingFP string) {
	if c == nil {
		return
	}
	ck := commitKey.normalize()
	if !ck.valid() {
		return
	}

	c.mu.Lock()
	defer c.mu.Unlock()

	now := c.now()
	entry, ok := c.byCommit[ck]
	if !ok {
		return
	}
	if !now.Before(entry.expiresAt) {
		c.removeEntryLocked(entry)
		return
	}
	updated := cloneCachedVerdict(CachedVerdict{
		Dedup:              dedup,
		DedupValid:         dedupValid,
		SiblingFingerprint: siblingFP,
	})
	entry.verdict.Dedup = updated.Dedup
	entry.verdict.DedupValid = updated.DedupValid
	entry.verdict.SiblingFingerprint = updated.SiblingFingerprint
	c.lru.MoveToFront(entry.elem)
}

// Len returns the number of active entries currently tracked by commit key.
func (c *VerdictCache) Len() int {
	if c == nil {
		return 0
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.byCommit)
}

func (c *VerdictCache) removeEntryLocked(entry *verdictEntry) {
	if entry == nil {
		return
	}
	if entry.elem != nil {
		c.lru.Remove(entry.elem)
		entry.elem = nil
	}
	delete(c.byCommit, entry.commitKey)
	if entry.hasPatch {
		if cur, ok := c.byPatch[entry.patchKey]; ok && cur == entry {
			delete(c.byPatch, entry.patchKey)
		}
	}
}

func (c *VerdictCache) evictExpiredLocked(now time.Time) {
	for elem := c.lru.Back(); elem != nil; {
		prev := elem.Prev()
		entry := elem.Value.(*verdictEntry)
		if !now.Before(entry.expiresAt) {
			c.removeEntryLocked(entry)
		}
		elem = prev
	}
}

// isPRGateReportDegraded reports whether a prgate.Report contains degraded
// stages or execution errors and therefore must not be cached as a
// deterministic verdict.
func isPRGateReportDegraded(r prgate.Report) bool {
	return len(r.Degraded) > 0 ||
		r.Summary.Degraded > 0 ||
		len(r.Blast.Degraded) > 0 ||
		r.Blast.Error ||
		r.Outcome == prgate.OutcomeError
}

// isVerifyReportCacheable reports whether a VerifyReport completed
// deterministically (non-degraded) and is safe to cache.
func isVerifyReportCacheable(r VerifyReport) bool {
	if r.Verdict == "" || r.Verdict == VerifyVerdictDegraded {
		return false
	}
	return len(r.Degraded) == 0
}

// isDedupReportCacheable reports whether a DedupReport completed cleanly
// without degraded signals or a degraded merge-queue plan. An advisory code
// does not fail the check, but it means a comparison did not run, so the next
// delivery must retry it instead of replaying the gap.
func isDedupReportCacheable(r DedupReport) bool {
	if len(r.Degraded) > 0 || len(r.Advisory) > 0 {
		return false
	}
	if mergeQueuePlanIsDegraded(r.MergeQueuePlan) {
		return false
	}
	return true
}

// siblingSetFingerprint returns a deterministic digest of the discovered
// sibling set, inspected count, degradation codes, and event context so exact
// commit-pair hits can skip sibling overlap re-verification when nothing changed.
func siblingSetFingerprint(siblings []SiblingPR, inspectedCount int, dedupDegraded []string, eventType string, pullNumber int) string {
	h := sha256.New()
	fmt.Fprintf(h, "v1\x00%s\x00%d\x00%d\n", strings.TrimSpace(eventType), pullNumber, inspectedCount)

	sortedDeg := dedupAndSortStrings(dedupDegraded)
	for _, d := range sortedDeg {
		fmt.Fprintf(h, "deg:%s\n", d)
	}

	sortedSibs := make([]SiblingPR, len(siblings))
	copy(sortedSibs, siblings)
	sort.Slice(sortedSibs, func(i, j int) bool {
		if sortedSibs[i].Number != sortedSibs[j].Number {
			return sortedSibs[i].Number < sortedSibs[j].Number
		}
		return sortedSibs[i].HeadSHA < sortedSibs[j].HeadSHA
	})
	for _, s := range sortedSibs {
		fmt.Fprintf(h, "sib:%d:%s:%s:", s.Number, strings.ToLower(strings.TrimSpace(s.BaseSHA)), strings.ToLower(strings.TrimSpace(s.HeadSHA)))
		paths := dedupAndSortStrings(s.OverlappingPaths)
		h.Write([]byte(strings.Join(paths, "\x00")))
		h.Write([]byte{'\n'})
	}
	return hex.EncodeToString(h.Sum(nil))
}
