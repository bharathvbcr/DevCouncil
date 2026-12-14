// Package gating ports the Python gating/policy hard-safety helpers that the
// Go gate package does not already own. Write-path policy lives in
// backend/go_orchestrator/policy + gate; this package covers verification-gap
// classification used by report/task UIs.
package gating

// HardSafetyGapTypes are gap types that must never be demoted to advisory,
// matching Python gating.policy.is_hard_safety_gap.
var HardSafetyGapTypes = map[string]struct{}{
	"security_risk":                {},
	"dependency_risk":              {},
	"orphan_diff":                  {},
	"task_not_implemented":         {},
	"stub_detected":                {},
	"invalid_verification_command": {},
	"skipped_verification_command": {}, // required evidence was not produced
	// The credential scanner and stub detector were configured and could not
	// run. Demoting this to advisory would let an unscanned diff pass under the
	// same gate mode that demotes a failing test — and the two are not alike: a
	// failing test is evidence, while this is the absence of evidence about
	// whether a credential is in the change.
	"rigor_check_unavailable": {},
	// A required acceptance criterion whose verification method verify has no
	// executor for. Like a skipped command, nothing checked it; advisory mode
	// demoting it would turn "not examined" into "passed".
	"unsupported_verification_method": {},
	// A required criterion that was not discharged, and a required review that
	// was not recorded. Same class as a method with no executor: advisory and
	// warn must not report the run verified because the proof is absent.
	"acceptance_criteria_unproven": {},
	"llm_review_unproven":          {},
	// Anti-reward-hacking hard safety gaps: test-runner hijacks, unverified
	// Lean TCB axioms, unattested exit-0 test runs, and held-out oracle
	// tampering must never be demoted to advisory under warn/advisory gate modes.
	"runner_hijack":       {},
	"lean_tcb":            {},
	"unattested_test_run": {},
	"oracle_tampering":    {},
	// Architectural provenance hard safety gaps: violations of protected
	// subsystem/layer boundaries and unproven required architecture_boundary
	// acceptance criteria must never be demoted under warn/advisory gate modes.
	"protected_architecture_boundary_violation": {},
	"architecture_boundary_unproven":            {},
	// Invalid gate, verification-environment, or verification-policy config
	// must never be demoted under advisory/warn modes: a broken config fails
	// closed.
	"gate_config_invalid":         {},
	"verify_env_config_invalid":   {},
	"verification_config_invalid": {},
}

// IsHardSafetyGap reports whether a gap type is in the hard-safety set.
func IsHardSafetyGap(gapType string) bool {
	_, ok := HardSafetyGapTypes[gapType]
	return ok
}

// IsHardSafetyGapWithExtra reports whether gapType is in HardSafetyGapTypes or
// in a caller-configured list of additional hard-safety gap types (for example,
// repository-specific protected architectural boundary gap types).
func IsHardSafetyGapWithExtra(gapType string, extra []string) bool {
	if IsHardSafetyGap(gapType) {
		return true
	}
	for _, e := range extra {
		if e == gapType {
			return true
		}
	}
	return false
}

// MayDemote returns false for hard-safety types. Soft types may be demoted
// under gate_mode=warn.
func MayDemote(gapType string, blocking bool) bool {
	return MayDemoteWithExtra(gapType, blocking, nil)
}

// MayDemoteWithExtra returns false for hard-safety types (including any
// repository-configured extra hard-safety types). Soft types may be demoted
// under gate_mode=warn.
func MayDemoteWithExtra(gapType string, blocking bool, extra []string) bool {
	if !blocking {
		return false
	}
	if IsHardSafetyGapWithExtra(gapType, extra) {
		return false
	}
	return true
}
