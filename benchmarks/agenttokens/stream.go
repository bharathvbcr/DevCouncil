package main

import (
	"bufio"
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
	CostUSD          float64             `json:"cost_usd"`
	InputTokens      int64               `json:"input_tokens"`
	CacheReadTokens  int64               `json:"cache_read_tokens"`
	CacheWriteTokens int64               `json:"cache_write_tokens"`
	OutputTokens     int64               `json:"output_tokens"`
	TotalTokens      int64               `json:"total_tokens"`
	Turns            int                 `json:"turns"`
	ToolCalls        int                 `json:"tool_calls"`
	ToolCounts       map[string]int      `json:"tool_counts"`
	MCPCalls         int                 `json:"mcp_calls"`
	DevmapShell      int                 `json:"devmap_shell"`
	ModelUsage       map[string]ModelUse `json:"model_usage"`
	MCPServers       []string            `json:"mcp_servers"`
	Model            string              `json:"model"`
	ResultSubtype    string              `json:"result_subtype"`
	IsError          bool                `json:"is_error"`
	FinalText        string              `json:"final_text"`
	SawResult        bool                `json:"saw_result"`
	ResultEvents     int                 `json:"result_events"`
	BadLines         int                 `json:"bad_lines"`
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
	Type  string         `json:"type"`
	Name  string         `json:"name"`
	Input map[string]any `json:"input"`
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
			for _, b := range e.Message.Content {
				if b.Type != "tool_use" {
					continue
				}
				m.ToolCalls++
				m.ToolCounts[b.Name]++
				if in, err := json.Marshal(b.Input); err == nil {
					m.ToolInputs = append(m.ToolInputs, string(in))
				}
				if strings.HasPrefix(b.Name, "mcp__") {
					m.MCPCalls++
				}
				if b.Name == "Bash" {
					if cmd, _ := b.Input["command"].(string); mentionsDevmap(cmd) {
						m.DevmapShell++
					}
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

// devcouncilWords are the executables that reach a DevCouncil component.
var devcouncilWords = map[string]bool{
	"devmap": true, "dcgrep": true, "dcstore": true, "dcverify": true, "devcouncil": true,
	"waylode-mcp": true, "gitpulse-mcp": true, "waylode-hook": true, "gitpulse-hook": true,
}

var cmdSplit = regexp.MustCompile(`\|\||&&|[;|&\n()\x60]|\$\(`)

// mentionsDevmap reports a shell command that runs a DevCouncil executable:
// the command word of any simple command in it (after env assignments and
// common wrappers), by base name. A path argument such as ./devcouncil/verify
// or rust/devmap-cli is not a call and is not flagged.
func mentionsDevmap(cmd string) bool {
	for _, part := range cmdSplit.Split(cmd, -1) {
		words := strings.Fields(part)
		for len(words) > 0 {
			w := words[0]
			if strings.Contains(w, "=") && !strings.HasPrefix(w, "=") || w == "env" || w == "exec" || w == "command" || w == "time" || w == "nohup" || w == "xargs" || w == "sudo" || w == "npx" || w == "bunx" {
				words = words[1:]
				continue
			}
			break
		}
		if len(words) == 0 {
			continue
		}
		if devcouncilWords[path.Base(strings.Trim(words[0], "\"'"))] {
			return true
		}
	}
	return false
}
