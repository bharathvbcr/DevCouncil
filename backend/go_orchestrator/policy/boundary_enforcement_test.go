package policy

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

type stubSubsystemMap struct {
	areas map[string]string
}

func (s stubSubsystemMap) AreaForPath(p string) (string, bool) {
	a, ok := s.areas[p]
	return a, ok
}
func (s stubSubsystemMap) AreNeighbors(a, b string) bool { return a == b }
func (s stubSubsystemMap) NeighborsArePermissive() bool  { return false }

func TestFileGateEnforcesBoundaryViolationsAndFailsClosedWhenUnavailable(t *testing.T) {
	root := t.TempDir()
	task := &dc.Task{
		ID: "T-BOUNDARY",
		PlannedFiles: []dc.PlannedFile{
			{Path: "policy/core/gate.go", AllowedChange: dc.ChangeModify},
			{Path: "verify/ok.go", AllowedChange: dc.ChangeModify},
		},
	}
	subs := stubSubsystemMap{
		areas: map[string]string{
			"policy/core/gate.go": "policy/core",
			"verify/ok.go":        "verify/core",
		},
	}

	g := FileGate{
		Root:              root,
		Subsystems:        subs,
		HardRules:         true,
		EnforceBoundaries: true,
		BoundaryViolations: []BoundaryViolation{
			{
				SourceSubsystem: "policy/core",
				TargetSubsystem: "storage/db",
				SourceFile:      "policy/core/gate.go",
				RuleFrom:        "policy/*",
				RuleTo:          "storage/*",
				Action:          "deny",
				Reason:          "policy must not import storage",
			},
		},
	}

	// File in violating subsystem is denied.
	dBlocked := g.EvaluateFileChange("policy/core/gate.go", task, dc.OpModify, false)
	if !dBlocked.Blocked() || dBlocked.Rule != RuleArchitectureBoundaryViolation {
		t.Fatalf("expected RuleArchitectureBoundaryViolation denial, got %+v", dBlocked)
	}

	// File in clean subsystem is allowed.
	dClean := g.EvaluateFileChange("verify/ok.go", task, dc.OpModify, false)
	if dClean.Blocked() {
		t.Fatalf("expected clean subsystem file to be allowed, got %+v", dClean)
	}

	// Unavailable arch-check fails closed with degraded denial.
	gUnavail := FileGate{
		Root:                     root,
		Subsystems:               subs,
		HardRules:                true,
		EnforceBoundaries:        true,
		BoundaryCheckUnavailable: true,
	}
	dUnavail := gUnavail.EvaluateFileChange("verify/ok.go", task, dc.OpModify, false)
	if !dUnavail.Blocked() || dUnavail.Rule != RuleArchitectureBoundaryViolation {
		t.Fatalf("expected fail-closed denial when arch-check unavailable, got %+v", dUnavail)
	}
	foundDegraded := false
	for _, deg := range dUnavail.Degraded {
		if deg == "arch_check.unavailable" {
			foundDegraded = true
		}
	}
	if !foundDegraded {
		t.Fatalf("expected arch_check.unavailable in Degraded, got %v", dUnavail.Degraded)
	}
}
