package prgate

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func cleanPRGateInput() EvalInput {
	return EvalInput{
		Mode:         "enforce",
		BaseSHA:      strings.Repeat("a", 40),
		HeadSHA:      strings.Repeat("b", 40),
		MergeBaseSHA: strings.Repeat("a", 40),
		Range: verify.RangeResult{
			Status:       "verified",
			Passed:       true,
			ChangedFiles: []string{"src/auth.go"},
			RigorApplied: []string{"secret_scan", "stub_detection"},
		},
		Blast: &devmap.Blast{
			Change:   strings.Repeat("a", 40) + ".." + strings.Repeat("b", 40),
			Complete: true,
			ChangedFiles: []devmap.BlastChangedFile{
				{Path: "src/auth.go"},
			},
		},
	}
}

func TestEvaluateRemoteCollisionFailureAndPrivacy(t *testing.T) {
	in := cleanPRGateInput()
	in.RemoteCollision = &RemoteCollisionInput{
		Checked:       true,
		BlockingPaths: []string{"src/auth.go", ".env"},
	}

	rep := Evaluate(in)
	if rep.Outcome != OutcomeFailure || rep.ExitCode != ExitFail {
		t.Fatalf("expected OutcomeFailure/ExitFail for blocking remote collision, got outcome=%s exit=%d", rep.Outcome, rep.ExitCode)
	}
	if rep.Summary.BlockingFindings != 2 {
		t.Fatalf("expected 2 blocking findings, got %d", rep.Summary.BlockingFindings)
	}

	md := RenderMarkdown(rep)
	if strings.Contains(md, ".env") {
		t.Fatalf("markdown leaked secret path .env:\n%s", md)
	}
	if !strings.Contains(md, "`secret_path`") || !strings.Contains(md, "remote_symbol_collision") {
		t.Fatalf("expected redacted path and remote_symbol_collision in markdown:\n%s", md)
	}
	if !strings.Contains(md, FixedGapMessage("remote_symbol_collision")) {
		t.Fatalf("expected fixed vocabulary message in markdown:\n%s", md)
	}
}

func TestEvaluateRemoteCollisionDegradedReturnsOutcomeError(t *testing.T) {
	for _, code := range []string{
		"remote_collision_checker_unavailable",
		"remote_collision_check_failed",
		"remote_collision_blast_error",
	} {
		t.Run(code, func(t *testing.T) {
			in := cleanPRGateInput()
			in.RemoteCollision = &RemoteCollisionInput{
				Checked:      true,
				DegradedCode: code,
			}
			rep := Evaluate(in)
			if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
				t.Fatalf("expected OutcomeError/ExitError for %s, got outcome=%s exit=%d", code, rep.Outcome, rep.ExitCode)
			}
			md := RenderMarkdown(rep)
			if !strings.Contains(md, FixedDegradedMessage(code)) {
				t.Fatalf("expected fixed degraded message for %s in markdown:\n%s", code, md)
			}
		})
	}
}
