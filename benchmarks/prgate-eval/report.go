package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

func writeArtifacts(outDir string, summary Summary, details []DetailRow) error {
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		return err
	}

	rawSummary, err := json.MarshalIndent(summary, "", "  ")
	if err != nil {
		return err
	}
	rawSummary = append(rawSummary, '\n')
	if err := os.WriteFile(filepath.Join(outDir, "summary.json"), rawSummary, 0o644); err != nil {
		return err
	}

	var buf strings.Builder
	for _, row := range details {
		line, err := json.Marshal(row)
		if err != nil {
			return err
		}
		buf.Write(line)
		buf.WriteByte('\n')
	}
	if err := os.WriteFile(filepath.Join(outDir, "details.jsonl"), []byte(buf.String()), 0o644); err != nil {
		return err
	}

	md := renderReportMarkdown(summary, details)
	return os.WriteFile(filepath.Join(outDir, "REPORT.md"), []byte(md), 0o644)
}

func renderReportMarkdown(s Summary, details []DetailRow) string {
	var b strings.Builder
	b.WriteString("# PR Gate Benchmark & Parse-Repair A/B Report\n\n")
	fmt.Fprintf(&b, "- **Generated:** `%s`\n", s.GeneratedAt)
	fmt.Fprintf(&b, "- **Schema:** `%s`\n", s.Schema)
	fmt.Fprintf(&b, "- **Corpus:** %d labeled pull requests across %d repositories (%s)\n",
		s.CorpusSize, len(s.Repositories), formatRepoCounts(s.Repositories, s.RepoCounts))
	fmt.Fprintf(&b, "- **CI Regression Gate Thresholds:** max false-block + degraded rate `<= %.0f%%`, min deterministic recall `>= %.0f%%`\n",
		s.GateThresholds.MaxFalseBlockPlusDegraded*100, s.GateThresholds.MinRecall*100)
	fmt.Fprintf(&b, "- **CI Gate Outcome:** `baseline-unrepaired` = **%s**, `with-parse-repair` = **%s**\n\n",
		passFail(s.BaselineGatePassed), passFail(s.RepairedGatePassed))

	b.WriteString("## 1. Paired A/B Comparison (`dcverify` before vs after same-width parse repair)\n\n")
	b.WriteString("Both arms ran live against the exact same offline git-snapshot corpus using compiled `dcverify` binaries before (`baseline-unrepaired`) and after (`with-parse-repair`) integrating bounded same-width parse repair (`dc-parse-repair`) into `rust/dc-verify/src/stub_ast.rs` within the 2-second `PARSE_BUDGET`.\n\n")
	b.WriteString("| Metric | `baseline-unrepaired` | `with-parse-repair` | Delta |\n")
	b.WriteString("|---|---:|---:|---:|\n")
	a, r := s.BaselineUnrepaired, s.WithParseRepair
	fmt.Fprintf(&b, "| `stub_ast_fallback` degraded files | %d | %d | %+d |\n", a.StubASTFallback, r.StubASTFallback, r.StubASTFallback-a.StubASTFallback)
	fmt.Fprintf(&b, "| Degraded verdicts (`OutcomeError`) | %d (%.2f%%) | %d (%.2f%%) | %+d (%.2f pp) |\n",
		a.Degraded, a.DegradedRate*100, r.Degraded, r.DegradedRate*100, r.Degraded-a.Degraded, (r.DegradedRate-a.DegradedRate)*100)
	fmt.Fprintf(&b, "| False blocks on clean PRs (`FP`) | %d (%.2f%%) | %d (%.2f%%) | %+d |\n",
		a.FalseBlocks, a.FalseBlockRate*100, r.FalseBlocks, r.FalseBlockRate*100, r.FalseBlocks-a.FalseBlocks)
	fmt.Fprintf(&b, "| False blocks + degraded (CI gate metric) | %.2f%% | %.2f%% | %.2f pp |\n",
		a.FalseBlockPlusDegradedRate*100, r.FalseBlockPlusDegradedRate*100, (r.FalseBlockPlusDegradedRate-a.FalseBlockPlusDegradedRate)*100)
	fmt.Fprintf(&b, "| Precision | %.2f%% | %.2f%% | %.2f pp |\n", a.Precision*100, r.Precision*100, (r.Precision-a.Precision)*100)
	fmt.Fprintf(&b, "| Defect Recall (overall) | %.2f%% (%d/%d) | %.2f%% (%d/%d) | %.2f pp |\n",
		a.Recall*100, a.TP, a.DefectPRs, r.Recall*100, r.TP, r.DefectPRs, (r.Recall-a.Recall)*100)
	fmt.Fprintf(&b, "| CI-Missed Defect Recall | %.2f%% | %.2f%% | %.2f pp |\n",
		a.CIMissedRecall*100, r.CIMissedRecall*100, (r.CIMissedRecall-a.CIMissedRecall)*100)
	fmt.Fprintf(&b, "| F1 Score | %.4f | %.4f | %+.4f |\n", a.F1, r.F1, r.F1-a.F1)
	fmt.Fprintf(&b, "| Median Latency (ms) | %.2f | %.2f | %+.2f |\n", a.MedianLatencyMS, r.MedianLatencyMS, r.MedianLatencyMS-a.MedianLatencyMS)
	fmt.Fprintf(&b, "| P95 Latency (ms) | %.2f | %.2f | %+.2f |\n\n", a.P95LatencyMS, r.P95LatencyMS, r.P95LatencyMS-a.P95LatencyMS)

	b.WriteString("## 2. Baseline Comparison (PR Gate vs Standard CI Linter vs Repeated Vanilla LLM)\n\n")
	b.WriteString("| Arm | Precision | Recall | CI-Missed Recall | F1 | False-Block Rate | Degraded Rate | Median Latency | Total Cost |\n")
	b.WriteString("|---|---:|---:|---:|---:|---:|---:|---:|---:|\n")
	for _, m := range []ArmMetrics{s.WithParseRepair, s.BaselineUnrepaired, s.StandardCILinter, s.VanillaLLM} {
		fmt.Fprintf(&b, "| `%s` | %.2f%% | %.2f%% | %.2f%% | %.4f | %.2f%% | %.2f%% | %.2f ms | $%.4f |\n",
			m.Name, m.Precision*100, m.Recall*100, m.CIMissedRecall*100, m.F1,
			m.FalseBlockRate*100, m.DegradedRate*100, m.MedianLatencyMS, m.TotalCostUSD)
	}
	b.WriteString("\n")

	if len(s.VanillaLLMPerRepeat) > 0 {
		b.WriteString("### Vanilla LLM Per-Repeat Variance\n\n")
		b.WriteString("| Repeat | Precision | Recall | CI-Missed Recall | F1 | False-Block Rate | Median Latency | Cost |\n")
		b.WriteString("|---|---:|---:|---:|---:|---:|---:|---:|\n")
		for _, rm := range s.VanillaLLMPerRepeat {
			fmt.Fprintf(&b, "| `%s` | %.2f%% | %.2f%% | %.2f%% | %.4f | %.2f%% | %.2f ms | $%.4f |\n",
				rm.Name, rm.Precision*100, rm.Recall*100, rm.CIMissedRecall*100, rm.F1,
				rm.FalseBlockRate*100, rm.MedianLatencyMS, rm.TotalCostUSD)
		}
		b.WriteString("\n")
	}

	b.WriteString("## 3. Corpus Breakdown & Repair Outcomes\n\n")
	quirkTotal, quirkFixed := 0, 0
	defectCounts := map[string]int{}
	defectCaught := map[string]int{}
	for _, row := range details {
		if row.GrammarQuirk != "" {
			quirkTotal++
			if row.BaselineUnrepaired.StubASTFallback && !row.WithParseRepair.StubASTFallback {
				quirkFixed++
			}
		}
		if row.Label == "defect" {
			cls := row.DefectClass
			if cls == "" {
				cls = "unspecified"
			}
			defectCounts[cls]++
			if row.WithParseRepair.Verdict == "block" {
				defectCaught[cls]++
			}
		}
	}
	fmt.Fprintf(&b, "- **Grammar-quirk PRs recovered from `stub_ast_fallback`:** %d / %d\n", quirkFixed, quirkTotal)
	b.WriteString("- **Defect detection by class (`with-parse-repair`):**\n\n")
	b.WriteString("| Defect Class | Caught (`block`) | Total | Recall |\n")
	b.WriteString("|---|---:|---:|---:|\n")
	classes := make([]string, 0, len(defectCounts))
	for k := range defectCounts {
		classes = append(classes, k)
	}
	sort.Strings(classes)
	for _, cls := range classes {
		tot := defectCounts[cls]
		caught := defectCaught[cls]
		fmt.Fprintf(&b, "| `%s` | %d | %d | %.2f%% |\n", cls, caught, tot, float64(caught)/float64(tot)*100)
	}

	b.WriteString("\n## 4. Methodology, Scope, and Verified Limits\n\n")
	b.WriteString("- **Deterministic offline replay:** Every PR in `benchmarks/prgate-eval/corpus/corpus.jsonl` is materialized into a fresh temporary git repository (`base` -> `head`) and evaluated by the real `dcverify` binary using the fail-closed `devcouncil pr-gate` verdict rules (`blocking > 0 => block`, `degraded > 0 => OutcomeError`, otherwise `pass`).\n")
	b.WriteString("- **Fail-closed invariant preserved:** Genuine syntax errors (`syntax_error_real`) are never silently downgraded to pass; `dcverify` returns `Unparsed::SyntaxError` (`stub_ast_degraded`) and `prgate.Evaluate` returns `OutcomeError`.\n")
	b.WriteString("- **Known recall ceiling:** Deterministic static checks (`dcverify`) target placeholders/stubs, skipped tests, assert-free tests, hardcoded secrets, and test-runner hijacks at sub-second latency and `$0` API cost. Subtle semantic/business-logic bugs (`logic_bug_ci_missed`) remain outside deterministic static verification and require tests or human/model review.\n")
	b.WriteString("- **CI regression gate:** `.github/workflows/ci.yml` replays the offline corpus on pull requests with zero network or LLM calls and fails if `(false_blocks + degraded) / total > 10%` or deterministic recall `< 30%`.\n")

	return b.String()
}

func formatRepoCounts(repos []string, counts map[string]int) string {
	parts := make([]string, 0, len(repos))
	for _, r := range repos {
		parts = append(parts, fmt.Sprintf("%s: %d", r, counts[r]))
	}
	return strings.Join(parts, ", ")
}

func passFail(ok bool) string {
	if ok {
		return "PASS"
	}
	return "FAIL"
}
