//go:build !unix || !cgo

package gussetfn

import (
	"context"
	"errors"
	"testing"
)

// Without the engine nothing is allowed and nothing leaks.
func TestFloorWithoutTheEngineFailsClosed(t *testing.T) {
	ctx := context.Background()
	v, err := EvaluateFloor(ctx, FloorRequest{GateProfile: "floor", ActionKind: "press", Effect: "read", TargetName: "Search", RiskThreshold: 1})
	if !errors.Is(err, ErrUnsupported) || v.Decision != FloorDecisionConfirm || v.Code != FloorCodeFailClosed {
		t.Errorf("EvaluateFloor = %+v, %v", v, err)
	}
	if got, err := RedactAuthorization(ctx, "Bearer SECRET"); !errors.Is(err, ErrUnsupported) || got != RedactedValue {
		t.Errorf("RedactAuthorization = %q, %v", got, err)
	}
	for name, err := range map[string]error{
		"ValidateRiskThreshold": ValidateRiskThreshold(ctx, 0.5),
		"FloorSelfTestPanic":    FloorSelfTestPanic(ctx),
		"CheckPolicyGate":       CheckPolicyGate(ctx),
	} {
		if !errors.Is(err, ErrUnsupported) {
			t.Errorf("%s = %v, want ErrUnsupported", name, err)
		}
	}
}
