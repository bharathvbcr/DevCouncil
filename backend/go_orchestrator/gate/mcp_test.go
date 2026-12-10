package gate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestEvaluateMCPAllowsRFC3986URIsWithoutShellSplitting(t *testing.T) {
	g := newGate(t, nil)
	task := &dc.Task{
		ID: "TASK-1",
		AllowedCommands: []string{
			"mcp_read_resource docs docs://api/items*",
			"mcp_call_tool weather/*",
			"mcp_list_tools docs",
			"mcp_list_resources docs",
		},
	}

	uri := "docs://api/items?limit=10&sort=asc#summary"
	d, err := g.EvaluateMCP(policy.MCPRequest{
		Operation: policy.MCPOpReadResource,
		Server:    "docs",
		URI:       uri,
	}, task)
	if err != nil {
		t.Fatalf("EvaluateMCP returned error: %v", err)
	}
	if d.Blocked() || d.Action != policy.Allow {
		t.Fatalf("expected allow for RFC 3986 URI with ?, &, #, got %+v", d)
	}
	wantTarget := "mcp_read_resource docs " + uri
	if d.Target != wantTarget {
		t.Fatalf("Target = %q, want %q", d.Target, wantTarget)
	}

	// Backward-compatible mcp_call_tool <server>/<tool> allowlist rule.
	d, err = g.EvaluateMCP(policy.MCPRequest{
		Operation: policy.MCPOpCallTool,
		Server:    "weather",
		Tool:      "forecast",
	}, task)
	if err != nil {
		t.Fatalf("EvaluateMCP(call_tool) error: %v", err)
	}
	if d.Blocked() || d.Action != policy.Allow {
		t.Fatalf("expected allow for mcp_call_tool weather/forecast, got %+v", d)
	}

	// mcp_list_tools and mcp_list_resources.
	for _, op := range []policy.MCPOperation{policy.MCPOpListTools, policy.MCPOpListResources} {
		d, err = g.EvaluateMCP(policy.MCPRequest{Operation: op, Server: "docs"}, task)
		if err != nil {
			t.Fatalf("EvaluateMCP(%s) error: %v", op, err)
		}
		if d.Blocked() || d.Action != policy.Allow {
			t.Fatalf("expected allow for %s docs, got %+v", op, d)
		}
	}
}

func TestEvaluateMCPGlobalAllowlistAndDenials(t *testing.T) {
	g := newGate(t, nil)
	g.GlobalAllowedCommands = []string{"mcp_read_resource docs *"}
	task := &dc.Task{ID: "TASK-2"}

	// Global allowlist matches parameterized URI.
	d, err := g.EvaluateMCP(policy.MCPRequest{
		Operation: policy.MCPOpReadResource,
		Server:    "docs",
		URI:       "docs://guide?page=2&lang=en#top",
	}, task)
	if err != nil {
		t.Fatalf("EvaluateMCP error: %v", err)
	}
	if d.Blocked() || d.Action != policy.Allow {
		t.Fatalf("expected global allowlist match, got %+v", d)
	}

	// Non-allowlisted server is soft-denied with RuleCommandNotAllowed.
	d, err = g.EvaluateMCP(policy.MCPRequest{
		Operation: policy.MCPOpCallTool,
		Server:    "other",
		Tool:      "exec",
	}, task)
	if err != nil {
		t.Fatalf("EvaluateMCP error: %v", err)
	}
	if !d.Blocked() || d.Rule != policy.RuleCommandNotAllowed || d.Severity != policy.Soft {
		t.Fatalf("expected soft RuleCommandNotAllowed, got %+v", d)
	}

	// Grant clears the soft denial on retry.
	_, err = g.RequestOverride(d, grants.Grantor{Authority: grants.Human, ID: "tester"}, "approved", task.ID)
	if err != nil {
		t.Fatalf("RequestOverride: %v", err)
	}
	d2, err := g.EvaluateMCP(policy.MCPRequest{
		Operation: policy.MCPOpCallTool,
		Server:    "other",
		Tool:      "exec",
	}, task)
	if err != nil {
		t.Fatalf("EvaluateMCP retry error: %v", err)
	}
	if d2.Blocked() || d2.GrantID == "" {
		t.Fatalf("expected grant-cleared allow on retry, got %+v", d2)
	}
}

func TestEvaluateMCPNoLeaseAndPostureDemotion(t *testing.T) {
	g := newGate(t, nil)
	d, err := g.EvaluateMCP(policy.MCPRequest{
		Operation: policy.MCPOpReadResource,
		Server:    "docs",
		URI:       "docs://api/items?limit=10&sort=asc#summary",
	}, nil)
	if err != nil {
		t.Fatalf("EvaluateMCP error: %v", err)
	}
	if !d.Blocked() || d.Rule != policy.RuleCommandNoLease {
		t.Fatalf("expected RuleCommandNoLease, got %+v", d)
	}

	// Under yolo posture, soft denial is demoted with Demoted set.
	yolo := newGate(t, map[string]string{flags.HarnessPosture: flags.PostureYolo})
	dy, err := yolo.EvaluateMCP(policy.MCPRequest{
		Operation: policy.MCPOpReadResource,
		Server:    "docs",
		URI:       "docs://api/items?limit=10&sort=asc#summary",
	}, nil)
	if err != nil {
		t.Fatalf("EvaluateMCP(yolo) error: %v", err)
	}
	if dy.Blocked() || dy.Demoted == "" {
		t.Fatalf("expected demoted allow under yolo, got %+v", dy)
	}
}

func TestEvaluateMCPRejectsInvalidStructuredInputs(t *testing.T) {
	g := newGate(t, nil)
	task := &dc.Task{ID: "TASK-3", AllowedCommands: []string{"*"}}

	cases := []policy.MCPRequest{
		{Operation: "", Server: "docs"},
		{Operation: "unknown_op", Server: "docs"},
		{Operation: policy.MCPOpListTools, Server: ""},
		{Operation: policy.MCPOpCallTool, Server: "docs", Tool: ""},
		{Operation: policy.MCPOpReadResource, Server: "docs", URI: ""},
		{Operation: policy.MCPOpReadResource, Server: "docs", URI: "docs://a\nb"},
		{Operation: policy.MCPOpCallTool, Server: "docs bad", Tool: "ok"},
	}
	for _, req := range cases {
		d, err := g.EvaluateMCP(req, task)
		if err != nil {
			t.Fatalf("EvaluateMCP(%+v) error: %v", req, err)
		}
		if !d.Blocked() || d.Severity != policy.Hard {
			t.Errorf("expected hard denial for invalid request %+v, got %+v", req, d)
		}
	}
}
