package verify

import "testing"

// The value of a flag that takes a separate argument (an ignored file, a
// coverage package, an argument passed through to the test binary) names
// something the runner did not run, so it must never be recorded as passed.
func TestCaptureCommandAttestationIgnoresRunnerFlagValues(t *testing.T) {
	cases := []struct {
		name, cmd, ran, notRan string
	}{
		{"pytest_ignore", "pytest tests/test_b.py --ignore tests/test_a.py", "tests/test_b.py", "tests/test_a.py"},
		{"pytest_ignore_glob", "pytest tests/test_b.py --ignore-glob tests/test_a.py", "tests/test_b.py", "tests/test_a.py"},
		{"pytest_rootdir", "pytest --rootdir tests/test_a.py tests/test_b.py", "tests/test_b.py", "tests/test_a.py"},
		{"pytest_plugin", "pytest -p tests/test_a.py tests/test_b.py", "tests/test_b.py", "tests/test_a.py"},
		{"go_coverpkg", "go test -coverpkg ./pkg/a ./pkg/b", "pkg/b", "pkg/a"},
		{"go_coverpkg_double_dash", "go test --coverpkg ./pkg/a ./pkg/b", "pkg/b", "pkg/a"},
		{"go_coverprofile", "go test -coverprofile pkg/a ./pkg/b", "pkg/b", "pkg/a"},
		{"go_args", "go test ./pkg/b -args ./pkg/a", "pkg/b", "pkg/a"},
		{"jest_exclude", "jest --testPathIgnorePatterns src/a.test.ts src/b.test.ts", "src/b.test.ts", "src/a.test.ts"},
		{"vitest_exclude", "vitest --exclude src/a.test.ts src/b.test.ts", "src/b.test.ts", "src/a.test.ts"},
		{"jest_config", "jest --config src/a.test.ts src/b.test.ts", "src/b.test.ts", "src/a.test.ts"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: tc.cmd,
				Outcome: CommandOutcome{ExitCode: 0},
			}})
			if got, ok := att.TargetStatus(tc.ran); !ok || got.Status != TestTargetPassed {
				t.Fatalf("%q: run target %s = %+v (ok=%v), want passed", tc.cmd, tc.ran, got, ok)
			}
			if got, ok := att.TargetStatus(tc.notRan); ok && got.Status == TestTargetPassed {
				t.Fatalf("%q recorded flag value %s as passed: %+v", tc.cmd, tc.notRan, got)
			}
		})
	}
}
