package prgateapp

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// DefaultMaxSiblingFanout bounds how many sibling PRs have their
// `devcouncil/pr-dedup` Check Run re-evaluated per webhook event.
const DefaultMaxSiblingFanout = 10

// TenantKey enforces strict multi-tenant isolation on immutable GitHub IDs.
type TenantKey struct {
	InstallationID int64 `json:"installation_id"`
	RepositoryID   int64 `json:"repository_id"`
}

func (k TenantKey) validate() error {
	if k.InstallationID <= 0 {
		return fmt.Errorf("invalid installation_id: %d", k.InstallationID)
	}
	if k.RepositoryID <= 0 {
		return fmt.Errorf("invalid repository_id: %d", k.RepositoryID)
	}
	return nil
}

// NormalizeBaseRef strips a leading `refs/heads/` prefix so pull_request
// (`main`) and merge_group (`refs/heads/main`) events share one canonical key.
func NormalizeBaseRef(raw string) string {
	ref := strings.TrimSpace(raw)
	ref = strings.TrimPrefix(ref, "refs/heads/")
	if ref == "" {
		return "main"
	}
	return ref
}

// PRIndexRecord is one tenant-isolated open pull request entry in the
// persistent collision index. It stores ONLY hashes, repo-relative paths
// (redacted for secret path spellings), and opaque SHA-256 symbol IDs —
// never source text, raw symbol names, or secret material.
type PRIndexRecord struct {
	Tenant            TenantKey `json:"tenant"`
	BaseRef           string    `json:"base_ref"`
	PRNumber          int       `json:"pr_number"`
	BaseSHA           string    `json:"base_sha,omitempty"`
	HeadSHA           string    `json:"head_sha"`
	PatchIDs          []string  `json:"patch_ids,omitempty"`
	ChangedFiles      []string  `json:"changed_files,omitempty"`
	SeedSymbolIDs     []string  `json:"seed_symbol_ids,omitempty"`
	ImpactedSymbolIDs []string  `json:"impacted_symbol_ids,omitempty"`
	UpdatedAt         time.Time `json:"updated_at"`
}

func sanitizePRIndexRecord(in PRIndexRecord) (PRIndexRecord, error) {
	if err := in.Tenant.validate(); err != nil {
		return PRIndexRecord{}, err
	}
	if in.PRNumber <= 0 {
		return PRIndexRecord{}, fmt.Errorf("invalid pr_number: %d", in.PRNumber)
	}
	if !gitrev.IsSHA40(in.HeadSHA) {
		return PRIndexRecord{}, fmt.Errorf("invalid head_sha: %q", in.HeadSHA)
	}
	baseRef := NormalizeBaseRef(in.BaseRef)
	if len(baseRef) > 255 || hasControlChar(baseRef) {
		return PRIndexRecord{}, fmt.Errorf("invalid base_ref: %q", in.BaseRef)
	}
	out := PRIndexRecord{
		Tenant:            in.Tenant,
		BaseRef:           baseRef,
		PRNumber:          in.PRNumber,
		BaseSHA:           strings.TrimSpace(in.BaseSHA),
		HeadSHA:           in.HeadSHA,
		PatchIDs:          sanitizeHexHashes(in.PatchIDs),
		ChangedFiles:      sanitizeIndexPaths(in.ChangedFiles),
		SeedSymbolIDs:     sanitizeHexHashes(in.SeedSymbolIDs),
		ImpactedSymbolIDs: sanitizeHexHashes(in.ImpactedSymbolIDs),
		UpdatedAt:         in.UpdatedAt.UTC(),
	}
	if out.UpdatedAt.IsZero() {
		out.UpdatedAt = time.Now().UTC()
	}
	return out, nil
}

func sanitizeHexHashes(in []string) []string {
	if len(in) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(in))
	out := make([]string, 0, len(in))
	for _, raw := range in {
		h := strings.ToLower(strings.TrimSpace(raw))
		if len(h) < 16 || len(h) > 128 {
			continue
		}
		if _, err := hex.DecodeString(h); err != nil {
			continue
		}
		if _, dup := seen[h]; !dup {
			seen[h] = struct{}{}
			out = append(out, h)
		}
	}
	sort.Strings(out)
	return out
}

func sanitizeIndexPaths(in []string) []string {
	if len(in) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(in))
	out := make([]string, 0, len(in))
	for _, raw := range in {
		p := strings.TrimSpace(raw)
		if p == "" || p == policy.WithheldSecretPath {
			continue
		}
		if policy.SecretPathSpelling(p) {
			continue
		}
		if err := gitrev.CheckRepoPath(p); err != nil {
			continue
		}
		if _, dup := seen[p]; !dup {
			seen[p] = struct{}{}
			out = append(out, p)
		}
	}
	sort.Strings(out)
	return out
}

// CollisionStore persists open PR collision index records keyed by
// `(installation_id, repository_id, base_ref, pr_number)`.
type CollisionStore interface {
	UpsertPR(ctx context.Context, rec PRIndexRecord) error
	DeletePR(ctx context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, error)
	GetPR(ctx context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, bool, error)
	ListOpenPRs(ctx context.Context, tenant TenantKey, baseRef string) ([]PRIndexRecord, error)
	Close() error
}

// PRCollision summarizes all detected collision signals between a target PR
// and one open peer PR targeting the same base branch.
type PRCollision struct {
	PeerPRNumber          int      `json:"peer_pr_number"`
	PeerHeadSHA           string   `json:"peer_head_sha"`
	DuplicatePatchIDs     []string `json:"duplicate_patch_ids,omitempty"`
	OverlappingFiles      []string `json:"overlapping_files,omitempty"`
	SemanticSymbolMatches int      `json:"semantic_symbol_matches,omitempty"`
}

// CollisionReport is the deterministic cross-PR collision evaluation result.
type CollisionReport struct {
	TargetPRNumber int           `json:"target_pr_number"`
	TargetHeadSHA  string        `json:"target_head_sha"`
	BaseRef        string        `json:"base_ref"`
	Collisions     []PRCollision `json:"collisions,omitempty"`
}

// HasCollisions reports whether any exact duplicate, file overlap, or 1-hop
// DevMap semantic collision was detected.
func (r CollisionReport) HasCollisions() bool {
	return len(r.Collisions) > 0
}

// MergeGroupCollisionPair records a pair of open PRs with an unresolved collision.
type MergeGroupCollisionPair struct {
	LeftPRNumber          int
	RightPRNumber         int
	DuplicatePatchIDs     []string
	OverlappingFiles      []string
	SemanticSymbolMatches int
}

// DetectCollisions compares target against open peers on the same tenant and
// base_ref across all three layers:
//  1. Exact canonical `git patch-id --stable` duplicate hashes.
//  2. Overlapping changed file paths.
//  3. 1-hop DevMap semantic symbol collisions (direct seed overlap or
//     caller-callee seed <-> 1-hop impacted overlap, mirroring Waylode's
//     3-layer collision radar).
func DetectCollisions(target PRIndexRecord, peers []PRIndexRecord) CollisionReport {
	report := CollisionReport{
		TargetPRNumber: target.PRNumber,
		TargetHeadSHA:  target.HeadSHA,
		BaseRef:        NormalizeBaseRef(target.BaseRef),
	}
	targetPatches := toStringSet(target.PatchIDs)
	targetFiles := toStringSet(target.ChangedFiles)
	targetSeeds := toStringSet(target.SeedSymbolIDs)
	targetImpacted := toStringSet(target.ImpactedSymbolIDs)

	for _, peer := range peers {
		if peer.PRNumber == target.PRNumber {
			continue
		}
		if peer.Tenant != target.Tenant {
			continue
		}
		if NormalizeBaseRef(peer.BaseRef) != report.BaseRef {
			continue
		}
		dupPatches := intersectSorted(targetPatches, peer.PatchIDs)
		overlapFiles := intersectSorted(targetFiles, peer.ChangedFiles)
		semMatches := countSemantic1HopCollisions(targetSeeds, targetImpacted, peer.SeedSymbolIDs, peer.ImpactedSymbolIDs)
		if len(dupPatches) == 0 && len(overlapFiles) == 0 && semMatches == 0 {
			continue
		}
		report.Collisions = append(report.Collisions, PRCollision{
			PeerPRNumber:          peer.PRNumber,
			PeerHeadSHA:           peer.HeadSHA,
			DuplicatePatchIDs:     dupPatches,
			OverlappingFiles:      overlapFiles,
			SemanticSymbolMatches: semMatches,
		})
	}
	sort.Slice(report.Collisions, func(i, j int) bool {
		return report.Collisions[i].PeerPRNumber < report.Collisions[j].PeerPRNumber
	})
	return report
}

// DetectMergeGroupCollisions checks pairwise unresolved collisions across all
// indexed open PRs for a repository's target base_ref.
func DetectMergeGroupCollisions(openPRs []PRIndexRecord) []MergeGroupCollisionPair {
	sorted := append([]PRIndexRecord(nil), openPRs...)
	sort.Slice(sorted, func(i, j int) bool {
		return sorted[i].PRNumber < sorted[j].PRNumber
	})
	var pairs []MergeGroupCollisionPair
	for i := 0; i < len(sorted); i++ {
		left := sorted[i]
		leftPatches := toStringSet(left.PatchIDs)
		leftFiles := toStringSet(left.ChangedFiles)
		leftSeeds := toStringSet(left.SeedSymbolIDs)
		leftImpacted := toStringSet(left.ImpactedSymbolIDs)
		for j := i + 1; j < len(sorted); j++ {
			right := sorted[j]
			if left.Tenant != right.Tenant || NormalizeBaseRef(left.BaseRef) != NormalizeBaseRef(right.BaseRef) {
				continue
			}
			dupPatches := intersectSorted(leftPatches, right.PatchIDs)
			overlapFiles := intersectSorted(leftFiles, right.ChangedFiles)
			semMatches := countSemantic1HopCollisions(leftSeeds, leftImpacted, right.SeedSymbolIDs, right.ImpactedSymbolIDs)
			if len(dupPatches) == 0 && len(overlapFiles) == 0 && semMatches == 0 {
				continue
			}
			pairs = append(pairs, MergeGroupCollisionPair{
				LeftPRNumber:          left.PRNumber,
				RightPRNumber:         right.PRNumber,
				DuplicatePatchIDs:     dupPatches,
				OverlappingFiles:      overlapFiles,
				SemanticSymbolMatches: semMatches,
			})
		}
	}
	return pairs
}

func countSemantic1HopCollisions(
	aSeeds, aImpacted map[string]struct{},
	bSeedsList, bImpactedList []string,
) int {
	matched := make(map[string]struct{})
	// Direct symbol overlap (seed <-> seed) and caller-callee 1-hop overlap
	// (A.impacted <-> B.seed).
	for _, s := range bSeedsList {
		if _, ok := aSeeds[s]; ok {
			matched[s] = struct{}{}
		}
		if _, ok := aImpacted[s]; ok {
			matched[s] = struct{}{}
		}
	}
	// Reverse caller-callee 1-hop overlap (A.seed <-> B.impacted).
	for _, imp := range bImpactedList {
		if _, ok := aSeeds[imp]; ok {
			matched[imp] = struct{}{}
		}
	}
	return len(matched)
}

func toStringSet(items []string) map[string]struct{} {
	if len(items) == 0 {
		return nil
	}
	set := make(map[string]struct{}, len(items))
	for _, item := range items {
		set[item] = struct{}{}
	}
	return set
}

func intersectSorted(set map[string]struct{}, items []string) []string {
	if len(set) == 0 || len(items) == 0 {
		return nil
	}
	seen := make(map[string]struct{})
	var out []string
	for _, item := range items {
		if _, ok := set[item]; ok {
			if _, dup := seen[item]; !dup {
				seen[item] = struct{}{}
				out = append(out, item)
			}
		}
	}
	sort.Strings(out)
	return out
}

// BuildDedupCheckRun renders a privacy-safe `devcouncil/pr-dedup` Check Run
// for a pull request.
func BuildDedupCheckRun(headSHA string, report CollisionReport) CheckRunRequest {
	if !report.HasCollisions() {
		return CheckRunRequest{
			Name:       DedupCheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "success",
			Output: CheckRunOutput{
				Title:   "DevCouncil PR Dedup: no cross-PR collisions detected",
				Summary: fmt.Sprintf("No duplicate patch IDs, overlapping files, or 1-hop DevMap semantic collisions detected against open pull requests targeting `%s`.", report.BaseRef),
			},
		}
	}

	var b strings.Builder
	fmt.Fprintf(&b, "Detected cross-PR collision(s) against **%d** open pull request(s) targeting `%s`:\n\n", len(report.Collisions), report.BaseRef)
	b.WriteString("| Colliding PR | Duplicate Patch IDs | Overlapping Files | 1-Hop DevMap Semantic Matches |\n")
	b.WriteString("| --- | ---: | ---: | ---: |\n")
	var annotations []CheckRunAnnotation
	for _, c := range report.Collisions {
		fmt.Fprintf(&b, "| #%d | %d | %d | %d |\n",
			c.PeerPRNumber, len(c.DuplicatePatchIDs), len(c.OverlappingFiles), c.SemanticSymbolMatches)
		for _, f := range c.OverlappingFiles {
			if len(annotations) >= MaxCheckRunAnnotations {
				break
			}
			annotations = append(annotations, CheckRunAnnotation{
				Path:            f,
				StartLine:       1,
				EndLine:         1,
				AnnotationLevel: "warning",
				Title:           "devcouncil/pr-dedup/file-overlap",
				Message:         fmt.Sprintf("File also modified by open PR #%d", c.PeerPRNumber),
			})
		}
	}
	summary := b.String()
	if len(summary) > MaxCheckRunSummaryBytes {
		summary = summary[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}
	return CheckRunRequest{
		Name:       DedupCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "action_required",
		Output: CheckRunOutput{
			Title:       fmt.Sprintf("DevCouncil PR Dedup: %d cross-PR collision(s) detected", len(report.Collisions)),
			Summary:     summary,
			Annotations: annotations,
		},
	}
}

// BuildMergeGroupDedupCheckRun renders `devcouncil/pr-dedup` for a GitHub Merge
// Queue `merge_group` event, failing closed when unresolved collisions remain.
func BuildMergeGroupDedupCheckRun(headSHA, baseRef string, pairs []MergeGroupCollisionPair) CheckRunRequest {
	baseRef = NormalizeBaseRef(baseRef)
	if len(pairs) == 0 {
		return CheckRunRequest{
			Name:       DedupCheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "success",
			Output: CheckRunOutput{
				Title:   "DevCouncil PR Dedup: zero unresolved merge-group collisions",
				Summary: fmt.Sprintf("Collision index verified zero unresolved duplicate patch IDs, file overlaps, or 1-hop DevMap semantic collisions for base `%s`.", baseRef),
			},
		}
	}
	var b strings.Builder
	fmt.Fprintf(&b, "Merge queue blocked: **%d** unresolved cross-PR collision pair(s) remain on `%s`:\n\n", len(pairs), baseRef)
	b.WriteString("| PR Pair | Duplicate Patch IDs | Overlapping Files | 1-Hop DevMap Semantic Matches |\n")
	b.WriteString("| --- | ---: | ---: | ---: |\n")
	for _, p := range pairs {
		fmt.Fprintf(&b, "| #%d ↔ #%d | %d | %d | %d |\n",
			p.LeftPRNumber, p.RightPRNumber, len(p.DuplicatePatchIDs), len(p.OverlappingFiles), p.SemanticSymbolMatches)
	}
	summary := b.String()
	if len(summary) > MaxCheckRunSummaryBytes {
		summary = summary[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}
	return CheckRunRequest{
		Name:       DedupCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure",
		Output: CheckRunOutput{
			Title:   fmt.Sprintf("DevCouncil PR Dedup: %d unresolved collision pair(s) block merge queue", len(pairs)),
			Summary: summary,
		},
	}
}

// BuildDegradedDedupCheckRun fails closed when the collision index is unavailable.
func BuildDegradedDedupCheckRun(headSHA, summary string) CheckRunRequest {
	return CheckRunRequest{
		Name:       DedupCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Dedup: collision index degraded (failing closed)",
			Summary: summary,
		},
	}
}

// ---------------------------------------------------------------------------
// FileCollisionStore: pure Go stdlib durable (atomic temp+fsync+rename) or
// in-memory (when path == "") CollisionStore.
// ---------------------------------------------------------------------------

type indexCompositeKey struct {
	InstallationID int64
	RepositoryID   int64
	BaseRef        string
	PRNumber       int
}

// FileCollisionStore is a concurrency-safe, tenant-isolated CollisionStore.
// When Path is non-empty, every mutation is atomically persisted via
// temp-file + fsync + rename. When Path is empty, it runs purely in-memory.
type FileCollisionStore struct {
	mu      sync.RWMutex
	path    string
	records map[indexCompositeKey]PRIndexRecord
}

// NewFileCollisionStore constructs a FileCollisionStore (in-memory if path == "").
func NewFileCollisionStore(path string) (*FileCollisionStore, error) {
	s := &FileCollisionStore{
		path:    strings.TrimSpace(path),
		records: make(map[indexCompositeKey]PRIndexRecord),
	}
	if s.path != "" {
		if err := s.loadFromDisk(); err != nil {
			return nil, err
		}
	}
	return s, nil
}

func (s *FileCollisionStore) loadFromDisk() error {
	raw, err := os.ReadFile(s.path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		return fmt.Errorf("read collision store %s: %w", s.path, err)
	}
	if len(bytes.TrimSpace(raw)) == 0 {
		return nil
	}
	var list []PRIndexRecord
	if err := json.Unmarshal(raw, &list); err != nil {
		return fmt.Errorf("decode collision store %s: %w", s.path, err)
	}
	for _, rec := range list {
		clean, err := sanitizePRIndexRecord(rec)
		if err != nil {
			continue
		}
		s.records[makeCompositeKey(clean.Tenant, clean.BaseRef, clean.PRNumber)] = clean
	}
	return nil
}

func (s *FileCollisionStore) persistLocked() error {
	if s.path == "" {
		return nil
	}
	dir := filepath.Dir(s.path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create collision store dir: %w", err)
	}
	list := make([]PRIndexRecord, 0, len(s.records))
	for _, rec := range s.records {
		list = append(list, rec)
	}
	sort.Slice(list, func(i, j int) bool {
		if list[i].Tenant.InstallationID != list[j].Tenant.InstallationID {
			return list[i].Tenant.InstallationID < list[j].Tenant.InstallationID
		}
		if list[i].Tenant.RepositoryID != list[j].Tenant.RepositoryID {
			return list[i].Tenant.RepositoryID < list[j].Tenant.RepositoryID
		}
		if list[i].BaseRef != list[j].BaseRef {
			return list[i].BaseRef < list[j].BaseRef
		}
		return list[i].PRNumber < list[j].PRNumber
	})
	payload, err := json.Marshal(list)
	if err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, ".pr-collision-*.tmp")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	if _, err := tmp.Write(payload); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return err
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	if err := os.Chmod(tmpName, 0o600); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	if err := os.Rename(tmpName, s.path); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	return nil
}

func hasControlChar(s string) bool {
	for _, r := range s {
		if r < 0x20 || r == 0x7f {
			return true
		}
	}
	return false
}

func makeCompositeKey(t TenantKey, baseRef string, prNumber int) indexCompositeKey {
	return indexCompositeKey{
		InstallationID: t.InstallationID,
		RepositoryID:   t.RepositoryID,
		BaseRef:        NormalizeBaseRef(baseRef),
		PRNumber:       prNumber,
	}
}

func (s *FileCollisionStore) UpsertPR(_ context.Context, rec PRIndexRecord) error {
	clean, err := sanitizePRIndexRecord(rec)
	if err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	key := makeCompositeKey(clean.Tenant, clean.BaseRef, clean.PRNumber)
	prev, hadPrev := s.records[key]
	s.records[key] = clean
	if err := s.persistLocked(); err != nil {
		if hadPrev {
			s.records[key] = prev
		} else {
			delete(s.records, key)
		}
		return err
	}
	return nil
}

func (s *FileCollisionStore) DeletePR(_ context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, error) {
	if err := tenant.validate(); err != nil {
		return nil, err
	}
	if prNumber <= 0 {
		return nil, fmt.Errorf("invalid pr_number: %d", prNumber)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	key := makeCompositeKey(tenant, baseRef, prNumber)
	existing, ok := s.records[key]
	if !ok {
		return nil, nil
	}
	delete(s.records, key)
	if err := s.persistLocked(); err != nil {
		s.records[key] = existing
		return nil, err
	}
	copyRec := existing
	return &copyRec, nil
}

func (s *FileCollisionStore) GetPR(_ context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, bool, error) {
	if err := tenant.validate(); err != nil {
		return nil, false, err
	}
	if prNumber <= 0 {
		return nil, false, fmt.Errorf("invalid pr_number: %d", prNumber)
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	rec, ok := s.records[makeCompositeKey(tenant, baseRef, prNumber)]
	if !ok {
		return nil, false, nil
	}
	copyRec := rec
	return &copyRec, true, nil
}

func (s *FileCollisionStore) ListOpenPRs(_ context.Context, tenant TenantKey, baseRef string) ([]PRIndexRecord, error) {
	if err := tenant.validate(); err != nil {
		return nil, err
	}
	wantBase := ""
	if strings.TrimSpace(baseRef) != "" {
		wantBase = NormalizeBaseRef(baseRef)
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	var out []PRIndexRecord
	for _, rec := range s.records {
		if rec.Tenant != tenant {
			continue
		}
		if wantBase != "" && rec.BaseRef != wantBase {
			continue
		}
		out = append(out, rec)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].BaseRef != out[j].BaseRef {
			return out[i].BaseRef < out[j].BaseRef
		}
		return out[i].PRNumber < out[j].PRNumber
	})
	return out, nil
}

func (s *FileCollisionStore) Close() error { return nil }

// ---------------------------------------------------------------------------
// SQLiteCollisionStore: pure Go stdlib SQLite WAL store backed by `sqlite3` CLI
// (zero CGO or external Go module dependencies).
// ---------------------------------------------------------------------------

// SQLiteCollisionStore persists the PR collision index in a SQLite WAL database
// keyed by `(installation_id, repository_id, base_ref, pr_number)`.
type SQLiteCollisionStore struct {
	mu     sync.Mutex
	dbPath string
}

// NewSQLiteCollisionStore initializes a SQLite WAL database at dbPath using
// the system `sqlite3` binary in `-safe` mode. The sqliteBin parameter is
// retained for call-site compatibility and must be empty or `"sqlite3"`.
func NewSQLiteCollisionStore(ctx context.Context, dbPath, sqliteBin string) (*SQLiteCollisionStore, error) {
	dbPath = strings.TrimSpace(dbPath)
	if dbPath == "" || hasControlChar(dbPath) {
		return nil, errors.New("sqlite db path is empty or invalid")
	}
	absDBPath, err := filepath.Abs(dbPath)
	if err != nil {
		return nil, fmt.Errorf("resolve sqlite db path: %w", err)
	}
	if strings.HasPrefix(absDBPath, "-") {
		return nil, fmt.Errorf("invalid sqlite db path: %q", absDBPath)
	}
	if trimmedBin := strings.TrimSpace(sqliteBin); trimmedBin != "" && trimmedBin != "sqlite3" {
		return nil, fmt.Errorf("unsupported sqlite binary override %q: only system sqlite3 is allowed", trimmedBin)
	}
	if _, err := exec.LookPath("sqlite3"); err != nil {
		return nil, fmt.Errorf("locate sqlite3 binary: %w", err)
	}
	if err := os.MkdirAll(filepath.Dir(absDBPath), 0o700); err != nil {
		return nil, fmt.Errorf("create sqlite directory: %w", err)
	}
	s := &SQLiteCollisionStore{
		dbPath: absDBPath,
	}
	const schemaSQL = `
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA busy_timeout=5000;
CREATE TABLE IF NOT EXISTS pr_collision_index (
    installation_id     INTEGER NOT NULL,
    repository_id       INTEGER NOT NULL,
    base_ref            TEXT    NOT NULL,
    pr_number           INTEGER NOT NULL,
    base_sha            TEXT    NOT NULL,
    head_sha            TEXT    NOT NULL,
    patch_ids_json      TEXT    NOT NULL,
    changed_files_json  TEXT    NOT NULL,
    seed_symbols_json   TEXT    NOT NULL,
    impacted_syms_json  TEXT    NOT NULL,
    updated_at          TEXT    NOT NULL,
    PRIMARY KEY (installation_id, repository_id, base_ref, pr_number)
);
CREATE INDEX IF NOT EXISTS idx_pr_collision_tenant_base
    ON pr_collision_index (installation_id, repository_id, base_ref);
`
	if _, err := s.execSQL(ctx, schemaSQL, false); err != nil {
		return nil, fmt.Errorf("init sqlite WAL collision store: %w", err)
	}
	return s, nil
}

func (s *SQLiteCollisionStore) execSQL(ctx context.Context, query string, jsonMode bool) ([]byte, error) {
	runCtx := ctx
	if runCtx == nil {
		runCtx = context.Background()
	}
	var cmd *exec.Cmd
	if jsonMode {
		cmd = exec.CommandContext(runCtx, "sqlite3", "-safe", "-batch", "-cmd", ".timeout 5000", "-json", s.dbPath)
	} else {
		cmd = exec.CommandContext(runCtx, "sqlite3", "-safe", "-batch", "-cmd", ".timeout 5000", s.dbPath)
	}
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Env = sqliteSubprocessEnv()
	cmd.Stdin = strings.NewReader(query)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err, timedOut := proc.RunBounded(runCtx, cmd.Run)
	if timedOut {
		return nil, errors.New("sqlite3 query timed out")
	}
	if err != nil {
		return nil, fmt.Errorf("sqlite3 query failed: %w (%s)", err, strings.TrimSpace(stderr.String()))
	}
	return stdout.Bytes(), nil
}

func sqliteSubprocessEnv() []string {
	var env []string
	for _, key := range []string{"PATH", "TZ", "TMPDIR"} {
		if v := os.Getenv(key); v != "" {
			env = append(env, key+"="+v)
		}
	}
	return env
}

// sqlQuote encodes v as a hex-blob SQL literal cast to TEXT so no quotes,
// newlines, or sqlite3 dot-commands can ever appear in generated SQL.
func sqlQuote(v string) string {
	if v == "" {
		return "''"
	}
	return "CAST(X'" + hex.EncodeToString([]byte(v)) + "' AS TEXT)"
}

func (s *SQLiteCollisionStore) UpsertPR(ctx context.Context, rec PRIndexRecord) error {
	clean, err := sanitizePRIndexRecord(rec)
	if err != nil {
		return err
	}
	patchJSON, _ := json.Marshal(clean.PatchIDs)
	filesJSON, _ := json.Marshal(clean.ChangedFiles)
	seedsJSON, _ := json.Marshal(clean.SeedSymbolIDs)
	impJSON, _ := json.Marshal(clean.ImpactedSymbolIDs)

	query := fmt.Sprintf(`
INSERT INTO pr_collision_index (
    installation_id, repository_id, base_ref, pr_number,
    base_sha, head_sha, patch_ids_json, changed_files_json,
    seed_symbols_json, impacted_syms_json, updated_at
) VALUES (%d, %d, %s, %d, %s, %s, %s, %s, %s, %s, %s)
ON CONFLICT (installation_id, repository_id, base_ref, pr_number)
DO UPDATE SET
    base_sha = excluded.base_sha,
    head_sha = excluded.head_sha,
    patch_ids_json = excluded.patch_ids_json,
    changed_files_json = excluded.changed_files_json,
    seed_symbols_json = excluded.seed_symbols_json,
    impacted_syms_json = excluded.impacted_syms_json,
    updated_at = excluded.updated_at;
`,
		clean.Tenant.InstallationID,
		clean.Tenant.RepositoryID,
		sqlQuote(clean.BaseRef),
		clean.PRNumber,
		sqlQuote(clean.BaseSHA),
		sqlQuote(clean.HeadSHA),
		sqlQuote(string(patchJSON)),
		sqlQuote(string(filesJSON)),
		sqlQuote(string(seedsJSON)),
		sqlQuote(string(impJSON)),
		sqlQuote(clean.UpdatedAt.Format(time.RFC3339Nano)),
	)

	s.mu.Lock()
	defer s.mu.Unlock()
	_, err = s.execSQL(ctx, query, false)
	return err
}

func (s *SQLiteCollisionStore) DeletePR(ctx context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, error) {
	if err := tenant.validate(); err != nil {
		return nil, err
	}
	if prNumber <= 0 {
		return nil, fmt.Errorf("invalid pr_number: %d", prNumber)
	}
	baseRef = NormalizeBaseRef(baseRef)

	s.mu.Lock()
	defer s.mu.Unlock()

	existing, found, err := s.getPRLocked(ctx, tenant, baseRef, prNumber)
	if err != nil {
		return nil, err
	}
	if !found {
		return nil, nil
	}
	query := fmt.Sprintf(
		"DELETE FROM pr_collision_index WHERE installation_id = %d AND repository_id = %d AND base_ref = %s AND pr_number = %d;\n",
		tenant.InstallationID, tenant.RepositoryID, sqlQuote(baseRef), prNumber,
	)
	if _, err := s.execSQL(ctx, query, false); err != nil {
		return nil, err
	}
	return existing, nil
}

func (s *SQLiteCollisionStore) GetPR(ctx context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, bool, error) {
	if err := tenant.validate(); err != nil {
		return nil, false, err
	}
	if prNumber <= 0 {
		return nil, false, fmt.Errorf("invalid pr_number: %d", prNumber)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.getPRLocked(ctx, tenant, NormalizeBaseRef(baseRef), prNumber)
}

func (s *SQLiteCollisionStore) getPRLocked(ctx context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, bool, error) {
	query := fmt.Sprintf(`
SELECT installation_id, repository_id, base_ref, pr_number, base_sha, head_sha,
       patch_ids_json, changed_files_json, seed_symbols_json, impacted_syms_json, updated_at
FROM pr_collision_index
WHERE installation_id = %d AND repository_id = %d AND base_ref = %s AND pr_number = %d
LIMIT 1;
`, tenant.InstallationID, tenant.RepositoryID, sqlQuote(baseRef), prNumber)

	rows, err := s.queryRowsLocked(ctx, query)
	if err != nil {
		return nil, false, err
	}
	if len(rows) == 0 {
		return nil, false, nil
	}
	return &rows[0], true, nil
}

func (s *SQLiteCollisionStore) ListOpenPRs(ctx context.Context, tenant TenantKey, baseRef string) ([]PRIndexRecord, error) {
	if err := tenant.validate(); err != nil {
		return nil, err
	}
	var query string
	if strings.TrimSpace(baseRef) != "" {
		query = fmt.Sprintf(`
SELECT installation_id, repository_id, base_ref, pr_number, base_sha, head_sha,
       patch_ids_json, changed_files_json, seed_symbols_json, impacted_syms_json, updated_at
FROM pr_collision_index
WHERE installation_id = %d AND repository_id = %d AND base_ref = %s
ORDER BY pr_number ASC;
`, tenant.InstallationID, tenant.RepositoryID, sqlQuote(NormalizeBaseRef(baseRef)))
	} else {
		query = fmt.Sprintf(`
SELECT installation_id, repository_id, base_ref, pr_number, base_sha, head_sha,
       patch_ids_json, changed_files_json, seed_symbols_json, impacted_syms_json, updated_at
FROM pr_collision_index
WHERE installation_id = %d AND repository_id = %d
ORDER BY base_ref ASC, pr_number ASC;
`, tenant.InstallationID, tenant.RepositoryID)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.queryRowsLocked(ctx, query)
}

type sqliteIndexRow struct {
	InstallationID   int64  `json:"installation_id"`
	RepositoryID     int64  `json:"repository_id"`
	BaseRef          string `json:"base_ref"`
	PRNumber         int    `json:"pr_number"`
	BaseSHA          string `json:"base_sha"`
	HeadSHA          string `json:"head_sha"`
	PatchIDsJSON     string `json:"patch_ids_json"`
	ChangedFilesJSON string `json:"changed_files_json"`
	SeedSymbolsJSON  string `json:"seed_symbols_json"`
	ImpactedSymsJSON string `json:"impacted_syms_json"`
	UpdatedAt        string `json:"updated_at"`
}

func (s *SQLiteCollisionStore) queryRowsLocked(ctx context.Context, query string) ([]PRIndexRecord, error) {
	raw, err := s.execSQL(ctx, query, true)
	if err != nil {
		return nil, err
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 {
		return nil, nil
	}
	var rows []sqliteIndexRow
	if err := json.Unmarshal(trimmed, &rows); err != nil {
		return nil, fmt.Errorf("decode sqlite rows: %w", err)
	}
	out := make([]PRIndexRecord, 0, len(rows))
	for _, r := range rows {
		rec := PRIndexRecord{
			Tenant: TenantKey{
				InstallationID: r.InstallationID,
				RepositoryID:   r.RepositoryID,
			},
			BaseRef:  r.BaseRef,
			PRNumber: r.PRNumber,
			BaseSHA:  r.BaseSHA,
			HeadSHA:  r.HeadSHA,
		}
		_ = json.Unmarshal([]byte(r.PatchIDsJSON), &rec.PatchIDs)
		_ = json.Unmarshal([]byte(r.ChangedFilesJSON), &rec.ChangedFiles)
		_ = json.Unmarshal([]byte(r.SeedSymbolsJSON), &rec.SeedSymbolIDs)
		_ = json.Unmarshal([]byte(r.ImpactedSymsJSON), &rec.ImpactedSymbolIDs)
		if ts, err := time.Parse(time.RFC3339Nano, r.UpdatedAt); err == nil {
			rec.UpdatedAt = ts
		}
		out = append(out, rec)
	}
	return out, nil
}

func (s *SQLiteCollisionStore) Close() error { return nil }

// ---------------------------------------------------------------------------
// SQLDBCollisionStore: stdlib `database/sql` CollisionStore for PostgreSQL or
// any operator-registered SQLite driver.
// ---------------------------------------------------------------------------

// SQLDBCollisionStore wraps a `*sql.DB` (PostgreSQL or SQLite) using only
// Go's standard library `database/sql`.
type SQLDBCollisionStore struct {
	db       *sql.DB
	postgres bool
}

// NewSQLDBCollisionStore initializes the `pr_collision_index` table on db.
// Set dialect to "postgres" for `$1`-style placeholders or "sqlite" for `?`.
func NewSQLDBCollisionStore(ctx context.Context, db *sql.DB, dialect string) (*SQLDBCollisionStore, error) {
	if db == nil {
		return nil, errors.New("sql.DB is nil")
	}
	isPG := strings.EqualFold(strings.TrimSpace(dialect), "postgres") || strings.EqualFold(strings.TrimSpace(dialect), "postgresql")
	s := &SQLDBCollisionStore{db: db, postgres: isPG}
	const ddl = `
CREATE TABLE IF NOT EXISTS pr_collision_index (
    installation_id     BIGINT  NOT NULL,
    repository_id       BIGINT  NOT NULL,
    base_ref            TEXT    NOT NULL,
    pr_number           INTEGER NOT NULL,
    base_sha            TEXT    NOT NULL,
    head_sha            TEXT    NOT NULL,
    patch_ids_json      TEXT    NOT NULL,
    changed_files_json  TEXT    NOT NULL,
    seed_symbols_json   TEXT    NOT NULL,
    impacted_syms_json  TEXT    NOT NULL,
    updated_at          TEXT    NOT NULL,
    PRIMARY KEY (installation_id, repository_id, base_ref, pr_number)
)`
	if _, err := db.ExecContext(ctx, ddl); err != nil {
		return nil, fmt.Errorf("create pr_collision_index table: %w", err)
	}
	return s, nil
}

func (s *SQLDBCollisionStore) ph(idx int) string {
	if s.postgres {
		return "$" + strconv.Itoa(idx)
	}
	return "?"
}

func (s *SQLDBCollisionStore) UpsertPR(ctx context.Context, rec PRIndexRecord) error {
	clean, err := sanitizePRIndexRecord(rec)
	if err != nil {
		return err
	}
	patchJSON, _ := json.Marshal(clean.PatchIDs)
	filesJSON, _ := json.Marshal(clean.ChangedFiles)
	seedsJSON, _ := json.Marshal(clean.SeedSymbolIDs)
	impJSON, _ := json.Marshal(clean.ImpactedSymbolIDs)

	query := fmt.Sprintf(`
INSERT INTO pr_collision_index (
    installation_id, repository_id, base_ref, pr_number,
    base_sha, head_sha, patch_ids_json, changed_files_json,
    seed_symbols_json, impacted_syms_json, updated_at
) VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s)
ON CONFLICT (installation_id, repository_id, base_ref, pr_number)
DO UPDATE SET
    base_sha = EXCLUDED.base_sha,
    head_sha = EXCLUDED.head_sha,
    patch_ids_json = EXCLUDED.patch_ids_json,
    changed_files_json = EXCLUDED.changed_files_json,
    seed_symbols_json = EXCLUDED.seed_symbols_json,
    impacted_syms_json = EXCLUDED.impacted_syms_json,
    updated_at = EXCLUDED.updated_at`,
		s.ph(1), s.ph(2), s.ph(3), s.ph(4),
		s.ph(5), s.ph(6), s.ph(7), s.ph(8),
		s.ph(9), s.ph(10), s.ph(11),
	)
	_, err = s.db.ExecContext(ctx, query,
		clean.Tenant.InstallationID,
		clean.Tenant.RepositoryID,
		clean.BaseRef,
		clean.PRNumber,
		clean.BaseSHA,
		clean.HeadSHA,
		string(patchJSON),
		string(filesJSON),
		string(seedsJSON),
		string(impJSON),
		clean.UpdatedAt.Format(time.RFC3339Nano),
	)
	return err
}

func (s *SQLDBCollisionStore) DeletePR(ctx context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, error) {
	if err := tenant.validate(); err != nil {
		return nil, err
	}
	if prNumber <= 0 {
		return nil, fmt.Errorf("invalid pr_number: %d", prNumber)
	}
	baseRef = NormalizeBaseRef(baseRef)
	existing, found, err := s.GetPR(ctx, tenant, baseRef, prNumber)
	if err != nil || !found {
		return nil, err
	}
	query := fmt.Sprintf(
		`DELETE FROM pr_collision_index WHERE installation_id = %s AND repository_id = %s AND base_ref = %s AND pr_number = %s`,
		s.ph(1), s.ph(2), s.ph(3), s.ph(4),
	)
	if _, err := s.db.ExecContext(ctx, query, tenant.InstallationID, tenant.RepositoryID, baseRef, prNumber); err != nil {
		return nil, err
	}
	return existing, nil
}

func (s *SQLDBCollisionStore) GetPR(ctx context.Context, tenant TenantKey, baseRef string, prNumber int) (*PRIndexRecord, bool, error) {
	if err := tenant.validate(); err != nil {
		return nil, false, err
	}
	if prNumber <= 0 {
		return nil, false, fmt.Errorf("invalid pr_number: %d", prNumber)
	}
	baseRef = NormalizeBaseRef(baseRef)
	query := fmt.Sprintf(`
SELECT installation_id, repository_id, base_ref, pr_number, base_sha, head_sha,
       patch_ids_json, changed_files_json, seed_symbols_json, impacted_syms_json, updated_at
FROM pr_collision_index
WHERE installation_id = %s AND repository_id = %s AND base_ref = %s AND pr_number = %s`,
		s.ph(1), s.ph(2), s.ph(3), s.ph(4),
	)
	row := s.db.QueryRowContext(ctx, query, tenant.InstallationID, tenant.RepositoryID, baseRef, prNumber)
	rec, err := scanSQLIndexRow(row)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, false, nil
	}
	if err != nil {
		return nil, false, err
	}
	return &rec, true, nil
}

func (s *SQLDBCollisionStore) ListOpenPRs(ctx context.Context, tenant TenantKey, baseRef string) ([]PRIndexRecord, error) {
	if err := tenant.validate(); err != nil {
		return nil, err
	}
	var rows *sql.Rows
	var err error
	if strings.TrimSpace(baseRef) != "" {
		query := fmt.Sprintf(`
SELECT installation_id, repository_id, base_ref, pr_number, base_sha, head_sha,
       patch_ids_json, changed_files_json, seed_symbols_json, impacted_syms_json, updated_at
FROM pr_collision_index
WHERE installation_id = %s AND repository_id = %s AND base_ref = %s
ORDER BY pr_number ASC`, s.ph(1), s.ph(2), s.ph(3))
		rows, err = s.db.QueryContext(ctx, query, tenant.InstallationID, tenant.RepositoryID, NormalizeBaseRef(baseRef))
	} else {
		query := fmt.Sprintf(`
SELECT installation_id, repository_id, base_ref, pr_number, base_sha, head_sha,
       patch_ids_json, changed_files_json, seed_symbols_json, impacted_syms_json, updated_at
FROM pr_collision_index
WHERE installation_id = %s AND repository_id = %s
ORDER BY base_ref ASC, pr_number ASC`, s.ph(1), s.ph(2))
		rows, err = s.db.QueryContext(ctx, query, tenant.InstallationID, tenant.RepositoryID)
	}
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []PRIndexRecord
	for rows.Next() {
		rec, err := scanSQLIndexRow(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, rec)
	}
	return out, rows.Err()
}

func (s *SQLDBCollisionStore) Close() error { return nil }

type sqlRowScanner interface {
	Scan(dest ...any) error
}

func scanSQLIndexRow(sc sqlRowScanner) (PRIndexRecord, error) {
	var r sqliteIndexRow
	if err := sc.Scan(
		&r.InstallationID,
		&r.RepositoryID,
		&r.BaseRef,
		&r.PRNumber,
		&r.BaseSHA,
		&r.HeadSHA,
		&r.PatchIDsJSON,
		&r.ChangedFilesJSON,
		&r.SeedSymbolsJSON,
		&r.ImpactedSymsJSON,
		&r.UpdatedAt,
	); err != nil {
		return PRIndexRecord{}, err
	}
	rec := PRIndexRecord{
		Tenant:   TenantKey{InstallationID: r.InstallationID, RepositoryID: r.RepositoryID},
		BaseRef:  r.BaseRef,
		PRNumber: r.PRNumber,
		BaseSHA:  r.BaseSHA,
		HeadSHA:  r.HeadSHA,
	}
	_ = json.Unmarshal([]byte(r.PatchIDsJSON), &rec.PatchIDs)
	_ = json.Unmarshal([]byte(r.ChangedFilesJSON), &rec.ChangedFiles)
	_ = json.Unmarshal([]byte(r.SeedSymbolsJSON), &rec.SeedSymbolIDs)
	_ = json.Unmarshal([]byte(r.ImpactedSymsJSON), &rec.ImpactedSymbolIDs)
	if ts, err := time.Parse(time.RFC3339Nano, r.UpdatedAt); err == nil {
		rec.UpdatedAt = ts
	}
	return rec, nil
}
