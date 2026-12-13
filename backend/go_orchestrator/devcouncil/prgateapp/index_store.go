package prgateapp

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// IndexKindPullRequest identifies an open pull request record in PRIndexStore.
	IndexKindPullRequest = "pull_request"
	// IndexKindMergeGroup identifies an active merge queue record in PRIndexStore.
	IndexKindMergeGroup = "merge_group"
	// DefaultIndexTTL is the default retention window before stale entries expire.
	DefaultIndexTTL = 7 * 24 * time.Hour
)

// PRIndexEntry stores repository-scoped deduplication and symbol-collision
// fingerprints for an open pull request or active merge group.
//
// Privacy invariant: raw DevMap QualifiedName values are NEVER persisted; only
// SHA-256 hex digests and validated repo-relative file paths are stored.
type PRIndexEntry struct {
	RepoID          int64             `json:"repo_id"`
	Kind            string            `json:"kind"`
	PRNumber        int               `json:"pr_number"`
	BaseRef         string            `json:"base_ref"`
	BaseSHA         string            `json:"base_sha"`
	HeadSHA         string            `json:"head_sha"`
	PatchID         string            `json:"patch_id"`
	ChangedFiles    []string          `json:"changed_files,omitempty"`
	HashedSymbolIDs []string          `json:"hashed_symbol_ids,omitempty"`
	SymbolFiles     map[string]string `json:"symbol_files,omitempty"`
	UpdatedAt       time.Time         `json:"updated_at"`
}

// PRIndexStore persists repository-scoped PR patch-ID and hashed DevMap symbol
// fingerprints across webhook deliveries.
type PRIndexStore interface {
	Upsert(ctx context.Context, entry PRIndexEntry) error
	DeletePR(ctx context.Context, repoID int64, prNumber int) error
	DeleteMergeGroup(ctx context.Context, repoID int64, headSHA string) error
	FindByPatchID(ctx context.Context, repoID int64, baseRef, patchID string) ([]PRIndexEntry, error)
	ListActive(ctx context.Context, repoID int64, baseRef string) ([]PRIndexEntry, error)
}

// HashSymbolKey computes a deterministic SHA-256 hex fingerprint for a DevMap
// symbol without exposing its raw qualified name in persistence or Check Runs.
func HashSymbolKey(filePath, qualifiedName string) string {
	sum := sha256.Sum256([]byte(filePath + "\x00" + qualifiedName))
	return hex.EncodeToString(sum[:])
}

// ExtractHashedSymbols hashes all Seeds and Impacted symbols from a DevMap
// Blast result into sorted, deduplicated SHA-256 digests plus a map from digest
// to validated repo-relative file path.
func ExtractHashedSymbols(blast *devmap.Blast) ([]string, map[string]string) {
	if blast == nil {
		return nil, nil
	}
	seen := make(map[string]struct{}, len(blast.Seeds)+len(blast.Impacted))
	files := make(map[string]string, len(blast.Seeds)+len(blast.Impacted))

	add := func(filePath, qualifiedName string) {
		filePath = strings.TrimSpace(filePath)
		qualifiedName = strings.TrimSpace(qualifiedName)
		if filePath == "" && qualifiedName == "" {
			return
		}
		h := HashSymbolKey(filePath, qualifiedName)
		seen[h] = struct{}{}
		if filePath != "" && gitrev.CheckRepoPath(filePath) == nil {
			if _, exists := files[h]; !exists {
				files[h] = filePath
			}
		}
	}

	for _, s := range blast.Seeds {
		add(s.FilePath, s.QualifiedName)
	}
	for _, imp := range blast.Impacted {
		add(imp.FilePath, imp.QualifiedName)
	}
	if len(seen) == 0 {
		return nil, nil
	}
	hashes := make([]string, 0, len(seen))
	for h := range seen {
		hashes = append(hashes, h)
	}
	sort.Strings(hashes)
	if len(files) == 0 {
		return hashes, nil
	}
	return hashes, files
}

// FilePRIndexStore is a concurrency-safe, pure-Go stdlib PRIndexStore backed by
// an atomic JSON snapshot file (or strictly in-memory when path is empty).
type FilePRIndexStore struct {
	mu      sync.Mutex
	path    string
	ttl     time.Duration
	now     func() time.Time
	entries map[string]PRIndexEntry
}

type indexSnapshot struct {
	Version int            `json:"version"`
	Entries []PRIndexEntry `json:"entries"`
}

// NewFilePRIndexStore creates a FilePRIndexStore. When path is non-empty and
// already exists on disk, existing non-expired entries are loaded immediately.
func NewFilePRIndexStore(path string, ttl time.Duration) (*FilePRIndexStore, error) {
	if ttl <= 0 {
		ttl = DefaultIndexTTL
	}
	s := &FilePRIndexStore{
		path:    strings.TrimSpace(path),
		ttl:     ttl,
		now:     time.Now,
		entries: make(map[string]PRIndexEntry),
	}
	if s.path != "" {
		if err := s.loadLocked(); err != nil {
			return nil, err
		}
	}
	return s, nil
}

func indexEntryKey(repoID int64, kind string, prNumber int, headSHA string) string {
	if kind == IndexKindMergeGroup {
		return fmt.Sprintf("%d:mg:%s", repoID, headSHA)
	}
	return fmt.Sprintf("%d:pr:%d", repoID, prNumber)
}

func (s *FilePRIndexStore) loadLocked() error {
	raw, err := os.ReadFile(s.path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		return fmt.Errorf("read pr index store: %w", err)
	}
	if len(strings.TrimSpace(string(raw))) == 0 {
		return nil
	}
	var snap indexSnapshot
	if err := json.Unmarshal(raw, &snap); err != nil {
		return fmt.Errorf("decode pr index store: %w", err)
	}
	now := s.now().UTC()
	for _, e := range snap.Entries {
		if e.Kind == "" {
			if e.PRNumber > 0 {
				e.Kind = IndexKindPullRequest
			} else {
				e.Kind = IndexKindMergeGroup
			}
		}
		e.BaseRef = normalizeBaseRef(e.BaseRef)
		if !e.UpdatedAt.IsZero() && now.Sub(e.UpdatedAt) > s.ttl {
			continue
		}
		key := indexEntryKey(e.RepoID, e.Kind, e.PRNumber, e.HeadSHA)
		s.entries[key] = cloneIndexEntry(e)
	}
	return nil
}

func (s *FilePRIndexStore) pruneExpiredLocked(now time.Time) bool {
	removed := false
	for k, e := range s.entries {
		if !e.UpdatedAt.IsZero() && now.Sub(e.UpdatedAt) > s.ttl {
			delete(s.entries, k)
			removed = true
		}
	}
	return removed
}

func (s *FilePRIndexStore) persistLocked() error {
	if s.path == "" {
		return nil
	}
	dir := filepath.Dir(s.path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create pr index store dir: %w", err)
	}
	list := make([]PRIndexEntry, 0, len(s.entries))
	for _, e := range s.entries {
		list = append(list, cloneIndexEntry(e))
	}
	sort.Slice(list, func(i, j int) bool {
		if list[i].RepoID != list[j].RepoID {
			return list[i].RepoID < list[j].RepoID
		}
		if list[i].Kind != list[j].Kind {
			return list[i].Kind < list[j].Kind
		}
		if list[i].PRNumber != list[j].PRNumber {
			return list[i].PRNumber < list[j].PRNumber
		}
		return list[i].HeadSHA < list[j].HeadSHA
	})
	payload, err := json.MarshalIndent(indexSnapshot{
		Version: 1,
		Entries: list,
	}, "", "  ")
	if err != nil {
		return fmt.Errorf("encode pr index store: %w", err)
	}
	payload = append(payload, '\n')

	tmpFile, err := os.CreateTemp(dir, ".pr-index-*.tmp")
	if err != nil {
		return fmt.Errorf("create pr index temp file: %w", err)
	}
	tmpPath := tmpFile.Name()
	cleanup := func() {
		_ = tmpFile.Close()
		_ = os.Remove(tmpPath)
	}
	if err := tmpFile.Chmod(0o600); err != nil {
		cleanup()
		return fmt.Errorf("chmod pr index temp file: %w", err)
	}
	if _, err := tmpFile.Write(payload); err != nil {
		cleanup()
		return fmt.Errorf("write pr index temp file: %w", err)
	}
	if err := tmpFile.Sync(); err != nil {
		cleanup()
		return fmt.Errorf("sync pr index temp file: %w", err)
	}
	if err := tmpFile.Close(); err != nil {
		_ = os.Remove(tmpPath)
		return fmt.Errorf("close pr index temp file: %w", err)
	}
	if err := os.Rename(tmpPath, s.path); err != nil {
		_ = os.Remove(tmpPath)
		return fmt.Errorf("commit pr index snapshot: %w", err)
	}
	return nil
}

func (s *FilePRIndexStore) snapshotEntriesLocked() map[string]PRIndexEntry {
	cp := make(map[string]PRIndexEntry, len(s.entries))
	for k, v := range s.entries {
		cp[k] = v
	}
	return cp
}

// Upsert inserts or replaces a PR or merge-group index entry.
func (s *FilePRIndexStore) Upsert(ctx context.Context, entry PRIndexEntry) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	prev := s.snapshotEntriesLocked()
	now := s.now().UTC()
	s.pruneExpiredLocked(now)

	if entry.Kind == "" {
		if entry.PRNumber > 0 {
			entry.Kind = IndexKindPullRequest
		} else {
			entry.Kind = IndexKindMergeGroup
		}
	}
	entry.BaseRef = normalizeBaseRef(entry.BaseRef)
	if entry.UpdatedAt.IsZero() {
		entry.UpdatedAt = now
	}
	key := indexEntryKey(entry.RepoID, entry.Kind, entry.PRNumber, entry.HeadSHA)
	s.entries[key] = cloneIndexEntry(entry)
	if err := s.persistLocked(); err != nil {
		s.entries = prev
		return err
	}
	return nil
}

// DeletePR evicts an open pull request record when closed.
func (s *FilePRIndexStore) DeletePR(ctx context.Context, repoID int64, prNumber int) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	prev := s.snapshotEntriesLocked()
	now := s.now().UTC()
	pruned := s.pruneExpiredLocked(now)
	key := indexEntryKey(repoID, IndexKindPullRequest, prNumber, "")
	_, existed := s.entries[key]
	if existed {
		delete(s.entries, key)
	}
	if existed || pruned {
		if err := s.persistLocked(); err != nil {
			s.entries = prev
			return err
		}
	}
	return nil
}

// DeleteMergeGroup evicts a merge-group record when destroyed.
func (s *FilePRIndexStore) DeleteMergeGroup(ctx context.Context, repoID int64, headSHA string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	prev := s.snapshotEntriesLocked()
	now := s.now().UTC()
	pruned := s.pruneExpiredLocked(now)
	key := indexEntryKey(repoID, IndexKindMergeGroup, 0, headSHA)
	_, existed := s.entries[key]
	if existed {
		delete(s.entries, key)
	}
	if existed || pruned {
		if err := s.persistLocked(); err != nil {
			s.entries = prev
			return err
		}
	}
	return nil
}

// FindByPatchID returns active pull_request entries for the same repository,
// normalized base branch, and non-empty canonical patch_id, sorted by PRNumber
// ascending so the lowest-numbered canonical PR is first.
func (s *FilePRIndexStore) FindByPatchID(ctx context.Context, repoID int64, baseRef, patchID string) ([]PRIndexEntry, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	patchID = strings.TrimSpace(patchID)
	if patchID == "" || patchID == "empty" {
		return nil, nil
	}
	normBase := normalizeBaseRef(baseRef)

	s.mu.Lock()
	defer s.mu.Unlock()

	now := s.now().UTC()
	if s.pruneExpiredLocked(now) {
		_ = s.persistLocked()
	}

	var matches []PRIndexEntry
	for _, e := range s.entries {
		if e.RepoID != repoID || e.Kind != IndexKindPullRequest {
			continue
		}
		if e.BaseRef != normBase || e.PatchID != patchID {
			continue
		}
		matches = append(matches, cloneIndexEntry(e))
	}
	sort.Slice(matches, func(i, j int) bool {
		if matches[i].PRNumber != matches[j].PRNumber {
			return matches[i].PRNumber < matches[j].PRNumber
		}
		return matches[i].HeadSHA < matches[j].HeadSHA
	})
	return matches, nil
}

// ListActive returns all non-expired pull_request and merge_group entries for
// the repository (and normalized baseRef when non-empty), sorted deterministically.
func (s *FilePRIndexStore) ListActive(ctx context.Context, repoID int64, baseRef string) ([]PRIndexEntry, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	normBase := normalizeBaseRef(baseRef)

	s.mu.Lock()
	defer s.mu.Unlock()

	now := s.now().UTC()
	if s.pruneExpiredLocked(now) {
		_ = s.persistLocked()
	}

	var out []PRIndexEntry
	for _, e := range s.entries {
		if e.RepoID != repoID {
			continue
		}
		if normBase != "" && e.BaseRef != "" && e.BaseRef != normBase {
			continue
		}
		out = append(out, cloneIndexEntry(e))
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].PRNumber != out[j].PRNumber {
			return out[i].PRNumber < out[j].PRNumber
		}
		if out[i].Kind != out[j].Kind {
			return out[i].Kind < out[j].Kind
		}
		return out[i].HeadSHA < out[j].HeadSHA
	})
	return out, nil
}

func cloneIndexEntry(e PRIndexEntry) PRIndexEntry {
	out := e
	if len(e.ChangedFiles) > 0 {
		out.ChangedFiles = append([]string(nil), e.ChangedFiles...)
	}
	if len(e.HashedSymbolIDs) > 0 {
		out.HashedSymbolIDs = append([]string(nil), e.HashedSymbolIDs...)
	}
	if len(e.SymbolFiles) > 0 {
		out.SymbolFiles = make(map[string]string, len(e.SymbolFiles))
		for k, v := range e.SymbolFiles {
			out.SymbolFiles[k] = v
		}
	}
	return out
}
