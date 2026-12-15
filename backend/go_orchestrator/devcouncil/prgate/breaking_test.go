package prgate

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func baseCleanRangeInput() EvalInput {
	return EvalInput{
		Mode:         "enforce",
		BaseSHA:      "1111111111111111111111111111111111111111",
		HeadSHA:      "2222222222222222222222222222222222222222",
		MergeBaseSHA: "1111111111111111111111111111111111111111",
		Range: verify.RangeResult{
			Status:       "verified",
			Passed:       true,
			ChangedFiles: []string{"pkg/api.go"},
		},
		Blast: &devmap.Blast{
			Change:       "1111111111111111111111111111111111111111..2222222222222222222222222222222222222222",
			Complete:     true,
			ChangedFiles: []devmap.BlastChangedFile{{Path: "pkg/api.go", Status: "modified"}},
		},
	}
}

func TestEvaluateBreakingBlockingExits1AndStaysPrivacySafe(t *testing.T) {
	in := baseCleanRangeInput()
	in.Breaking = &devmap.BreakingCheckReport{
		Schema:                       devmap.BreakingCheckSchemaVersion,
		BaseSHA:                      in.BaseSHA,
		HeadSHA:                      in.HeadSHA,
		Verdict:                      "blocking",
		BlockingCount:                1,
		BrokenCallersCount:           2,
		TransitiveBrokenCallersCount: 1,
		UpdatedCallersCount:          1,
		Findings: []devmap.BreakingFinding{
			{
				ID:                      "breaking_signature_change:pkg/api.go:pkg/api.go::SecretInternalFn",
				Kind:                    "signature_changed",
				Severity:                "blocking",
				Blocking:                true,
				FilePath:                "pkg/api.go",
				Line:                    42,
				SymbolName:              "pkg/api.go::SecretInternalFn",
				DirectBrokenCallers:     2,
				TransitiveBrokenCallers: 1,
				UpdatedCallers:          1,
				Summary:                 "SecretInternalFn broke callers",
			},
		},
	}

	rep := Evaluate(in)
	if rep.ExitCode != ExitFail || rep.Outcome != OutcomeFailure {
		t.Fatalf("expected ExitFail/failure, got exit=%d outcome=%s", rep.ExitCode, rep.Outcome)
	}
	if rep.Summary.BreakingBlocking != 1 || rep.Summary.BreakingBrokenCallers != 3 || rep.Summary.BreakingUpdatedCallers != 1 {
		t.Fatalf("unexpected breaking summary counts: %+v", rep.Summary)
	}

	md := RenderMarkdown(rep)
	if !strings.Contains(md, "SecretInternalFn") {
		t.Fatalf("expected breaking symbol name in Markdown:\n%s", md)
	}
	if !strings.Contains(md, "| Breaking-change blocks | 1 |") {
		t.Fatalf("expected breaking-change counts in Markdown:\n%s", md)
	}
	sarifBytes, err := RenderSARIF(rep)
	if err != nil {
		t.Fatalf("RenderSARIF: %v", err)
	}
	anns := strings.Join(RenderAnnotations(rep), "\n")
	if strings.Contains(string(sarifBytes), "SecretInternalFn") || strings.Contains(anns, "SecretInternalFn") {
		t.Fatalf("SARIF and annotations must remain fixed-vocabulary without raw symbols")
	}
}

func TestEvaluateBreakingSchemaMismatchExits2(t *testing.T) {
	in := baseCleanRangeInput()
	in.Breaking = &devmap.BreakingCheckReport{
		Schema:  devmap.BreakingCheckSchemaVersion,
		BaseSHA: in.BaseSHA,
		HeadSHA: in.HeadSHA,
		Verdict: "degraded",
		Degraded: []devmap.BreakingDegradedReason{
			{
				Code:    "store_schema_mismatch",
				Message: "devmap store schema version 29 does not match expected schema 31",
			},
		},
	}

	rep := Evaluate(in)
	if rep.ExitCode != ExitError || rep.Outcome != OutcomeError {
		t.Fatalf("expected ExitError/error on schema mismatch, got exit=%d outcome=%s", rep.ExitCode, rep.Outcome)
	}
	if rep.Summary.Degraded == 0 {
		t.Fatalf("expected degraded count > 0, got %+v", rep.Summary)
	}
}
