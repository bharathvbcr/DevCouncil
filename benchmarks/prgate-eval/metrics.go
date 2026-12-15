package main

import (
	"fmt"
	"math"
	"sort"
)

func computePRGateMetrics(name, provenance string, cases []PRCase, results []PRResult) ArmMetrics {
	m := ArmMetrics{
		Name:       name,
		Provenance: provenance,
		TotalPRs:   len(cases),
		Repeats:    1,
	}
	latencies := make([]float64, 0, len(results))
	ciMissedTP := 0

	for i, tc := range cases {
		res := results[i]
		latencies = append(latencies, res.LatencyMS)
		if res.StubASTFallback {
			m.StubASTFallback++
		}

		isDefect := tc.Label == "defect"
		isCIMissed := isDefect && tc.CILinterVerdict == "pass"
		if isDefect {
			m.DefectPRs++
			if isCIMissed {
				m.CIMissedDefects++
			}
		} else {
			m.CleanPRs++
		}

		switch res.Verdict {
		case "block":
			if isDefect {
				m.TP++
				if isCIMissed {
					ciMissedTP++
				}
			} else {
				m.FP++
				m.FalseBlocks++
			}
		case "degraded":
			// Fail-closed degraded outcomes are tracked explicitly and never
			// credited as true positives or clean passes.
			m.Degraded++
			if isDefect {
				m.FN++
			}
		case "pass":
			if isDefect {
				m.FN++
			} else {
				m.TN++
			}
		}
	}

	finalizeRates(&m, ciMissedTP, latencies)
	return m
}

func computeCILinterMetrics(cases []PRCase) ArmMetrics {
	m := ArmMetrics{
		Name:       "standard-ci-linter",
		Provenance: "pinned-corpus-baseline",
		TotalPRs:   len(cases),
		Repeats:    1,
	}
	latencies := make([]float64, 0, len(cases))
	for _, tc := range cases {
		latencies = append(latencies, tc.CILinterLatencyMS)
		isDefect := tc.Label == "defect"
		if isDefect {
			m.DefectPRs++
			if tc.CILinterVerdict == "pass" {
				m.CIMissedDefects++
			}
		} else {
			m.CleanPRs++
		}
		if tc.CILinterVerdict == "block" {
			if isDefect {
				m.TP++
			} else {
				m.FP++
				m.FalseBlocks++
			}
		} else {
			if isDefect {
				m.FN++
			} else {
				m.TN++
			}
		}
	}
	finalizeRates(&m, 0, latencies)
	return m
}

func computeVanillaLLMMetrics(cases []PRCase) (ArmMetrics, []ArmMetrics) {
	maxRepeats := 0
	for _, tc := range cases {
		if len(tc.VanillaLLMRuns) > maxRepeats {
			maxRepeats = len(tc.VanillaLLMRuns)
		}
	}
	if maxRepeats == 0 {
		return ArmMetrics{Name: "vanilla-llm", Provenance: "none", TotalPRs: len(cases)}, nil
	}

	perRepeat := make([]ArmMetrics, 0, maxRepeats)
	var allLatencies []float64
	totalCost := 0.0

	for r := 0; r < maxRepeats; r++ {
		rm := ArmMetrics{
			Name:       fmt.Sprintf("vanilla-llm-repeat-%d", r+1),
			Provenance: "repeated-baseline-replay",
			TotalPRs:   len(cases),
			Repeats:    1,
		}
		var repLat []float64
		ciMissedTP := 0
		for _, tc := range cases {
			isDefect := tc.Label == "defect"
			isCIMissed := isDefect && tc.CILinterVerdict == "pass"
			if isDefect {
				rm.DefectPRs++
				if isCIMissed {
					rm.CIMissedDefects++
				}
			} else {
				rm.CleanPRs++
			}
			if r >= len(tc.VanillaLLMRuns) {
				if isDefect {
					rm.FN++
				} else {
					rm.TN++
				}
				continue
			}
			run := tc.VanillaLLMRuns[r]
			repLat = append(repLat, run.LatencyMS)
			allLatencies = append(allLatencies, run.LatencyMS)
			rm.TotalCostUSD += run.CostUSD
			totalCost += run.CostUSD
			if run.Verdict == "block" {
				if isDefect {
					rm.TP++
					if isCIMissed {
						ciMissedTP++
					}
				} else {
					rm.FP++
					rm.FalseBlocks++
				}
			} else {
				if isDefect {
					rm.FN++
				} else {
					rm.TN++
				}
			}
		}
		finalizeRates(&rm, ciMissedTP, repLat)
		perRepeat = append(perRepeat, rm)
	}

	// Aggregate across repeats using mean of per-repeat rates (so repeated-run
	// variance is preserved honestly rather than smoothed to 100% by majority
	// voting) and pooled latency / total cost.
	agg := ArmMetrics{
		Name:         "vanilla-llm",
		Provenance:   "repeated-baseline-replay",
		TotalPRs:     len(cases),
		Repeats:      maxRepeats,
		TotalCostUSD: round4(totalCost),
	}
	for _, rm := range perRepeat {
		agg.CleanPRs = rm.CleanPRs
		agg.DefectPRs = rm.DefectPRs
		agg.CIMissedDefects = rm.CIMissedDefects
		agg.TP += rm.TP
		agg.FP += rm.FP
		agg.TN += rm.TN
		agg.FN += rm.FN
		agg.FalseBlocks += rm.FalseBlocks
		agg.Precision += rm.Precision
		agg.Recall += rm.Recall
		agg.CIMissedRecall += rm.CIMissedRecall
		agg.F1 += rm.F1
		agg.FalseBlockRate += rm.FalseBlockRate
		agg.DegradedRate += rm.DegradedRate
		agg.FalseBlockPlusDegradedRate += rm.FalseBlockPlusDegradedRate
	}
	n := float64(len(perRepeat))
	agg.TP = int(math.Round(float64(agg.TP) / n))
	agg.FP = int(math.Round(float64(agg.FP) / n))
	agg.TN = int(math.Round(float64(agg.TN) / n))
	agg.FN = int(math.Round(float64(agg.FN) / n))
	agg.FalseBlocks = int(math.Round(float64(agg.FalseBlocks) / n))
	agg.Precision = round4(agg.Precision / n)
	agg.Recall = round4(agg.Recall / n)
	agg.CIMissedRecall = round4(agg.CIMissedRecall / n)
	agg.F1 = round4(agg.F1 / n)
	agg.FalseBlockRate = round4(agg.FalseBlockRate / n)
	agg.DegradedRate = round4(agg.DegradedRate / n)
	agg.FalseBlockPlusDegradedRate = round4(agg.FalseBlockPlusDegradedRate / n)
	agg.MedianLatencyMS = round2(percentile(allLatencies, 0.50))
	agg.P95LatencyMS = round2(percentile(allLatencies, 0.95))
	return agg, perRepeat
}

func majorityLLMVerdict(runs []LLMRun) string {
	blocks := 0
	for _, r := range runs {
		if r.Verdict == "block" {
			blocks++
		}
	}
	if blocks*2 > len(runs) {
		return "block"
	}
	return "pass"
}

func finalizeRates(m *ArmMetrics, ciMissedTP int, latencies []float64) {
	if m.TP+m.FP > 0 {
		m.Precision = round4(float64(m.TP) / float64(m.TP+m.FP))
	}
	if m.DefectPRs > 0 {
		m.Recall = round4(float64(m.TP) / float64(m.DefectPRs))
	}
	if m.CIMissedDefects > 0 {
		m.CIMissedRecall = round4(float64(ciMissedTP) / float64(m.CIMissedDefects))
	}
	if m.Precision+m.Recall > 0 {
		m.F1 = round4(2 * m.Precision * m.Recall / (m.Precision + m.Recall))
	}
	if m.CleanPRs > 0 {
		m.FalseBlockRate = round4(float64(m.FalseBlocks) / float64(m.CleanPRs))
	}
	if m.TotalPRs > 0 {
		m.DegradedRate = round4(float64(m.Degraded) / float64(m.TotalPRs))
		m.FalseBlockPlusDegradedRate = round4(float64(m.FalseBlocks+m.Degraded) / float64(m.TotalPRs))
	}
	m.MedianLatencyMS = round2(percentile(latencies, 0.50))
	m.P95LatencyMS = round2(percentile(latencies, 0.95))
	m.TotalCostUSD = round4(m.TotalCostUSD)
}

func percentile(xs []float64, p float64) float64 {
	if len(xs) == 0 {
		return 0
	}
	cp := append([]float64(nil), xs...)
	sort.Float64s(cp)
	if len(cp) == 1 {
		return cp[0]
	}
	idx := p * float64(len(cp)-1)
	lo := int(math.Floor(idx))
	hi := int(math.Ceil(idx))
	if lo == hi {
		return cp[lo]
	}
	frac := idx - float64(lo)
	return cp[lo]*(1-frac) + cp[hi]*frac
}

func round4(v float64) float64 {
	return math.Round(v*10000) / 10000
}

func round2(v float64) float64 {
	return math.Round(v*100) / 100
}

// CheckGate enforces the release-blocking CI thresholds:
//   - (false_blocks + degraded) / total <= maxFalseBlockPlusDegraded
//   - deterministic defect recall >= minRecall
func CheckGate(m ArmMetrics, thresholds GateThresholds) error {
	if m.FalseBlockPlusDegradedRate > thresholds.MaxFalseBlockPlusDegraded {
		return fmt.Errorf(
			"PR Gate regression: false_blocks+degraded rate %.2f%% (%d+%d / %d) exceeds max %.2f%%",
			m.FalseBlockPlusDegradedRate*100, m.FalseBlocks, m.Degraded, m.TotalPRs,
			thresholds.MaxFalseBlockPlusDegraded*100,
		)
	}
	if m.Recall < thresholds.MinRecall {
		return fmt.Errorf(
			"PR Gate regression: deterministic defect recall %.2f%% (%d / %d) is below min %.2f%%",
			m.Recall*100, m.TP, m.DefectPRs, thresholds.MinRecall*100,
		)
	}
	return nil
}
