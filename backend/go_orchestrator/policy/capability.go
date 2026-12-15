package policy

import (
	"fmt"
	"net/url"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// CapabilityKind identifies the class of external capability being evaluated.
type CapabilityKind string

const (
	CapabilityMCPListTools     CapabilityKind = "mcp_list_tools"
	CapabilityMCPTool          CapabilityKind = "mcp_call_tool"
	CapabilityMCPListResources CapabilityKind = "mcp_list_resources"
	CapabilityMCPReadResource  CapabilityKind = "mcp_read_resource"
	CapabilityOpenPlugin       CapabilityKind = "open_plugin"
)

// CapabilityRequest is a structured authorization request for an external
// capability (MCP tool, MCP resource, or Open Plugin). Evaluating it directly
// avoids synthetic shell command formatting and shell command-chain splitting.
type CapabilityRequest struct {
	Kind   CapabilityKind `json:"kind"`
	Server string         `json:"server"`
	Tool   string         `json:"tool,omitempty"`
	URI    string         `json:"uri,omitempty"`
}

// Target renders the canonical allowlistable target string for this capability.
// The format is stable and compatible with operator allowlist patterns such as
// "mcp_call_tool weather/*", "mcp_list_resources weather", and
// "mcp_read_resource weather *".
func (r CapabilityRequest) Target() string {
	switch r.Kind {
	case CapabilityMCPListTools:
		return fmt.Sprintf("mcp_list_tools %s", r.Server)
	case CapabilityMCPTool:
		return fmt.Sprintf("mcp_call_tool %s/%s", r.Server, r.Tool)
	case CapabilityMCPListResources:
		return fmt.Sprintf("mcp_list_resources %s", r.Server)
	case CapabilityMCPReadResource:
		return fmt.Sprintf("mcp_read_resource %s %s", r.Server, r.URI)
	case CapabilityOpenPlugin:
		if r.Tool != "" {
			return fmt.Sprintf("open_plugin %s/%s", r.Server, r.Tool)
		}
		return fmt.Sprintf("open_plugin %s", r.Server)
	default:
		return fmt.Sprintf("%s %s", r.Kind, r.Server)
	}
}

const (
	maxCapabilityNameLen = 256
	// MaxRFC3986URILen bounds resource URIs accepted by the capability gate.
	MaxRFC3986URILen = 2048
)

// ValidateCapabilityName verifies that a server, tool, or plugin identifier
// uses only safe identifier characters and stays within maxCapabilityNameLen.
func ValidateCapabilityName(kind, name string) error {
	if strings.TrimSpace(name) == "" {
		return fmt.Errorf("%s is required", kind)
	}
	if len(name) > maxCapabilityNameLen {
		return fmt.Errorf("%s is %d bytes, past the %d-byte limit", kind, len(name), maxCapabilityNameLen)
	}
	for _, r := range name {
		switch {
		case r >= 'a' && r <= 'z', r >= 'A' && r <= 'Z', r >= '0' && r <= '9':
		case r == '_' || r == '-' || r == '.' || r == ':':
		default:
			return fmt.Errorf("%s %q contains %q; names are limited to letters, digits, and _-.:", kind, name, r)
		}
	}
	return nil
}

// ValidateRFC3986URI validates raw strictly against RFC 3986 URI syntax.
// Query strings ('?', '&') and fragments ('#') are supported natively without
// shell escaping, while whitespace, control characters, non-ASCII, invalid
// percent-encodings, missing/invalid schemes, and over-length URIs are refused.
func ValidateRFC3986URI(raw string) error {
	if raw == "" {
		return fmt.Errorf("uri is required")
	}
	if len(raw) > MaxRFC3986URILen {
		return fmt.Errorf("uri is %d bytes, past the %d-byte limit", len(raw), MaxRFC3986URILen)
	}
	colon := strings.IndexByte(raw, ':')
	if colon <= 0 {
		return fmt.Errorf("uri %q is missing a valid RFC 3986 scheme", raw)
	}
	// RFC 3986 Section 3.1: scheme = ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )
	for i := 0; i < colon; i++ {
		c := raw[i]
		isAlpha := (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z')
		isDigit := c >= '0' && c <= '9'
		if i == 0 && !isAlpha {
			return fmt.Errorf("uri %q has invalid scheme start %q", raw, c)
		}
		if !isAlpha && !isDigit && c != '+' && c != '-' && c != '.' {
			return fmt.Errorf("uri %q has invalid scheme character %q", raw, c)
		}
	}
	// RFC 3986 Section 2: only unreserved, gen-delims, sub-delims, and valid
	// pct-encoded triplets ("%HEXDIG HEXDIG") are permitted.
	for i := 0; i < len(raw); i++ {
		c := raw[i]
		if c == '%' {
			if i+2 >= len(raw) || !isHexDigit(raw[i+1]) || !isHexDigit(raw[i+2]) {
				return fmt.Errorf("uri %q contains invalid percent-encoding at offset %d", raw, i)
			}
			i += 2
			continue
		}
		if !isRFC3986Char(c) {
			return fmt.Errorf("uri %q contains non-RFC-3986 character %q", raw, c)
		}
	}
	// Validate overall URI structure (including bracketed IPv6 host syntax, etc.).
	parsed, err := url.Parse(raw)
	if err != nil || parsed.Scheme == "" {
		return fmt.Errorf("uri %q is not a valid RFC 3986 URI: %v", raw, err)
	}
	return nil
}

func isHexDigit(c byte) bool {
	return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')
}

func isRFC3986Char(c byte) bool {
	if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') {
		return true
	}
	switch c {
	// unreserved
	case '-', '.', '_', '~':
		return true
	// gen-delims
	case ':', '/', '?', '#', '[', ']', '@':
		return true
	// sub-delims
	case '!', '$', '&', '\'', '(', ')', '*', '+', ',', ';', '=':
		return true
	default:
		return false
	}
}

// Validate checks that req is well-formed for its CapabilityKind.
func (r CapabilityRequest) Validate() error {
	switch r.Kind {
	case CapabilityMCPListTools, CapabilityMCPListResources:
		return ValidateCapabilityName("server_name", r.Server)
	case CapabilityMCPTool:
		if err := ValidateCapabilityName("server_name", r.Server); err != nil {
			return err
		}
		return ValidateCapabilityName("tool_name", r.Tool)
	case CapabilityMCPReadResource:
		if err := ValidateCapabilityName("server_name", r.Server); err != nil {
			return err
		}
		return ValidateRFC3986URI(r.URI)
	case CapabilityOpenPlugin:
		if err := ValidateCapabilityName("plugin_name", r.Server); err != nil {
			return err
		}
		if r.Tool != "" {
			return ValidateCapabilityName("tool_name", r.Tool)
		}
		return nil
	default:
		return fmt.Errorf("unknown capability kind %q", r.Kind)
	}
}

// CapabilityGate evaluates structured external capability requests against task
// and global allowlists without shell command-chain parsing.
type CapabilityGate struct {
	GlobalAllowedCapabilities []string
	HardRules                 bool
	Matcher                   Matcher
}

// EvaluateCapability judges one structured capability request.
func (g CapabilityGate) EvaluateCapability(req CapabilityRequest, task *dc.Task) (d Decision) {
	taskID := ""
	if task != nil {
		taskID = task.ID
	}
	target := req.Target()
	defer failClosed(&d, RuleCapabilityEngineUnavailable, target, taskID, g.HardRules)

	if err := req.Validate(); err != nil {
		return deny(RuleCapabilityMalformed, err.Error(), target, taskID)
	}

	if task == nil {
		return deny(RuleCapabilityNoLease,
			"External capability calls require an active task lease. Acquire one with the "+
				"`devcouncil_checkout_task` tool.",
			target, "")
	}

	m := matcherOf(g.Matcher)
	if m.any(task.AllowedCommands, target) {
		return allow("Capability matches task allowed capabilities.", target, task.ID)
	}
	if m.any(g.GlobalAllowedCapabilities, target) {
		return allow("Capability matches global allowed capabilities.", target, task.ID)
	}

	return deny(RuleCapabilityNotAllowed,
		"Capability is not in task or global allowlists.", target, task.ID)
}
