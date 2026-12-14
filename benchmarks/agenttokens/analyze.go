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

// Comparisons, x over y. The first two are the preregistered primaries and
// share alpha 0.05 (Bonferroni: each is claimed on its 97.5% interval); P/D is
// secondary and answers whether the plugin adds anything over the quickstart.
// comparisons, primaries first: the agent build installed the documented
// two ways (E: quickstart, F: with the plugin) against vanilla. Then the base
// build's plugin install (the "before"), the improvement F/P, the base
// quickstart, and the native verification-gate arms (A: advisory, G: enforce)
// against vanilla, DevMap-only baselines, and each other. A comparison whose
// arms have no data is skipped.
var comparisons = [][2]string{
	{ArmE, ArmV}, {ArmF, ArmV}, {ArmP, ArmV}, {ArmF, ArmP}, {ArmD, ArmV}, {ArmE, ArmD},
	{ArmA, ArmV}, {ArmG, ArmV}, {ArmA, ArmD}, {ArmG, ArmD}, {ArmA, ArmF}, {ArmG, ArmF}, {ArmG, ArmA},
}

var gateLOROComparisons = [][2]string{{ArmA, ArmV}, {ArmG, ArmV}, {ArmG, ArmA}}

const primaryAlpha = 0.05 / 2

// ArmStat is one arm's summary on one task.
type ArmStat struct {
	Runs              int        `json:"runs"`   // valid, uncensored: the token and cost means
	Graded            int        `json:"graded"` // valid, censored included: the pass rate
	Pass              float64    `json:"pass_rate"`
	RegressionChecked int        `json:"regression_checked,omitempty"`
	RegressionRate    float64    `json:"regression_rate,omitempty"`
	Tokens            float64    `json:"mean_tokens"`
	Uncached          float64    `json:"mean_uncached_tokens"`
	Cost              float64    `json:"mean_cost_usd"`
	WallS             float64    `json:"mean_wall_s"`
	Class             [4]float64 `json:"mean_class"` // input, cache read, cache write, output
	CV                float64    `json:"cv_tokens"`
	Exercised         int        `json:"exercised"` // runs that called DevCouncil (treated arms)
	VerifyCalls       float64    `json:"mean_verify_calls,omitempty"`
	StopgateCalls     float64    `json:"mean_stopgate_calls,omitempty"`
	GateBlocks        float64    `json:"mean_gate_blocks,omitempty"`
	BlockingGaps      float64    `json:"mean_blocking_gaps,omitempty"`
	RepairTurns       float64    `json:"mean_repair_turns,omitempty"`
	Censored          int        `json:"censored"`
	Invalid           int        `json:"invalid"`
}

// GateArmSummary aggregates verification-gate telemetry across all valid runs
// of a gate arm.
type GateArmSummary struct {
	Mode              string `json:"mode"`
	Graded            int    `json:"graded"`
	Exercised         int    `json:"exercised"`
	VerifyCalls       int    `json:"verify_calls"`
	StopgateCalls     int    `json:"stopgate_calls"`
	GateBlocks        int    `json:"gate_blocks"`
	BlockingGaps      int    `json:"blocking_gaps"`
	RepairTurns       int    `json:"repair_turns"`
	Censored          int    `json:"censored"`
	RegressionChecked int    `json:"regression_checked,omitempty"`
	Regressions       int    `json:"regressions,omitempty"`
}

type TaskStat struct {
	Task    string             `json:"task"`
	Stratum string             `json:"stratum"`
	Arms    map[string]ArmStat `json:"arms"`
	// BothPass[x+"/"+y] holds, over (rep) pairs where both arms passed and
	// neither was censored, the mean tokens, cost and wall time of x and of y.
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
	MeanWallX    float64 `json:"mean_wall_s_x,omitempty"`
	MeanWallY    float64 `json:"mean_wall_s_y,omitempty"`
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
	Tag             string                    `json:"tag"`
	Tasks           []TaskStat                `json:"tasks"`
	Estimates       map[string]Estimate       `json:"estimates"`
	PassDelta       map[string][5]float64     `json:"pass_rate_delta"`                 // est, lo95, hi95, loAdj, hiAdj
	RegressionDelta map[string][5]float64     `json:"regression_rate_delta,omitempty"` // est, lo95, hi95, loAdj, hiAdj
	Exercise        map[string][2]int         `json:"exercise"`                        // arm -> exercised, valid runs
	GateSummary     map[string]GateArmSummary `json:"gate_summary,omitempty"`
	ArmTotals       map[string][3]int         `json:"arm_totals"` // arm -> graded (valid), censored, invalid
	// LeaveOneRepoOut is the primary estimate recomputed without each
	// repository's tasks, so one repository cannot carry the headline unseen.
	LeaveOneRepoOut map[string]Estimate `json:"leave_one_repo_out"`
	Verdicts        map[string]string   `json:"verdicts"`
	SpentUSD        float64             `json:"spent_usd"`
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
		Tag:             tag,
		Tasks:           stats,
		Estimates:       map[string]Estimate{},
		PassDelta:       map[string][5]float64{},
		RegressionDelta: map[string][5]float64{},
		Exercise:        map[string][2]int{},
		GateSummary:     map[string]GateArmSummary{},
		ArmTotals:       map[string][3]int{},
		Verdicts:        map[string]string{},
	}
	for _, r := range rows {
		if !r.Valid || !gateArm(r.Arm) {
			continue
		}
		gs := s.GateSummary[r.Arm]
		if gs.Mode == "" {
			gs.Mode = gateModeFor(r.Arm)
		}
		gs.Graded++
		if r.Exercise == "exercised" {
			gs.Exercised++
		}
		if r.Censored {
			gs.Censored++
		}
		gs.VerifyCalls += r.Metrics.VerifyCalls
		gs.StopgateCalls += r.Metrics.StopgateCalls
		gs.GateBlocks += r.Metrics.GateBlocks
		gs.BlockingGaps += r.Metrics.BlockingGaps
		gs.RepairTurns += r.Metrics.RepairTurns
		if r.Grade.RegressionChecked {
			gs.RegressionChecked++
			if r.Grade.Regression {
				gs.Regressions++
			}
		}
		s.GateSummary[r.Arm] = gs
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
			k := name + " " + x + "/" + y
			has := func(t TaskStat) bool { return t.Arms[x].Runs > 0 && t.Arms[y].Runs > 0 }
			hasAny := false
			hasGraded := false
			for _, t := range sub {
				if has(t) {
					hasAny = true
				}
				if t.Arms[x].Graded > 0 && t.Arms[y].Graded > 0 {
					hasGraded = true
				}
			}
			// Keep the first two primaries always present for verdicts; skip
			// secondary/gate comparisons when their arms have no data.
			isPrimary := (x == ArmE && y == ArmV) || (x == ArmF && y == ArmV)
			if !isPrimary && !hasAny && !hasGraded {
				continue
			}
			s.Estimates[k+" tokens"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { return t.Arms[x].Tokens, t.Arms[y].Tokens, has(t) })
			s.Estimates[k+" uncached"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { return t.Arms[x].Uncached, t.Arms[y].Uncached, has(t) })
			s.Estimates[k+" cost"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { return t.Arms[x].Cost, t.Arms[y].Cost, has(t) })
			if wallEst := pooled(sub, func(t TaskStat) (float64, float64, bool) { return t.Arms[x].WallS, t.Arms[y].WallS, has(t) }); wallEst.Tasks > 0 {
				s.Estimates[k+" wall"] = wallEst
			}
			bp := func(t TaskStat) BothPass { return t.BothPass[x+"/"+y] }
			s.Estimates[k+" tokens both-pass"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { b := bp(t); return b.MeanTokX, b.MeanTokY, b.Pairs > 0 })
			s.Estimates[k+" cost both-pass"] = pooled(sub, func(t TaskStat) (float64, float64, bool) { b := bp(t); return b.MeanCostX, b.MeanCostY, b.Pairs > 0 })
			if wallBP := pooled(sub, func(t TaskStat) (float64, float64, bool) { b := bp(t); return b.MeanWallX, b.MeanWallY, b.Pairs > 0 }); wallBP.Tasks > 0 {
				s.Estimates[k+" wall both-pass"] = wallBP
			}
			s.PassDelta[k] = passDelta(sub, x, y)
			if rd, ok := regressionDelta(sub, x, y); ok {
				s.RegressionDelta[k] = rd
			}
		}
	}
	// The preregistered verdict for each primary comparison.
	for _, cmp := range comparisons[:2] {
		k := "all " + cmp[0] + "/" + cmp[1]
		e := s.Estimates[k+" tokens both-pass"]
		pd := s.PassDelta[k]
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
		cls := map[string][4][]float64{}
		verifyCalls := map[string][]float64{}
		stopgateCalls := map[string][]float64{}
		gateBlocks := map[string][]float64{}
		blockingGaps := map[string][]float64{}
		repairTurns := map[string][]float64{}
		pass := map[string]float64{}
		reg := map[string]float64{}
		pair := map[int]map[string]Row{} // rep -> arm -> the last valid row
		for _, r := range rs {
			a := ts.Arms[r.Arm]
			if !r.Valid {
				a.Invalid++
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
			if r.Grade.RegressionChecked {
				a.RegressionChecked++
				if r.Grade.Regression {
					reg[r.Arm]++
				}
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
			if r.WallS > 0 {
				wall[r.Arm] = append(wall[r.Arm], r.WallS)
			}
			verifyCalls[r.Arm] = append(verifyCalls[r.Arm], float64(m.VerifyCalls))
			stopgateCalls[r.Arm] = append(stopgateCalls[r.Arm], float64(m.StopgateCalls))
			gateBlocks[r.Arm] = append(gateBlocks[r.Arm], float64(m.GateBlocks))
			blockingGaps[r.Arm] = append(blockingGaps[r.Arm], float64(m.BlockingGaps))
			repairTurns[r.Arm] = append(repairTurns[r.Arm], float64(m.RepairTurns))
			cc := cls[r.Arm]
			for i := range c4 {
				cc[i] = append(cc[i], c4[i])
			}
			cls[r.Arm] = cc
			ts.Arms[r.Arm] = a
		}
		for arm, a := range ts.Arms {
			a.Runs = len(tok[arm])
			a.Tokens, a.Uncached, a.Cost, a.WallS, a.CV = mean(tok[arm]), mean(unc[arm]), mean(cost[arm]), mean(wall[arm]), cvOf(tok[arm])
			a.VerifyCalls = mean(verifyCalls[arm])
			a.StopgateCalls = mean(stopgateCalls[arm])
			a.GateBlocks = mean(gateBlocks[arm])
			a.BlockingGaps = mean(blockingGaps[arm])
			a.RepairTurns = mean(repairTurns[arm])
			for i := range a.Class {
				a.Class[i] = mean(cls[arm][i])
			}
			if a.Graded > 0 {
				a.Pass = pass[arm] / float64(a.Graded)
			}
			if a.RegressionChecked > 0 {
				a.RegressionRate = reg[arm] / float64(a.RegressionChecked)
			}
			ts.Arms[arm] = a
		}
		for _, cmp := range comparisons {
			x, y := cmp[0], cmp[1]
			var b BothPass
			var tx, ty, cx, cy, wx, wy []float64
			for _, p := range pair {
				rx, okx := p[x]
				ry, oky := p[y]
				if okx && oky && rx.Grade.Pass && ry.Grade.Pass && !rx.Censored && !ry.Censored {
					tx = append(tx, float64(rx.Metrics.TotalTokens))
					ty = append(ty, float64(ry.Metrics.TotalTokens))
					cx = append(cx, rx.Metrics.CostUSD)
					cy = append(cy, ry.Metrics.CostUSD)
					if rx.WallS > 0 && ry.WallS > 0 {
						wx = append(wx, rx.WallS)
						wy = append(wy, ry.WallS)
					}
				}
			}
			b.Pairs = len(tx)
			b.MeanTokX, b.MeanTokY, b.MeanCostX, b.MeanCostY = mean(tx), mean(ty), mean(cx), mean(cy)
			b.MeanWallX, b.MeanWallY = mean(wx), mean(wy)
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

// regressionDelta is the mean over tasks of reg_x - reg_y (negative means x
// introduced fewer existing-test regressions than y), with 95% and Bonferroni
// intervals: [est, lo95, hi95, loAdj, hiAdj].
func regressionDelta(ts []TaskStat, x, y string) ([5]float64, bool) {
	var ds []float64
	for _, t := range ts {
		if t.Arms[x].RegressionChecked > 0 && t.Arms[y].RegressionChecked > 0 {
			ds = append(ds, t.Arms[x].RegressionRate-t.Arms[y].RegressionRate)
		}
	}
	if len(ds) == 0 {
		return [5]float64{}, false
	}
	boot := bootstrap(ds, 3, mean)
	return [5]float64{mean(ds), quantile(boot, 0.025), quantile(boot, 0.975), quantile(boot, primaryAlpha/2), quantile(boot, 1-primaryAlpha/2)}, true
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

// leaveOneRepoOut recomputes each primary comparison (and any gate-arm
// comparison with both-pass data) without one repository's tasks at a time.
func leaveOneRepoOut(stats []TaskStat, repoOf map[string]string) map[string]Estimate {
	repos := map[string]bool{}
	for _, t := range stats {
		repos[repoOf[t.Task]] = true
	}
	cmps := append([][2]string{}, comparisons[:2]...)
	for _, cmp := range gateLOROComparisons {
		k := cmp[0] + "/" + cmp[1]
		for _, t := range stats {
			if t.BothPass[k].Pairs > 0 {
				cmps = append(cmps, cmp)
				break
			}
		}
	}
	out := map[string]Estimate{}
	for _, cmp := range cmps {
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
	if len(s.GateSummary) > 0 {
		b.WriteString("\n## Verification gate exercise\n\n| arm | mode | exercised / graded | verify calls | stopgate calls | gate blocks | blocking gaps | repair turns | censored | regressions |\n|---|---|---|---|---|---|---|---|---|---|\n")
		for _, k := range sortedKeys(s.GateSummary) {
			g := s.GateSummary[k]
			regStr := "n/a"
			if g.RegressionChecked > 0 {
				regStr = fmt.Sprintf("%d / %d", g.Regressions, g.RegressionChecked)
			}
			fmt.Fprintf(&b, "| %s | %s | %d / %d | %d | %d | %d | %d | %d | %d | %s |\n",
				k, g.Mode, g.Exercised, g.Graded, g.VerifyCalls, g.StopgateCalls, g.GateBlocks, g.BlockingGaps, g.RepairTurns, g.Censored, regStr)
		}
	}
	b.WriteString("\n## Runs per arm\n\n| arm | graded (valid) | censored (counted as fails, out of token means) | invalid (excluded) |\n|---|---|---|---|\n")
	for _, k := range sortedKeys(s.ArmTotals) {
		n := s.ArmTotals[k]
		fmt.Fprintf(&b, "| %s | %d | %d | %d |\n", k, n[0], n[1], n[2])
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
	if len(s.RegressionDelta) > 0 {
		b.WriteString("\n## Existing-test regression rate difference (mean over tasks)\n\n| comparison | delta | 95% CI | Bonferroni CI |\n|---|---|---|---|\n")
		for _, k := range sortedKeys(s.RegressionDelta) {
			d := s.RegressionDelta[k]
			fmt.Fprintf(&b, "| %s | %+.2f | [%+.2f, %+.2f] | [%+.2f, %+.2f] |\n", k, d[0], d[1], d[2], d[3], d[4])
		}
	}
	b.WriteString("\n## Per task and arm\n\n| task | stratum | arm | runs | pass | mean tokens | uncached | mean cost | wall s | CV | used DC | censored | invalid | input / cache read / cache write / output |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n")
	for _, t := range s.Tasks {
		for _, arm := range sortedKeys(t.Arms) {
			a := t.Arms[arm]
			fmt.Fprintf(&b, "| %s | %s | %s | %d | %.2f | %.0f | %.0f | $%.3f | %.1f | %.2f | %d | %d | %d | %.0f / %.0f / %.0f / %.0f |\n",
				t.Task, t.Stratum, arm, a.Runs, a.Pass, a.Tokens, a.Uncached, a.Cost, a.WallS, a.CV, a.Exercised, a.Censored, a.Invalid, a.Class[0], a.Class[1], a.Class[2], a.Class[3])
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
