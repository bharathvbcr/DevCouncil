package main

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestPRGateLLMReviewRequiresBudgetCapAndValidTier(t *testing.T) {
	// Missing --budget-cap-usd with --llm-review -> usage error (64).
	code := runPRGate([]string{
		"--base", "1111111111111111111111111111111111111111",
		"--llm-review",
	})
	if code != prgate.ExitUsage {
		t.Fatalf("expected ExitUsage (%d) when --llm-review has no --budget-cap-usd, got %d", prgate.ExitUsage, code)
	}

	// Unsupported --bedrock-tier -> usage error (64).
	code = runPRGate([]string{
		"--base", "1111111111111111111111111111111111111111",
		"--llm-review",
		"--budget-cap-usd", "1.0",
		"--bedrock-tier", "priority",
	})
	if code != prgate.ExitUsage {
		t.Fatalf("expected ExitUsage (%d) for non-flex/batch --bedrock-tier, got %d", prgate.ExitUsage, code)
	}

	// Default mode without --llm-review with --mode=off remains 100% deterministic with zero LLM calls.
	code = runPRGate([]string{
		"--mode", "off",
		"--repo", t.TempDir(),
	})
	if code != prgate.ExitPass {
		t.Fatalf("expected ExitPass (%d) for deterministic mode=off without --llm-review, got %d", prgate.ExitPass, code)
	}
}
