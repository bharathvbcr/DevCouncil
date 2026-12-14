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
		"acceptance_criteria_unproven",
		"llm_review_unproven",
		"protected_architecture_boundary_violation",
		"architecture_boundary_unproven",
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
	}
	if gating.MayDemoteWithExtra("custom_protected_layer_break", true, []string{"custom_protected_layer_break"}) {
		t.Fatal("must not demote configured extra hard-safety gap type")
	}
	if !gating.MayDemoteWithExtra("architecture_drift", true, []string{"custom_protected_layer_break"}) {
		t.Fatal("unconfigured soft gap should remain demotable")
	}
}
