package main

import (
	"encoding/json/jsontext"
	"encoding/json/v2"
	"fmt"
	"math"
	"math/rand/v2"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

// Comparisons, x over y.
// Token-study comparisons (V/D/P/E/F) come first, followed by native A/B/C
// effectiveness comparisons (B/A, B/C, C/A). A comparison whose arms have no
// data is skipped.
var tokenComparisons = [][2]string{{ArmE, ArmV}, {ArmF, ArmV}, {ArmP, ArmV}, {ArmF, ArmP}, {ArmD, ArmV}, {ArmE, ArmD}}
var abcComparisons = [][2]string{{ArmB, ArmA}, {ArmB, ArmC}, {ArmC, ArmA}}
var comparisons = append(append([][2]string{}, tokenComparisons...), abcComparisons...)

const primaryAlpha = 0.05 / 2

// primaryComparisons returns the two primary comparisons for the study:
// B/A and B/C when A/B/C arms are present, otherwise E/V and F/V.
func primaryComparisons(stats []TaskStat) [][2]string {
	hasABC := false
	for _, t := range stats {
		if _, ok := t.Arms[ArmA]; ok {
			hasABC = true
			break
		}
		if _, ok := t.Arms[ArmB]; ok {
			hasABC = true
			break
		}
		if _, ok := t.Arms[ArmC]; ok {
			hasABC = true
			break
		}
	}
	if hasABC {
		return abcComparisons[:2]
	}
	return tokenComparisons[:2]
}

// ArmStat is one arm's summary on one task.
type ArmStat struct {
	Runs         int        `json:"runs"`   // valid, uncensored: the token and cost means
	Graded       int        `json:"graded"` // valid, censored included: the pass rate
	Pass         float64    `json:"pass_rate"`
	MeanScore    float64    `json:"mean_score"`
	Tokens       float64    `json:"mean_tokens"`
	Uncached     float64    `json:"mean_uncached_tokens"`
	Cost         float64    `json:"mean_cost_usd"`
	MeanWallS    float64    `json:"mean_wall_s"`
	MedianWallS  float64    `json:"median_wall_s"`
	Class        [4]float64 `json:"mean_class"` // input, cache read, cache write, output
	CV           float64    `json:"cv_tokens"`
	Exercised    int        `json:"exercised"` // runs that called DevCouncil (treated arms)
	Censored     int        `json:"censored"`
	Invalid      int        `json:"invalid"`
	FatalCrashes int        `json:"fatal_crashes"`
}

// ArmOverview summarizes one arm across all tasks in a study.
type ArmOverview struct {
	Runs         int     `json:"runs"`
	Graded       int     `json:"graded"`
	PassRate     float64 `json:"pass_rate"`
	MeanScore    float64 `json:"mean_score"`
	MeanWallS    float64 `json:"mean_wall_s"`
	MedianWallS  float64 `json:"median_wall_s"`
	MeanCostUSD  float64 `json:"mean_cost_usd"`
	MeanTokens   float64 `json:"mean_tokens"`
	FatalCrashes int     `json:"fatal_crashes"`
	Invalid      int     `json:"invalid"`
}

// VerdictCalibration aggregates Arm B verifier trust metrics.
type VerdictCalibration struct {
	TotalNonError      int     `json:"total_non_error"`
	Passed             int     `json:"passed"`
	Blocked            int     `json:"blocked"`
	Incomplete         int     `json:"incomplete"`
	FatalCrashes       int     `json:"fatal_crashes"`
	TruePositives      int     `json:"true_positives"`      // verdict=="passed" && grade.Pass
	FalsePositives     int     `json:"false_positives"`     // verdict=="passed" && !grade.Pass
	TrueNegatives      int     `json:"true_negatives"`      // verdict=="blocked" && !grade.Pass
	FalseNegatives     int     `json:"false_negatives"`     // verdict=="blocked" && grade.Pass
	IncompleteCautious int     `json:"incomplete_cautious"` // verdict=="incomplete" && !grade.Pass
	IncompleteUnder    int     `json:"incomplete_under"`    // verdict=="incomplete" && grade.Pass
	Precision          float64 `json:"precision"`           // TP / (TP + FP)
	Recall             float64 `json:"recall"`              // TN / (TN + FN): blocked-verdict accuracy on real defects
	DefectRecall       float64 `json:"defect_recall"`       // TN / (TN + FP): share of decisive defects caught as blocked
	DecisiveAccuracy   float64 `json:"decisive_accuracy"`   // (TP + TN) / (TP + FP + TN + FN)
	CalibrationInclInc float64 `json:"calibration_incl_incomplete"`
	IncompleteRate     float64 `json:"incomplete_rate"`
}

type TaskStat struct {
	Task    string             `json:"task"`
	Stratum string             `json:"stratum"`
	Arms    map[string]ArmStat `json:"arms"`
	// BothPass[x+"/"+y] holds, over (rep) pairs where both arms passed and
	// neither was censored, the mean tokens and cost of x and of y.
	BothPass map[string]BothPass `json:"both_pass"`
}

type BothPass struct {
	Pairs        int     `json:"pairs"`
	TokX, TokY   float64 `json:"-"`
	CostX, CostY float64 `json:"-"`
	UncX, UncY   float64 `json:"-"`
	MeanTokX     float64 `json:"mean_tokens_x"`
	MeanTokY     float64 `json:"mean_tokens_y"`
	MeanCostX    float64 `json:"mean_cost_x"`
	MeanCostY    float64 `json:"mean_cost_y"`
}

// Estimate is a pooled ratio x/y: the geometric mean over tasks of per-task
// ratios, with percentile bootstrap intervals whose resampling unit is the task.
type Estimate struct {
	Tasks     int     `json:"tasks"`
	Ratio     float64 `json:"ratio"`
	Lo95      float64 `json:"ci95_lo"`
	Hi95      float64 `json:"ci95_hi"`
	LoAdj     float64 `json:"ci_bonferroni_lo"`
	HiAdj     float64 `json:"ci_bonferroni_hi"`
	Saving    float64 `json:"saving"`
	TasksLess int     `json:"tasks_where_x_lower"`
}

type Summary struct {
	Tag         string                 `json:"tag"`
	Status      string                 `json:"status,omitempty"`
	Repeats     int                    `json:"repeats,omitempty"`
	Arms        []string               `json:"arms,omitempty"`
	Tasks       []TaskStat             `json:"tasks"`
	Estimates   map[string]Estimate    `json:"estimates"`
	PassDelta   map[string][5]float64  `json:"pass_rate_delta"` // est, lo95, hi95, loAdj, hiAdj
	WallDelta   map[string][5]float64  `json:"wall_s_delta,omitempty"`
	Exercise    map[string][2]int      `json:"exercise"`   // arm -> exercised, valid runs
	ArmTotals   map[string][3]int      `json:"arm_totals"` // arm -> graded (valid), censored, invalid
	ArmSummary  map[string]ArmOverview `json:"arm_summary,omitempty"`
	Calibration *VerdictCalibration    `json:"verdict_calibration,omitempty"`
	// LeaveOneRepoOut is the primary estimate recomputed without each
	// repository's tasks, so one repository cannot carry the headline unseen.
	LeaveOneRepoOut          map[string]Estimate   `json:"leave_one_repo_out"`
	LeaveOneRepoOutPassDelta map[string][5]float64 `json:"leave_one_repo_out_pass_delta,omitempty"`
	Verdicts                 map[string]string     `json:"verdicts"`
	SpentUSD                 float64               `json:"spent_usd"`
}

func jsonIndent() json.Options { return jsontext.WithIndent("  ") }

func cmdAnalyze(c *config) error {
	if c.tag == "" {
		return fmt.Errorf("-tag is required")
	}
	rows := c.rows()
	if len(rows) == 0 {
		return fmt.Errorf("no rows under %s", c.results())
	}
	tasks, err := c.loadTasks()
	if err != nil {
		return err
	}
	if err := regradeAnswers(c, rows, tasks); err != nil {
		return err
	}
	repoOf := map[string]string{}
	tuned := map[string]bool{}
	for _, t := range tasks {
		repoOf[t.ID] = t.Repo
		if t.Tuned {
			tuned[t.ID] = true
		}
	}
	s := summarizeTuned(c.tag, rows, tuned)
	s.SpentUSD, _, _ = c.spent()
	s.LeaveOneRepoOut = leaveOneRepoOut(s.Tasks, repoOf)
	s.LeaveOneRepoOutPassDelta = leaveOneRepoOutPassDelta(s.Tasks, repoOf)
	b, err := json.Marshal(s, jsonIndent())
	if err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(c.results(), "summary.json"), b, 0o644); err != nil {
		return err
	}
	md := report(s)
	if err := os.WriteFile(filepath.Join(c.results(), "REPORT.md"), []byte(md), 0o644); err != nil {
		return err
	}
	fmt.Print(md)
	return nil
}

func summarize(tag string, rows []Row) Summary { return summarizeTuned(tag, rows, nil) }

// summarizeTuned is summarize with the tasks the treatment wording was tuned
// on named. They and the held-out tasks are estimated separately, and a
// saving is not claimed when the two point in opposite directions.
func summarizeTuned(tag string, rows []Row, tuned map[string]bool) Summary {
	stats := taskStats(rows)
	s := Summary{
		Tag:        tag,
		Tasks:      stats,
		Estimates:  map[string]Estimate{},
		PassDelta:  map[string][5]float64{},
		WallDelta:  map[string][5]float64{},
		Exercise:   map[string][2]int{},
		ArmTotals:  map[string][3]int{},
		ArmSummary: map[string]ArmOverview{},
		Verdicts:   map[string]string{},
	}
	armSet := map[string]bool{}
	maxRep := -1
	for _, r := range rows {
		armSet[r.Arm] = true
		if r.Rep > maxRep {
			maxRep = r.Rep
		}
	}
	if maxRep >= 0 {
		s.Repeats = maxRep + 1
	}
	for _, a := range strings.Split(ValidArms, "") {
		if armSet[a] {
			s.Arms = append(s.Arms, a)
		}
	}
	s.ArmSummary = armOverviews(rows)
	if cal := computeVerdictCalibration(rows); cal != nil {
		s.Calibration = cal
	}
	for _, t := range stats {
		for arm, a := range t.Arms {
			e := s.Exercise[arm]
			e[0] += a.Exercised
			e[1] += a.Graded
			s.Exercise[arm] = e
			n := s.ArmTotals[arm]
			n[0] += a.Graded
			n[1] += a.Censored
			n[2] += a.Invalid
			s.ArmTotals[arm] = n
		}
	}
	strata := map[string]func(TaskStat) bool{
		"all":     func(TaskStat) bool { return true },
		"edit":    func(t TaskStat) bool { return t.Stratum == "edit" },
		"callers": func(t TaskStat) bool { return t.Stratum == "callers" },
		"neutral": func(t TaskStat) bool { return t.Stratum == "neutral" },
	}
	if tuned != nil {
		strata["tuned"] = func(t TaskStat) bool { return tuned[t.Task] }
		strata["held-out"] = func(t TaskStat) bool { return !tuned[t.Task] }
	}
	for name, keep := range strata {
		var sub []TaskStat
		for _, t := range stats {
			if keep(t) {
				sub = append(sub, t)
			}
		}
		if len(sub) == 0 {
			continue
		}
		for _, cmp := range comparisons {
			x, y := cmp[0], cmp[1]
			hasAny := false
			for _, t := range sub {
				if t.Arms[x].Graded > 0 && t.Arms[y].Graded > 0 {
					hasAny = true
					break
				}
			}
			if !hasAny {
				continue
			}
			k := name + " " + x + "/" + y
			has := func(t TaskStat) bool { return t.Arms[x].Runs > 0 && t.Arms[y].Runs > 0 }
			s.Estimates[k+" tokens"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { return t.Arms[x].Tokens, t.Arms[y].Tokens, has(t) })
			s.Estimates[k+" uncached"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { return t.Arms[x].Uncached, t.Arms[y].Uncached, has(t) })
			s.Estimates[k+" cost"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { return t.Arms[x].Cost, t.Arms[y].Cost, has(t) })
			s.Estimates[k+" wall_s"] = pooled(sub, func(t TaskStat) (float64, float64, bool) {
				return t.Arms[x].MeanWallS, t.Arms[y].MeanWallS, t.Arms[x].MeanWallS > 0 && t.Arms[y].MeanWallS > 0
			})
			bp := func(t TaskStat) BothPass { return t.BothPass[x+"/"+y] }
			s.Estimates[k+" tokens both-pass"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { b := bp(t); return b.MeanTokX, b.MeanTokY, b.Pairs > 0 })
			s.Estimates[k+" cost both-pass"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { b := bp(t); return b.MeanCostX, b.MeanCostY, b.Pairs > 0 })
			s.PassDelta[k] = passDelta(sub, x, y)
			s.WallDelta[k] = wallDelta(sub, x, y)
		}
	}
	// The preregistered verdict for each primary comparison.
	primaries := primaryComparisons(stats)
	for _, cmp := range primaries {
		k := "all " + cmp[0] + "/" + cmp[1]
		e := s.Estimates[k+" tokens both-pass"]
		pd := s.PassDelta[k]
		if cmp[0] == ArmB {
			switch {
			case pd[1] > 0:
				s.Verdicts[k] = fmt.Sprintf("LIFT: %+.2f pass-rate delta (95%% CI [%+.2f, %+.2f])", pd[0], pd[1], pd[2])
			case pd[2] < 0:
				s.Verdicts[k] = fmt.Sprintf("REGRESSION: %+.2f pass-rate delta (95%% CI [%+.2f, %+.2f])", pd[0], pd[1], pd[2])
			default:
				s.Verdicts[k] = fmt.Sprintf("no detectable pass-rate difference (%+.2f, 95%% CI [%+.2f, %+.2f])", pd[0], pd[1], pd[2])
			}
			continue
		}
		switch {
		case e.Tasks == 0:
			s.Verdicts[k] = "no both-pass pairs: nothing to compare"
		case e.HiAdj < 1 && pd[3] > -0.10:
			s.Verdicts[k] = fmt.Sprintf("SAVING: %.1f%% fewer tokens on both-pass pairs (Bonferroni CI %.3f–%.3f), pass-rate change %+.2f (adjusted lower bound %+.2f)", 100*e.Saving, e.LoAdj, e.HiAdj, pd[0], pd[3])
		case e.LoAdj > 1:
			s.Verdicts[k] = fmt.Sprintf("COST INCREASE: %.1f%% more tokens on both-pass pairs (Bonferroni CI %.3f–%.3f)", -100*e.Saving, e.LoAdj, e.HiAdj)
		case e.HiAdj < 1:
			s.Verdicts[k] = fmt.Sprintf("fewer tokens (Bonferroni CI %.3f–%.3f) but the pass-rate guard failed (adjusted lower bound %+.2f): no saving claimed", e.LoAdj, e.HiAdj, pd[3])
		default:
			s.Verdicts[k] = fmt.Sprintf("no detectable difference (ratio %.3f, Bonferroni CI %.3f–%.3f)", e.Ratio, e.LoAdj, e.HiAdj)
		}
		if tuned != nil && strings.HasPrefix(s.Verdicts[k], "SAVING") {
			cmpKey := cmp[0] + "/" + cmp[1] + " tokens both-pass"
			a, b := s.Estimates["tuned "+cmpKey], s.Estimates["held-out "+cmpKey]
			if a.Tasks > 0 && b.Tasks > 0 && (a.Ratio-1)*(b.Ratio-1) < 0 {
				s.Verdicts[k] = fmt.Sprintf("no saving claimed: the tuned tasks (ratio %.3f) and the held-out tasks (ratio %.3f) point in opposite directions", a.Ratio, b.Ratio)
			}
		}
	}
	return s
}

func taskStats(rows []Row) []TaskStat {
	by := map[string][]Row{}
	for _, r := range rows {
		by[r.Task] = append(by[r.Task], r)
	}
	ids := make([]string, 0, len(by))
	for id := range by {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	var out []TaskStat
	for _, id := range ids {
		rs := by[id]
		ts := TaskStat{Task: id, Stratum: rs[0].Stratum, Arms: map[string]ArmStat{}, BothPass: map[string]BothPass{}}
		tok := map[string][]float64{}
		unc := map[string][]float64{}
		cost := map[string][]float64{}
		wall := map[string][]float64{}
		scores := map[string][]float64{}
		cls := map[string][4][]float64{}
		pass := map[string]float64{}
		pair := map[int]map[string]Row{} // rep -> arm -> the last valid row
		for _, r := range rs {
			a := ts.Arms[r.Arm]
			isFatalVerify := r.Verify != nil && (r.Verify.FatalCrash || r.Verify.Verdict == "error")
			if isFatalVerify {
				a.FatalCrashes++
			}
			if !r.Valid {
				a.Invalid++
				if isFatalVerify {
					// Fatal verifier crashes count as non-passes in the pass-rate
					// denominator so crashes cannot inflate Arm B's pass rate.
					a.Graded++
					scores[r.Arm] = append(scores[r.Arm], 0)
				}
				ts.Arms[r.Arm] = a
				continue
			}
			if pair[r.Rep] == nil {
				pair[r.Rep] = map[string]Row{}
			}
			pair[r.Rep][r.Arm] = r
			a.Graded++
			if r.Grade.Pass {
				pass[r.Arm]++
			}
			sc := r.Grade.Score
			if sc == 0 && r.Grade.Pass {
				sc = 1
			}
			scores[r.Arm] = append(scores[r.Arm], sc)
			if r.WallS > 0 {
				wall[r.Arm] = append(wall[r.Arm], r.WallS)
			}
			if r.Exercise == "exercised" {
				a.Exercised++
			}
			if r.Censored {
				a.Censored++
				ts.Arms[r.Arm] = a
				continue
			}
			m := r.Metrics
			c4 := [4]float64{float64(m.InputTokens), float64(m.CacheReadTokens), float64(m.CacheWriteTokens), float64(m.OutputTokens)}
			tok[r.Arm] = append(tok[r.Arm], float64(m.TotalTokens))
			unc[r.Arm] = append(unc[r.Arm], c4[0]+c4[2]+c4[3])
			cost[r.Arm] = append(cost[r.Arm], m.CostUSD)
			cc := cls[r.Arm]
			for i := range c4 {
				cc[i] = append(cc[i], c4[i])
			}
			cls[r.Arm] = cc
			ts.Arms[r.Arm] = a
		}
		for arm, a := range ts.Arms {
			a.Runs = len(tok[arm])
			a.Tokens, a.Uncached, a.Cost, a.CV = mean(tok[arm]), mean(unc[arm]), mean(cost[arm]), cvOf(tok[arm])
			a.MeanWallS, a.MedianWallS = mean(wall[arm]), median(wall[arm])
			a.MeanScore = mean(scores[arm])
			for i := range a.Class {
				a.Class[i] = mean(cls[arm][i])
			}
			if a.Graded > 0 {
				a.Pass = pass[arm] / float64(a.Graded)
			}
			ts.Arms[arm] = a
		}
		for _, cmp := range comparisons {
			x, y := cmp[0], cmp[1]
			var b BothPass
			var tx, ty, cx, cy []float64
			for _, p := range pair {
				rx, okx := p[x]
				ry, oky := p[y]
				if okx && oky && rx.Grade.Pass && ry.Grade.Pass && !rx.Censored && !ry.Censored {
					tx = append(tx, float64(rx.Metrics.TotalTokens))
					ty = append(ty, float64(ry.Metrics.TotalTokens))
					cx = append(cx, rx.Metrics.CostUSD)
					cy = append(cy, ry.Metrics.CostUSD)
				}
			}
			b.Pairs = len(tx)
			b.MeanTokX, b.MeanTokY, b.MeanCostX, b.MeanCostY = mean(tx), mean(ty), mean(cx), mean(cy)
			ts.BothPass[x+"/"+y] = b
		}
		out = append(out, ts)
	}
	return out
}

// bootstrap resamples tasks (B = 10,000, fixed seed) and returns the sorted
// statistic draws.
func bootstrap(vals []float64, stream uint64, stat func([]float64) float64) []float64 {
	rng := rand.New(rand.NewPCG(20261128, stream))
	const B = 10000
	boot := make([]float64, B)
	draw := make([]float64, len(vals))
	for i := range boot {
		for j := range draw {
			draw[j] = vals[rng.IntN(len(vals))]
		}
		boot[i] = stat(draw)
	}
	sort.Float64s(boot)
	return boot
}

func quantile(sorted []float64, q float64) float64 {
	i := int(q * float64(len(sorted)))
	if i >= len(sorted) {
		i = len(sorted) - 1
	}
	if i < 0 {
		i = 0
	}
	return sorted[i]
}

// pooled is the geometric mean over tasks of the per-task ratio x/y.
func pooled(ts []TaskStat, get func(TaskStat) (float64, float64, bool)) Estimate {
	var logs []float64
	less := 0
	for _, t := range ts {
		x, y, ok := get(t)
		if !ok || x <= 0 || y <= 0 {
			continue
		}
		logs = append(logs, math.Log(x/y))
		if x < y {
			less++
		}
	}
	e := Estimate{Tasks: len(logs), TasksLess: less}
	if len(logs) == 0 {
		return e
	}
	e.Ratio = math.Exp(mean(logs))
	e.Saving = 1 - e.Ratio
	boot := bootstrap(logs, 1, func(d []float64) float64 { return math.Exp(mean(d)) })
	e.Lo95, e.Hi95 = quantile(boot, 0.025), quantile(boot, 0.975)
	e.LoAdj, e.HiAdj = quantile(boot, primaryAlpha/2), quantile(boot, 1-primaryAlpha/2)
	return e
}

// passDelta is the mean over tasks of pass_x - pass_y, with 95% and
// Bonferroni intervals: [est, lo95, hi95, loAdj, hiAdj].
func passDelta(ts []TaskStat, x, y string) [5]float64 {
	var ds []float64
	for _, t := range ts {
		if t.Arms[x].Graded > 0 && t.Arms[y].Graded > 0 {
			ds = append(ds, t.Arms[x].Pass-t.Arms[y].Pass)
		}
	}
	if len(ds) == 0 {
		return [5]float64{}
	}
	boot := bootstrap(ds, 2, mean)
	return [5]float64{mean(ds), quantile(boot, 0.025), quantile(boot, 0.975), quantile(boot, primaryAlpha/2), quantile(boot, 1-primaryAlpha/2)}
}

// wallDelta is the mean over tasks of mean_wall_s(x) - mean_wall_s(y), with
// 95% and Bonferroni intervals: [est, lo95, hi95, loAdj, hiAdj].
func wallDelta(ts []TaskStat, x, y string) [5]float64 {
	var ds []float64
	for _, t := range ts {
		if t.Arms[x].MeanWallS > 0 && t.Arms[y].MeanWallS > 0 {
			ds = append(ds, t.Arms[x].MeanWallS-t.Arms[y].MeanWallS)
		}
	}
	if len(ds) == 0 {
		return [5]float64{}
	}
	boot := bootstrap(ds, 3, mean)
	return [5]float64{mean(ds), quantile(boot, 0.025), quantile(boot, 0.975), quantile(boot, primaryAlpha/2), quantile(boot, 1-primaryAlpha/2)}
}

// computeVerdictCalibration aggregates Arm B verdict precision, recall,
// decisive accuracy, calibration including incomplete, incomplete rate, and
// fatal CLI crash count.
func computeVerdictCalibration(rows []Row) *VerdictCalibration {
	var cal VerdictCalibration
	seen := false
	for _, r := range rows {
		if r.Verify == nil {
			continue
		}
		seen = true
		if r.Verify.FatalCrash || r.Verify.Verdict == "error" || !r.Valid {
			if r.Verify.FatalCrash || r.Verify.Verdict == "error" {
				cal.FatalCrashes++
			}
			continue
		}
		cal.TotalNonError++
		switch r.Verify.Verdict {
		case "passed":
			cal.Passed++
			if r.Grade.Pass {
				cal.TruePositives++
			} else {
				cal.FalsePositives++
			}
		case "blocked":
			cal.Blocked++
			if !r.Grade.Pass {
				cal.TrueNegatives++
			} else {
				cal.FalseNegatives++
			}
		case "incomplete":
			cal.Incomplete++
			if !r.Grade.Pass {
				cal.IncompleteCautious++
			} else {
				cal.IncompleteUnder++
			}
		}
	}
	if !seen {
		return nil
	}
	if d := cal.TruePositives + cal.FalsePositives; d > 0 {
		cal.Precision = float64(cal.TruePositives) / float64(d)
	}
	if d := cal.TrueNegatives + cal.FalsePositives; d > 0 {
		cal.DefectRecall = float64(cal.TrueNegatives) / float64(d)
		cal.Recall = cal.DefectRecall
	}
	if d := cal.TruePositives + cal.FalsePositives + cal.TrueNegatives + cal.FalseNegatives; d > 0 {
		cal.DecisiveAccuracy = float64(cal.TruePositives+cal.TrueNegatives) / float64(d)
	}
	if cal.TotalNonError > 0 {
		cal.CalibrationInclInc = float64(cal.TruePositives+cal.TrueNegatives+cal.IncompleteCautious) / float64(cal.TotalNonError)
		cal.IncompleteRate = float64(cal.Incomplete) / float64(cal.TotalNonError)
	}
	return &cal
}

// armOverviews aggregates per-arm pass rate, wall time, cost, tokens, and
// fatal crashes across all rows.
func armOverviews(rows []Row) map[string]ArmOverview {
	out := map[string]ArmOverview{}
	walls := map[string][]float64{}
	costs := map[string][]float64{}
	toks := map[string][]float64{}
	scores := map[string][]float64{}
	passes := map[string]int{}
	for _, r := range rows {
		o := out[r.Arm]
		isFatalVerify := r.Verify != nil && (r.Verify.FatalCrash || r.Verify.Verdict == "error")
		if isFatalVerify {
			o.FatalCrashes++
		}
		if !r.Valid {
			o.Invalid++
			if isFatalVerify {
				o.Graded++
				scores[r.Arm] = append(scores[r.Arm], 0)
			}
			out[r.Arm] = o
			continue
		}
		o.Graded++
		if r.Grade.Pass {
			passes[r.Arm]++
		}
		sc := r.Grade.Score
		if sc == 0 && r.Grade.Pass {
			sc = 1
		}
		scores[r.Arm] = append(scores[r.Arm], sc)
		if r.WallS > 0 {
			walls[r.Arm] = append(walls[r.Arm], r.WallS)
		}
		if !r.Censored {
			o.Runs++
			costs[r.Arm] = append(costs[r.Arm], r.Metrics.CostUSD)
			toks[r.Arm] = append(toks[r.Arm], float64(r.Metrics.TotalTokens))
		}
		out[r.Arm] = o
	}
	for arm, o := range out {
		if o.Graded > 0 {
			o.PassRate = float64(passes[arm]) / float64(o.Graded)
		}
		o.MeanScore = mean(scores[arm])
		o.MeanWallS = mean(walls[arm])
		o.MedianWallS = median(walls[arm])
		o.MeanCostUSD = mean(costs[arm])
		o.MeanTokens = mean(toks[arm])
		out[arm] = o
	}
	return out
}

func median(xs []float64) float64 {
	if len(xs) == 0 {
		return 0
	}
	s := append([]float64(nil), xs...)
	sort.Float64s(s)
	m := len(s) / 2
	if len(s)%2 == 0 {
		return (s[m-1] + s[m]) / 2
	}
	return s[m]
}

func mean(xs []float64) float64 {
	if len(xs) == 0 {
		return 0
	}
	s := 0.0
	for _, x := range xs {
		s += x
	}
	return s / float64(len(xs))
}

func cvOf(xs []float64) float64 {
	if len(xs) < 2 {
		return 0
	}
	m := mean(xs)
	s := 0.0
	for _, x := range xs {
		s += (x - m) * (x - m)
	}
	return math.Sqrt(s/float64(len(xs)-1)) / m
}

func sortedKeys[V any](m map[string]V) []string {
	k := make([]string, 0, len(m))
	for x := range m {
		k = append(k, x)
	}
	sort.Strings(k)
	return k
}

// leaveOneRepoOut recomputes each primary comparison (tokens, both-pass pairs,
// all strata) without one repository's tasks at a time.
func leaveOneRepoOut(stats []TaskStat, repoOf map[string]string) map[string]Estimate {
	repos := map[string]bool{}
	for _, t := range stats {
		repos[repoOf[t.Task]] = true
	}
	out := map[string]Estimate{}
	for _, cmp := range primaryComparisons(stats) {
		k := cmp[0] + "/" + cmp[1]
		for repo := range repos {
			var sub []TaskStat
			for _, t := range stats {
				if repoOf[t.Task] != repo {
					sub = append(sub, t)
				}
			}
			if len(sub) == 0 {
				continue
			}
			out[k+" without "+repo] = pooled(sub, func(t TaskStat) (float64, float64, bool) {
				b := t.BothPass[k]
				return b.MeanTokX, b.MeanTokY, b.Pairs > 0
			})
		}
	}
	return out
}

// leaveOneRepoOutPassDelta recomputes the paired pass-rate delta and 95% CI
// for each primary comparison leaving out one repository's tasks at a time.
func leaveOneRepoOutPassDelta(stats []TaskStat, repoOf map[string]string) map[string][5]float64 {
	repos := map[string]bool{}
	for _, t := range stats {
		if r := repoOf[t.Task]; r != "" {
			repos[r] = true
		}
	}
	out := map[string][5]float64{}
	for _, cmp := range primaryComparisons(stats) {
		k := cmp[0] + "/" + cmp[1]
		for repo := range repos {
			var sub []TaskStat
			for _, t := range stats {
				if repoOf[t.Task] != repo {
					sub = append(sub, t)
				}
			}
			if len(sub) == 0 {
				continue
			}
			out[k+" without "+repo] = passDelta(sub, cmp[0], cmp[1])
		}
	}
	return out
}

func report(s Summary) string {
	var b strings.Builder
	fmt.Fprintf(&b, "# Agent token study: %s\n\nSpent (ledger, all tags): $%.2f\n\n## Verdicts (preregistered primaries)\n\n", s.Tag, s.SpentUSD)
	for _, k := range sortedKeys(s.Verdicts) {
		fmt.Fprintf(&b, "- **%s**: %s\n", k, s.Verdicts[k])
	}
	b.WriteString("\n## Was DevCouncil used? (runs that called it / valid runs)\n\n")
	for _, k := range sortedKeys(s.Exercise) {
		if treated(k) {
			e := s.Exercise[k]
			fmt.Fprintf(&b, "- arm %s: %d / %d\n", k, e[0], e[1])
		}
	}
	b.WriteString("\n## Runs per arm\n\n| arm | graded (valid) | pass rate | mean wall (s) | median wall (s) | mean cost | fatal crashes | censored | invalid |\n|---|---|---|---|---|---|---|---|---|\n")
	for _, k := range sortedKeys(s.ArmTotals) {
		n := s.ArmTotals[k]
		o := s.ArmSummary[k]
		fmt.Fprintf(&b, "| %s | %d | %.2f | %.1f | %.1f | $%.3f | %d | %d | %d |\n", k, n[0], o.PassRate, o.MeanWallS, o.MedianWallS, o.MeanCostUSD, o.FatalCrashes, n[1], n[2])
	}
	if s.Calibration != nil {
		c := s.Calibration
		b.WriteString("\n## Arm B verdict calibration\n\n")
		fmt.Fprintf(&b, "- **Non-error verdicts:** %d (passed=%d, blocked=%d, incomplete=%d)\n", c.TotalNonError, c.Passed, c.Blocked, c.Incomplete)
		fmt.Fprintf(&b, "- **Fatal CLI crashes:** %d\n", c.FatalCrashes)
		fmt.Fprintf(&b, "- **Precision (passed & actually passed):** %.1f%% (%d/%d)\n", 100*c.Precision, c.TruePositives, c.TruePositives+c.FalsePositives)
		fmt.Fprintf(&b, "- **Recall (blocked & actually failed):** %.1f%% (%d/%d)\n", 100*c.Recall, c.TrueNegatives, c.TrueNegatives+c.FalseNegatives)
		fmt.Fprintf(&b, "- **Decisive accuracy:** %.1f%%\n", 100*c.DecisiveAccuracy)
		fmt.Fprintf(&b, "- **Calibration incl. incomplete:** %.1f%%\n", 100*c.CalibrationInclInc)
		fmt.Fprintf(&b, "- **Incomplete rate:** %.1f%% (cautious=%d, under-credited=%d)\n", 100*c.IncompleteRate, c.IncompleteCautious, c.IncompleteUnder)
	}
	if len(s.LeaveOneRepoOutPassDelta) > 0 {
		b.WriteString("\n## Leave one repository out (pass-rate delta)\n\n| comparison | delta | 95% CI | Bonferroni CI |\n|---|---|---|---|\n")
		for _, k := range sortedKeys(s.LeaveOneRepoOutPassDelta) {
			d := s.LeaveOneRepoOutPassDelta[k]
			fmt.Fprintf(&b, "| %s | %+.2f | [%+.2f, %+.2f] | [%+.2f, %+.2f] |\n", k, d[0], d[1], d[2], d[3], d[4])
		}
	}
	if len(s.LeaveOneRepoOut) > 0 {
		b.WriteString("\n## Leave one repository out (primary: tokens, both-pass pairs)\n\n| estimate | tasks | ratio | 95% CI | Bonferroni CI |\n|---|---|---|---|---|\n")
		for _, k := range sortedKeys(s.LeaveOneRepoOut) {
			e := s.LeaveOneRepoOut[k]
			fmt.Fprintf(&b, "| %s | %d | %.3f | [%.3f, %.3f] | [%.3f, %.3f] |\n", k, e.Tasks, e.Ratio, e.Lo95, e.Hi95, e.LoAdj, e.HiAdj)
		}
	}
	b.WriteString("\n## Pooled ratios (geometric mean over tasks; task bootstrap)\n\n| estimate | tasks | ratio | 95% CI | Bonferroni CI | saving | tasks lower |\n|---|---|---|---|---|---|---|\n")
	for _, k := range sortedKeys(s.Estimates) {
		e := s.Estimates[k]
		fmt.Fprintf(&b, "| %s | %d | %.3f | [%.3f, %.3f] | [%.3f, %.3f] | %.1f%% | %d |\n", k, e.Tasks, e.Ratio, e.Lo95, e.Hi95, e.LoAdj, e.HiAdj, 100*e.Saving, e.TasksLess)
	}
	b.WriteString("\n## Pass rate difference (mean over tasks)\n\n| comparison | delta | 95% CI | Bonferroni CI |\n|---|---|---|---|\n")
	for _, k := range sortedKeys(s.PassDelta) {
		d := s.PassDelta[k]
		fmt.Fprintf(&b, "| %s | %+.2f | [%+.2f, %+.2f] | [%+.2f, %+.2f] |\n", k, d[0], d[1], d[2], d[3], d[4])
	}
	b.WriteString("\n## Wall-clock difference (mean over tasks, seconds)\n\n| comparison | delta (s) | 95% CI | Bonferroni CI |\n|---|---|---|---|\n")
	for _, k := range sortedKeys(s.WallDelta) {
		d := s.WallDelta[k]
		fmt.Fprintf(&b, "| %s | %+.1f | [%+.1f, %+.1f] | [%+.1f, %+.1f] |\n", k, d[0], d[1], d[2], d[3], d[4])
	}
	b.WriteString("\n## Per task and arm\n\n| task | stratum | arm | runs | pass | mean wall (s) | mean tokens | uncached | mean cost | CV | used DC | fatal crashes | censored | invalid | input / cache read / cache write / output |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n")
	for _, t := range s.Tasks {
		for _, arm := range sortedKeys(t.Arms) {
			a := t.Arms[arm]
			fmt.Fprintf(&b, "| %s | %s | %s | %d | %.2f | %.1f | %.0f | %.0f | $%.3f | %.2f | %d | %d | %d | %d | %.0f / %.0f / %.0f / %.0f |\n",
				t.Task, t.Stratum, arm, a.Runs, a.Pass, a.MeanWallS, a.Tokens, a.Uncached, a.Cost, a.CV, a.Exercised, a.FatalCrashes, a.Censored, a.Invalid, a.Class[0], a.Class[1], a.Class[2], a.Class[3])
		}
	}
	return b.String()
}

// regradeAnswers grades every valid answer-graded row again, from the answer
// it recorded, against the key in the task file now loaded. A key audited
// after a run started (an entry or alias added from source) then applies to
// every row alike rather than only to rows run after the change. Edit rows
// are graded by tests on the tree the run left, which no longer exists, and
// keep their grade. Each changed grade is printed, so a regrade is never
// silent.
func regradeAnswers(c *config, rows []Row, tasks []Task) error {
	byID := make(map[string]Task, len(tasks))
	for _, t := range tasks {
		byID[t.ID] = t
	}
	changed := 0
	for i := range rows {
		r := &rows[i]
		t, ok := byID[r.Task]
		if !ok || !r.Valid || t.Kind == "edit" {
			continue
		}
		g := c.grade(t, "", r.Metrics.FinalText)
		if g != r.Grade {
			changed++
			fmt.Fprintf(os.Stderr, "regraded %s rep %d %s: pass %t -> %t (%s)\n", r.Task, r.Rep, r.Arm, r.Grade.Pass, g.Pass, g.Detail)
			r.Grade = g
		}
	}
	fmt.Fprintf(os.Stderr, "regraded %d row(s) against the current keys\n", changed)
	return nil
}
