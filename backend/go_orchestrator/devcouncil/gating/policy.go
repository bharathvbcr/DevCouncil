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
	// Enforced diff coverage that could not be measured (missing profile,
	// incomplete profile, or failed coverage collection) must never be demoted
	// under advisory/warn modes: absence of coverage evidence is not a pass.
	"coverage_unmeasured": {},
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

// MayDemote returns false for hard-safety types. Soft types may be demoted
// under gate_mode=warn.
func MayDemote(gapType string, blocking bool) bool {
	if !blocking {
		return false
	}
	if IsHardSafetyGap(gapType) {
		return false
	}
	return true
}
