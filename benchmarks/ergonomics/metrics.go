package main

import "strings"

// RunErgonomics holds the 4 canonical ergonomics metrics and supporting counts for one run.
type RunErgonomics struct {
	SourceFormat       string  `json:"source_format"`
	SourcePath         string  `json:"source_path,omitempty"`
	TaskID             string  `json:"task_id,omitempty"`
	Arm                string  `json:"arm,omitempty"`
	Rep                int     `json:"rep"`
	CallsToFirstUseful int     `json:"calls_to_first_useful_answer"`
	WrongToolRate      float64 `json:"wrong_tool_rate"`
	GrepFallbackRate   float64 `json:"grep_fallback_rate"`
	ToolOutputTokens   int     `json:"tool_output_tokens"`
	ToolOutputBytes    int     `json:"tool_output_bytes"`
	TotalToolCalls     int     `json:"total_tool_calls"`
	WrongToolCalls     int     `json:"wrong_tool_calls"`
	GrepCalls          int     `json:"grep_calls"`
	GrepFallbackCalls  int     `json:"grep_fallback_calls"`
	HasUsefulAnswer    bool    `json:"has_useful_answer"`
	BadLines           int     `json:"bad_lines"`
}

// wrongToolMarkers identify wrong-tool, schema, policy-denial, or harness-refusal
// failures in tool results without counting routine runtime errors (e.g., failing
// tests, grep exit-1, or missing files).
var wrongToolMarkers = []string{
	"refused, not run:",
	"harness: refused",
	"call was refused",
	"tool call refused",
	"refused by the gate",
	"refused by policy",
	"denied by policy",
	"policy denied",
	"blocked by policy",
	"policy refusal",
	"not allowed by policy",
	"permission denied by policy",
	"unknown tool",
	"tool not found",
	"invalid tool",
	"no such tool",
	"tool not allowed",
	"tool is not active",
	"not active in this session",
	"invalid arguments",
	"invalid input",
	"input validation",
	"schema validation",
	"missing required",
	"additional properties",
	"additionalproperties",
}

func isWrongToolResult(ev CanonicalEvent) bool {
	lower := strings.ToLower(ev.Text)
	for _, marker := range wrongToolMarkers {
		if strings.Contains(lower, marker) {
			return true
		}
	}
	return false
}

// ComputeRunMetrics computes all 4 canonical transcript ergonomics metrics from a
// normalized CanonicalTranscript.
func ComputeRunMetrics(t CanonicalTranscript) RunErgonomics {
	out := RunErgonomics{
		SourceFormat: t.SourceFormat,
		SourcePath:   t.SourcePath,
		TaskID:       t.TaskID,
		Arm:          t.Arm,
		Rep:          t.Rep,
		BadLines:     t.BadLines,
	}

	sawStructuredOrError := false
	foundFirstUseful := false
	toolCallsBeforeFirstUseful := 0

	for _, ev := range t.Events {
		switch ev.Kind {
		case EventToolCall:
			out.TotalToolCalls++
			if !foundFirstUseful {
				toolCallsBeforeFirstUseful++
			}
			switch ev.CanonicalTool {
			case "devmap", "batch":
				sawStructuredOrError = true
			case "grep":
				out.GrepCalls++
				if sawStructuredOrError {
					out.GrepFallbackCalls++
				}
			}
		case EventToolResult:
			out.ToolOutputBytes += ev.OutputBytes
			out.ToolOutputTokens += ev.OutputTokens
			if isWrongToolResult(ev) {
				out.WrongToolCalls++
				sawStructuredOrError = true
			}
		case EventFinalAnswer:
			if !foundFirstUseful && !ev.IsError && strings.TrimSpace(ev.Text) != "" {
				foundFirstUseful = true
				out.HasUsefulAnswer = true
				out.CallsToFirstUseful = toolCallsBeforeFirstUseful
			}
		}
	}

	if out.TotalToolCalls > 0 {
		out.WrongToolRate = float64(out.WrongToolCalls) / float64(out.TotalToolCalls)
		out.GrepFallbackRate = float64(out.GrepFallbackCalls) / float64(out.TotalToolCalls)
	}
	return out
}
