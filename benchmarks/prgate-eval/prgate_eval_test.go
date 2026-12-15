package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestCheckGatePassAndFailThresholds(t *testing.T) {
	thresholds := GateThresholds{MaxFalseBlockPlusDegraded: 0.10, MinRecall: 0.30}

	passing := ArmMetrics{
		TotalPRs:                   100,
		DefectPRs:                  40,
		TP:                         28,
		FalseBlocks:                2,
		Degraded:                   3,
		Recall:                     0.70,
		FalseBlockPlusDegradedRate: 0.05,
	}
	if err := CheckGate(passing, thresholds); err != nil {
		t.Fatalf("expected passing metrics to pass gate, got: %v", err)
	}

	tooDegraded := passing
	tooDegraded.Degraded = 11
	tooDegraded.FalseBlockPlusDegradedRate = 0.13
	if err := CheckGate(tooDegraded, thresholds); err == nil {
		t.Fatal("expected >10% false_blocks+degraded to fail gate")
	}

	lowRecall := passing
	lowRecall.TP = 10
	lowRecall.Recall = 0.25
	if err := CheckGate(lowRecall, thresholds); err == nil {
		t.Fatal("expected <30% recall to fail gate")
	}
}

func TestCorpusScaleAndIntegrity(t *testing.T) {
	corpusPath := filepath.Join("corpus", "corpus.jsonl")
	if _, err := os.Stat(corpusPath); err != nil {
		t.Fatalf("missing corpus at %s: %v", corpusPath, err)
	}
	cases, err := loadCorpus(corpusPath)
	if err != nil {
		t.Fatalf("loadCorpus: %v", err)
	}
	if len(cases) < 100 {
		t.Fatalf("corpus has %d PRs; want at least 100", len(cases))
	}
	repos := map[string]int{}
	ids := map[string]bool{}
	clean, defect, quirks := 0, 0, 0
	for _, tc := range cases {
		if ids[tc.ID] {
			t.Errorf("duplicate PR ID %q", tc.ID)
		}
		ids[tc.ID] = true
		repos[tc.Repo]++
		if tc.Label == "clean" {
			clean++
		} else {
			defect++
		}
		if tc.GrammarQuirk != "" {
			quirks++
		}
		if len(tc.HeadFiles) == 0 {
			t.Errorf("%s has empty head_files", tc.ID)
		}
		if len(tc.VanillaLLMRuns) < 3 {
			t.Errorf("%s has %d vanilla_llm_runs; want at least 3 repeats", tc.ID, len(tc.VanillaLLMRuns))
		}
	}
	if len(repos) < 3 {
		t.Fatalf("corpus covers %d repos (%v); want at least 3", len(repos), repos)
	}
	if clean == 0 || defect == 0 || quirks == 0 {
		t.Fatalf("corpus must include clean (%d), defect (%d), and grammar-quirk (%d) PRs", clean, defect, quirks)
	}
}

func TestComputeMetricsAccounting(t *testing.T) {
	cases := []PRCase{
		{ID: "p1", Repo: "DevCouncil", Label: "clean", CILinterVerdict: "pass"},
		{ID: "p2", Repo: "DevCouncil", Label: "clean", CILinterVerdict: "pass"},
		{ID: "p3", Repo: "GitPulse", Label: "defect", DefectClass: "stub_detected", CILinterVerdict: "pass"},
		{ID: "p4", Repo: "Portfolio-VBCR", Label: "defect", DefectClass: "logic_bug_ci_missed", CILinterVerdict: "pass"},
	}
	results := []PRResult{
		{ID: "p1", Verdict: "pass", LatencyMS: 10},
		{ID: "p2", Verdict: "degraded", StubASTFallback: true, LatencyMS: 12},
		{ID: "p3", Verdict: "block", LatencyMS: 15},
		{ID: "p4", Verdict: "pass", LatencyMS: 11},
	}
	m := computePRGateMetrics("test-arm", "unit", cases, results)
	if m.TP != 1 || m.FP != 0 || m.TN != 1 || m.FN != 1 || m.Degraded != 1 || m.StubASTFallback != 1 {
		t.Fatalf("unexpected counts: %+v", m)
	}
	if m.Recall != 0.5 || m.Precision != 1.0 || m.DegradedRate != 0.25 {
		t.Fatalf("unexpected rates: precision=%v recall=%v degraded=%v", m.Precision, m.Recall, m.DegradedRate)
	}
	md := renderReportMarkdown(Summary{
		Schema:             "prgate.benchmark/v1",
		CorpusSize:         4,
		Repositories:       []string{"DevCouncil", "GitPulse", "Portfolio-VBCR"},
		RepoCounts:         map[string]int{"DevCouncil": 2, "GitPulse": 1, "Portfolio-VBCR": 1},
		BaselineUnrepaired: m,
		WithParseRepair:    m,
		GateThresholds:     GateThresholds{MaxFalseBlockPlusDegraded: 0.10, MinRecall: 0.30},
	}, nil)
	if !strings.Contains(md, "stub_ast_fallback") {
		t.Fatalf("report missing stub_ast_fallback section")
	}
}
