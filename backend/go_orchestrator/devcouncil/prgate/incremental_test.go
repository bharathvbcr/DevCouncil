package prgate

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func setupIncrementalGitRepo(t *testing.T) (string, func(args ...string) string) {
	t.Helper()
	dir := t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init", "-b", "main")
	return dir, runGit
}

func writeTestFile(t *testing.T, root, rel, content string) {
	t.Helper()
	full := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestResolveDiffScopeFastForwardIncremental(t *testing.T) {
	repo, git := setupIncrementalGitRepo(t)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	git("checkout", "-b", "pr-branch")
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "first PR commit")
	reviewedSHA := git("rev-parse", "HEAD")

	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "second PR commit")
	headSHA := git("rev-parse", "HEAD")

	sess, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}
	scope, err := ResolveDiffScope(context.Background(), sess, baseSHA, headSHA, reviewedSHA, baseSHA)
	if err != nil {
		t.Fatalf("ResolveDiffScope: %v", err)
	}
	if scope.AnalysisMode != AnalysisModeIncremental {
		t.Fatalf("AnalysisMode = %q, want %q", scope.AnalysisMode, AnalysisModeIncremental)
	}
	if scope.DiffBaseSHA != reviewedSHA {
		t.Fatalf("DiffBaseSHA = %s, want %s", scope.DiffBaseSHA, reviewedSHA)
	}
	if scope.MergeBaseSHA != baseSHA {
		t.Fatalf("MergeBaseSHA = %s, want %s", scope.MergeBaseSHA, baseSHA)
	}

	// Verify CollectRangeState scoped to DiffBaseSHA..headSHA sees ONLY b.go (not a.go).
	state, err := verify.CollectRangeState(context.Background(), repo, scope.DiffBaseSHA, headSHA)
	if err != nil {
		t.Fatalf("CollectRangeState: %v", err)
	}
	if len(state.Changed) != 1 || state.Changed[0] != "b.go" {
		t.Fatalf("incremental changed files = %v, want [b.go]", state.Changed)
	}
}

func TestResolveDiffScopeForcePushRangeDiff(t *testing.T) {
	repo, git := setupIncrementalGitRepo(t)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	// Original PR branch: commit 1 modifies a.go, commit 2 modifies b.go.
	git("checkout", "-b", "pr-branch")
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: update a.go")
	// commit 2 carries enough unchanged context that git range-diff pairs
	// its rewrite below as `!` rather than as a dropped `<` plus added `>`.
	const bTail = "func C() int { return 3 }\nfunc D() int { return 4 }\nfunc E() int { return 5 }\nfunc F() int { return 6 }\n"
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 2 }\n"+bTail)
	git("add", ".")
	git("commit", "-m", "commit 2: update b.go")
	oldReviewedSHA := git("rev-parse", "HEAD")

	// Simulate force-push / rewrite: commit 1 unchanged (=), commit 2 rewritten (!).
	git("checkout", "-b", "pr-rewritten", baseSHA)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: update a.go")
	rewrittenCommit1 := git("rev-parse", "HEAD")

	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 99 }\n"+bTail)
	git("add", ".")
	git("commit", "-m", "commit 2: update b.go")
	newHeadSHA := git("rev-parse", "HEAD")

	sess, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}
	scope, err := ResolveDiffScope(context.Background(), sess, baseSHA, newHeadSHA, oldReviewedSHA, baseSHA)
	if err != nil {
		t.Fatalf("ResolveDiffScope force-push: %v", err)
	}
	if scope.AnalysisMode != AnalysisModeRangeDiff {
		t.Fatalf("AnalysisMode = %q, want %q", scope.AnalysisMode, AnalysisModeRangeDiff)
	}
	if scope.DiffBaseSHA != rewrittenCommit1 {
		t.Fatalf("DiffBaseSHA = %s, want rewritten commit 1 %s", scope.DiffBaseSHA, rewrittenCommit1)
	}

	// Only rewritten commit 2's file (b.go) is in the narrowed range.
	state, err := verify.CollectRangeState(context.Background(), repo, scope.DiffBaseSHA, newHeadSHA)
	if err != nil {
		t.Fatalf("CollectRangeState: %v", err)
	}
	if len(state.Changed) != 1 || state.Changed[0] != "b.go" {
		t.Fatalf("range-diff narrowed changed files = %v, want [b.go]", state.Changed)
	}

	// Now rewrite commit 1 itself -> must evaluate full merge_base..head (both a.go and b.go).
	git("checkout", "-b", "pr-rewritten-all", baseSHA)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 42 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: modified a.go")
	writeTestFile(t, repo, "b.go", "package app\nfunc B() int { return 99 }\n")
	git("add", ".")
	git("commit", "-m", "commit 2: update b.go")
	allRewrittenHead := git("rev-parse", "HEAD")

	scopeAll, err := ResolveDiffScope(context.Background(), sess, baseSHA, allRewrittenHead, oldReviewedSHA, baseSHA)
	if err != nil {
		t.Fatalf("ResolveDiffScope all-rewritten: %v", err)
	}
	if scopeAll.AnalysisMode != AnalysisModeRangeDiff {
		t.Fatalf("AnalysisMode = %q, want %q", scopeAll.AnalysisMode, AnalysisModeRangeDiff)
	}
	if scopeAll.DiffBaseSHA != baseSHA {
		t.Fatalf("DiffBaseSHA = %s, want mergeBase %s", scopeAll.DiffBaseSHA, baseSHA)
	}
	stateAll, err := verify.CollectRangeState(context.Background(), repo, scopeAll.DiffBaseSHA, allRewrittenHead)
	if err != nil {
		t.Fatalf("CollectRangeState all-rewritten: %v", err)
	}
	if len(stateAll.Changed) != 2 {
		t.Fatalf("expected both a.go and b.go in full range-diff scope, got %v", stateAll.Changed)
	}
}

func TestResolveDiffScopeFallbackWhenMissingOrUnreachable(t *testing.T) {
	repo, git := setupIncrementalGitRepo(t)
	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	writeTestFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	headSHA := git("rev-parse", "HEAD")

	sess, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}

	// Case 1: empty lastReviewedSHA -> full mode
	scopeEmpty, err := ResolveDiffScope(context.Background(), sess, baseSHA, headSHA, "", "")
	if err != nil {
		t.Fatalf("ResolveDiffScope empty: %v", err)
	}
	if scopeEmpty.AnalysisMode != AnalysisModeFull || scopeEmpty.DiffBaseSHA != baseSHA {
		t.Fatalf("unexpected empty scope: %+v", scopeEmpty)
	}

	// Case 2: unreachable lastReviewedSHA -> safe full fallback
	missingSHA := strings.Repeat("a", 40)
	scopeMissing, err := ResolveDiffScope(context.Background(), sess, baseSHA, headSHA, missingSHA, baseSHA)
	if err != nil {
		t.Fatalf("ResolveDiffScope missing: %v", err)
	}
	if scopeMissing.AnalysisMode != AnalysisModeFullFallback {
		t.Fatalf("AnalysisMode = %q, want %q", scopeMissing.AnalysisMode, AnalysisModeFullFallback)
	}
	if scopeMissing.FallbackReason != FallbackLastReviewedUnreachable {
		t.Fatalf("FallbackReason = %q, want %q", scopeMissing.FallbackReason, FallbackLastReviewedUnreachable)
	}
	if scopeMissing.DiffBaseSHA != baseSHA {
		t.Fatalf("DiffBaseSHA = %s, want mergeBase %s", scopeMissing.DiffBaseSHA, baseSHA)
	}

	// Verify Report propagates incremental metadata cleanly.
	rep := Evaluate(EvalInput{
		Mode:            "enforce",
		BaseSHA:         baseSHA,
		HeadSHA:         headSHA,
		MergeBaseSHA:    scopeMissing.MergeBaseSHA,
		LastReviewedSHA: scopeMissing.LastReviewedSHA,
		DiffBaseSHA:     scopeMissing.DiffBaseSHA,
		AnalysisMode:    scopeMissing.AnalysisMode,
		FallbackReason:  scopeMissing.FallbackReason,
		Range:           cleanRange(),
		Blast:           cleanBlast(),
	})
	if rep.AnalysisMode != AnalysisModeFullFallback || rep.FallbackReason != FallbackLastReviewedUnreachable || rep.LastReviewedSHA != missingSHA {
		t.Fatalf("report missing incremental metadata: %+v", rep)
	}
	md := RenderMarkdown(rep)
	if !strings.Contains(md, "**Analysis scope:** `full_fallback`") {
		t.Fatalf("expected analysis scope in markdown:\n%s", md)
	}
}
