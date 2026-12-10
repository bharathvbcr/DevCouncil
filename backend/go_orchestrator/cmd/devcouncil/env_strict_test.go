package main

import (
	"strings"
	"testing"
)

func TestOpenGateRejectsStaleRetiredAndUnknownEnvVars(t *testing.T) {
	t.Run("stale DEVHARNESS_ variable", func(t *testing.T) {
		t.Setenv("DEVHARNESS_HARNESS_POSTURE", "strict")
		_, err := openGate(t.TempDir())
		if err == nil {
			t.Fatal("openGate accepted DEVHARNESS_HARNESS_POSTURE, want error")
		}
		if !strings.Contains(err.Error(), "DEVHARNESS_HARNESS_POSTURE") ||
			!strings.Contains(err.Error(), "MANVI_HARNESS_POSTURE") {
			t.Errorf("error %q should name stale var and replacement", err.Error())
		}
	})

	t.Run("retired MANVI_ variable", func(t *testing.T) {
		t.Setenv("MANVI_VERIFY_RIGOR_ENABLED", "true")
		_, err := openGate(t.TempDir())
		if err == nil {
			t.Fatal("openGate accepted retired MANVI_VERIFY_RIGOR_ENABLED, want error")
		}
		if !strings.Contains(err.Error(), "MANVI_VERIFY_RIGOR_ENABLED") {
			t.Errorf("error %q should name retired var", err.Error())
		}
	})

	t.Run("unknown MANVI_TYPO variable", func(t *testing.T) {
		t.Setenv("MANVI_TYPO", "1")
		_, err := openGate(t.TempDir())
		if err == nil {
			t.Fatal("openGate accepted unknown MANVI_TYPO, want error")
		}
		if !strings.Contains(err.Error(), "MANVI_TYPO") {
			t.Errorf("error %q should name unknown var", err.Error())
		}
	})
}
