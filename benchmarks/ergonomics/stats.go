package main

import (
	"fmt"
	"math"
	"math/rand/v2"
	"sort"
)

// MetricSummary holds repeated-run mean, median, and percentile bootstrap CI for one metric.
type MetricSummary struct {
	N       int        `json:"n"`
	Mean    float64    `json:"mean"`
	Median  float64    `json:"median"`
	CI95    [2]float64 `json:"ci95"`
	CILevel float64    `json:"ci_level"`
}

// DeltaSummary holds baseline-vs-candidate delta stats and zero-crossing verdict.
type DeltaSummary struct {
	N            int        `json:"n"`
	Mean         float64    `json:"mean"`
	Median       float64    `json:"median"`
	CI95         [2]float64 `json:"ci95"`
	CILevel      float64    `json:"ci_level"`
	Positive     int        `json:"positive"`
	Negative     int        `json:"negative"`
	Zero         int        `json:"zero"`
	CrossesZero  bool       `json:"crosses_zero"`
	ExcludesZero bool       `json:"excludes_zero"`
	Direction    string     `json:"direction"`
}

// GroupSummary aggregates all 4 canonical metrics for a set of runs.
type GroupSummary struct {
	NRuns              int           `json:"n_runs"`
	NCompleted         int           `json:"n_completed"`
	TotalBadLines      int           `json:"total_bad_lines"`
	CallsToFirstUseful MetricSummary `json:"calls_to_first_useful_answer"`
	WrongToolRate      MetricSummary `json:"wrong_tool_rate"`
	GrepFallbackRate   MetricSummary `json:"grep_fallback_rate"`
	ToolOutputTokens   MetricSummary `json:"tool_output_tokens"`
}

// ComparisonSummary holds paired (or unpaired fallback) deltas for all 4 metrics
// computed as candidate - baseline.
type ComparisonSummary struct {
	BaselineLabel      string       `json:"baseline_label"`
	CandidateLabel     string       `json:"candidate_label"`
	Paired             bool         `json:"paired"`
	NPairs             int          `json:"n_pairs"`
	CallsToFirstUseful DeltaSummary `json:"calls_to_first_useful_answer"`
	WrongToolRate      DeltaSummary `json:"wrong_tool_rate"`
	GrepFallbackRate   DeltaSummary `json:"grep_fallback_rate"`
	ToolOutputTokens   DeltaSummary `json:"tool_output_tokens"`
}

// BootstrapConfig controls percentile bootstrap confidence intervals.
type BootstrapConfig struct {
	Samples int
	Alpha   float64
	Seed    uint64
}

func defaultBootstrapConfig() BootstrapConfig {
	return BootstrapConfig{
		Samples: 10000,
		Alpha:   0.05,
		Seed:    20261215,
	}
}

func (cfg BootstrapConfig) normalized() BootstrapConfig {
	if cfg.Samples <= 0 {
		cfg.Samples = 10000
	}
	if cfg.Alpha <= 0 || cfg.Alpha >= 1 {
		cfg.Alpha = 0.05
	}
	if cfg.Seed == 0 {
		cfg.Seed = 20261215
	}
	return cfg
}

// BootstrapCI computes (mean, lo, hi) via deterministic percentile bootstrap.
func BootstrapCI(vals []float64, cfg BootstrapConfig, stream uint64) (float64, float64, float64) {
	cfg = cfg.normalized()
	n := len(vals)
	if n == 0 {
		return 0, 0, 0
	}
	m := meanFloat(vals)
	if n == 1 {
		return m, m, m
	}
	rng := rand.New(rand.NewPCG(cfg.Seed, stream))
	boot := make([]float64, cfg.Samples)
	for i := range boot {
		sum := 0.0
		for range n {
			sum += vals[rng.IntN(n)]
		}
		boot[i] = sum / float64(n)
	}
	sort.Float64s(boot)
	lo := quantileSorted(boot, cfg.Alpha/2)
	hi := quantileSorted(boot, 1-cfg.Alpha/2)
	return m, lo, hi
}

// BootstrapUnpairedDiffCI computes (mean(cand)-mean(base), lo, hi) when runs cannot be paired.
func BootstrapUnpairedDiffCI(baseVals, candVals []float64, cfg BootstrapConfig, stream uint64) (float64, float64, float64) {
	cfg = cfg.normalized()
	if len(baseVals) == 0 || len(candVals) == 0 {
		return 0, 0, 0
	}
	diff := meanFloat(candVals) - meanFloat(baseVals)
	if len(baseVals) == 1 && len(candVals) == 1 {
		return diff, diff, diff
	}
	rng := rand.New(rand.NewPCG(cfg.Seed, stream))
	boot := make([]float64, cfg.Samples)
	for i := range boot {
		sb := 0.0
		for range baseVals {
			sb += baseVals[rng.IntN(len(baseVals))]
		}
		sc := 0.0
		for range candVals {
			sc += candVals[rng.IntN(len(candVals))]
		}
		boot[i] = sc/float64(len(candVals)) - sb/float64(len(baseVals))
	}
	sort.Float64s(boot)
	lo := quantileSorted(boot, cfg.Alpha/2)
	hi := quantileSorted(boot, 1-cfg.Alpha/2)
	return diff, lo, hi
}

func summarizeMetric(vals []float64, cfg BootstrapConfig, stream uint64) MetricSummary {
	cfg = cfg.normalized()
	m, lo, hi := BootstrapCI(vals, cfg, stream)
	return MetricSummary{
		N:       len(vals),
		Mean:    m,
		Median:  medianFloat(vals),
		CI95:    [2]float64{lo, hi},
		CILevel: round6(1 - cfg.Alpha),
	}
}

func summarizePairedDelta(diffs []float64, cfg BootstrapConfig, stream uint64) DeltaSummary {
	cfg = cfg.normalized()
	m, lo, hi := BootstrapCI(diffs, cfg, stream)
	pos, neg, zero := 0, 0, 0
	for _, d := range diffs {
		switch {
		case d > 0:
			pos++
		case d < 0:
			neg++
		default:
			zero++
		}
	}
	crosses := len(diffs) == 0 || (lo <= 0 && hi >= 0)
	dir := "inconclusive"
	if len(diffs) > 0 {
		if lo > 0 {
			dir = "increase"
		} else if hi < 0 {
			dir = "decrease"
		}
	}
	return DeltaSummary{
		N:            len(diffs),
		Mean:         m,
		Median:       medianFloat(diffs),
		CI95:         [2]float64{lo, hi},
		CILevel:      round6(1 - cfg.Alpha),
		Positive:     pos,
		Negative:     neg,
		Zero:         zero,
		CrossesZero:  crosses,
		ExcludesZero: !crosses,
		Direction:    dir,
	}
}

func summarizeUnpairedDelta(baseVals, candVals []float64, cfg BootstrapConfig, stream uint64) DeltaSummary {
	cfg = cfg.normalized()
	m, lo, hi := BootstrapUnpairedDiffCI(baseVals, candVals, cfg, stream)
	n := min(len(baseVals), len(candVals))
	crosses := n == 0 || (lo <= 0 && hi >= 0)
	dir := "inconclusive"
	if n > 0 {
		if lo > 0 {
			dir = "increase"
		} else if hi < 0 {
			dir = "decrease"
		}
	}
	median := 0.0
	if n > 0 {
		median = medianFloat(candVals) - medianFloat(baseVals)
	}
	return DeltaSummary{
		N:            n,
		Mean:         m,
		Median:       median,
		CI95:         [2]float64{lo, hi},
		CILevel:      round6(1 - cfg.Alpha),
		CrossesZero:  crosses,
		ExcludesZero: !crosses,
		Direction:    dir,
	}
}

// AggregateRuns summarizes all 4 canonical metrics across repeated runs.
// CallsToFirstUseful is aggregated only over completed runs (HasUsefulAnswer == true).
func AggregateRuns(runs []RunErgonomics, cfg BootstrapConfig) GroupSummary {
	calls := make([]float64, 0, len(runs))
	wrong := make([]float64, len(runs))
	grep := make([]float64, len(runs))
	outTok := make([]float64, len(runs))
	badLines := 0
	for i, r := range runs {
		if r.HasUsefulAnswer {
			calls = append(calls, float64(r.CallsToFirstUseful))
		}
		wrong[i] = r.WrongToolRate
		grep[i] = r.GrepFallbackRate
		outTok[i] = float64(r.ToolOutputTokens)
		badLines += r.BadLines
	}
	return GroupSummary{
		NRuns:              len(runs),
		NCompleted:         len(calls),
		TotalBadLines:      badLines,
		CallsToFirstUseful: summarizeMetric(calls, cfg, 1),
		WrongToolRate:      summarizeMetric(wrong, cfg, 2),
		GrepFallbackRate:   summarizeMetric(grep, cfg, 3),
		ToolOutputTokens:   summarizeMetric(outTok, cfg, 4),
	}
}

// CompareRuns computes candidate minus baseline deltas across all 4 metrics.
// Runs are paired by (task_id, rep) when pairs exist; otherwise an unpaired
// bootstrap difference of means is computed.
func CompareRuns(baseLabel, candLabel string, baseline, candidate []RunErgonomics, cfg BootstrapConfig) ComparisonSummary {
	baseMap := map[string]RunErgonomics{}
	for _, r := range baseline {
		if r.TaskID != "" {
			baseMap[fmt.Sprintf("%s#%d", r.TaskID, r.Rep)] = r
		}
	}
	candMap := map[string]RunErgonomics{}
	for _, r := range candidate {
		if r.TaskID != "" {
			candMap[fmt.Sprintf("%s#%d", r.TaskID, r.Rep)] = r
		}
	}
	var keys []string
	for k := range baseMap {
		if _, ok := candMap[k]; ok {
			keys = append(keys, k)
		}
	}
	sort.Strings(keys)

	if len(keys) > 0 {
		dCalls := make([]float64, 0, len(keys))
		dWrong := make([]float64, len(keys))
		dGrep := make([]float64, len(keys))
		dOut := make([]float64, len(keys))
		for i, k := range keys {
			b, c := baseMap[k], candMap[k]
			if b.HasUsefulAnswer && c.HasUsefulAnswer {
				dCalls = append(dCalls, float64(c.CallsToFirstUseful-b.CallsToFirstUseful))
			}
			dWrong[i] = c.WrongToolRate - b.WrongToolRate
			dGrep[i] = c.GrepFallbackRate - b.GrepFallbackRate
			dOut[i] = float64(c.ToolOutputTokens - b.ToolOutputTokens)
		}
		return ComparisonSummary{
			BaselineLabel:      baseLabel,
			CandidateLabel:     candLabel,
			Paired:             true,
			NPairs:             len(keys),
			CallsToFirstUseful: summarizePairedDelta(dCalls, cfg, 11),
			WrongToolRate:      summarizePairedDelta(dWrong, cfg, 12),
			GrepFallbackRate:   summarizePairedDelta(dGrep, cfg, 13),
			ToolOutputTokens:   summarizePairedDelta(dOut, cfg, 14),
		}
	}

	bCalls := extractMetricFiltered(baseline, func(r RunErgonomics) (float64, bool) {
		return float64(r.CallsToFirstUseful), r.HasUsefulAnswer
	})
	cCalls := extractMetricFiltered(candidate, func(r RunErgonomics) (float64, bool) {
		return float64(r.CallsToFirstUseful), r.HasUsefulAnswer
	})
	bWrong, cWrong := extractMetric(baseline, func(r RunErgonomics) float64 { return r.WrongToolRate }), extractMetric(candidate, func(r RunErgonomics) float64 { return r.WrongToolRate })
	bGrep, cGrep := extractMetric(baseline, func(r RunErgonomics) float64 { return r.GrepFallbackRate }), extractMetric(candidate, func(r RunErgonomics) float64 { return r.GrepFallbackRate })
	bOut, cOut := extractMetric(baseline, func(r RunErgonomics) float64 { return float64(r.ToolOutputTokens) }), extractMetric(candidate, func(r RunErgonomics) float64 { return float64(r.ToolOutputTokens) })

	return ComparisonSummary{
		BaselineLabel:      baseLabel,
		CandidateLabel:     candLabel,
		Paired:             false,
		NPairs:             min(len(baseline), len(candidate)),
		CallsToFirstUseful: summarizeUnpairedDelta(bCalls, cCalls, cfg, 21),
		WrongToolRate:      summarizeUnpairedDelta(bWrong, cWrong, cfg, 22),
		GrepFallbackRate:   summarizeUnpairedDelta(bGrep, cGrep, cfg, 23),
		ToolOutputTokens:   summarizeUnpairedDelta(bOut, cOut, cfg, 24),
	}
}

func extractMetric(runs []RunErgonomics, fn func(RunErgonomics) float64) []float64 {
	out := make([]float64, len(runs))
	for i, r := range runs {
		out[i] = fn(r)
	}
	return out
}

func extractMetricFiltered(runs []RunErgonomics, fn func(RunErgonomics) (float64, bool)) []float64 {
	out := make([]float64, 0, len(runs))
	for _, r := range runs {
		if v, ok := fn(r); ok {
			out = append(out, v)
		}
	}
	return out
}

func meanFloat(xs []float64) float64 {
	if len(xs) == 0 {
		return 0
	}
	s := 0.0
	for _, x := range xs {
		s += x
	}
	return s / float64(len(xs))
}

func medianFloat(xs []float64) float64 {
	if len(xs) == 0 {
		return 0
	}
	cp := make([]float64, len(xs))
	copy(cp, xs)
	sort.Float64s(cp)
	n := len(cp)
	if n%2 == 1 {
		return cp[n/2]
	}
	return (cp[n/2-1] + cp[n/2]) / 2
}

func quantileSorted(sorted []float64, q float64) float64 {
	if len(sorted) == 0 {
		return 0
	}
	idx := int(q * float64(len(sorted)))
	if idx < 0 {
		idx = 0
	}
	if idx >= len(sorted) {
		idx = len(sorted) - 1
	}
	return sorted[idx]
}

func round6(x float64) float64 {
	return math.Round(x*1e6) / 1e6
}
