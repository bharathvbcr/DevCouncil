package main

import (
	"path/filepath"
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

func TestPRGateActionRejectsInvalidEnforcementFlags(t *testing.T) {
	validBase := strings.Repeat("1", 40)
	validHead := strings.Repeat("2", 40)
	repoDir := t.TempDir()

	baseArgs := func(extra ...string) []string {
		args := []string{
			"--mode", "enforce",
			"--repo", repoDir,
			"--base", validBase,
			"--head", validHead,
		}
		return append(args, extra...)
	}

	cases := []struct {
		name string
		args []string
		want string
	}{
		{name: "enforce-coverage yes", args: baseArgs("--enforce-coverage", "yes"), want: "enforce-coverage"},
		{name: "enforce-coverage 1", args: baseArgs("--enforce-coverage", "1"), want: "enforce-coverage"},
		{name: "enforce-coverage TRUE", args: baseArgs("--enforce-coverage", "TRUE"), want: "enforce-coverage"},
		{name: "enforce-coverage empty", args: baseArgs("--enforce-coverage", ""), want: "enforce-coverage"},
		{name: "strict-unattributed yes", args: baseArgs("--strict-unattributed", "yes"), want: "strict-unattributed"},
		{name: "strict-unattributed 0", args: baseArgs("--strict-unattributed", "0"), want: "strict-unattributed"},
		{name: "strict-unattributed FALSE", args: baseArgs("--strict-unattributed", "FALSE"), want: "strict-unattributed"},
		{name: "strict-unattributed empty", args: baseArgs("--strict-unattributed", ""), want: "strict-unattributed"},
		{name: "min-coverage-ratio negative", args: baseArgs("--min-coverage-ratio", "-0.1"), want: "min-coverage-ratio"},
		{name: "min-coverage-ratio above 1", args: baseArgs("--min-coverage-ratio", "1.5"), want: "min-coverage-ratio"},
		{name: "min-coverage-ratio NaN", args: baseArgs("--min-coverage-ratio", "NaN"), want: "min-coverage-ratio"},
		{name: "min-coverage-ratio Inf", args: baseArgs("--min-coverage-ratio", "Inf"), want: "min-coverage-ratio"},
		{name: "min-coverage-ratio +Inf", args: baseArgs("--min-coverage-ratio", "+Inf"), want: "min-coverage-ratio"},
		{name: "min-coverage-ratio -Inf", args: baseArgs("--min-coverage-ratio", "-Inf"), want: "min-coverage-ratio"},
		{name: "min-coverage-ratio non-numeric", args: baseArgs("--min-coverage-ratio", "abc"), want: "min-coverage-ratio"},
		{name: "min-coverage-ratio empty", args: baseArgs("--min-coverage-ratio", ""), want: "min-coverage-ratio"},
		{name: "full-suite-verified malformed", args: baseArgs("--full-suite-verified", "not-a-sha"), want: "full-suite-verified"},
		{name: "full-suite-verified short", args: baseArgs("--full-suite-verified", "1234567890"), want: "full-suite-verified"},
		{name: "full-suite-verified uppercase", args: baseArgs("--full-suite-verified", strings.Repeat("A", 40)), want: "full-suite-verified"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			stderr, restoreErr := swapStderr(t)
			code := runPRGateAction(tc.args)
			restoreErr()
			if code != prgate.ExitUsage {
				t.Fatalf("expected ExitUsage (%d), got %d\nstderr=%s", prgate.ExitUsage, code, stderr.String())
			}
			errOut := stderr.String()
			if !strings.Contains(errOut, "::error::") || !strings.Contains(errOut, tc.want) {
				t.Fatalf("expected workflow error mentioning %q on stderr, got: %s", tc.want, errOut)
			}
		})
	}
}

func TestPRGateActionModeOffSkipsFullSuiteVerifiedSHAValidation(t *testing.T) {
	repoDir := t.TempDir()
	outDir := t.TempDir()
	t.Setenv("GITHUB_OUTPUT", filepath.Join(t.TempDir(), "gh_out.txt"))
	t.Setenv("GITHUB_STEP_SUMMARY", "")

	_, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := runPRGateAction([]string{
		"--mode", "off",
		"--repo", repoDir,
		"--workspace", repoDir,
		"--out-dir", outDir,
		"--post-comment", "false",
		"--post-status", "false",
		"--full-suite-verified", "not-a-sha",
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitPass {
		t.Fatalf("expected mode=off to skip SHA validation and exit 0, got %d\nstderr=%s", code, stderr.String())
	}
}
