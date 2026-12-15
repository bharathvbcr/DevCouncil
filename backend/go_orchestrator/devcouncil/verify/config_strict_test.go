package verify

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
)

func TestVerificationSkippedFailsClosedOnUnknownModes(t *testing.T) {
	if verificationSkipped("enforced") {
		t.Fatal(`verificationSkipped("enforced") = true, want false`)
	}
	if verificationSkipped("yolo") {
		t.Fatal(`verificationSkipped("yolo") = true, want false`)
	}
	for _, off := range []string{"off", "false", "0", "no", "none", ""} {
		if !verificationSkipped(off) {
			t.Errorf("verificationSkipped(%q) = false, want true", off)
		}
	}
	if verificationSkippedWithOrigin("", "config") {
		t.Error(`verificationSkippedWithOrigin("", "config") = true, want false`)
	}
	if verificationSkippedWithOrigin("off", "invalid") {
		t.Error(`verificationSkippedWithOrigin("off", "invalid") = true, want false`)
	}
}

func TestAdvisoryModeBlocksOnInvalidEnvAllowBlockList(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	body := "gates:\n  mode: advisory\nverify:\n  env_allow:\n    - FOO\n"
	if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}

	envPolicy := LoadEnvPolicy(root)
	if envPolicy.Err == "" {
		t.Fatal("expected block-list verify.env_allow to produce an error")
	}

	for _, mode := range []string{"advisory", "warn"} {
		gaps, meta := Run(context.Background(), Input{
			GateMode:  mode,
			EnvPolicy: envPolicy,
		})
		mcp := ToMCP("TASK-ENV", gaps, meta)
		if mcp.Status != "blocked" || mcp.Passed {
			t.Fatalf("mode %q: status=%q passed=%v, want blocked/false", mode, mcp.Status, mcp.Passed)
		}
		found := false
		for _, g := range mcp.BlockingGaps {
			if g.GapType == VerifyEnvConfigInvalid && g.Blocking {
				found = true
			}
		}
		if !found {
			t.Fatalf("mode %q: missing blocking %s in %+v", mode, VerifyEnvConfigInvalid, mcp.BlockingGaps)
		}
	}
}

func TestLoadEnvPolicyRejectsUnknownVerifyKeys(t *testing.T) {
	cases := []struct {
		name    string
		body    string
		wantSub string
	}{
		{
			name:    "typo verify.env_allw",
			body:    "verify:\n  env_allw: [FOO]\n",
			wantSub: "verify.env_allw",
		},
		{
			name:    "nested verify.env_allow.item",
			body:    "verify:\n  env_allow:\n    item: FOO\n",
			wantSub: "verify.env_allow.item",
		},
		{
			name:    "scalar verify",
			body:    "verify: true\n",
			wantSub: "verify",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			dir := filepath.Join(root, ".devcouncil")
			if err := os.MkdirAll(dir, 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(tc.body), 0o644); err != nil {
				t.Fatal(err)
			}
			p := LoadEnvPolicy(root)
			if p.Err == "" {
				t.Fatalf("expected error for %s", tc.name)
			}
			if !strings.Contains(p.Err, tc.wantSub) {
				t.Errorf("error %q does not contain %q", p.Err, tc.wantSub)
			}
		})
	}
}

func TestLoadVerificationConfigParsesAndValidatesSchema(t *testing.T) {
	// Missing file -> defaults, no error.
	cfg := LoadVerificationConfig(t.TempDir())
	if cfg.Err != "" {
		t.Fatalf("missing config errored: %s", cfg.Err)
	}
	if cfg.DiffCoverage.Enforce || !cfg.DiffCoverage.ShouldMeasure() || cfg.DiffCoverage.MinRatio != 0.0 {
		t.Fatalf("unexpected defaults: %+v", cfg.DiffCoverage)
	}

	// Valid config with foreign namespaces -> parses cleanly.
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	valid := `execution:
  command_timeout: 2400
gates:
  mode: enforce
indexing:
  primary_languages:
    - go
integrations:
  warp:
    enabled: true
models:
  provider: openrouter
project:
  name: DevCouncil
verification:
  diff_coverage:
    enforce: true
    measure: true
    min_ratio: 0.8
  rigor:
    enabled: true
    coarse_acceptance_proof: hard
    effort_heuristics: hard
    stub_detection: always
    enforce_coverage_on_hard: true
    reviewer_required_on_hard: true
    acceptance_samples_on_hard: 3
    extra_repair_attempts_on_hard: 2
    min_added_lines_per_planned_file: 10
`
	if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(valid), 0o644); err != nil {
		t.Fatal(err)
	}
	cfg = LoadVerificationConfig(root)
	if cfg.Err != "" {
		t.Fatalf("valid config errored: %s", cfg.Err)
	}
	if !cfg.DiffCoverage.Enforce || !cfg.DiffCoverage.ShouldMeasure() || cfg.DiffCoverage.MinRatio != 0.8 {
		t.Errorf("DiffCoverage = %+v", cfg.DiffCoverage)
	}
	if !cfg.Rigor.IsEnabled() || cfg.Rigor.CoarseAcceptanceProof != "hard" || cfg.Rigor.StubDetection != "always" ||
		!cfg.Rigor.EnforceCoverageOnHard || !cfg.Rigor.ReviewerRequiredOnHard ||
		cfg.Rigor.AcceptanceSamplesOnHard != 3 || cfg.Rigor.ExtraRepairAttemptsOnHard != 2 ||
		cfg.Rigor.MinAddedLinesPerPlannedFile != 10 {
		t.Errorf("Rigor = %+v", cfg.Rigor)
	}
	if cfg.Execution.CommandTimeoutSeconds != 2400 {
		t.Errorf("CommandTimeoutSeconds = %d, want 2400", cfg.Execution.CommandTimeoutSeconds)
	}
}

func TestLoadVerificationConfigRejectsUnknownRetiredAndInvalidValues(t *testing.T) {
	cases := []struct {
		name    string
		body    string
		wantSub string
	}{
		{
			name:    "unknown verification key",
			body:    "verification:\n  diff_coverage:\n    enforse: true\n",
			wantSub: "verification.diff_coverage.enforse",
		},
		{
			name:    "retired execution.default_executor",
			body:    "execution:\n  default_executor: claude\n",
			wantSub: "execution.default_executor",
		},
		{
			name:    "retired execution.enforce_file_scope_pre_verify",
			body:    "execution:\n  enforce_file_scope_pre_verify: true\n",
			wantSub: "execution.enforce_file_scope_pre_verify",
		},
		{
			name:    "unknown execution key",
			body:    "execution:\n  mystery: 1\n",
			wantSub: "execution.mystery",
		},
		{
			name:    "min_ratio out of range",
			body:    "verification:\n  diff_coverage:\n    min_ratio: 1.5\n",
			wantSub: "min_ratio",
		},
		{
			name:    "invalid boolean",
			body:    "verification:\n  diff_coverage:\n    enforce: maybe\n",
			wantSub: "enforce",
		},
		{
			name:    "invalid rigor mode",
			body:    "verification:\n  rigor:\n    stub_detection: extreme\n",
			wantSub: "stub_detection",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			dir := filepath.Join(root, ".devcouncil")
			if err := os.MkdirAll(dir, 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(tc.body), 0o644); err != nil {
				t.Fatal(err)
			}
			cfg := LoadVerificationConfig(root)
			if cfg.Err == "" {
				t.Fatalf("expected error for %s", tc.name)
			}
			if !strings.Contains(cfg.Err, tc.wantSub) {
				t.Errorf("error %q does not contain %q", cfg.Err, tc.wantSub)
			}
		})
	}
}

func TestLoadVerificationConfigAcceptsShippedRepoConfig(t *testing.T) {
	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	var repoRoot string
	for dir := wd; ; {
		if _, err := os.Stat(filepath.Join(dir, ".devcouncil", "config.yaml")); err == nil {
			repoRoot = dir
			break
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			t.Skip("not running inside DevCouncil checkout")
		}
		dir = parent
	}
	cfg := LoadVerificationConfig(repoRoot)
	if cfg.Err != "" {
		t.Fatalf("shipped .devcouncil/config.yaml failed validation: %s", cfg.Err)
	}
}

func TestGapsFromCoverageEnforcesMinRatioAndHardDifficulty(t *testing.T) {
	zeroCov := dcverify.Coverage{
		Measured: true,
		Gaps: []dcverify.CoverageGap{
			{Path: "src/app.go", AddedLines: 10, UncoveredLines: []int{1, 2, 3, 4, 5, 6, 7, 8, 9, 10}},
		},
	}

	// Enforce=true, MinRatio=0.8 on 0% coverage -> blocking diff_not_exercised.
	gaps := gapsFromCoverage("T1", zeroCov, DiffCoverageConfig{Enforce: true, MinRatio: 0.8}, RigorConfig{}, "easy")
	if len(gaps) != 1 || gaps[0].GapType != "diff_not_exercised" || !gaps[0].Blocking {
		t.Fatalf("enforce=true min_ratio=0.8 on 0%% cov = %+v, want blocking diff_not_exercised", gaps)
	}
	if status, passed := StatusFromGaps(gaps, "enforce"); status != "blocked" || passed {
		t.Fatalf("StatusFromGaps = (%q, %v), want (blocked, false)", status, passed)
	}

	// Half-covered diff (50%) with MinRatio=0.5 -> non-blocking (meets threshold).
	halfCov := dcverify.Coverage{
		Measured: true,
		Gaps: []dcverify.CoverageGap{
			{Path: "src/app.go", AddedLines: 4, UncoveredLines: []int{2, 3}},
		},
	}
	gaps = gapsFromCoverage("T2", halfCov, DiffCoverageConfig{Enforce: true, MinRatio: 0.5}, RigorConfig{}, "easy")
	if len(gaps) != 1 || gaps[0].Blocking {
		t.Fatalf("50%% cov with min_ratio=0.5 = %+v, want non-blocking", gaps)
	}

	// EnforceCoverageOnHard=true on hard task -> blocking; on easy task -> non-blocking.
	gapsHard := gapsFromCoverage("T3", zeroCov, DiffCoverageConfig{Enforce: false, MinRatio: 0.8}, RigorConfig{EnforceCoverageOnHard: true}, "hard")
	if len(gapsHard) != 1 || !gapsHard[0].Blocking {
		t.Fatalf("hard task with enforce_coverage_on_hard=true = %+v, want blocking", gapsHard)
	}
	gapsEasy := gapsFromCoverage("T4", zeroCov, DiffCoverageConfig{Enforce: false, MinRatio: 0.8}, RigorConfig{EnforceCoverageOnHard: true}, "easy")
	if len(gapsEasy) != 1 || gapsEasy[0].Blocking {
		t.Fatalf("easy task with enforce=false = %+v, want non-blocking", gapsEasy)
	}
}

func TestLoadVerificationConfigDiffCoverageCommandAndContradictions(t *testing.T) {
	// Valid command + profile_path.
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	valid := `verification:
  diff_coverage:
    enforce: true
    measure: true
    min_ratio: 0.75
    command: "go test -coverprofile=cover.out ./..."
    profile_path: cover.out
`
	if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(valid), 0o644); err != nil {
		t.Fatal(err)
	}
	cfg := LoadVerificationConfig(root)
	if cfg.Err != "" {
		t.Fatalf("valid diff_coverage command+profile_path errored: %s", cfg.Err)
	}
	if cfg.DiffCoverage.Command != "go test -coverprofile=cover.out ./..." {
		t.Errorf("DiffCoverage.Command = %q, want %q", cfg.DiffCoverage.Command, "go test -coverprofile=cover.out ./...")
	}
	if cfg.DiffCoverage.ProfilePath != "cover.out" {
		t.Errorf("DiffCoverage.ProfilePath = %q, want %q", cfg.DiffCoverage.ProfilePath, "cover.out")
	}

	// Invalid / contradictory combinations must be rejected.
	cases := []struct {
		name    string
		body    string
		wantSub string
	}{
		{
			name:    "command without profile_path",
			body:    "verification:\n  diff_coverage:\n    command: \"go test -coverprofile=cover.out ./...\"\n",
			wantSub: "profile_path",
		},
		{
			name:    "measure false with diff_coverage.enforce true",
			body:    "verification:\n  diff_coverage:\n    measure: false\n    enforce: true\n",
			wantSub: "measure",
		},
		{
			name:    "measure false with rigor.enforce_coverage_on_hard true",
			body:    "verification:\n  diff_coverage:\n    measure: false\n  rigor:\n    enforce_coverage_on_hard: true\n",
			wantSub: "measure",
		},
		{
			name:    "profile_path escapes repo root",
			body:    "verification:\n  diff_coverage:\n    command: \"true\"\n    profile_path: \"../outside.out\"\n",
			wantSub: "profile_path",
		},
		{
			name:    "profile_path is absolute",
			body:    "verification:\n  diff_coverage:\n    command: \"true\"\n    profile_path: \"/tmp/cover.out\"\n",
			wantSub: "profile_path",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			r := t.TempDir()
			d := filepath.Join(r, ".devcouncil")
			if err := os.MkdirAll(d, 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(d, "config.yaml"), []byte(tc.body), 0o644); err != nil {
				t.Fatal(err)
			}
			c := LoadVerificationConfig(r)
			if c.Err == "" {
				t.Fatalf("expected error for %s", tc.name)
			}
			if !strings.Contains(c.Err, tc.wantSub) {
				t.Errorf("error %q does not contain %q", c.Err, tc.wantSub)
			}
		})
	}
}

func TestModeOffBlocksOnInvalidEnvOrVerificationConfig(t *testing.T) {
	t.Run("invalid verify.env_allow", func(t *testing.T) {
		root := t.TempDir()
		dir := filepath.Join(root, ".devcouncil")
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		body := "gates:\n  mode: off\nverify:\n  env_allow:\n    - FOO\n"
		if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
		envPolicy := LoadEnvPolicy(root)
		gaps, meta := Run(context.Background(), Input{
			GateMode:  "off",
			EnvPolicy: envPolicy,
		})
		mcp := ToMCP("TASK-ENV-OFF", gaps, meta)
		if mcp.Status != "blocked" || mcp.Passed {
			t.Fatalf("status=%q passed=%v, want blocked/false", mcp.Status, mcp.Passed)
		}
		found := false
		for _, g := range mcp.BlockingGaps {
			if g.GapType == VerifyEnvConfigInvalid && g.Blocking {
				found = true
			}
		}
		if !found {
			t.Fatalf("missing blocking %s in %+v", VerifyEnvConfigInvalid, mcp.BlockingGaps)
		}
	})

	t.Run("invalid verification key", func(t *testing.T) {
		root := t.TempDir()
		dir := filepath.Join(root, ".devcouncil")
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		body := "gates:\n  mode: off\nverification:\n  diff_coverage:\n    enforse: true\n"
		if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
		vcfg := LoadVerificationConfig(root)
		gaps, meta := Run(context.Background(), Input{
			GateMode:           "off",
			VerificationConfig: vcfg,
		})
		mcp := ToMCP("TASK-VCFG-OFF", gaps, meta)
		if mcp.Status != "blocked" || mcp.Passed {
			t.Fatalf("status=%q passed=%v, want blocked/false", mcp.Status, mcp.Passed)
		}
		found := false
		for _, g := range mcp.BlockingGaps {
			if g.GapType == VerificationConfigInvalid && g.Blocking {
				found = true
			}
		}
		if !found {
			t.Fatalf("missing blocking %s in %+v", VerificationConfigInvalid, mcp.BlockingGaps)
		}
	})
}
