package prgate

import (
	"context"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func TestSelectRangeDiffBaseDroppedCommitFallsBackToMergeBase(t *testing.T) {
	const mergeBase = "1111111111111111111111111111111111111111"
	const head = "2222222222222222222222222222222222222222"
	cases := map[string]string{
		"dropped tail":    "1:  aaaaaaa = 1:  aaaaaaa first\n2:  bbbbbbb < -:  ------- second\n",
		"dropped at end":  "1:  aaaaaaa = 1:  aaaaaaa first\n2:  bbbbbbb < -:  -------\n",
		"padded numbers":  " 1:  aaaaaaa =  1:  aaaaaaa first\n 2:  bbbbbbb <  -:  ------- second\n",
		"unparsed header": "1:  aaaaaaa = 1:  aaaaaaa first\n2:  bbbbbbb ? 2:  ccccccc second\n",
	}
	for name, out := range cases {
		t.Run(name, func(t *testing.T) {
			got := selectRangeDiffBase(context.Background(), nil, out, mergeBase, mergeBase, head)
			if got != mergeBase {
				t.Fatalf("selectRangeDiffBase = %s, want merge base %s", got, mergeBase)
			}
		})
	}
}

// A force-push that resets the head to an earlier reviewed commit drops the
// later commit; the net PR diff changed, so the full range must be scanned.
func TestResolveDiffScopeResetToParentScansFullRange(t *testing.T) {
	repo, git := setupIncrementalGitRepo(t)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	git("checkout", "-b", "pr-branch")
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit A")
	commitA := git("rev-parse", "HEAD")
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 3 }\n")
	git("add", ".")
	git("commit", "-m", "commit B")
	reviewedB := git("rev-parse", "HEAD")

	sess, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}
	scope, err := ResolveDiffScope(context.Background(), sess, baseSHA, commitA, reviewedB, baseSHA)
	if err != nil {
		t.Fatalf("ResolveDiffScope: %v", err)
	}
	if scope.DiffBaseSHA != baseSHA {
		t.Fatalf("DiffBaseSHA = %s, want merge base %s (scope %+v)", scope.DiffBaseSHA, baseSHA, scope)
	}
}
