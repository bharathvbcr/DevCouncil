package prdedup

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

func runGit(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

func initTestRepo(t *testing.T) (string, string) {
	t.Helper()
	if _, err := exec.LookPath("git"); err != nil {
		t.Skipf("git not available: %v", err)
	}
	dir := t.TempDir()
	runGit(t, dir, "init", "--quiet", "-b", "main")
	runGit(t, dir, "config", "user.email", "test@example.com")
	runGit(t, dir, "config", "user.name", "Test Author")
	runGit(t, dir, "config", "commit.gpgsign", "false")

	writeFile(t, dir, "a.txt", "line1\nline2\n")
	writeFile(t, dir, "b.txt", "alpha\nbeta\n")
	runGit(t, dir, "add", ".")
	runGit(t, dir, "commit", "--quiet", "-m", "initial commit")
	baseSHA := runGit(t, dir, "rev-parse", "HEAD")
	return dir, baseSHA
}

func writeFile(t *testing.T, dir, rel, content string) {
	t.Helper()
	full := filepath.Join(dir, rel)
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatalf("mkdir %s: %v", full, err)
	}
	if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
		t.Fatalf("write %s: %v", full, err)
	}
}

func TestComputeCanonicalPatchIDMatchesOrchestrateContract(t *testing.T) {
	ctx := context.Background()
	dir, baseSHA := initTestRepo(t)

	// 1. Empty diff -> ("empty", true)
	emptyRes, err := ComputeCanonicalPatchID(ctx, dir, baseSHA, baseSHA)
	if err != nil {
		t.Fatalf("empty diff patch-id: %v", err)
	}
	if !emptyRes.Empty || emptyRes.PatchID != "empty" {
		t.Fatalf("expected empty patch-id, got %+v", emptyRes)
	}

	// 2. Branch 1 modifies a.txt
	runGit(t, dir, "checkout", "--quiet", "-b", "pr-1", baseSHA)
	writeFile(t, dir, "a.txt", "line1\nline2-changed\n")
	runGit(t, dir, "add", "a.txt")
	runGit(t, dir, "commit", "--quiet", "-m", "PR 1 commit message")
	head1 := runGit(t, dir, "rev-parse", "HEAD")

	// 3. Branch 2 makes the exact same textual change with a different commit message and author
	runGit(t, dir, "checkout", "--quiet", "-b", "pr-2", baseSHA)
	writeFile(t, dir, "a.txt", "line1\nline2-changed\n")
	runGit(t, dir, "add", "a.txt")
	runGit(t, dir, "-c", "user.name=Other Agent", "commit", "--quiet", "-m", "PR 2 totally different message")
	head2 := runGit(t, dir, "rev-parse", "HEAD")

	// 4. Branch 3 makes a different change
	runGit(t, dir, "checkout", "--quiet", "-b", "pr-3", baseSHA)
	writeFile(t, dir, "a.txt", "line1\nline2-different\n")
	runGit(t, dir, "add", "a.txt")
	runGit(t, dir, "commit", "--quiet", "-m", "PR 3 distinct change")
	head3 := runGit(t, dir, "rev-parse", "HEAD")

	p1, err := ComputeCanonicalPatchID(ctx, dir, baseSHA, head1)
	if err != nil {
		t.Fatalf("patch-id pr-1: %v", err)
	}
	p2, err := ComputeCanonicalPatchID(ctx, dir, baseSHA, head2)
	if err != nil {
		t.Fatalf("patch-id pr-2: %v", err)
	}
	p3, err := ComputeCanonicalPatchID(ctx, dir, baseSHA, head3)
	if err != nil {
		t.Fatalf("patch-id pr-3: %v", err)
	}

	if p1.Empty || p2.Empty || p3.Empty {
		t.Fatalf("expected non-empty patch IDs: p1=%+v p2=%+v p3=%+v", p1, p2, p3)
	}
	if p1.PatchID != p2.PatchID {
		t.Fatalf("identical patches must share canonical patch-id: p1=%q p2=%q", p1.PatchID, p2.PatchID)
	}
	if p1.PatchID == p3.PatchID {
		t.Fatalf("distinct patches must produce different patch-ids: %q", p1.PatchID)
	}
	if len(p1.PatchID) != 40 {
		t.Fatalf("expected 40-hex git patch-id, got %q", p1.PatchID)
	}

	// Flag-like refs must be rejected.
	if _, err := ComputeCanonicalPatchID(ctx, dir, "--option", head1); err == nil {
		t.Fatalf("expected error for flag-like base ref")
	}
}

func TestSimulateMergeConflictsCleanConflictAndFailClosed(t *testing.T) {
	ctx := context.Background()
	dir, baseSHA := initTestRepo(t)

	// Base advances on a.txt and b.txt
	runGit(t, dir, "checkout", "--quiet", "main")
	writeFile(t, dir, "a.txt", "line1\nmain-change\n")
	writeFile(t, dir, "b.txt", "alpha\nmain-beta\n")
	runGit(t, dir, "add", ".")
	runGit(t, dir, "commit", "--quiet", "-m", "main advances")
	mainHead := runGit(t, dir, "rev-parse", "HEAD")

	// Disjoint PR branch edits c.txt -> clean merge
	runGit(t, dir, "checkout", "--quiet", "-b", "clean-pr", baseSHA)
	writeFile(t, dir, "c.txt", "brand new file\n")
	runGit(t, dir, "add", "c.txt")
	runGit(t, dir, "commit", "--quiet", "-m", "clean pr")
	cleanHead := runGit(t, dir, "rev-parse", "HEAD")

	cleanRes, err := SimulateMergeConflicts(ctx, dir, mainHead, cleanHead)
	if err != nil {
		t.Fatalf("clean merge-tree failed: %v", err)
	}
	if cleanRes.HasConflicts || len(cleanRes.ConflictFiles) != 0 || cleanRes.TreeOID == "" {
		t.Fatalf("expected clean merge-tree result, got %+v", cleanRes)
	}

	// Conflicting PR branch edits a.txt and b.txt differently -> conflict on both
	runGit(t, dir, "checkout", "--quiet", "-b", "conflict-pr", baseSHA)
	writeFile(t, dir, "a.txt", "line1\npr-conflict-change\n")
	writeFile(t, dir, "b.txt", "alpha\npr-conflict-beta\n")
	runGit(t, dir, "add", ".")
	runGit(t, dir, "commit", "--quiet", "-m", "conflicting pr")
	conflictHead := runGit(t, dir, "rev-parse", "HEAD")

	conflictRes, err := SimulateMergeConflicts(ctx, dir, mainHead, conflictHead)
	if err != nil {
		t.Fatalf("conflicting merge-tree returned error instead of conflict result: %v", err)
	}
	if !conflictRes.HasConflicts {
		t.Fatalf("expected HasConflicts=true, got %+v", conflictRes)
	}
	wantFiles := []string{"a.txt", "b.txt"}
	if !reflect.DeepEqual(conflictRes.ConflictFiles, wantFiles) {
		t.Fatalf("ConflictFiles = %v, want %v", conflictRes.ConflictFiles, wantFiles)
	}

	// Invalid ref must fail closed with error (never return HasConflicts=false, err=nil).
	if _, err := SimulateMergeConflicts(ctx, dir, mainHead, strings.Repeat("f", 40)); err == nil {
		t.Fatalf("expected fail-closed error for missing commit SHA")
	}
}

func TestPRIndexDuplicatesSymbolOverlapsAndEviction(t *testing.T) {
	now := time.Date(2026, 12, 1, 12, 0, 0, 0, time.UTC)
	idx := NewPRIndex(PRIndexConfig{
		MaxEntriesPerRepo: 10,
		MaxEntriesGlobal:  20,
		TTL:               time.Hour,
		Now:               func() time.Time { return now },
	})

	repo := "Acme/Widget"
	symSigHash := HashSymbol(repo, "billing::CalculateInvoice")
	symOtherHash := HashSymbol(repo, "billing::FormatReceipt")

	// PR #10 changes billing::CalculateInvoice (BlastSeed) in pkg/billing/calc.go
	if err := idx.Upsert(PREntry{
		Repo:             repo,
		Number:           10,
		BaseBranch:       "main",
		HeadSHA:          strings.Repeat("a", 40),
		PatchID:          strings.Repeat("1", 40),
		ChangedFiles:     []string{"pkg/billing/calc.go"},
		SeedSymbolHashes: []string{symSigHash},
	}); err != nil {
		t.Fatalf("upsert PR 10: %v", err)
	}

	// PR #11 edits a DIFFERENT file (pkg/api/handler.go) whose BlastImpact touches billing::CalculateInvoice
	candidate11 := PREntry{
		Repo:               repo,
		Number:             11,
		BaseBranch:         "main",
		HeadSHA:            strings.Repeat("b", 40),
		PatchID:            strings.Repeat("2", 40),
		ChangedFiles:       []string{"pkg/api/handler.go"},
		SeedSymbolHashes:   []string{symOtherHash},
		ImpactSymbolHashes: []string{symSigHash},
	}
	col11 := idx.LookupCollisions(repo, candidate11)
	if len(col11.DuplicateOfPRs) != 0 {
		t.Fatalf("expected no duplicate PRs for #11, got %+v", col11)
	}
	if len(col11.SymbolOverlaps) != 1 {
		t.Fatalf("expected 1 cross-file symbol overlap with PR #10, got %+v", col11)
	}
	ov := col11.SymbolOverlaps[0]
	if ov.PeerPR != 10 || ov.OverlapCount != 1 || ov.ImpactToSeedCount != 1 || !reflect.DeepEqual(ov.PeerChangedFiles, []string{"pkg/billing/calc.go"}) {
		t.Fatalf("unexpected symbol overlap detail: %+v", ov)
	}

	// PR #12 has the exact same PatchID as PR #10 (O(1) duplicate detection)
	candidate12 := PREntry{
		Repo:       repo,
		Number:     12,
		BaseBranch: "main",
		HeadSHA:    strings.Repeat("c", 40),
		PatchID:    strings.Repeat("1", 40),
	}
	col12 := idx.LookupCollisions(repo, candidate12)
	if !reflect.DeepEqual(col12.DuplicateOfPRs, []int{10}) || col12.CanonicalPR != 10 {
		t.Fatalf("expected duplicate of canonical PR #10, got %+v", col12)
	}

	// Evict PR #10 on `pull_request` `closed` -> stale duplicate and overlap alerts disappear
	if err := idx.Remove(repo, 10); err != nil {
		t.Fatalf("remove PR 10: %v", err)
	}
	col11After := idx.LookupCollisions(repo, candidate11)
	if len(col11After.SymbolOverlaps) != 0 {
		t.Fatalf("expected overlap to disappear after PR #10 closed, got %+v", col11After)
	}
	col12After := idx.LookupCollisions(repo, candidate12)
	if len(col12After.DuplicateOfPRs) != 0 {
		t.Fatalf("expected duplicate to disappear after PR #10 closed, got %+v", col12After)
	}
}

func TestPRIndexBoundsLRUAndTTLExpiry(t *testing.T) {
	now := time.Date(2026, 12, 1, 12, 0, 0, 0, time.UTC)
	idx := NewPRIndex(PRIndexConfig{
		MaxEntriesPerRepo: 2,
		MaxEntriesGlobal:  3,
		TTL:               30 * time.Minute,
		Now:               func() time.Time { return now },
	})

	for _, n := range []int{1, 2, 3} {
		if err := idx.Upsert(PREntry{
			Repo:    "acme/repo-a",
			Number:  n,
			HeadSHA: strings.Repeat("a", 40),
		}); err != nil {
			t.Fatalf("upsert %d: %v", n, err)
		}
	}
	// Per-repo cap is 2: PR #1 (LRU) must be evicted.
	if _, ok := idx.Get("acme/repo-a", 1); ok {
		t.Fatalf("expected LRU PR #1 to be evicted by per-repo cap")
	}
	if idx.RepoCount("acme/repo-a") != 2 {
		t.Fatalf("expected repo count 2, got %d", idx.RepoCount("acme/repo-a"))
	}

	// Global cap is 3: adding 2 entries in repo-b must evict global LRU (PR #2 in repo-a).
	for _, n := range []int{10, 11} {
		if err := idx.Upsert(PREntry{
			Repo:    "acme/repo-b",
			Number:  n,
			HeadSHA: strings.Repeat("b", 40),
		}); err != nil {
			t.Fatalf("upsert repo-b %d: %v", n, err)
		}
	}
	if _, ok := idx.Get("acme/repo-a", 2); ok {
		t.Fatalf("expected global LRU PR #2 in repo-a to be evicted")
	}

	// Advance clock past TTL -> all entries expire.
	now = now.Add(31 * time.Minute)
	if idx.RepoCount("acme/repo-a") != 0 || idx.RepoCount("acme/repo-b") != 0 {
		t.Fatalf("expected all entries to expire after TTL")
	}
}

func TestPRIndexSnapshotPersistenceCorruptFallbackAndPrivacy(t *testing.T) {
	snapPath := filepath.Join(t.TempDir(), "prindex.json")
	now := time.Date(2026, 12, 1, 12, 0, 0, 0, time.UTC)

	idx, err := OpenPRIndex(PRIndexConfig{
		SnapshotPath: snapPath,
		Now:          func() time.Time { return now },
	})
	if err != nil {
		t.Fatalf("open fresh snapshot: %v", err)
	}

	rawSeed := "SECRET_PROPRIETARY_SYMBOL_SEED_99"
	rawImpact := "SECRET_PROPRIETARY_SYMBOL_IMPACT_99"
	if err := idx.Upsert(PREntry{
		Repo:               "acme/widget",
		Number:             42,
		BaseBranch:         "main",
		HeadSHA:            strings.Repeat("a", 40),
		PatchID:            strings.Repeat("5", 40),
		ChangedFiles:       []string{"pkg/core.go"},
		SeedSymbolHashes:   []string{HashSymbol("acme/widget", rawSeed), "NOT_A_HASH_RAW_SYMBOL"},
		ImpactSymbolHashes: []string{HashSymbol("acme/widget", rawImpact)},
	}); err != nil {
		t.Fatalf("upsert: %v", err)
	}

	// Privacy check: raw symbol names and non-hash strings must NEVER appear in snapshot file.
	rawBytes, err := os.ReadFile(snapPath)
	if err != nil {
		t.Fatalf("read snapshot: %v", err)
	}
	snapStr := string(rawBytes)
	for _, forbidden := range []string{rawSeed, rawImpact, "NOT_A_HASH_RAW_SYMBOL"} {
		if strings.Contains(snapStr, forbidden) {
			t.Fatalf("PRIndex snapshot leaked %q:\n%s", forbidden, snapStr)
		}
	}

	// Reload from persisted snapshot cleanly.
	reloaded, err := OpenPRIndex(PRIndexConfig{
		SnapshotPath: snapPath,
		Now:          func() time.Time { return now },
	})
	if err != nil {
		t.Fatalf("reload snapshot: %v", err)
	}
	if !reloaded.RepoInitialized("acme/widget") || reloaded.RepoCount("acme/widget") != 1 {
		t.Fatalf("expected reloaded index to contain acme/widget PR #42")
	}
	got, ok := reloaded.Get("acme/widget", 42)
	if !ok || got.PatchID != strings.Repeat("5", 40) || len(got.SeedSymbolHashes) != 1 || len(got.ImpactSymbolHashes) != 1 {
		t.Fatalf("unexpected reloaded entry: %+v (ok=%t)", got, ok)
	}

	// Corrupt snapshot falls back cleanly to empty usable index + non-nil load error.
	if err := os.WriteFile(snapPath, []byte("{corrupt json"), 0o600); err != nil {
		t.Fatalf("write corrupt snapshot: %v", err)
	}
	fallback, loadErr := OpenPRIndex(PRIndexConfig{
		SnapshotPath: snapPath,
		Now:          func() time.Time { return now },
	})
	if loadErr == nil {
		t.Fatalf("expected error on corrupt snapshot")
	}
	if fallback == nil || fallback.RepoInitialized("acme/widget") || fallback.RepoCount("acme/widget") != 0 {
		t.Fatalf("corrupt snapshot must fall back to clean uninitialized index")
	}
}
