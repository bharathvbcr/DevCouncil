package flags

import (
	"strings"
	"testing"
)

func TestNewHarnessRegistryRejectsStaleRetiredAndUnknownEnvVars(t *testing.T) {
	t.Run("stale DEVHARNESS_ variable", func(t *testing.T) {
		t.Setenv("DEVHARNESS_HARNESS_POSTURE", "strict")
		_, err := NewHarnessRegistry("")
		if err == nil {
			t.Fatal("expected error for DEVHARNESS_HARNESS_POSTURE, got nil")
		}
		if !strings.Contains(err.Error(), "DEVHARNESS_HARNESS_POSTURE") ||
			!strings.Contains(err.Error(), "MANVI_HARNESS_POSTURE") {
			t.Errorf("error %q should name old var and MANVI_* replacement", err.Error())
		}
	})

	t.Run("retired MANVI_ variable", func(t *testing.T) {
		t.Setenv("MANVI_VERIFY_DIFF_COVERAGE_ENFORCE", "true")
		_, err := NewHarnessRegistry("")
		if err == nil {
			t.Fatal("expected error for retired MANVI_VERIFY_DIFF_COVERAGE_ENFORCE, got nil")
		}
		if !strings.Contains(err.Error(), "MANVI_VERIFY_DIFF_COVERAGE_ENFORCE") {
			t.Errorf("error %q should name retired var", err.Error())
		}
	})

	t.Run("unknown MANVI_ typo variable", func(t *testing.T) {
		t.Setenv("MANVI_TYPO", "1")
		_, err := NewHarnessRegistry("")
		if err == nil {
			t.Fatal("expected error for unknown MANVI_TYPO, got nil")
		}
		if !strings.Contains(err.Error(), "MANVI_TYPO") {
			t.Errorf("error %q should name MANVI_TYPO", err.Error())
		}
	})

	t.Run("valid defined flag and known runtime MANVI_ vars succeed", func(t *testing.T) {
		t.Setenv("MANVI_HARNESS_POSTURE", "strict")
		t.Setenv("MANVI_VERIFY_BINARY", "/usr/local/bin/dcverify")
		t.Setenv("MANVI_MAP_BINARY", "/usr/local/bin/devmap")
		t.Setenv("MANVI_STATE_DIR", "/tmp/manvi-state")
		reg, err := NewHarnessRegistry("")
		if err != nil {
			t.Fatalf("unexpected error for valid MANVI_* vars: %v", err)
		}
		posture, origin, err := reg.String(HarnessPosture)
		if err != nil || posture != "strict" || origin != OriginEnv {
			t.Fatalf("posture = (%q, %q, %v), want (strict, env, nil)", posture, origin, err)
		}
	})
}
