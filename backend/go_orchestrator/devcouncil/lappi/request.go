package lappi

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"strconv"
	"strings"
	"time"
)

// Slot types this client can read an answer for.
const (
	SlotChoice = "choice"
	SlotSpan   = "span"
)

// The code.defect_class request, pinned by contract §4 and rendered into the
// prompt verbatim: a renamed task, question or slot serves the model a prompt
// it never saw.
const (
	DefectClassTask     = "code.defect_class"
	DefectClassQuestion = "What kind of change is this diff, and which lines does it touch?"
	DefectClassSlot     = "defect_class"
	DefectSpanSlot      = "defect_span"
	// DefectClassClean is the option that is not a defect.
	DefectClassClean = "clean"
)

// DefectClassOptions are the defect_class choices, in the trained order.
var DefectClassOptions = []string{"stub", "logic", "cosmetic", "clean"}

// The versioned pr.triage.v1 request schema for PR-level first-pass gating
// (Lappi-PR). Uses a single choice slot (no span slot) and reuses the same
// single-deadline Unix-socket transport, MaxPayloadBytes cap, and closed
// six-reading state machine as code.defect_class.
const (
	PRTriageSchemaVersion    = 1
	PRTriageTask             = "pr.triage.v1"
	PRTriageQuestion         = "Can this pull request diff fast-pass without full multi-persona review, or must it escalate?"
	PRTriageDecisionSlot     = "triage_decision"
	PRTriageDecisionPass     = "pass"
	PRTriageDecisionEscalate = "escalate"
)

// PRTriageDecisionOptions are the triage_decision choices in canonical order.
var PRTriageDecisionOptions = []string{PRTriageDecisionPass, PRTriageDecisionEscalate}

// App is DevCouncil's name in example ids and caller records.
const App = "devcouncil"

// SlotSpec is one slot of a request.
type SlotSpec struct {
	Name    string   `json:"name"`
	Type    string   `json:"type"`
	Options []string `json:"options,omitempty"`
}

// requestMetadata encodes as {} — the contract's `metadata: {}`.
type requestMetadata struct{}

// Request is one request line (schema-api.md "Request").
type Request struct {
	SchemaVersion int             `json:"schema_version"`
	Task          string          `json:"task"`
	ContextB64    string          `json:"context_b64"`
	ContextLen    int             `json:"context_len"`
	Question      string          `json:"question"`
	Slots         []SlotSpec      `json:"slots"`
	Route         string          `json:"route"`
	ExampleID     string          `json:"example_id"`
	Metadata      requestMetadata `json:"metadata"`
}

// DefectClassSlots returns fresh copies of the two trained slots.
func DefectClassSlots() []SlotSpec {
	return []SlotSpec{
		{Name: DefectClassSlot, Type: SlotChoice, Options: append([]string(nil), DefectClassOptions...)},
		{Name: DefectSpanSlot, Type: SlotSpan},
	}
}

// NewDefectClassRequest builds the trained code.defect_class request for one
// file's context (`file: <path>`, a blank line, its hunks). context_b64 is
// standard, padded base64 of the context's bytes and context_len is their
// count; the bytes are never re-encoded through a string.
func NewDefectClassRequest(context []byte, recordID string) Request {
	return Request{
		SchemaVersion: 1,
		Task:          DefectClassTask,
		ContextB64:    base64.StdEncoding.EncodeToString(context),
		ContextLen:    len(context),
		Question:      DefectClassQuestion,
		Slots:         DefectClassSlots(),
		Route:         "generic",
		ExampleID:     App + ":" + DefectClassTask + ":" + recordID,
	}
}

// Encode returns the request as one JSON line, without its newline.
func (r Request) Encode() ([]byte, error) {
	if r.ContextLen < 0 {
		return nil, errors.New("lappi: negative context_len")
	}
	for _, s := range r.Slots {
		if s.Type != SlotChoice && s.Type != SlotSpan {
			return nil, errors.New("lappi: slot " + s.Name + " has a type this client cannot read: " + s.Type)
		}
	}
	return json.Marshal(r)
}

// PRTriageSlots returns fresh copies of the PR-triage slots.
func PRTriageSlots() []SlotSpec {
	return []SlotSpec{
		{Name: PRTriageDecisionSlot, Type: SlotChoice, Options: append([]string(nil), PRTriageDecisionOptions...)},
	}
}

// PRTriageInput carries the redacted pull request metadata and diff bytes for
// a Lappi-PR first-pass triage request. Callers must withhold secret paths and
// apply egress redaction to all fields before constructing a request.
type PRTriageInput struct {
	Repository  string
	PullNumber  int
	Title       string
	Description string
	Diff        []byte
}

// BuildPRTriageContext formats a redacted PRTriageInput into deterministic
// context bytes for Lappi-PR. Diff bytes are appended verbatim without string
// re-encoding.
func BuildPRTriageContext(in PRTriageInput) []byte {
	var buf bytes.Buffer
	if repo := strings.TrimSpace(in.Repository); repo != "" {
		buf.WriteString("repository: ")
		buf.WriteString(repo)
		buf.WriteByte('\n')
	}
	if in.PullNumber > 0 {
		buf.WriteString("pull_number: ")
		buf.WriteString(strconv.Itoa(in.PullNumber))
		buf.WriteByte('\n')
	}
	if title := strings.TrimSpace(in.Title); title != "" {
		buf.WriteString("title: ")
		buf.WriteString(title)
		buf.WriteByte('\n')
	}
	if desc := strings.TrimSpace(in.Description); desc != "" {
		buf.WriteString("description: ")
		buf.WriteString(desc)
		buf.WriteByte('\n')
	}
	if buf.Len() > 0 {
		buf.WriteByte('\n')
	}
	buf.Write(in.Diff)
	return buf.Bytes()
}

// NewPRTriageRequest builds a versioned pr.triage.v1 request for one pull
// request's redacted context bytes. context_b64 is standard, padded base64 of
// context and context_len is its byte length.
func NewPRTriageRequest(context []byte, recordID string) Request {
	return Request{
		SchemaVersion: PRTriageSchemaVersion,
		Task:          PRTriageTask,
		ContextB64:    base64.StdEncoding.EncodeToString(context),
		ContextLen:    len(context),
		Question:      PRTriageQuestion,
		Slots:         PRTriageSlots(),
		Route:         "generic",
		ExampleID:     App + ":" + PRTriageTask + ":" + recordID,
	}
}

// PRTriageOutcome is the fail-closed interpretation of one Lappi-PR exchange.
// Only ModelAnswered with a non-noul, non-degraded triage_decision == "pass"
// yields Pass == true; every other reading or value escalates.
type PRTriageOutcome struct {
	Reading      Reading
	Decision     string
	Pass         bool
	Escalate     bool
	Reason       string
	Backend      string
	Score        float64
	ConformalSet []string
	Latency      time.Duration
}

// ParsePRTriageResult interprets a raw Lappi Result for pr.triage.v1 with
// fail-closed semantics: any non-pass reading, abstention, refusal, error,
// unavailability, or missing/degraded slot escalates.
func ParsePRTriageResult(res Result) PRTriageOutcome {
	out := PRTriageOutcome{
		Reading:  res.Reading,
		Decision: PRTriageDecisionEscalate,
		Escalate: true,
		Backend:  res.Backend,
		Latency:  res.Latency,
	}
	switch res.Reading {
	case ModelAnswered:
		slot, ok := res.Slots[PRTriageDecisionSlot]
		if !ok {
			out.Reason = "slot_missing"
			return out
		}
		if slot.Degraded {
			out.Reason = "slot_degraded"
			return out
		}
		if slot.Noul {
			out.Reason = "slot_abstained"
			return out
		}
		out.Score = slot.Score
		if len(slot.ConformalSet) > 0 {
			out.ConformalSet = append([]string(nil), slot.ConformalSet...)
		}
		val, ok := slot.Choice()
		if !ok {
			out.Reason = "invalid_slot_value"
			return out
		}
		switch val {
		case PRTriageDecisionPass:
			out.Decision = PRTriageDecisionPass
			out.Pass = true
			out.Escalate = false
			out.Reason = ""
		case PRTriageDecisionEscalate:
			out.Reason = "model_escalated"
		default:
			out.Reason = "unknown_decision"
		}
		return out
	case ModelAbstained:
		out.Reason = "model_abstained"
		return out
	case RequestRefused:
		if res.Kind != "" {
			out.Reason = "request_refused:" + res.Kind
		} else {
			out.Reason = "request_refused"
		}
		return out
	case BackendFailed:
		if res.Kind != "" {
			out.Reason = "backend_failed:" + res.Kind
		} else {
			out.Reason = "backend_failed"
		}
		return out
	case Unavailable:
		if res.Kind != "" {
			out.Reason = "unavailable:" + res.Kind
		} else {
			out.Reason = "unavailable"
		}
		return out
	case NotAsked:
		if res.NotAskedReason != "" {
			out.Reason = "not_asked:" + res.NotAskedReason
		} else {
			out.Reason = "not_asked"
		}
		return out
	default:
		out.Reason = "invalid_reading"
		return out
	}
}

// AskPRTriage sends a pr.triage.v1 request over the client's Unix socket using
// the single-deadline transport and MaxPayloadBytes limit, returning its
// fail-closed PRTriageOutcome.
func (c *Client) AskPRTriage(ctx context.Context, req Request) PRTriageOutcome {
	return ParsePRTriageResult(c.Ask(ctx, req))
}
