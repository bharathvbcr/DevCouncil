package main

import (
	"encoding/json/v2"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// ErgonomicsMetric mirrors MetricSummary from benchmarks/ergonomics.
type ErgonomicsMetric struct {
	N       int        `json:"n"`
	Mean    float64    `json:"mean"`
	Median  float64    `json:"median"`
	CI95    [2]float64 `json:"ci95"`
	CILevel float64    `json:"ci_level"`
}

// ErgonomicsGroup mirrors GroupSummary from benchmarks/ergonomics.
type ErgonomicsGroup struct {
	NRuns              int              `json:"n_runs"`
	TotalBadLines      int              `json:"total_bad_lines"`
	CallsToFirstUseful ErgonomicsMetric `json:"calls_to_first_useful_answer"`
	WrongToolRate      ErgonomicsMetric `json:"wrong_tool_rate"`
	GrepFallbackRate   ErgonomicsMetric `json:"grep_fallback_rate"`
	ToolOutputTokens   ErgonomicsMetric `json:"tool_output_tokens"`
}

// ErgonomicsDelta mirrors DeltaSummary from benchmarks/ergonomics.
type ErgonomicsDelta struct {
	N            int        `json:"n"`
	Mean         float64    `json:"mean"`
	Median       float64    `json:"median"`
	CI95         [2]float64 `json:"ci95"`
	CILevel      float64    `json:"ci_level"`
	CrossesZero  bool       `json:"crosses_zero"`
	ExcludesZero bool       `json:"excludes_zero"`
	Direction    string     `json:"direction"`
}

// ErgonomicsComparison mirrors ComparisonSummary from benchmarks/ergonomics.
type ErgonomicsComparison struct {
	BaselineLabel      string          `json:"baseline_label"`
	CandidateLabel     string          `json:"candidate_label"`
	Paired             bool            `json:"paired"`
	NPairs             int             `json:"n_pairs"`
	CallsToFirstUseful ErgonomicsDelta `json:"calls_to_first_useful_answer"`
	WrongToolRate      ErgonomicsDelta `json:"wrong_tool_rate"`
	GrepFallbackRate   ErgonomicsDelta `json:"grep_fallback_rate"`
	ToolOutputTokens   ErgonomicsDelta `json:"tool_output_tokens"`
}

// ErgonomicsReport mirrors the JSON report produced by the unified ergonomics CLI.
type ErgonomicsReport struct {
	SchemaVersion string                     `json:"schema_version"`
	Format        string                     `json:"format"`
	Summary       ErgonomicsGroup            `json:"summary"`
	Arms          map[string]ErgonomicsGroup `json:"arms,omitempty"`
	Comparison    *ErgonomicsComparison      `json:"comparison,omitempty"`
}

func loadErgonomicsJSON(path string) (*ErgonomicsReport, error) {
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read ergonomics json %s: %w", path, err)
	}
	var rep ErgonomicsReport
	if err := json.Unmarshal(b, &rep); err != nil {
		return nil, fmt.Errorf("parse ergonomics json %s: %w", path, err)
	}
	return &rep, nil
}

// loadOrRunErgonomics merges a precomputed ergonomics JSON report or invokes the
// unified ergonomics CLI over results/<tag>/raw when configured. Returns (nil, nil)
// when neither flag is set, preserving backward compatibility.
func loadOrRunErgonomics(c *config) (*ErgonomicsReport, error) {
	if c.ergonomicsJSON != "" {
		return loadErgonomicsJSON(c.ergonomicsJSON)
	}
	if c.ergonomicsCLI == "" {
		return nil, nil
	}
	if (c.ergonomicsBaselineArm != "") != (c.ergonomicsCandidateArm != "") {
		return nil, fmt.Errorf("both -ergonomics-baseline-arm and -ergonomics-candidate-arm must be set together")
	}
	rawDir := filepath.Join(c.results(), "raw")
	if _, err := os.Stat(rawDir); err != nil {
		return nil, fmt.Errorf("ergonomics raw transcript dir %s: %w", rawDir, err)
	}
	outPath := filepath.Join(c.results(), "ergonomics.json")
	args := []string{"analyze", "--input", rawDir, "--format", "claude", "--json-out", outPath}
	if c.ergonomicsBaselineArm != "" && c.ergonomicsCandidateArm != "" {
		args = append(args, "--baseline-arm", c.ergonomicsBaselineArm, "--candidate-arm", c.ergonomicsCandidateArm)
	}
	if err := run("", nil, c.ergonomicsCLI, args...); err != nil {
		return nil, fmt.Errorf("run ergonomics cli: %w", err)
	}
	return loadErgonomicsJSON(outPath)
}

func renderErgonomicsMarkdown(e *ErgonomicsReport) string {
	var b strings.Builder
	b.WriteString("\n## Transcript ergonomics\n\n")
	fmt.Fprintf(&b, "Schema `%s` (%d runs, %d bad lines)\n\n", e.SchemaVersion, e.Summary.NRuns, e.Summary.TotalBadLines)
	b.WriteString("| metric | n | mean | median | 95% CI |\n|---|---:|---:|---:|---|\n")
	fmt.Fprintf(&b, "| calls_to_first_useful_answer | %d | %.2f | %.2f | [%.2f, %.2f] |\n",
		e.Summary.CallsToFirstUseful.N, e.Summary.CallsToFirstUseful.Mean, e.Summary.CallsToFirstUseful.Median,
		e.Summary.CallsToFirstUseful.CI95[0], e.Summary.CallsToFirstUseful.CI95[1])
	fmt.Fprintf(&b, "| wrong_tool_rate | %d | %.4f | %.4f | [%.4f, %.4f] |\n",
		e.Summary.WrongToolRate.N, e.Summary.WrongToolRate.Mean, e.Summary.WrongToolRate.Median,
		e.Summary.WrongToolRate.CI95[0], e.Summary.WrongToolRate.CI95[1])
	fmt.Fprintf(&b, "| grep_fallback_rate | %d | %.4f | %.4f | [%.4f, %.4f] |\n",
		e.Summary.GrepFallbackRate.N, e.Summary.GrepFallbackRate.Mean, e.Summary.GrepFallbackRate.Median,
		e.Summary.GrepFallbackRate.CI95[0], e.Summary.GrepFallbackRate.CI95[1])
	fmt.Fprintf(&b, "| tool_output_tokens | %d | %.1f | %.1f | [%.1f, %.1f] |\n",
		e.Summary.ToolOutputTokens.N, e.Summary.ToolOutputTokens.Mean, e.Summary.ToolOutputTokens.Median,
		e.Summary.ToolOutputTokens.CI95[0], e.Summary.ToolOutputTokens.CI95[1])
	if len(e.Arms) > 0 {
		b.WriteString("\n| arm | runs | calls | wrong-tool | grep-fallback | tool-output tokens |\n|---|---:|---:|---:|---:|---:|\n")
		for _, arm := range sortedKeys(e.Arms) {
			g := e.Arms[arm]
			fmt.Fprintf(&b, "| %s | %d | %.2f | %.4f | %.4f | %.1f |\n",
				arm, g.NRuns, g.CallsToFirstUseful.Mean, g.WrongToolRate.Mean, g.GrepFallbackRate.Mean, g.ToolOutputTokens.Mean)
		}
	}
	if e.Comparison != nil {
		c := e.Comparison
		mode := "paired"
		if !c.Paired {
			mode = "unpaired"
		}
		fmt.Fprintf(&b, "\n### Comparison: %s minus %s (%s, n=%d)\n\n", c.CandidateLabel, c.BaselineLabel, mode, c.NPairs)
		b.WriteString("| metric | delta mean | delta median | 95% CI | crosses zero | verdict |\n|---|---:|---:|---|---|---|\n")
		writeErgonomicsDeltaRow(&b, "calls_to_first_useful_answer", c.CallsToFirstUseful, "%.2f")
		writeErgonomicsDeltaRow(&b, "wrong_tool_rate", c.WrongToolRate, "%.4f")
		writeErgonomicsDeltaRow(&b, "grep_fallback_rate", c.GrepFallbackRate, "%.4f")
		writeErgonomicsDeltaRow(&b, "tool_output_tokens", c.ToolOutputTokens, "%.1f")
	}
	return b.String()
}

func writeErgonomicsDeltaRow(b *strings.Builder, name string, d ErgonomicsDelta, numFmt string) {
	fmt.Fprintf(b, "| %s | "+numFmt+" | "+numFmt+" | ["+numFmt+", "+numFmt+"] | %t | %s |\n",
		name, d.Mean, d.Median, d.CI95[0], d.CI95[1], d.CrossesZero, d.Direction)
}
