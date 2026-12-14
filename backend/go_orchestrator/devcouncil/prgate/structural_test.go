package prgate

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func strPtrTest(s string) *string { return &s }

func TestEvaluateStructuralAdvisoryAndPrivacySafety(t *testing.T) {
	line := 42
	rep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		// cleanBlast names an affected test; since #286 enforce mode needs a
		// passing attestation for it to reach success.
		Attestation: cleanAttestation(),
		StructuralGaps: []verify.Gap{
			{
				ID:             "GAP-UNWIRED-1",
				GapType:        "unwired_file",
				Severity:       "medium",
				Description:    "RAW_DESC_SECRET_UNWIRED",
				Evidence:       []string{"RAW_EVIDENCE_SECRET"},
				RecommendedFix: "RAW_FIX_SECRET",
				Blocking:       true, // PR gate must default structural findings to advisory
				File:           strPtrTest("pkg/a.go"),
			},
			{
				ID:          "GAP-DEAD-1",
				GapType:     "dead_symbol",
				Severity:    "medium",
				Description: "Unreferenced symbol PRIVATE_SECRET_FN in .env.local",
				Evidence:    []string{"symbol: PRIVATE_SECRET_FN"},
				Blocking:    true,
				File:        strPtrTest(".env.local"),
				Line:        &line,
			},
			{
				ID:       "GAP-STRANDED-1",
				GapType:  "stranded_code",
				Severity: "medium",
				File:     strPtrTest("pkg/a.go"),
			},
			{
				ID:       "GAP-CLONE-1",
				GapType:  "duplicate_code",
				Severity: "low",
				File:     strPtrTest("pkg/a.go"),
			},
			{
				ID:       "GAP-BLOAT-1",
				GapType:  "structural_bloat",
				Severity: "low",
				File:     strPtrTest("pkg/a.go"),
			},
		},
		Structural: &verify.StructuralReport{
			Available:        true,
			GenerationID:     7,
			UnwiredFiles:     1,
			DeadSymbols:      1,
			StrandedClusters: 1,
			DuplicateGroups:  1,
			StructuralBloat:  1,
		},
	})

	if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
		t.Fatalf("advisory structural findings should not fail PR gate: outcome=%s exit=%d", rep.Outcome, rep.ExitCode)
	}
	if rep.Summary.BlockingFindings != 0 || rep.Summary.AdvisoryFindings != 5 {
		t.Fatalf("unexpected counts: blocking=%d advisory=%d", rep.Summary.BlockingFindings, rep.Summary.AdvisoryFindings)
	}
	if rep.Structural == nil || !rep.Structural.Available || rep.Structural.GenerationID != 7 || rep.Structural.DeadSymbols != 1 {
		t.Fatalf("missing or wrong Structural summary block: %+v", rep.Structural)
	}

	// Verify JSON, Markdown, and SARIF outputs never leak raw description, symbol names, or secret paths.
	jsonBytes, err := RenderJSON(rep)
	if err != nil {
		t.Fatalf("RenderJSON: %v", err)
	}
	md := RenderMarkdown(rep)
	sarifBytes, err := RenderSARIF(rep)
	if err != nil {
		t.Fatalf("RenderSARIF: %v", err)
	}

	for name, blob := range map[string]string{
		"json":     string(jsonBytes),
		"markdown": md,
		"sarif":    string(sarifBytes),
	} {
		for _, forbidden := range []string{"RAW_DESC_SECRET_UNWIRED", "RAW_EVIDENCE_SECRET", "RAW_FIX_SECRET", "PRIVATE_SECRET_FN", ".env.local"} {
			if strings.Contains(blob, forbidden) {
				t.Errorf("%s leaked forbidden string %q", name, forbidden)
			}
		}
	}

	// Confirm JSON contains the structural summary block.
	var decoded map[string]any
	if err := json.Unmarshal(jsonBytes, &decoded); err != nil {
		t.Fatalf("unmarshal json: %v", err)
	}
	if _, ok := decoded["structural"]; !ok {
		t.Fatalf("JSON report missing structural summary block")
	}

	// Confirm FixedGapMessage is distinct for all 5 structural gap types.
	for _, gt := range []string{"unwired_file", "dead_symbol", "stranded_code", "duplicate_code", "structural_bloat"} {
		msg := FixedGapMessage(gt)
		if msg == "Verification finding detected." || msg == "" {
			t.Errorf("FixedGapMessage(%q) fell back to default: %q", gt, msg)
		}
	}
}

func TestEvaluateStructuralDriftNotice(t *testing.T) {
	rep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		Structural: &verify.StructuralReport{
			Available:       true,
			GenerationID:    8,
			Degraded:        true,
			GenerationDrift: true,
			DegradedReasons: []string{"devmap_generation_drift: SECRET_INTERNAL_PATH"},
		},
	})
	if rep.Structural == nil || !rep.Structural.Degraded {
		t.Fatalf("expected Structural.Degraded=true, got %+v", rep.Structural)
	}
	foundNotice := false
	for _, n := range rep.Notices {
		if n.Code == "structural_generation_drift" {
			foundNotice = true
		}
		if strings.Contains(n.Message, "SECRET_INTERNAL_PATH") {
			t.Fatalf("notice leaked internal detail: %+v", n)
		}
	}
	if !foundNotice {
		t.Fatalf("expected structural_generation_drift notice, got %+v", rep.Notices)
	}
}
