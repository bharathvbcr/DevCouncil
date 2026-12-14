package prdedup

import (
	"container/list"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// DefaultPRIndexTTL bounds how long an unrefreshed PR entry stays active.
	DefaultPRIndexTTL = 7 * 24 * time.Hour
	// DefaultMaxEntriesPerRepo caps indexed open PRs per repository.
	DefaultMaxEntriesPerRepo = 500
	// DefaultMaxEntriesGlobal caps total indexed open PRs across all repositories.
	DefaultMaxEntriesGlobal = 10_000
	// snapshotSchemaVersion versions the on-disk PRIndex snapshot JSON envelope.
	snapshotSchemaVersion = "devcouncil.pr_index/v1"
)

// PREntry stores the privacy-safe fingerprint of one open pull request.
// It NEVER stores raw symbol names — only repo-scoped 64-hex SHA-256 digests.
type PREntry struct {
	Repo               string    `json:"repo"`
	Number             int       `json:"number"`
	BaseBranch         string    `json:"base_branch,omitempty"`
	BaseSHA            string    `json:"base_sha,omitempty"`
	HeadSHA            string    `json:"head_sha"`
	PatchID            string    `json:"patch_id,omitempty"`
	EmptyDiff          bool      `json:"empty_diff,omitempty"`
	ChangedFiles       []string  `json:"changed_files,omitempty"`
	SeedSymbolHashes   []string  `json:"seed_symbol_hashes,omitempty"`
	ImpactSymbolHashes []string  `json:"impact_symbol_hashes,omitempty"`
	UpdatedAt          time.Time `json:"updated_at"`
}

// SymbolOverlap summarizes a cross-PR semantic symbol overlap without exposing
// raw symbol names — only peer PR number, overlap counts, and validated paths.
type SymbolOverlap struct {
	PeerPR            int      `json:"peer_pr"`
	OverlapCount      int      `json:"overlap_count"`
	SeedToSeedCount   int      `json:"seed_to_seed_count"`
	SeedToImpactCount int      `json:"seed_to_impact_count"`
	ImpactToSeedCount int      `json:"impact_to_seed_count"`
	PeerChangedFiles  []string `json:"peer_changed_files,omitempty"`
}

// IndexCheckResult is the deterministic collision report returned by LookupCollisions.
type IndexCheckResult struct {
	DuplicateOfPRs []int           `json:"duplicate_of_prs,omitempty"`
	CanonicalPR    int             `json:"canonical_pr,omitempty"`
	SymbolOverlaps []SymbolOverlap `json:"symbol_overlaps,omitempty"`
	IndexedPeers   int             `json:"indexed_peers"`
}

// IndexStore abstracts repo-scoped PR fingerprint storage so single-replica
// deployments can use file-backed PRIndex while multi-replica deployments can
// swap in a shared backend without changing prgateapp webhook handling.
type IndexStore interface {
	Upsert(entry PREntry) error
	Remove(repo string, prNumber int) error
	Get(repo string, prNumber int) (PREntry, bool)
	LookupCollisions(repo string, candidate PREntry) IndexCheckResult
	RepoCount(repo string) int
	RepoInitialized(repo string) bool
	MarkRepoInitialized(repo string)
	Snapshot() error
}

// PRIndexConfig configures bounds, TTL, and optional single-replica snapshot persistence.
type PRIndexConfig struct {
	MaxEntriesPerRepo int
	MaxEntriesGlobal  int
	TTL               time.Duration
	SnapshotPath      string
	Now               func() time.Time
}

type prKey struct {
	repo   string
	number int
}

type prNode struct {
	entry     PREntry
	globalEl  *list.Element
	repoEl    *list.Element
	expiresAt time.Time
}

type repoBucket struct {
	byPR         map[int]*prNode
	byPatchID    map[string]map[int]struct{}
	bySeedHash   map[string]map[int]struct{}
	byImpactHash map[string]map[int]struct{}
	lru          *list.List // front = most recently used, back = least recently used
	initialized  bool
}

func newRepoBucket() *repoBucket {
	return &repoBucket{
		byPR:         make(map[int]*prNode),
		byPatchID:    make(map[string]map[int]struct{}),
		bySeedHash:   make(map[string]map[int]struct{}),
		byImpactHash: make(map[string]map[int]struct{}),
		lru:          list.New(),
	}
}

// PRIndex is a concurrency-safe, bounded, repo-scoped in-memory index with
// optional atomic file-backed snapshot persistence (designed for single-replica
// `devcouncil-app` deployments, matching DeliveryCache).
type PRIndex struct {
	mu                sync.Mutex
	maxEntriesPerRepo int
	maxEntriesGlobal  int
	ttl               time.Duration
	snapshotPath      string
	now               func() time.Time

	repos     map[string]*repoBucket
	globalLRU *list.List // stores prKey; front = MRU, back = LRU
}

// NewPRIndex constructs an empty PRIndex with bounded defaults.
func NewPRIndex(cfg PRIndexConfig) *PRIndex {
	maxPerRepo := cfg.MaxEntriesPerRepo
	if maxPerRepo <= 0 {
		maxPerRepo = DefaultMaxEntriesPerRepo
	}
	maxGlobal := cfg.MaxEntriesGlobal
	if maxGlobal <= 0 {
		maxGlobal = DefaultMaxEntriesGlobal
	}
	if maxGlobal < maxPerRepo {
		maxGlobal = maxPerRepo
	}
	ttl := cfg.TTL
	if ttl <= 0 {
		ttl = DefaultPRIndexTTL
	}
	nowFn := cfg.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	return &PRIndex{
		maxEntriesPerRepo: maxPerRepo,
		maxEntriesGlobal:  maxGlobal,
		ttl:               ttl,
		snapshotPath:      strings.TrimSpace(cfg.SnapshotPath),
		now:               nowFn,
		repos:             make(map[string]*repoBucket),
		globalLRU:         list.New(),
	}
}

// OpenPRIndex creates a PRIndex and, if cfg.SnapshotPath is set and exists,
// loads its persisted snapshot. It ALWAYS returns a usable *PRIndex: if the
// snapshot file is missing, it returns (idx, nil); if the file is corrupt or
// unreadable, it returns an empty *PRIndex alongside the load error so callers
// can log and fall back to bounded backfill.
func OpenPRIndex(cfg PRIndexConfig) (*PRIndex, error) {
	idx := NewPRIndex(cfg)
	if idx.snapshotPath == "" {
		return idx, nil
	}
	if err := idx.loadSnapshot(); err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return idx, nil
		}
		// Reset to a clean empty index so partial corrupt data is never retained.
		idx = NewPRIndex(cfg)
		return idx, err
	}
	return idx, nil
}

// Upsert validates, sanitizes, and inserts or updates an open PR entry in the
// repo-scoped index, enforcing per-repo and global LRU caps and TTL.
func (idx *PRIndex) Upsert(entry PREntry) error {
	norm, err := idx.normalizeEntry(entry)
	if err != nil {
		return err
	}

	idx.mu.Lock()
	now := idx.now()
	if norm.UpdatedAt.IsZero() {
		norm.UpdatedAt = now
	}
	idx.evictExpiredLocked(now)

	bucket := idx.getOrCreateBucketLocked(norm.Repo)
	bucket.initialized = true

	if existing, ok := bucket.byPR[norm.Number]; ok {
		idx.removeNodeLocked(bucket, existing)
	}

	// Enforce per-repo cap via LRU eviction.
	for len(bucket.byPR) >= idx.maxEntriesPerRepo {
		back := bucket.lru.Back()
		if back == nil {
			break
		}
		prNum := back.Value.(int)
		if victim, ok := bucket.byPR[prNum]; ok {
			idx.removeNodeLocked(bucket, victim)
		} else {
			bucket.lru.Remove(back)
		}
	}

	// Enforce global cap via global LRU eviction.
	for idx.globalLRU.Len() >= idx.maxEntriesGlobal {
		back := idx.globalLRU.Back()
		if back == nil {
			break
		}
		key := back.Value.(prKey)
		if victimBucket, ok := idx.repos[key.repo]; ok {
			if victim, ok := victimBucket.byPR[key.number]; ok {
				idx.removeNodeLocked(victimBucket, victim)
				continue
			}
		}
		idx.globalLRU.Remove(back)
	}

	node := &prNode{
		entry:     norm,
		expiresAt: norm.UpdatedAt.Add(idx.ttl),
	}
	node.repoEl = bucket.lru.PushFront(norm.Number)
	node.globalEl = idx.globalLRU.PushFront(prKey{repo: norm.Repo, number: norm.Number})
	bucket.byPR[norm.Number] = node
	idx.indexNodeLocked(bucket, node)

	snapBytes, snapErr := idx.marshalSnapshotLocked()
	path := idx.snapshotPath
	idx.mu.Unlock()

	if path != "" {
		if snapErr != nil {
			return snapErr
		}
		return writeSnapshotAtomic(path, snapBytes)
	}
	return nil
}

// Remove evicts a pull request from the repo-scoped index (e.g. on `pull_request` `closed`).
func (idx *PRIndex) Remove(repo string, prNumber int) error {
	repoKey := NormalizeRepoKey(repo)
	if repoKey == "" || prNumber <= 0 {
		return nil
	}

	idx.mu.Lock()
	bucket, ok := idx.repos[repoKey]
	if !ok {
		idx.mu.Unlock()
		return nil
	}
	node, exists := bucket.byPR[prNumber]
	if !exists {
		idx.mu.Unlock()
		return nil
	}
	idx.removeNodeLocked(bucket, node)
	snapBytes, snapErr := idx.marshalSnapshotLocked()
	path := idx.snapshotPath
	idx.mu.Unlock()

	if path != "" {
		if snapErr != nil {
			return snapErr
		}
		return writeSnapshotAtomic(path, snapBytes)
	}
	return nil
}

// Get retrieves a non-expired PR entry by repo and PR number.
func (idx *PRIndex) Get(repo string, prNumber int) (PREntry, bool) {
	repoKey := NormalizeRepoKey(repo)
	if repoKey == "" || prNumber <= 0 {
		return PREntry{}, false
	}
	idx.mu.Lock()
	defer idx.mu.Unlock()

	now := idx.now()
	idx.evictExpiredLocked(now)

	bucket, ok := idx.repos[repoKey]
	if !ok {
		return PREntry{}, false
	}
	node, exists := bucket.byPR[prNumber]
	if !exists {
		return PREntry{}, false
	}
	return cloneEntry(node.entry), true
}

// LookupCollisions performs O(1) patch-ID duplicate lookup and inverted-index
// DevMap symbol-overlap lookup against all active peer PRs in the same repo.
// Peer PRs matching candidate.Number or candidate.HeadSHA (when non-empty) are
// excluded so a PR or its merge-queue candidate never collides with itself.
func (idx *PRIndex) LookupCollisions(repo string, candidate PREntry) IndexCheckResult {
	repoKey := NormalizeRepoKey(repo)
	if repoKey == "" {
		return IndexCheckResult{}
	}

	idx.mu.Lock()
	defer idx.mu.Unlock()

	now := idx.now()
	idx.evictExpiredLocked(now)

	bucket, ok := idx.repos[repoKey]
	if !ok {
		return IndexCheckResult{}
	}

	isSelf := func(peer *prNode) bool {
		if candidate.Number > 0 && peer.entry.Number == candidate.Number {
			return true
		}
		if candidate.HeadSHA != "" && peer.entry.HeadSHA == candidate.HeadSHA {
			return true
		}
		return false
	}

	indexedPeers := 0
	for _, node := range bucket.byPR {
		if !isSelf(node) {
			indexedPeers++
		}
	}

	res := IndexCheckResult{
		IndexedPeers: indexedPeers,
	}

	// 1. O(1) exact patch-ID duplicate lookup.
	patchID := strings.TrimSpace(candidate.PatchID)
	if !candidate.EmptyDiff && patchID != "" && patchID != "empty" {
		if peers, found := bucket.byPatchID[patchID]; found {
			for peerNum := range peers {
				peerNode, ok := bucket.byPR[peerNum]
				if !ok || isSelf(peerNode) {
					continue
				}
				res.DuplicateOfPRs = append(res.DuplicateOfPRs, peerNum)
			}
			sort.Ints(res.DuplicateOfPRs)
			if len(res.DuplicateOfPRs) > 0 {
				canonical := res.DuplicateOfPRs[0]
				if candidate.Number > 0 && candidate.Number < canonical {
					canonical = candidate.Number
				}
				res.CanonicalPR = canonical
			}
		}
	}

	// 2. Inverted-index DevMap symbol-overlap lookup:
	//    - candidate.Seed   ∩ peer.Seed
	//    - candidate.Seed   ∩ peer.Impact
	//    - candidate.Impact ∩ peer.Seed
	type overlapAccum struct {
		union        map[string]struct{}
		seedToSeed   map[string]struct{}
		seedToImpact map[string]struct{}
		impactToSeed map[string]struct{}
	}
	overlaps := make(map[int]*overlapAccum)
	getAccum := func(peerNum int) *overlapAccum {
		acc, exists := overlaps[peerNum]
		if !exists {
			acc = &overlapAccum{
				union:        make(map[string]struct{}),
				seedToSeed:   make(map[string]struct{}),
				seedToImpact: make(map[string]struct{}),
				impactToSeed: make(map[string]struct{}),
			}
			overlaps[peerNum] = acc
		}
		return acc
	}

	for _, h := range candidate.SeedSymbolHashes {
		if !IsHexSHA256(h) {
			continue
		}
		if peers, found := bucket.bySeedHash[h]; found {
			for peerNum := range peers {
				peerNode, ok := bucket.byPR[peerNum]
				if !ok || isSelf(peerNode) {
					continue
				}
				acc := getAccum(peerNum)
				acc.union[h] = struct{}{}
				acc.seedToSeed[h] = struct{}{}
			}
		}
		if peers, found := bucket.byImpactHash[h]; found {
			for peerNum := range peers {
				peerNode, ok := bucket.byPR[peerNum]
				if !ok || isSelf(peerNode) {
					continue
				}
				acc := getAccum(peerNum)
				acc.union[h] = struct{}{}
				acc.seedToImpact[h] = struct{}{}
			}
		}
	}

	for _, h := range candidate.ImpactSymbolHashes {
		if !IsHexSHA256(h) {
			continue
		}
		if peers, found := bucket.bySeedHash[h]; found {
			for peerNum := range peers {
				peerNode, ok := bucket.byPR[peerNum]
				if !ok || isSelf(peerNode) {
					continue
				}
				acc := getAccum(peerNum)
				acc.union[h] = struct{}{}
				acc.impactToSeed[h] = struct{}{}
			}
		}
	}

	if len(overlaps) > 0 {
		peerNums := make([]int, 0, len(overlaps))
		for peerNum := range overlaps {
			peerNums = append(peerNums, peerNum)
		}
		sort.Ints(peerNums)
		res.SymbolOverlaps = make([]SymbolOverlap, 0, len(peerNums))
		for _, peerNum := range peerNums {
			acc := overlaps[peerNum]
			var peerFiles []string
			if peerNode, ok := bucket.byPR[peerNum]; ok && len(peerNode.entry.ChangedFiles) > 0 {
				peerFiles = append([]string(nil), peerNode.entry.ChangedFiles...)
			}
			res.SymbolOverlaps = append(res.SymbolOverlaps, SymbolOverlap{
				PeerPR:            peerNum,
				OverlapCount:      len(acc.union),
				SeedToSeedCount:   len(acc.seedToSeed),
				SeedToImpactCount: len(acc.seedToImpact),
				ImpactToSeedCount: len(acc.impactToSeed),
				PeerChangedFiles:  peerFiles,
			})
		}
	}

	return res
}

// RepoCount returns the number of active non-expired PR entries for repo.
func (idx *PRIndex) RepoCount(repo string) int {
	repoKey := NormalizeRepoKey(repo)
	if repoKey == "" {
		return 0
	}
	idx.mu.Lock()
	defer idx.mu.Unlock()
	idx.evictExpiredLocked(idx.now())
	bucket, ok := idx.repos[repoKey]
	if !ok {
		return 0
	}
	return len(bucket.byPR)
}

// RepoInitialized reports whether repo has been initialized via snapshot load,
// webhook upsert, or bounded backfill.
func (idx *PRIndex) RepoInitialized(repo string) bool {
	repoKey := NormalizeRepoKey(repo)
	if repoKey == "" {
		return false
	}
	idx.mu.Lock()
	defer idx.mu.Unlock()
	bucket, ok := idx.repos[repoKey]
	return ok && bucket.initialized
}

// MarkRepoInitialized marks repo as initialized (even when it has 0 open PRs).
func (idx *PRIndex) MarkRepoInitialized(repo string) {
	repoKey := NormalizeRepoKey(repo)
	if repoKey == "" {
		return
	}
	idx.mu.Lock()
	bucket := idx.getOrCreateBucketLocked(repoKey)
	bucket.initialized = true
	idx.mu.Unlock()
}

// Snapshot persists the current index state atomically if SnapshotPath is set.
func (idx *PRIndex) Snapshot() error {
	idx.mu.Lock()
	path := idx.snapshotPath
	if path == "" {
		idx.mu.Unlock()
		return nil
	}
	idx.evictExpiredLocked(idx.now())
	data, err := idx.marshalSnapshotLocked()
	idx.mu.Unlock()
	if err != nil {
		return err
	}
	return writeSnapshotAtomic(path, data)
}

func (idx *PRIndex) getOrCreateBucketLocked(repoKey string) *repoBucket {
	bucket, ok := idx.repos[repoKey]
	if !ok {
		bucket = newRepoBucket()
		idx.repos[repoKey] = bucket
	}
	return bucket
}

func (idx *PRIndex) indexNodeLocked(bucket *repoBucket, node *prNode) {
	e := node.entry
	if !e.EmptyDiff && e.PatchID != "" && e.PatchID != "empty" {
		if bucket.byPatchID[e.PatchID] == nil {
			bucket.byPatchID[e.PatchID] = make(map[int]struct{})
		}
		bucket.byPatchID[e.PatchID][e.Number] = struct{}{}
	}
	for _, h := range e.SeedSymbolHashes {
		if bucket.bySeedHash[h] == nil {
			bucket.bySeedHash[h] = make(map[int]struct{})
		}
		bucket.bySeedHash[h][e.Number] = struct{}{}
	}
	for _, h := range e.ImpactSymbolHashes {
		if bucket.byImpactHash[h] == nil {
			bucket.byImpactHash[h] = make(map[int]struct{})
		}
		bucket.byImpactHash[h][e.Number] = struct{}{}
	}
}

func (idx *PRIndex) removeNodeLocked(bucket *repoBucket, node *prNode) {
	e := node.entry
	delete(bucket.byPR, e.Number)
	if node.repoEl != nil {
		bucket.lru.Remove(node.repoEl)
		node.repoEl = nil
	}
	if node.globalEl != nil {
		idx.globalLRU.Remove(node.globalEl)
		node.globalEl = nil
	}
	if !e.EmptyDiff && e.PatchID != "" && e.PatchID != "empty" {
		if set := bucket.byPatchID[e.PatchID]; set != nil {
			delete(set, e.Number)
			if len(set) == 0 {
				delete(bucket.byPatchID, e.PatchID)
			}
		}
	}
	for _, h := range e.SeedSymbolHashes {
		if set := bucket.bySeedHash[h]; set != nil {
			delete(set, e.Number)
			if len(set) == 0 {
				delete(bucket.bySeedHash, h)
			}
		}
	}
	for _, h := range e.ImpactSymbolHashes {
		if set := bucket.byImpactHash[h]; set != nil {
			delete(set, e.Number)
			if len(set) == 0 {
				delete(bucket.byImpactHash, h)
			}
		}
	}
}

func (idx *PRIndex) evictExpiredLocked(now time.Time) {
	for _, bucket := range idx.repos {
		for _, node := range bucket.byPR {
			if !now.Before(node.expiresAt) {
				idx.removeNodeLocked(bucket, node)
			}
		}
	}
}

func (idx *PRIndex) normalizeEntry(e PREntry) (PREntry, error) {
	repoKey := NormalizeRepoKey(e.Repo)
	if repoKey == "" || !strings.Contains(repoKey, "/") {
		return PREntry{}, fmt.Errorf("invalid repository key %q", e.Repo)
	}
	if e.Number <= 0 {
		return PREntry{}, fmt.Errorf("invalid pull request number %d", e.Number)
	}

	out := PREntry{
		Repo:       repoKey,
		Number:     e.Number,
		BaseBranch: strings.TrimSpace(e.BaseBranch),
		BaseSHA:    strings.TrimSpace(e.BaseSHA),
		HeadSHA:    strings.TrimSpace(e.HeadSHA),
		PatchID:    strings.TrimSpace(e.PatchID),
		EmptyDiff:  e.EmptyDiff,
		UpdatedAt:  e.UpdatedAt,
	}

	if len(e.ChangedFiles) > 0 {
		seen := make(map[string]struct{}, len(e.ChangedFiles))
		for _, p := range e.ChangedFiles {
			p = strings.TrimSpace(p)
			if p == "" {
				continue
			}
			if p != "[withheld-secret-path]" {
				if err := gitrev.CheckRepoPath(p); err != nil {
					continue
				}
			}
			if _, dup := seen[p]; !dup {
				seen[p] = struct{}{}
				out.ChangedFiles = append(out.ChangedFiles, p)
			}
		}
		sort.Strings(out.ChangedFiles)
	}

	out.SeedSymbolHashes = filterValidHashes(e.SeedSymbolHashes)
	out.ImpactSymbolHashes = filterValidHashes(e.ImpactSymbolHashes)
	return out, nil
}

func filterValidHashes(hashes []string) []string {
	if len(hashes) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(hashes))
	out := make([]string, 0, len(hashes))
	for _, h := range hashes {
		h = strings.TrimSpace(h)
		if !IsHexSHA256(h) {
			continue
		}
		if _, dup := seen[h]; dup {
			continue
		}
		seen[h] = struct{}{}
		out = append(out, h)
	}
	sort.Strings(out)
	return out
}

func cloneEntry(e PREntry) PREntry {
	out := e
	if len(e.ChangedFiles) > 0 {
		out.ChangedFiles = append([]string(nil), e.ChangedFiles...)
	}
	if len(e.SeedSymbolHashes) > 0 {
		out.SeedSymbolHashes = append([]string(nil), e.SeedSymbolHashes...)
	}
	if len(e.ImpactSymbolHashes) > 0 {
		out.ImpactSymbolHashes = append([]string(nil), e.ImpactSymbolHashes...)
	}
	return out
}

type indexSnapshot struct {
	Schema           string    `json:"schema"`
	InitializedRepos []string  `json:"initialized_repos,omitempty"`
	Entries          []PREntry `json:"entries"`
}

func (idx *PRIndex) marshalSnapshotLocked() ([]byte, error) {
	if idx.snapshotPath == "" {
		return nil, nil
	}
	snap := indexSnapshot{
		Schema:  snapshotSchemaVersion,
		Entries: make([]PREntry, 0, idx.globalLRU.Len()),
	}
	repoNames := make([]string, 0, len(idx.repos))
	for r := range idx.repos {
		repoNames = append(repoNames, r)
	}
	sort.Strings(repoNames)
	for _, r := range repoNames {
		bucket := idx.repos[r]
		if bucket.initialized {
			snap.InitializedRepos = append(snap.InitializedRepos, r)
		}
		nums := make([]int, 0, len(bucket.byPR))
		for n := range bucket.byPR {
			nums = append(nums, n)
		}
		sort.Ints(nums)
		for _, n := range nums {
			snap.Entries = append(snap.Entries, cloneEntry(bucket.byPR[n].entry))
		}
	}
	data, err := json.MarshalIndent(snap, "", "  ")
	if err != nil {
		return nil, fmt.Errorf("marshal PRIndex snapshot: %w", err)
	}
	return append(data, '\n'), nil
}

func (idx *PRIndex) loadSnapshot() error {
	raw, err := os.ReadFile(idx.snapshotPath)
	if err != nil {
		return err
	}
	var snap indexSnapshot
	if err := json.Unmarshal(raw, &snap); err != nil {
		return fmt.Errorf("decode PRIndex snapshot: %w", err)
	}
	if snap.Schema != snapshotSchemaVersion {
		return fmt.Errorf("unexpected PRIndex snapshot schema %q", snap.Schema)
	}

	idx.mu.Lock()
	defer idx.mu.Unlock()
	now := idx.now()
	for _, r := range snap.InitializedRepos {
		repoKey := NormalizeRepoKey(r)
		if repoKey != "" && strings.Contains(repoKey, "/") {
			bucket := idx.getOrCreateBucketLocked(repoKey)
			bucket.initialized = true
		}
	}
	for _, entry := range snap.Entries {
		norm, err := idx.normalizeEntry(entry)
		if err != nil {
			continue
		}
		if norm.UpdatedAt.IsZero() {
			norm.UpdatedAt = now
		}
		exp := norm.UpdatedAt.Add(idx.ttl)
		if !now.Before(exp) {
			continue
		}
		bucket := idx.getOrCreateBucketLocked(norm.Repo)
		bucket.initialized = true
		if len(bucket.byPR) >= idx.maxEntriesPerRepo || idx.globalLRU.Len() >= idx.maxEntriesGlobal {
			continue
		}
		node := &prNode{
			entry:     norm,
			expiresAt: exp,
		}
		node.repoEl = bucket.lru.PushFront(norm.Number)
		node.globalEl = idx.globalLRU.PushFront(prKey{repo: norm.Repo, number: norm.Number})
		bucket.byPR[norm.Number] = node
		idx.indexNodeLocked(bucket, node)
	}
	return nil
}

func writeSnapshotAtomic(path string, data []byte) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create PRIndex snapshot dir: %w", err)
	}
	tmp, err := os.CreateTemp(dir, ".prindex-*.tmp")
	if err != nil {
		return fmt.Errorf("create PRIndex temp snapshot: %w", err)
	}
	tmpPath := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpPath)
		}
	}()
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("chmod PRIndex temp snapshot: %w", err)
	}
	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("write PRIndex temp snapshot: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return fmt.Errorf("close PRIndex temp snapshot: %w", err)
	}
	if err := os.Rename(tmpPath, path); err != nil {
		return fmt.Errorf("rename PRIndex snapshot: %w", err)
	}
	cleanup = false
	return nil
}
