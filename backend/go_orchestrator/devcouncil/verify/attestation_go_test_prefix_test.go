package verify

import "testing"

// go test accepts every test flag with a test. prefix (go help testflag), so
// -test.run and -test.skip select a subset of tests exactly as -run and -skip
// do. A run filtered that way must not attest the whole package.
func TestCaptureCommandAttestationTreatsTestPrefixedGoFiltersAsFilters(t *testing.T) {
	const out = "--- PASS: TestSmoke (0.00s)\nPASS\n"
	for _, cmd := range []string{
		"go test -v -test.run=TestSmoke ./pkg/a",
		"go test -v -test.run TestSmoke ./pkg/a",
		"go test -v --test.run=TestSmoke ./pkg/a",
		"go test -v -test.skip=TestSlow ./pkg/a",
		"go test -v --test.skip TestSlow ./pkg/a",
	} {
		t.Run(cmd, func(t *testing.T) {
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: cmd,
				Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
			}})
			if got, ok := att.TargetStatus("TestSmoke"); !ok || got.Status != TestTargetPassed {
				t.Fatalf("node TestSmoke = %+v (ok=%v), want passed", got, ok)
			}
			if got, ok := att.TargetStatus("pkg/a"); ok && got.Status == TestTargetPassed {
				t.Fatalf("%q recorded whole package pkg/a as passed: %+v", cmd, got)
			}
		})
	}

	// A test.-prefixed flag that selects nothing keeps the package evidence.
	att := captureCommandAttestation("", "", []commandExecution{{
		Command: "go test -test.v ./pkg/a",
		Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
	}})
	if got, ok := att.TargetStatus("pkg/a"); !ok || got.Status != TestTargetPassed {
		t.Fatalf("unfiltered pkg/a = %+v (ok=%v), want passed", got, ok)
	}
}
