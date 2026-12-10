package flags

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/flagreg"
)

// TestYoloPostureTurnsBothGatesOff pins what the option actually does. yolo is
// a claim about the gates, not a label: if it resolved to anything other than
// off, the approval cards it exists to stop would still be raised.
func TestYoloPostureTurnsBothGatesOff(t *testing.T) {
	r := testRegistry(t)
	if err := r.Set(flagreg.Human, HarnessPosture, PostureYolo); err != nil {
		t.Fatal(err)
	}

	for _, gate := range []string{PolicyFileMode, PolicyCommandMode} {
		mode, origin, err := EffectiveGateMode(r, gate)
		if err != nil {
			t.Fatal(err)
		}
		if mode != ModeOff {
			t.Fatalf("%s = %q, want off under the yolo posture", gate, mode)
		}
		if !strings.Contains(string(origin), HarnessPosture) || !strings.Contains(string(origin), PostureYolo) {
			t.Fatalf("%s origin = %q, want it to name harness.posture=yolo", gate, origin)
		}
	}
}

// TestExplicitModeWinsOverYolo: --yolo is a default-setter, not an override.
func TestExplicitModeWinsOverYolo(t *testing.T) {
	r := testRegistry(t)
	if err := r.Set(flagreg.Human, HarnessPosture, PostureYolo); err != nil {
		t.Fatal(err)
	}
	if err := r.Set(flagreg.Human, PolicyFileMode, ModeEnforce); err != nil {
		t.Fatal(err)
	}

	mode, origin, err := EffectiveGateMode(r, PolicyFileMode)
	if err != nil {
		t.Fatal(err)
	}
	if mode != ModeEnforce || origin != flagreg.OriginOverride {
		t.Fatalf("mode/origin = %q/%q, want the explicit enforce to survive yolo", mode, origin)
	}
	if mode, _, _ := EffectiveGateMode(r, PolicyCommandMode); mode != ModeOff {
		t.Fatalf("command gate = %q, want off — only the pinned gate is exempt", mode)
	}
}

// TestYoloIsReportedAsWeakened is the honesty half of the feature.
func TestYoloIsReportedAsWeakened(t *testing.T) {
	r := testRegistry(t)
	if err := r.Set(flagreg.Human, HarnessPosture, PostureYolo); err != nil {
		t.Fatal(err)
	}
	weak := r.Weakened()
	if len(weak) != 1 || weak[0].Key != HarnessPosture || weak[0].Raw != PostureYolo {
		t.Fatalf("Weakened = %+v, want the yolo posture reported", weak)
	}
	if weak[0].Origin != flagreg.OriginOverride {
		t.Fatalf("origin = %q, want the layer that set it", weak[0].Origin)
	}
}

// TestAgentCannotEnterYolo: an agent able to move the posture has no gate.
func TestAgentCannotEnterYolo(t *testing.T) {
	r := testRegistry(t)
	if err := r.Set(flagreg.Agent, HarnessPosture, PostureYolo); err == nil {
		t.Fatal("an agent must not be able to put its own harness in yolo posture")
	}
	if v, _ := r.Lookup(HarnessPosture); v.Raw != PostureDev {
		t.Fatalf("posture = %q after a refused set, want the default untouched", v.Raw)
	}
}

// TestYoloIsALegalValueAndTyposAreNot keeps the enum doing its job.
func TestYoloIsALegalValueAndTyposAreNot(t *testing.T) {
	r := testRegistry(t)
	if err := r.LoadConfig(map[string]string{HarnessPosture: PostureYolo}); err != nil {
		t.Fatalf("operator-scope config must accept the yolo posture: %v", err)
	}
	r2 := testRegistry(t)
	if err := r2.LoadConfig(map[string]string{HarnessPosture: "yolo!"}); err == nil {
		t.Fatal("a mistyped posture must be an error, not a silent default")
	}

	repo := testRegistry(t)
	path := filepath.Join(t.TempDir(), "config.yaml")
	if err := os.WriteFile(path, []byte("harness.posture: yolo\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	_, err := flagreg.LoadConfigFile(repo, path)
	if err == nil || !strings.Contains(err.Error(), HarnessPosture+" (line 1)") {
		t.Fatalf("the repository config must refuse yolo by name and line, got %v", err)
	}
	if v, _ := repo.Lookup(HarnessPosture); v.Raw != PostureDev || v.Origin != flagreg.OriginDefault {
		t.Fatalf("posture = %+v after the refusal, want the default untouched", v)
	}
}

func TestDescribePostureSaysWhatStillBlocks(t *testing.T) {
	yolo := DescribePosture(PostureYolo)
	if !yolo.Relaxed || yolo.Short == "" || yolo.Notice == "" {
		t.Fatalf("yolo effect = %+v, want it described as relaxed with both lengths filled", yolo)
	}
	for _, want := range []string{"hard rules included", "credential paths", "git safety", "repository boundary", "land anywhere"} {
		if !strings.Contains(strings.ToLower(yolo.Notice), want) {
			t.Fatalf("yolo notice %q does not mention %q", yolo.Notice, want)
		}
	}
	if dev := DescribePosture(PostureDev); !dev.Relaxed || dev.Short == yolo.Short {
		t.Fatalf("dev effect = %+v, want it relaxed and worded differently from yolo", dev)
	}
	if strict := DescribePosture(PostureStrict); strict.Relaxed || strict.Notice != "" {
		t.Fatalf("strict effect = %+v, want nothing reported as relaxed", strict)
	}
	if unknown := DescribePosture("something-else"); unknown.Relaxed {
		t.Fatal("an unknown posture must not be described as relaxed")
	}
}

func TestUnknownPostureEnforces(t *testing.T) {
	r := flagreg.New()
	if err := r.Define(flagreg.Def{
		Key: HarnessPosture, Kind: flagreg.KindString, Default: "posture-from-the-future",
		Mutable: flagreg.HumanOnly,
	}, flagreg.Def{
		Key: PolicyFileMode, Kind: flagreg.KindEnum, Values: []string{ModeEnforce, ModeAdvisory, ModeOff},
		Default: ModeEnforce, Mutable: flagreg.HumanOnly,
	}); err != nil {
		t.Fatal(err)
	}
	mode, _, err := EffectiveGateMode(r, PolicyFileMode)
	if err != nil {
		t.Fatal(err)
	}
	if mode != ModeEnforce {
		t.Fatalf("mode = %q, want enforce for a posture this code cannot map", mode)
	}
}

func TestYoloTurnsOffTheHardRules(t *testing.T) {
	r := testRegistry(t)
	on, _, err := EffectiveHardRules(r)
	if err != nil {
		t.Fatal(err)
	}
	if !on {
		t.Fatal("hard rules must run under the shipped dev posture")
	}

	if err := r.Set(flagreg.Human, HarnessPosture, PostureYolo); err != nil {
		t.Fatal(err)
	}
	on, origin, err := EffectiveHardRules(r)
	if err != nil {
		t.Fatal(err)
	}
	if on {
		t.Fatal("hard rules must not run under the yolo posture")
	}
	if !strings.Contains(string(origin), HarnessPosture) || !strings.Contains(string(origin), PostureYolo) {
		t.Fatalf("origin = %q, want it to name harness.posture=yolo", origin)
	}

	if v, _ := r.Lookup(PolicyHardRules); v.Raw != "true" || v.Origin != flagreg.OriginDefault {
		t.Fatalf("policy.hard_rules.enabled = %+v, want it left where it was", v)
	}
}

func TestExplicitHardRulesBeatThePosture(t *testing.T) {
	r := testRegistry(t)
	if err := r.LoadConfig(map[string]string{
		HarnessPosture:  PostureYolo,
		PolicyHardRules: "true",
	}); err != nil {
		t.Fatal(err)
	}
	on, origin, err := EffectiveHardRules(r)
	if err != nil {
		t.Fatal(err)
	}
	if !on {
		t.Fatal("an explicit policy.hard_rules.enabled=true must survive the yolo posture")
	}
	if origin != flagreg.OriginConfig {
		t.Fatalf("origin = %q, want the layer that set the flag", origin)
	}

	r2 := testRegistry(t)
	if err := r2.LoadConfig(map[string]string{PolicyHardRules: "false"}); err != nil {
		t.Fatal(err)
	}
	if on, _, _ := EffectiveHardRules(r2); on {
		t.Fatal("policy.hard_rules.enabled=false must still turn the hard rules off on its own")
	}
}

func TestUnknownPostureLeavesHardRulesOn(t *testing.T) {
	r := flagreg.New()
	if err := r.Define(flagreg.Def{
		Key: HarnessPosture, Kind: flagreg.KindString, Default: "posture-from-the-future", Mutable: flagreg.HumanOnly,
	}, flagreg.Def{
		Key: PolicyHardRules, Kind: flagreg.KindBool, Default: "true", Mutable: flagreg.Startup, Safety: true,
	}); err != nil {
		t.Fatal(err)
	}
	if on, _, err := EffectiveHardRules(r); err != nil || !on {
		t.Fatalf("hard rules = %v (err %v), want them left on", on, err)
	}
}
