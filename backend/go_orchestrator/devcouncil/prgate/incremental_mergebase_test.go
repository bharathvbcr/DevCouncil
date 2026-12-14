package prgate

import (
	"context"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// The approved head may be reused as the diff base only while the merge base
// recorded with that review is still the merge base. After a retarget to an
// older branch, commits between the new and the recorded merge base are part
// of the PR but lie outside lastReviewed..head, so the scope must fall back to
// merge_base..head.
func TestResolveDiffScopeRequiresTheRecordedMergeBase(t *testing.T) {
	repo, git := setupIncrementalGitRepo(t)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "M0")
	m0 := git("rev-parse", "HEAD")
	git("branch", "old-release", m0)
	writeTestFile(t, repo, "m.go", "package app\nfunc M() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "M1 on main")
	m1 := git("rev-parse", "HEAD")

	git("checkout", "-b", "pr-branch", m1)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "L: reviewed")
	reviewed := git("rev-parse", "HEAD")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "H: next push")
	head := git("rev-parse", "HEAD")

	sess, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}
	ctx := context.Background()

	cases := []struct {
		name          string
		base, head    string
		lastMergeBase string
		wantDiffBase  string
		wantMode      string
		wantReason    string
	}{
		{"descendant head, unchanged merge base", m1, head, m1, reviewed, AnalysisModeIncremental, ""},
		{"identical head, unchanged merge base", m1, reviewed, m1, reviewed, AnalysisModeIncremental, ""},
		{"descendant head after retarget to older base", m0, head, m1, m0, AnalysisModeFullFallback, FallbackMergeBaseMoved},
		{"identical head after retarget to older base", m0, reviewed, m1, m0, AnalysisModeFullFallback, FallbackMergeBaseMoved},
		{"descendant head, merge base not recorded", m1, head, "", m1, AnalysisModeFullFallback, FallbackLastMergeBaseUnknown},
		{"identical head, merge base not recorded", m1, reviewed, "", m1, AnalysisModeFullFallback, FallbackLastMergeBaseUnknown},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			scope, err := ResolveDiffScope(ctx, sess, tc.base, tc.head, reviewed, tc.lastMergeBase)
			if err != nil {
				t.Fatalf("ResolveDiffScope: %v", err)
			}
			if scope.DiffBaseSHA != tc.wantDiffBase || scope.AnalysisMode != tc.wantMode || scope.FallbackReason != tc.wantReason {
				t.Fatalf("scope = %+v, want diff base %s, mode %q, reason %q", scope, tc.wantDiffBase, tc.wantMode, tc.wantReason)
			}
			if scope.LastReviewedSHA != reviewed {
				t.Fatalf("LastReviewedSHA = %s, want %s", scope.LastReviewedSHA, reviewed)
			}
		})
	}
}

// The rewritten-head (range-diff) path recomputes the old merge base from the
// new base, so after a retarget to an older branch it equals the current merge
// base and the base-drift check in selectRangeDiffBase does not fire. The
// recorded merge base must still hold before an `=` prefix may narrow the
// range; otherwise commits between the new and the recorded merge base are
// skipped although they were never reviewed as part of the PR.
func TestResolveDiffScopeRewrittenHeadRequiresTheRecordedMergeBase(t *testing.T) {
	repo, git := setupIncrementalGitRepo(t)
	const bTail = "func C() int { return 3 }\nfunc D() int { return 4 }\nfunc E() int { return 5 }\nfunc F() int { return 6 }\n"
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "M0")
	m0 := git("rev-parse", "HEAD")
	writeTestFile(t, repo, "m.go", "package app\nfunc M() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "M1 on main")
	m1 := git("rev-parse", "HEAD")

	git("checkout", "-b", "pr-branch", m1)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "C1")
	c1 := git("rev-parse", "HEAD")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 2 }\n"+bTail)
	git("add", ".")
	git("commit", "-m", "C2")
	reviewed := git("rev-parse", "HEAD")

	// Amend the last commit so range-diff pairs it as `!`.
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 99 }\n"+bTail)
	git("add", ".")
	git("commit", "--amend", "-m", "C2")
	head := git("rev-parse", "HEAD")

	rd := git("range-diff", m0+".."+reviewed, m0+".."+head)
	if !rangeDiffHasOps(rd, "=", "=", "!") {
		t.Fatalf("fixture range-diff is not an `=`, `=`, `!` series:\n%s", rd)
	}

	sess, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}
	ctx := context.Background()

	cases := []struct {
		name          string
		base          string
		lastMergeBase string
		wantDiffBase  string
		wantMode      string
		wantReason    string
	}{
		{"rewritten head, unchanged merge base", m1, m1, c1, AnalysisModeRangeDiff, ""},
		{"rewritten head after retarget to older base", m0, m1, m0, AnalysisModeFullFallback, FallbackMergeBaseMoved},
		{"rewritten head, merge base not recorded", m1, "", m1, AnalysisModeFullFallback, FallbackLastMergeBaseUnknown},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			scope, err := ResolveDiffScope(ctx, sess, tc.base, head, reviewed, tc.lastMergeBase)
			if err != nil {
				t.Fatalf("ResolveDiffScope: %v", err)
			}
			if scope.DiffBaseSHA != tc.wantDiffBase || scope.AnalysisMode != tc.wantMode || scope.FallbackReason != tc.wantReason {
				t.Fatalf("scope = %+v, want diff base %s, mode %q, reason %q", scope, tc.wantDiffBase, tc.wantMode, tc.wantReason)
			}
			if scope.LastReviewedSHA != reviewed {
				t.Fatalf("LastReviewedSHA = %s, want %s", scope.LastReviewedSHA, reviewed)
			}
		})
	}
}
