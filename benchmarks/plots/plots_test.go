package main

import (
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

func TestParseLabel(t *testing.T) {
	cases := []struct {
		label                     string
		stage, repo, tool, target string
		ok                        bool
	}{
		{"cold-devmap-1", "cold", "", "devmap", "", true},
		{"cold-DevCouncil-devmap-2", "cold", "DevCouncil", "devmap", "", true},
		{"callers-cbm-db_size_gate_bytes-3", "callers", "", "cbm", "db_size_gate_bytes", true},
		{"touch-scholarlm-gitnexus-1", "touch", "scholarlm", "gitnexus", "", true},
		{"pilot-unknowntool", "", "", "", "", false},
	}
	for _, c := range cases {
		m, ok := parseLabel(c.label)
		if ok != c.ok || (ok && (m.Stage != c.stage || m.Repo != c.repo || m.Tool != c.tool || m.Target != c.target)) {
			t.Errorf("parseLabel(%q) = %+v, %v", c.label, m, ok)
		}
	}
}

func TestStat(t *testing.T) {
	if c := stat([]float64{3, 1, 2}); c.V != 1 || c.Med != 2 || c.Max != 3 {
		t.Errorf("odd: %+v", c)
	}
	if c := stat([]float64{4, 1, 3, 2}); c.V != 1 || c.Med != 2.5 || c.Max != 4 {
		t.Errorf("even: %+v", c)
	}
	if stat(nil).has() {
		t.Error("empty samples must be absent, not zero")
	}
}

// A synthetic or foreign corpus must never enter the DevCouncil history.
func TestSplitMapKeepsOnlyRealDevCouncilRuns(t *testing.T) {
	pts := []MapPoint{
		{Name: "a", Repo: "DevCouncil"},
		{Name: "b", Repo: "scholarlm"},
		{Name: "c", Repo: "DevCouncil", Synthetic: true},
		{Name: "d", Repo: "synthetic-2000", Synthetic: true},
	}
	hist, other := splitMap(pts)
	if len(hist) != 1 || hist[0].Name != "a" {
		t.Errorf("history = %+v", hist)
	}
	if len(other) != 3 {
		t.Errorf("other = %+v", other)
	}
}

func TestScoredRuns(t *testing.T) {
	run := func(name string, score map[string]float64) EffRun { return EffRun{Name: name, Score: score} }
	got := scoredRuns([]EffRun{
		run("both", map[string]float64{"A": 0.5, "B": 0.7}),
		run("zero", map[string]float64{"A": 0, "B": 0}),
		run("b-only", map[string]float64{"B": 1}),
		run("a-zero-b-not", map[string]float64{"A": 0, "B": 0.2}),
	})
	var names []string
	for _, r := range got {
		names = append(names, r.Name)
	}
	if strings.Join(names, ",") != "both,a-zero-b-not" {
		t.Errorf("kept %v", names)
	}
}

func TestBarChartRendersCleanSVG(t *testing.T) {
	for _, log := range []bool{false, true} {
		svg := barChart(BarOpts{
			Title: "t & <u>", Groups: []string{"g1", "g2"}, Series: []Series{{"a", "#111111"}, {"b", "#222222"}},
			Cells: [][]Cell{{{1, 2, 3}, single(0.5)}, {missing(), {10, 12, 40}}}, Log: log, Labels: true,
		})
		for _, bad := range []string{"NaN", "Inf", "<u>"} {
			if strings.Contains(svg, bad) {
				t.Errorf("log=%v: output contains %q", log, bad)
			}
		}
		if !strings.HasSuffix(strings.TrimSpace(svg), "</svg>") {
			t.Errorf("log=%v: unterminated svg", log)
		}
		if !strings.Contains(svg, `class="bg"`) || !strings.Contains(svg, "prefers-color-scheme: dark") {
			t.Errorf("log=%v: a standalone chart needs its own themed background", log)
		}
		if got := strings.Count(svg, "<rect") - 3; got != 3 { // background and two legend swatches; one cell is absent
			t.Errorf("log=%v: %d bars, want 3", log, got)
		}
	}
}

// Rotated labels are end-anchored, so a long label under the first group
// reaches left of the axis and used to be clipped.
func TestLabelPadWidensChartForLongLabels(t *testing.T) {
	if p := labelPad([]string{"a", "b"}, 400); p != 0 {
		t.Errorf("short labels need no pad, got %d", p)
	}
	long := "09-02 17:39 · scholarlm (3674 files)"
	if p := labelPad([]string{long, "b", "c", "d"}, 220); p <= 0 {
		t.Errorf("long first label must pad, got %d", p)
	}
	pad := labelPad([]string{long, "b", "c", "d"}, 220)
	svg := barChart(BarOpts{Groups: []string{long, "b", "c", "d"}, Series: []Series{{"s", "#111111"}}, Cells: [][]Cell{{single(1)}, {single(1)}, {single(1)}, {single(1)}}})
	if !strings.Contains(svg, `viewBox="0 0 `+strconv.Itoa(chartW+pad)+" ") {
		t.Errorf("viewBox must grow by %d: %.120s", pad, svg)
	}
}

// The same rotation hangs a long label below the axis; the chart must be tall
// enough to hold it or the label is cut off at the bottom.
func TestLabelDropGrowsChartHeight(t *testing.T) {
	short, long := []string{"cold", "warm"}, []string{"09-02 17:39 · scholarlm (3674 files)", "b"}
	if labelDrop(long) <= labelDrop(short) {
		t.Fatalf("drop long %d <= short %d", labelDrop(long), labelDrop(short))
	}
	h := strconv.Itoa(marginT + plotH + labelDrop(long))
	svg := barChart(BarOpts{Groups: long, Series: []Series{{"s", "#111111"}}, Cells: [][]Cell{{single(1)}, {single(1)}}})
	if !strings.Contains(svg, ` `+h+`" width=`) {
		t.Errorf("chart height must be %s: %.160s", h, svg)
	}
}

func TestLogAxisPlacesHigherValuesHigher(t *testing.T) {
	a := newAxis(true, 0.01, 100, 0)
	if !(a.y(1) < a.y(0.1) && a.y(0.1) < a.y(0.01)) {
		t.Errorf("log axis not monotonic: %v %v %v", a.y(1), a.y(0.1), a.y(0.01))
	}
	if math.Abs((a.y(0.1)-a.y(1))-(a.y(1)-a.y(10))) > 1e-6 {
		t.Error("decades must be equally spaced")
	}
}

func TestLineChartBreaksAtGaps(t *testing.T) {
	svg := lineChart(LineOpts{XLabels: []string{"a", "b", "c"}, Series: []Series{{"s", "#111111"}}, Vals: [][]float64{{1, math.NaN(), 3}}})
	if strings.Contains(svg, "NaN") || strings.Count(svg, "M") < 2 {
		t.Errorf("a NaN must lift the pen, not draw a segment: %s", svg)
	}
}

// Every committed result must load and render; a schema drift fails here
// instead of silently dropping a chart.
func TestRunAgainstCommittedResults(t *testing.T) {
	root := filepath.Join("..", "..")
	if _, err := os.Stat(filepath.Join(root, "benchmarks", "results")); err != nil {
		t.Skip("no committed results in this checkout")
	}
	out := t.TempDir()
	if err := run(root, out); err != nil {
		t.Fatal(err)
	}
	files, err := filepath.Glob(filepath.Join(out, "*.svg"))
	if err != nil || len(files) < 20 {
		t.Fatalf("%d charts, err %v", len(files), err)
	}
	for _, f := range files {
		raw, err := os.ReadFile(f)
		if err != nil {
			t.Fatal(err)
		}
		s := string(raw)
		if !strings.HasSuffix(strings.TrimSpace(s), "</svg>") || strings.Contains(s, "NaN") || strings.Contains(s, "Inf") {
			t.Errorf("%s malformed", filepath.Base(f))
		}
		if strings.HasPrefix(filepath.Base(f), "effectiveness-") && !strings.Contains(s, "Legacy Python-CLI (archived)") {
			t.Errorf("%s must be clearly labelled as Legacy Python-CLI (archived)", filepath.Base(f))
		}
	}
}

func TestNativeABCChartsSeparateFromLegacyAndRenderCleanSVG(t *testing.T) {
	root := t.TempDir()
	resDir := filepath.Join(root, "benchmarks", "results")
	nativeDir := filepath.Join(resDir, "native-abc-sample")
	if err := os.MkdirAll(nativeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	// Plant one legacy Python-CLI file and one completed native A/B/C summary.
	legacy := `{"archived_historical_python_cli":true,"records":[{"task":"median","arms":{"A":{"seconds":10,"fraction":0.5},"B":{"seconds":50,"fraction":1.0,"verdict":"passed","cost_usd":1.0}}}]}`
	if err := os.WriteFile(filepath.Join(resDir, "20260706T182554Z.json"), []byte(legacy), 0o644); err != nil {
		t.Fatal(err)
	}
	native := `{
		"tag": "native-abc-sample",
		"repeats": 3,
		"arms": ["A", "B", "C"],
		"arm_summary": {
			"A": {"runs": 9, "graded": 9, "pass_rate": 0.56, "mean_wall_s": 32.0, "median_wall_s": 30.0, "mean_cost_usd": 0.45, "fatal_crashes": 0},
			"B": {"runs": 9, "graded": 9, "pass_rate": 0.89, "mean_wall_s": 48.0, "median_wall_s": 46.0, "mean_cost_usd": 0.72, "fatal_crashes": 0},
			"C": {"runs": 9, "graded": 9, "pass_rate": 0.67, "mean_wall_s": 36.0, "median_wall_s": 35.0, "mean_cost_usd": 0.52, "fatal_crashes": 0}
		},
		"verdict_calibration": {
			"total_non_error": 9,
			"passed": 7,
			"blocked": 1,
			"incomplete": 1,
			"fatal_crashes": 0,
			"precision": 1.0,
			"recall": 1.0,
			"decisive_accuracy": 1.0,
			"calibration_incl_incomplete": 0.889,
			"incomplete_rate": 0.111
		}
	}`
	if err := os.WriteFile(filepath.Join(nativeDir, "summary.json"), []byte(native), 0o644); err != nil {
		t.Fatal(err)
	}

	effRuns, err := loadEffectiveness(root)
	if err != nil || len(effRuns) != 1 {
		t.Fatalf("loadEffectiveness: len=%d err=%v", len(effRuns), err)
	}
	nativeRuns, err := loadNativeABC(root)
	if err != nil || len(nativeRuns) != 1 || !nativeRuns[0].Completed() {
		t.Fatalf("loadNativeABC: %+v err=%v", nativeRuns, err)
	}
	partial := NativeABCSummary{
		Tag:     "native-abc-partial",
		Repeats: 3,
		Arms:    []string{"A", "B", "C"},
		ArmSummary: map[string]NativeArmOverview{
			"A": {Runs: 3, Graded: 3},
			"B": {Runs: 1, Graded: 1},
		},
	}
	if partial.Completed() {
		t.Fatalf("partial native study must not be marked Completed")
	}

	out := t.TempDir()
	w := &writer{dir: out}
	if err := effectiveness(root, w); err != nil {
		t.Fatal(err)
	}
	if err := nativeEffectiveness(root, w); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{
		"effectiveness-score.svg",
		"native-abc-pass-rate.svg",
		"native-abc-wall-time.svg",
		"native-abc-cost.svg",
		"native-abc-verdict-calibration.svg",
	} {
		raw, err := os.ReadFile(filepath.Join(out, name))
		if err != nil {
			t.Fatalf("missing chart %s: %v", name, err)
		}
		s := string(raw)
		if !strings.HasSuffix(strings.TrimSpace(s), "</svg>") || strings.Contains(s, "NaN") || strings.Contains(s, "Inf") {
			t.Errorf("%s malformed", name)
		}
		if strings.HasPrefix(name, "native-abc-") && strings.Contains(s, "Legacy Python-CLI") {
			t.Errorf("native chart %s must not be labelled legacy", name)
		}
	}
}
