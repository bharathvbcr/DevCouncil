package main

import (
	"bufio"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"io"
	"path"
	"regexp"
	"strings"
)

// RunMetrics is what one Claude Code stream-json transcript reduces to.
// Every token count is summed over every model the session used (the main
// model, subagents and any background model), taken from the result event's
// modelUsage, because the result's top-level usage covers the main thread only.
//
// A session can emit more than one result event: a background task that ends
// after the agent's answer wakes it for another turn, and that turn ends in its
// own result. Measured on Claude Code 2.1.332 (pilot manvi-lease-owner V, three
// result events): modelUsage and total_cost_usd are cumulative for the session
// (cost 0.056, 0.183, 0.188; cache reads 136332, 136332, 161168, the last step
// equal to that event's own usage), while num_turns and usage are per segment.
// So usage and cost come from the last result event, turns are summed, and the
// answer graded is every result's text in order.
type RunMetrics struct {
	CostUSD            float64             `json:"cost_usd"`
	InputTokens        int64               `json:"input_tokens"`
	CacheReadTokens    int64               `json:"cache_read_tokens"`
	CacheWriteTokens   int64               `json:"cache_write_tokens"`
	OutputTokens       int64               `json:"output_tokens"`
	TotalTokens        int64               `json:"total_tokens"`
	Turns              int                 `json:"turns"`
	ToolCalls          int                 `json:"tool_calls"`
	ToolCounts         map[string]int      `json:"tool_counts"`
	MCPCalls           int                 `json:"mcp_calls"`
	DevmapShell        int                 `json:"devmap_shell"`
	DevcouncilMCPCalls int                 `json:"devcouncil_mcp_calls,omitempty"`
	VerifyCalls        int                 `json:"verify_calls,omitempty"`
	StopgateCalls      int                 `json:"stopgate_calls,omitempty"`
	GateBlocks         int                 `json:"gate_blocks,omitempty"`
	BlockingGaps       int                 `json:"blocking_gaps,omitempty"`
	RepairTurns        int                 `json:"repair_turns,omitempty"`
	ModelUsage         map[string]ModelUse `json:"model_usage"`
	MCPServers         []string            `json:"mcp_servers"`
	Model              string              `json:"model"`
	ResultSubtype      string              `json:"result_subtype"`
	IsError            bool                `json:"is_error"`
	FinalText          string              `json:"final_text"`
	SawResult          bool                `json:"saw_result"`
	ResultEvents       int                 `json:"result_events"`
	BadLines           int                 `json:"bad_lines"`
	// ToolInputs holds every tool call's input as JSON text, for the
	// answer-leak check; it is not written to the row.
	ToolInputs []string `json:"-"`
}

// ModelUse is one model's row of the result event's modelUsage.
type ModelUse struct {
	InputTokens              int64   `json:"inputTokens"`
	OutputTokens             int64   `json:"outputTokens"`
	CacheReadInputTokens     int64   `json:"cacheReadInputTokens"`
	CacheCreationInputTokens int64   `json:"cacheCreationInputTokens"`
	CostUSD                  float64 `json:"costUSD"`
}

type streamEvent struct {
	Type         string              `json:"type"`
	Subtype      string              `json:"subtype"`
	Model        string              `json:"model"`
	MCPServers   []mcpServer         `json:"mcp_servers"`
	Message      *streamMessage      `json:"message"`
	TotalCostUSD float64             `json:"total_cost_usd"`
	NumTurns     int                 `json:"num_turns"`
	IsError      bool                `json:"is_error"`
	Result       string              `json:"result"`
	ModelUsage   map[string]ModelUse `json:"modelUsage"`
	Usage        *usage              `json:"usage"`
}

type mcpServer struct {
	Name   string `json:"name"`
	Status string `json:"status"`
}

type streamMessage struct {
	Content []contentBlock `json:"content"`
}

type contentBlock struct {
	Type      string         `json:"type"`
	ID        string         `json:"id"`
	ToolUseID string         `json:"tool_use_id"`
	Name      string         `json:"name"`
	Text      string         `json:"text"`
	Input     map[string]any `json:"input"`
	Content   jsontext.Value `json:"content"`
}

type usage struct {
	InputTokens              int64 `json:"input_tokens"`
	OutputTokens             int64 `json:"output_tokens"`
	CacheReadInputTokens     int64 `json:"cache_read_input_tokens"`
	CacheCreationInputTokens int64 `json:"cache_creation_input_tokens"`
}

// ParseStream reduces a stream-json transcript. Lines that are not JSON are
// counted, never silently dropped; a transcript without a result event is
// reported as such (SawResult false) and is invalid upstream.
func ParseStream(r io.Reader) RunMetrics {
	m := RunMetrics{ToolCounts: map[string]int{}, ModelUsage: map[string]ModelUse{}}
	toolUseKind := map[string]string{}
	inRepair := false
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 1<<20), 64<<20)
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var e streamEvent
		if err := json.Unmarshal([]byte(line), &e); err != nil {
			m.BadLines++
			continue
		}
		switch e.Type {
		case "system":
			if e.Subtype == "init" {
				m.Model = e.Model
				for _, s := range e.MCPServers {
					m.MCPServers = append(m.MCPServers, s.Name+":"+s.Status)
				}
			}
		case "assistant":
			if e.Message == nil {
				continue
			}
			hasToolUse := false
			for _, b := range e.Message.Content {
				if b.Type != "tool_use" {
					continue
				}
				hasToolUse = true
				m.ToolCalls++
				m.ToolCounts[b.Name]++
				if in, err := json.Marshal(b.Input); err == nil {
					m.ToolInputs = append(m.ToolInputs, string(in))
				}
				if strings.HasPrefix(b.Name, "mcp__") {
					m.MCPCalls++
				}
				if strings.HasPrefix(b.Name, "mcp__devcouncil__") {
					m.DevcouncilMCPCalls++
					switch {
					case isStopgateToolName(b.Name):
						m.StopgateCalls++
						if b.ID != "" {
							toolUseKind[b.ID] = "stopgate_mcp"
						}
					case isVerifyToolName(b.Name):
						m.VerifyCalls++
						if b.ID != "" {
							toolUseKind[b.ID] = "verify_mcp"
						}
					default:
						if b.ID != "" {
							toolUseKind[b.ID] = "devcouncil_mcp"
						}
					}
				}
				if b.Name == "Bash" {
					cmd, _ := b.Input["command"].(string)
					if mentionsDevmap(cmd) {
						m.DevmapShell++
					}
					v := mentionsVerify(cmd)
					sg := mentionsStopgate(cmd)
					if v {
						m.VerifyCalls++
					}
					if sg {
						m.StopgateCalls++
					}
					if b.ID != "" {
						switch {
						case sg:
							toolUseKind[b.ID] = "bash_stopgate"
						case v:
							toolUseKind[b.ID] = "bash_verify"
						}
					}
				}
			}
			if inRepair && hasToolUse {
				m.RepairTurns++
			}
		case "user":
			if e.Message == nil {
				continue
			}
			for _, b := range e.Message.Content {
				if b.Type != "tool_result" {
					continue
				}
				kind := toolUseKind[b.ToolUseID]
				if kind == "" {
					continue
				}
				text := extractToolResultText(b.Content)
				if text == "" {
					continue
				}
				gr := parseGateResult(text)
				if gr.hasStopDecision && kind == "devcouncil_mcp" {
					m.StopgateCalls++
				}
				m.BlockingGaps += gr.blockingGaps
				if gr.blocked {
					m.GateBlocks++
					inRepair = true
				} else if gr.parsed {
					inRepair = false
				}
			}
		case "result":
			m.SawResult = true
			m.ResultEvents++
			m.ResultSubtype = e.Subtype
			m.IsError = m.IsError || e.IsError
			m.CostUSD = e.TotalCostUSD // cumulative for the session
			m.Turns += e.NumTurns      // per segment
			if e.Result != "" {
				if m.FinalText != "" {
					m.FinalText += "\n"
				}
				m.FinalText += e.Result
			}
			if len(e.ModelUsage) > 0 {
				// Cumulative for the session: the last event replaces, never adds.
				m.ModelUsage = e.ModelUsage
				m.InputTokens, m.OutputTokens, m.CacheReadTokens, m.CacheWriteTokens = 0, 0, 0, 0
				for _, u := range e.ModelUsage {
					m.InputTokens += u.InputTokens
					m.OutputTokens += u.OutputTokens
					m.CacheReadTokens += u.CacheReadInputTokens
					m.CacheWriteTokens += u.CacheCreationInputTokens
				}
			} else if e.Usage != nil && len(m.ModelUsage) == 0 {
				// Top-level usage is per segment, so segments add.
				m.InputTokens += e.Usage.InputTokens
				m.OutputTokens += e.Usage.OutputTokens
				m.CacheReadTokens += e.Usage.CacheReadInputTokens
				m.CacheWriteTokens += e.Usage.CacheCreationInputTokens
			}
		}
	}
	if err := sc.Err(); err != nil {
		m.BadLines++
	}
	m.TotalTokens = m.InputTokens + m.CacheReadTokens + m.CacheWriteTokens + m.OutputTokens
	return m
}

func isVerifyToolName(name string) bool {
	l := strings.ToLower(name)
	return strings.Contains(l, "verify")
}

func isStopgateToolName(name string) bool {
	l := strings.ToLower(name)
	return strings.Contains(l, "stopgate") || strings.Contains(l, "stop_gate")
}

func extractToolResultText(raw jsontext.Value) string {
	if len(raw) == 0 {
		return ""
	}
	var s string
	if json.Unmarshal(raw, &s) == nil {
		return s
	}
	var blocks []struct {
		Type string `json:"type"`
		Text string `json:"text"`
	}
	if json.Unmarshal(raw, &blocks) == nil {
		var parts []string
		for _, b := range blocks {
			if b.Text != "" {
				parts = append(parts, b.Text)
			}
		}
		return strings.Join(parts, "\n")
	}
	return ""
}

type gateResultInfo struct {
	parsed          bool
	hasStopDecision bool
	blockingGaps    int
	blocked         bool
}

func parseBlockingGapsField(raw jsontext.Value) int {
	if len(raw) == 0 {
		return 0
	}
	var n int
	if json.Unmarshal(raw, &n) == nil && n > 0 {
		return n
	}
	var arr []jsontext.Value
	if json.Unmarshal(raw, &arr) == nil {
		return len(arr)
	}
	return 0
}

// parseGateResult extracts verification-gate telemetry from a devcouncil
// verify, dcverify, or stopgate JSON payload.
func parseGateResult(text string) gateResultInfo {
	var info gateResultInfo
	trimmed := strings.TrimSpace(text)
	if idx := strings.IndexByte(trimmed, '{'); idx >= 0 {
		trimmed = trimmed[idx:]
	}
	var payload struct {
		Allow            *bool          `json:"allow"`
		Passed           *bool          `json:"passed"`
		StopDecision     string         `json:"stop_decision"`
		Status           string         `json:"status"`
		BlockingGapCount int            `json:"blocking_gap_count"`
		BlockingGaps     jsontext.Value `json:"blocking_gaps"`
		BlockedTasks     int            `json:"blocked_tasks"`
		Tasks            []struct {
			Status           string         `json:"status"`
			BlockingGapCount int            `json:"blocking_gap_count"`
			BlockingGaps     jsontext.Value `json:"blocking_gaps"`
		} `json:"tasks"`
		Decision *struct {
			Allow            *bool          `json:"allow"`
			StopDecision     string         `json:"stop_decision"`
			Status           string         `json:"status"`
			BlockingGapCount int            `json:"blocking_gap_count"`
			BlockingGaps     jsontext.Value `json:"blocking_gaps"`
		} `json:"decision"`
	}
	if err := json.Unmarshal([]byte(trimmed), &payload); err != nil {
		return info
	}
	info.parsed = true
	if payload.StopDecision != "" {
		info.hasStopDecision = true
	}
	topGaps := payload.BlockingGapCount
	if topGaps == 0 {
		topGaps = parseBlockingGapsField(payload.BlockingGaps)
	}
	var taskGaps int
	for _, t := range payload.Tasks {
		tg := t.BlockingGapCount
		if tg == 0 {
			tg = parseBlockingGapsField(t.BlockingGaps)
		}
		if tg > 0 {
			taskGaps += tg
		}
		if t.Status == "blocked" {
			info.blocked = true
		}
	}
	var decGaps int
	if d := payload.Decision; d != nil {
		if d.StopDecision != "" {
			info.hasStopDecision = true
		}
		decGaps = d.BlockingGapCount
		if decGaps == 0 {
			decGaps = parseBlockingGapsField(d.BlockingGaps)
		}
		if d.Status == "blocked" || d.StopDecision == "CONTINUE" || (d.Allow != nil && !*d.Allow) {
			info.blocked = true
		}
	}
	switch {
	case topGaps > 0:
		info.blockingGaps = topGaps
	case taskGaps > 0:
		info.blockingGaps = taskGaps
	case decGaps > 0:
		info.blockingGaps = decGaps
	}
	if payload.Status == "blocked" || payload.StopDecision == "CONTINUE" || (payload.Allow != nil && !*payload.Allow) || (payload.Passed != nil && !*payload.Passed && info.blockingGaps > 0) || payload.BlockedTasks > 0 {
		info.blocked = true
	}
	return info
}

// devcouncilWords are the executables that reach a DevCouncil component.
var devcouncilWords = map[string]bool{
	"devmap": true, "dcgrep": true, "dcstore": true, "dcverify": true, "devcouncil": true,
	"waylode-mcp": true, "gitpulse-mcp": true, "waylode-hook": true, "gitpulse-hook": true,
}

var cmdSplit = regexp.MustCompile(`\|\||&&|[;|&\n()\x60]|\$\(`)

func splitCommandWords(part string) []string {
	words := strings.Fields(part)
	for len(words) > 0 {
		w := words[0]
		if strings.Contains(w, "=") && !strings.HasPrefix(w, "=") || w == "env" || w == "exec" || w == "command" || w == "time" || w == "nohup" || w == "xargs" || w == "sudo" || w == "npx" || w == "bunx" {
			words = words[1:]
			continue
		}
		break
	}
	return words
}

// mentionsDevmap reports a shell command that runs a DevCouncil executable:
// the command word of any simple command in it (after env assignments and
// common wrappers), by base name. A path argument such as ./devcouncil/verify
// or rust/devmap-cli is not a call and is not flagged.
func mentionsDevmap(cmd string) bool {
	for _, part := range cmdSplit.Split(cmd, -1) {
		words := splitCommandWords(part)
		if len(words) == 0 {
			continue
		}
		if devcouncilWords[path.Base(strings.Trim(words[0], "\"'"))] {
			return true
		}
	}
	return false
}

// mentionsVerify reports a shell command that invokes `devcouncil verify` or `dcverify`.
func mentionsVerify(cmd string) bool {
	for _, part := range cmdSplit.Split(cmd, -1) {
		words := splitCommandWords(part)
		if len(words) == 0 {
			continue
		}
		bin := path.Base(strings.Trim(words[0], "\"'"))
		if bin == "dcverify" {
			return true
		}
		if (bin == "devcouncil" || bin == "devc" || bin == "dev") && len(words) >= 2 && strings.Trim(words[1], "\"'") == "verify" {
			return true
		}
	}
	return false
}

// mentionsStopgate reports a shell command that invokes stopgate.
func mentionsStopgate(cmd string) bool {
	for _, part := range cmdSplit.Split(cmd, -1) {
		words := splitCommandWords(part)
		if len(words) == 0 {
			continue
		}
		bin := path.Base(strings.Trim(words[0], "\"'"))
		if bin == "stopgate" {
			return true
		}
		if (bin == "devcouncil" || bin == "devc" || bin == "dev") && len(words) >= 2 {
			sub := strings.Trim(words[1], "\"'")
			if sub == "stopgate" || sub == "stop-gate" {
				return true
			}
		}
	}
	return false
}
