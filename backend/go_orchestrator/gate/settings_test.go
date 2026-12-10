package gate

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestSettingsDefaultsAndEffectivePosture(t *testing.T) {
	s := NewSettings()
	posture, err := s.Posture()
	if err != nil || posture != PostureDev {
		t.Fatalf("Posture() = %q, %v; want %q", posture, err, PostureDev)
	}
	mode, origin, err := s.FileMode()
	if err != nil || mode != ModeAdvisory || origin != "harness.posture=dev/default" {
		t.Fatalf("FileMode() = %q, %q, %v; want advisory, harness.posture=dev/default", mode, origin, err)
	}
	hard, _, err := s.HardRules()
	if err != nil || !hard {
		t.Fatalf("HardRules() = %v, %v; want true", hard, err)
	}
	if ttl, err := s.GrantsAgentMaxTTL(); err != nil || ttl != 15*time.Minute {
		t.Fatalf("GrantsAgentMaxTTL() = %v, %v; want 15m", ttl, err)
	}
	if ttl, err := s.GrantsHumanMaxTTL(); err != nil || ttl != 8*time.Hour {
		t.Fatalf("GrantsHumanMaxTTL() = %v, %v; want 8h", ttl, err)
	}
}

func TestSettingsSafetyLadderRepositoryScope(t *testing.T) {
	writeCfg := func(doc string) string {
		t.Helper()
		p := filepath.Join(t.TempDir(), "config.yaml")
		if err := os.WriteFile(p, []byte(doc), 0o644); err != nil {
			t.Fatal(err)
		}
		return p
	}

	// Tightening is allowed.
	s, err := LoadSettings(writeCfg("harness:\n  posture: strict\ngrants:\n  agent:\n    enabled: false\n    max_ttl: 5m\n"))
	if err != nil {
		t.Fatalf("tightening config rejected: %v", err)
	}
	if p, _ := s.Posture(); p != PostureStrict {
		t.Fatalf("posture = %q, want strict", p)
	}
	if ae, _ := s.GrantsAgentEnabled(); ae {
		t.Fatal("grants.agent.enabled should be false")
	}
	if ttl, _ := s.GrantsAgentMaxTTL(); ttl != 5*time.Minute {
		t.Fatalf("grants.agent.max_ttl = %v, want 5m", ttl)
	}

	// Loosening is refused.
	looseningCases := []struct {
		name string
		doc  string
		want string
	}{
		{"posture yolo", "harness.posture: yolo\n", KeyHarnessPosture},
		{"file mode advisory", "policy.file.mode: advisory\n", KeyPolicyFileMode},
		{"hard rules off", "policy.hard_rules.enabled: false\n", KeyPolicyHardRules},
		{"agent ttl longer", "grants.agent.max_ttl: 30m\n", KeyGrantsAgentMaxTTL},
		{"agent commands on", "grants.agent.allow_commands: true\n", KeyGrantsAgentCommands},
		{"require reason off", "grants.require_reason: false\n", KeyGrantsRequireReason},
	}
	for _, tc := range looseningCases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := LoadSettings(writeCfg(tc.doc))
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("LoadSettings(%q) = %v, want error naming %q", tc.doc, err, tc.want)
			}
		})
	}
}

func TestSettingsDuplicateKeysAndForeignKeys(t *testing.T) {
	writeCfg := func(doc string) string {
		t.Helper()
		p := filepath.Join(t.TempDir(), "config.yaml")
		if err := os.WriteFile(p, []byte(doc), 0o644); err != nil {
			t.Fatal(err)
		}
		return p
	}

	// Duplicate keys refused.
	if _, err := LoadSettings(writeCfg("harness.posture: strict\nharness.posture: strict\n")); err == nil {
		t.Fatal("expected duplicate key error")
	}

	// Unknown policy.*/grants.* and malformed harness.posture.* keys refused.
	if _, err := LoadSettings(writeCfg("policy.typo.mode: enforce\n")); err == nil {
		t.Fatal("expected unknown policy.* key error")
	}
	if _, err := LoadSettings(writeCfg("grants.typo: true\n")); err == nil {
		t.Fatal("expected unknown grants.* key error")
	}
	if _, err := LoadSettings(writeCfg("harness:\n  posture:\n    typo: strict\n")); err == nil {
		t.Fatal("expected malformed harness.posture.* key error")
	}

	// Foreign keys (including Manvi-owned harness.* keys) are ignored.
	doc := "harness.init.enabled: false\nharness.posture: strict\nllm.local.model: qwen\ngates.mode: enforce\n"
	s, err := LoadSettings(writeCfg(doc))
	if err != nil {
		t.Fatalf("foreign keys should be ignored, got: %v", err)
	}
	if p, _ := s.Posture(); p != PostureStrict {
		t.Fatalf("posture = %q, want strict", p)
	}
}

func TestNewRejectsTypedNilPolicySettings(t *testing.T) {
	var nilSettings *Settings
	if _, err := New(nilSettings, t.TempDir(), nil); err == nil {
		t.Fatal("expected error for typed-nil PolicySettings")
	}
}

func TestSettingsEnvOverrideAndWeakened(t *testing.T) {
	t.Setenv(EnvKey(KeyHarnessPosture), PostureYolo)
	s, err := LoadSettings("")
	if err != nil {
		t.Fatalf("LoadSettings: %v", err)
	}
	hard, origin, err := s.HardRules()
	if err != nil || hard || origin != "harness.posture=yolo/env" {
		t.Fatalf("HardRules() = %v, %q, %v; want false, harness.posture=yolo/env", hard, origin, err)
	}
	mode, mOrigin, err := s.CommandMode()
	if err != nil || mode != ModeOff || mOrigin != "harness.posture=yolo/env" {
		t.Fatalf("CommandMode() = %q, %q, %v; want off, harness.posture=yolo/env", mode, mOrigin, err)
	}
	weak := s.Weakened()
	if len(weak) != 1 || weak[0].Key != KeyHarnessPosture || weak[0].Value != PostureYolo || weak[0].Origin != OriginEnv {
		t.Fatalf("Weakened() = %+v, want single harness.posture=yolo (env)", weak)
	}
}
