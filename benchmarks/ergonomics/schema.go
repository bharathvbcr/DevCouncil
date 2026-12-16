package main

// EventKind identifies a normalized transcript event across agent harnesses.
type EventKind string

const (
	EventSessionInit   EventKind = "session.init"
	EventToolCall      EventKind = "tool.call"
	EventToolResult    EventKind = "tool.result"
	EventAssistantText EventKind = "assistant.text"
	EventStepUsage     EventKind = "step.usage"
	EventTurnUsage     EventKind = "turn.usage"
	EventFinalAnswer   EventKind = "final.answer"
)

// CanonicalEvent is one ordered event in the harness-independent transcript model.
type CanonicalEvent struct {
	Seq               int            `json:"seq"`
	Kind              EventKind      `json:"kind"`
	CallID            string         `json:"call_id,omitempty"`
	ToolName          string         `json:"tool_name,omitempty"`
	CanonicalTool     string         `json:"canonical_tool,omitempty"`
	Arguments         map[string]any `json:"arguments,omitempty"`
	RawArguments      string         `json:"raw_arguments,omitempty"`
	IsError           bool           `json:"is_error,omitempty"`
	OutputBytes       int            `json:"output_bytes,omitempty"`
	OutputTokens      int            `json:"output_tokens,omitempty"`
	Text              string         `json:"text,omitempty"`
	InputTokens       int64          `json:"input_tokens,omitempty"`
	FinalOutputTokens int64          `json:"final_output_tokens,omitempty"`
	IsFinalBoundary   bool           `json:"is_final_boundary,omitempty"`
}

// CanonicalTranscript is the normalized representation of one agent run transcript.
type CanonicalTranscript struct {
	SourceFormat string           `json:"source_format"`
	SourcePath   string           `json:"source_path,omitempty"`
	TaskID       string           `json:"task_id,omitempty"`
	Arm          string           `json:"arm,omitempty"`
	Rep          int              `json:"rep,omitempty"`
	Model        string           `json:"model,omitempty"`
	Events       []CanonicalEvent `json:"events"`
	BadLines     int              `json:"bad_lines"`
	SawFinal     bool             `json:"saw_final"`
}
