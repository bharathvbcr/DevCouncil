package lappi

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"runtime"
	"slices"
	"testing"
	"time"
)

type lappiWireSchema struct {
	Wire struct {
		SchemaVersion             int      `json:"schema_version"`
		MaxPayloadBytes           int      `json:"max_payload_bytes"`
		SocketEnv                 string   `json:"socket_env"`
		DefaultSocketRelativeHome string   `json:"default_socket_relative_to_home"`
		Outcomes                  []string `json:"outcomes"`
		UnavailableReasons        []string `json:"unavailable_reasons"`
	} `json:"x-lappi-wire"`
}

type lappiCallerRecordSchema struct {
	CallerRecord struct {
		Record              string   `json:"record"`
		RecordVersion       int      `json:"record_version"`
		Admission           string   `json:"admission"`
		StoreRelativeToHome string   `json:"store_relative_to_home"`
		HeldOutMarkers      []string `json:"held_out_markers"`
		StoreFileExtension  string   `json:"store_file_extension"`
		MaxRecordBytes      int      `json:"max_record_bytes"`
		MaxDayFileBytes     int64    `json:"max_day_file_bytes"`
		MaxStoreBytes       int64    `json:"max_store_bytes"`
	} `json:"x-lappi-caller-record"`
}

type lappiTaskContract struct {
	SchemaVersion  int        `json:"schema_version"`
	Task           string     `json:"task"`
	Question       string     `json:"question"`
	Route          string     `json:"route"`
	Slots          []SlotSpec `json:"slots"`
	CleanOption    string     `json:"clean_option,omitempty"`
	PassOption     string     `json:"pass_option,omitempty"`
	EscalateOption string     `json:"escalate_option,omitempty"`
}

type lappiTaskRegistry struct {
	RegistryVersion int                          `json:"registry_version"`
	Tasks           map[string]lappiTaskContract `json:"tasks"`
}

type lappiTasksSchema struct {
	Tasks lappiTaskRegistry `json:"x-lappi-tasks"`
}

type lappiGoldenBundle struct {
	SchemaVersion int `json:"schema_version"`
	WireConstants struct {
		SchemaVersion             int      `json:"schema_version"`
		MaxPayloadBytes           int      `json:"max_payload_bytes"`
		SocketEnv                 string   `json:"socket_env"`
		DefaultSocketRelativeHome string   `json:"default_socket_relative_to_home"`
		Outcomes                  []string `json:"outcomes"`
		UnavailableReasons        []string `json:"unavailable_reasons"`
	} `json:"wire_constants"`
	CallerRecordConstants struct {
		Record              string   `json:"record"`
		RecordVersion       int      `json:"record_version"`
		Admission           string   `json:"admission"`
		StoreRelativeToHome string   `json:"store_relative_to_home"`
		HeldOutMarkers      []string `json:"held_out_markers"`
		StoreFileExtension  string   `json:"store_file_extension"`
		MaxRecordBytes      int      `json:"max_record_bytes"`
		MaxDayFileBytes     int64    `json:"max_day_file_bytes"`
		MaxStoreBytes       int64    `json:"max_store_bytes"`
	} `json:"caller_record_constants"`
	ReplyVectors []struct {
		Name            string   `json:"name"`
		SlotSpec        SlotSpec `json:"slot_spec"`
		RawReply        string   `json:"raw_reply"`
		ExpectedOutcome string   `json:"expected_outcome"`
		ExpectedKind    *string  `json:"expected_kind"`
		ExpectedBackend *string  `json:"expected_backend"`
		ExpectedChoice  *string  `json:"expected_choice"`
	} `json:"reply_vectors"`
	NotAskedVectors []struct {
		Name            string `json:"name"`
		PayloadBytes    int    `json:"payload_bytes"`
		ExpectedOutcome string `json:"expected_outcome"`
	} `json:"not_asked_vectors"`
	CapErrorVectors struct {
		RecordOverCap struct {
			LineBytes      int `json:"line_bytes"`
			MaxRecordBytes int `json:"max_record_bytes"`
		} `json:"record_over_cap"`
		DayFileOverCap struct {
			ExistingBytes   int64 `json:"existing_bytes"`
			AppendBytes     int   `json:"append_bytes"`
			MaxDayFileBytes int64 `json:"max_day_file_bytes"`
		} `json:"day_file_over_cap"`
		StoreOverCap struct {
			ExistingBytes int64 `json:"existing_bytes"`
			AppendBytes   int   `json:"append_bytes"`
			MaxStoreBytes int64 `json:"max_store_bytes"`
		} `json:"store_over_cap"`
		StoreAccounting struct {
			Files []struct {
				Path  string `json:"path"`
				Bytes int64  `json:"bytes"`
			} `json:"files"`
			CountedBytes int64 `json:"counted_bytes"`
		} `json:"store_accounting"`
		HeldOutPathCases []struct {
			RelativePath string `json:"relative_path"`
			Allowed      bool   `json:"allowed"`
		} `json:"held_out_path_cases"`
	} `json:"cap_error_vectors"`
	TaskRegistry    lappiTaskRegistry `json:"task_registry"`
	PRTriageVectors struct {
		RequestVectors []struct {
			Name            string  `json:"name"`
			RecordID        string  `json:"record_id"`
			ContextUTF8     string  `json:"context_utf8"`
			ExpectedRequest Request `json:"expected_request"`
		} `json:"request_vectors"`
		ReplyVectors []struct {
			Name             string `json:"name"`
			RawReply         string `json:"raw_reply"`
			ExpectedOutcome  string `json:"expected_outcome"`
			ExpectedDecision string `json:"expected_decision"`
			ExpectedPass     bool   `json:"expected_pass"`
			ExpectedEscalate bool   `json:"expected_escalate"`
			ExpectedReason   string `json:"expected_reason"`
		} `json:"reply_vectors"`
		CallerRecordVectors []struct {
			Name   string          `json:"name"`
			Record json.RawMessage `json:"record"`
		} `json:"caller_record_vectors"`
	} `json:"pr_triage_vectors"`
	PRTriageConstants struct {
		SchemaVersion     int      `json:"schema_version"`
		Task              string   `json:"task"`
		Question          string   `json:"question"`
		DecisionSlot      string   `json:"decision_slot"`
		DecisionSlotType  string   `json:"decision_slot_type"`
		DecisionOptions   []string `json:"decision_options"`
		PassDecision      string   `json:"pass_decision"`
		EscalateDecision  string   `json:"escalate_decision"`
		Route             string   `json:"route"`
		FailClosedDefault string   `json:"fail_closed_default"`
	} `json:"pr_triage_constants"`
	PRTriageRequestVectors []struct {
		Name  string `json:"name"`
		Input struct {
			Repository  string `json:"repository"`
			PullNumber  int    `json:"pull_number"`
			Title       string `json:"title"`
			Description string `json:"description"`
			Diff        string `json:"diff"`
		} `json:"input"`
		RecordID        string          `json:"record_id"`
		ExpectedRequest json.RawMessage `json:"expected_request"`
	} `json:"pr_triage_request_vectors"`
	PRTriageReplyVectors []struct {
		Name             string `json:"name"`
		RawReply         string `json:"raw_reply"`
		SchemaValid      bool   `json:"schema_valid"`
		ExpectedReading  string `json:"expected_reading"`
		ExpectedDecision string `json:"expected_decision"`
		ExpectedPass     bool   `json:"expected_pass"`
		ExpectedEscalate bool   `json:"expected_escalate"`
		ExpectedReason   string `json:"expected_reason"`
		ExpectedBackend  string `json:"expected_backend"`
	} `json:"pr_triage_reply_vectors"`
}

type lappiPRTriageSchema struct {
	Schema   string `json:"$schema"`
	ID       string `json:"$id"`
	PRTriage struct {
		SchemaVersion     int      `json:"schema_version"`
		Task              string   `json:"task"`
		Question          string   `json:"question"`
		DecisionSlot      string   `json:"decision_slot"`
		DecisionSlotType  string   `json:"decision_slot_type"`
		DecisionOptions   []string `json:"decision_options"`
		PassDecision      string   `json:"pass_decision"`
		EscalateDecision  string   `json:"escalate_decision"`
		Route             string   `json:"route"`
		FailClosedDefault string   `json:"fail_closed_default"`
	} `json:"x-lappi-pr-triage"`
	Defs map[string]any `json:"$defs"`
}

func protocolsLappiDir(t *testing.T) string {
	t.Helper()
	_, file, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("cannot resolve caller path")
	}
	// backend/go_orchestrator/devcouncil/lappi/contract_test.go -> protocols/lappi
	return filepath.Clean(filepath.Join(filepath.Dir(file), "..", "..", "..", "..", "protocols", "lappi"))
}

func loadJSONFile[T any](t *testing.T, path string) T {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	var out T
	if err := json.Unmarshal(raw, &out); err != nil {
		t.Fatalf("parse %s: %v", path, err)
	}
	return out
}

func TestCanonicalLappiContractConstantsAndSchemas(t *testing.T) {
	dir := protocolsLappiDir(t)
	wireSchema := loadJSONFile[lappiWireSchema](t, filepath.Join(dir, "wire.schema.json"))
	recordSchema := loadJSONFile[lappiCallerRecordSchema](t, filepath.Join(dir, "caller-record.schema.json"))
	golden := loadJSONFile[lappiGoldenBundle](t, filepath.Join(dir, "golden.v1.json"))

	if golden.SchemaVersion != 1 {
		t.Fatalf("golden schema_version = %d, want 1", golden.SchemaVersion)
	}

	// Wire schema <-> golden <-> Go constants parity.
	if wireSchema.Wire.MaxPayloadBytes != MaxPayloadBytes || golden.WireConstants.MaxPayloadBytes != MaxPayloadBytes {
		t.Fatalf("MaxPayloadBytes drift: go=%d schema=%d golden=%d", MaxPayloadBytes, wireSchema.Wire.MaxPayloadBytes, golden.WireConstants.MaxPayloadBytes)
	}
	if wireSchema.Wire.SocketEnv != SocketEnv || golden.WireConstants.SocketEnv != SocketEnv {
		t.Fatalf("SocketEnv drift: go=%q schema=%q golden=%q", SocketEnv, wireSchema.Wire.SocketEnv, golden.WireConstants.SocketEnv)
	}
	if wireSchema.Wire.DefaultSocketRelativeHome != defaultSocketRelativeToHome || golden.WireConstants.DefaultSocketRelativeHome != defaultSocketRelativeToHome {
		t.Fatalf("defaultSocketRelativeToHome drift: go=%q schema=%q golden=%q", defaultSocketRelativeToHome, wireSchema.Wire.DefaultSocketRelativeHome, golden.WireConstants.DefaultSocketRelativeHome)
	}

	gotOutcomes := make([]string, len(Readings))
	for i, r := range Readings {
		gotOutcomes[i] = r.String()
	}
	if !reflect.DeepEqual(gotOutcomes, wireSchema.Wire.Outcomes) || !reflect.DeepEqual(gotOutcomes, golden.WireConstants.Outcomes) {
		t.Fatalf("outcomes drift: go=%v schema=%v golden=%v", gotOutcomes, wireSchema.Wire.Outcomes, golden.WireConstants.Outcomes)
	}

	gotUnavailable := []string{
		UnavailableSocketNotFound,
		UnavailableConnectRefused,
		UnavailableDeadline,
		UnavailableClosedWithoutReply,
		UnavailableReplyOverCap,
		UnavailableReplyUnparseable,
	}
	if !reflect.DeepEqual(gotUnavailable, wireSchema.Wire.UnavailableReasons) || !reflect.DeepEqual(gotUnavailable, golden.WireConstants.UnavailableReasons) {
		t.Fatalf("unavailable_reasons drift: go=%v schema=%v golden=%v", gotUnavailable, wireSchema.Wire.UnavailableReasons, golden.WireConstants.UnavailableReasons)
	}

	// Caller-record schema <-> golden <-> Go constants parity.
	rc := recordSchema.CallerRecord
	gc := golden.CallerRecordConstants
	if rc.Record != recordDiscriminant || gc.Record != recordDiscriminant {
		t.Fatalf("record discriminant drift: go=%q schema=%q golden=%q", recordDiscriminant, rc.Record, gc.Record)
	}
	if rc.RecordVersion != recordVersion || gc.RecordVersion != recordVersion {
		t.Fatalf("record_version drift: go=%d schema=%d golden=%d", recordVersion, rc.RecordVersion, gc.RecordVersion)
	}
	if rc.Admission != admissionNotAdmitted || gc.Admission != admissionNotAdmitted {
		t.Fatalf("admission drift: go=%q schema=%q golden=%q", admissionNotAdmitted, rc.Admission, gc.Admission)
	}
	if rc.StoreRelativeToHome != StoreRelativeToHome || gc.StoreRelativeToHome != StoreRelativeToHome {
		t.Fatalf("StoreRelativeToHome drift: go=%q schema=%q golden=%q", StoreRelativeToHome, rc.StoreRelativeToHome, gc.StoreRelativeToHome)
	}
	gotMarkers := heldOutMarkers[:]
	if !reflect.DeepEqual(gotMarkers, rc.HeldOutMarkers) || !reflect.DeepEqual(gotMarkers, gc.HeldOutMarkers) {
		t.Fatalf("held_out_markers drift: go=%v schema=%v golden=%v", gotMarkers, rc.HeldOutMarkers, gc.HeldOutMarkers)
	}
	if rc.StoreFileExtension != ".jsonl" || gc.StoreFileExtension != ".jsonl" {
		t.Fatalf("store_file_extension drift: schema=%q golden=%q, want \".jsonl\"", rc.StoreFileExtension, gc.StoreFileExtension)
	}
	if rc.MaxRecordBytes != MaxRecordBytes || gc.MaxRecordBytes != MaxRecordBytes {
		t.Fatalf("MaxRecordBytes drift: go=%d schema=%d golden=%d", MaxRecordBytes, rc.MaxRecordBytes, gc.MaxRecordBytes)
	}
	if rc.MaxDayFileBytes != MaxDayFileBytes || gc.MaxDayFileBytes != MaxDayFileBytes {
		t.Fatalf("MaxDayFileBytes drift: go=%d schema=%d golden=%d", MaxDayFileBytes, rc.MaxDayFileBytes, gc.MaxDayFileBytes)
	}
	if rc.MaxStoreBytes != MaxStoreBytes || gc.MaxStoreBytes != MaxStoreBytes {
		t.Fatalf("MaxStoreBytes drift: go=%d schema=%d golden=%d", MaxStoreBytes, rc.MaxStoreBytes, gc.MaxStoreBytes)
	}
}

func TestCanonicalLappiGoldenReplyAndNotAskedVectors(t *testing.T) {
	dir := protocolsLappiDir(t)
	golden := loadJSONFile[lappiGoldenBundle](t, filepath.Join(dir, "golden.v1.json"))

	seenOutcomes := map[string]bool{}
	for _, vec := range golden.ReplyVectors {
		t.Run(vec.Name, func(t *testing.T) {
			res := parseReply([]byte(vec.RawReply), []SlotSpec{vec.SlotSpec})
			if got := res.Reading.String(); got != vec.ExpectedOutcome {
				t.Fatalf("reading = %q, want %q (res=%+v)", got, vec.ExpectedOutcome, res)
			}
			wantKind := ""
			if vec.ExpectedKind != nil {
				wantKind = *vec.ExpectedKind
			}
			if res.Kind != wantKind {
				t.Fatalf("kind = %q, want %q", res.Kind, wantKind)
			}
			wantBackend := ""
			if vec.ExpectedBackend != nil {
				wantBackend = *vec.ExpectedBackend
			}
			if res.Backend != wantBackend {
				t.Fatalf("backend = %q, want %q", res.Backend, wantBackend)
			}
			if vec.ExpectedChoice != nil {
				slot, ok := res.Slots[vec.SlotSpec.Name]
				if !ok {
					t.Fatalf("missing slot %q", vec.SlotSpec.Name)
				}
				choice, ok := slot.Choice()
				if !ok || choice != *vec.ExpectedChoice {
					t.Fatalf("choice = (%q, %v), want (%q, true)", choice, ok, *vec.ExpectedChoice)
				}
			}
		})
		seenOutcomes[vec.ExpectedOutcome] = true
	}

	for _, vec := range golden.NotAskedVectors {
		t.Run(vec.Name, func(t *testing.T) {
			c, err := NewClient(filepath.Join(shortDir(t), "absent.sock"), time.Second)
			if err != nil {
				t.Fatal(err)
			}
			req := NewDefectClassRequest(bytes.Repeat([]byte("x"), vec.PayloadBytes), "0123456789abcdef0123456789abcdef")
			res := c.Ask(context.Background(), req)
			if got := res.Reading.String(); got != vec.ExpectedOutcome {
				t.Fatalf("reading = %q, want %q", got, vec.ExpectedOutcome)
			}
			seenOutcomes[vec.ExpectedOutcome] = true
		})
	}

	for _, outcome := range golden.WireConstants.Outcomes {
		if !seenOutcomes[outcome] {
			t.Fatalf("golden vectors did not cover outcome %q", outcome)
		}
	}
}

func TestCanonicalLappiGoldenCapAndHeldOutVectors(t *testing.T) {
	dir := protocolsLappiDir(t)
	golden := loadJSONFile[lappiGoldenBundle](t, filepath.Join(dir, "golden.v1.json"))
	caps := golden.CapErrorVectors

	// Held-out path marker cases.
	base := t.TempDir()
	for _, tc := range caps.HeldOutPathCases {
		root := filepath.Join(base, filepath.FromSlash(tc.RelativePath))
		_, err := NewWriter(root, &bytes.Buffer{})
		if tc.Allowed && err != nil {
			t.Fatalf("NewWriter(%q) unexpectedly failed: %v", tc.RelativePath, err)
		}
		if !tc.Allowed && err == nil {
			t.Fatalf("NewWriter(%q) unexpectedly succeeded; expected held-out rejection", tc.RelativePath)
		}
	}

	// Record over cap (> 64 KiB).
	w := newTestWriter(t, heldoutRoot(t))
	overLine := bytes.Repeat([]byte("a"), caps.RecordOverCap.LineBytes)
	if err := w.Append(overLine); !errors.Is(err, ErrRecordTooLarge) {
		t.Fatalf("Append(%d bytes) = %v, want ErrRecordTooLarge", caps.RecordOverCap.LineBytes, err)
	}

	// Day-file over cap (> 32 MiB).
	dayRoot := heldoutRoot(t)
	dayWriter := newTestWriter(t, dayRoot)
	if err := os.MkdirAll(filepath.Dir(todayFile(dayRoot)), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.Truncate(func() string {
		p := todayFile(dayRoot)
		if err := os.WriteFile(p, nil, 0o600); err != nil {
			t.Fatal(err)
		}
		return p
	}(), caps.DayFileOverCap.ExistingBytes); err != nil {
		t.Fatal(err)
	}
	if err := dayWriter.Append(bytes.Repeat([]byte("b"), caps.DayFileOverCap.AppendBytes)); !errors.Is(err, ErrDayFileFull) {
		t.Fatalf("day-file cap Append = %v, want ErrDayFileFull", err)
	}

	// Store over cap (> 256 MiB).
	storeRoot := heldoutRoot(t)
	storeWriter := newTestWriter(t, storeRoot)
	storeDir := filepath.Dir(todayFile(storeRoot))
	if err := os.MkdirAll(storeDir, 0o700); err != nil {
		t.Fatal(err)
	}
	prevFile := filepath.Join(storeDir, "2026-10-05.jsonl")
	if err := os.WriteFile(prevFile, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Truncate(prevFile, caps.StoreOverCap.ExistingBytes); err != nil {
		t.Fatal(err)
	}
	if err := storeWriter.Append(bytes.Repeat([]byte("c"), caps.StoreOverCap.AppendBytes)); !errors.Is(err, ErrStoreFull) {
		t.Fatalf("store cap Append = %v, want ErrStoreFull", err)
	}
}

func TestCanonicalLappiTaskRegistryAndPRTriageVectors(t *testing.T) {
	dir := protocolsLappiDir(t)
	tasksSchema := loadJSONFile[lappiTasksSchema](t, filepath.Join(dir, "tasks.schema.json"))
	golden := loadJSONFile[lappiGoldenBundle](t, filepath.Join(dir, "golden.v1.json"))

	if tasksSchema.Tasks.RegistryVersion != 1 || golden.TaskRegistry.RegistryVersion != 1 {
		t.Fatalf("task registry version drift: schema=%d golden=%d", tasksSchema.Tasks.RegistryVersion, golden.TaskRegistry.RegistryVersion)
	}
	if !reflect.DeepEqual(tasksSchema.Tasks, golden.TaskRegistry) {
		t.Fatalf("tasks.schema.json and golden.v1.json task_registry drifted:\nschema=%+v\ngolden=%+v", tasksSchema.Tasks, golden.TaskRegistry)
	}

	// Verify code.defect_class Go constants match unified registry.
	dcTask, ok := tasksSchema.Tasks.Tasks[DefectClassTask]
	if !ok {
		t.Fatalf("tasks.schema.json missing %q", DefectClassTask)
	}
	if dcTask.SchemaVersion != 1 || dcTask.Question != DefectClassQuestion || dcTask.CleanOption != DefectClassClean || !reflect.DeepEqual(dcTask.Slots, DefectClassSlots()) {
		t.Fatalf("code.defect_class drift: schema=%+v go_slots=%+v", dcTask, DefectClassSlots())
	}

	// Verify pr.triage.v1 Go constants match unified registry.
	prTask, ok := tasksSchema.Tasks.Tasks[PRTriageTask]
	if !ok {
		t.Fatalf("tasks.schema.json missing %q", PRTriageTask)
	}
	if prTask.SchemaVersion != PRTriageSchemaVersion ||
		prTask.Question != PRTriageQuestion ||
		prTask.PassOption != PRTriageDecisionPass ||
		prTask.EscalateOption != PRTriageDecisionEscalate ||
		!reflect.DeepEqual(prTask.Slots, PRTriageSlots()) {
		t.Fatalf("pr.triage.v1 drift: schema=%+v go_slots=%+v", prTask, PRTriageSlots())
	}

	// Verify gitpulse.commit_type is registered in the unified task registry.
	commitTask, ok := tasksSchema.Tasks.Tasks["gitpulse.commit_type"]
	if !ok {
		t.Fatalf("tasks.schema.json missing %q", "gitpulse.commit_type")
	}
	if commitTask.SchemaVersion != 1 || commitTask.Route != "generic" || len(commitTask.Slots) != 1 || commitTask.Slots[0].Name != "commit_type" {
		t.Fatalf("gitpulse.commit_type drift: schema=%+v", commitTask)
	}

	// Validate pr.triage.v1 request vectors.
	if len(golden.PRTriageVectors.RequestVectors) == 0 {
		t.Fatal("golden pr_triage_vectors.request_vectors is empty")
	}
	for _, vec := range golden.PRTriageVectors.RequestVectors {
		t.Run("request/"+vec.Name, func(t *testing.T) {
			got := NewPRTriageRequest([]byte(vec.ContextUTF8), vec.RecordID)
			if !reflect.DeepEqual(got, vec.ExpectedRequest) {
				t.Fatalf("NewPRTriageRequest mismatch:\ngot:  %+v\nwant: %+v", got, vec.ExpectedRequest)
			}
			encoded, err := got.Encode()
			if err != nil {
				t.Fatalf("Encode() failed: %v", err)
			}
			if len(encoded) > MaxPayloadBytes {
				t.Fatalf("encoded request exceeded MaxPayloadBytes: %d", len(encoded))
			}
		})
	}

	// Validate pr.triage.v1 reply vectors through parseReply + ParsePRTriageResult.
	if len(golden.PRTriageVectors.ReplyVectors) == 0 {
		t.Fatal("golden pr_triage_vectors.reply_vectors is empty")
	}
	for _, vec := range golden.PRTriageVectors.ReplyVectors {
		t.Run("reply/"+vec.Name, func(t *testing.T) {
			res := parseReply([]byte(vec.RawReply), PRTriageSlots())
			if got := res.Reading.String(); got != vec.ExpectedOutcome {
				t.Fatalf("reading = %q, want %q", got, vec.ExpectedOutcome)
			}
			outcome := ParsePRTriageResult(res)
			if outcome.Decision != vec.ExpectedDecision ||
				outcome.Pass != vec.ExpectedPass ||
				outcome.Escalate != vec.ExpectedEscalate ||
				outcome.Reason != vec.ExpectedReason {
				t.Fatalf("ParsePRTriageResult mismatch: got %+v, want decision=%q pass=%v escalate=%v reason=%q",
					outcome, vec.ExpectedDecision, vec.ExpectedPass, vec.ExpectedEscalate, vec.ExpectedReason)
			}
		})
	}

	// Validate pr.triage.v1 caller-record vectors can be written to a held-out store.
	if len(golden.PRTriageVectors.CallerRecordVectors) == 0 {
		t.Fatal("golden pr_triage_vectors.caller_record_vectors is empty")
	}
	w := newTestWriter(t, heldoutRoot(t))
	for _, vec := range golden.PRTriageVectors.CallerRecordVectors {
		t.Run("caller_record/"+vec.Name, func(t *testing.T) {
			var compact bytes.Buffer
			if err := json.Compact(&compact, vec.Record); err != nil {
				t.Fatalf("compact record JSON: %v", err)
			}
			if err := w.Append(compact.Bytes()); err != nil {
				t.Fatalf("Append(%s) failed: %v", vec.Name, err)
			}
		})
	}
}

func validatePRTriageRequestAgainstSchema(schema lappiPRTriageSchema, raw []byte) error {
	var obj map[string]any
	if err := json.Unmarshal(raw, &obj); err != nil {
		return err
	}
	required := []string{"schema_version", "task", "context_b64", "context_len", "question", "slots", "route", "example_id", "metadata"}
	if len(obj) != len(required) {
		return errors.New("unexpected number of top-level keys in pr.triage.v1 request")
	}
	for _, k := range required {
		if _, ok := obj[k]; !ok {
			return errors.New("missing required request key: " + k)
		}
	}
	if v, ok := obj["schema_version"].(float64); !ok || int(v) != schema.PRTriage.SchemaVersion {
		return errors.New("schema_version mismatch")
	}
	if v, ok := obj["task"].(string); !ok || v != schema.PRTriage.Task {
		return errors.New("task mismatch")
	}
	if v, ok := obj["question"].(string); !ok || v != schema.PRTriage.Question {
		return errors.New("question mismatch")
	}
	if v, ok := obj["route"].(string); !ok || v != schema.PRTriage.Route {
		return errors.New("route mismatch")
	}
	exampleIDRe := regexp.MustCompile(`^[a-z0-9._-]+:pr\.triage\.v1:[0-9a-f]{32}$`)
	if v, ok := obj["example_id"].(string); !ok || !exampleIDRe.MatchString(v) {
		return errors.New("example_id does not match canonical pr.triage.v1 pattern")
	}
	meta, ok := obj["metadata"].(map[string]any)
	if !ok || len(meta) != 0 {
		return errors.New("metadata must be an empty object")
	}
	slots, ok := obj["slots"].([]any)
	if !ok || len(slots) != 1 {
		return errors.New("slots must have exactly 1 entry")
	}
	slot, ok := slots[0].(map[string]any)
	if !ok || len(slot) != 3 {
		return errors.New("slot must have name, type, options")
	}
	if slot["name"] != schema.PRTriage.DecisionSlot || slot["type"] != schema.PRTriage.DecisionSlotType {
		return errors.New("slot name/type mismatch")
	}
	rawOpts, ok := slot["options"].([]any)
	if !ok || len(rawOpts) != len(schema.PRTriage.DecisionOptions) {
		return errors.New("slot options length mismatch")
	}
	for i, want := range schema.PRTriage.DecisionOptions {
		if rawOpts[i] != want {
			return errors.New("slot options mismatch")
		}
	}
	return nil
}

func validatePRTriageReplyAgainstSchema(schema lappiPRTriageSchema, raw []byte) error {
	var obj map[string]any
	if err := json.Unmarshal(raw, &obj); err != nil {
		return err
	}
	status, _ := obj["status"].(string)
	if v, ok := obj["schema_version"].(float64); !ok || int(v) != schema.PRTriage.SchemaVersion {
		return errors.New("schema_version mismatch")
	}
	switch status {
	case "ok":
		if len(obj) != 5 {
			return errors.New("unexpected keys in ok reply")
		}
		backend, ok := obj["backend"].(string)
		if !ok || !regexp.MustCompile(`^[!-~]{1,256}$`).MatchString(backend) {
			return errors.New("invalid backend")
		}
		if _, ok := obj["degraded"].(bool); !ok {
			return errors.New("degraded must be bool")
		}
		slots, ok := obj["slots"].(map[string]any)
		if !ok || len(slots) != 1 {
			return errors.New("slots must contain only triage_decision")
		}
		slotAny, ok := slots[schema.PRTriage.DecisionSlot]
		if !ok {
			return errors.New("missing triage_decision slot")
		}
		slot, ok := slotAny.(map[string]any)
		if !ok || len(slot) != 5 {
			return errors.New("triage_decision slot must have 5 fields")
		}
		noul, ok := slot["noul"].(bool)
		if !ok {
			return errors.New("noul must be bool")
		}
		if _, ok := slot["degraded"].(bool); !ok {
			return errors.New("slot degraded must be bool")
		}
		score, ok := slot["score"].(float64)
		if !ok || score < 0 || score > 1 {
			return errors.New("score out of range [0,1]")
		}
		val := slot["value"]
		if noul {
			if val != nil {
				return errors.New("value must be null when noul=true")
			}
		} else {
			strVal, ok := val.(string)
			if !ok || !slices.Contains(schema.PRTriage.DecisionOptions, strVal) {
				return errors.New("value must be one of decision_options when noul=false")
			}
		}
		if cs := slot["conformal_set"]; cs != nil {
			arr, ok := cs.([]any)
			if !ok {
				return errors.New("conformal_set must be null or array")
			}
			for _, item := range arr {
				s, ok := item.(string)
				if !ok || !slices.Contains(schema.PRTriage.DecisionOptions, s) {
					return errors.New("conformal_set element not in decision_options")
				}
			}
		}
		return nil
	case "refused":
		if len(obj) != 4 {
			return errors.New("unexpected keys in refused reply")
		}
		refusal, ok := obj["refusal"].(map[string]any)
		if !ok {
			return errors.New("missing refusal object")
		}
		kind, ok := refusal["kind"].(string)
		if !ok || !regexp.MustCompile(`^[a-z][a-z0-9_]{0,63}$`).MatchString(kind) {
			return errors.New("invalid refusal.kind")
		}
		if _, ok := obj["message"].(string); !ok {
			return errors.New("message must be string")
		}
		return nil
	case "error":
		if len(obj) != 4 {
			return errors.New("unexpected keys in error reply")
		}
		errObj, ok := obj["error"].(map[string]any)
		if !ok {
			return errors.New("missing error object")
		}
		kind, ok := errObj["kind"].(string)
		if !ok || !regexp.MustCompile(`^[a-z][a-z0-9_]{0,63}$`).MatchString(kind) {
			return errors.New("invalid error.kind")
		}
		if _, ok := obj["message"].(string); !ok {
			return errors.New("message must be string")
		}
		return nil
	default:
		return errors.New("unknown reply status")
	}
}

func TestCanonicalPRTriageContractAndGoldenVectors(t *testing.T) {
	dir := protocolsLappiDir(t)
	schema := loadJSONFile[lappiPRTriageSchema](t, filepath.Join(dir, "pr-triage.v1.schema.json"))
	golden := loadJSONFile[lappiGoldenBundle](t, filepath.Join(dir, "golden.v1.json"))

	if schema.ID != "https://devcouncil.dev/protocols/lappi/pr-triage.v1.schema.json" {
		t.Fatalf("unexpected schema $id: %q", schema.ID)
	}
	for _, def := range []string{"triage_decision", "triage_decision_slot_spec", "request", "triage_slot_answer", "reply_ok", "reply_refused", "reply_error"} {
		if _, ok := schema.Defs[def]; !ok {
			t.Fatalf("pr-triage.v1.schema.json missing $defs.%s", def)
		}
	}

	// Schema <-> golden <-> Go request.go constants parity.
	sc := schema.PRTriage
	gc := golden.PRTriageConstants
	if sc.SchemaVersion != PRTriageSchemaVersion || gc.SchemaVersion != PRTriageSchemaVersion {
		t.Fatalf("PRTriageSchemaVersion drift: go=%d schema=%d golden=%d", PRTriageSchemaVersion, sc.SchemaVersion, gc.SchemaVersion)
	}
	if sc.Task != PRTriageTask || gc.Task != PRTriageTask {
		t.Fatalf("PRTriageTask drift: go=%q schema=%q golden=%q", PRTriageTask, sc.Task, gc.Task)
	}
	if sc.Question != PRTriageQuestion || gc.Question != PRTriageQuestion {
		t.Fatalf("PRTriageQuestion drift: go=%q schema=%q golden=%q", PRTriageQuestion, sc.Question, gc.Question)
	}
	if sc.DecisionSlot != PRTriageDecisionSlot || gc.DecisionSlot != PRTriageDecisionSlot {
		t.Fatalf("PRTriageDecisionSlot drift: go=%q schema=%q golden=%q", PRTriageDecisionSlot, sc.DecisionSlot, gc.DecisionSlot)
	}
	if sc.DecisionSlotType != SlotChoice || gc.DecisionSlotType != SlotChoice {
		t.Fatalf("DecisionSlotType drift: go=%q schema=%q golden=%q", SlotChoice, sc.DecisionSlotType, gc.DecisionSlotType)
	}
	if !reflect.DeepEqual(PRTriageDecisionOptions, sc.DecisionOptions) || !reflect.DeepEqual(PRTriageDecisionOptions, gc.DecisionOptions) {
		t.Fatalf("PRTriageDecisionOptions drift: go=%v schema=%v golden=%v", PRTriageDecisionOptions, sc.DecisionOptions, gc.DecisionOptions)
	}
	if sc.PassDecision != PRTriageDecisionPass || gc.PassDecision != PRTriageDecisionPass {
		t.Fatalf("PRTriageDecisionPass drift: go=%q schema=%q golden=%q", PRTriageDecisionPass, sc.PassDecision, gc.PassDecision)
	}
	if sc.EscalateDecision != PRTriageDecisionEscalate || gc.EscalateDecision != PRTriageDecisionEscalate {
		t.Fatalf("PRTriageDecisionEscalate drift: go=%q schema=%q golden=%q", PRTriageDecisionEscalate, sc.EscalateDecision, gc.EscalateDecision)
	}
	if sc.FailClosedDefault != PRTriageDecisionEscalate || gc.FailClosedDefault != PRTriageDecisionEscalate {
		t.Fatalf("FailClosedDefault drift: go=%q schema=%q golden=%q", PRTriageDecisionEscalate, sc.FailClosedDefault, gc.FailClosedDefault)
	}

	if len(golden.PRTriageRequestVectors) == 0 {
		t.Fatal("golden.v1.json has no pr_triage_request_vectors")
	}
	for _, vec := range golden.PRTriageRequestVectors {
		t.Run("request/"+vec.Name, func(t *testing.T) {
			ctxBytes := BuildPRTriageContext(PRTriageInput{
				Repository:  vec.Input.Repository,
				PullNumber:  vec.Input.PullNumber,
				Title:       vec.Input.Title,
				Description: vec.Input.Description,
				Diff:        []byte(vec.Input.Diff),
			})
			req := NewPRTriageRequest(ctxBytes, vec.RecordID)
			encoded, err := req.Encode()
			if err != nil {
				t.Fatalf("Encode: %v", err)
			}
			if err := validatePRTriageRequestAgainstSchema(schema, encoded); err != nil {
				t.Fatalf("encoded request failed schema validation: %v", err)
			}
			if err := validatePRTriageRequestAgainstSchema(schema, vec.ExpectedRequest); err != nil {
				t.Fatalf("golden expected_request failed schema validation: %v", err)
			}
			var gotObj, wantObj map[string]any
			if err := json.Unmarshal(encoded, &gotObj); err != nil {
				t.Fatalf("unmarshal encoded: %v", err)
			}
			if err := json.Unmarshal(vec.ExpectedRequest, &wantObj); err != nil {
				t.Fatalf("unmarshal expected: %v", err)
			}
			if !reflect.DeepEqual(gotObj, wantObj) {
				t.Fatalf("NewPRTriageRequest mismatch:\ngot:  %s\nwant: %s", encoded, vec.ExpectedRequest)
			}
		})
	}

	if len(golden.PRTriageReplyVectors) == 0 {
		t.Fatal("golden.v1.json has no pr_triage_reply_vectors")
	}
	for _, vec := range golden.PRTriageReplyVectors {
		t.Run("reply/"+vec.Name, func(t *testing.T) {
			schemaErr := validatePRTriageReplyAgainstSchema(schema, []byte(vec.RawReply))
			if vec.SchemaValid && schemaErr != nil {
				t.Fatalf("expected reply to satisfy pr-triage.v1.schema.json, got error: %v", schemaErr)
			}
			if !vec.SchemaValid && schemaErr == nil {
				t.Fatalf("expected invalid reply to fail pr-triage.v1.schema.json validation")
			}

			rawRes := parseReply([]byte(vec.RawReply), PRTriageSlots())
			out := ParsePRTriageResult(rawRes)
			if got := out.Reading.String(); got != vec.ExpectedReading {
				t.Fatalf("Reading = %q, want %q", got, vec.ExpectedReading)
			}
			if out.Decision != vec.ExpectedDecision {
				t.Fatalf("Decision = %q, want %q", out.Decision, vec.ExpectedDecision)
			}
			if out.Pass != vec.ExpectedPass || out.Escalate != vec.ExpectedEscalate {
				t.Fatalf("Pass=%v Escalate=%v, want Pass=%v Escalate=%v", out.Pass, out.Escalate, vec.ExpectedPass, vec.ExpectedEscalate)
			}
			if out.Reason != vec.ExpectedReason {
				t.Fatalf("Reason = %q, want %q", out.Reason, vec.ExpectedReason)
			}
			if out.Backend != vec.ExpectedBackend {
				t.Fatalf("Backend = %q, want %q", out.Backend, vec.ExpectedBackend)
			}
		})
	}
}

// The store cap counts every regular file directly in the store folder. The
// Rust client is held to the same golden example.
func TestGoldenStoreAccounting(t *testing.T) {
	golden := loadJSONFile[lappiGoldenBundle](t, filepath.Join(protocolsLappiDir(t), "golden.v1.json"))
	vector := golden.CapErrorVectors.StoreAccounting
	if len(vector.Files) == 0 {
		t.Fatal("golden cap_error_vectors.store_accounting is empty")
	}
	dir := t.TempDir()
	for _, f := range vector.Files {
		path := filepath.Join(dir, filepath.FromSlash(f.Path))
		if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, make([]byte, f.Bytes), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	got, err := dirBytes(dir)
	if err != nil {
		t.Fatal(err)
	}
	if got != vector.CountedBytes {
		t.Fatalf("dirBytes = %d, want %d", got, vector.CountedBytes)
	}
}
