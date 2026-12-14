package main

import (
	"math"
	"testing"
)

func almostEqual(a, b, tol float64) bool {
	return math.Abs(a-b) <= tol
}

func TestScoreArmFailClosedDegradedAccounting(t *testing.T) {
	// 4 PRs:
	// 1. clean + success -> TN
	// 2. clean + error (degraded) -> FP (CleanBlockedDegraded), counted in DegradedPRs and FalseBlockOrDegradedPRs
	// 3. defective (CI-missed) + failure (blocking=2) -> TP, CIMissedCaught
	// 4. defective (CI-missed) + error (degraded) -> FN (NOT credited as TP!), counted in DegradedPRs and FalseBlockOrDegradedPRs
	ms := []Measurement{
		{ID: "c1", Repo: "R1", Language: "go", DefectLabel: "clean", DefectCategory: "none", CIPassStatus: "passed", Arm: "pr_gate", Repeat: 1, Outcome: "success", ExitCode: 0, LatencySeconds: 0.4},
		{ID: "c2", Repo: "R1", Language: "go", DefectLabel: "clean", DefectCategory: "none", CIPassStatus: "passed", Arm: "pr_gate", Repeat: 1, Outcome: "error", ExitCode: 2, DegradedCodes: []string{"blast_impact_incomplete"}, LatencySeconds: 0.8},
		{ID: "d1", Repo: "R2", Language: "rust", DefectLabel: "defective", DefectCategory: "post_merge_bug_fix", CIPassStatus: "passed", Arm: "pr_gate", Repeat: 1, Outcome: "failure", ExitCode: 1, BlockingFindings: 2, LatencySeconds: 1.2},
		{ID: "d2", Repo: "R2", Language: "rust", DefectLabel: "defective", DefectCategory: "post_merge_bug_fix", CIPassStatus: "passed", Arm: "pr_gate", Repeat: 1, Outcome: "error", ExitCode: 2, DegradedCodes: []string{"stub_ast_fallback"}, LatencySeconds: 1.6},
	}

	got := ScoreArm("pr_gate", ms)
	if got.TP != 1 || got.FP != 1 || got.TN != 1 || got.FN != 1 {
		t.Fatalf("confusion matrix = TP:%d FP:%d TN:%d FN:%d, want 1/1/1/1", got.TP, got.FP, got.TN, got.FN)
	}
	if got.CleanBlockedDegraded != 1 || got.CleanBlockedFailure != 0 {
		t.Fatalf("clean blocked = failure:%d degraded:%d, want 0/1", got.CleanBlockedFailure, got.CleanBlockedDegraded)
	}
	if got.DegradedPRs != 2 || got.ErrorOutcomePRs != 2 {
		t.Fatalf("degraded=%d error=%d, want 2/2", got.DegradedPRs, got.ErrorOutcomePRs)
	}
	if !almostEqual(got.FalsePositiveBlockRate, 0.5, 1e-9) {
		t.Errorf("false_positive_block_rate = %v, want 0.5", got.FalsePositiveBlockRate)
	}
	if !almostEqual(got.DegradedRate, 0.5, 1e-9) {
		t.Errorf("degraded_rate = %v, want 0.5", got.DegradedRate)
	}
	if !almostEqual(got.FalseBlockPlusDegradedRate, 0.5, 1e-9) {
		t.Errorf("false_block_plus_degraded_rate = %v, want 0.5", got.FalseBlockPlusDegradedRate)
	}
	if !almostEqual(got.CIMissedRecall, 0.5, 1e-9) {
		t.Errorf("ci_missed_recall = %v, want 0.5 (OutcomeError must never count as a defect catch)", got.CIMissedRecall)
	}
	if !almostEqual(got.Precision, 0.5, 1e-9) || !almostEqual(got.Recall, 0.5, 1e-9) || !almostEqual(got.F1, 0.5, 1e-9) {
		t.Errorf("P/R/F1 = %v/%v/%v, want 0.5/0.5/0.5", got.Precision, got.Recall, got.F1)
	}
}

func TestEvaluateFalsificationAllThreeRules(t *testing.T) {
	// Passing case: false_block+degraded <= 10%, ci_missed_recall >= 30%, F1 >= vanilla LLM
	pass := EvaluateFalsification(ArmMetrics{
		FalsePositiveBlockRate:     0.05,
		DegradedRate:               0.05,
		FalseBlockPlusDegradedRate: 0.08,
		CIMissedRecall:             0.45,
		F1:                         0.55,
	}, 0.50)
	if pass.Status != "passed" {
		t.Fatalf("expected passed, got %s (%+v)", pass.Status, pass.Rules)
	}

	// Rule 1 triggered: false block + degraded > 10%
	r1 := EvaluateFalsification(ArmMetrics{
		FalsePositiveBlockRate:     0.12,
		DegradedRate:               0.05,
		FalseBlockPlusDegradedRate: 0.12,
		CIMissedRecall:             0.45,
		F1:                         0.55,
	}, 0.50)
	if r1.Status != "refuted" || !r1.Rules[0].Refuted || r1.Rules[1].Refuted || r1.Rules[2].Refuted {
		t.Fatalf("expected only rule 1 refuted, got %+v", r1)
	}

	// Rule 2 triggered: CI-missed recall < 30%
	r2 := EvaluateFalsification(ArmMetrics{
		FalsePositiveBlockRate:     0.05,
		DegradedRate:               0.05,
		FalseBlockPlusDegradedRate: 0.05,
		CIMissedRecall:             0.25,
		F1:                         0.55,
	}, 0.50)
	if r2.Status != "refuted" || r2.Rules[0].Refuted || !r2.Rules[1].Refuted || r2.Rules[2].Refuted {
		t.Fatalf("expected only rule 2 refuted, got %+v", r2)
	}

	// Rule 3 triggered: PR Gate F1 < Vanilla LLM median F1
	r3 := EvaluateFalsification(ArmMetrics{
		FalsePositiveBlockRate:     0.05,
		DegradedRate:               0.05,
		FalseBlockPlusDegradedRate: 0.05,
		CIMissedRecall:             0.45,
		F1:                         0.40,
	}, 0.50)
	if r3.Status != "refuted" || r3.Rules[0].Refuted || r3.Rules[1].Refuted || !r3.Rules[2].Refuted {
		t.Fatalf("expected only rule 3 refuted, got %+v", r3)
	}
}

func TestScoreStochasticArmSpreadAndNoiseFloor(t *testing.T) {
	// 3 repeats over 2 PRs (1 clean, 1 defective CI-missed):
	// Repeat 1: TP=1, FP=0 -> F1=1.0
	// Repeat 2: TP=1, FP=1 -> P=0.5, R=1.0, F1=2/3
	// Repeat 3: TP=0, FP=0 -> F1=0.0
	ms := []Measurement{
		{ID: "c1", DefectLabel: "clean", CIPassStatus: "passed", Arm: "vanilla_llm", Repeat: 1, Outcome: "success", ExitCode: 0, CostUSD: 0.01},
		{ID: "d1", DefectLabel: "defective", CIPassStatus: "passed", Arm: "vanilla_llm", Repeat: 1, Outcome: "failure", ExitCode: 1, BlockingFindings: 1, CostUSD: 0.01},

		{ID: "c1", DefectLabel: "clean", CIPassStatus: "passed", Arm: "vanilla_llm", Repeat: 2, Outcome: "failure", ExitCode: 1, BlockingFindings: 1, CostUSD: 0.02},
		{ID: "d1", DefectLabel: "defective", CIPassStatus: "passed", Arm: "vanilla_llm", Repeat: 2, Outcome: "failure", ExitCode: 1, BlockingFindings: 1, CostUSD: 0.02},

		{ID: "c1", DefectLabel: "clean", CIPassStatus: "passed", Arm: "vanilla_llm", Repeat: 3, Outcome: "success", ExitCode: 0, CostUSD: 0.03},
		{ID: "d1", DefectLabel: "defective", CIPassStatus: "passed", Arm: "vanilla_llm", Repeat: 3, Outcome: "success", ExitCode: 0, CostUSD: 0.03},
	}

	headline, ss := ScoreStochasticArm("vanilla_llm", ms)
	if ss.Repeats != 3 || headline.Repeats != 3 {
		t.Fatalf("repeats = %d / %d, want 3", ss.Repeats, headline.Repeats)
	}
	if !almostEqual(ss.F1.Median, 2.0/3.0, 1e-9) {
		t.Errorf("median F1 = %v, want 2/3", ss.F1.Median)
	}
	if !almostEqual(ss.F1.Spread, 1.0, 1e-9) || !almostEqual(ss.F1.NoiseFloor, 0.5, 1e-9) {
		t.Errorf("F1 spread=%v noise_floor=%v, want 1.0 / 0.5", ss.F1.Spread, ss.F1.NoiseFloor)
	}
}

func TestComputeDegradedBreakdown(t *testing.T) {
	ms := []Measurement{
		{ID: "a", Repo: "DevCouncil", Language: "go", Outcome: "error", DegradedCodes: []string{"blast_impact_incomplete", "stub_ast_fallback"}},
		{ID: "b", Repo: "GitPulse", Language: "rust", Outcome: "failure", BlockingFindings: 1, DegradedCodes: []string{"blast_impact_incomplete"}},
		{ID: "c", Repo: "Portfolio-VBCR", Language: "javascript", Outcome: "success"},
	}
	bd := ComputeDegradedBreakdown(ms)
	if bd.TotalDegradedPRs != 2 || bd.TotalErrorOutcomes != 1 {
		t.Fatalf("totals = %+v, want degraded=2 error=1", bd)
	}
	if bd.ByCode["blast_impact_incomplete"] != 2 || bd.ByCode["stub_ast_fallback"] != 1 {
		t.Errorf("by_code = %+v", bd.ByCode)
	}
	if bd.ByRepo["DevCouncil"] != 1 || bd.ByRepo["GitPulse"] != 1 {
		t.Errorf("by_repo = %+v", bd.ByRepo)
	}
	if bd.ByLanguage["go"] != 1 || bd.ByLanguage["rust"] != 1 {
		t.Errorf("by_language = %+v", bd.ByLanguage)
	}
}
