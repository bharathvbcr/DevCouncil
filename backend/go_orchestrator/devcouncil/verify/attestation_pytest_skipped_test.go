package verify

import "testing"

// A pytest file named on the command line is attested as passed only when the
// runner output shows a passed node for it. A file whose tests were all
// skipped proves nothing about the criterion mapped to it.
func TestCaptureCommandAttestationDoesNotPassAllSkippedPytestFile(t *testing.T) {
	cases := []struct {
		name, cmd, stdout string
		wantA             TestTargetStatus // "" means not attested at all
		wantB             TestTargetStatus
	}{
		{
			name:   "verbose_one_file_all_skipped",
			cmd:    "pytest -v tests/test_a.py tests/test_b.py",
			stdout: "tests/test_a.py::test_one PASSED\ntests/test_b.py::test_two SKIPPED\n==== 1 passed, 1 skipped in 0.01s ====\n",
			wantA:  TestTargetPassed,
			wantB:  TestTargetSkipped,
		},
		{
			name:   "verbose_file_with_no_nodes",
			cmd:    "pytest -v tests/test_a.py tests/test_b.py",
			stdout: "tests/test_a.py::test_one PASSED\n==== 1 passed in 0.01s ====\n",
			wantA:  TestTargetPassed,
			wantB:  "",
		},
		{
			name:   "quiet_summary_only_skips",
			cmd:    "pytest tests/test_b.py",
			stdout: "s\n==== 1 skipped in 0.01s ====\n",
			wantA:  "",
			wantB:  TestTargetSkipped,
		},
		{
			// The mixed rule (some passed, some skipped) is unchanged: passed.
			name:   "verbose_mixed_file_stays_passed",
			cmd:    "pytest -v tests/test_b.py",
			stdout: "tests/test_b.py::test_one PASSED\ntests/test_b.py::test_two SKIPPED\n==== 1 passed, 1 skipped in 0.01s ====\n",
			wantA:  "",
			wantB:  TestTargetPassed,
		},
		{
			name:   "quiet_summary_with_passes_unchanged",
			cmd:    "pytest tests/test_b.py",
			stdout: ".s\n==== 1 passed, 1 skipped in 0.01s ====\n",
			wantA:  "",
			wantB:  TestTargetPassed,
		},
		{
			// A quiet run over several files cannot say which file the skips
			// came from, so no file is attested from its summary.
			name:   "quiet_multi_file_summary_with_skips",
			cmd:    "pytest tests/test_a.py tests/test_b.py",
			stdout: ".s\n==== 1 passed, 1 skipped in 0.01s ====\n",
			wantA:  "",
			wantB:  "",
		},
		{
			// Nor from a pass-only summary: one file may have run no test
			// while the other's passes made pytest exit 0.
			name:   "quiet_multi_file_summary_all_passed",
			cmd:    "pytest tests/test_a.py tests/test_b.py",
			stdout: "..\n==== 2 passed in 0.01s ====\n",
			wantA:  "",
			wantB:  "",
		},
		{
			name:   "quiet_multi_file_one_file_ran_nothing",
			cmd:    "pytest -q tests/test_a.py tests/test_b.py",
			stdout: ".\n1 passed in 0.01s\n",
			wantA:  "",
			wantB:  "",
		},
		{
			name:   "quiet_single_file_summary_all_passed_unchanged",
			cmd:    "pytest -q tests/test_b.py",
			stdout: ".\n1 passed in 0.01s\n",
			wantA:  "",
			wantB:  TestTargetPassed,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: tc.cmd,
				Outcome: CommandOutcome{ExitCode: 0, Stdout: tc.stdout},
			}})
			if got, ok := att.TargetStatus(tc.cmd); !ok || got.Status != TestTargetPassed {
				t.Fatalf("command entry = %+v (ok=%v), want passed", got, ok)
			}
			for target, want := range map[string]TestTargetStatus{"tests/test_a.py": tc.wantA, "tests/test_b.py": tc.wantB} {
				got, ok := att.TargetStatus(target)
				if want == "" {
					if ok {
						t.Fatalf("%s = %+v, want not attested", target, got)
					}
					continue
				}
				if !ok || got.Status != want {
					t.Fatalf("%s = %+v (ok=%v), want %s", target, got, ok, want)
				}
			}
		})
	}
}
