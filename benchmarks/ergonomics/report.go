package main

import (
	"fmt"
	"sort"
	"strings"
)

const SchemaVersion = "ergonomics.v1"

// Report is the canonical JSON output of the unified transcript ergonomics CLI.
type Report struct {
	SchemaVersion string                  `json:"schema_version"`
	Format        string                  `json:"format"`
	Summary       GroupSummary            `json:"summary"`
	Arms          map[string]GroupSummary `json:"arms,omitempty"`
	Comparison    *ComparisonSummary      `json:"comparison,omitempty"`
	Runs          []RunErgonomics         `json:"runs"`
}

// FormatMarkdown renders a human-readable Markdown summary of a Report.
func FormatMarkdown(rep Report) string {
	var b strings.Builder
	fmt.Fprintf(&b, "# Transcript Ergonomics Report\n\n")
	fmt.Fprintf(&b, "- Schema: `%s`\n", rep.SchemaVersion)
	fmt.Fprintf(&b, "- Runs analyzed: %d (completed: %d, bad lines: %d)\n\n", rep.Summary.NRuns, rep.Summary.NCompleted, rep.Summary.TotalBadLines)

	b.WriteString("## Overall Summary\n\n")
	writeGroupTable(&b, rep.Summary)

	if len(rep.Arms) > 0 {
		b.WriteString("\n## Per-Arm Summary\n\n")
		b.WriteString("| Arm | Runs (Completed) | Calls to 1st Useful Answer (mean [95% CI]) | Wrong-Tool Rate | Grep Fallback Rate | Tool Output Tokens |\n")
		b.WriteString("|---|---:|---|---|---|---|\n")
		arms := make([]string, 0, len(rep.Arms))
		for a := range rep.Arms {
			arms = append(arms, a)
		}
		sort.Strings(arms)
		for _, a := range arms {
			g := rep.Arms[a]
			fmt.Fprintf(&b, "| %s | %d (%d) | %.2f [%.2f, %.2f] | %.3f [%.3f, %.3f] | %.3f [%.3f, %.3f] | %.1f [%.1f, %.1f] |\n",
				a, g.NRuns, g.NCompleted,
				g.CallsToFirstUseful.Mean, g.CallsToFirstUseful.CI95[0], g.CallsToFirstUseful.CI95[1],
				g.WrongToolRate.Mean, g.WrongToolRate.CI95[0], g.WrongToolRate.CI95[1],
				g.GrepFallbackRate.Mean, g.GrepFallbackRate.CI95[0], g.GrepFallbackRate.CI95[1],
				g.ToolOutputTokens.Mean, g.ToolOutputTokens.CI95[0], g.ToolOutputTokens.CI95[1],
			)
		}
	}

	if rep.Comparison != nil {
		c := rep.Comparison
		mode := "paired"
		if !c.Paired {
			mode = "unpaired"
		}
		fmt.Fprintf(&b, "\n## Comparison: %s minus %s (%s, n=%d)\n\n", c.CandidateLabel, c.BaselineLabel, mode, c.NPairs)
		b.WriteString("| Metric | Delta Mean | Delta Median | 95% CI | Crosses Zero | Verdict |\n")
		b.WriteString("|---|---:|---:|---|---|---|\n")
		writeDeltaRow(&b, "calls_to_first_useful_answer", c.CallsToFirstUseful, "%.2f")
		writeDeltaRow(&b, "wrong_tool_rate", c.WrongToolRate, "%.4f")
		writeDeltaRow(&b, "grep_fallback_rate", c.GrepFallbackRate, "%.4f")
		writeDeltaRow(&b, "tool_output_tokens", c.ToolOutputTokens, "%.1f")
	}

	return b.String()
}

func writeGroupTable(b *strings.Builder, g GroupSummary) {
	b.WriteString("| Metric | N | Mean | Median | 95% CI |\n")
	b.WriteString("|---|---:|---:|---:|---|\n")
	fmt.Fprintf(b, "| calls_to_first_useful_answer | %d | %.2f | %.2f | [%.2f, %.2f] |\n",
		g.CallsToFirstUseful.N, g.CallsToFirstUseful.Mean, g.CallsToFirstUseful.Median, g.CallsToFirstUseful.CI95[0], g.CallsToFirstUseful.CI95[1])
	fmt.Fprintf(b, "| wrong_tool_rate | %d | %.4f | %.4f | [%.4f, %.4f] |\n",
		g.WrongToolRate.N, g.WrongToolRate.Mean, g.WrongToolRate.Median, g.WrongToolRate.CI95[0], g.WrongToolRate.CI95[1])
	fmt.Fprintf(b, "| grep_fallback_rate | %d | %.4f | %.4f | [%.4f, %.4f] |\n",
		g.GrepFallbackRate.N, g.GrepFallbackRate.Mean, g.GrepFallbackRate.Median, g.GrepFallbackRate.CI95[0], g.GrepFallbackRate.CI95[1])
	fmt.Fprintf(b, "| tool_output_tokens | %d | %.1f | %.1f | [%.1f, %.1f] |\n",
		g.ToolOutputTokens.N, g.ToolOutputTokens.Mean, g.ToolOutputTokens.Median, g.ToolOutputTokens.CI95[0], g.ToolOutputTokens.CI95[1])
}

func writeDeltaRow(b *strings.Builder, name string, d DeltaSummary, numFmt string) {
	fmt.Fprintf(b, "| %s | "+numFmt+" | "+numFmt+" | ["+numFmt+", "+numFmt+"] | %t | %s |\n",
		name, d.Mean, d.Median, d.CI95[0], d.CI95[1], d.CrossesZero, d.Direction)
}
