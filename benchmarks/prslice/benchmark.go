package prslice

import (
	"fmt"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate/slice"
)

// PersonaSpec defines one reviewer persona evaluated by the benchmark.
type PersonaSpec struct {
	ID      string
	Persona string
	Policy  *slice.SlicePolicy
}

// PersonaMetrics captures baseline vs two-stage token usage and defect recall
// for a single isolated reviewer persona.
type PersonaMetrics struct {
	PersonaID        string
	Persona          string
	BaselineTokens   int
	TwoStageTokens   int
	IndexTokens      int
	TokenReduction   float64
	DefectsOwned     int
	BaselineRecalled int
	TwoStageRecalled int
	SlicesRouted     int
	SafetySlices     int
}

// RunResult summarizes an A/B multi-persona benchmark run.
type RunResult struct {
	FixtureName             string
	Stage1IndexTokens       int
	BaselineAggregateTokens int
	TwoStageAggregateTokens int
	AggregateReductionPct   float64
	TotalDefects            int
	BaselineRecalled        int
	TwoStageRecalled        int
	BaselineRecallPct       float64
	TwoStageRecallPct       float64
	PerPersona              []PersonaMetrics
}

// Evaluate runs both the raw-diff baseline and two-stage DevMap compression +
// per-persona routing on fixture for personas, returning deterministic token
// and recall metrics.
func Evaluate(fixture PRFixture, personas []PersonaSpec) RunResult {
	// Baseline: 64 KiB capped raw diff sent identically to every persona.
	baselineDiff := fixture.RawDiff
	if len(baselineDiff) > maxBaselineDiffBytes {
		baselineDiff = baselineDiff[:maxBaselineDiffBytes] + "\n... (diff truncated)\n"
	}

	// Stage 1: build structural index once.
	idx := slice.BuildStructuralIndex(slice.IndexInput{
		BaseSHA: fixtureBaseSHA,
		HeadSHA: fixtureHeadSHA,
		Blast:   fixture.Blast,
	})
	stage1Text := idx.Render(slice.DefaultMaxIndexTokens)
	stage1Tokens := slice.EstimateTokens(stage1Text)

	diffByFile, _ := slice.SplitUnifiedDiff(fixture.RawDiff)

	res := RunResult{
		FixtureName:       fixture.Name,
		Stage1IndexTokens: stage1Tokens,
		PerPersona:        make([]PersonaMetrics, 0, len(personas)),
	}

	for _, p := range personas {
		baselinePrompt := fmt.Sprintf("Persona: %s\nRange: %s..%s\n\n--- Diff ---\n%s",
			p.Persona, fixtureBaseSHA, fixtureHeadSHA, baselineDiff)
		baseTok := slice.EstimateTokens(baselinePrompt)

		bundle := slice.RoutePersonaSlices(idx, p.ID, p.Persona, p.Policy, diffByFile)
		twoStagePrompt := fmt.Sprintf("Persona: %s\nRange: %s..%s\n\n%s",
			p.Persona, fixtureBaseSHA, fixtureHeadSHA, bundle.RenderPromptBody())
		twoTok := slice.EstimateTokens(twoStagePrompt)

		pm := PersonaMetrics{
			PersonaID:      p.ID,
			Persona:        p.Persona,
			BaselineTokens: baseTok,
			TwoStageTokens: twoTok,
			IndexTokens:    bundle.IndexTokens,
			SlicesRouted:   len(bundle.Slices),
			SafetySlices:   len(bundle.SafetySlices),
		}
		if baseTok > 0 {
			pm.TokenReduction = (1.0 - float64(twoTok)/float64(baseTok)) * 100.0
		}

		for _, d := range fixture.Defects {
			if d.OwnerPersona != p.Persona {
				continue
			}
			pm.DefectsOwned++
			res.TotalDefects++
			if strings.Contains(baselinePrompt, d.EvidenceMarker) {
				pm.BaselineRecalled++
				res.BaselineRecalled++
			}
			if strings.Contains(twoStagePrompt, d.EvidenceMarker) {
				pm.TwoStageRecalled++
				res.TwoStageRecalled++
			}
		}

		res.BaselineAggregateTokens += baseTok
		res.TwoStageAggregateTokens += twoTok
		res.PerPersona = append(res.PerPersona, pm)
	}

	if res.BaselineAggregateTokens > 0 {
		res.AggregateReductionPct = (1.0 - float64(res.TwoStageAggregateTokens)/float64(res.BaselineAggregateTokens)) * 100.0
	}
	if res.TotalDefects > 0 {
		res.BaselineRecallPct = (float64(res.BaselineRecalled) / float64(res.TotalDefects)) * 100.0
		res.TwoStageRecallPct = (float64(res.TwoStageRecalled) / float64(res.TotalDefects)) * 100.0
	}
	return res
}
