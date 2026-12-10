package policy

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func TestValidateRFC3986URI(t *testing.T) {
	valid := []string{
		"file:///etc/hosts",
		"https://docs.example.com/api/v1/items?page=2&limit=50#section-3",
		"mcp://server/resource?a=1&b=two%20words#frag",
		"git+ssh://git@github.com/org/repo.git?ref=main#L10-L20",
		"urn:example:animal:ferret:nose",
		"custom-1.2+scheme://[::1]:8080/path;param=1?k=v&k2=v2#top",
	}
	for _, u := range valid {
		if err := ValidateRFC3986URI(u); err != nil {
			t.Errorf("ValidateRFC3986URI(%q) returned unexpected error: %v", u, err)
		}
	}

	invalid := []string{
		"",
		"no-scheme/path",
		"1bad://host/path",
		"file:///x; rm -rf /",
		"file:///x && echo pwned",
		"file:///x\nmcp_read_resource demo file:///y",
		"file:///x`id`",
		"file:///x | cat",
		"https://example.com/bad%2Gescape",
		"https://example.com/bad%2",
		"https://example.com/space here",
		"https://example.com/" + strings.Repeat("a", MaxRFC3986URILen),
	}
	for _, u := range invalid {
		if err := ValidateRFC3986URI(u); err == nil {
			t.Errorf("ValidateRFC3986URI(%q) succeeded, want error", u)
		}
	}
}

func TestCapabilityGateEvaluatesRFC3986WithoutShellSplitting(t *testing.T) {
	task := &dc.Task{
		ID: "TASK-1",
		AllowedCommands: []string{
			"mcp_call_tool docs/*",
			"mcp_read_resource docs https://docs.example.com/*",
			"open_plugin analytics/*",
		},
	}
	g := CapabilityGate{HardRules: true}

	// Query strings (?, &) and fragments (#) must pass without shell splitting.
	uri := "https://docs.example.com/search?q=go&lang=en#results"
	d := g.EvaluateCapability(CapabilityRequest{
		Kind:   CapabilityMCPReadResource,
		Server: "docs",
		URI:    uri,
	}, task)
	if d.Blocked() {
		t.Fatalf("RFC 3986 URI with query & fragment was blocked: %+v", d)
	}
	if d.Target != "mcp_read_resource docs "+uri {
		t.Errorf("Target = %q", d.Target)
	}

	// Open Plugin capability matches allowlist.
	d = g.EvaluateCapability(CapabilityRequest{
		Kind:   CapabilityOpenPlugin,
		Server: "analytics",
		Tool:   "query_metrics",
	}, task)
	if d.Blocked() {
		t.Fatalf("allowed open_plugin was blocked: %+v", d)
	}

	// Disallowed MCP tool is soft-denied with RuleCapabilityNotAllowed.
	d = g.EvaluateCapability(CapabilityRequest{
		Kind:   CapabilityMCPTool,
		Server: "other",
		Tool:   "run",
	}, task)
	if !d.Blocked() || d.Rule != RuleCapabilityNotAllowed || d.Severity != Soft {
		t.Fatalf("disallowed tool = %+v, want soft deny %s", d, RuleCapabilityNotAllowed)
	}
	if !IsCapabilityRule(d.Rule) {
		t.Errorf("expected IsCapabilityRule(%s) = true", d.Rule)
	}

	// No task lease produces soft deny RuleCapabilityNoLease.
	d = g.EvaluateCapability(CapabilityRequest{
		Kind:   CapabilityMCPTool,
		Server: "docs",
		Tool:   "search",
	}, nil)
	if !d.Blocked() || d.Rule != RuleCapabilityNoLease || d.Severity != Soft {
		t.Fatalf("no lease = %+v, want soft deny %s", d, RuleCapabilityNoLease)
	}

	// Malformed URI is hard-denied with RuleCapabilityMalformed.
	d = g.EvaluateCapability(CapabilityRequest{
		Kind:   CapabilityMCPReadResource,
		Server: "docs",
		URI:    "file:///x; rm -rf /",
	}, task)
	if !d.Blocked() || d.Rule != RuleCapabilityMalformed || d.Severity != Hard {
		t.Fatalf("malformed URI = %+v, want hard deny %s", d, RuleCapabilityMalformed)
	}
}
