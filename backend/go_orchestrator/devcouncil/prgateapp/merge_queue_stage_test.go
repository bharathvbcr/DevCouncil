package prgateapp

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// writeStage3IndexingFakeDevCouncil creates an executable shell script that
// mimics Stage 3 (`devcouncil pr-gate --build-index=true`) by running
// `devmap build .` inside `--repo` (which is checked out at `req.HeadSHA`)
// before writing a valid prgate.Report JSON to `--json-out`.
func writeStage3IndexingFakeDevCouncil(t *testing.T) string {
	t.Helper()
	binDir := t.TempDir()
	binPath := filepath.Join(binDir, "devcouncil")
	script := `#!/bin/sh
set -eu
repo=""
base=""
head=""
json_out=""
devmap_bin=""
while [ $# -gt 0 ]; do
  case "$1" in
    --repo) repo="$2"; shift 2 ;;
    --base) base="$2"; shift 2 ;;
    --head) head="$2"; shift 2 ;;
    --json-out) json_out="$2"; shift 2 ;;
    --devmap) devmap_bin="$2"; shift 2 ;;
    *) shift ;;
  esac
done

if [ -n "$devmap_bin" ]; then
  (cd "$repo" && "$devmap_bin" build .) >/dev/null
fi

mb="$(git -C "$repo" merge-base "$base" "$head")"
cat > "$json_out" <<EOF
{"schema":"devcouncil.pr_gate/v1","outcome":"success","exit_code":0,"mode":"enforce","base_sha":"$base","head_sha":"$head","merge_base_sha":"$mb"}
EOF
`
	if err := os.WriteFile(binPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write stage3 fake devcouncil: %v", err)
	}
	return binPath
}

func setupShiftedOffsetMergeQueueFixture(t *testing.T) (fx *gitHTTPFixture, baseSHA, headSHA, sibConflictSHA, sibDisjointSHA string) {
	t.Helper()
	fx = newGitHTTPFixture(t, "")
	baseSrc := `pub fn alpha() -> i32 {
    let x = 1;
    x + 1
}

pub fn beta() -> i32 {
    let y = 2;
    y + 2
}
`
	baseSHA = fx.commitFile("src/shared.rs", baseSrc, "base commit")

	// PR head expands alpha()'s body (shifting beta()'s byte offsets relative to base)
	// without touching beta().
	runGit(t, fx.workDir, "checkout", "-b", "pr-head", baseSHA)
	headSrc := strings.Replace(
		baseSrc,
		"    let x = 1;\n    x + 1",
		"    let pad_a = 100;\n    let pad_b = 200;\n    let pad_c = pad_a + pad_b;\n    let x = 10;\n    x + pad_c",
		1,
	)
	headSHA = fx.commitFile("src/shared.rs", headSrc, "pr head shifts offsets and edits alpha")

	// Sibling PR 1 edits alpha() from base -> direct symbol conflict with PR head.
	runGit(t, fx.workDir, "checkout", "-b", "sib-conflict", baseSHA)
	sibConflictSrc := strings.Replace(baseSrc, "let x = 1;", "let x = 99;", 1)
	sibConflictSHA = fx.commitFile("src/shared.rs", sibConflictSrc, "sibling edits alpha")

	// Sibling PR 2 edits only beta() from base -> disjoint from PR head and sibling 1.
	runGit(t, fx.workDir, "checkout", "-b", "sib-disjoint", baseSHA)
	sibDisjointSrc := strings.Replace(baseSrc, "let y = 2;", "let y = 200;", 1)
	sibDisjointSHA = fx.commitFile("src/shared.rs", sibDisjointSrc, "sibling edits beta")

	fx.pushAll()
	return fx, baseSHA, headSHA, sibConflictSHA, sibDisjointSHA
}

func TestCLIRunnerStage4BuildsIsolatedBaseWorktreeWithoutClobberingHead(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	fx, baseSHA, headSHA, sibConflictSHA, sibDisjointSHA := setupShiftedOffsetMergeQueueFixture(t)

	runner := &CLIRunner{
		DevCouncilBin: writeStage3IndexingFakeDevCouncil(t),
		DevMapBin:     devmapBin,
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
	}

	req := RunRequest{
		Owner:      "acme",
		Repo:       "demo",
		CloneURL:   fx.cloneURL,
		BaseRef:    "main",
		BaseSHA:    baseSHA,
		HeadSHA:    headSHA,
		PullNumber: 10,
		EventType:  "pull_request",
		Siblings: []SiblingPR{
			{Number: 11, BaseSHA: baseSHA, HeadSHA: sibConflictSHA},
			{Number: 12, BaseSHA: baseSHA, HeadSHA: sibDisjointSHA},
		},
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	// 1. Verify RunSuite end-to-end (Stage 3 indexes req.HeadSHA in repoDir,
	//    Stage 4 creates isolated base worktree, indexes req.BaseSHA, and produces
	//    a verified merge-queue plan with accurate symbol conflict detection).
	res, err := runner.RunSuite(ctx, req)
	if err != nil {
		t.Fatalf("RunSuite failed: %v", err)
	}
	if res.PRGateErr != nil {
		t.Fatalf("Stage 3 PRGateErr = %v", res.PRGateErr)
	}
	plan := res.Dedup.MergeQueuePlan
	if plan == nil {
		t.Fatalf("expected Stage 4 MergeQueuePlan to be populated")
	}
	if plan.Status != "conflicts" || !plan.Verified {
		t.Fatalf("expected verified conflicts plan, got status=%q verified=%v reason=%q", plan.Status, plan.Verified, plan.DegradedReason)
	}
	if plan.HasConflicts == nil || !*plan.HasConflicts {
		t.Fatalf("expected has_conflicts=true, got %v", plan.HasConflicts)
	}
	if plan.BaseHeadSHA != baseSHA {
		t.Fatalf("BaseHeadSHA = %q, want %q", plan.BaseHeadSHA, baseSHA)
	}
	foundAlphaConflict := false
	for _, edge := range plan.ConflictMatrix {
		if edge.TargetA == sibDisjointSHA || edge.TargetB == sibDisjointSHA {
			t.Fatalf("disjoint sibling editing beta must not conflict: %+v", edge)
		}
		if (edge.TargetA == headSHA && edge.TargetB == sibConflictSHA) ||
			(edge.TargetA == sibConflictSHA && edge.TargetB == headSHA) {
			for _, sym := range edge.DirectSymbols {
				if strings.Contains(sym.QualifiedName, "alpha") {
					foundAlphaConflict = true
				}
			}
		}
	}
	if !foundAlphaConflict {
		t.Fatalf("expected direct symbol conflict on alpha between head and sibling, got matrix=%+v", plan.ConflictMatrix)
	}

	// 2. Directly inspect checkout state around runMergeQueuePlanStage to prove:
	//    - Stage 3's checkout.repoDir stays at req.HeadSHA and keeps its head-indexed DevMap store.
	//    - Stage 4 creates an isolated base-worktree at req.BaseSHA with its own .devmap store.
	//    - checkout.cleanup() deletes both repoDir and base-worktree.
	checkout, err := runner.prepareCheckout(ctx, req)
	if err != nil {
		t.Fatalf("prepareCheckout: %v", err)
	}
	workDir := checkout.workDir
	baseWorktreeDir := filepath.Join(workDir, "base-worktree")

	headClient := devmap.New(devmapBin, checkout.repoDir)
	headClient.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")
	if _, err := headClient.Build(ctx, defaultBaseIndexBuildTimeout); err != nil {
		checkout.cleanup()
		t.Fatalf("Stage 3 head devmap build failed: %v", err)
	}
	headStatusBefore, err := headClient.Status(ctx)
	if err != nil {
		checkout.cleanup()
		t.Fatalf("head devmap status before Stage 4: %v", err)
	}
	headStatBefore, err := os.Stat(headStatusBefore.DBPath)
	if err != nil {
		checkout.cleanup()
		t.Fatalf("stat head devmap store %q before Stage 4: %v", headStatusBefore.DBPath, err)
	}

	stage4Plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req)
	if stage4Plan == nil || stage4Plan.Status != "conflicts" || !stage4Plan.Verified {
		checkout.cleanup()
		t.Fatalf("expected verified Stage 4 plan, got %+v", stage4Plan)
	}

	// Confirm checkout.repoDir is still at req.HeadSHA and its store was not modified.
	repoHeadAfter := runGit(t, checkout.repoDir, "rev-parse", "HEAD")
	if repoHeadAfter != headSHA {
		checkout.cleanup()
		t.Fatalf("checkout.repoDir HEAD changed to %q, want %q", repoHeadAfter, headSHA)
	}
	headStatusAfter, err := headClient.Status(ctx)
	if err != nil {
		checkout.cleanup()
		t.Fatalf("head devmap status after Stage 4: %v", err)
	}
	if headStatusAfter.DBPath != headStatusBefore.DBPath || headStatusAfter.GenerationID != headStatusBefore.GenerationID {
		checkout.cleanup()
		t.Fatalf("Stage 4 altered Stage 3 head DevMap status (before=%+v after=%+v)", headStatusBefore, headStatusAfter)
	}
	headStatAfter, err := os.Stat(headStatusBefore.DBPath)
	if err != nil {
		checkout.cleanup()
		t.Fatalf("stat head devmap store after Stage 4: %v", err)
	}
	if !headStatAfter.ModTime().Equal(headStatBefore.ModTime()) || headStatAfter.Size() != headStatBefore.Size() {
		checkout.cleanup()
		t.Fatalf("Stage 4 modified Stage 3 head DevMap store (before=%v/%d after=%v/%d)",
			headStatBefore.ModTime(), headStatBefore.Size(), headStatAfter.ModTime(), headStatAfter.Size())
	}

	// Confirm isolated base-worktree was created at req.BaseSHA with its own per-worktree store.
	baseWorktreeHead := runGit(t, baseWorktreeDir, "rev-parse", "HEAD")
	if baseWorktreeHead != baseSHA {
		checkout.cleanup()
		t.Fatalf("base-worktree HEAD = %q, want %q", baseWorktreeHead, baseSHA)
	}
	baseClient := devmap.New(devmapBin, baseWorktreeDir)
	baseClient.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")
	baseStatus, err := baseClient.Status(ctx)
	if err != nil {
		checkout.cleanup()
		t.Fatalf("base-worktree devmap status: %v", err)
	}
	if baseStatus.DBPath == "" || baseStatus.DBPath == headStatusBefore.DBPath {
		checkout.cleanup()
		t.Fatalf("expected isolated per-worktree base store, got base=%q head=%q", baseStatus.DBPath, headStatusBefore.DBPath)
	}
	if baseStatus.GenerationID <= 0 {
		checkout.cleanup()
		t.Fatalf("expected committed base-worktree generation, got %+v", baseStatus)
	}

	// Confirm cleanup deletes the entire workDir including base-worktree.
	checkout.cleanup()
	if _, err := os.Stat(baseWorktreeDir); !os.IsNotExist(err) {
		t.Fatalf("expected base-worktree %q to be deleted by cleanup, stat err=%v", baseWorktreeDir, err)
	}
	if _, err := os.Stat(workDir); !os.IsNotExist(err) {
		t.Fatalf("expected workDir %q to be deleted by cleanup, stat err=%v", workDir, err)
	}
}

func TestCLIRunnerStage4DegradesCleanlyOnWorktreeOrBuildFailure(t *testing.T) {
	t.Run("base_worktree_creation_failure", func(t *testing.T) {
		fx, baseSHA, headSHA, sibConflictSHA, _ := setupShiftedOffsetMergeQueueFixture(t)
		runner := &CLIRunner{
			DevCouncilBin: writeFakeDevCouncil(t),
			DevMapBin:     "/nonexistent/devmap",
			Timeout:       time.Minute,
		}
		ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
		defer cancel()

		req := RunRequest{
			Owner:      "acme",
			Repo:       "demo",
			CloneURL:   fx.cloneURL,
			BaseRef:    "main",
			BaseSHA:    baseSHA,
			HeadSHA:    headSHA,
			PullNumber: 20,
			EventType:  "pull_request",
			Siblings:   []SiblingPR{{Number: 21, BaseSHA: baseSHA, HeadSHA: sibConflictSHA}},
		}
		checkout, err := runner.prepareCheckout(ctx, req)
		if err != nil {
			t.Fatalf("prepareCheckout: %v", err)
		}
		defer checkout.cleanup()

		// Pass a valid-format 40-hex SHA that does not exist in the repo so `git worktree add` fails.
		badReq := req
		badReq.BaseSHA = strings.Repeat("0", 40)
		plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, badReq)
		if plan == nil {
			t.Fatalf("expected degraded MergeQueuePlanReport, got nil")
		}
		if plan.Status != "degraded" || plan.Verified {
			t.Fatalf("expected status=degraded verified=false, got status=%q verified=%v", plan.Status, plan.Verified)
		}
		if plan.HasConflicts != nil {
			t.Fatalf("expected has_conflicts=nil on degraded plan, got %v", *plan.HasConflicts)
		}
		if strings.TrimSpace(plan.DegradedReason) == "" {
			t.Fatalf("expected non-empty degraded_reason")
		}
	})

	t.Run("devmap_build_failure_does_not_fail_RunSuite", func(t *testing.T) {
		fx, baseSHA, headSHA, sibConflictSHA, _ := setupShiftedOffsetMergeQueueFixture(t)

		// Fake devmap binary: passes capability probe (`manifest --help`), fails `build`.
		binDir := t.TempDir()
		failingDevMap := filepath.Join(binDir, "devmap")
		script := fmt.Sprintf(`#!/bin/sh
if [ "$1" = "manifest" ] && [ "${2:-}" = "--help" ]; then
  echo "Usage: devmap manifest --graph-output <PATH>"
  exit 0
fi
echo "simulated devmap build failure" >&2
exit 1
`)
		if err := os.WriteFile(failingDevMap, []byte(script), 0o755); err != nil {
			t.Fatalf("write failing devmap: %v", err)
		}

		runner := &CLIRunner{
			DevCouncilBin: writeFakeDevCouncil(t),
			DevMapBin:     failingDevMap,
			BuildIndex:    false,
			Timeout:       time.Minute,
		}
		ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
		defer cancel()

		res, err := runner.RunSuite(ctx, RunRequest{
			Owner:      "acme",
			Repo:       "demo",
			CloneURL:   fx.cloneURL,
			BaseRef:    "main",
			BaseSHA:    baseSHA,
			HeadSHA:    headSHA,
			PullNumber: 30,
			EventType:  "pull_request",
			Siblings:   []SiblingPR{{Number: 31, BaseSHA: baseSHA, HeadSHA: sibConflictSHA}},
		})
		if err != nil {
			t.Fatalf("RunSuite must not fail when Stage 4 devmap build fails: %v", err)
		}
		if res.PRGateErr != nil {
			t.Fatalf("Stage 3 PRGateErr must remain nil, got %v", res.PRGateErr)
		}
		if res.PRGate.Outcome != "success" {
			t.Fatalf("Stage 3 PRGate.Outcome = %q, want success", res.PRGate.Outcome)
		}
		plan := res.Dedup.MergeQueuePlan
		if plan == nil {
			t.Fatalf("expected degraded MergeQueuePlanReport, got nil")
		}
		if plan.Status != "degraded" || plan.Verified {
			t.Fatalf("expected status=degraded verified=false, got status=%q verified=%v reason=%q", plan.Status, plan.Verified, plan.DegradedReason)
		}
		if plan.HasConflicts != nil {
			t.Fatalf("expected has_conflicts=nil on degraded plan, got %v", *plan.HasConflicts)
		}
		if !strings.Contains(plan.DegradedReason, "index build failed") {
			t.Fatalf("expected degraded_reason to mention index build failure, got %q", plan.DegradedReason)
		}
	})
}

func TestCLIRunnerStage4NativeGitMergeTreeCatchesUnindexedSiblingConflicts(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	fx := newGitHTTPFixture(t, "")
	fx.commitFile("src/lib.rs", "pub fn alpha() -> i32 { 1 }\n", "init src")
	baseSHA := fx.commitFile("README.md", "# Demo\nversion: 0.1.0\n", "init readme")

	// Primary PR edits src/lib.rs only (clean against both siblings).
	runGit(t, fx.workDir, "checkout", "-b", "pr-primary", baseSHA)
	headSHA := fx.commitFile("src/lib.rs", "pub fn alpha() -> i32 { 2 }\n", "primary edits lib")

	// Sibling 1 edits README.md (unindexed).
	runGit(t, fx.workDir, "checkout", "-b", "sib-doc-1", baseSHA)
	sib1SHA := fx.commitFile("README.md", "# Demo\nversion: 0.2.0\n", "sib 1 edits readme")

	// Sibling 2 edits the same line of README.md -> sibling-vs-sibling textual conflict!
	runGit(t, fx.workDir, "checkout", "-b", "sib-doc-2", baseSHA)
	sib2SHA := fx.commitFile("README.md", "# Demo\nversion: 0.3.0\n", "sib 2 edits readme")
	fx.pushAll()

	runner := &CLIRunner{
		DevCouncilBin: writeStage3IndexingFakeDevCouncil(t),
		DevMapBin:     devmapBin,
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	res, err := runner.RunSuite(ctx, RunRequest{
		Owner:      "acme",
		Repo:       "demo",
		CloneURL:   fx.cloneURL,
		BaseRef:    "main",
		BaseSHA:    baseSHA,
		HeadSHA:    headSHA,
		PullNumber: 40,
		EventType:  "pull_request",
		Siblings: []SiblingPR{
			{Number: 41, BaseSHA: baseSHA, HeadSHA: sib1SHA},
			{Number: 42, BaseSHA: baseSHA, HeadSHA: sib2SHA},
		},
	})
	if err != nil {
		t.Fatalf("RunSuite: %v", err)
	}
	plan := res.Dedup.MergeQueuePlan
	if plan == nil {
		t.Fatalf("expected non-nil Stage 4 MergeQueuePlan")
	}
	if plan.Status != "conflicts" || !plan.Verified {
		t.Fatalf("expected verified conflicts plan, got status=%q verified=%v reason=%q", plan.Status, plan.Verified, plan.DegradedReason)
	}
	if len(plan.CompatibleBatches) != 2 {
		t.Fatalf("expected conflicting siblings in 2 separate batches, got %+v", plan.CompatibleBatches)
	}
	var foundEdge bool
	for _, edge := range plan.ConflictMatrix {
		if (edge.TargetA == sib1SHA && edge.TargetB == sib2SHA) || (edge.TargetA == sib2SHA && edge.TargetB == sib1SHA) {
			foundEdge = true
			if !edge.GitMergeTreeConflict || edge.Relation != "git_merge_tree" {
				t.Fatalf("expected git_merge_tree edge, got %+v", edge)
			}
			if len(edge.MergeTreePaths) != 1 || edge.MergeTreePaths[0] != "README.md" {
				t.Fatalf("expected MergeTreePaths=[README.md], got %+v", edge.MergeTreePaths)
			}
		}
	}
	if !foundEdge {
		t.Fatalf("expected sibling-vs-sibling merge-tree edge in ConflictMatrix: %+v", plan.ConflictMatrix)
	}

	// Verify Markdown check summary displays conflicted paths.
	var md strings.Builder
	renderMergeQueuePlanMarkdown(&md, plan, res.Dedup.MergeQueueLabels)
	if !strings.Contains(md.String(), "`README.md`") || !strings.Contains(md.String(), "`git_merge_tree`") {
		t.Fatalf("expected Markdown summary to display README.md and git_merge_tree:\n%s", md.String())
	}
}
