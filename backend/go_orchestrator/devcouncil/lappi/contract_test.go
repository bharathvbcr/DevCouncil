package lappi

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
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
		MaxRecordBytes      int      `json:"max_record_bytes"`
		MaxDayFileBytes     int64    `json:"max_day_file_bytes"`
		MaxStoreBytes       int64    `json:"max_store_bytes"`
	} `json:"x-lappi-caller-record"`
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
		HeldOutPathCases []struct {
			RelativePath string `json:"relative_path"`
			Allowed      bool   `json:"allowed"`
		} `json:"held_out_path_cases"`
	} `json:"cap_error_vectors"`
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
