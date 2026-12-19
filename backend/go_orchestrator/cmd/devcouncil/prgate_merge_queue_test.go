package main

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func runGitMQTest(t *testing.T, dir string, args ...string) string {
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
		t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

func TestParseSiblingRefs(t *testing.T) {
	got := parseSiblingRefs("pr-1, pr-2\npr-3\r\n pr-1 ", []string{"pr-4", "pr-2", ""})
	want := []string{"pr-1", "pr-2", "pr-3", "pr-4"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("parseSiblingRefs = %v, want %v", got, want)
	}
}

func TestStandaloneMergeTreeAndMergeQueuePlanEndToEnd(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	repo := t.TempDir()

	runGitMQTest(t, repo, "init", "-b", "main")
	if err := os.MkdirAll(filepath.Join(repo, "src"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "src/alpha.rs"), []byte("pub fn alpha() -> i32 { 1 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "src/beta.rs"), []byte("pub fn beta() -> i32 { 2 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "NOTES.txt"), []byte("line 1\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitMQTest(t, repo, "add", ".")
	runGitMQTest(t, repo, "commit", "-m", "base")
	baseSHA := runGitMQTest(t, repo, "rev-parse", "HEAD")

	// Sibling branch edits beta.rs (disjoint CSR) + NOTES.txt line 1 (textual conflict).
	runGitMQTest(t, repo, "checkout", "-b", "sib-conflict", baseSHA)
	if err := os.WriteFile(filepath.Join(repo, "src/beta.rs"), []byte("pub fn beta() -> i32 { 20 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "NOTES.txt"), []byte("line 1 from sibling\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitMQTest(t, repo, "add", ".")
	runGitMQTest(t, repo, "commit", "-m", "sib-conflict")

	// Target PR branch edits alpha.rs + NOTES.txt line 1.
	runGitMQTest(t, repo, "checkout", "-b", "pr-head", baseSHA)
	if err := os.WriteFile(filepath.Join(repo, "src/alpha.rs"), []byte("pub fn alpha() -> i32 { 10 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "NOTES.txt"), []byte("line 1 from head\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitMQTest(t, repo, "add", ".")
	runGitMQTest(t, repo, "commit", "-m", "pr-head")
	headSHA := runGitMQTest(t, repo, "rev-parse", "HEAD")

	git, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	mtSummary, extConflicts, resolved := runStandaloneMergeTree(ctx, repo, git, headSHA, []string{"sib-conflict"}, true)
	if mtSummary == nil || mtSummary.SiblingsChecked != 1 || mtSummary.ConflictCount != 1 {
		t.Fatalf("unexpected merge-tree summary: %+v", mtSummary)
	}
	if len(extConflicts) != 1 || !reflect.DeepEqual(extConflicts[0].Paths, []string{"NOTES.txt"}) {
		t.Fatalf("unexpected external conflicts: %+v", extConflicts)
	}

	plan, labels, err := runStandaloneMergeQueuePlan(ctx, repo, git, devmapBin, baseSHA, headSHA, resolved, extConflicts, 2*time.Minute)
	if err != nil {
		t.Fatalf("runStandaloneMergeQueuePlan failed: %v", err)
	}
	if plan == nil || plan.Status != "conflicts" || !plan.Verified {
		t.Fatalf("expected verified conflicts plan, got %+v", plan)
	}
	if len(plan.CompatibleBatches) != 2 {
		t.Fatalf("expected 2 compatible batches, got %+v", plan.CompatibleBatches)
	}
	if len(plan.ConflictMatrix) != 1 || !plan.ConflictMatrix[0].GitMergeTreeConflict {
		t.Fatalf("expected git_merge_tree_conflict=true in conflict_matrix, got %+v", plan.ConflictMatrix)
	}
	if !reflect.DeepEqual(plan.ConflictMatrix[0].MergeTreePaths, []string{"NOTES.txt"}) {
		t.Fatalf("expected merge_tree_paths=[NOTES.txt], got %v", plan.ConflictMatrix[0].MergeTreePaths)
	}

	// Verify prgate.Evaluate + RenderMarkdown includes merge-tree finding, merge-queue plan, and 1-by-N note.
	rep := prgate.Evaluate(prgate.EvalInput{
		Mode:                    "enforce",
		BaseSHA:                 baseSHA,
		HeadSHA:                 headSHA,
		MergeBaseSHA:            baseSHA,
		MergeTree:               mtSummary,
		MergeQueuePlan:          plan,
		MergeQueueLabels:        labels,
		MergeQueueExternalScope: "target_vs_siblings",
	})
	if rep.Outcome != prgate.OutcomeFailure && rep.Outcome != prgate.OutcomeError {
		t.Fatalf("expected failure/error outcome for merge-tree conflict, got %q", rep.Outcome)
	}
	md := prgate.RenderMarkdown(rep)
	for _, want := range []string{
		"#### Merge-Tree Collision Check",
		"#### DevMap Merge Queue Plan",
		"NOTES.txt",
		"1-by-N",
		"sibling-vs-sibling",
	} {
		if !strings.Contains(md, want) {
			t.Fatalf("expected markdown to contain %q, got:\n%s", want, md)
		}
	}
}
