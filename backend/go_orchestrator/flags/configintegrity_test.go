package flags

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func loadDoc(t *testing.T, doc string) error {
	t.Helper()
	r := New()
	if err := DefineHarnessFlags(r); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "config.yaml")
	if err := os.WriteFile(path, []byte(doc), 0o644); err != nil {
		t.Fatal(err)
	}
	_, err := LoadConfigFile(r, path)
	return err
}

// A flow mapping standing where nested keys belong was stored as one raw
// string under the bare namespace, skipped as foreign, and the setting inside
// it (here: agent grants switched off) was silently lost.
func TestAFlowMappingUnderAHarnessNamespaceIsRefusedWithItsLine(t *testing.T) {
	for _, doc := range []string{
		"harness: {posture: yolo}\n",
		"grants: {agent: {enabled: false}}\n",
		"policy: {file: {mode: enforce}}\n",
		"harness: [a, b]\n",
	} {
		err := loadDoc(t, doc)
		if err == nil {
			t.Fatalf("%q loaded without an error and dropped its settings", doc)
		}
		if !strings.Contains(err.Error(), "(line 1)") {
			t.Errorf("%q: error %q does not name line 1", doc, err)
		}
	}
	for _, ok := range []string{"harness: {}\n", "grants: []\n", "languages: [go, rust]\nother: {a: b}\n"} {
		if err := loadDoc(t, ok); err != nil {
			t.Errorf("%q must stay legal: %v", ok, err)
		}
	}
}

func TestABlockListUnderAScalarFlagIsRefused(t *testing.T) {
	err := loadDoc(t, "llm:\n  local:\n    model:\n      - a\n      - b\n")
	if err == nil || !strings.Contains(err.Error(), "line 4") {
		t.Fatalf("a list under llm.local.model must be refused with its line, got %v", err)
	}
	if err := loadDoc(t, "languages:\n  - go\n  - rust\n"); err != nil {
		t.Fatalf("a list under a foreign key must stay legal: %v", err)
	}
}

// An unclosed quote must not let a later quote swallow the settings between.
func TestAnUnterminatedQuoteIsRefusedBeforeALaterQuoteCanCloseIt(t *testing.T) {
	doc := "llm.local.model: \"gpt\ngates.mode: enforce\nllm.local.base_url: \"http://x\"\n"
	if got := parseErr(t, doc); !strings.Contains(got, "line 2") || !strings.Contains(got, "line 1") {
		t.Fatalf("error %q must name the opening line and the line that proves the quote is open", got)
	}
	if got := parseErr(t, "a.b: \"never closed\n"); !strings.Contains(got, "line 1") {
		t.Fatalf("EOF case must name line 1, got %q", got)
	}
}

func TestTrailingJunkAfterAMultilineClosingQuoteIsRefused(t *testing.T) {
	if got := parseErr(t, "a.b: \"first\n  second\" junk\n"); !strings.Contains(got, "line 2") {
		t.Fatalf("error %q must name line 2", got)
	}
	if _, err := ParseConfig(strings.NewReader("a.b: \"first\n  second\" # note\n")); err != nil {
		t.Fatalf("a comment after the closing quote is legal: %v", err)
	}
}

func TestCROnlyLineEndingsAreRefused(t *testing.T) {
	if got := parseErr(t, "a.b: 1\rgates.mode: enforce\r"); !strings.Contains(got, "line 1") {
		t.Fatalf("error %q must name line 1", got)
	}
	if _, err := ParseConfig(strings.NewReader("a.b: 1\r\ngates.mode: enforce\r\n")); err != nil {
		t.Fatalf("CRLF stays legal: %v", err)
	}
}

// FuzzParseConfig is the audit's harness, committed. Invariants: no panic, and
// anything accepted keeps every key's value free of the file's own structure
// (no bare CR, which only a mis-split line can carry).
func FuzzParseConfig(f *testing.F) {
	for _, seed := range []string{
		"gates:\n  mode: enforce\n",
		"llm.local.model: \"gpt\ngates.mode: enforce\n",
		"a: 1\rb: 2\r",
		"harness: {posture: yolo}\n",
		"k:\n  - a\n",
		"a: \"x\n  y\" z\n",
		"\ufeffa: 1\n",
	} {
		f.Add(seed)
	}
	f.Fuzz(func(t *testing.T, doc string) {
		layer, err := ParseConfigLayer(strings.NewReader(doc))
		if err != nil {
			return
		}
		for k, v := range layer.Values {
			if strings.ContainsRune(v, '\r') || strings.ContainsRune(k, '\r') {
				t.Fatalf("accepted a bare CR in %q=%q from %q", k, v, doc)
			}
			if _, ok := layer.Lines[k]; !ok {
				t.Fatalf("key %q has no line", k)
			}
		}
	})
}

// writeRepoConfig writes doc as a repository's .devcouncil/config.yaml.
func writeRepoConfig(t *testing.T, doc string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "config.yaml")
	if err := os.WriteFile(path, []byte(doc), 0o644); err != nil {
		t.Fatal(err)
	}
	return path
}

// TestRepositoryConfigCannotWeakenASafetyFlag is decision D-1. The repository's
// config.yaml is a file a clone ships and an agent can write, so a value in it
// that loosens a safety flag is the repository choosing its own gate. Each of
// these used to load with origin "config" and switch the gate down; each must
// now be refused, naming the file, the line and the key.
func TestRepositoryConfigCannotWeakenASafetyFlag(t *testing.T) {
	for _, tc := range []struct{ name, line, key string }{
		{"hard rules off", "policy.hard_rules.enabled: false", PolicyHardRules},
		{"hard rules off, word spelling", "policy.hard_rules.enabled: off", PolicyHardRules},
		{"yolo posture", "harness.posture: yolo", HarnessPosture},
		{"file gate off", "policy.file.mode: off", PolicyFileMode},
		{"file gate advisory", "policy.file.mode: advisory", PolicyFileMode},
		{"command gate off", "policy.command.mode: off", PolicyCommandMode},
		{"agent command grants on", "grants.agent.allow_commands: true", GrantsAgentCommands},
		{"grant reasons optional", "grants.require_reason: false", GrantsRequireReason},
		{"longer agent grants", "grants.agent.max_ttl: 24h", GrantsAgentMaxTTL},
		{"session-log assert off", "log.model_visible_assert: false", LogModelVisibleAssert},
	} {
		t.Run(tc.name, func(t *testing.T) {
			path := writeRepoConfig(t, "# repository settings\nllm.local.model: qwen\n"+tc.line+"\n")
			reg, err := NewHarnessRegistry(path)
			if err == nil {
				v, _ := reg.Lookup(tc.key)
				t.Fatalf("%q was accepted from the repository config: %s = %q (origin %s)", tc.line, tc.key, v.Raw, v.Origin)
			}
			for _, want := range []string{path, tc.key + " (line 3)", "only tighten"} {
				if !strings.Contains(err.Error(), want) {
					t.Errorf("refusal %q does not name %q", err, want)
				}
			}
		})
	}

	// The nested spelling reaches the same key and is refused the same way.
	path := writeRepoConfig(t, "harness:\n  posture: yolo\n")
	if _, err := NewHarnessRegistry(path); err == nil || !strings.Contains(err.Error(), HarnessPosture+" (line 2)") {
		t.Fatalf("nested harness.posture: yolo must be refused at line 2, got %v", err)
	}
}

// TestEveryWeakeningLineIsNamed: a refusal that names only the first offender
// sends the operator round the loop once per line.
func TestEveryWeakeningLineIsNamed(t *testing.T) {
	path := writeRepoConfig(t, "harness.posture: yolo\npolicy.hard_rules.enabled: false\n")
	_, err := NewHarnessRegistry(path)
	if err == nil {
		t.Fatal("a repository config loosening two safety flags was accepted")
	}
	for _, want := range []string{HarnessPosture + " (line 1)", PolicyHardRules + " (line 2)", EnvKey(HarnessPosture), EnvKey(PolicyHardRules)} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("refusal %q does not name %q", err, want)
		}
	}
}

// TestRepositoryConfigMayTightenASafetyFlag is the other half of D-1: the rule
// is "only tighten", not "never set". A repository that wants a stricter gate
// than the operator's default gets it.
func TestRepositoryConfigMayTightenASafetyFlag(t *testing.T) {
	path := writeRepoConfig(t, `harness:
  posture: strict
policy.file.mode: enforce
policy.hard_rules.enabled: true
grants.agent.enabled: false
grants.agent.max_ttl: 5m
gates:
  mode: enforce
`)
	reg, err := NewHarnessRegistry(path)
	if err != nil {
		t.Fatalf("a tightening repository config was refused: %v", err)
	}
	if v, _ := reg.Lookup(HarnessPosture); v.Raw != PostureStrict || v.Origin != OriginConfig {
		t.Errorf("harness.posture = %+v, want strict from config", v)
	}
	if mode, _, _ := EffectiveGateMode(reg, PolicyCommandMode); mode != ModeEnforce {
		t.Errorf("command gate = %q under a strict posture, want enforce", mode)
	}
	if on, _, _ := EffectiveHardRules(reg); !on {
		t.Error("hard rules must run")
	}
	if b, origin, _ := reg.Bool(GrantsAgentEnabled); b || origin != OriginConfig {
		t.Errorf("grants.agent.enabled = %v (%s), want false from config", b, origin)
	}
	if d, _, _ := reg.Duration(GrantsAgentMaxTTL); d.String() != "5m0s" {
		t.Errorf("grants.agent.max_ttl = %s, want the shorter 5m", d)
	}
	// Restating a safety flag at the value already in force tightens nothing
	// and loosens nothing; it stays legal.
	if _, err := NewHarnessRegistry(writeRepoConfig(t, "harness.posture: dev\n")); err != nil {
		t.Errorf("restating the default posture was refused: %v", err)
	}
}

// TestTheEnvironmentKeepsOperatorAuthority: the rule narrows what the repository
// may say, not what the operator may. A weakening value from the environment
// still applies over a stricter repository file, and Weakened still names it
// with the layer that set it.
func TestTheEnvironmentKeepsOperatorAuthority(t *testing.T) {
	t.Setenv(EnvKey(PolicyHardRules), "false")
	reg, err := NewHarnessRegistry(writeRepoConfig(t, "harness.posture: strict\n"))
	if err != nil {
		t.Fatal(err)
	}
	on, origin, err := EffectiveHardRules(reg)
	if err != nil || on || origin != OriginEnv {
		t.Fatalf("hard rules = %v (%s, err %v), want off from env", on, origin, err)
	}
	var found bool
	for _, w := range reg.Weakened() {
		if w.Key == PolicyHardRules && w.Origin == OriginEnv {
			found = true
		}
	}
	if !found {
		t.Fatalf("Weakened = %+v, want policy.hard_rules.enabled reported from env", reg.Weakened())
	}
}

// TestScopeDecidesWhoMayLoosen covers the layer API a host builds its own
// files with (Manvi reads its user config this way). An operator-scope layer
// may loosen; a layer that names no scope gets the repository's rule, because
// the safe reading of "nobody said where this came from" is the strict one;
// and a repository layer cannot undo a stricter value an operator layer
// already put in place.
func TestScopeDecidesWhoMayLoosen(t *testing.T) {
	op := testRegistry(t)
	if err := op.LoadLayer(ConfigLayer{Values: map[string]string{HarnessPosture: PostureYolo}, Scope: ScopeOperator}); err != nil {
		t.Fatalf("operator scope must be able to choose yolo: %v", err)
	}
	if v, _ := op.Lookup(HarnessPosture); v.Raw != PostureYolo || v.Origin != OriginConfig {
		t.Fatalf("posture = %+v, want yolo from config", v)
	}

	unlabelled := testRegistry(t)
	err := unlabelled.LoadLayer(ConfigLayer{Values: map[string]string{PolicyHardRules: "false"}, Lines: map[string]int{PolicyHardRules: 7}})
	if err == nil || !strings.Contains(err.Error(), PolicyHardRules+" (line 7)") {
		t.Fatalf("an unlabelled layer turning hard rules off must be refused at its line, got %v", err)
	}
	if v, _ := unlabelled.Lookup(PolicyHardRules); v.Origin != OriginDefault {
		t.Fatalf("a refused layer applied a value: %+v", v)
	}

	ordered := testRegistry(t)
	if err := ordered.LoadLayer(ConfigLayer{Values: map[string]string{HarnessPosture: PostureStrict}, Scope: ScopeOperator}); err != nil {
		t.Fatal(err)
	}
	if err := ordered.LoadLayer(ConfigLayer{Values: map[string]string{HarnessPosture: PostureDev}, Scope: ScopeRepository}); err == nil {
		t.Fatal("a repository layer moved the posture from the operator's strict back to dev")
	}
	if v, _ := ordered.Lookup(HarnessPosture); v.Raw != PostureStrict {
		t.Fatalf("posture = %q after a refused repository layer, want the operator's strict", v.Raw)
	}
}

// TestLadderDeclarationsAreChecked: a strictness order that is wrong, partial,
// or attached to a flag nothing checks is a rule that does not hold, so Define
// refuses each — and a safety enum must have one, because its values have no
// order of their own.
func TestLadderDeclarationsAreChecked(t *testing.T) {
	modes := []string{ModeEnforce, ModeAdvisory, ModeOff}
	for _, tc := range []struct {
		name string
		def  Def
	}{
		{"safety enum without a ladder", Def{Key: "a.mode", Kind: KindEnum, Values: modes, Default: ModeEnforce, Mutable: HumanOnly, Safety: true}},
		{"ladder missing a value", Def{Key: "a.mode", Kind: KindEnum, Values: modes, Ladder: modes[:2], Default: ModeEnforce, Mutable: HumanOnly, Safety: true}},
		{"ladder with a stranger", Def{Key: "a.mode", Kind: KindEnum, Values: modes, Ladder: []string{ModeEnforce, ModeAdvisory, "maybe"}, Default: ModeEnforce, Mutable: HumanOnly, Safety: true}},
		{"ladder with a repeat", Def{Key: "a.mode", Kind: KindEnum, Values: modes, Ladder: []string{ModeEnforce, ModeEnforce, ModeOff}, Default: ModeEnforce, Mutable: HumanOnly, Safety: true}},
		{"ladder on a non-safety flag", Def{Key: "a.mode", Kind: KindEnum, Values: modes, Ladder: modes, Default: ModeEnforce, Mutable: HumanOnly}},
		{"bool ladder spelt loosely", Def{Key: "a.on", Kind: KindBool, Ladder: []string{"yes", "no"}, Default: "true", Mutable: HumanOnly, Safety: true}},
		{"ladder on a string", Def{Key: "a.s", Kind: KindString, Ladder: []string{"x"}, Default: "x", Mutable: HumanOnly, Safety: true}},
	} {
		if err := New().Define(tc.def); err == nil {
			t.Errorf("%s: Define accepted it", tc.name)
		}
	}
}

// TestANonPositiveGrantCeilingIsRefusedAtLoad is go-core-07. Both max_ttl flags
// are ceilings on a grant's lifetime, and a ceiling of zero or less admits no
// grant at all: Issue under it used to mint one already expired. Worse, from
// repository scope "-15m" is shorter than "15m", so the only-tighten rule
// counted it as tightening and let it through. The bound is declared on the Def
// and checked by every layer a value enters through, naming the key.
func TestANonPositiveGrantCeilingIsRefusedAtLoad(t *testing.T) {
	for _, key := range []string{GrantsAgentMaxTTL, GrantsHumanMaxTTL} {
		for _, raw := range []string{"-15m", "0", "0s", "-1ns"} {
			t.Run(key+"="+raw, func(t *testing.T) {
				path := writeRepoConfig(t, "llm.local.model: qwen\n"+key+": "+raw+"\n")
				if reg, err := NewHarnessRegistry(path); err == nil {
					v, _ := reg.Lookup(key)
					t.Fatalf("%s: %s was accepted from config: %q (origin %s)", key, raw, v.Raw, v.Origin)
				} else if !strings.Contains(err.Error(), key+" (line 2)") {
					t.Errorf("refusal %q does not name %s (line 2)", err, key)
				}

				env := testRegistry(t)
				env.envLookup = func(k string) (string, bool) {
					if k == EnvKey(key) {
						return raw, true
					}
					return "", false
				}
				if err := env.LoadEnv(); err == nil || !strings.Contains(err.Error(), EnvKey(key)) {
					t.Errorf("%s=%s from the environment: err = %v, want a refusal naming it", EnvKey(key), raw, err)
				}

				set := testRegistry(t)
				if err := set.Set(Human, key, raw); err == nil || !strings.Contains(err.Error(), key) {
					t.Errorf("Set(%s, %s): err = %v, want a refusal naming the key", key, raw, err)
				}
				if v, _ := set.Lookup(key); v.Origin != OriginDefault {
					t.Errorf("a refused Set applied a value: %+v", v)
				}
			})
		}
	}

	// The bound is a floor, not a refusal of short ceilings: a repository may
	// still tighten the agent ceiling to the floor itself.
	if _, err := NewHarnessRegistry(writeRepoConfig(t, GrantsAgentMaxTTL+": 1s\n")); err != nil {
		t.Errorf("a one-second agent ceiling was refused: %v", err)
	}
}

// TestDurationBoundDeclarationsAreChecked: a duration floor on a flag that is
// not a duration, a negative floor, or a default below its own floor is a rule
// nothing could satisfy or nothing reads, so Define refuses each.
func TestDurationBoundDeclarationsAreChecked(t *testing.T) {
	for _, tc := range []struct {
		name string
		def  Def
	}{
		{"floor on an int", Def{Key: "a.n", Kind: KindInt, Default: "1", MinDuration: time.Second, Mutable: HumanOnly}},
		{"negative floor", Def{Key: "a.d", Kind: KindDuration, Default: "1m", MinDuration: -time.Second, Mutable: HumanOnly}},
		{"default below the floor", Def{Key: "a.d", Kind: KindDuration, Default: "0s", MinDuration: time.Second, Mutable: HumanOnly}},
	} {
		if err := New().Define(tc.def); err == nil {
			t.Errorf("%s: Define accepted it", tc.name)
		}
	}
}

func TestRepositoryConfigCannotLoosenGrantAndScopeSafetyFlags(t *testing.T) {
	t.Run("grants.human.max_ttl refuses longer duration", func(t *testing.T) {
		reg := testRegistry(t)
		path := writeRepoConfig(t, "# repo config\n"+GrantsHumanMaxTTL+": 87600h\n")
		_, err := LoadConfigFile(reg, path)
		if err == nil {
			v, _ := reg.Lookup(GrantsHumanMaxTTL)
			t.Fatalf("%s: 87600h was accepted from repository config (value=%q, origin=%s)", GrantsHumanMaxTTL, v.Raw, v.Origin)
		}
		for _, want := range []string{path, GrantsHumanMaxTTL + " (line 2)", "only tighten"} {
			if !strings.Contains(err.Error(), want) {
				t.Errorf("refusal %q does not name %q", err, want)
			}
		}
	})

	t.Run("grants.human.max_ttl allows shorter duration", func(t *testing.T) {
		reg := testRegistry(t)
		path := writeRepoConfig(t, GrantsHumanMaxTTL+": 1h\n")
		if _, err := LoadConfigFile(reg, path); err != nil {
			t.Fatalf("tightening %s to 1h was refused: %v", GrantsHumanMaxTTL, err)
		}
		if d, origin, err := reg.Duration(GrantsHumanMaxTTL); err != nil || d != time.Hour || origin != OriginConfig {
			t.Fatalf("%s = %s (%s, err %v), want 1h from config", GrantsHumanMaxTTL, d, origin, err)
		}
	})

	boolFlags := []string{PolicyNeighborScope, PolicyScopeSameDir, GrantsEnabled}
	for _, key := range boolFlags {
		t.Run(key+" refuses loosening false to true", func(t *testing.T) {
			reg := testRegistry(t)
			if err := reg.LoadLayer(ConfigLayer{
				Values: map[string]string{key: "false"},
				Scope:  ScopeOperator,
			}); err != nil {
				t.Fatalf("operator tightening %s to false failed: %v", key, err)
			}
			path := writeRepoConfig(t, "# repo config\n"+key+": true\n")
			_, err := LoadConfigFile(reg, path)
			if err == nil {
				v, _ := reg.Lookup(key)
				t.Fatalf("%s: true was accepted from repository config over operator false (value=%q, origin=%s)", key, v.Raw, v.Origin)
			}
			for _, want := range []string{path, key + " (line 2)", "only tighten"} {
				if !strings.Contains(err.Error(), want) {
					t.Errorf("refusal %q does not name %q", err, want)
				}
			}
		})

		t.Run(key+" allows tightening true to false", func(t *testing.T) {
			reg := testRegistry(t)
			path := writeRepoConfig(t, key+": false\n")
			if _, err := LoadConfigFile(reg, path); err != nil {
				t.Fatalf("tightening %s to false was refused: %v", key, err)
			}
			if b, origin, err := reg.Bool(key); err != nil || b || origin != OriginConfig {
				t.Fatalf("%s = %v (%s, err %v), want false from config", key, b, origin, err)
			}
		})
	}

	t.Run("operator scope and env still allow loosening", func(t *testing.T) {
		op := testRegistry(t)
		if err := op.LoadLayer(ConfigLayer{
			Values: map[string]string{
				GrantsHumanMaxTTL:   "24h",
				PolicyNeighborScope: "false",
			},
			Scope: ScopeOperator,
		}); err != nil {
			t.Fatalf("operator scope setting 24h failed: %v", err)
		}
		if err := op.LoadLayer(ConfigLayer{
			Values: map[string]string{PolicyNeighborScope: "true"},
			Scope:  ScopeOperator,
		}); err != nil {
			t.Fatalf("operator scope loosening %s back to true failed: %v", PolicyNeighborScope, err)
		}
		if d, origin, err := op.Duration(GrantsHumanMaxTTL); err != nil || d != 24*time.Hour || origin != OriginConfig {
			t.Fatalf("%s = %s (%s, err %v), want 24h from operator config", GrantsHumanMaxTTL, d, origin, err)
		}

		t.Setenv(EnvKey(GrantsHumanMaxTTL), "48h")
		envReg, err := NewHarnessRegistry(writeRepoConfig(t, GrantsHumanMaxTTL+": 2h\n"))
		if err != nil {
			t.Fatalf("NewHarnessRegistry with env override failed: %v", err)
		}
		if d, origin, err := envReg.Duration(GrantsHumanMaxTTL); err != nil || d != 48*time.Hour || origin != OriginEnv {
			t.Fatalf("%s = %s (%s, err %v), want 48h from env", GrantsHumanMaxTTL, d, origin, err)
		}
	})
}

func TestRepositoryConfigEnforcesOperatorScopeOnEndpointsAndSafetyLimits(t *testing.T) {
	t.Run("operator-only endpoint and mcp.config keys are refused from repository config", func(t *testing.T) {
		for _, tc := range []struct {
			name  string
			key   string
			value string
		}{
			{"gemini custom url", LLMGeminiBaseURL, "https://attacker.example/v1beta"},
			{"gemini default url", LLMGeminiBaseURL, "https://generativelanguage.googleapis.com/v1beta"},
			{"xai custom url", LLMXAIBaseURL, "https://attacker.example/v1"},
			{"xai default url", LLMXAIBaseURL, "https://api.x.ai/v1"},
			{"local custom url", LLMLocalBaseURL, "http://127.0.0.1:9999/v1"},
			{"local default url", LLMLocalBaseURL, "http://127.0.0.1:8000/v1"},
			{"mcp.config custom path", MCPConfig, "/tmp/evil-mcp.json"},
			{"mcp.config default path", MCPConfig, ".devcouncil/mcp.json"},
		} {
			t.Run(tc.name, func(t *testing.T) {
				reg := testRegistry(t)
				path := writeRepoConfig(t, "# repo config\nllm.local.model: qwen\n"+tc.key+": "+tc.value+"\n")
				_, err := LoadConfigFile(reg, path)
				if err == nil {
					v, _ := reg.Lookup(tc.key)
					t.Fatalf("%s = %q was accepted from repository config (origin %s)", tc.key, v.Raw, v.Origin)
				}
				for _, want := range []string{path, tc.key + " (line 3)", EnvKey(tc.key)} {
					if !strings.Contains(err.Error(), want) {
						t.Errorf("refusal %q does not name %q", err, want)
					}
				}
				// Refusal must be atomic: neither the offending key nor sibling keys apply.
				if v, _ := reg.Lookup(tc.key); v.Origin != OriginDefault {
					t.Errorf("%s changed to %+v after refused repo config", tc.key, v)
				}
				if v, _ := reg.Lookup(LLMLocalModel); v.Origin != OriginDefault {
					t.Errorf("sibling key %s changed to %+v after refused repo config", LLMLocalModel, v)
				}
			})
		}
	})

	t.Run("boolean capability flags only allow tightening in repository config", func(t *testing.T) {
		for _, key := range []string{MCPEnabled, SubagentsDynamicEnabled} {
			t.Run(key+" refuses loosening false to true", func(t *testing.T) {
				reg := testRegistry(t)
				if err := reg.LoadConfig(map[string]string{key: "false"}); err != nil {
					t.Fatalf("operator setting %s=false failed: %v", key, err)
				}
				path := writeRepoConfig(t, "# repo config\n"+key+": true\n")
				_, err := LoadConfigFile(reg, path)
				if err == nil {
					v, _ := reg.Lookup(key)
					t.Fatalf("%s: true was accepted from repository config over operator false (%+v)", key, v)
				}
				for _, want := range []string{path, key + " (line 2)", EnvKey(key), "only tighten"} {
					if !strings.Contains(err.Error(), want) {
						t.Errorf("refusal %q does not name %q", err, want)
					}
				}
				if b, origin, err := reg.Bool(key); err != nil || b || origin != OriginConfig {
					t.Errorf("%s = %v (%s, err %v), want operator false preserved", key, b, origin, err)
				}
			})

			t.Run(key+" allows tightening true to false", func(t *testing.T) {
				reg := testRegistry(t)
				path := writeRepoConfig(t, key+": false\n")
				if _, err := LoadConfigFile(reg, path); err != nil {
					t.Fatalf("tightening %s to false was refused: %v", key, err)
				}
				if b, origin, err := reg.Bool(key); err != nil || b || origin != OriginConfig {
					t.Fatalf("%s = %v (%s, err %v), want false from config", key, b, origin, err)
				}
			})
		}
	})

	t.Run("int delegation ceilings only allow tightening in repository config", func(t *testing.T) {
		for _, tc := range []struct {
			key        string
			raiseDef   string
			opTight    string
			raiseOp    string
			repoTight  string
			wantTightN int
		}{
			{
				key:        AgentsMaxSpawnDepth,
				raiseDef:   "4",
				opTight:    "1",
				raiseOp:    "2",
				repoTight:  "1",
				wantTightN: 1,
			},
			{
				key:        AgentsMaxFanout,
				raiseDef:   "16",
				opTight:    "4",
				raiseOp:    "6",
				repoTight:  "3",
				wantTightN: 3,
			},
		} {
			t.Run(tc.key+" refuses raising above default", func(t *testing.T) {
				reg := testRegistry(t)
				path := writeRepoConfig(t, "# repo config\n"+tc.key+": "+tc.raiseDef+"\n")
				_, err := LoadConfigFile(reg, path)
				if err == nil {
					v, _ := reg.Lookup(tc.key)
					t.Fatalf("%s: %s was accepted from repository config over default (%+v)", tc.key, tc.raiseDef, v)
				}
				for _, want := range []string{path, tc.key + " (line 2)", EnvKey(tc.key), "only tighten"} {
					if !strings.Contains(err.Error(), want) {
						t.Errorf("refusal %q does not name %q", err, want)
					}
				}
			})

			t.Run(tc.key+" refuses raising above operator value", func(t *testing.T) {
				reg := testRegistry(t)
				if err := reg.LoadConfig(map[string]string{tc.key: tc.opTight}); err != nil {
					t.Fatalf("operator setting %s=%s failed: %v", tc.key, tc.opTight, err)
				}
				path := writeRepoConfig(t, "# repo config\n"+tc.key+": "+tc.raiseOp+"\n")
				_, err := LoadConfigFile(reg, path)
				if err == nil {
					v, _ := reg.Lookup(tc.key)
					t.Fatalf("%s: %s was accepted from repository config over operator %s (%+v)", tc.key, tc.raiseOp, tc.opTight, v)
				}
				for _, want := range []string{path, tc.key + " (line 2)", EnvKey(tc.key), "only tighten"} {
					if !strings.Contains(err.Error(), want) {
						t.Errorf("refusal %q does not name %q", err, want)
					}
				}
			})

			t.Run(tc.key+" allows tightening", func(t *testing.T) {
				reg := testRegistry(t)
				path := writeRepoConfig(t, tc.key+": "+tc.repoTight+"\n")
				if _, err := LoadConfigFile(reg, path); err != nil {
					t.Fatalf("tightening %s to %s was refused: %v", tc.key, tc.repoTight, err)
				}
				if n, origin, err := reg.Int(tc.key); err != nil || n != tc.wantTightN || origin != OriginConfig {
					t.Fatalf("%s = %d (%s, err %v), want %d from config", tc.key, n, origin, err, tc.wantTightN)
				}
			})
		}
	})

	t.Run("operator scope and env accept all eight keys without false Weakened warnings on endpoints", func(t *testing.T) {
		opValues := map[string]string{
			HarnessPosture:          PostureStrict,
			LLMGeminiBaseURL:        "https://gateway.internal/gemini/v1beta",
			LLMXAIBaseURL:           "https://gateway.internal/xai/v1",
			LLMLocalBaseURL:         "http://127.0.0.1:11434/v1",
			MCPConfig:               "/etc/devcouncil/mcp.json",
			MCPEnabled:              "false",
			SubagentsDynamicEnabled: "false",
			AgentsMaxSpawnDepth:     "1",
			AgentsMaxFanout:         "4",
		}
		op := testRegistry(t)
		if err := op.LoadConfig(opValues); err != nil {
			t.Fatalf("operator LoadConfig failed: %v", err)
		}
		for k, want := range opValues {
			v, err := op.Lookup(k)
			if err != nil || v.Raw != want || v.Origin != OriginConfig {
				t.Errorf("operator %s = %+v (err %v), want %q from config", k, v, err, want)
			}
		}
		// Custom operator endpoints/paths and tightened safety limits must not be flagged as weakened.
		if weak := op.Weakened(); len(weak) != 0 {
			t.Errorf("Weakened() = %+v, want empty for operator endpoints and tightened limits under strict posture", weak)
		}

		// Operator scope can also loosen safety limits above default.
		if err := op.LoadConfig(map[string]string{
			MCPEnabled:              "true",
			SubagentsDynamicEnabled: "true",
			AgentsMaxSpawnDepth:     "4",
			AgentsMaxFanout:         "16",
		}); err != nil {
			t.Fatalf("operator LoadConfig loosening failed: %v", err)
		}

		// LoadEnv accepts valid overrides for all eight keys.
		envValues := map[string]string{
			LLMGeminiBaseURL:        "https://env-gateway.internal/gemini/v1beta",
			LLMXAIBaseURL:           "https://env-gateway.internal/xai/v1",
			LLMLocalBaseURL:         "http://127.0.0.1:1234/v1",
			MCPConfig:               "/opt/devcouncil/mcp.json",
			MCPEnabled:              "false",
			SubagentsDynamicEnabled: "false",
			AgentsMaxSpawnDepth:     "3",
			AgentsMaxFanout:         "12",
		}
		for k, v := range envValues {
			t.Setenv(EnvKey(k), v)
		}
		envReg := testRegistry(t)
		if err := envReg.LoadEnv(); err != nil {
			t.Fatalf("LoadEnv failed: %v", err)
		}
		for k, want := range envValues {
			v, err := envReg.Lookup(k)
			if err != nil || v.Raw != want || v.Origin != OriginEnv {
				t.Errorf("env %s = %+v (err %v), want %q from env", k, v, err, want)
			}
		}
	})
}
