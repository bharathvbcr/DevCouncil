package flags

import (
	"reflect"
	"sort"
	"testing"

	"github.com/bharathvbcr/flagreg"
)

func testRegistry(t *testing.T) *flagreg.Registry {
	t.Helper()
	r := flagreg.New(flagreg.WithEnvPrefix(EnvPrefix))
	if err := DefineGateFlags(r); err != nil {
		t.Fatal(err)
	}
	return r
}

func TestDevCouncilDefinesExactlyItsTwelveGateFlags(t *testing.T) {
	r := testRegistry(t)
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
	sort.Strings(want)
	got := r.Keys()
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("defined keys = %v (len %d), want %v (len %d)", got, len(got), want, len(want))
	}
}

func TestNewGateRegistryReadsEnvWithPrefix(t *testing.T) {
	t.Setenv(EnvKey(PolicyHardRules), "false")
	r, err := NewGateRegistry("")
	if err != nil {
		t.Fatal(err)
	}
	on, origin, err := EffectiveHardRules(r)
	if err != nil {
		t.Fatal(err)
	}
	if on || origin != flagreg.OriginEnv {
		t.Fatalf("EffectiveHardRules = (%v, %q), want (false, env)", on, origin)
	}
}
