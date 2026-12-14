package verify

import "testing"

// vitest's --run means "run once" (no watch mode), not a test-name filter, so
// an explicit file it ran still proves that file.
func TestCaptureCommandAttestationVitestRunOnceIsNotAFilter(t *testing.T) {
	att := captureCommandAttestation("", "", []commandExecution{{
		Command: "vitest --run src/a.test.ts",
		Outcome: CommandOutcome{ExitCode: 0},
	}})
	if got, ok := att.TargetStatus("src/a.test.ts"); !ok || got.Status != TestTargetPassed {
		t.Fatalf("vitest --run src/a.test.ts = %+v (ok=%v), want passed", got, ok)
	}
	// go test -run still filters.
	att = captureCommandAttestation("", "", []commandExecution{{
		Command: "go test --run TestOne ./pkg/a",
		Outcome: CommandOutcome{ExitCode: 0},
	}})
	if got, ok := att.TargetStatus("pkg/a"); ok && got.Status == TestTargetPassed {
		t.Fatalf("go test --run recorded pkg/a as passed: %+v", got)
	}
	// A single-dash -run behind a package-script wrapper (the script may be
	// go test) still filters, so the package is not proven.
	att = captureCommandAttestation("", "", []commandExecution{{
		Command: "npm test -- -run TestOne ./pkg/a",
		Outcome: CommandOutcome{ExitCode: 0},
	}})
	if got, ok := att.TargetStatus("pkg/a"); ok && got.Status == TestTargetPassed {
		t.Fatalf("npm test -- -run recorded pkg/a as passed: %+v", got)
	}
}
