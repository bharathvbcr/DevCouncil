package prgate

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func baseCleanRangeAndBlast(headSHA string) (verify.RangeResult, *devmap.Blast) {
	rng := verify.RangeResult{
		Status:       "verified",
		Passed:       true,
		ChangedFiles: []string{"src/api.go"},
		RigorApplied: []string{"rigor"},
	}
	blast := &devmap.Blast{
		Change:       "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.." + headSHA,
		Complete:     true,
		ChangedFiles: []devmap.BlastChangedFile{{Path: "src/api.go", Status: "modified"}},
	}
	return rng, blast
}

func TestEvaluateDiffCheckEnforceAdvisoryDegradedAndPrivacy(t *testing.T) {
	headSHA := "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
	rng, blast := baseCleanRangeAndBlast(headSHA)
	line10 := 10
	line22 := 22

	breakingDC := &devmap.DiffCheck{
		Change:       "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.." + headSHA,
		BaseSHA:      "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		HeadSHA:      headSHA,
		Complete:     true,
		FilesTotal:   1,
		FilesChecked: 1,
		Findings: []devmap.DiffCheckFinding{
			{
				Kind:          "breaking_symbol_removed",
				Path:          "src/api.go",
				Line:          &line10,
				Symbol:        "SUPER_SECRET_INTERNAL_FN",
				QualifiedName: "src/api.go::SUPER_SECRET_INTERNAL_FN",
				BrokenCallers: []devmap.DiffCheckCaller{{CallerFile: "src/client.go", CallerSymbol: "src/client.go::Call", Confidence: 0.9}},
			},
			{
				Kind:          "breaking_signature_changed",
				Path:          "src/api.go",
				Line:          &line22,
				Symbol:        "PRIVATE_SIGNATURE_TOKEN",
				QualifiedName: "src/api.go::PRIVATE_SIGNATURE_TOKEN",
				BrokenCallers: []devmap.DiffCheckCaller{{CallerFile: "src/client.go", CallerSymbol: "src/client.go::Call2", Confidence: 0.9}},
			},
			{
				Kind:             "api_shape_mismatch",
				Path:             "src/api.go",
				Route:            "/v1/secret-route",
				Verb:             "GET",
				MissingInHandler: []string{"secret_field_name"},
			},
		},
		Degraded: []devmap.DiffCheckDegraded{},
	}

	// 1. mode=enforce -> ExitCode 1 (OutcomeFailure)
	enforced := Evaluate(EvalInput{
		Mode:      "enforce",
		BaseSHA:   "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		HeadSHA:   headSHA,
		Range:     rng,
		Blast:     blast,
		DiffCheck: breakingDC,
	})
	if enforced.Outcome != OutcomeFailure || enforced.ExitCode != ExitFail {
		t.Fatalf("enforce expected failure/1, got %s/%d", enforced.Outcome, enforced.ExitCode)
	}
	if enforced.Summary.BlockingFindings != 3 {
		t.Fatalf("expected 3 blocking findings, got %d", enforced.Summary.BlockingFindings)
	}

	// Verify Markdown preserves redacted DevMap evidence while SARIF and
	// annotations remain fixed-vocabulary.
	md := RenderMarkdown(enforced)
	sarifBytes, err := RenderSARIF(enforced)
	if err != nil {
		t.Fatalf("RenderSARIF failed: %v", err)
	}
	sarif := string(sarifBytes)
	anns := strings.Join(RenderAnnotations(enforced), "\n")
	for _, token := range []string{"SUPER_SECRET_INTERNAL_FN", "PRIVATE_SIGNATURE_TOKEN", "secret_field_name", "/v1/secret-route"} {
		if !strings.Contains(md, token) {
			t.Fatalf("expected DevMap evidence %q in Markdown:\n%s", token, md)
		}
		if strings.Contains(sarif, token) || strings.Contains(anns, token) {
			t.Fatalf("SARIF/annotations must remain fixed-vocabulary without %q", token)
		}
	}
	for _, wantType := range []string{"breaking_symbol_removed", "breaking_signature_changed", "api_shape_mismatch"} {
		if !strings.Contains(md, wantType) || !strings.Contains(sarif, wantType) || !strings.Contains(anns, wantType) {
			t.Fatalf("expected %q in Markdown, SARIF, and annotations", wantType)
		}
	}

	// 2. mode=advisory -> ExitCode 0 (OutcomeSuccess) with 3 advisory findings
	advisory := Evaluate(EvalInput{
		Mode:      "advisory",
		BaseSHA:   "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		HeadSHA:   headSHA,
		Range:     rng,
		Blast:     blast,
		DiffCheck: breakingDC,
	})
	if advisory.Outcome != OutcomeSuccess || advisory.ExitCode != ExitPass {
		t.Fatalf("advisory expected success/0, got %s/%d", advisory.Outcome, advisory.ExitCode)
	}
	if advisory.Summary.AdvisoryFindings != 3 || advisory.Summary.BlockingFindings != 0 {
		t.Fatalf("expected 3 advisory and 0 blocking findings, got %d/%d", advisory.Summary.AdvisoryFindings, advisory.Summary.BlockingFindings)
	}

	// 3. Degraded diff-check -> ExitCode 2 (OutcomeError)
	degradedDC := &devmap.DiffCheck{
		Change:       "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.." + headSHA,
		BaseSHA:      "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		HeadSHA:      headSHA,
		Complete:     false,
		FilesTotal:   1,
		FilesChecked: 1,
		Findings:     []devmap.DiffCheckFinding{},
		Degraded: []devmap.DiffCheckDegraded{
			{Code: "file_too_large", Path: "src/api.go", Reason: "internal raw stderr should never leak"},
		},
	}
	degradedRep := Evaluate(EvalInput{
		Mode:      "enforce",
		BaseSHA:   "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		HeadSHA:   headSHA,
		Range:     rng,
		Blast:     blast,
		DiffCheck: degradedDC,
	})
	if degradedRep.Outcome != OutcomeError || degradedRep.ExitCode != ExitError {
		t.Fatalf("degraded expected error/2, got %s/%d", degradedRep.Outcome, degradedRep.ExitCode)
	}
	if strings.Contains(RenderMarkdown(degradedRep), "internal raw stderr") {
		t.Fatal("raw degraded reason leaked into Markdown")
	}
}
