package flags

import (
	"slices"
	"strings"
	"testing"
)

// TestDevCouncilCatalogDefinesOnlyGatePolicyAndGrantsKeys pins the boundary
// between DevCouncil's shared gate/policy/grants catalog and caller-owned
// runtime catalogs.
func TestDevCouncilCatalogDefinesOnlyGatePolicyAndGrantsKeys(t *testing.T) {
	reg := New()
	if err := DefineHarnessFlags(reg); err != nil {
		t.Fatal(err)
	}

	want := []string{
		GrantsAgentCommands,
		GrantsAgentEnabled,
		GrantsAgentMaxTTL,
		GrantsEnabled,
		GrantsHumanMaxTTL,
		GrantsRequireReason,
		HarnessPosture,
		PolicyCommandMode,
		PolicyFileMode,
		PolicyHardRules,
		PolicyNeighborScope,
		PolicyScopeSameDir,
	}
	got := reg.Keys()
	if !slices.Equal(got, want) {
		t.Fatalf("DefineHarnessFlags keys = %v (len %d), want %v (len %d)", got, len(got), want, len(want))
	}
}

// TestIntBoundsRejectOutOfRangeValues verifies that Def.Min and Def.Max reject
// out-of-range values across LoadConfig without silently clamping or mutating
// the registry.
func TestIntBoundsRejectOutOfRangeValues(t *testing.T) {
	for _, tc := range []struct {
		name, key, value string
	}{
		{"fanout past the ceiling", "probe.fanout", "100000"},
		{"fanout below one", "probe.fanout", "0"},
		{"fanout negative", "probe.fanout", "-1"},
		{"depth past the ceiling", "probe.depth", "99"},
		{"depth negative", "probe.depth", "-1"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			reg := New()
			if err := reg.Define(
				Def{Key: "probe.fanout", Kind: KindInt, Default: "8", Min: 1, Max: 32, Mutable: HumanOnly},
				Def{Key: "probe.depth", Kind: KindInt, Default: "2", Min: 0, Max: 8, Mutable: HumanOnly},
			); err != nil {
				t.Fatal(err)
			}
			err := reg.LoadConfig(map[string]string{tc.key: tc.value})
			if err == nil {
				v, _ := reg.Lookup(tc.key)
				t.Fatalf("%s = %q was accepted (now %q); an out-of-range bound must be refused", tc.key, tc.value, v.Raw)
			}
			for _, want := range []string{tc.key, tc.value} {
				if !strings.Contains(err.Error(), want) {
					t.Errorf("error = %v, want it to mention %q", err, want)
				}
			}
			if v, _ := reg.Lookup(tc.key); v.Origin != OriginDefault {
				t.Errorf("%s = %q (%s) after a refused load", tc.key, v.Raw, v.Origin)
			}
		})
	}

	// Legal ends of both ranges load cleanly.
	reg := New()
	if err := reg.Define(
		Def{Key: "probe.fanout", Kind: KindInt, Default: "8", Min: 1, Max: 32, Mutable: HumanOnly},
		Def{Key: "probe.depth", Kind: KindInt, Default: "2", Min: 0, Max: 8, Mutable: HumanOnly},
	); err != nil {
		t.Fatal(err)
	}
	if err := reg.LoadConfig(map[string]string{
		"probe.fanout": "32",
		"probe.depth":  "0",
	}); err != nil {
		t.Fatalf("the legal ends of the ranges were refused: %v", err)
	}
}

// TestBoundsOnlyBindWhereTheyAreDeclared holds the other edge: the range check
// runs for a flag that declares a ceiling and for no other. A bound declared on
// anything but an int is refused at Define.
func TestBoundsOnlyBindWhereTheyAreDeclared(t *testing.T) {
	reg := New()
	if err := reg.Define(Def{Key: "probe.unbounded", Kind: KindInt, Default: "0", Mutable: HumanOnly}); err != nil {
		t.Fatal(err)
	}
	if err := reg.LoadConfig(map[string]string{"probe.unbounded": "-9223372036854775808"}); err != nil {
		t.Errorf("an unbounded int flag rejected a value: %v", err)
	}

	for _, d := range []Def{
		{Key: "probe.string.bounded", Kind: KindString, Mutable: HumanOnly, Max: 4},
		{Key: "probe.empty.range", Kind: KindInt, Default: "1", Mutable: HumanOnly, Min: 9, Max: 4},
		{Key: "probe.default.outside", Kind: KindInt, Default: "50", Mutable: HumanOnly, Min: 1, Max: 4},
	} {
		if err := New().Define(d); err == nil {
			t.Errorf("%s was defined; a bound that cannot bind must fail at boot", d.Key)
		}
	}
}
