package main

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestPRGateRejectsInvalidMinCoverageRatio(t *testing.T) {
	for _, bad := range []string{"-0.1", "1.5", "NaN"} {
		code := runPRGate([]string{
			"--base", "1111111111111111111111111111111111111111",
			"--enforce-coverage",
			"--min-coverage-ratio", bad,
		})
		if code != prgate.ExitUsage {
			t.Fatalf("expected ExitUsage (%d) for --min-coverage-ratio=%s, got %d", prgate.ExitUsage, bad, code)
		}
	}
}

func TestParseEnforceCoverageTriState(t *testing.T) {
	cases := []struct {
		name         string
		raw          string
		mode         string
		coveragePath string
		want         bool
		wantErr      bool
	}{
		{name: "auto enforce with coverage", raw: "auto", mode: "enforce", coveragePath: "coverage.out", want: true},
		{name: "auto enforce without coverage", raw: "auto", mode: "enforce", coveragePath: "", want: false},
		{name: "auto enforce whitespace coverage", raw: "auto", mode: "enforce", coveragePath: "   ", want: false},
		{name: "auto advisory with coverage", raw: "auto", mode: "advisory", coveragePath: "coverage.out", want: false},
		{name: "auto off with coverage", raw: "auto", mode: "off", coveragePath: "coverage.out", want: false},
		{name: "true enforce without coverage", raw: "true", mode: "enforce", coveragePath: "", want: true},
		{name: "true advisory without coverage", raw: "true", mode: "advisory", coveragePath: "", want: true},
		{name: "false enforce with coverage", raw: "false", mode: "enforce", coveragePath: "coverage.out", want: false},
		{name: "false advisory with coverage", raw: "false", mode: "advisory", coveragePath: "coverage.out", want: false},
		{name: "invalid empty", raw: "", mode: "enforce", coveragePath: "coverage.out", wantErr: true},
		{name: "invalid yes", raw: "yes", mode: "enforce", coveragePath: "coverage.out", wantErr: true},
		{name: "invalid uppercase AUTO", raw: "AUTO", mode: "enforce", coveragePath: "coverage.out", wantErr: true},
		{name: "invalid numeric 1", raw: "1", mode: "enforce", coveragePath: "coverage.out", wantErr: true},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := parseEnforceCoverage(tc.raw, tc.mode, tc.coveragePath)
			if tc.wantErr {
				if err == nil {
					t.Fatalf("expected error for raw=%q, got %v", tc.raw, got)
				}
				return
			}
			if err != nil {
				t.Fatalf("unexpected error for raw=%q: %v", tc.raw, err)
			}
			if got != tc.want {
				t.Fatalf("parseEnforceCoverage(%q, %q, %q) = %v, want %v", tc.raw, tc.mode, tc.coveragePath, got, tc.want)
			}
		})
	}
}

func TestPRGateActionRejectsInvalidCoverageAndParityFlags(t *testing.T) {
	base := "1111111111111111111111111111111111111111"
	head := "2222222222222222222222222222222222222222"
	repo := t.TempDir()

	runWith := func(extra ...string) (int, string) {
		args := []string{
			"--mode", "enforce",
			"--repo", repo,
			"--base", base,
			"--head", head,
		}
		args = append(args, extra...)
		stderr, restoreErr := swapStderr(t)
		code := runPRGateAction(args)
		restoreErr()
		return code, stderr.String()
	}

	for _, bad := range []string{"", "yes", "1", "AUTO", "True"} {
		code, errOut := runWith("--enforce-coverage", bad)
		if code != prgate.ExitUsage {
			t.Fatalf("--enforce-coverage=%q: exit=%d, want %d (stderr=%s)", bad, code, prgate.ExitUsage, errOut)
		}
		if !strings.Contains(errOut, "::error::") {
			t.Fatalf("--enforce-coverage=%q: expected workflow error annotation, got %q", bad, errOut)
		}
	}

	for _, bad := range []string{"", "-0.1", "1.5", "NaN", "Inf", "-Inf", "abc"} {
		code, errOut := runWith("--min-coverage-ratio", bad)
		if code != prgate.ExitUsage {
			t.Fatalf("--min-coverage-ratio=%q: exit=%d, want %d (stderr=%s)", bad, code, prgate.ExitUsage, errOut)
		}
		if !strings.Contains(errOut, "::error::") {
			t.Fatalf("--min-coverage-ratio=%q: expected workflow error annotation, got %q", bad, errOut)
		}
	}

	for _, bad := range []string{"", "yes", "1", "TRUE"} {
		code, errOut := runWith("--strict-unattributed", bad)
		if code != prgate.ExitUsage {
			t.Fatalf("--strict-unattributed=%q: exit=%d, want %d (stderr=%s)", bad, code, prgate.ExitUsage, errOut)
		}
		if !strings.Contains(errOut, "::error::") {
			t.Fatalf("--strict-unattributed=%q: expected workflow error annotation, got %q", bad, errOut)
		}
	}

	for _, bad := range []string{"not-a-sha", "1234", strings.Repeat("A", 40)} {
		code, errOut := runWith("--full-suite-verified", bad)
		if code != prgate.ExitUsage {
			t.Fatalf("--full-suite-verified=%q: exit=%d, want %d (stderr=%s)", bad, code, prgate.ExitUsage, errOut)
		}
		if !strings.Contains(errOut, "::error::") {
			t.Fatalf("--full-suite-verified=%q: expected workflow error annotation, got %q", bad, errOut)
		}
	}

	// In advisory mode, invalid --enforce-coverage and --full-suite-verified still exit 64.
	stderrAdv, restoreAdv := swapStderr(t)
	codeAdv := runPRGateAction([]string{
		"--mode", "advisory",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--enforce-coverage", "bogus",
	})
	restoreAdv()
	if codeAdv != prgate.ExitUsage || !strings.Contains(stderrAdv.String(), "::error::") {
		t.Fatalf("advisory invalid --enforce-coverage: exit=%d stderr=%q", codeAdv, stderrAdv.String())
	}

	// In off mode, non-SHA --full-suite-verified is not rejected (matches base/head off-mode handling).
	t.Setenv("GITHUB_OUTPUT", "")
	t.Setenv("GITHUB_STEP_SUMMARY", "")
	_, restoreOffOut := swapStdout(t)
	stderrOff, restoreOffErr := swapStderr(t)
	codeOff := runPRGateAction([]string{
		"--mode", "off",
		"--repo", repo,
		"--out-dir", t.TempDir(),
		"--full-suite-verified", "not-a-sha",
	})
	restoreOffErr()
	restoreOffOut()
	if codeOff != prgate.ExitPass {
		t.Fatalf("mode=off with non-SHA --full-suite-verified: exit=%d want 0 (stderr=%s)", codeOff, stderrOff.String())
	}
}
