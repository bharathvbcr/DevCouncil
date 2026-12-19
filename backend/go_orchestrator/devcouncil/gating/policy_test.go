package gating_test

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gating"
)

func TestHardSafety(t *testing.T) {
	if !gating.IsHardSafetyGap("security_risk") {
		t.Fatal("security_risk")
	}
	if gating.MayDemote("security_risk", true) {
		t.Fatal("must not demote security_risk")
	}
	if !gating.MayDemote("coarse_acceptance_proof", true) {
		t.Fatal("soft gaps may demote")
	}
	for _, kind := range []string{
		"stub_declared",
		"acceptance_criteria_unproven",
		"llm_review_unproven",
		"gate_config_invalid",
		"verify_env_config_invalid",
		"verification_config_invalid",
	} {
		if !gating.IsHardSafetyGap(kind) {
			t.Fatalf("%s is not hard-safety", kind)
		}
		if gating.MayDemote(kind, true) {
			t.Fatalf("must not demote %s", kind)
		}
		if gating.MayDemote(kind, false) {
			t.Fatalf("non-blocking %s must not report MayDemote=true", kind)
		}
	}
}
