package prgate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func TestEvaluateBatchedAndUnscannedContract(t *testing.T) {
	baseIn := func(r verify.RangeResult) EvalInput {
		return EvalInput{
			Mode:         "enforce",
			BaseSHA:      testBase,
			HeadSHA:      testHead,
			MergeBaseSHA: testBase,
			Range:        r,
			Blast:        cleanBlast(),
		}
	}

	// 1. All batches complete cleanly with zero unscanned paths -> OutcomeSuccess (ExitPass).
	clean := Evaluate(baseIn(cleanRange()))
	if clean.Outcome != OutcomeSuccess || clean.ExitCode != ExitPass {
		t.Fatalf("expected OutcomeSuccess/ExitPass, got %s/%d (err=%q)", clean.Outcome, clean.ExitCode, clean.ErrorCode)
	}

	// 2. All batches complete with blocking findings and zero unscanned paths -> OutcomeFailure (ExitFail).
	rngFail := cleanRange()
	rngFail.Status = "blocked"
	rngFail.Passed = false
	rngFail.BlockingGapCount = 1
	rngFail.Gaps = []verify.Gap{{
		ID:       "G1",
		Severity: "high",
		GapType:  "stub_detected",
		Blocking: true,
	}}
	failed := Evaluate(baseIn(rngFail))
	if failed.Outcome != OutcomeFailure || failed.ExitCode != ExitFail {
		t.Fatalf("expected OutcomeFailure/ExitFail, got %s/%d", failed.Outcome, failed.ExitCode)
	}

	// 3. Single oversized file in UnscannedPaths (even when other files had blocking findings)
	// -> OutcomeError (ExitError, code 2).
	rngUnscanned := cleanRange()
	rngUnscanned.Status = "blocked"
	rngUnscanned.Passed = false
	rngUnscanned.UnscannedPaths = []string{"bundle/oversized.txt"}
	rngUnscanned.BlockingGapCount = 1
	rngUnscanned.Gaps = []verify.Gap{{
		ID:       "G1",
		Severity: "high",
		GapType:  "stub_detected",
		Blocking: true,
	}}
	rngUnscanned.Degraded = []verify.RangeDegraded{{
		Code: verify.DegradedDiffTooLarge,
		Path: "bundle/oversized.txt",
	}}
	unscanned := Evaluate(baseIn(rngUnscanned))
	if unscanned.Outcome != OutcomeError || unscanned.ExitCode != ExitError {
		t.Fatalf("expected OutcomeError/ExitError (2) when unscanned paths exist, got %s/%d", unscanned.Outcome, unscanned.ExitCode)
	}
}
