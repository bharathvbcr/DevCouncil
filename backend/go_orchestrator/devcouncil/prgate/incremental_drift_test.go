package prgate

import (
	"context"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// A rebase onto a moved target base that keeps an identical (`=`) prefix but
// rewrites a later commit (`!`) must rescan from the new merge base: the
// prefix commits were reviewed against the old base only.
func TestResolveDiffScopeMixedSeriesWithBaseDriftScansFromMergeBase(t *testing.T) {
	repo, git := setupIncrementalGitRepo(t)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	oldBase := git("rev-parse", "HEAD")

	const bTail = "func C() int { return 3 }\nfunc D() int { return 4 }\nfunc E() int { return 5 }\nfunc F() int { return 6 }\n"
	git("checkout", "-b", "pr-branch")
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: update a.go")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 2 }\n"+bTail)
	git("add", ".")
	git("commit", "-m", "commit 2: update b.go")
	reviewed := git("rev-parse", "HEAD")

	// The target branch moves on.
	git("checkout", "main")
	writeTestFile(t, repo, "c.go", "package app\nfunc G() int { return A() }\n")
	git("add", ".")
	git("commit", "-m", "main: new caller")
	newBase := git("rev-parse", "HEAD")

	// Rebase onto the new base: commit 1 identical, commit 2 rewritten.
	git("checkout", "-b", "pr-rebased", newBase)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: update a.go")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 99 }\n"+bTail)
	git("add", ".")
	git("commit", "-m", "commit 2: update b.go")
	head := git("rev-parse", "HEAD")

	rd := git("range-diff", oldBase+".."+reviewed, newBase+".."+head)
	if !rangeDiffHasOps(rd, "=", "!") {
		t.Fatalf("fixture range-diff is not an `=` then `!` series:\n%s", rd)
	}

	sess, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}
	scope, err := ResolveDiffScope(context.Background(), sess, newBase, head, reviewed, oldBase)
	if err != nil {
		t.Fatalf("ResolveDiffScope: %v", err)
	}
	if scope.MergeBaseSHA != newBase {
		t.Fatalf("MergeBaseSHA = %s, want %s", scope.MergeBaseSHA, newBase)
	}
	if scope.DiffBaseSHA != newBase {
		t.Fatalf("DiffBaseSHA = %s, want new merge base %s (scope %+v)", scope.DiffBaseSHA, newBase, scope)
	}
}

func rangeDiffHasOps(out string, ops ...string) bool {
	var got []string
	for _, line := range strings.Split(out, "\n") {
		if m := rangeDiffHeaderRe.FindStringSubmatch(line); len(m) == 3 {
			got = append(got, m[1])
		}
	}
	if len(got) != len(ops) {
		return false
	}
	for i := range ops {
		if got[i] != ops[i] {
			return false
		}
	}
	return true
}
