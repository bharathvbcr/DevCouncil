package flags

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// TestRegisteredRetirementsAreReportedFromEnv verifies that callers can
// register retired settings on a Registry and detect them in environ using the
// registry's configured env prefix.
func TestRegisteredRetirementsAreReportedFromEnv(t *testing.T) {
	reg := New(WithEnvPrefix("APP_"))
	reg.RegisterRetirements(
		Retirement{Key: "old.alpha.enabled", Why: "replaced by new.alpha"},
		Retirement{Key: "old.beta.enabled", Why: "removed in v2"},
	)

	got := reg.RetiredEnv([]string{
		"APP_OLD_BETA_ENABLED=false",
		"APP_OLD_ALPHA_ENABLED=true",
		"APP_LIVE_SETTING=1",
		"HOME=/home/x",
	})
	if len(got) != 2 {
		t.Fatalf("reported %d retired variables, want 2: %+v", len(got), got)
	}
	for _, r := range got {
		if r.Why == "" {
			t.Errorf("%s is reported with no explanation", r.Env)
		}
	}
	if got[0].Env != "APP_OLD_ALPHA_ENABLED" || got[1].Env != "APP_OLD_BETA_ENABLED" {
		t.Errorf("unexpected variables reported: %+v", got)
	}
	if len(reg.RetiredEnv([]string{"APP_LIVE_SETTING=x", "HOME=/home/x"})) != 0 {
		t.Error("a live setting was reported as retired")
	}
}

// TestRefuseRetiredConfigRefusesRegisteredRetiredKeys verifies that a config
// file setting a registered retired key is refused with its explanation before
// LoadConfigFile runs.
func TestRefuseRetiredConfigRefusesRegisteredRetiredKeys(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.yaml")
	if err := os.WriteFile(path, []byte("old.alpha.enabled: false\nharness.posture: strict\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	reg := New(WithEnvPrefix("APP_"))
	if err := DefineHarnessFlags(reg); err != nil {
		t.Fatal(err)
	}
	reg.RegisterRetirements(Retirement{Key: "old.alpha.enabled", Why: "replaced by new.alpha"})

	err := reg.RefuseRetiredConfig(path)
	if err == nil {
		t.Fatal("a config file setting a registered retired key was accepted")
	}
	for _, want := range []string{"old.alpha.enabled", "no longer has", "replaced by new.alpha"} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("the refusal does not mention %q: %v", want, err)
		}
	}
}

// TestTheDevCouncilVerificationSpellingsArePassedOverNotRefused verifies that
// DevCouncil core config keys (verification.*) and Manvi-only namespaces
// (llm.*) are passed over rather than refused by DevCouncil's registry.
func TestTheDevCouncilVerificationSpellingsArePassedOverNotRefused(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.yaml")
	if err := os.WriteFile(path, []byte(
		"verification.rigor.enabled: true\n"+
			"verification.diff_coverage.enforce: true\n"+
			"verification.rigor.stub_detection: hard\n"+
			"llm.local.model: qwen3.8:27b-mlx\n"+
			"harness.posture: strict\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	r, err := NewHarnessRegistry(path)
	if err != nil {
		t.Fatalf("the shared DevCouncil spellings were refused rather than passed over: %v", err)
	}
	for _, key := range []string{"verify.rigor.enabled", "verify.diff_coverage.enforce"} {
		if _, ok := r.Def(key); ok {
			t.Errorf("%s came back as a defined flag", key)
		}
	}
	if posture, _, err := r.String(HarnessPosture); err != nil || posture != PostureStrict {
		t.Errorf("a live setting in the same file stopped loading: %q (%v)", posture, err)
	}
}

// TestTheRealSharedConfigStillLoads checks that DevCouncil's shipped
// .devcouncil/config.yaml loads cleanly.
func TestTheRealSharedConfigStillLoads(t *testing.T) {
	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	var path string
	for dir := wd; ; {
		candidate := filepath.Join(dir, ".devcouncil", "config.yaml")
		if _, err := os.Stat(candidate); err == nil {
			path = candidate
			break
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			t.Skip("not running from a DevCouncil checkout")
		}
		dir = parent
	}

	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"diff_coverage:", "enforce:", "rigor:"} {
		if !strings.Contains(string(raw), want) {
			t.Fatalf("%s no longer contains %q; this test is no longer exercising the shared config", path, want)
		}
	}

	if _, err := NewHarnessRegistry(path); err != nil {
		t.Fatalf("the shipped config was refused: %v", err)
	}
}
