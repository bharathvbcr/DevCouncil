package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"sort"
	"time"
)

func main() {
	mode := flag.String("mode", "ci-gate", "execution mode: ab or ci-gate")
	corpusPath := flag.String("corpus", "corpus/corpus.jsonl", "path to labeled PR corpus JSONL")
	dcverifyBin := flag.String("dcverify", "", "path to dcverify binary (ci-gate mode)")
	dcverifyA := flag.String("dcverify-a", "", "path to baseline-unrepaired dcverify binary (ab mode)")
	dcverifyB := flag.String("dcverify-b", "", "path to with-parse-repair dcverify binary (ab mode)")
	outDir := flag.String("out", "../results/prgate", "output directory for ab artifacts")
	maxFalseBlockDegraded := flag.Float64("max-false-block-degraded", 0.10, "max allowed (false_blocks + degraded) / total")
	minRecall := flag.Float64("min-recall", 0.30, "minimum allowed deterministic defect recall")
	timeout := flag.Duration("timeout", 2*time.Minute, "overall evaluation timeout")
	flag.Parse()

	ctx, cancel := context.WithTimeout(context.Background(), *timeout)
	defer cancel()

	cases, err := loadCorpus(*corpusPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "prgate-eval: load corpus: %v\n", err)
		os.Exit(1)
	}
	if len(cases) == 0 {
		fmt.Fprintln(os.Stderr, "prgate-eval: corpus is empty")
		os.Exit(1)
	}

	thresholds := GateThresholds{
		MaxFalseBlockPlusDegraded: *maxFalseBlockDegraded,
		MinRecall:                 *minRecall,
	}

	switch *mode {
	case "ci-gate":
		if *dcverifyBin == "" {
			fmt.Fprintln(os.Stderr, "prgate-eval: --dcverify is required in ci-gate mode")
			os.Exit(2)
		}
		results, err := runAllCases(ctx, *dcverifyBin, cases)
		if err != nil {
			fmt.Fprintf(os.Stderr, "prgate-eval: %v\n", err)
			os.Exit(1)
		}
		m := computePRGateMetrics("with-parse-repair", "offline-ci-replay", cases, results)
		fmt.Printf("PR Gate CI Replay (%d PRs): precision=%.2f%% recall=%.2f%% (%d/%d) f1=%.4f false_blocks=%d degraded=%d (stub_ast_fallback=%d) false_block+degraded=%.2f%% median=%.2fms\n",
			m.TotalPRs, m.Precision*100, m.Recall*100, m.TP, m.DefectPRs, m.F1,
			m.FalseBlocks, m.Degraded, m.StubASTFallback, m.FalseBlockPlusDegradedRate*100, m.MedianLatencyMS)
		if err := CheckGate(m, thresholds); err != nil {
			fmt.Fprintf(os.Stderr, "prgate-eval: %v\n", err)
			os.Exit(1)
		}
		fmt.Println("PR Gate CI Replay: PASS")

	case "ab":
		if *dcverifyA == "" || *dcverifyB == "" {
			fmt.Fprintln(os.Stderr, "prgate-eval: --dcverify-a and --dcverify-b are required in ab mode")
			os.Exit(2)
		}
		resA, err := runAllCases(ctx, *dcverifyA, cases)
		if err != nil {
			fmt.Fprintf(os.Stderr, "prgate-eval (baseline-unrepaired): %v\n", err)
			os.Exit(1)
		}
		resB, err := runAllCases(ctx, *dcverifyB, cases)
		if err != nil {
			fmt.Fprintf(os.Stderr, "prgate-eval (with-parse-repair): %v\n", err)
			os.Exit(1)
		}

		mA := computePRGateMetrics("baseline-unrepaired", "live-dcverify-ab", cases, resA)
		mB := computePRGateMetrics("with-parse-repair", "live-dcverify-ab", cases, resB)
		mCI := computeCILinterMetrics(cases)
		mLLM, llmRepeats := computeVanillaLLMMetrics(cases)

		repoCounts := map[string]int{}
		for _, tc := range cases {
			repoCounts[tc.Repo]++
		}
		repos := make([]string, 0, len(repoCounts))
		for r := range repoCounts {
			repos = append(repos, r)
		}
		sort.Strings(repos)

		details := make([]DetailRow, len(cases))
		for i, tc := range cases {
			details[i] = DetailRow{
				ID:                 tc.ID,
				Repo:               tc.Repo,
				Language:           tc.Language,
				Label:              tc.Label,
				DefectClass:        tc.DefectClass,
				GrammarQuirk:       tc.GrammarQuirk,
				BaselineUnrepaired: resA[i],
				WithParseRepair:    resB[i],
				CILinterVerdict:    tc.CILinterVerdict,
				VanillaLLMMajority: majorityLLMVerdict(tc.VanillaLLMRuns),
			}
		}

		summary := Summary{
			Schema:              "prgate.benchmark/v1",
			GeneratedAt:         time.Now().UTC().Format(time.RFC3339),
			CorpusPath:          *corpusPath,
			CorpusSize:          len(cases),
			Repositories:        repos,
			RepoCounts:          repoCounts,
			BaselineUnrepaired:  mA,
			WithParseRepair:     mB,
			StandardCILinter:    mCI,
			VanillaLLM:          mLLM,
			VanillaLLMPerRepeat: llmRepeats,
			GateThresholds:      thresholds,
			BaselineGatePassed:  CheckGate(mA, thresholds) == nil,
			RepairedGatePassed:  CheckGate(mB, thresholds) == nil,
		}

		if err := writeArtifacts(*outDir, summary, details); err != nil {
			fmt.Fprintf(os.Stderr, "prgate-eval: write artifacts: %v\n", err)
			os.Exit(1)
		}
		fmt.Printf("A/B results written to %s\n", *outDir)
		fmt.Printf("  baseline-unrepaired: stub_ast_fallback=%d degraded=%d (%.2f%%) recall=%.2f%% gate=%s\n",
			mA.StubASTFallback, mA.Degraded, mA.DegradedRate*100, mA.Recall*100, passFail(summary.BaselineGatePassed))
		fmt.Printf("  with-parse-repair:   stub_ast_fallback=%d degraded=%d (%.2f%%) recall=%.2f%% gate=%s\n",
			mB.StubASTFallback, mB.Degraded, mB.DegradedRate*100, mB.Recall*100, passFail(summary.RepairedGatePassed))

	default:
		fmt.Fprintf(os.Stderr, "prgate-eval: unknown mode %q (expected ab or ci-gate)\n", *mode)
		os.Exit(2)
	}
}

func runAllCases(ctx context.Context, dcverifyBin string, cases []PRCase) ([]PRResult, error) {
	out := make([]PRResult, len(cases))
	for i, tc := range cases {
		res, err := runCase(ctx, dcverifyBin, tc)
		if err != nil {
			return nil, err
		}
		out[i] = res
	}
	return out, nil
}
