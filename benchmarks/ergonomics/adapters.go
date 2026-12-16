package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"io"
	"path"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
)

const (
	FormatAuto   = "auto"
	FormatClaude = "claude-stream-json"
	FormatManvi  = "manvi-ndjson"
)

// EstimateTokens returns a deterministic offline token estimate for text:
// 0 for empty text, otherwise ceil(len(text) / 4) UTF-8 bytes per token.
func EstimateTokens(text string) int {
	n := len(text)
	if n == 0 {
		return 0
	}
	return (n + 3) / 4
}

// ParseTranscript parses a transcript using the requested format ("auto", "claude",
// "claude-stream-json", "manvi", or "manvi-ndjson").
func ParseTranscript(r io.Reader, format string) CanonicalTranscript {
	switch strings.ToLower(strings.TrimSpace(format)) {
	case "claude", FormatClaude:
		return ParseClaudeStream(r)
	case "manvi", FormatManvi:
		return ParseManviStream(r)
	default:
		return ParseAuto(r)
	}
}

// ParseAuto detects whether the stream is Claude Code stream-json or Manvi NDJSON
// by inspecting the first valid JSON object line.
func ParseAuto(r io.Reader) CanonicalTranscript {
	data, err := io.ReadAll(r)
	if err != nil {
		return CanonicalTranscript{SourceFormat: FormatAuto, BadLines: 1}
	}
	detected := detectFormat(data)
	switch detected {
	case FormatManvi:
		return ParseManviStream(bytes.NewReader(data))
	default:
		return ParseClaudeStream(bytes.NewReader(data))
	}
}

func detectFormat(data []byte) string {
	sc := bufio.NewScanner(bytes.NewReader(data))
	sc.Buffer(make([]byte, 1<<20), 64<<20)
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var obj map[string]json.RawMessage
		if err := json.Unmarshal([]byte(line), &obj); err != nil || obj == nil {
			continue
		}
		if _, ok := obj["kind"]; ok {
			return FormatManvi
		}
		if _, ok := obj["type"]; ok {
			return FormatClaude
		}
	}
	return FormatClaude
}

// --- Claude Code stream-json adapter ---

type claudeEvent struct {
	Type       string                    `json:"type"`
	Subtype    string                    `json:"subtype"`
	Model      string                    `json:"model"`
	Message    *claudeMessage            `json:"message"`
	IsError    bool                      `json:"is_error"`
	Result     string                    `json:"result"`
	ModelUsage map[string]claudeModelUse `json:"modelUsage"`
	Usage      *claudeUsage              `json:"usage"`
}

type claudeModelUse struct {
	InputTokens              int64 `json:"inputTokens"`
	OutputTokens             int64 `json:"outputTokens"`
	CacheReadInputTokens     int64 `json:"cacheReadInputTokens"`
	CacheCreationInputTokens int64 `json:"cacheCreationInputTokens"`
}

type claudeUsage struct {
	InputTokens              int64 `json:"input_tokens"`
	OutputTokens             int64 `json:"output_tokens"`
	CacheReadInputTokens     int64 `json:"cache_read_input_tokens"`
	CacheCreationInputTokens int64 `json:"cache_creation_input_tokens"`
}

type claudeMessage struct {
	Content []claudeContentBlock `json:"content"`
}

type claudeContentBlock struct {
	Type      string          `json:"type"`
	ID        string          `json:"id"`
	ToolUseID string          `json:"tool_use_id"`
	Name      string          `json:"name"`
	Input     json.RawMessage `json:"input"`
	Text      string          `json:"text"`
	Content   json.RawMessage `json:"content"`
	IsError   bool            `json:"is_error"`
}

// ParseClaudeStream parses a Claude Code stream-json NDJSON transcript into the
// canonical event schema. Malformed JSON lines and schema mismatches increment BadLines.
func ParseClaudeStream(r io.Reader) CanonicalTranscript {
	t := CanonicalTranscript{SourceFormat: FormatClaude}
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 1<<20), 64<<20)
	seq := 0
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var rawObj map[string]json.RawMessage
		if err := json.Unmarshal([]byte(line), &rawObj); err != nil || rawObj == nil {
			t.BadLines++
			continue
		}
		var e claudeEvent
		if err := json.Unmarshal([]byte(line), &e); err != nil || e.Type == "" {
			t.BadLines++
			continue
		}
		switch e.Type {
		case "system":
			if e.Subtype == "init" {
				t.Model = e.Model
				seq++
				t.Events = append(t.Events, CanonicalEvent{
					Seq:  seq,
					Kind: EventSessionInit,
					Text: e.Model,
				})
			}
		case "assistant":
			if e.Message == nil {
				t.BadLines++
				continue
			}
			for _, b := range e.Message.Content {
				switch b.Type {
				case "tool_use":
					if b.Name == "" {
						t.BadLines++
						continue
					}
					args, rawArgs := parseArgs(b.Input)
					seq++
					t.Events = append(t.Events, CanonicalEvent{
						Seq:           seq,
						Kind:          EventToolCall,
						CallID:        b.ID,
						ToolName:      b.Name,
						CanonicalTool: classifyTool(b.Name, args),
						Arguments:     args,
						RawArguments:  rawArgs,
					})
				case "text":
					if b.Text != "" {
						seq++
						t.Events = append(t.Events, CanonicalEvent{
							Seq:  seq,
							Kind: EventAssistantText,
							Text: b.Text,
						})
					}
				}
			}
		case "user":
			if e.Message == nil {
				t.BadLines++
				continue
			}
			for _, b := range e.Message.Content {
				if b.Type != "tool_result" {
					continue
				}
				txt := extractClaudeToolResultText(b.Content)
				seq++
				t.Events = append(t.Events, CanonicalEvent{
					Seq:          seq,
					Kind:         EventToolResult,
					CallID:       b.ToolUseID,
					IsError:      b.IsError,
					OutputBytes:  len(txt),
					OutputTokens: EstimateTokens(txt),
					Text:         txt,
				})
			}
		case "result":
			var inTok, outTok int64
			if len(e.ModelUsage) > 0 {
				for _, u := range e.ModelUsage {
					inTok += u.InputTokens + u.CacheReadInputTokens + u.CacheCreationInputTokens
					outTok += u.OutputTokens
				}
			} else if e.Usage != nil {
				inTok = e.Usage.InputTokens + e.Usage.CacheReadInputTokens + e.Usage.CacheCreationInputTokens
				outTok = e.Usage.OutputTokens
			}
			if inTok > 0 || outTok > 0 {
				seq++
				t.Events = append(t.Events, CanonicalEvent{
					Seq:               seq,
					Kind:              EventTurnUsage,
					InputTokens:       inTok,
					FinalOutputTokens: outTok,
				})
			}
			t.SawFinal = true
			seq++
			t.Events = append(t.Events, CanonicalEvent{
				Seq:             seq,
				Kind:            EventFinalAnswer,
				IsError:         e.IsError,
				Text:            e.Result,
				IsFinalBoundary: true,
			})
		case "stream_event", "rate_limit_event":
			// Valid Claude Code wire events that carry no ergonomics state.
		default:
			t.BadLines++
		}
	}
	if err := sc.Err(); err != nil {
		t.BadLines++
	}
	return t
}

func extractClaudeToolResultText(raw json.RawMessage) string {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return ""
	}
	var s string
	if err := json.Unmarshal(trimmed, &s); err == nil {
		return s
	}
	var blocks []struct {
		Type string `json:"type"`
		Text string `json:"text"`
	}
	if err := json.Unmarshal(trimmed, &blocks); err == nil {
		var parts []string
		for _, b := range blocks {
			if b.Text != "" {
				parts = append(parts, b.Text)
			}
		}
		return strings.Join(parts, "\n")
	}
	return string(trimmed)
}

// --- Manvi NDJSON stream adapter ---

type manviEvent struct {
	Kind         string          `json:"kind"`
	Agent        string          `json:"agent"`
	Model        string          `json:"model"`
	CallID       string          `json:"call_id"`
	Tool         string          `json:"tool"`
	Arguments    json.RawMessage `json:"arguments"`
	IsError      bool            `json:"is_error"`
	Text         string          `json:"text"`
	InputTokens  int64           `json:"input_tokens"`
	OutputTokens int64           `json:"output_tokens"`
}

var validManviKinds = map[string]bool{
	"session.start": true, "turn.start": true, "assistant.text": true,
	"assistant.reasoning": true, "tool.start": true, "tool.result": true,
	"approval.request": true, "approval.decided": true, "policy.decision": true,
	"lease.change": true, "turn.usage": true, "turn.end": true,
	"run.report": true, "error": true, "notice": true,
	"harness.message": true, "step.usage": true, "verify.report": true,
	"diagnostic": true, "status": true,
}

// ParseManviStream parses a Manvi NDJSON stream (`manvi run --json` or `manvibench`)
// into the canonical event schema. Sub-agent lines (`agent != ""`) are skipped to
// match Manvi's parent-only accounting; malformed JSON or schema mismatches increment BadLines.
func ParseManviStream(r io.Reader) CanonicalTranscript {
	t := CanonicalTranscript{SourceFormat: FormatManvi}
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 1<<20), 64<<20)
	seq := 0
	var finalChunks []string
	sawTurnEnd := false

	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var rawObj map[string]json.RawMessage
		if err := json.Unmarshal([]byte(line), &rawObj); err != nil || rawObj == nil {
			t.BadLines++
			continue
		}
		var e manviEvent
		if err := json.Unmarshal([]byte(line), &e); err != nil || e.Kind == "" {
			t.BadLines++
			continue
		}
		if !validManviKinds[e.Kind] {
			t.BadLines++
			continue
		}
		if e.Agent != "" {
			continue
		}
		switch e.Kind {
		case "session.start":
			if e.Model != "" {
				t.Model = e.Model
			}
			seq++
			t.Events = append(t.Events, CanonicalEvent{
				Seq:  seq,
				Kind: EventSessionInit,
				Text: e.Model,
			})
		case "tool.start":
			if e.Tool == "" {
				t.BadLines++
				continue
			}
			args, rawArgs := parseArgs(e.Arguments)
			seq++
			t.Events = append(t.Events, CanonicalEvent{
				Seq:           seq,
				Kind:          EventToolCall,
				CallID:        e.CallID,
				ToolName:      e.Tool,
				CanonicalTool: classifyTool(e.Tool, args),
				Arguments:     args,
				RawArguments:  rawArgs,
			})
		case "tool.result":
			// Final answer text is the assistant.text emitted after the last tool result.
			finalChunks = nil
			seq++
			t.Events = append(t.Events, CanonicalEvent{
				Seq:          seq,
				Kind:         EventToolResult,
				CallID:       e.CallID,
				ToolName:     e.Tool,
				IsError:      e.IsError,
				OutputBytes:  len(e.Text),
				OutputTokens: EstimateTokens(e.Text),
				Text:         e.Text,
			})
		case "step.usage":
			seq++
			t.Events = append(t.Events, CanonicalEvent{
				Seq:               seq,
				Kind:              EventStepUsage,
				InputTokens:       e.InputTokens,
				FinalOutputTokens: e.OutputTokens,
			})
		case "turn.usage":
			seq++
			t.Events = append(t.Events, CanonicalEvent{
				Seq:               seq,
				Kind:              EventTurnUsage,
				InputTokens:       e.InputTokens,
				FinalOutputTokens: e.OutputTokens,
			})
		case "assistant.text":
			if e.Text != "" {
				finalChunks = append(finalChunks, e.Text)
				seq++
				t.Events = append(t.Events, CanonicalEvent{
					Seq:  seq,
					Kind: EventAssistantText,
					Text: e.Text,
				})
			}
		case "turn.end":
			sawTurnEnd = true
			finalText := strings.Join(finalChunks, "")
			if strings.TrimSpace(finalText) != "" {
				t.SawFinal = true
				seq++
				t.Events = append(t.Events, CanonicalEvent{
					Seq:             seq,
					Kind:            EventFinalAnswer,
					Text:            finalText,
					IsFinalBoundary: true,
				})
			}
			finalChunks = nil
		}
	}
	if err := sc.Err(); err != nil {
		t.BadLines++
	}
	if !sawTurnEnd {
		finalText := strings.Join(finalChunks, "")
		if strings.TrimSpace(finalText) != "" {
			t.SawFinal = true
			seq++
			t.Events = append(t.Events, CanonicalEvent{
				Seq:             seq,
				Kind:            EventFinalAnswer,
				Text:            finalText,
				IsFinalBoundary: true,
			})
		}
	}
	return t
}

func parseArgs(raw json.RawMessage) (map[string]any, string) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return nil, ""
	}
	var m map[string]any
	if err := json.Unmarshal(trimmed, &m); err == nil {
		return m, string(trimmed)
	}
	return nil, string(trimmed)
}

// --- Shared tool-family classifier ---

var (
	cmdSplitRe = regexp.MustCompile(`\|\||&&|[;|&\n()\x60]|\$\(`)
	grepBins   = map[string]bool{
		"grep": true, "rg": true, "ripgrep": true, "egrep": true, "fgrep": true, "ag": true, "ack": true,
	}
	devmapBins = map[string]bool{
		"devmap": true, "dcstore": true, "dcverify": true, "devcouncil": true,
		"waylode-mcp": true, "gitpulse-mcp": true, "waylode-hook": true, "gitpulse-hook": true,
	}
	shellWrappers = map[string]bool{
		"env": true, "exec": true, "command": true, "time": true, "nohup": true,
		"xargs": true, "sudo": true, "npx": true, "bunx": true,
	}
)

func classifyTool(name string, args map[string]any) string {
	lower := strings.ToLower(strings.TrimSpace(name))
	switch lower {
	case "grep", "ripgrep", "rg", "devcouncil_grep", "dcgrep":
		return "grep"
	case "read", "read_file", "devcouncil_read_file":
		return "read"
	case "edit", "write", "multiedit", "notebookedit", "edit_file", "write_file", "patch_file",
		"devcouncil_write_file", "devcouncil_edit_file", "devcouncil_patch_file", "devcouncil_delete_file":
		return "edit"
	case "glob", "find_files", "devcouncil_find_files", "list_dir", "devcouncil_list_dir":
		return "glob"
	case "devcouncil_batch", "devcouncil_script":
		return "batch"
	case "devcouncil_code", "devcouncil_code_dead", "devcouncil_code_extended",
		"devcouncil_graph_context", "devcouncil_graph_query", "devcouncil_impact":
		return "devmap"
	case "bash", "shell", "exec", "devcouncil_bash", "devcouncil_shell", "devcouncil_exec",
		"devcouncil_exec_command", "run_command", "run_shell":
		cmd := extractShellCommand(args)
		if shellRunsGrep(cmd) {
			return "grep"
		}
		if shellRunsDevmap(cmd) {
			return "devmap"
		}
		return "shell"
	}
	if strings.HasPrefix(lower, "mcp__devmap__") ||
		strings.HasPrefix(lower, "mcp__waylode__") ||
		strings.HasPrefix(lower, "mcp__gitpulse__") ||
		strings.HasPrefix(lower, "devmap_") {
		return "devmap"
	}
	return "other"
}

func extractShellCommand(args map[string]any) string {
	if args == nil {
		return ""
	}
	for _, k := range []string{"command", "cmd"} {
		if s, ok := args[k].(string); ok {
			return s
		}
	}
	return ""
}

func shellCommandWords(cmd string) [][]string {
	var out [][]string
	for _, part := range cmdSplitRe.Split(cmd, -1) {
		words := strings.Fields(part)
		for len(words) > 0 {
			w := words[0]
			if (strings.Contains(w, "=") && !strings.HasPrefix(w, "=")) || shellWrappers[w] {
				words = words[1:]
				continue
			}
			break
		}
		if len(words) > 0 {
			out = append(out, words)
		}
	}
	return out
}

func shellRunsGrep(cmd string) bool {
	for _, words := range shellCommandWords(cmd) {
		base := path.Base(strings.Trim(words[0], "\"'"))
		if grepBins[base] {
			return true
		}
		if base == "git" && len(words) > 1 && strings.Trim(words[1], "\"'") == "grep" {
			return true
		}
	}
	return false
}

func shellRunsDevmap(cmd string) bool {
	for _, words := range shellCommandWords(cmd) {
		base := path.Base(strings.Trim(words[0], "\"'"))
		if devmapBins[base] {
			return true
		}
	}
	return false
}

// --- Filename metadata extraction for pairing across harnesses ---

var (
	devcouncilNameRe = regexp.MustCompile(`^(.+)\.(\d+)\.([^.]+)\.(?:jsonl|ndjson)$`)
	manviBatchNameRe = regexp.MustCompile(`^(.+)-r(\d+)-([^-]+)\.(?:jsonl|ndjson)$`)
	manviBenchNameRe = regexp.MustCompile(`^(.+)\.rep(\d+)\.(?:jsonl|ndjson)$`)
)

// ParseTranscriptFilename extracts (taskID, rep, arm) from DevCouncil agenttokens,
// Manvi batching, or manvibench transcript filenames.
func ParseTranscriptFilename(p string) (taskID string, rep int, arm string) {
	base := filepath.Base(p)
	if m := devcouncilNameRe.FindStringSubmatch(base); m != nil {
		r, _ := strconv.Atoi(m[2])
		return m[1], r, m[3]
	}
	if m := manviBatchNameRe.FindStringSubmatch(base); m != nil {
		r, _ := strconv.Atoi(m[2])
		return m[1], r, m[3]
	}
	if m := manviBenchNameRe.FindStringSubmatch(base); m != nil {
		r, _ := strconv.Atoi(m[2])
		inferredArm := ""
		dir := filepath.Dir(filepath.Clean(p))
		if filepath.Base(dir) == "transcripts" {
			armDir := filepath.Base(filepath.Dir(dir))
			if armDir != "" && armDir != "." && armDir != ".." && armDir != string(filepath.Separator) {
				inferredArm = armDir
			}
		}
		return m[1], r, inferredArm
	}
	ext := filepath.Ext(base)
	return strings.TrimSuffix(base, ext), 0, ""
}
