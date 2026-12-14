package main

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
)

func TestOpenGateRejectsUnknownEnvVars(t *testing.T) {
	t.Run("unknown DEVCOUNCIL_TYPO variable", func(t *testing.T) {
		t.Setenv("DEVCOUNCIL_TYPO", "1")
		_, err := openGate(t.TempDir())
		if err == nil {
			t.Fatal("openGate accepted unknown DEVCOUNCIL_TYPO, want error")
		}
		if !strings.Contains(err.Error(), "DEVCOUNCIL_TYPO") {
			t.Errorf("error %q should name unknown var", err.Error())
		}
	})

	t.Run("valid defined DEVCOUNCIL_ flag succeeds", func(t *testing.T) {
		t.Setenv(flags.EnvKeyFor(flags.DefaultEnvPrefix, flags.HarnessPosture), flags.PostureStrict)
		if _, err := openGate(t.TempDir()); err != nil {
			t.Fatalf("openGate refused valid DEVCOUNCIL_HARNESS_POSTURE: %v", err)
		}
	})
}

// The gate is opened from hooks, in whatever environment the host exported:
// DevCouncil's own runtime variables, as well as foreign consumer variables
// (Manvi, GitPulse, CI). Those are not typos and must not stop the gate from
// opening.
func TestOpenGateAcceptsConsumerRuntimeEnvVars(t *testing.T) {
	for name, value := range map[string]string{
		"DEVCOUNCIL_FILE_LOG":       "0",
		"DEVCOUNCIL_LOG_DIR":        "/nonexistent/logs",
		"DEVCOUNCIL_PROJECT_ROOT":   "/nonexistent/project",
		"DEVCOUNCIL_VERIFY_BINARY":  "/nonexistent/dcverify",
		"MANVI_FILE_LOG":            "0",
		"MANVI_KEYCHAIN":            "off",
		"MANVI_REQUIRE_MODULE_PINS": "1",
		"MANVI_USER_CONFIG":         "/nonexistent/manvi/config.yaml",
		"MANVI_PROJECT_ROOT":        "/nonexistent/project",
		"MANVI_LLM_TIER_MAIN":       "claude-test",
		"MANVI_HARNESS_SPEC":        "review",
		"MANVI_CLAUDE_BINARY":       "/nonexistent/claude",
		"MANVI_REV":                 "0000000000000000000000000000000000000000",
	} {
		t.Setenv(name, value)
	}
	if _, err := openGate(t.TempDir()); err != nil {
		t.Fatalf("openGate refused an environment a consumer sets: %v", err)
	}
}
