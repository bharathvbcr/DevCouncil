package gussetfn

// The floor: what an unattended run may never do without a person. The
// verdicts are made in Rust (rust/gusset-engine/floor-safety); these are the
// types a host sees, in every build. A build without the engine answers
// ErrUnsupported and a FloorDecisionConfirm verdict.

// FloorDecision is what an unattended run may do with a pending action. The
// zero value is no decision; treat it, and anything unknown, as
// FloorDecisionConfirm.
type FloorDecision string

const (
	// FloorDecisionAllow lets the action go ahead without a person.
	FloorDecisionAllow FloorDecision = "allow"
	// FloorDecisionFloorUnasked refuses the action and lets the run go on.
	FloorDecisionFloorUnasked FloorDecision = "floor_unasked"
	// FloorDecisionConfirm stops the run until a person decides.
	FloorDecisionConfirm FloorDecision = "confirm"
)

// Verdict codes. An allow has none.
const (
	// FloorCodeProtected: the action is in a protected category.
	FloorCodeProtected = "FLOOR_PROTECTED"
	// FloorCodeUnasked: nobody asked for the action.
	FloorCodeUnasked = "FLOOR_UNASKED"
	// FloorCodeRiskThreshold: the risk score reached the threshold.
	FloorCodeRiskThreshold = "RISK_THRESHOLD"
	// FloorCodeStrictPolicy: the strict profile sends every gate to a person.
	FloorCodeStrictPolicy = "STRICT_POLICY"
	// FloorCodeHumanRequired: the run stopped for something only a person can
	// settle, such as an action whose outcome is unknown.
	FloorCodeHumanRequired = "HUMAN_REQUIRED"
	// FloorCodeUnclassified: the request does not show what the action does.
	FloorCodeUnclassified = "UNCLASSIFIED"
	// FloorCodeFailClosed: there is no verdict; EvaluateFloor returned an error.
	FloorCodeFailClosed = "FAIL_CLOSED"
)

// FloorRequest is one pending action. The send, delete, purchase, payment and
// credential categories are always protected; FloorCategories only adds more.
type FloorRequest struct {
	// GateProfile is "strict" or "floor".
	GateProfile string `json:"gate_profile"`
	// ActionKind is the step kind, such as "press".
	ActionKind string `json:"action_kind"`
	// Effect is "read" or "change".
	Effect string `json:"effect"`
	// TargetName is the control's label. An identifier put here for a control
	// that has no label (run-7:press, btn_7, saveButton) is recognised by its
	// shape and never allowed. With Effect "change" the label must also be made
	// of words the engine knows to be routine; any other word needs a person.
	TargetName string `json:"target_name"`
	TargetRole string `json:"target_role"`
	// Reason is why the run stopped at this gate. One that says an outcome is
	// open needs a person, with FloorCodeHumanRequired.
	Reason string `json:"reason"`
	// RiskScore and RiskThreshold are in [0, 1]. A score at or above the
	// threshold needs a person.
	RiskScore       float64  `json:"risk_score"`
	RiskThreshold   float64  `json:"risk_threshold"`
	FloorCategories []string `json:"floor_categories"`
	// Unasked marks an action that is not part of what the run was asked to do.
	Unasked bool `json:"unasked"`
}

// FloorVerdict is the answer. Reason is a sentence for a person and never
// quotes the request's labels.
type FloorVerdict struct {
	Decision FloorDecision `json:"decision"`
	Code     string        `json:"code,omitempty"`
	Category string        `json:"category,omitempty"`
	Reason   string        `json:"reason,omitempty"`
}

// RedactedValue stands in for a credential.
const RedactedValue = "[REDACTED]"

// failClosed is the verdict that goes with every error.
func failClosed() FloorVerdict {
	return FloorVerdict{
		Decision: FloorDecisionConfirm,
		Code:     FloorCodeFailClosed,
		Reason:   "the floor evaluator gave no verdict",
	}
}
