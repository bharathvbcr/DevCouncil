// Session telemetry doctor tests from PR #157; kept separate from doctor_test.go
// because that file is unix-only and these run on every platform.

package main

import (
	"bytes"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func TestDevmapSessionTelemetryWarningReadOnlyAndZeroQueryDetection(t *testing.T) {
	t.Setenv("DEVMAP_HOME", "")
	root := t.TempDir()

	// No state dir -> empty warning, must not create .devmap or .devcouncil.
	if w := devmapSessionTelemetryWarning(root); w != "" {
		t.Fatalf("expected no warning without sessions dir, got %q", w)
	}
	for _, dir := range []string{".devmap", ".devcouncil"} {
		if _, err := os.Stat(filepath.Join(root, dir)); !os.IsNotExist(err) {
			t.Fatalf("doctor must stay read-only; %s appeared", dir)
		}
	}

	sessionsDir := filepath.Join(root, ".devcouncil", "codeintel", "sessions")
	if err := os.MkdirAll(sessionsDir, 0o755); err != nil {
		t.Fatal(err)
	}

	// Report that queried before concurrent log rotation must not warn.
	rotated := `{"query_count":0,"session_query_count":0,"session_queried_before_rotation":true,"unreadable_lines":0}`
	if err := os.WriteFile(filepath.Join(sessionsDir, "session-1.json"), []byte(rotated), 0o644); err != nil {
		t.Fatal(err)
	}
	if w := devmapSessionTelemetryWarning(root); w != "" {
		t.Fatalf("expected no warning for post-rotation queried session, got %q", w)
	}

	// Concurrent session report where this session made zero queries must warn.
	zeroSession := `{"query_count":4,"session_query_count":0,"session_queried_before_rotation":false,"unreadable_lines":0}`
	if err := os.WriteFile(filepath.Join(sessionsDir, "session-2.json"), []byte(zeroSession), 0o644); err != nil {
		t.Fatal(err)
	}
	w := devmapSessionTelemetryWarning(root)
	if !strings.Contains(w, "1 of the 2") || !strings.Contains(w, "zero DevMap queries") {
		t.Fatalf("unexpected telemetry warning: %q", w)
	}
}

func TestDevmapSessionTelemetryWarningRefusesSymlinkedSessionsDir(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("symlink creation requires elevated privileges on Windows")
	}
	t.Setenv("DEVMAP_HOME", "")
	root := t.TempDir()
	outside := t.TempDir()
	if err := os.WriteFile(filepath.Join(outside, "session-1.json"), []byte(`{"query_count":0}`), 0o644); err != nil {
		t.Fatal(err)
	}
	codeintel := filepath.Join(root, ".devmap", "codeintel")
	if err := os.MkdirAll(codeintel, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(codeintel, "sessions")); err != nil {
		t.Fatal(err)
	}
	if w := devmapSessionTelemetryWarning(root); w != "" {
		t.Fatalf("expected symlinked sessions dir to be refused, got %q", w)
	}
}

func TestPrintDoctorAndJSONIncludeWarningsWithoutFailingOK(t *testing.T) {
	report := doctorReport{
		OK:          true,
		Root:        "/tmp/repo",
		WorkbenchDB: "/tmp/repo/.devcouncil/state.sqlite",
		DBOrigin:    "default",
		GateMode:    "advisory",
		ReadyItems:  1,
		Offered:     1,
		Warnings:    []string{"1 of the 1 most recent DevMap session report(s) recorded zero DevMap queries"},
	}

	oldStdout := os.Stdout
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stdout = w
	printDoctor(report)
	_ = w.Close()
	os.Stdout = oldStdout

	var buf bytes.Buffer
	if _, err := io.Copy(&buf, r); err != nil {
		t.Fatal(err)
	}
	_ = r.Close()
	text := buf.String()
	if !strings.Contains(text, "warning:") || !strings.Contains(text, "zero DevMap queries") {
		t.Fatalf("expected warning line in text output, got:\n%s", text)
	}

	raw, err := json.Marshal(report)
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(raw, &decoded); err != nil {
		t.Fatal(err)
	}
	if decoded["ok"] != true {
		t.Fatalf("expected ok=true with non-fatal warning, got %v", decoded["ok"])
	}
	warnings, ok := decoded["warnings"].([]any)
	if !ok || len(warnings) != 1 {
		t.Fatalf("expected 1 warning in json output, got %v", decoded["warnings"])
	}
}
