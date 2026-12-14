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

// go test -list prints the names of the tests matching its pattern and runs
// none of them, yet exits 0. Such a run, in any spelling, proves nothing about
// the packages it names and must not attest them.
func TestCaptureCommandAttestationGoTestListAttestsNoPackage(t *testing.T) {
	const out = "TestSmoke\nTestSlow\nok  \texample.com/pkg/a\t0.002s\n"
	for _, cmd := range []string{
		"go test -list . ./pkg/a",
		"go test -list=. ./pkg/a",
		"go test --list . ./pkg/a",
		"go test --list=. ./pkg/a",
		"go test -test.list . ./pkg/a",
		"go test -test.list=. ./pkg/a",
		"go test --test.list=. ./pkg/a",
		"go test -v -list 'Test.*' ./pkg/a ./pkg/b",
		"go test -v -list='.' ./pkg/a",
		`go test -v "-list=." ./pkg/a`,
		"go test -v -list=' ' ./pkg/a",
		"go test -v ./pkg/a -list",
	} {
		t.Run(cmd, func(t *testing.T) {
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: cmd,
				Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
			}})
			for _, pkg := range []string{"pkg/a", "pkg/b", "."} {
				if got, ok := att.TargetStatus(pkg); ok && got.Status == TestTargetPassed {
					t.Fatalf("%q ran no test but recorded %s as passed: %+v", cmd, pkg, got)
				}
			}
		})
	}
}

// go test -list with an empty pattern lists nothing and runs the tests as
// usual (checked against go 1.27: `go test -v -list= .` and `-test.list=`
// print RUN and PASS lines). Such a run attests its package and the tests it
// reports, like a run without -list.
func TestCaptureCommandAttestationGoTestEmptyListPatternIsANormalRun(t *testing.T) {
	const out = "=== RUN   TestSmoke\n--- PASS: TestSmoke (0.00s)\nPASS\nok  \texample.com/pkg/a\t0.002s\n"
	for _, cmd := range []string{
		"go test -v -list= ./pkg/a",
		"go test -v -test.list= ./pkg/a",
		"go test -v --list= ./pkg/a",
		"go test -v --test.list= ./pkg/a",
		"go test -v -list='' ./pkg/a",
		"go test -v -list '' ./pkg/a",
		`go test -v -list "" ./pkg/a`,
		`go test -v "-list=" ./pkg/a`,
	} {
		t.Run(cmd, func(t *testing.T) {
			if goTestArgsList(runnerStageFields(cmd)[2:]) {
				t.Fatalf("%q has an empty -list pattern and runs its tests, but was read as listing-only", cmd)
			}
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: cmd,
				Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
			}})
			if got, ok := att.TargetStatus("TestSmoke"); !ok || got.Status != TestTargetPassed {
				t.Fatalf("%q node TestSmoke = %+v (ok=%v), want passed", cmd, got, ok)
			}
			if got, ok := att.TargetStatus("pkg/a"); !ok || got.Status != TestTargetPassed {
				t.Fatalf("%q package pkg/a = %+v (ok=%v), want passed", cmd, got, ok)
			}
		})
	}
}

// The separate value of -skip is a test name pattern, not a path target. -skip
// already marks the run as filtered, so a value shaped like a path is never
// attested and the package named after it is not attested whole.
func TestCaptureCommandAttestationGoTestSkipValueIsNotATarget(t *testing.T) {
	const out = "--- PASS: TestSmoke (0.00s)\nPASS\n"
	for _, cmd := range []string{
		"go test -v -skip TestSlow/sub ./pkg/a",
		"go test -v -test.skip pkg/b ./pkg/a",
	} {
		att := captureCommandAttestation("", "", []commandExecution{{
			Command: cmd,
			Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
		}})
		for _, target := range []string{"pkg/a", "pkg/b", "TestSlow/sub"} {
			if got, ok := att.TargetStatus(target); ok && got.Status == TestTargetPassed {
				t.Fatalf("%q recorded %s as passed: %+v", cmd, target, got)
			}
		}
		if got, ok := att.TargetStatus("TestSmoke"); !ok || got.Status != TestTargetPassed {
			t.Fatalf("%q node TestSmoke = %+v (ok=%v), want passed", cmd, got, ok)
		}
	}
}
