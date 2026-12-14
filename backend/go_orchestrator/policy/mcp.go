package policy

import (
	"fmt"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// MCPOperation identifies the kind of MCP operation being policy-gated.
type MCPOperation string

const (
	MCPOpListTools     MCPOperation = "mcp_list_tools"
	MCPOpCallTool      MCPOperation = "mcp_call_tool"
	MCPOpListResources MCPOperation = "mcp_list_resources"
	MCPOpReadResource  MCPOperation = "mcp_read_resource"
)

// MCPRequest describes a structured MCP operation for policy evaluation.
//
// Evaluating structured fields directly rather than passing a rendered string
// through EvaluateCommand avoids shell chain splitting, variable expansion,
// command substitution scanning, and redirection analysis — allowing standard
// RFC 3986 resource URIs containing '?', '&', and '#' while preserving backward
// compatibility with existing allowlist patterns such as
// "mcp_call_tool <server>/<tool>" and "mcp_read_resource <server> <uri>".
type MCPRequest struct {
	Operation MCPOperation
	Server    string
	Tool      string
	URI       string
}

// Target renders the canonical allowlist and audit target for req.
func (req MCPRequest) Target() string {
	switch req.Operation {
	case MCPOpListTools:
		return fmt.Sprintf("mcp_list_tools %s", req.Server)
	case MCPOpCallTool:
		return fmt.Sprintf("mcp_call_tool %s/%s", req.Server, req.Tool)
	case MCPOpListResources:
		return fmt.Sprintf("mcp_list_resources %s", req.Server)
	case MCPOpReadResource:
		return fmt.Sprintf("mcp_read_resource %s %s", req.Server, req.URI)
	default:
		return string(req.Operation)
	}
}

func hasControlOrSpace(s string) bool {
	for i := 0; i < len(s); i++ {
		b := s[i]
		if b <= 0x20 || b == 0x7f {
			return true
		}
	}
	return false
}

// EvaluateMCP evaluates a structured MCP operation directly against task and
// global allowlists without shell command-chain splitting.
func (g CommandGate) EvaluateMCP(req MCPRequest, task *dc.Task) (d Decision) {
	taskID := ""
	if task != nil {
		taskID = task.ID
	}
	target := req.Target()
	defer failClosed(&d, RuleCommandEngineUnavailable, target, taskID, g.HardRules)

	switch req.Operation {
	case MCPOpListTools, MCPOpListResources:
		if strings.TrimSpace(req.Server) == "" || hasControlOrSpace(req.Server) {
			return g.noteHardRules(deny(RuleCommandEmpty,
				"MCP operation requires a valid server name.", target, taskID))
		}
	case MCPOpCallTool:
		if strings.TrimSpace(req.Server) == "" || hasControlOrSpace(req.Server) ||
			strings.TrimSpace(req.Tool) == "" || hasControlOrSpace(req.Tool) {
			return g.noteHardRules(deny(RuleCommandEmpty,
				"MCP tool call requires valid server and tool names.", target, taskID))
		}
	case MCPOpReadResource:
		if strings.TrimSpace(req.Server) == "" || hasControlOrSpace(req.Server) ||
			strings.TrimSpace(req.URI) == "" || hasControlOrSpace(req.URI) {
			return g.noteHardRules(deny(RuleCommandEmpty,
				"MCP resource read requires a valid server name and URI.", target, taskID))
		}
	default:
		return g.noteHardRules(deny(RuleCommandEmpty,
			fmt.Sprintf("Unknown MCP operation %q.", req.Operation), target, taskID))
	}

	if len(target) > maxCommandBytes {
		return g.noteHardRules(deny(RuleCommandTooLong,
			fmt.Sprintf("MCP policy target is %d bytes; the limit is %d.", len(target), maxCommandBytes),
			fmt.Sprintf("<%d-byte mcp target>", len(target)), taskID))
	}

	if task == nil {
		return g.noteHardRules(deny(RuleCommandNoLease, noLeaseRemedy, target, ""))
	}

	m := matcherOf(g.Matcher)
	if m.any(task.AllowedCommands, target) {
		return g.noteHardRules(allow("MCP operation matches task allowed_commands.", target, task.ID))
	}
	if m.any(g.GlobalAllowedCommands, target) {
		return g.noteHardRules(allow("MCP operation matches global allowed commands.", target, task.ID))
	}

	return g.noteHardRules(deny(RuleCommandNotAllowed,
		"MCP operation is not in task or global allowlists.", target, task.ID))
}
