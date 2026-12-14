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

	// 3. Single oversized file in UnscannedPaths with zero blocking findings
	// -> OutcomeError (ExitError, code 2).
	rngUnscannedClean := cleanRange()
	rngUnscannedClean.Status = "degraded"
	rngUnscannedClean.Passed = false
	rngUnscannedClean.UnscannedPaths = []string{"bundle/oversized.txt"}
	rngUnscannedClean.Degraded = []verify.RangeDegraded{{
		Code:   verify.DegradedDiffTooLarge,
		Path:   "bundle/oversized.txt",
		Detail: "unscanned_paths=1",
	}}
	unscannedClean := Evaluate(baseIn(rngUnscannedClean))
	if unscannedClean.Outcome != OutcomeError || unscannedClean.ExitCode != ExitError {
		t.Fatalf("expected OutcomeError/ExitError (2) when unscanned paths exist with zero findings, got %s/%d", unscannedClean.Outcome, unscannedClean.ExitCode)
	}

	// 4. Single oversized file in UnscannedPaths plus a confirmed blocking finding
	// in another batch -> OutcomeFailure (ExitFail, code 1) while preserving UnscannedPaths.
	rngUnscannedBlocking := rngUnscannedClean
	rngUnscannedBlocking.Status = "blocked"
	rngUnscannedBlocking.BlockingGapCount = 1
	rngUnscannedBlocking.Gaps = []verify.Gap{{
		ID:       "G1",
		Severity: "high",
		GapType:  "stub_detected",
		Blocking: true,
	}}
	unscannedBlocking := Evaluate(baseIn(rngUnscannedBlocking))
	if unscannedBlocking.Outcome != OutcomeFailure || unscannedBlocking.ExitCode != ExitFail {
		t.Fatalf("expected OutcomeFailure/ExitFail (1) when blocking finding exists alongside unscanned path, got %s/%d", unscannedBlocking.Outcome, unscannedBlocking.ExitCode)
	}
	if len(unscannedBlocking.UnscannedPaths) != 1 || unscannedBlocking.UnscannedPaths[0] != "bundle/oversized.txt" {
		t.Fatalf("expected UnscannedPaths preserved, got %v", unscannedBlocking.UnscannedPaths)
	}
}
