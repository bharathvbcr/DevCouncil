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

func setupShiftedOffsetMergeQueueFixture(t *testing.T) (fx *gitHTTPFixture, baseSHA, headSHA, sibConflictSHA, sibDisjointSHA string) {
	t.Helper()
	fx = newGitHTTPFixture(t, "")
	baseSrc := `pub fn alpha() -> i32 {
    let a = 1;
    let keep1 = 10;
    let keep2 = 20;
    let keep3 = 30;
    let keep4 = 40;
    let b = 2;
    a + keep1 + keep2 + keep3 + keep4 + b
}

pub fn beta() -> i32 {
    let y = 2;
    y + 2
}
`
	baseSHA = fx.commitFile("src/shared.rs", baseSrc, "base commit")

	// PR head expands the top of alpha()'s body (shifting beta()'s byte offsets
	// relative to base) without touching the bottom of alpha() or beta().
	runGit(t, fx.workDir, "checkout", "-b", "pr-head", baseSHA)
	headSrc := strings.Replace(
		baseSrc,
		"    let a = 1;",
		"    let pad_a = 100;\n    let pad_b = 200;\n    let pad_c = pad_a + pad_b;\n    let a = 10 + pad_c;",
		1,
	)
	headSHA = fx.commitFile("src/shared.rs", headSrc, "pr head shifts offsets and edits alpha")

	// Sibling PR 1 edits the bottom of alpha() from base -> clean 3-way git
	// merge (passes Stage 1) but direct semantic symbol conflict on alpha() in Stage 4.
	runGit(t, fx.workDir, "checkout", "-b", "sib-conflict", baseSHA)
	sibConflictSrc := strings.Replace(baseSrc, "let b = 2;", "let b = 99;", 1)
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
