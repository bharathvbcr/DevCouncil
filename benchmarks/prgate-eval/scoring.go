package main

import (
	"math"
	"sort"
)

const (
	SummarySchemaVersion = "devcouncil.prgate_eval_summary/v1"

	// Falsification thresholds from the evaluation contract.
	FalsificationMaxFalseBlockDegradedRate = 0.10 // 10% ceiling
	FalsificationMinCIMissedRecall         = 0.30 // 30% floor
)

// Measurement is one per-PR, per-arm, per-repeat evaluation record written to measurements.jsonl.
type Measurement struct {
	ID               string   `json:"id"`
	Repo             string   `json:"repo"`
	Language         string   `json:"language"`
	BaseSHA          string   `json:"base_sha"`
	HeadSHA          string   `json:"head_sha"`
	DefectLabel      string   `json:"defect_label"`
	DefectCategory   string   `json:"defect_category"`
	CIPassStatus     string   `json:"ci_pass_status"`
	Arm              string   `json:"arm"` // "pr_gate" | "ci_linter" | "vanilla_llm"
	Repeat           int      `json:"repeat"`
	Outcome          string   `json:"outcome"` // "success" | "failure" | "error"
	ExitCode         int      `json:"exit_code"`
	BlockingFindings int      `json:"blocking_findings"`
	AdvisoryFindings int      `json:"advisory_findings"`
	DegradedCodes    []string `json:"degraded_codes,omitempty"`
	ErrorCode        string   `json:"error_code,omitempty"`
	LatencySeconds   float64  `json:"latency_seconds"`
	CostUSD          float64  `json:"cost_usd"`
	ModeNote         string   `json:"mode_note,omitempty"`
}

// IsBlocked returns true when the arm blocked the PR (either via blocking finding or fail-closed error/degraded).
func (m Measurement) IsBlocked() bool {
	return m.Outcome == "failure" || m.Outcome == "error" || m.ExitCode != 0
}

// IsDegraded returns true when the arm produced an OutcomeError or any DegradedItem.
func (m Measurement) IsDegraded() bool {
	return m.Outcome == "error" || len(m.DegradedCodes) > 0
}

// DetectedDefect returns true only when the arm emitted a genuine blocking finding (OutcomeFailure).
// Fail-closed errors/degraded outcomes are NEVER laundered into defect detections.
func (m Measurement) DetectedDefect() bool {
	return m.Outcome == "failure" && m.BlockingFindings > 0
}

// LatencySummary summarizes per-PR wall-clock latency in seconds.
type LatencySummary struct {
	Min    float64 `json:"min"`
	Median float64 `json:"median"`
	P95    float64 `json:"p95"`
	Max    float64 `json:"max"`
	Total  float64 `json:"total"`
}

// ArmMetrics holds classification, fail-closed, latency, and cost metrics for one arm (or one repeat).
type ArmMetrics struct {
	Arm                        string         `json:"arm"`
	Repeats                    int            `json:"repeats"`
	TotalPRs                   int            `json:"total_prs"`
	CleanPRs                   int            `json:"clean_prs"`
	DefectivePRs               int            `json:"defective_prs"`
	CIMissedDefects            int            `json:"ci_missed_defects"`
	TP                         int            `json:"tp"`
	FP                         int            `json:"fp"`
	TN                         int            `json:"tn"`
	FN                         int            `json:"fn"`
	CleanBlockedFailure        int            `json:"clean_blocked_failure"`
	CleanBlockedDegraded       int            `json:"clean_blocked_degraded"`
	DegradedPRs                int            `json:"degraded_prs"`
	ErrorOutcomePRs            int            `json:"error_outcome_prs"`
	FalseBlockOrDegradedPRs    int            `json:"false_block_or_degraded_prs"`
	CIMissedCaught             int            `json:"ci_missed_caught"`
	Precision                  float64        `json:"precision"`
	Recall                     float64        `json:"recall"`
	CIMissedRecall             float64        `json:"ci_missed_recall"`
	F1                         float64        `json:"f1"`
	FalsePositiveBlockRate     float64        `json:"false_positive_block_rate"`
	DegradedRate               float64        `json:"degraded_rate"`
	FalseBlockPlusDegradedRate float64        `json:"false_block_plus_degraded_rate"`
	Latency                    LatencySummary `json:"latency_seconds"`
	TotalCostUSD               float64        `json:"total_cost_usd"`
	CostPerPRUSD               float64        `json:"cost_per_pr_usd"`
	ModeNote                   string         `json:"mode_note,omitempty"`
}

// SpreadStat captures median, min, max, spread, and noise floor across stochastic repeats.
type SpreadStat struct {
	Median     float64 `json:"median"`
	Min        float64 `json:"min"`
	Max        float64 `json:"max"`
	Spread     float64 `json:"spread"`
	NoiseFloor float64 `json:"noise_floor"` // half-range (max-min)/2
	StdDev     float64 `json:"std_dev"`
}

// StochasticSummary captures repeat-to-repeat variance for stochastic baselines (vanilla_llm).
type StochasticSummary struct {
	Repeats                int          `json:"repeats"`
	PerRepeat              []ArmMetrics `json:"per_repeat"`
	Precision              SpreadStat   `json:"precision"`
	Recall                 SpreadStat   `json:"recall"`
	CIMissedRecall         SpreadStat   `json:"ci_missed_recall"`
	F1                     SpreadStat   `json:"f1"`
	FalsePositiveBlockRate SpreadStat   `json:"false_positive_block_rate"`
	LatencyMedianSeconds   SpreadStat   `json:"latency_median_seconds"`
	TotalCostUSD           SpreadStat   `json:"total_cost_usd"`
}

// DegradedBreakdown breaks down degraded outcomes by DegradedItem.Code, repo, and language.
type DegradedBreakdown struct {
	TotalDegradedPRs   int            `json:"total_degraded_prs"`
	TotalErrorOutcomes int            `json:"total_error_outcomes"`
	ByCode             map[string]int `json:"by_code"`
	ByRepo             map[string]int `json:"by_repo"`
	ByLanguage         map[string]int `json:"by_language"`
	ByCodeAndRepo      map[string]int `json:"by_code_and_repo,omitempty"`
	ByCodeAndLanguage  map[string]int `json:"by_code_and_language,omitempty"`
}

// FalsificationRuleResult records the evaluation of one automatic falsification rule.
type FalsificationRuleResult struct {
	Name      string  `json:"name"`
	Condition string  `json:"condition"`
	Observed  float64 `json:"observed"`
	Threshold float64 `json:"threshold"`
	Refuted   bool    `json:"refuted"`
	Detail    string  `json:"detail"`
}

// FalsificationReport summarizes whether the PR Gate claims passed or were refuted.
type FalsificationReport struct {
	Status string                    `json:"status"` // "passed" | "refuted"
	Rules  []FalsificationRuleResult `json:"rules"`
}

// EvalSummary is the canonical summary.json written under benchmarks/results/prgate/<run>/.
type EvalSummary struct {
	Schema               string              `json:"schema"`
	RunID                string              `json:"run_id"`
	GeneratedAt          string              `json:"generated_at"`
	CorpusSchema         string              `json:"corpus_schema"`
	CorpusVersion        string              `json:"corpus_version"`
	CorpusSize           int                 `json:"corpus_size"`
	Repositories         []string            `json:"repositories"`
	RepoCounts           map[string]int      `json:"repo_counts"`
	LanguageCounts       map[string]int      `json:"language_counts"`
	CleanPRs             int                 `json:"clean_prs"`
	DefectivePRs         int                 `json:"defective_prs"`
	CIMissedDefects      int                 `json:"ci_missed_defects"`
	PRGate               ArmMetrics          `json:"pr_gate"`
	CILinter             ArmMetrics          `json:"ci_linter"`
	VanillaLLM           ArmMetrics          `json:"vanilla_llm"`
	VanillaLLMStochastic StochasticSummary   `json:"vanilla_llm_stochastic"`
	DegradedBreakdown    DegradedBreakdown   `json:"degraded_breakdown"`
	Falsification        FalsificationReport `json:"falsification"`
	Provenance           map[string]string   `json:"provenance"`
}

// ScoreArm computes deterministic metrics for one arm's single pass over the corpus.
// Fail-closed invariant: every OutcomeError or degraded verdict counts in both
// false_positive_block_rate (when on a clean PR) and degraded_rate / false_block_plus_degraded_rate,
// and is NEVER credited as a true-positive defect catch.
func ScoreArm(arm string, ms []Measurement) ArmMetrics {
	out := ArmMetrics{
		Arm:     arm,
		Repeats: 1,
	}
	if len(ms) == 0 {
		return out
	}

	latencies := make([]float64, 0, len(ms))
	totalCost := 0.0
	for _, m := range ms {
		out.TotalPRs++
		latencies = append(latencies, m.LatencySeconds)
		totalCost += m.CostUSD
		if out.ModeNote == "" && m.ModeNote != "" {
			out.ModeNote = m.ModeNote
		}

		isDegraded := m.IsDegraded()
		isError := m.Outcome == "error"
		if isDegraded {
			out.DegradedPRs++
		}
		if isError {
			out.ErrorOutcomePRs++
		}

		detected := m.DetectedDefect()
		blocked := m.IsBlocked()

		if m.DefectLabel == "clean" {
			out.CleanPRs++
			if blocked {
				out.FP++
				if isError {
					out.CleanBlockedDegraded++
				} else {
					out.CleanBlockedFailure++
				}
			} else {
				out.TN++
			}
			if blocked || isDegraded {
				out.FalseBlockOrDegradedPRs++
			}
		} else {
			out.DefectivePRs++
			if m.CIPassStatus == "passed" {
				out.CIMissedDefects++
			}
			if detected {
				out.TP++
				if m.CIPassStatus == "passed" {
					out.CIMissedCaught++
				}
			} else {
				out.FN++
			}
			if isDegraded {
				out.FalseBlockOrDegradedPRs++
			}
		}
	}

	if out.TP+out.FP > 0 {
		out.Precision = float64(out.TP) / float64(out.TP+out.FP)
	}
	if out.TP+out.FN > 0 {
		out.Recall = float64(out.TP) / float64(out.TP+out.FN)
	}
	if out.CIMissedDefects > 0 {
		out.CIMissedRecall = float64(out.CIMissedCaught) / float64(out.CIMissedDefects)
	}
	if out.Precision+out.Recall > 0 {
		out.F1 = 2 * out.Precision * out.Recall / (out.Precision + out.Recall)
	}
	if out.CleanPRs > 0 {
		out.FalsePositiveBlockRate = float64(out.FP) / float64(out.CleanPRs)
	}
	if out.TotalPRs > 0 {
		out.DegradedRate = float64(out.DegradedPRs) / float64(out.TotalPRs)
		out.FalseBlockPlusDegradedRate = float64(out.FalseBlockOrDegradedPRs) / float64(out.TotalPRs)
		out.CostPerPRUSD = totalCost / float64(out.TotalPRs)
	}
	out.TotalCostUSD = totalCost
	out.Latency = summarizeLatencies(latencies)
	return out
}

// ScoreStochasticArm groups measurements by Repeat (>= 1), scores each repeat, and
// produces both the median headline ArmMetrics and the StochasticSummary with median, spread, and noise floor.
func ScoreStochasticArm(arm string, ms []Measurement) (ArmMetrics, StochasticSummary) {
	byRepeat := make(map[int][]Measurement)
	for _, m := range ms {
		r := m.Repeat
		if r <= 0 {
			r = 1
		}
		byRepeat[r] = append(byRepeat[r], m)
	}
	repeats := make([]int, 0, len(byRepeat))
	for r := range byRepeat {
		repeats = append(repeats, r)
	}
	sort.Ints(repeats)

	var perRepeat []ArmMetrics
	var precs, recs, ciRecs, f1s, fpRates, latMeds, costs []float64
	for _, r := range repeats {
		am := ScoreArm(arm, byRepeat[r])
		am.Repeats = 1
		perRepeat = append(perRepeat, am)
		precs = append(precs, am.Precision)
		recs = append(recs, am.Recall)
		ciRecs = append(ciRecs, am.CIMissedRecall)
		f1s = append(f1s, am.F1)
		fpRates = append(fpRates, am.FalsePositiveBlockRate)
		latMeds = append(latMeds, am.Latency.Median)
		costs = append(costs, am.TotalCostUSD)
	}

	ss := StochasticSummary{
		Repeats:                len(perRepeat),
		PerRepeat:              perRepeat,
		Precision:              computeSpread(precs),
		Recall:                 computeSpread(recs),
		CIMissedRecall:         computeSpread(ciRecs),
		F1:                     computeSpread(f1s),
		FalsePositiveBlockRate: computeSpread(fpRates),
		LatencyMedianSeconds:   computeSpread(latMeds),
		TotalCostUSD:           computeSpread(costs),
	}

	// Build headline ArmMetrics from the median repeat (or aggregated medians).
	var headline ArmMetrics
	if len(perRepeat) > 0 {
		// Pick repeat closest to median F1 for integer counts, then set exact median rates.
		midIdx := len(perRepeat) / 2
		sortedIdx := make([]int, len(perRepeat))
		for i := range perRepeat {
			sortedIdx[i] = i
		}
		sort.Slice(sortedIdx, func(i, j int) bool {
			return perRepeat[sortedIdx[i]].F1 < perRepeat[sortedIdx[j]].F1
		})
		headline = perRepeat[sortedIdx[midIdx]]
		headline.Repeats = len(perRepeat)
		headline.Precision = ss.Precision.Median
		headline.Recall = ss.Recall.Median
		headline.CIMissedRecall = ss.CIMissedRecall.Median
		headline.F1 = ss.F1.Median
		headline.FalsePositiveBlockRate = ss.FalsePositiveBlockRate.Median
		headline.TotalCostUSD = ss.TotalCostUSD.Median
		if headline.TotalPRs > 0 {
			headline.CostPerPRUSD = headline.TotalCostUSD / float64(headline.TotalPRs)
		}
	} else {
		headline = ArmMetrics{Arm: arm}
	}
	return headline, ss
}

// ComputeDegradedBreakdown tallies degraded outcomes by DegradedItem.Code, repo, and language.
func ComputeDegradedBreakdown(ms []Measurement) DegradedBreakdown {
	bd := DegradedBreakdown{
		ByCode:            make(map[string]int),
		ByRepo:            make(map[string]int),
		ByLanguage:        make(map[string]int),
		ByCodeAndRepo:     make(map[string]int),
		ByCodeAndLanguage: make(map[string]int),
	}
	for _, m := range ms {
		if m.Outcome == "error" {
			bd.TotalErrorOutcomes++
		}
		if !m.IsDegraded() {
			continue
		}
		bd.TotalDegradedPRs++
		bd.ByRepo[m.Repo]++
		bd.ByLanguage[m.Language]++

		codes := m.DegradedCodes
		if len(codes) == 0 && m.Outcome == "error" {
			code := m.ErrorCode
			if code == "" {
				code = "outcome_error_unspecified"
			}
			codes = []string{code}
		}
		seenCode := make(map[string]struct{}, len(codes))
		for _, c := range codes {
			if c == "" {
				c = "unspecified"
			}
			if _, dup := seenCode[c]; dup {
				continue
			}
			seenCode[c] = struct{}{}
			bd.ByCode[c]++
			bd.ByCodeAndRepo[c+"@"+m.Repo]++
			bd.ByCodeAndLanguage[c+"@"+m.Language]++
		}
	}
	return bd
}

// EvaluateFalsification automatically checks the three falsification rules and
// marks the run as "refuted" if any rule triggers.
func EvaluateFalsification(prGate ArmMetrics, vanillaLLMMedianF1 float64) FalsificationReport {
	// Rule 1: False blocks + degraded outcomes must not exceed 10% ceiling.
	r1Refuted := prGate.FalseBlockPlusDegradedRate > FalsificationMaxFalseBlockDegradedRate ||
		prGate.FalsePositiveBlockRate > FalsificationMaxFalseBlockDegradedRate ||
		prGate.DegradedRate > FalsificationMaxFalseBlockDegradedRate
	r1 := FalsificationRuleResult{
		Name:      "false_block_and_degraded_ceiling",
		Condition: "false_block_plus_degraded_rate <= 10.0%",
		Observed:  prGate.FalseBlockPlusDegradedRate,
		Threshold: FalsificationMaxFalseBlockDegradedRate,
		Refuted:   r1Refuted,
		Detail:    "Refuted if clean false blocks plus degraded/error outcomes exceed 10% of corpus (or either rate exceeds 10%).",
	}

	// Rule 2: Recall on CI-missed defects must be at least 30%.
	r2Refuted := prGate.CIMissedRecall < FalsificationMinCIMissedRecall
	r2 := FalsificationRuleResult{
		Name:      "ci_missed_defect_recall_floor",
		Condition: "ci_missed_recall >= 30.0%",
		Observed:  prGate.CIMissedRecall,
		Threshold: FalsificationMinCIMissedRecall,
		Refuted:   r2Refuted,
		Detail:    "Refuted if recall on defects that passed standard CI falls below 30%.",
	}

	// Rule 3: PR Gate F1 must not lose to the vanilla LLM median F1.
	r3Refuted := prGate.F1 < vanillaLLMMedianF1
	r3 := FalsificationRuleResult{
		Name:      "f1_beats_vanilla_llm_baseline",
		Condition: "pr_gate_f1 >= vanilla_llm_median_f1",
		Observed:  prGate.F1,
		Threshold: vanillaLLMMedianF1,
		Refuted:   r3Refuted,
		Detail:    "Refuted if PR Gate F1 is lower than the vanilla LLM reviewer median F1 across >=3 repeats.",
	}

	status := "passed"
	if r1.Refuted || r2.Refuted || r3.Refuted {
		status = "refuted"
	}
	return FalsificationReport{
		Status: status,
		Rules:  []FalsificationRuleResult{r1, r2, r3},
	}
}

func summarizeLatencies(xs []float64) LatencySummary {
	if len(xs) == 0 {
		return LatencySummary{}
	}
	s := append([]float64(nil), xs...)
	sort.Float64s(s)
	total := 0.0
	for _, x := range s {
		total += x
	}
	p95Idx := int(math.Ceil(0.95*float64(len(s)))) - 1
	if p95Idx < 0 {
		p95Idx = 0
	}
	if p95Idx >= len(s) {
		p95Idx = len(s) - 1
	}
	return LatencySummary{
		Min:    s[0],
		Median: medianSorted(s),
		P95:    s[p95Idx],
		Max:    s[len(s)-1],
		Total:  total,
	}
}

func computeSpread(xs []float64) SpreadStat {
	if len(xs) == 0 {
		return SpreadStat{}
	}
	s := append([]float64(nil), xs...)
	sort.Float64s(s)
	mean := 0.0
	for _, x := range s {
		mean += x
	}
	mean /= float64(len(s))
	varSq := 0.0
	for _, x := range s {
		d := x - mean
		varSq += d * d
	}
	stdDev := math.Sqrt(varSq / float64(len(s)))
	spread := s[len(s)-1] - s[0]
	return SpreadStat{
		Median:     medianSorted(s),
		Min:        s[0],
		Max:        s[len(s)-1],
		Spread:     spread,
		NoiseFloor: spread / 2.0,
		StdDev:     stdDev,
	}
}

func medianSorted(s []float64) float64 {
	n := len(s)
	if n == 0 {
		return 0
	}
	if n%2 == 1 {
		return s[n/2]
	}
	return (s[n/2-1] + s[n/2]) / 2.0
}
