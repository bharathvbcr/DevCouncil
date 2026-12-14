package flags

import (
	"strings"
	"testing"
)

func harnessRegistryWithEnv(t *testing.T, opts []Option, setup func(*Registry), environ ...string) (*Registry, error) {
	t.Helper()
	r := New(opts...)
	if err := DefineHarnessFlags(r); err != nil {
		t.Fatal(err)
	}
	if setup != nil {
		setup(r)
	}
	r.envList = func() []string { return environ }
	r.envLookup = func(key string) (string, bool) {
		for _, kv := range environ {
			if k, v, ok := strings.Cut(kv, "="); ok && k == key {
				return v, true
			}
		}
		return "", false
	}
	return r, r.LoadEnv()
}

func TestNewHarnessRegistryRejectsUnknownAndAcceptsKnownEnvVars(t *testing.T) {
	t.Run("unknown DEVCOUNCIL_ typo variable", func(t *testing.T) {
		t.Setenv("DEVCOUNCIL_TYPO", "1")
		_, err := NewHarnessRegistry("")
		if err == nil {
			t.Fatal("expected error for unknown DEVCOUNCIL_TYPO, got nil")
		}
		if !strings.Contains(err.Error(), "DEVCOUNCIL_TYPO") {
			t.Errorf("error %q should name DEVCOUNCIL_TYPO", err.Error())
		}
	})

	t.Run("valid defined flag and known runtime DEVCOUNCIL_ vars succeed", func(t *testing.T) {
		t.Setenv("DEVCOUNCIL_HARNESS_POSTURE", "strict")
		t.Setenv("DEVCOUNCIL_PROJECT_ROOT", "/tmp/repo")
		t.Setenv("DEVCOUNCIL_LOG_DIR", "/tmp/logs")
		t.Setenv("DEVCOUNCIL_VERIFY_BINARY", "/usr/local/bin/dcverify")
		reg, err := NewHarnessRegistry("")
		if err != nil {
			t.Fatalf("unexpected error for valid DEVCOUNCIL_* vars: %v", err)
		}
		posture, origin, err := reg.String(HarnessPosture)
		if err != nil || posture != "strict" || origin != OriginEnv {
			t.Fatalf("posture = (%q, %q, %v), want (strict, env, nil)", posture, origin, err)
		}
	})

	t.Run("stale legacy prefix variable on custom registry", func(t *testing.T) {
		t.Setenv("OLDAPP_HARNESS_POSTURE", "strict")
		_, err := NewHarnessRegistry("", WithEnvPrefix("APP_"), WithLegacyEnvPrefix("OLDAPP_"))
		if err == nil {
			t.Fatal("expected error for OLDAPP_HARNESS_POSTURE, got nil")
		}
		if !strings.Contains(err.Error(), "OLDAPP_HARNESS_POSTURE") ||
			!strings.Contains(err.Error(), "APP_HARNESS_POSTURE") {
			t.Errorf("error %q should name old var and APP_* replacement", err.Error())
		}
	})
}

func TestDevCouncilRuntimeVariablesAreAccepted(t *testing.T) {
	known := []string{
		"DEVCOUNCIL_ALLOW_NO_DCVERIFY",
		"DEVCOUNCIL_FILE_LOG",
		"DEVCOUNCIL_LAPPI_ASK",
		"DEVCOUNCIL_LAPPI_COLLECT",
		"DEVCOUNCIL_LOG_DIR",
		"DEVCOUNCIL_LOG_LEVEL",
		"DEVCOUNCIL_PROJECT_ROOT",
		"DEVCOUNCIL_MCP_BINARY",
		"DEVCOUNCIL_TEST_ALLOW_SKIP",
		"DEVCOUNCIL_TEST_MCP_FAKE",
		"DEVCOUNCIL_HELPER_REPO",
		"DEVCOUNCIL_QUICK_HELPER",
	}
	environ := []string{"HOME=/home/x"}
	for _, name := range known {
		if _, err := harnessRegistryWithEnv(t, nil, nil, name+"=1"); err != nil {
			t.Errorf("%s is refused: %v", name, err)
		}
		environ = append(environ, name+"=1")
	}
	if _, err := harnessRegistryWithEnv(t, nil, nil, environ...); err != nil {
		t.Errorf("DevCouncil runtime variables together are refused: %v", err)
	}
}

func TestUnknownVariablesAreRefused(t *testing.T) {
	unknown := []string{
		"DEVCOUNCIL_TYPO",
		"DEVCOUNCIL_HARNESS_POSTUR",
		"DEVCOUNCIL_POLICY_FILEMODE",
		"DEVCOUNCIL_PROJECT_ROOTS",
		// Families need a member: the bare affix names nothing.
		"DEVCOUNCIL_BINARY",
		"DEVCOUNCIL__BINARY",
		"DEVCOUNCIL_HELPER",
		"DEVCOUNCIL__HELPER",
		"DEVCOUNCIL_HELPER_",
		"DEVCOUNCIL_TEST_",
		"DEVCOUNCIL_TEST",
	}
	for _, name := range unknown {
		_, err := harnessRegistryWithEnv(t, nil, nil, "HOME=/home/x", name+"=1")
		if err == nil {
			t.Errorf("%s is accepted; an unknown %s variable must be refused", name, DefaultEnvPrefix)
			continue
		}
		if !strings.Contains(err.Error(), "unknown") || !strings.Contains(err.Error(), name) {
			t.Errorf("%s: error %q should call it unknown and name it", name, err)
		}
	}

	// Known names beside it do not excuse an unknown one, and every unknown
	// name is reported, once, in order.
	_, err := harnessRegistryWithEnv(t, nil, nil,
		"DEVCOUNCIL_FILE_LOG=1", "DEVCOUNCIL_ZED=1", "DEVCOUNCIL_MAP_BINARY=/bin/devmap", "DEVCOUNCIL_ALPHA=1", "DEVCOUNCIL_ZED=2")
	if err == nil || !strings.Contains(err.Error(), "DEVCOUNCIL_ALPHA, DEVCOUNCIL_ZED") || strings.Contains(err.Error(), "DEVCOUNCIL_FILE_LOG") {
		t.Fatalf("err = %v, want it to name DEVCOUNCIL_ALPHA, DEVCOUNCIL_ZED and nothing else", err)
	}
	if strings.Count(err.Error(), "DEVCOUNCIL_ZED") != 1 {
		t.Errorf("err = %v, want DEVCOUNCIL_ZED named once", err)
	}
}

func TestLegacyAndRetiredVariablesAreRefusedOnCustomRegistry(t *testing.T) {
	opts := []Option{WithEnvPrefix("CUSTOM_"), WithLegacyEnvPrefix("OLD_")}
	setup := func(r *Registry) {
		r.RegisterRetirements(Retirement{
			Key: "verify.rigor.enabled",
			Why: "replaced by policy",
		})
		if err := r.DeclareRuntimeEnv("CUSTOM_STATE_DIR", "CUSTOM_FILE_LOG"); err != nil {
			t.Fatal(err)
		}
	}

	for _, legacy := range []string{
		"OLD_HARNESS_POSTURE", "OLD_STATE_DIR", "OLD_MAP_BINARY", "OLD_FILE_LOG",
	} {
		_, err := harnessRegistryWithEnv(t, opts, setup, "CUSTOM_STATE_DIR=/s", "CUSTOM_FILE_LOG=1", legacy+"=1")
		want := "CUSTOM_" + strings.TrimPrefix(legacy, "OLD_")
		if err == nil || !strings.Contains(err.Error(), legacy) || !strings.Contains(err.Error(), want) {
			t.Errorf("%s: err = %v, want a refusal naming it and %s", legacy, err, want)
		}
	}

	retiredEnv := EnvKeyFor("CUSTOM_", "verify.rigor.enabled")
	_, err := harnessRegistryWithEnv(t, opts, setup, "CUSTOM_STATE_DIR=/s", retiredEnv+"=true")
	if err == nil || !strings.Contains(err.Error(), "retired") || !strings.Contains(err.Error(), retiredEnv) {
		t.Errorf("%s: err = %v, want a refusal calling it retired", retiredEnv, err)
	}

	r := New(opts...)
	setup(r)
	if r.IsRuntimeEnv(retiredEnv) {
		t.Errorf("%s is a retired setting and is listed as a runtime variable", retiredEnv)
	}
	if err := r.DeclareRuntimeEnv(retiredEnv); err == nil {
		t.Errorf("DeclareRuntimeEnv accepted the retired %s", retiredEnv)
	}
	if r.IsRuntimeEnv(retiredEnv) {
		t.Errorf("a refused DeclareRuntimeEnv still registered %s", retiredEnv)
	}
}

func TestRuntimeVariablesAndCatalogueFlagsAreDisjoint(t *testing.T) {
	r := New()
	if err := DefineHarnessFlags(r); err != nil {
		t.Fatal(err)
	}
	keys := r.Keys()
	if len(keys) == 0 {
		t.Fatal("the catalogue defines no flags; this test would pass on nothing")
	}
	for _, key := range keys {
		if env := r.EnvKey(key); r.IsRuntimeEnv(env) {
			t.Errorf("%s is the variable of the catalogue flag %s and is also accepted as a runtime variable", env, key)
		}
	}
	for name := range devCouncilRuntimeEnv {
		if !validRuntimeEnvNameFor(DefaultEnvPrefix, name) {
			t.Errorf("devCouncilRuntimeEnv holds %q, which is not a %s variable name", name, DefaultEnvPrefix)
		}
	}
}

func TestDeferredNamespacesAndLateDefinedFlags(t *testing.T) {
	opts := []Option{WithEnvPrefix("CUSTOM_")}
	setup := func(r *Registry) {
		r.RegisterDeferredNamespaces("llm.tier.")
		if err := r.DeclareRuntimeEnv("CUSTOM_HARNESS_SPEC"); err != nil {
			t.Fatal(err)
		}
	}
	lateDefs := []Def{
		{Key: "harness.spec", Kind: KindString, Default: "", Mutable: HumanOnly},
		{Key: "llm.tier.main", Kind: KindString, Default: "", Mutable: HumanOnly},
		{Key: "llm.tier.main.effort", Kind: KindString, Default: "", Mutable: HumanOnly},
	}

	t.Run("a late flag set in the environment is read on the second load", func(t *testing.T) {
		reg, err := harnessRegistryWithEnv(t, opts, setup,
			"CUSTOM_HARNESS_SPEC=review", "CUSTOM_LLM_TIER_MAIN=claude-test", "CUSTOM_LLM_TIER_MAIN_EFFORT=high")
		if err != nil {
			t.Fatalf("the first load refuses variables of flags not defined yet: %v", err)
		}
		if err := reg.Define(lateDefs...); err != nil {
			t.Fatal(err)
		}
		if err := reg.LoadEnv(); err != nil {
			t.Fatalf("the second load: %v", err)
		}
		for key, want := range map[string]string{
			"harness.spec": "review", "llm.tier.main": "claude-test", "llm.tier.main.effort": "high",
		} {
			v, err := reg.Lookup(key)
			if err != nil || v.Raw != want || v.Origin != OriginEnv {
				t.Errorf("%s = (%q, %s, %v), want (%q, env, nil)", key, v.Raw, v.Origin, err, want)
			}
		}
	})

	t.Run("a misspelt tier is refused once the tier flags exist", func(t *testing.T) {
		reg, err := harnessRegistryWithEnv(t, opts, setup, "CUSTOM_LLM_TIER_MIAN=claude-test")
		if err != nil {
			t.Fatalf("the first load cannot know the tier names and must not refuse one: %v", err)
		}
		if err := reg.Define(lateDefs...); err != nil {
			t.Fatal(err)
		}
		err = reg.LoadEnv()
		if err == nil || !strings.Contains(err.Error(), "CUSTOM_LLM_TIER_MIAN") {
			t.Fatalf("err = %v, want the second load to refuse CUSTOM_LLM_TIER_MIAN", err)
		}
	})

	t.Run("the namespace prefix alone names nothing", func(t *testing.T) {
		if _, err := harnessRegistryWithEnv(t, opts, setup, "CUSTOM_LLM_TIER_=x"); err == nil {
			t.Fatal("CUSTOM_LLM_TIER_ is accepted")
		}
	})
}

func TestDeclareRuntimeEnv(t *testing.T) {
	// The package-level registration is process-wide; restore it after the test.
	declaredRuntimeEnv.mu.Lock()
	saved := declaredRuntimeEnv.names
	declaredRuntimeEnv.names = map[string]struct{}{}
	declaredRuntimeEnv.mu.Unlock()
	t.Cleanup(func() {
		declaredRuntimeEnv.mu.Lock()
		declaredRuntimeEnv.names = saved
		declaredRuntimeEnv.mu.Unlock()
	})

	const declared, neighbour = "DEVCOUNCIL_ACME_WIDGET_LIMIT", "DEVCOUNCIL_ACME_WIDGET_LIMITS"
	if _, err := harnessRegistryWithEnv(t, nil, nil, declared+"=3"); err == nil {
		t.Fatalf("%s is accepted before anyone declared it", declared)
	}
	if err := DeclareRuntimeEnv(declared, declared); err != nil {
		t.Fatalf("DeclareRuntimeEnv: %v", err)
	}
	if !IsRuntimeEnv(declared) {
		t.Fatalf("IsRuntimeEnv(%s) = false after declaring it", declared)
	}
	if _, err := harnessRegistryWithEnv(t, nil, nil, declared+"=3"); err != nil {
		t.Fatalf("a declared variable is refused: %v", err)
	}
	if _, err := harnessRegistryWithEnv(t, nil, nil, neighbour+"=3"); err == nil || !strings.Contains(err.Error(), neighbour) {
		t.Fatalf("err = %v, want %s still refused: a declaration is a name, not a prefix", err, neighbour)
	}

	for _, bad := range []string{
		"", "DEVCOUNCIL_", "devcouncil_acme", "DEVCOUNCIL_acme",
		"DEVCOUNCIL_ACME-WIDGET", "DEVCOUNCIL_ACME WIDGET", "DEVCOUNCIL_ACME=1",
		"ACME_WIDGET",
	} {
		// Beside a good name, to show the call is all or nothing.
		if err := DeclareRuntimeEnv("DEVCOUNCIL_ACME_OTHER", bad); err == nil {
			t.Errorf("DeclareRuntimeEnv accepted %q", bad)
		}
	}
	if IsRuntimeEnv("DEVCOUNCIL_ACME_OTHER") {
		t.Error("a refused call registered the good name beside the bad one")
	}
}
