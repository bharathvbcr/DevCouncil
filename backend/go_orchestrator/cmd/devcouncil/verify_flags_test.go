package main

import (
	"fmt"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

// `--coverage` is what makes the diff∩coverage gate reachable at all from a
// shipped command: MCP's tool schema has no field for a path, so without this
// flag the gate would exist in the library and be callable by nothing.

func TestVerifyCoverageFlagNeedsAValue(t *testing.T) {
	stderr, restore := swapStderr(t)
	code := dispatch([]string{"verify", "TASK-1", "--coverage"})
	restore()

	if code != 2 {
		t.Fatalf("exit %d, want 2 for a flag with no value; stderr=%s", code, stderr.String())
	}
	// A flag that silently consumed nothing would leave coverage unmeasured
	// while the operator believed they had asked for it — the report would say
	// "coverage profile not supplied" for a run where one was.
	if !strings.Contains(stderr.String(), "--coverage") {
		t.Errorf("the refusal must name the flag: %q", stderr.String())
	}
}

func TestVerifyHelpNamesTheCoverageFlag(t *testing.T) {
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{"verify", "--help"})
	restoreErr()
	restoreOut()

	if code != 0 {
		t.Fatalf("exit %d, stderr=%s", code, stderr.String())
	}
	got := stdout.String() + stderr.String()
	if !strings.Contains(got, "--coverage") {
		t.Errorf("verify --help does not mention --coverage: %q", got)
	}
}

// TASK-P7-2: a sandbox that does not exist is refused as a
// usage error before a store is opened or a command runs. It used to be
// accepted and written onto the report as the sandbox the run used.
func TestVerifyRefusesASandboxItCannotProvide(t *testing.T) {
	for _, value := range []string{"docker", "nix", "bogus"} {
		stderr, restore := swapStderr(t)
		code := dispatch([]string{"verify", "TASK-1", "--sandbox", value})
		restore()

		if code != 2 {
			t.Fatalf("--sandbox %s: exit %d, want 2; stderr=%s", value, code, stderr.String())
		}
		if !strings.Contains(stderr.String(), value) {
			t.Errorf("--sandbox %s: the refusal must name the value: %q", value, stderr.String())
		}
	}
}

// The two usage texts used to disagree: the top-level usage advertised
// local|docker|nix while `verify -h` said local.
func TestVerifyUsageTextsAgreeOnTheSandbox(t *testing.T) {
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	dispatch([]string{"verify", "--help"})
	restoreErr()
	restoreOut()

	help := stdout.String() + stderr.String()
	const want = "[--sandbox local|readonly]"
	if !strings.Contains(help, want) {
		t.Errorf("verify --help does not say %s: %q", want, help)
	}

	topErr, restoreTop := swapStderr(t)
	usage()
	restoreTop()
	var top string
	for _, line := range strings.Split(topErr.String(), "\n") {
		if strings.Contains(line, "devcouncil verify ") {
			top = line
		}
	}
	if !strings.Contains(top, want) {
		t.Errorf("top-level usage line for verify does not say %s: %q", want, top)
	}
	for _, text := range []string{help, top} {
		if strings.Contains(text, "docker") || strings.Contains(text, "nix]") {
			t.Errorf("a usage text still advertises an isolation that does not exist")
		}
	}
}

// The mcp help said eight while the host served nine.
func TestMCPHelpCountsTheServedTools(t *testing.T) {
	code, out := cli(t, "mcp", "--help")
	want := fmt.Sprintf("All %d devcouncil_* MCP tools", len(devcouncil.ServedToolNames()))
	if code != 0 || !strings.Contains(out, want) {
		t.Errorf("mcp --help: exit %d, want %q in %q", code, want, out)
	}
}

// TestVerifyStillRefusesUnknownFlags is the positive control for the parser
// change: adding a case to that switch must not turn it into one that accepts
// anything. An unknown flag silently ignored is an operator who thinks they
// configured a run they did not.
func TestVerifyRefusesUnknownFlags(t *testing.T) {
	stderr, restore := swapStderr(t)
	code := dispatch([]string{"verify", "TASK-1", "--coverag"})
	restore()

	if code != 2 {
		t.Fatalf("exit %d, want 2 for an unknown flag; stderr=%s", code, stderr.String())
	}
	if !strings.Contains(stderr.String(), "unknown flag") {
		t.Errorf("stderr=%q", stderr.String())
	}
}

func completeEvidenceFlags() []string {
	return []string{
		"--evidence-contract", "c.json", "--evidence-bundle", "b.json", "--evidence-artifacts-root", "artifacts",
		"--expected-contract-sha256", strings.Repeat("a", 64), "--expected-capability-sha256", strings.Repeat("b", 64),
		"--expected-run-id", "run-1", "--expected-session-id", "sess-1", "--expected-epoch", "3",
	}
}

// The evidence flags go together. A partial set that ran anyway would report a
// proof other than the one the operator asked for.
func TestVerifyRefusesAnIncompleteEvidenceBundle(t *testing.T) {
	complete := completeEvidenceFlags()
	refused := map[string][]string{}
	for i := 0; i < len(complete); i += 2 {
		name := complete[i]
		without := append(append([]string{}, complete[:i]...), complete[i+2:]...)
		refused["without "+name] = append(without, "|"+name)
		refused["valueless "+name] = []string{name, "|" + name}
		// The next flag is not this one's value.
		refused["flag for a value "+name] = []string{name, "--json", "|" + name}
	}
	for _, epoch := range []string{"0", "-1", "x"} {
		args := completeEvidenceFlags()
		args[len(args)-1] = epoch
		refused["epoch "+epoch] = append(args, "|--expected-epoch")
	}
	for name, args := range refused {
		t.Run(name, func(t *testing.T) {
			want := strings.TrimPrefix(args[len(args)-1], "|")
			stderr, restore := swapStderr(t)
			code := dispatch(append([]string{"verify", "TASK-1"}, args[:len(args)-1]...))
			restore()
			if code != 2 || !strings.Contains(stderr.String(), want) {
				t.Errorf("exit %d, want 2 naming %s; stderr=%s", code, want, stderr.String())
			}
		})
	}
}

func TestVerifyEvidenceFlagsFillTheBundle(t *testing.T) {
	var flags verifyEvidenceFlags
	if bundle, err := flags.bundle(); bundle != nil || err != nil {
		t.Fatalf("no flags gave a bundle: %+v, %v", bundle, err)
	}
	args := completeEvidenceFlags()
	for i := 0; i < len(args); i += 2 {
		if !flags.known(args[i]) {
			t.Fatalf("%s is not an evidence flag", args[i])
		}
		flags.set(args[i], args[i+1])
	}
	got, err := flags.bundle()
	if err != nil {
		t.Fatal(err)
	}
	want := verify.EvidenceBundle{
		ContractPath: "c.json", BundlePath: "b.json", ArtifactsRoot: "artifacts",
		ExpectedContractSHA256: strings.Repeat("a", 64), ExpectedCapabilitySHA256: strings.Repeat("b", 64),
		ExpectedRunID: "run-1", ExpectedSessionID: "sess-1", ExpectedEpoch: 3,
	}
	if *got != want {
		t.Errorf("bundle = %+v, want %+v", *got, want)
	}
}

func TestVerifyUsageTextsNameTheEvidenceFlags(t *testing.T) {
	help, restore := swapStderr(t)
	dispatch([]string{"verify", "--help"})
	restore()
	top, restoreTop := swapStderr(t)
	usage()
	restoreTop()
	for _, name := range verifyEvidenceFlagNames {
		if !strings.Contains(help.String(), name) || !strings.Contains(top.String(), name) {
			t.Errorf("a usage text does not name %s", name)
		}
	}
}
