package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

// WriteResults writes summary.json, measurements.jsonl, and REPORT.md into outDir.
func WriteResults(outDir string, summary EvalSummary, measurements []Measurement) error {
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		return fmt.Errorf("mkdir %s: %w", outDir, err)
	}

	// 1. summary.json
	sumBytes, err := json.MarshalIndent(summary, "", "  ")
	if err != nil {
		return fmt.Errorf("marshal summary.json: %w", err)
	}
	sumBytes = append(sumBytes, '\n')
	if err := os.WriteFile(filepath.Join(outDir, "summary.json"), sumBytes, 0o644); err != nil {
		return fmt.Errorf("write summary.json: %w", err)
	}

	// 2. measurements.jsonl
	var sb strings.Builder
	for _, m := range measurements {
		line, err := json.Marshal(m)
		if err != nil {
			return fmt.Errorf("marshal measurement %s: %w", m.ID, err)
		}
		sb.Write(line)
		sb.WriteByte('\n')
	}
	if err := os.WriteFile(filepath.Join(outDir, "measurements.jsonl"), []byte(sb.String()), 0o644); err != nil {
		return fmt.Errorf("write measurements.jsonl: %w", err)
	}

	// 3. REPORT.md
	md := RenderMarkdownReport(summary)
	if err := os.WriteFile(filepath.Join(outDir, "REPORT.md"), []byte(md), 0o644); err != nil {
		return fmt.Errorf("write REPORT.md: %w", err)
	}
	return nil
}

// RenderMarkdownReport generates a transparent, falsification-first Markdown report.
func RenderMarkdownReport(s EvalSummary) string {
	var b strings.Builder

	fmt.Fprintf(&b, "# PR Gate Evaluation Report (`%s`)\n\n", s.RunID)
	fmt.Fprintf(&b, "- **Falsification verdict:** **`%s`**\n", strings.ToUpper(s.Falsification.Status))
	fmt.Fprintf(&b, "- **Generated at:** `%s`\n", s.GeneratedAt)
	fmt.Fprintf(&b, "- **Corpus:** `%s` (`%s`) — **%d** labeled real pull requests across **%d** public repositories (%d clean, %d defective, **%d CI-missed defects**)\n",
		s.CorpusVersion, s.CorpusSchema, s.CorpusSize, len(s.Repositories), s.CleanPRs, s.DefectivePRs, s.CIMissedDefects)
	if note := s.VanillaLLM.ModeNote; note != "" {
		fmt.Fprintf(&b, "- **Vanilla LLM baseline mode:** %s\n", note)
	}
	b.WriteString("\n")

	b.WriteString("## Falsification rules\n\n")
	b.WriteString("| Rule | Condition | Observed | Threshold | Verdict |\n")
	b.WriteString("| --- | --- | ---: | ---: | --- |\n")
	for _, r := range s.Falsification.Rules {
		verdict := "PASS"
		if r.Refuted {
			verdict = "**REFUTED**"
		}
		fmt.Fprintf(&b, "| `%s` | `%s` | %.1f%% | %.1f%% | %s |\n",
			r.Name, r.Condition, r.Observed*100, r.Threshold*100, verdict)
	}
	b.WriteString("\n")

	b.WriteString("## Arm comparison\n\n")
	b.WriteString("Fail-closed accounting: for `devcouncil pr-gate --mode enforce`, every `OutcomeError` or degraded verdict counts in the false-positive block rate (on clean PRs) and degraded rate denominator, and is **never** credited as a true-positive defect catch.\n\n")
	b.WriteString("| Arm | Precision | Recall (all) | Recall (CI-missed) | F1 | False-block rate (clean) | Degraded rate | False-block + degraded | Median latency | Total cost |\n")
	b.WriteString("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n")
	writeArmRow := func(label string, a ArmMetrics) {
		fmt.Fprintf(&b, "| %s | %.1f%% | %.1f%% | %.1f%% | %.3f | %.1f%% (%d/%d) | %.1f%% (%d/%d) | %.1f%% (%d/%d) | %.3fs | $%.4f |\n",
			label,
			a.Precision*100, a.Recall*100, a.CIMissedRecall*100, a.F1,
			a.FalsePositiveBlockRate*100, a.FP, a.CleanPRs,
			a.DegradedRate*100, a.DegradedPRs, a.TotalPRs,
			a.FalseBlockPlusDegradedRate*100, a.FalseBlockOrDegradedPRs, a.TotalPRs,
			a.Latency.Median, a.TotalCostUSD)
	}
	writeArmRow("`devcouncil pr-gate --mode enforce`", s.PRGate)
	writeArmRow("Standard CI static linters", s.CILinter)
	writeArmRow(fmt.Sprintf("Vanilla LLM reviewer (%dx median)", s.VanillaLLMStochastic.Repeats), s.VanillaLLM)
	b.WriteString("\n")

	b.WriteString("## Vanilla LLM stochastic variance\n\n")
	fmt.Fprintf(&b, "Repeated **%d** times per corpus item under matched latency and cost budgets.\n\n", s.VanillaLLMStochastic.Repeats)
	b.WriteString("| Metric | Median | Min | Max | Spread | Noise floor (±) | StdDev |\n")
	b.WriteString("| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n")
	writeSpread := func(name string, st SpreadStat, pct bool) {
		if pct {
			fmt.Fprintf(&b, "| %s | %.1f%% | %.1f%% | %.1f%% | %.1f%% | %.1f%% | %.2f%% |\n",
				name, st.Median*100, st.Min*100, st.Max*100, st.Spread*100, st.NoiseFloor*100, st.StdDev*100)
			return
		}
		fmt.Fprintf(&b, "| %s | %.3f | %.3f | %.3f | %.3f | %.3f | %.4f |\n",
			name, st.Median, st.Min, st.Max, st.Spread, st.NoiseFloor, st.StdDev)
	}
	writeSpread("Precision", s.VanillaLLMStochastic.Precision, true)
	writeSpread("Recall (all)", s.VanillaLLMStochastic.Recall, true)
	writeSpread("Recall (CI-missed)", s.VanillaLLMStochastic.CIMissedRecall, true)
	writeSpread("F1", s.VanillaLLMStochastic.F1, false)
	writeSpread("False-block rate (clean)", s.VanillaLLMStochastic.FalsePositiveBlockRate, true)
	writeSpread("Median latency (s)", s.VanillaLLMStochastic.LatencyMedianSeconds, false)
	b.WriteString("\n")

	b.WriteString("## Degraded verdict breakdown (`devcouncil pr-gate`)\n\n")
	fmt.Fprintf(&b, "Total degraded PRs: **%d / %d** (%.1f%%); `OutcomeError` (exit 2) PRs: **%d / %d** (%.1f%%).\n\n",
		s.DegradedBreakdown.TotalDegradedPRs, s.CorpusSize, s.PRGate.DegradedRate*100,
		s.DegradedBreakdown.TotalErrorOutcomes, s.CorpusSize,
		safePct(s.DegradedBreakdown.TotalErrorOutcomes, s.CorpusSize))

	b.WriteString("### By `DegradedItem.Code`\n\n")
	writeCountTable(&b, "Code", s.DegradedBreakdown.ByCode, s.CorpusSize)

	b.WriteString("### By repository\n\n")
	writeCountTable(&b, "Repository", s.DegradedBreakdown.ByRepo, s.CorpusSize)

	b.WriteString("### By primary language\n\n")
	writeCountTable(&b, "Language", s.DegradedBreakdown.ByLanguage, s.CorpusSize)

	b.WriteString("## Corpus composition\n\n")
	b.WriteString("| Repository | PRs |\n| --- | ---: |\n")
	for _, r := range s.Repositories {
		fmt.Fprintf(&b, "| `%s` | %d |\n", r, s.RepoCounts[r])
	}
	b.WriteString("\n")

	if len(s.Provenance) > 0 {
		b.WriteString("## Provenance & caveats\n\n")
		keys := make([]string, 0, len(s.Provenance))
		for k := range s.Provenance {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			fmt.Fprintf(&b, "- **%s:** %s\n", k, s.Provenance[k])
		}
		b.WriteString("\n")
	}

	return b.String()
}

func writeCountTable(b *strings.Builder, col string, counts map[string]int, denom int) {
	if len(counts) == 0 {
		b.WriteString("_None recorded._\n\n")
		return
	}
	type kv struct {
		k string
		v int
	}
	rows := make([]kv, 0, len(counts))
	for k, v := range counts {
		rows = append(rows, kv{k, v})
	}
	sort.Slice(rows, func(i, j int) bool {
		if rows[i].v != rows[j].v {
			return rows[i].v > rows[j].v
		}
		return rows[i].k < rows[j].k
	})
	fmt.Fprintf(b, "| %s | Count | Share of corpus |\n| --- | ---: | ---: |\n", col)
	for _, r := range rows {
		fmt.Fprintf(b, "| `%s` | %d | %.1f%% |\n", r.k, r.v, safePct(r.v, denom))
	}
	b.WriteString("\n")
}

func safePct(n, d int) float64 {
	if d == 0 {
		return 0
	}
	return 100.0 * float64(n) / float64(d)
}
