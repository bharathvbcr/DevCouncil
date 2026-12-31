package prgate

import (
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func minimalCleanEvalInput() EvalInput {
	return EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
	}
}

func TestEvaluateAndRenderMergeQueuePlanConflictsAndPaths(t *testing.T) {
	in := minimalCleanEvalInput()
	hasConflicts := true
	in.MergeQueuePlan = &devmap.MergeQueuePlanReport{
		Status:           "conflicts",
		Verified:         true,
		HasConflicts:     &hasConflicts,
		TargetsRequested: 3,
		TargetsAnalyzed:  3,
		Targets: []devmap.MergeQueueTargetRisk{
			{Target: in.HeadSHA, Rank: 1, RiskScore: 10, RiskTier: "low", BatchIndex: 0},
			{Target: "feat/sib-1", Rank: 2, RiskScore: 35, RiskTier: "medium", ConflictDegree: 1, BatchIndex: 0},
			{Target: "feat/sib-2", Rank: 3, RiskScore: 35, RiskTier: "medium", ConflictDegree: 1, BatchIndex: 1},
		},
		ConflictMatrix: []devmap.MergeQueueConflictEdge{
			{
				TargetA:              "feat/sib-1",
				TargetB:              "feat/sib-2",
				Relation:             "git_merge_tree",
				GitMergeTreeConflict: true,
				MergeTreePaths:       []string{"Cargo.toml", "README.md"},
			},
		},
		CompatibleBatches: []devmap.CompatibleBatch{
			{BatchIndex: 0, Targets: []string{in.HeadSHA, "feat/sib-1"}, MaxRiskScore: 35},
			{BatchIndex: 1, Targets: []string{"feat/sib-2"}, MaxRiskScore: 35},
		},
	}

	rep := Evaluate(in)
	if rep.MergeQueuePlan == nil {
		t.Fatalf("expected MergeQueuePlan in Report")
	}
	if rep.Outcome != OutcomeSuccess {
		t.Fatalf("expected OutcomeSuccess for verified advisory merge-queue plan, got %s (degraded=%+v)", rep.Outcome, rep.Degraded)
	}

	// Verify merge_queue_plan check status reflects conflicts.
	foundCheck := false
	for _, c := range rep.Checks {
		if c.Name == "merge_queue_plan" {
			foundCheck = true
			if c.Status != verify.CheckStatusFailed || c.Reason != "merge_queue_conflicts" {
				t.Fatalf("unexpected merge_queue_plan check: %+v", c)
			}
		}
	}
	if !foundCheck {
		t.Fatalf("expected merge_queue_plan in Checks: %+v", rep.Checks)
	}

	// Verify JSON includes merge_queue_plan with merge_tree_paths.
	rawJSON, err := RenderJSON(rep)
	if err != nil {
		t.Fatalf("RenderJSON: %v", err)
	}
	var decoded Report
	if err := json.Unmarshal(rawJSON, &decoded); err != nil {
		t.Fatalf("unmarshal report: %v", err)
	}
	if decoded.MergeQueuePlan == nil || len(decoded.MergeQueuePlan.CompatibleBatches) != 2 {
		t.Fatalf("expected 2 compatible batches in decoded JSON, got %+v", decoded.MergeQueuePlan)
	}

	// Verify Markdown includes DevMap Merge Queue Plan, conflicted paths, and batches.
	md := RenderMarkdown(rep)
	for _, want := range []string{
		"#### DevMap Merge Queue Plan",
		"Recommended Merge Order",
		"Conflict Matrix",
		"`git_merge_tree`",
		"`Cargo.toml`",
		"`README.md`",
		"Compatible Batches",
		"**Batch 1**",
		"**Batch 2**",
	} {
		if !strings.Contains(md, want) {
			t.Errorf("expected Markdown to contain %q:\n%s", want, md)
		}
	}
}

// A sibling that no longer merges into the base is in no batch. The report must
// say so and why: its batch_index is one past the last batch, and the conflict
// matrix has no row for it.
func TestMergeQueuePlanShowsAStaleSiblingAsExcludedWithItsCause(t *testing.T) {
	in := minimalCleanEvalInput()
	hasConflicts := true
	in.MergeQueuePlan = &devmap.MergeQueuePlanReport{
		Status:       "conflicts",
		Verified:     true,
		HasConflicts: &hasConflicts,
		Targets: []devmap.MergeQueueTargetRisk{
			{Target: in.HeadSHA, Rank: 1, RiskTier: "low"},
			{Target: "feat/stale", Rank: 2, RiskTier: "low", BatchIndex: 1, ConflictsWithBase: true, BaseConflictPaths: []string{"Cargo.toml"}},
		},
		BaseConflicts:     []devmap.MergeQueueBaseConflict{{Target: "feat/stale", Paths: []string{"Cargo.toml"}}},
		CompatibleBatches: []devmap.CompatibleBatch{{BatchIndex: 0, Targets: []string{in.HeadSHA}}},
	}
	md := RenderMarkdown(Evaluate(in))
	for _, want := range []string{
		"| 0 | Batch 1 |",
		"| 0 | excluded: conflicts with base |",
		"**Base Conflicts**",
		"| `feat/stale` | `Cargo.toml` |",
	} {
		if !strings.Contains(md, want) {
			t.Errorf("markdown lacks %q:\n%s", want, md)
		}
	}
	if strings.Contains(strings.ToLower(md), "batch 2") {
		t.Errorf("markdown names a batch that does not exist:\n%s", md)
	}
}

// Only the head's own conflict with the base fails the check. A sibling's is
// shown, and leaves the check as it was before the planner looked at the base.
func TestMergeQueueCheckFailsOnBaseConflictsOfTheHeadOnly(t *testing.T) {
	edge := devmap.MergeQueueConflictEdge{TargetA: testHead, TargetB: "feat/stale", Relation: "same_csr_node", DirectSymbolOverlap: 1}
	for _, tc := range []struct {
		name    string
		stale   []string
		targets []string
		matrix  []devmap.MergeQueueConflictEdge
		want    string
	}{
		{name: "a sibling", stale: []string{"feat/stale"}, targets: []string{testHead, "feat/stale"}, want: verify.CheckStatusPassed},
		{name: "a sibling that also conflicts with the head", stale: []string{"feat/stale"}, targets: []string{testHead, "feat/stale"}, matrix: []devmap.MergeQueueConflictEdge{edge}, want: verify.CheckStatusFailed},
		{name: "the head", stale: []string{testHead}, targets: []string{testHead, "feat/ok"}, want: verify.CheckStatusFailed},
		{name: "the head and a sibling", stale: []string{"feat/stale", testHead}, targets: []string{testHead, "feat/stale"}, want: verify.CheckStatusFailed},
		{name: "a plan that does not hold the head", stale: []string{"feat/stale"}, targets: []string{"feat/stale"}, want: verify.CheckStatusFailed},
		{name: "a verdict with no cause", targets: []string{testHead, "feat/ok"}, want: verify.CheckStatusFailed},
	} {
		t.Run(tc.name, func(t *testing.T) {
			hasConflicts := true
			plan := &devmap.MergeQueuePlanReport{Status: "conflicts", Verified: true, HasConflicts: &hasConflicts, ConflictMatrix: tc.matrix}
			for _, target := range tc.targets {
				plan.Targets = append(plan.Targets, devmap.MergeQueueTargetRisk{Target: target, ConflictsWithBase: slices.Contains(tc.stale, target)})
			}
			for _, target := range tc.stale {
				plan.BaseConflicts = append(plan.BaseConflicts, devmap.MergeQueueBaseConflict{Target: target, Paths: []string{"Cargo.toml"}})
			}
			in := minimalCleanEvalInput()
			in.MergeQueuePlan = plan
			rep := Evaluate(in)
			if c := checkStatus(t, rep, "merge_queue_plan"); c.Status != tc.want {
				t.Errorf("merge_queue_plan = %+v, want %s", c, tc.want)
			}
			if rep.Outcome != OutcomeSuccess {
				t.Errorf("outcome = %s: a verified plan is advisory here", rep.Outcome)
			}
			if md := RenderMarkdown(rep); len(tc.stale) > 0 && !strings.Contains(md, "**Base Conflicts**") {
				t.Errorf("markdown does not show the base conflict:\n%s", md)
			}
		})
	}
}

func TestMergeQueuePlanNamesATargetItCouldNotCheck(t *testing.T) {
	in := minimalCleanEvalInput()
	in.MergeQueuePlan = &devmap.MergeQueuePlanReport{
		Status:            "degraded",
		UnverifiedTargets: []devmap.MergeQueueUnverifiedTarget{{Target: "feat/unread"}},
	}
	rep := Evaluate(in)
	if rep.Outcome != OutcomeError {
		t.Fatalf("outcome = %s, want a fail-closed error", rep.Outcome)
	}
	if md := RenderMarkdown(rep); !strings.Contains(md, "- **Not checked:** `feat/unread`") {
		t.Errorf("markdown does not name the unchecked target:\n%s", md)
	}
}

func TestEvaluateMergeQueuePlanDegradedFailsClosed(t *testing.T) {
	t.Run("degraded report", func(t *testing.T) {
		in := minimalCleanEvalInput()
		in.MergeQueuePlan = &devmap.MergeQueuePlanReport{
			Status:         "degraded",
			Verified:       false,
			DegradedReason: "native git merge-tree timed out within wall-clock budget",
		}
		rep := Evaluate(in)
		if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
			t.Fatalf("expected fail-closed error outcome for degraded merge-queue plan, got outcome=%s exit=%d", rep.Outcome, rep.ExitCode)
		}
		md := RenderMarkdown(rep)
		if !strings.Contains(md, "Failing closed") {
			t.Fatalf("expected fail-closed fallback note in Markdown:\n%s", md)
		}
	})

	t.Run("planner error", func(t *testing.T) {
		in := minimalCleanEvalInput()
		in.MergeQueueErr = errors.New("devmap merge-queue-plan unavailable")
		rep := Evaluate(in)
		if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
			t.Fatalf("expected fail-closed error outcome for merge-queue error, got outcome=%s exit=%d", rep.Outcome, rep.ExitCode)
		}
	})
}
