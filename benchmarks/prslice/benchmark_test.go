package prslice

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate/slice"
)

func TestPRSliceStage1IndexUnder1500Tokens(t *testing.T) {
	fixture := BuildCrossCutting30FileFixture()
	res := Evaluate(fixture, DefaultPersonas())
	if res.Stage1IndexTokens >= 1500 {
		t.Fatalf("Stage 1 index tokens = %d, want < 1500", res.Stage1IndexTokens)
	}
	t.Logf("Stage 1 index tokens (30-file PR): %d", res.Stage1IndexTokens)
}

func TestPRSliceTokenReductionAndRecall(t *testing.T) {
	fixture := BuildCrossCutting30FileFixture()
	res := Evaluate(fixture, DefaultPersonas())

	t.Logf("Fixture: %s", res.FixtureName)
	t.Logf("Baseline aggregate tokens: %d | Two-stage aggregate tokens: %d | Reduction: %.2f%%",
		res.BaselineAggregateTokens, res.TwoStageAggregateTokens, res.AggregateReductionPct)
	t.Logf("Baseline recall: %d/%d (%.1f%%) | Two-stage recall: %d/%d (%.1f%%)",
		res.BaselineRecalled, res.TotalDefects, res.BaselineRecallPct,
		res.TwoStageRecalled, res.TotalDefects, res.TwoStageRecallPct)
	for _, pm := range res.PerPersona {
		t.Logf("  Persona %-22s baseline=%5d two_stage=%4d reduction=%.1f%% recall=%d/%d slices=%d safety=%d",
			pm.Persona, pm.BaselineTokens, pm.TwoStageTokens, pm.TokenReduction,
			pm.TwoStageRecalled, pm.DefectsOwned, pm.SlicesRouted, pm.SafetySlices)
	}

	if res.AggregateReductionPct < 75.0 {
		t.Fatalf("aggregate token reduction = %.2f%%, want >= 75.0%%", res.AggregateReductionPct)
	}
	if res.TwoStageRecalled < res.BaselineRecalled {
		t.Fatalf("two-stage recall (%d/%d) regressed below baseline (%d/%d)",
			res.TwoStageRecalled, res.TotalDefects, res.BaselineRecalled, res.TotalDefects)
	}
	if res.TwoStageRecalled != res.TotalDefects {
		t.Fatalf("two-stage recall = %d/%d, want 100%% of seeded defects",
			res.TwoStageRecalled, res.TotalDefects)
	}
}

func TestPRSliceThreePersonaReductionScales(t *testing.T) {
	fixture := BuildCrossCutting30FileFixture()
	personas := append(DefaultPersonas(), PersonaSpec{
		ID:      "ui-reviewer-1",
		Persona: "ui-reviewer",
		Policy: &slice.SlicePolicy{
			MaxInputTokens:      2200,
			MaxCallerHops:       1,
			PathGlobs:           []string{"ui/**"},
			FocusTags:           []string{slice.TagUI},
			SafetyReserveTokens: 300,
		},
	})
	res := Evaluate(fixture, personas)
	t.Logf("3-persona baseline=%d two_stage=%d reduction=%.2f%%",
		res.BaselineAggregateTokens, res.TwoStageAggregateTokens, res.AggregateReductionPct)
	if res.AggregateReductionPct < 75.0 {
		t.Fatalf("3-persona aggregate token reduction = %.2f%%, want >= 75.0%%", res.AggregateReductionPct)
	}
}

func BenchmarkTwoStagePRSlice(b *testing.B) {
	fixture := BuildCrossCutting30FileFixture()
	personas := DefaultPersonas()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		res := Evaluate(fixture, personas)
		if res.AggregateReductionPct < 75.0 {
			b.Fatalf("unexpectedly low token reduction: %.2f%%", res.AggregateReductionPct)
		}
	}
}
