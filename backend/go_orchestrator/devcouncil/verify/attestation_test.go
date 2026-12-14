package verify

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestTestAttestationEncodeDecodeDeterministic(t *testing.T) {
	logSHA, outSHA, errSHA := HashTestLogs("--- PASS: TestA (0.00s)\n", "")
	head := strings.Repeat("a", 40)
	subject := "tree-sha256:" + strings.Repeat("b", 64)

	att := &TestAttestation{
		SchemaVersion: TestAttestationSchemaVersion,
		HeadSHA:       head,
		SubjectHash:   subject,
		Targets: []TestTargetAttestation{
			{Target: "pkg/z_test.go", Status: TestTargetPassed, ExitCode: 0, LogSHA256: logSHA, StdoutSHA256: outSHA, StderrSHA256: errSHA},
			{Target: "pkg/a_test.go", Status: TestTargetFailed, ExitCode: 1, LogSHA256: logSHA},
		},
	}

	b1, err := att.Encode()
	if err != nil {
		t.Fatalf("Encode: %v", err)
	}
	b2, err := att.Encode()
	if err != nil {
		t.Fatalf("Encode 2: %v", err)
	}
	if !bytes.Equal(b1, b2) {
		t.Fatal("Encode is not deterministic")
	}

	decoded, err := DecodeTestAttestation(b1)
	if err != nil {
		t.Fatalf("DecodeTestAttestation: %v", err)
	}
	if decoded.HeadSHA != head || decoded.SubjectHash != subject {
		t.Fatalf("decoded identity mismatch: %+v", decoded)
	}
	if len(decoded.Targets) != 2 || decoded.Targets[0].Target != "pkg/a_test.go" || decoded.Targets[1].Target != "pkg/z_test.go" {
		t.Fatalf("targets not canonically sorted: %+v", decoded.Targets)
	}
	if got, ok := decoded.TargetStatus("./pkg/z_test.go"); !ok || got.Status != TestTargetPassed {
		t.Fatalf("TargetStatus normalized lookup failed: ok=%v got=%+v", ok, got)
	}

	// LoadTestAttestation round-trip from disk.
	p := filepath.Join(t.TempDir(), "attestation.json")
	if err := os.WriteFile(p, b1, 0o600); err != nil {
		t.Fatal(err)
	}
	loaded, err := LoadTestAttestation(p)
	if err != nil {
		t.Fatalf("LoadTestAttestation: %v", err)
	}
	if len(loaded.Targets) != 2 {
		t.Fatalf("loaded targets = %+v", loaded.Targets)
	}
}

func TestTestAttestationRejectsInvalidPayloads(t *testing.T) {
	validDigest := strings.Repeat("0", 64)
	validHead := strings.Repeat("a", 40)

	cases := map[string]string{
		"bad_schema":       `{"schema_version":2,"head_sha":"` + validHead + `","targets":[]}`,
		"unknown_field":    `{"schema_version":1,"head_sha":"` + validHead + `","extra":true,"targets":[]}`,
		"bad_head_sha":     `{"schema_version":1,"head_sha":"not-a-sha","targets":[]}`,
		"bad_subject_hash": `{"schema_version":1,"subject_hash":"BAD SUBJECT","targets":[]}`,
		"duplicate_target": `{"schema_version":1,"head_sha":"` + validHead + `","targets":[{"target":"pkg/a_test.go","status":"passed","exit_code":0,"log_sha256":"` + validDigest + `"},{"target":"./pkg/a_test.go","status":"failed","exit_code":1,"log_sha256":"` + validDigest + `"}]}`,
		"passed_nonzero":   `{"schema_version":1,"head_sha":"` + validHead + `","targets":[{"target":"pkg/a_test.go","status":"passed","exit_code":1,"log_sha256":"` + validDigest + `"}]}`,
		"bad_log_sha":      `{"schema_version":1,"head_sha":"` + validHead + `","targets":[{"target":"pkg/a_test.go","status":"passed","exit_code":0,"log_sha256":"short"}]}`,
		"bad_status":       `{"schema_version":1,"head_sha":"` + validHead + `","targets":[{"target":"pkg/a_test.go","status":"unknown","exit_code":0,"log_sha256":"` + validDigest + `"}]}`,
		"trailing_data":    `{"schema_version":1,"targets":[]}{"extra":1}`,
	}
	for name, raw := range cases {
		t.Run(name, func(t *testing.T) {
			if _, err := DecodeTestAttestation([]byte(raw)); err == nil {
				t.Fatalf("%s: expected validation error, got nil", name)
			}
		})
	}
}

func TestCaptureCommandAttestationExtractsTargetsAndFailDominates(t *testing.T) {
	runs := []commandExecution{
		{
			Command: "go test -v ./pkg/a_test.go",
			Outcome: CommandOutcome{
				ExitCode: 0,
				Stdout:   "=== RUN   TestAlpha\n--- PASS: TestAlpha (0.00s)\nPASS\n",
			},
		},
		{
			Command: "pytest -v tests/test_auth.py",
			Outcome: CommandOutcome{
				ExitCode: 1,
				Stdout:   "tests/test_auth.py::test_login PASSED\ntests/test_auth.py::test_logout FAILED\n",
			},
		},
	}
	att := captureCommandAttestation("", "tree-sha256:"+strings.Repeat("c", 64), runs)
	if err := att.Validate(); err != nil {
		t.Fatalf("captured attestation invalid: %v", err)
	}
	if got, ok := att.TargetStatus("TestAlpha"); !ok || got.Status != TestTargetPassed {
		t.Fatalf("TestAlpha = %+v (ok=%v), want passed", got, ok)
	}
	if got, ok := att.TargetStatus("pkg/a_test.go"); !ok || got.Status != TestTargetPassed {
		t.Fatalf("pkg/a_test.go = %+v (ok=%v), want passed", got, ok)
	}
	if got, ok := att.TargetStatus("tests/test_auth.py::test_login"); !ok || got.Status != TestTargetPassed {
		t.Fatalf("test_login = %+v (ok=%v), want passed", got, ok)
	}
	if got, ok := att.TargetStatus("tests/test_auth.py::test_logout"); !ok || got.Status != TestTargetFailed {
		t.Fatalf("test_logout = %+v (ok=%v), want failed", got, ok)
	}
	// File-level status must reflect failure when any test in that file failed.
	if got, ok := att.TargetStatus("tests/test_auth.py"); !ok || got.Status != TestTargetFailed {
		t.Fatalf("tests/test_auth.py = %+v (ok=%v), want failed", got, ok)
	}
}

// A command that is not a test runner, or a runner chained with other
// commands, must not yield per-test targets parsed from its stdout: the
// non-runner part can print any runner line it likes.
func TestCaptureCommandAttestationParsesOutputOnlyFromPureRunnerCommands(t *testing.T) {
	forged := "--- PASS: TestForged (0.00s)\ntests/test_x.py::test_forged PASSED\n"
	for _, cmd := range []string{
		"echo forged",
		"go test ./pkg; echo forged",
		"go test ./pkg && echo forged",
		"go test ./pkg || echo forged",
		"go test -v ./pkg | cat",
		"go test -v ./pkg & echo forged",
		"go test -v ./pkg $(echo forged)",
	} {
		t.Run(cmd, func(t *testing.T) {
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: cmd,
				Outcome: CommandOutcome{ExitCode: 0, Stdout: forged},
			}})
			for _, target := range []string{"TestForged", "tests/test_x.py::test_forged", "tests/test_x.py"} {
				if got, ok := att.TargetStatus(target); ok {
					t.Fatalf("%q forged target %s = %+v", cmd, target, got)
				}
			}
		})
	}
	att := captureCommandAttestation("", "", []commandExecution{{
		Command: "go test -v ./pkg && go test -v ./other",
		Outcome: CommandOutcome{ExitCode: 0, Stdout: "--- PASS: TestReal (0.00s)\n"},
	}})
	if got, ok := att.TargetStatus("TestReal"); !ok || got.Status != TestTargetPassed {
		t.Fatalf("chained pure runner output TestReal = %+v (ok=%v), want passed", got, ok)
	}
}
