package prgateapp

import (
	"context"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func setupShiftedOffsetMergeQueueFixture(t *testing.T) (fx *gitHTTPFixture, baseSHA, headSHA, sibConflictSHA, sibDisjointSHA string) {
	t.Helper()
	fx = newGitHTTPFixture(t, "")
	baseSrc := `pub fn alpha() -> i32 {
    let a = 1;
    let b = 2;
    let c = 3;
    let d = 4;
    let e = 5;
    let x = 6;
    a + b + c + d + e + x
}

pub fn beta() -> i32 {
    let y = 2;
    y + 2
}
`
	baseSHA = fx.commitFile("src/shared.rs", baseSrc, "base commit")

	// PR head expands the top of alpha()'s body (shifting beta()'s byte offsets
	// relative to base) while leaving the bottom of alpha() untouched so 3-way
	// git merge-tree merges cleanly and Stage 4 detects the semantic conflict.
	runGit(t, fx.workDir, "checkout", "-b", "pr-head", baseSHA)
	headSrc := strings.Replace(
		baseSrc,
		"    let a = 1;",
		"    let pad_a = 100;\n    let pad_b = 200;\n    let pad_c = pad_a + pad_b;\n    let a = 10 + pad_c;",
		1,
	)
	headSHA = fx.commitFile("src/shared.rs", headSrc, "pr head shifts offsets and edits alpha")

	// Sibling PR 1 edits the bottom of alpha() from base -> clean 3-way textual
	// merge with PR head, direct symbol conflict on alpha() in Stage 4.
	runGit(t, fx.workDir, "checkout", "-b", "sib-conflict", baseSHA)
	sibConflictSrc := strings.Replace(baseSrc, "let x = 6;", "let x = 99;", 1)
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
		DevMapBin:   devmapBin,
		DCVerifyBin: writeFakeDCVerify(t, ""),
		BuildIndex:  true,
		Timeout:     2 * time.Minute,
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

	stage4Plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req, DedupReport{})
	if stage4Plan == nil || stage4Plan.Status != "conflicts" || !stage4Plan.Verified {
		checkout.cleanup()
		t.Fatalf("expected verified Stage 4 plan, got %+v", stage4Plan)
	}

	baseWorktrees, err := filepath.Glob(filepath.Join(workDir, "base-worktree-*"))
	if err != nil || len(baseWorktrees) != 1 {
		checkout.cleanup()
		t.Fatalf("expected 1 base-worktree-* dir under %q, got %v (err=%v)", workDir, baseWorktrees, err)
	}
	baseWorktreeDir := baseWorktrees[0]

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
			DevMapBin: "/nonexistent/devmap",
			Timeout:   time.Minute,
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
		plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, badReq, DedupReport{})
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

		// Fake devmap binary: passes capability probe (`manifest --help`),
		// succeeds on `prgate-bundle` (Stage 3 with BuildIndex=false), and
		// fails `build` (Stage 4 base-worktree index build).
		binDir := t.TempDir()
		failingDevMap := filepath.Join(binDir, "devmap")
		script := fmt.Sprintf(`#!/bin/sh
subcmd=""
is_help=0
since="base"
head="head"
changed=""
for arg in "$@"; do
  case "$arg" in
    --help) is_help=1 ;;
    --since=*) since="${arg#--since=}" ;;
    --head=*) head="${arg#--head=}" ;;
    --changed-file=*)
      f="${arg#--changed-file=}"
      if [ -n "$changed" ]; then changed="$changed,"; fi
      changed="$changed{\"path\":\"$f\",\"status\":{\"kind\":\"modified\"}}"
      ;;
    manifest|build|prgate-bundle) subcmd="$arg" ;;
  esac
done
if [ "$subcmd" = "manifest" ] && [ "$is_help" = "1" ]; then
  echo "Usage: devmap manifest --graph-output <PATH>"
  exit 0
fi
if [ "$subcmd" = "prgate-bundle" ]; then
  cat <<EOF
{"schema":"dc.prgate_bundle/v1","generation_id":1,"indexed_head":"$head","blast":{"change":"$since..$head","complete":true,"changed_files":[$changed],"seeds":[],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]},"blast_error":null,"diff_check":{"change":"$since..$head","base_sha":"$since","head_sha":"$head","complete":true,"findings":[],"degraded":[]},"diff_check_error":null,"breaking_check":{"schema":"dc.breaking_check/v1","base_sha":"$since","head_sha":"$head","verdict":"pass","findings":[],"degraded":[],"cache_stats":{"extractor_mode":"ast"}},"breaking_check_error":null,"diagnostics":{"schema_version":1,"generation_id":1,"resolution":{},"dead":{"total":0,"items":[]},"unwired":{"total":0,"items":[]},"clones":{"groups":{"total":0,"items":[]}},"graph_intel":{"cycles":0,"hotspots_computed":true}},"diagnostics_error":null,"previews":[],"previews_error":null,"shape_check":null,"shape_check_error":null,"access_provenance":null,"access_provenance_error":null}
EOF
  exit 0
fi
echo "simulated devmap build failure" >&2
exit 1
`)
		if err := os.WriteFile(failingDevMap, []byte(script), 0o755); err != nil {
			t.Fatalf("write failing devmap: %v", err)
		}

		runner := &CLIRunner{
			DCVerifyBin: writeFakeDCVerify(t, ""),
			DevMapBin:   failingDevMap,
			BuildIndex:  false,
			Timeout:     time.Minute,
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
		DevMapBin:   devmapBin,
		DCVerifyBin: writeFakeDCVerify(t, ""),
		BuildIndex:  true,
		Timeout:     2 * time.Minute,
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

func TestCLIRunnerStage4ReceivesStage1MergeTreeConflictsAndSplitsBatches(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	fx := newGitHTTPFixture(t, "")

	fx.commitFile("src/alpha.rs", "pub fn alpha() -> i32 { 1 }\n", "base alpha.rs")
	fx.commitFile("src/beta.rs", "pub fn beta() -> i32 { 2 }\n", "base beta.rs")
	baseSHA := fx.commitFile("NOTES.txt", "line 1\nline 2\n", "base NOTES.txt")

	// Target PR edits alpha() and NOTES.txt line 1.
	runGit(t, fx.workDir, "checkout", "-b", "pr-head", baseSHA)
	fx.commitFile("src/alpha.rs", "pub fn alpha() -> i32 { 10 }\n", "head edits alpha")
	headSHA := fx.commitFile("NOTES.txt", "line 1 from head\nline 2\n", "head edits NOTES.txt")

	// Sibling PR edits beta() (disjoint CSR symbol!) and NOTES.txt line 1 (textual git merge-tree conflict!).
	runGit(t, fx.workDir, "checkout", "-b", "sib-textual", baseSHA)
	fx.commitFile("src/beta.rs", "pub fn beta() -> i32 { 20 }\n", "sib edits beta")
	sibSHA := fx.commitFile("NOTES.txt", "line 1 from sibling\nline 2\n", "sib edits NOTES.txt")

	fx.pushAll()

	runner := &CLIRunner{
		DevMapBin:  devmapBin,
		BuildIndex: true,
		Timeout:    2 * time.Minute,
	}

	req := RunRequest{
		Owner:      "acme",
		Repo:       "demo",
		CloneURL:   fx.cloneURL,
		BaseRef:    "main",
		BaseSHA:    baseSHA,
		HeadSHA:    headSHA,
		PullNumber: 50,
		EventType:  "pull_request",
		Siblings: []SiblingPR{
			{Number: 51, BaseSHA: baseSHA, HeadSHA: sibSHA},
		},
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	// Prepare checkout and run Stage 1 dedup directly to capture the 3-way
	// merge-tree conflict, then verify Stage 4 plumbs ExternalConflicts and
	// splits batches (RunSuite itself short-circuits on Stage 1 blocking conflicts).
	checkout, err := runner.prepareCheckout(ctx, req)
	if err != nil {
		t.Fatalf("prepareCheckout failed: %v", err)
	}
	defer checkout.cleanup()

	dedupReport := runLocalDedupWithDevMap(
		ctx,
		checkout.repoDir,
		checkout.noAuthGitEnv,
		runner.DevMapBin,
		req.BaseSHA,
		req.HeadSHA,
		req.BaseRef,
		checkout.fetchedSiblings,
		len(req.Siblings),
		checkout.dedupDegraded,
	)
	if len(dedupReport.Overlaps) != 1 || !dedupReport.Overlaps[0].HasConflict {
		t.Fatalf("expected Stage 1 textual conflict overlap, got %+v", dedupReport.Overlaps)
	}

	plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req, dedupReport)
	if plan == nil {
		t.Fatalf("expected Stage 4 MergeQueuePlan to be populated")
	}
	if plan.Status != "conflicts" || !plan.Verified {
		t.Fatalf("expected verified conflicts plan, got status=%q verified=%v reason=%q", plan.Status, plan.Verified, plan.DegradedReason)
	}
	if len(plan.CompatibleBatches) != 2 {
		t.Fatalf("expected conflicting PRs in 2 separate compatible batches, got %+v", plan.CompatibleBatches)
	}
	foundMergeTreeEdge := false
	for _, edge := range plan.ConflictMatrix {
		if edge.GitMergeTreeConflict {
			foundMergeTreeEdge = true
			if len(edge.MergeTreePaths) != 1 || edge.MergeTreePaths[0] != "NOTES.txt" {
				t.Fatalf("expected merge_tree_paths=[NOTES.txt], got %v", edge.MergeTreePaths)
			}
		}
	}
	if !foundMergeTreeEdge {
		t.Fatalf("expected git_merge_tree_conflict=true edge in conflict_matrix, got %+v", plan.ConflictMatrix)
	}
}

// What a sibling does to this pull request must not depend on whether the
// sibling still merges into the base. The planner used not to look at the base,
// so each case states the outcome its pair checks alone gave.
// The plan is made on the base commit, and pull requests that started before it
// name files and functions as they were called then.
func TestMergeQueueStageFollowsWhatTheBaseChanged(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	lib := func(name string, first, last int) string {
		return fmt.Sprintf("pub fn %s() -> i32 {\n    let a = %d;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 5;\n    let f = %d;\n    a + b + c + d + e + f\n}\n", name, first, last)
	}
	const other = "pub fn other() -> i32 { 7 }\n"
	for _, tc := range []struct {
		name           string
		base           map[string]string // files of the base's last commit; "" deletes
		head, sibling  map[string]string
		siblingInBase  bool
		blocks         bool
		relation       string
		siblingOffBase bool // the sibling conflicts with the base
	}{
		{name: "it moved the file", base: map[string]string{"src/lib.rs": "", "src/moved.rs": lib("alpha", 1, 6)},
			head: map[string]string{"src/lib.rs": lib("alpha", 10, 6)}, sibling: map[string]string{"src/lib.rs": lib("alpha", 1, 60)}, blocks: true, relation: "same_csr_node"},
		{name: "it moved the file to a folder", base: map[string]string{"src/lib.rs": "", "src/pkg/lib.rs": lib("alpha", 1, 6)},
			head: map[string]string{"src/lib.rs": lib("alpha", 10, 6)}, sibling: map[string]string{"src/lib.rs": lib("alpha", 1, 60)}, blocks: true, relation: "same_csr_node"},
		{name: "it renamed the function", base: map[string]string{"src/lib.rs": lib("omega", 1, 6)},
			head: map[string]string{"src/lib.rs": strings.Replace(lib("alpha", 1, 6), "d = 4", "d = 40", 1)}, sibling: map[string]string{"src/lib.rs": lib("alpha", 1, 60)}, blocks: true, relation: "same_csr_node"},
		{name: "it shifted the lines", base: map[string]string{"src/lib.rs": "pub fn early() -> i32 {\n    let x = 1;\n    x\n}\n\n" + lib("alpha", 1, 6)},
			head: map[string]string{"src/lib.rs": lib("alpha", 10, 6)}, sibling: map[string]string{"src/lib.rs": lib("alpha", 1, 60)}, blocks: true, relation: "same_csr_node"},
		{name: "both add one path", base: map[string]string{"src/lib.rs": "", "src/moved.rs": lib("alpha", 1, 6)},
			head: map[string]string{"src/new.rs": other}, sibling: map[string]string{"src/new.rs": lib("beta", 1, 6)}, blocks: true, relation: "path_add_add_collision"},
		{name: "it has the sibling already", base: map[string]string{"src/lib.rs": lib("alpha", 1, 60)}, siblingInBase: true,
			head: map[string]string{"src/lib.rs": lib("alpha", 10, 6)}},
		{name: "it deleted a file the sibling edits", base: map[string]string{"src/lib.rs": ""}, siblingOffBase: true,
			head: map[string]string{"src/new.rs": other}, sibling: map[string]string{"src/lib.rs": lib("alpha", 1, 60)}},
		{name: "the two edit different files", base: map[string]string{"src/lib.rs": "", "src/moved.rs": lib("alpha", 1, 6)},
			head: map[string]string{"src/lib.rs": lib("alpha", 10, 6)}, sibling: map[string]string{"src/new.rs": other}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			fx := newGitHTTPFixture(t, "")
			commit := func(files map[string]string) string {
				t.Helper()
				sha := ""
				for _, name := range slices.Sorted(maps.Keys(files)) {
					if files[name] == "" {
						runGit(t, fx.workDir, "rm", "-q", "--cached", name)
						if err := os.Remove(filepath.Join(fx.workDir, name)); err != nil {
							t.Fatal(err)
						}
						continue
					}
					sha = fx.commitFile(name, files[name], name)
				}
				if sha == "" {
					runGit(t, fx.workDir, "commit", "-q", "-m", "delete")
					sha = strings.TrimSpace(runGit(t, fx.workDir, "rev-parse", "HEAD"))
				}
				return sha
			}
			fork := commit(map[string]string{"src/lib.rs": lib("alpha", 1, 6), "src/main.rs": "fn main() {}\n"})
			baseSHA := commit(tc.base)
			runGit(t, fx.workDir, "checkout", "-q", "-b", "pr", fork)
			headSHA := commit(tc.head)
			sibSHA := baseSHA
			if !tc.siblingInBase {
				runGit(t, fx.workDir, "checkout", "-q", "-b", "sibling", fork)
				sibSHA = commit(tc.sibling)
			}
			fx.pushAll()

			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
			defer cancel()
			runner := &CLIRunner{DevMapBin: devmapBin, BuildIndex: true, Timeout: 2 * time.Minute}
			req := RunRequest{Owner: "acme", Repo: "demo", CloneURL: fx.cloneURL, BaseRef: "main", BaseSHA: baseSHA, HeadSHA: headSHA, PullNumber: 60, EventType: "pull_request",
				Siblings: []SiblingPR{{Number: 61, BaseSHA: baseSHA, HeadSHA: sibSHA}}}
			checkout, err := runner.prepareCheckout(ctx, req)
			if err != nil {
				t.Fatal(err)
			}
			defer checkout.cleanup()
			plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req, DedupReport{})
			if plan == nil || !plan.Verified {
				t.Fatalf("plan = %+v, want it verified", plan)
			}
			report := DedupReport{BaseSHA: baseSHA, HeadSHA: headSHA, MergeQueuePlan: plan}
			if got := report.HasBlockingCollision(); got != tc.blocks {
				t.Errorf("HasBlockingCollision() = %t, want %t (%+v)", got, tc.blocks, plan)
			}
			if got := len(plan.ConflictMatrix) == 1 && plan.ConflictMatrix[0].Relation == tc.relation; got != (tc.relation != "") {
				t.Errorf("conflict matrix = %+v, want relation %q", plan.ConflictMatrix, tc.relation)
			}
			if tc.siblingOffBase != (len(plan.BaseConflicts) == 1 && plan.BaseConflicts[0].Target == sibSHA) {
				t.Errorf("base conflicts = %+v, want the sibling there: %t", plan.BaseConflicts, tc.siblingOffBase)
			}
		})
	}
}

func TestStaleSiblingBlocksOnlyThroughTheChecksItAlwaysHad(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	fx := newGitHTTPFixture(t, "")
	lib := func(first, last string) string {
		return "pub fn alpha() -> i32 {\n    let a = " + first + ";\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 5;\n    let f = " + last + ";\n    a + b + c + d + e + f\n}\n"
	}
	fx.commitFile("src/lib.rs", lib("1", "6"), "lib")
	oldSHA := fx.commitFile("README.md", "status = ready\n", "readme")
	baseSHA := fx.commitFile("README.md", "status = main\n", "main advances")

	commitOn := func(branch, from string, files map[string]string) string {
		t.Helper()
		runGit(t, fx.workDir, "checkout", "-b", branch, from)
		sha := from
		for _, name := range slices.Sorted(maps.Keys(files)) {
			sha = fx.commitFile(name, files[name], branch+" "+name)
		}
		return sha
	}
	stale := commitOn("stale", oldSHA, map[string]string{"README.md": "status = stale\n"})
	staleAlpha := commitOn("stale-alpha", oldSHA, map[string]string{"README.md": "status = stale\n", "src/lib.rs": lib("1", "60")})
	otherAlpha := commitOn("other-alpha", oldSHA, map[string]string{"src/lib.rs": lib("10", "6")})
	headBehind := commitOn("head-behind", oldSHA, map[string]string{"HEAD.md": "head\n"})
	headCurrent := commitOn("head-current", baseSHA, map[string]string{"HEAD.md": "head\n"})
	headAlpha := commitOn("head-alpha", oldSHA, map[string]string{"src/lib.rs": lib("11", "6")})
	fx.pushAll()
	const missing = "dddddddddddddddddddddddddddddddddddddddd"

	for _, tc := range []struct {
		name     string
		head     string
		siblings []string
		blocks   bool
		pair     [2]string // the edge that blocks, if one does
		reason   string    // what an unverified plan says
	}{
		{name: "it conflicts with the base only", head: headBehind, siblings: []string{stale}},
		{name: "it edits the same function", head: headAlpha, siblings: []string{staleAlpha}, blocks: true, pair: [2]string{headAlpha, staleAlpha}},
		{name: "it conflicts with a head that holds the base", head: headCurrent, siblings: []string{stale}, blocks: true, pair: [2]string{headCurrent, stale}},
		{name: "it conflicts with another sibling", head: headBehind, siblings: []string{staleAlpha, otherAlpha}, blocks: true, pair: [2]string{staleAlpha, otherAlpha}},
		{name: "a sibling could not be read", head: headBehind, siblings: []string{stale, missing}, blocks: true, reason: missing},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
			defer cancel()
			runner := &CLIRunner{DevMapBin: devmapBin, BuildIndex: true, Timeout: 2 * time.Minute}
			req := RunRequest{Owner: "acme", Repo: "demo", CloneURL: fx.cloneURL, BaseRef: "main", BaseSHA: baseSHA, HeadSHA: tc.head, PullNumber: 60, EventType: "pull_request"}
			for i, sha := range tc.siblings {
				if sha != missing {
					req.Siblings = append(req.Siblings, SiblingPR{Number: 61 + i, BaseSHA: baseSHA, HeadSHA: sha})
				}
			}
			checkout, err := runner.prepareCheckout(ctx, req)
			if err != nil {
				t.Fatal(err)
			}
			defer checkout.cleanup()
			if slices.Contains(tc.siblings, missing) {
				checkout.fetchedSiblings = append(checkout.fetchedSiblings, SiblingPR{Number: 69, BaseSHA: baseSHA, HeadSHA: missing})
			}
			plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req, DedupReport{})
			if plan == nil {
				t.Fatal("no merge-queue plan")
			}
			if plan.Verified == (tc.reason != "") || !strings.Contains(plan.DegradedReason, tc.reason) {
				t.Fatalf("verified=%t reason=%q, want a reason naming %q", plan.Verified, plan.DegradedReason, tc.reason)
			}

			report := DedupReport{BaseSHA: baseSHA, HeadSHA: tc.head, MergeQueuePlan: plan}
			if got := report.HasBlockingCollision(); got != tc.blocks {
				t.Errorf("HasBlockingCollision() = %t, want %t (status %s, matrix %+v)", got, tc.blocks, plan.Status, plan.ConflictMatrix)
			}
			srv := NewServer(ServerConfig{WebhookSecret: testSecret})
			defer srv.Shutdown(context.Background())
			if cr := srv.buildDedupCheckRun(ctx, tc.head, report); (cr.Conclusion == "failure") != tc.blocks {
				t.Errorf("conclusion = %q, want blocking %t (%s)", cr.Conclusion, tc.blocks, cr.Output.Title)
			}
			if tc.pair != [2]string{} && !slices.ContainsFunc(plan.ConflictMatrix, func(e devmap.MergeQueueConflictEdge) bool {
				return [2]string{e.TargetA, e.TargetB} == tc.pair || [2]string{e.TargetB, e.TargetA} == tc.pair
			}) {
				t.Errorf("the plan does not report the conflict between %v: %+v", tc.pair, plan.ConflictMatrix)
			}
		})
	}
}
