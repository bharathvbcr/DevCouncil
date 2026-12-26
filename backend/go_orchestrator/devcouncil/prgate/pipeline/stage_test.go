package pipeline

import (
	"path/filepath"
	"reflect"
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func TestRunReportsStagesWithoutAffectingTheResult(t *testing.T) {
	root, baseSHA, headSHA := setupTestGitRepo(t)
	t.Setenv("DEVMAP_BIN", "")
	calls := filepath.Join(t.TempDir(), "calls")
	opts := Options{
		Root: root, BaseSHA: baseSHA, HeadSHA: headSHA, Mode: "enforce", BuildIndex: true,
		DevMapBin:   writeFakeDevMapScript(t, calls, false),
		DCVerifyBin: writeFakeDCVerifyScript(t, calls, ""),
	}
	want := Run(t.Context(), opts)
	if want.Report.Outcome != prgate.OutcomeSuccess {
		t.Fatalf("outcome = %q, want a passing fixture", want.Report.Outcome)
	}

	var stages []prgate.ProgressStage
	var callsBefore []int
	opts.OnStage = func(s prgate.ProgressStage) {
		stages = append(stages, s)
		callsBefore = append(callsBefore, countLines(t, calls))
		panic("a broken display must not matter")
	}
	base := countLines(t, calls)
	got := Run(t.Context(), opts)
	if !reflect.DeepEqual(got.Report, want.Report) {
		t.Errorf("the hook changed the report:\n got %+v\nwant %+v", got.Report, want.Report)
	}
	if !slices.Equal(stages, []prgate.ProgressStage{prgate.StageRigor, prgate.StageMap, prgate.StageEvaluate}) {
		t.Fatalf("stages = %v", stages)
	}
	// Each stage is announced before its tools run: dcverify, then devmap.
	if callsBefore[0] != base || callsBefore[1] != base+1 || callsBefore[2] <= base+1 {
		t.Errorf("tool calls before each stage = %v, from %d", callsBefore, base)
	}

	stages, callsBefore = nil, nil
	opts.PrecomputedRange = &verify.RangeResult{}
	Run(t.Context(), opts)
	if !slices.Equal(stages, []prgate.ProgressStage{prgate.StageMap, prgate.StageEvaluate}) {
		t.Errorf("stages with a precomputed range = %v", stages)
	}
}
