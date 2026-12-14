package main

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestPRGateRejectsInvalidMinCoverageRatio(t *testing.T) {
	for _, bad := range []string{"-0.1", "1.5", "NaN"} {
		code := runPRGate([]string{
			"--base", "1111111111111111111111111111111111111111",
			"--enforce-coverage",
			"--min-coverage-ratio", bad,
		})
		if code != prgate.ExitUsage {
			t.Fatalf("expected ExitUsage (%d) for --min-coverage-ratio=%s, got %d", prgate.ExitUsage, bad, code)
		}
	}
}
