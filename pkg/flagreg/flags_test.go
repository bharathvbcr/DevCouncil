package flagreg

import (
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

func sampleDefs() []Def {
	modes := []string{"strict", "warn", "off"}
	return []Def{
		{
			Key:         "gate.mode",
			Kind:        KindEnum,
			Values:      modes,
			Ladder:      modes,
			Default:     "warn",
			Safest:      "strict",
			Mutable:     HumanOnly,
			Safety:      true,
			Description: "Enforcement mode.",
		},
		{
			Key:         "gate.hard_rules",
			Kind:        KindBool,
			Default:     "true",
			Mutable:     Startup,
			Safety:      true,
			Description: "Hard rules toggle.",
		},
		{
			Key:         "gate.self_grant",
			Kind:        KindBool,
			Default:     "true",
			Ladder:      []string{"false", "true"},
			Mutable:     HumanOnly,
			Safety:      true,
			Description: "Allow self-grants.",
		},
		{
			Key:         "gate.max_ttl",
			Kind:        KindDuration,
			Default:     "15m",
			MinDuration: time.Second,
			Mutable:     HumanOnly,
			Safety:      true,
			Description: "Maximum grant lifetime.",
		},
		{
			Key:         "worker.concurrency",
			Kind:        KindInt,
			Default:     "4",
			Min:         1,
			Max:         32,
			Mutable:     HumanOnly,
			Description: "Worker concurrency.",
		},
		{
			Key:         "ui.theme",
			Kind:        KindString,
			Default:     "auto",
			Mutable:     AgentSettable,
			Description: "UI theme.",
		},
		{
			Key:         "max_steps",
			Kind:        KindInt,
			Default:     "100",
			Mutable:     HumanOnly,
			Description: "Top-level step ceiling.",
		},
	}
}

func newTestRegistry(t *testing.T, opts ...Option) *Registry {
	t.Helper()
	r := New(opts...)
	if err := r.Define(sampleDefs()...); err != nil {
		t.Fatal(err)
	}
	return r
}

func TestEnvPrefixAndKeyMapping(t *testing.T) {
	if got := EnvKeyWithPrefix("APP_", "gate.file.mode"); got != "APP_GATE_FILE_MODE" {
		t.Fatalf("EnvKeyWithPrefix = %q, want APP_GATE_FILE_MODE", got)
	}
	if got := EnvKeyWithPrefix("SVC_", "my-flag.sub-key"); got != "SVC_MY_FLAG_SUB_KEY" {
		t.Fatalf("EnvKeyWithPrefix = %q, want SVC_MY_FLAG_SUB_KEY", got)
	}
	if got := EnvKeyWithPrefix("", "max_steps"); got != "MAX_STEPS" {
		t.Fatalf("EnvKeyWithPrefix empty prefix = %q, want MAX_STEPS", got)
	}

	r := New(WithEnvPrefix("CUSTOM_"))
	if r.EnvPrefix() != "CUSTOM_" {
		t.Fatalf("EnvPrefix = %q, want CUSTOM_", r.EnvPrefix())
	}
	if got := r.EnvKey("gate.mode"); got != "CUSTOM_GATE_MODE" {
		t.Fatalf("r.EnvKey = %q, want CUSTOM_GATE_MODE", got)
	}
}

func TestStaleEnvWithPrefix(t *testing.T) {
	env := []string{
		"OLDAPP_GATE_MODE=strict",
		"OLDAPP_MAX_STEPS=50",
		"APP_GATE_MODE=warn",
		"PATH=/usr/bin",
		"MALFORMED_ENTRY",
	}
	got := StaleEnvWithPrefix(env, "OLDAPP_", "APP_")
	want := []Rename{
		{Old: "OLDAPP_GATE_MODE", New: "APP_GATE_MODE"},
		{Old: "OLDAPP_MAX_STEPS", New: "APP_MAX_STEPS"},
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("StaleEnvWithPrefix = %+v, want %+v", got, want)
	}
	if got := StaleEnvWithPrefix(env, "", "APP_"); got != nil {
		t.Fatalf("empty legacyPrefix should return nil, got %+v", got)
	}
}

func TestDefineValidation(t *testing.T) {
	cases := []struct {
		name string
		def  Def
	}{
		{"empty key", Def{Kind: KindString, Mutable: HumanOnly}},
		{"agent-settable safety", Def{Key: "s.a", Kind: KindBool, Default: "true", Mutable: AgentSettable, Safety: true}},
		{"missing mutability", Def{Key: "s.b", Kind: KindBool, Default: "true"}},
		{"unknown mutability", Def{Key: "s.c", Kind: KindBool, Default: "true", Mutable: "root"}},
		{"enum without values", Def{Key: "s.d", Kind: KindEnum, Default: "a", Mutable: HumanOnly}},
		{"int bounds on string", Def{Key: "s.e", Kind: KindString, Min: 1, Max: 5, Mutable: HumanOnly}},
		{"empty int range", Def{Key: "s.f", Kind: KindInt, Default: "5", Min: 10, Max: 5, Mutable: HumanOnly}},
		{"duration floor on int", Def{Key: "s.g", Kind: KindInt, Default: "1", MinDuration: time.Second, Mutable: HumanOnly}},
		{"negative duration floor", Def{Key: "s.h", Kind: KindDuration, Default: "1s", MinDuration: -time.Second, Mutable: HumanOnly}},
		{"bad default", Def{Key: "s.i", Kind: KindInt, Default: "notanint", Mutable: HumanOnly}},
		{"safety enum without ladder", Def{Key: "s.j", Kind: KindEnum, Values: []string{"a", "b"}, Default: "a", Mutable: HumanOnly, Safety: true}},
		{"non-safety with ladder", Def{Key: "s.k", Kind: KindEnum, Values: []string{"a", "b"}, Ladder: []string{"a", "b"}, Default: "a", Mutable: HumanOnly}},
		{"incomplete ladder", Def{Key: "s.l", Kind: KindEnum, Values: []string{"a", "b"}, Ladder: []string{"a"}, Default: "a", Mutable: HumanOnly, Safety: true}},
		{"ladder on string", Def{Key: "s.m", Kind: KindString, Ladder: []string{"a"}, Default: "a", Mutable: HumanOnly, Safety: true}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			r := New()
			if err := r.Define(tc.def); err == nil {
				t.Fatalf("expected Define error for %s", tc.name)
			}
		})
	}

	r := New()
	if err := r.Define(Def{Key: "dup.key", Kind: KindString, Mutable: HumanOnly}); err != nil {
		t.Fatal(err)
	}
	if err := r.Define(Def{Key: "dup.key", Kind: KindString, Mutable: HumanOnly}); err == nil {
		t.Fatal("expected duplicate key error")
	}
	r.Seal()
	if err := r.Define(Def{Key: "after.seal", Kind: KindString, Mutable: HumanOnly}); err == nil {
		t.Fatal("expected error defining after Seal")
	}
}

func TestLayerPrecedenceAndTypes(t *testing.T) {
	env := map[string]string{
		"APP_WORKER_CONCURRENCY": " 8 ",
		"APP_GATE_MAX_TTL":       "10m",
		"APP_UI_THEME":           "dark",
	}
	r := newTestRegistry(t,
		WithEnvPrefix("APP_"),
		WithEnvLookup(func(k string) (string, bool) {
			v, ok := env[k]
			return v, ok
		}),
	)

	if err := r.LoadConfig(map[string]string{
		"worker.concurrency": "6",
		"gate.mode":          "strict",
		"foreign.setting":    "ignored",
	}); err != nil {
		t.Fatal(err)
	}
	if err := r.LoadEnv(); err != nil {
		t.Fatal(err)
	}

	// Config layer won for gate.mode
	if mode, origin, err := r.String("gate.mode"); err != nil || mode != "strict" || origin != OriginConfig {
		t.Fatalf("gate.mode = (%q, %q, %v), want (strict, config, nil)", mode, origin, err)
	}
	// Env layer beat config for worker.concurrency
	if n, origin, err := r.Int("worker.concurrency"); err != nil || n != 8 || origin != OriginEnv {
		t.Fatalf("worker.concurrency = (%d, %q, %v), want (8, env, nil)", n, origin, err)
	}
	// Duration from env
	if d, origin, err := r.Duration("gate.max_ttl"); err != nil || d != 10*time.Minute || origin != OriginEnv {
		t.Fatalf("gate.max_ttl = (%v, %q, %v), want (10m, env, nil)", d, origin, err)
	}
	// Override beats env
	if err := r.Set(Agent, "ui.theme", "light"); err != nil {
		t.Fatal(err)
	}
	if s, origin, err := r.String("ui.theme"); err != nil || s != "light" || origin != OriginOverride {
		t.Fatalf("ui.theme = (%q, %q, %v), want (light, override, nil)", s, origin, err)
	}
	// Default for untouched bool
	if b, origin, err := r.Bool("gate.hard_rules"); err != nil || !b || origin != OriginDefault {
		t.Fatalf("gate.hard_rules = (%v, %q, %v), want (true, default, nil)", b, origin, err)
	}
}

func TestMutabilityAndSeal(t *testing.T) {
	r := newTestRegistry(t)
	if err := r.Set(Agent, "gate.mode", "off"); err == nil {
		t.Fatal("agent must not set HumanOnly flag")
	}
	if err := r.Set(Human, "gate.mode", "off"); err != nil {
		t.Fatalf("human should set HumanOnly flag: %v", err)
	}
	if err := r.Set(Human, "gate.hard_rules", "false"); err != nil {
		t.Fatalf("startup flag should be settable before Seal: %v", err)
	}
	r.Seal()
	if err := r.Set(Human, "gate.hard_rules", "true"); err == nil {
		t.Fatal("startup flag must be refused after Seal")
	}
}

func TestRepositoryScopeOnlyTightensSafetyFlags(t *testing.T) {
	dir := t.TempDir()

	// Tightening enum (warn -> strict), bool (true -> false on ladder [false, true]), duration (15m -> 5m) succeeds.
	tightPath := filepath.Join(dir, "tight.yaml")
	if err := os.WriteFile(tightPath, []byte("gate:\n  mode: strict\n  self_grant: false\n  max_ttl: 5m\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	r := newTestRegistry(t, WithEnvPrefix("MYAPP_"))
	present, err := LoadConfigFile(r, tightPath)
	if !present || err != nil {
		t.Fatalf("tightening config failed: present=%v err=%v", present, err)
	}
	if v, _, _ := r.String("gate.mode"); v != "strict" {
		t.Fatalf("gate.mode = %q, want strict", v)
	}
	if b, _, _ := r.Bool("gate.self_grant"); b {
		t.Fatal("gate.self_grant = true, want false")
	}
	if d, _, _ := r.Duration("gate.max_ttl"); d != 5*time.Minute {
		t.Fatalf("gate.max_ttl = %v, want 5m", d)
	}
	for _, w := range r.Weakened() {
		if w.Key == "gate.mode" {
			t.Fatalf("gate.mode should no longer be weakened after tightening to strict: %+v", w)
		}
	}

	// Loosening enum (warn -> off) must be refused and name the configured env var prefix.
	loosePath := filepath.Join(dir, "loose.yaml")
	if err := os.WriteFile(loosePath, []byte("gate.mode: off\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	r2 := newTestRegistry(t, WithEnvPrefix("MYAPP_"))
	_, err = LoadConfigFile(r2, loosePath)
	if err == nil {
		t.Fatal("loosening safety flag in repository config must fail")
	}
	for _, want := range []string{"gate.mode (line 1)", "MYAPP_GATE_MODE"} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("error %q missing %q", err.Error(), want)
		}
	}
}

func TestWeakenedReportsRelaxedDefault(t *testing.T) {
	r := newTestRegistry(t)
	weak := r.Weakened()
	if len(weak) != 1 || weak[0].Key != "gate.mode" || weak[0].Raw != "warn" || weak[0].Origin != OriginDefault {
		t.Fatalf("Weakened = %+v, want gate.mode=warn (default)", weak)
	}
}

func TestBoundsAndDurationFloorRefused(t *testing.T) {
	r := newTestRegistry(t)
	if err := r.LoadConfig(map[string]string{"worker.concurrency": "99"}); err == nil {
		t.Fatal("int above Max must be refused")
	}
	if err := r.LoadConfig(map[string]string{"worker.concurrency": "0"}); err == nil {
		t.Fatal("int below Min must be refused")
	}
	if err := r.LoadConfig(map[string]string{"gate.max_ttl": "0s"}); err == nil {
		t.Fatal("duration below MinDuration must be refused")
	}
}

func TestOptionalEmptyDefaultEnum(t *testing.T) {
	r := New()
	err := r.Define(Def{
		Key:     "service.surface",
		Kind:    KindEnum,
		Default: "",
		Values:  []string{"full", "dynamic", "minimal"},
		Mutable: HumanOnly,
	})
	if err != nil {
		t.Fatalf("Define optional enum failed: %v", err)
	}
	if got, _, err := r.String("service.surface"); err != nil || got != "" {
		t.Fatalf("default = (%q, %v), want empty", got, err)
	}
	if err := r.Set(Human, "service.surface", "minimal"); err != nil {
		t.Fatalf("Set valid value failed: %v", err)
	}
	if err := r.Set(Human, "service.surface", ""); err != nil {
		t.Fatalf("Set empty value to clear optional enum failed: %v", err)
	}
	err = r.Set(Human, "service.surface", "bogus")
	if err == nil {
		t.Fatal("Set invalid value succeeded, want error")
	}
	for _, allowed := range []string{"full", "dynamic", "minimal"} {
		if !strings.Contains(err.Error(), allowed) {
			t.Errorf("error %q does not name allowed value %q", err.Error(), allowed)
		}
	}
}

func TestValidateEnvStrictLegacyValidatorAndDeferredNamespaces(t *testing.T) {
	envSlice := func(kv ...string) (Option, Option) {
		lookup := func(key string) (string, bool) {
			for _, entry := range kv {
				if k, v, ok := strings.Cut(entry, "="); ok && k == key {
					return v, true
				}
			}
			return "", false
		}
		return WithEnvList(func() []string { return kv }), WithEnvLookup(lookup)
	}

	build := func(t *testing.T, extra []Option, kv ...string) (*Registry, error) {
		t.Helper()
		listOpt, lookupOpt := envSlice(kv...)
		opts := []Option{
			WithEnvPrefix("APP_"),
			WithLegacyEnvPrefix("OLDAPP_"),
			WithStrictEnv(),
			WithAllowedEnv(func(name string) bool { return name == "APP_STATE_DIR" }),
			WithDeferredNamespaces("tier."),
			listOpt,
			lookupOpt,
		}
		opts = append(opts, extra...)
		r := New(opts...)
		if err := r.Define(Def{
			Key:     "gate.mode",
			Kind:    KindEnum,
			Values:  []string{"strict", "warn", "off"},
			Default: "warn",
			Mutable: HumanOnly,
		}); err != nil {
			t.Fatal(err)
		}
		return r, r.LoadEnv()
	}

	if _, err := build(t, nil, "OLDAPP_GATE_MODE=strict"); err == nil ||
		!strings.Contains(err.Error(), "OLDAPP_GATE_MODE") ||
		!strings.Contains(err.Error(), "APP_GATE_MODE") {
		t.Fatalf("legacy var err = %v, want OLDAPP_GATE_MODE -> APP_GATE_MODE", err)
	}

	retiredValidator := WithEnvValidator(func(environ []string) error {
		for _, kv := range environ {
			if k, _, ok := strings.Cut(kv, "="); ok && k == "APP_RETIRED_FLAG" {
				return fmt.Errorf("flags: retired environment variable(s) are set: %s", k)
			}
		}
		return nil
	})
	if _, err := build(t, []Option{retiredValidator}, "APP_RETIRED_FLAG=1"); err == nil ||
		!strings.Contains(err.Error(), "APP_RETIRED_FLAG") {
		t.Fatalf("validator err = %v, want APP_RETIRED_FLAG", err)
	}

	if _, err := build(t, nil, "APP_TYPO=1"); err == nil || !strings.Contains(err.Error(), "APP_TYPO") {
		t.Fatalf("unknown var err = %v, want APP_TYPO", err)
	}

	// Defined flag, allowed runtime var, and open deferred namespace all pass.
	reg, err := build(t, nil, "APP_GATE_MODE=strict", "APP_STATE_DIR=/tmp/s", "APP_TIER_MAIN=fast")
	if err != nil {
		t.Fatalf("valid env refused: %v", err)
	}
	if v, origin, err := reg.String("gate.mode"); err != nil || v != "strict" || origin != OriginEnv {
		t.Fatalf("gate.mode = (%q, %q, %v), want (strict, env, nil)", v, origin, err)
	}

	// Once a flag is defined in the deferred namespace, typos in it are rejected.
	reg2, err := build(t, nil, "APP_TIER_MIAN=fast")
	if err != nil {
		t.Fatalf("open deferred namespace should accept APP_TIER_MIAN before definition: %v", err)
	}
	if err := reg2.Define(Def{Key: "tier.main", Kind: KindString, Default: "", Mutable: HumanOnly}); err != nil {
		t.Fatal(err)
	}
	if err := reg2.LoadEnv(); err == nil || !strings.Contains(err.Error(), "APP_TIER_MIAN") {
		t.Fatalf("closed deferred namespace err = %v, want APP_TIER_MIAN rejected", err)
	}
}
