package lappi

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"net"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const prTriagePassReply = `{"status":"ok","schema_version":1,"backend":"qd-metal/lappi-pr-v1","degraded":false,"slots":{` +
	`"triage_decision":{"value":"pass","conformal_set":["pass"],"score":0.96,"noul":false,"degraded":false}}}`

const prTriageEscalateReply = `{"status":"ok","schema_version":1,"backend":"qd-metal/lappi-pr-v1","degraded":false,"slots":{` +
	`"triage_decision":{"value":"escalate","conformal_set":["escalate"],"score":0.84,"noul":false,"degraded":false}}}`

const prTriageAbstainedReply = `{"status":"ok","schema_version":1,"backend":"qd-metal/lappi-pr-v1","degraded":false,"slots":{` +
	`"triage_decision":{"value":null,"conformal_set":null,"score":0.12,"noul":true,"degraded":false}}}`

const prTriageDegradedReply = `{"status":"ok","schema_version":1,"backend":"reference-deterministic-v1","degraded":true,"slots":{` +
	`"triage_decision":{"value":"pass","conformal_set":["pass"],"score":0.99,"noul":false,"degraded":true}}}`

const prTriageRefusedReply = `{"status":"refused","schema_version":1,"refusal":{"kind":"calibration_entry_missing","slot":"triage_decision","slot_type":"choice","rows":0},"message":"no calibration entry"}`

const prTriageBackendErrorReply = `{"status":"error","schema_version":1,"error":{"kind":"deadline_exceeded","limit_ms":5000},"message":"deadline exceeded"}`

func TestNewPRTriageRequestBuildsVersionedSchema(t *testing.T) {
	ctxBytes := BuildPRTriageContext(PRTriageInput{
		Repository:  "owner/repo",
		PullNumber:  42,
		Title:       "Refactor helper",
		Description: "Small cleanup",
		Diff:        []byte("diff --git a/a.go b/a.go\n@@ -1 +1 @@\n-a\n+b\n"),
	})
	if !bytes.Contains(ctxBytes, []byte("repository: owner/repo\n")) {
		t.Fatalf("missing repository header in context:\n%s", ctxBytes)
	}
	if !bytes.Contains(ctxBytes, []byte("pull_number: 42\n")) {
		t.Fatalf("missing pull_number header in context:\n%s", ctxBytes)
	}
	if !bytes.Contains(ctxBytes, []byte("title: Refactor helper\n")) {
		t.Fatalf("missing title header in context:\n%s", ctxBytes)
	}
	if !bytes.Contains(ctxBytes, []byte("diff --git a/a.go b/a.go\n")) {
		t.Fatalf("missing diff bytes in context:\n%s", ctxBytes)
	}

	req := NewPRTriageRequest(ctxBytes, "c0ffee00c0ffee00c0ffee00c0ffee00")
	if req.SchemaVersion != PRTriageSchemaVersion {
		t.Fatalf("SchemaVersion = %d, want %d", req.SchemaVersion, PRTriageSchemaVersion)
	}
	if req.Task != PRTriageTask {
		t.Fatalf("Task = %q, want %q", req.Task, PRTriageTask)
	}
	if req.ContextLen != len(ctxBytes) {
		t.Fatalf("ContextLen = %d, want %d", req.ContextLen, len(ctxBytes))
	}
	if req.ContextB64 != base64.StdEncoding.EncodeToString(ctxBytes) {
		t.Fatalf("ContextB64 mismatch")
	}
	if req.ExampleID != App+":"+PRTriageTask+":c0ffee00c0ffee00c0ffee00c0ffee00" {
		t.Fatalf("ExampleID = %q", req.ExampleID)
	}
	if len(req.Slots) != 1 || req.Slots[0].Name != PRTriageDecisionSlot || req.Slots[0].Type != SlotChoice {
		t.Fatalf("unexpected slots: %+v", req.Slots)
	}
	line, err := req.Encode()
	if err != nil {
		t.Fatalf("Encode: %v", err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(line, &decoded); err != nil {
		t.Fatalf("unmarshal encoded request: %v", err)
	}
	if decoded["task"] != PRTriageTask {
		t.Fatalf("encoded task = %v, want %q", decoded["task"], PRTriageTask)
	}
}

func TestAskPRTriageOutcomesOverUnixSocket(t *testing.T) {
	req := NewPRTriageRequest([]byte("repository: o/r\n\ndiff --git a/a.go b/a.go\n"), strings.Repeat("ab", 16))

	cases := []struct {
		name         string
		reply        string
		wantReading  Reading
		wantDecision string
		wantPass     bool
		wantEscalate bool
		wantReason   string
	}{
		{
			name:         "valid_pass",
			reply:        prTriagePassReply,
			wantReading:  ModelAnswered,
			wantDecision: PRTriageDecisionPass,
			wantPass:     true,
			wantEscalate: false,
		},
		{
			name:         "valid_escalate",
			reply:        prTriageEscalateReply,
			wantReading:  ModelAnswered,
			wantDecision: PRTriageDecisionEscalate,
			wantPass:     false,
			wantEscalate: true,
			wantReason:   "model_escalated",
		},
		{
			name:         "abstention_escalates",
			reply:        prTriageAbstainedReply,
			wantReading:  ModelAbstained,
			wantDecision: PRTriageDecisionEscalate,
			wantPass:     false,
			wantEscalate: true,
			wantReason:   "model_abstained",
		},
		{
			name:         "degraded_pass_escalates",
			reply:        prTriageDegradedReply,
			wantReading:  ModelAbstained,
			wantDecision: PRTriageDecisionEscalate,
			wantPass:     false,
			wantEscalate: true,
			wantReason:   "model_abstained",
		},
		{
			name:         "refusal_calibration_entry_missing_escalates",
			reply:        prTriageRefusedReply,
			wantReading:  RequestRefused,
			wantDecision: PRTriageDecisionEscalate,
			wantPass:     false,
			wantEscalate: true,
			wantReason:   "request_refused:calibration_entry_missing",
		},
		{
			name:         "backend_error_escalates",
			reply:        prTriageBackendErrorReply,
			wantReading:  BackendFailed,
			wantDecision: PRTriageDecisionEscalate,
			wantPass:     false,
			wantEscalate: true,
			wantReason:   "backend_failed:deadline_exceeded",
		},
		{
			name:         "unparseable_reply_escalates",
			reply:        `{"status":"ok","schema_version":1,"backend":"x","degraded":false,"slots":{"triage_decision":{"value":"approve","conformal_set":null,"score":0.9,"noul":false,"degraded":false}}}`,
			wantReading:  Unavailable,
			wantDecision: PRTriageDecisionEscalate,
			wantPass:     false,
			wantEscalate: true,
			wantReason:   "unavailable:reply_unparseable",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			agent := startAgent(t, reply(tc.reply))
			client, err := NewClient(agent.path, 2*time.Second)
			if err != nil {
				t.Fatal(err)
			}
			out := client.AskPRTriage(context.Background(), req)
			if out.Reading != tc.wantReading {
				t.Fatalf("Reading = %s, want %s", out.Reading, tc.wantReading)
			}
			if out.Decision != tc.wantDecision {
				t.Fatalf("Decision = %q, want %q", out.Decision, tc.wantDecision)
			}
			if out.Pass != tc.wantPass || out.Escalate != tc.wantEscalate {
				t.Fatalf("Pass=%v Escalate=%v, want Pass=%v Escalate=%v", out.Pass, out.Escalate, tc.wantPass, tc.wantEscalate)
			}
			if tc.wantReason != "" && out.Reason != tc.wantReason {
				t.Fatalf("Reason = %q, want %q", out.Reason, tc.wantReason)
			}
		})
	}
}

func TestAskPRTriageTimeoutAndOversizedPayloadEscalate(t *testing.T) {
	t.Run("timeout", func(t *testing.T) {
		agent := startAgent(t, func(conn net.Conn) {
			time.Sleep(500 * time.Millisecond)
		})
		client, err := NewClient(agent.path, 80*time.Millisecond)
		if err != nil {
			t.Fatal(err)
		}
		req := NewPRTriageRequest([]byte("diff"), strings.Repeat("cd", 16))
		out := client.AskPRTriage(context.Background(), req)
		if out.Reading != Unavailable || out.Pass || !out.Escalate || out.Reason != "unavailable:deadline" {
			t.Fatalf("got %+v, want unavailable:deadline escalation", out)
		}
	})

	t.Run("socket_not_found", func(t *testing.T) {
		missing := filepath.Join(shortDir(t), "missing.sock")
		client, err := NewClient(missing, 500*time.Millisecond)
		if err != nil {
			t.Fatal(err)
		}
		req := NewPRTriageRequest([]byte("diff"), strings.Repeat("ef", 16))
		out := client.AskPRTriage(context.Background(), req)
		if out.Reading != Unavailable || out.Pass || !out.Escalate || out.Reason != "unavailable:socket_not_found" {
			t.Fatalf("got %+v, want unavailable:socket_not_found escalation", out)
		}
	})

	t.Run("oversized_payload_not_sent", func(t *testing.T) {
		agent := startAgent(t, reply(prTriagePassReply))
		client, err := NewClient(agent.path, 2*time.Second)
		if err != nil {
			t.Fatal(err)
		}
		huge := bytes.Repeat([]byte("a"), MaxPayloadBytes)
		req := NewPRTriageRequest(huge, strings.Repeat("12", 16))
		out := client.AskPRTriage(context.Background(), req)
		if out.Reading != NotAsked || out.Pass || !out.Escalate || out.Reason != "not_asked:request_over_cap" {
			t.Fatalf("got %+v, want not_asked:request_over_cap escalation", out)
		}
		if agent.accepts.Load() != 0 {
			t.Fatalf("oversized request reached the socket (%d accepts)", agent.accepts.Load())
		}
	})
}
