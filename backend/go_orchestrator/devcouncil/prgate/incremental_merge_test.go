package prgate

import (
	"context"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// A rewritten range whose ordinary commits are all identical (`=`) but which
// also carries a merge commit that changes the tree must not be skipped:
// range-diff omits merges, so the gate falls back to merge_base..head.
func TestResolveDiffScopeRangeDiffWithMergeFallsBackToMergeBase(t *testing.T) {
	repo, git := setupIncrementalGitRepo(t)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	git("checkout", "-b", "pr-branch")
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: update a.go", "--date=2001-01-01T00:00:00Z")
	oldReviewedSHA := git("rev-parse", "HEAD")

	// Rewrite commit 1 with the same patch, then add an evil merge that
	// introduces evil.go without any ordinary commit carrying it.
	git("checkout", "-b", "pr-rewritten", baseSHA)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: update a.go", "--date=2002-02-02T00:00:00Z")
	rewritten1 := git("rev-parse", "HEAD")
	if rewritten1 == oldReviewedSHA {
		t.Fatal("rewrite produced the same commit; fixture is not a rewrite")
	}
	writeTestFile(t, repo, "evil.go", "package app\nfunc Evil() {}\n")
	git("add", ".")
	tree := git("write-tree")
	mergeSHA := git("commit-tree", tree, "-p", rewritten1, "-p", baseSHA, "-m", "merge")
	git("reset", "-q", "--hard", mergeSHA)

	rd := git("range-diff", baseSHA+".."+oldReviewedSHA, baseSHA+".."+mergeSHA)
	t.Logf("range-diff:\n%s", rd)

	sess, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}
	scope, err := ResolveDiffScope(context.Background(), sess, baseSHA, mergeSHA, oldReviewedSHA, baseSHA)
	if err != nil {
		t.Fatalf("ResolveDiffScope: %v", err)
	}
	if scope.DiffBaseSHA != baseSHA {
		t.Fatalf("DiffBaseSHA = %s, want merge base %s (scope %+v)", scope.DiffBaseSHA, baseSHA, scope)
	}
	if scope.AnalysisMode != AnalysisModeFullFallback || scope.FallbackReason != FallbackRangeDiffMerges {
		t.Fatalf("scope = %+v, want full_fallback/%s", scope, FallbackRangeDiffMerges)
	}
	state, err := verify.CollectRangeState(context.Background(), repo, scope.DiffBaseSHA, mergeSHA)
	if err != nil {
		t.Fatalf("CollectRangeState: %v", err)
	}
	found := false
	for _, p := range state.Changed {
		if p == "evil.go" {
			found = true
		}
	}
	if !found {
		t.Fatalf("merge-introduced evil.go missing from gate range: %v", state.Changed)
	}
}
