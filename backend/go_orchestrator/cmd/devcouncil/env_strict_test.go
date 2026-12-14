package main

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/gate"
)

func TestOpenGateRejectsInvalidGateEnvVars(t *testing.T) {
	t.Run("invalid DEVCOUNCIL_HARNESS_POSTURE", func(t *testing.T) {
		t.Setenv(gate.EnvKey(gate.KeyHarnessPosture), "bogus")
		_, err := openGate(t.TempDir())
		if err == nil {
			t.Fatal("openGate accepted invalid DEVCOUNCIL_HARNESS_POSTURE, want error")
		}
		if !strings.Contains(err.Error(), gate.EnvKey(gate.KeyHarnessPosture)) {
			t.Errorf("error %q should name %s", err.Error(), gate.EnvKey(gate.KeyHarnessPosture))
		}
	})

	t.Run("invalid DEVCOUNCIL_POLICY_FILE_MODE", func(t *testing.T) {
		t.Setenv(gate.EnvKey(gate.KeyPolicyFileMode), "bogus")
		_, err := openGate(t.TempDir())
		if err == nil {
			t.Fatal("openGate accepted invalid DEVCOUNCIL_POLICY_FILE_MODE, want error")
		}
		if !strings.Contains(err.Error(), gate.EnvKey(gate.KeyPolicyFileMode)) {
			t.Errorf("error %q should name %s", err.Error(), gate.EnvKey(gate.KeyPolicyFileMode))
		}
	})

	t.Run("invalid DEVCOUNCIL_GRANTS_AGENT_MAX_TTL", func(t *testing.T) {
		t.Setenv(gate.EnvKey(gate.KeyGrantsAgentMaxTTL), "not-a-duration")
		_, err := openGate(t.TempDir())
		if err == nil {
			t.Fatal("openGate accepted invalid DEVCOUNCIL_GRANTS_AGENT_MAX_TTL, want error")
		}
		if !strings.Contains(err.Error(), gate.EnvKey(gate.KeyGrantsAgentMaxTTL)) {
			t.Errorf("error %q should name %s", err.Error(), gate.EnvKey(gate.KeyGrantsAgentMaxTTL))
		}
	})
}

// The gate is opened from hooks, in whatever environment the host exported:
// Manvi's own runtime variables, its CI's, GitPulse's. Those are not typos and
// must not stop the gate from opening.
func TestOpenGateAcceptsConsumerRuntimeEnvVars(t *testing.T) {
	for name, value := range map[string]string{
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
