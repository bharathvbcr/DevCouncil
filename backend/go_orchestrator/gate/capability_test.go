package gate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestGateEvaluateCapabilitySeamsAndGrants(t *testing.T) {
	g := newGate(t, nil)

	task := &dc.Task{ID: "TASK-CAP-1"}
	req := policy.CapabilityRequest{
		Kind:   policy.CapabilityMCPReadResource,
		Server: "docs",
		URI:    "https://docs.example.com/guide?version=2&fmt=md#auth",
	}

	// Strict posture blocks capability not in allowlist.
	d, err := g.EvaluateCapability(req, task)
	if err != nil {
		t.Fatal(err)
	}
	if !d.Blocked() || d.Rule != policy.RuleCapabilityNotAllowed {
		t.Fatalf("expected soft denial, got %+v", d)
	}

	// Human override clears exact capability target (including ?, &, #).
	grant, err := g.RequestOverride(d, grants.Grantor{Authority: grants.Human, ID: "op"}, "reviewed URI", task.ID)
	if err != nil {
		t.Fatalf("RequestOverride failed: %v", err)
	}
	d2, err := g.EvaluateCapability(req, task)
	if err != nil {
		t.Fatal(err)
	}
	if d2.Blocked() || d2.GrantID != grant.ID {
		t.Fatalf("expected grant %s to clear capability, got %+v", grant.ID, d2)
	}

	// Malformed URI is a hard denial that cannot be granted.
	badReq := policy.CapabilityRequest{
		Kind:   policy.CapabilityMCPReadResource,
		Server: "docs",
		URI:    "file:///x && id",
	}
	dBad, err := g.EvaluateCapability(badReq, task)
	if err != nil {
		t.Fatal(err)
	}
	if !dBad.Blocked() || dBad.Severity != policy.Hard {
		t.Fatalf("expected hard denial for malformed URI, got %+v", dBad)
	}
	if _, err := g.RequestOverride(dBad, grants.Grantor{Authority: grants.Human, ID: "op"}, "try", task.ID); err == nil {
		t.Fatal("hard capability denial should not be grantable")
	}

	rep := g.Report()
	if rep.Total != 3 || rep.Granted != 1 || rep.Denied != 2 {
		t.Errorf("unexpected report counts: %+v", rep)
	}
}
