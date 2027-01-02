package verify

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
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
	if cfg.Rigor.StubDetection != "always" {
		t.Fatalf("default StubDetection = %q, want always", cfg.Rigor.StubDetection)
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
	if !cfg.Rigor.IsEnabled() || cfg.Rigor.CoarseAcceptanceProof != "hard" || cfg.Rigor.EffortHeuristics != "hard" ||
		cfg.Rigor.StubDetection != "always" || !cfg.Rigor.EnforceCoverageOnHard || !cfg.Rigor.ReviewerRequiredOnHard ||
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

func TestRigorEnabledFalseSuppressesConfigurableChecksKeepsHardSafety(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	cfgBody := `verification:
  diff_coverage:
    enforce: false
    measure: true
    min_ratio: 0.8
  rigor:
    enabled: false
    enforce_coverage_on_hard: true
`
	if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(cfgBody), 0o644); err != nil {
		t.Fatal(err)
	}
	cfg := LoadVerificationConfig(root)
	if cfg.Err != "" {
		t.Fatalf("unexpected config error: %s", cfg.Err)
	}
	if cfg.Rigor.IsEnabled() {
		t.Fatal("expected cfg.Rigor.IsEnabled() == false")
	}

	profile := filepath.Join(t.TempDir(), "lcov.info")
	lcov := "SF:src/handler.rs\nDA:1,1\nDA:2,0\nDA:3,0\nDA:4,1\nend_of_record\n"
	if err := os.WriteFile(profile, []byte(lcov), 0o600); err != nil {
		t.Fatal(err)
	}

	const cleanUncoveredDiff = `diff --git a/src/handler.rs b/src/handler.rs
--- a/src/handler.rs
+++ b/src/handler.rs
@@ -1,0 +1,4 @@
+pub fn add(a: i32, b: i32) -> i32 {
+    let sum = a + b;
+    sum
+}
`
	in := Input{
		Task: &store.Task{
			ID:           "TASK-RIGOR-DISABLED",
			Difficulty:   "hard",
			PlannedFiles: []dc.PlannedFile{{Path: "src/handler.rs", AllowedChange: dc.ChangeModify}},
		},
		GateMode:           "enforce",
		Difficulty:         "hard",
		ChangedFiles:       []string{"src/handler.rs"},
		DiffContent:        cleanUncoveredDiff,
		WorkPresent:        true,
		VerificationConfig: cfg,
		CoveragePath:       profile,
		Rigor:              dcverify.New(testsupport.DCVerify(t), t.TempDir()),
		Commands:           []string{"go test ./..."},
		RunCommand: func(string) CommandOutcome {
			return CommandOutcome{ExitCode: 0, Stdout: "ok  \texample.com/p\t0.01s\n", OutputCaptured: true}
		},
	}

	gaps, meta := Run(context.Background(), in)
	res := ToMCP("TASK-RIGOR-DISABLED", gaps, meta)

	// Coverage enforcement must not block when verification.rigor.enabled is false.
	var sawCov bool
	for _, g := range gaps {
		if g.GapType == "diff_not_exercised" {
			sawCov = true
			if g.Blocking {
				t.Fatalf("diff_not_exercised blocked despite verification.rigor.enabled=false: %+v", g)
			}
		}
	}
	if !sawCov {
		t.Fatalf("expected non-blocking diff_not_exercised gap, got %+v", gaps)
	}

	// Hard-safety dcverify scans must still have executed.
	for _, gate := range []string{dcverify.GateSecretScan, dcverify.GateStubDetection} {
		found := false
		for _, applied := range res.RigorApplied {
			if applied == gate {
				found = true
				break
			}
		}
		if !found {
			t.Errorf("hard-safety gate %q missing from RigorApplied=%v", gate, res.RigorApplied)
		}
	}

	// Suppressing configurable rigor checks must record a degraded reason.
	if res.Status != "degraded" || res.Passed {
		t.Fatalf("expected degraded verdict when rigor.enabled=false, got status=%q passed=%v reasons=%v",
			res.Status, res.Passed, res.DegradedReasons)
	}
	sawDisabledReason := false
	for _, r := range res.DegradedReasons {
		if strings.Contains(r, "verification.rigor.enabled: false") {
			sawDisabledReason = true
			break
		}
	}
	if !sawDisabledReason {
		t.Fatalf("expected degraded reason mentioning verification.rigor.enabled: false, got %v", res.DegradedReasons)
	}

	// Hard-safety stub detection must still block even with verification.rigor.enabled=false.
	inWithStub := in
	inWithStub.DiffContent = `diff --git a/src/handler.rs b/src/handler.rs
--- a/src/handler.rs
+++ b/src/handler.rs
@@ -1,0 +1,3 @@
+pub fn add(a: i32, b: i32) -> i32 {
+    todo!()
+}
`
	stubGaps, stubMeta := Run(context.Background(), inWithStub)
	stubRes := ToMCP("TASK-RIGOR-DISABLED", stubGaps, stubMeta)
	if stubRes.Status != "blocked" || stubRes.Passed {
		t.Fatalf("stub_detection must still block when rigor.enabled=false, got status=%q passed=%v", stubRes.Status, stubRes.Passed)
	}
}

func TestLoadVerificationConfigRejectsRetiredAndDisablingRigorKeys(t *testing.T) {
	cases := []struct {
		name     string
		body     string
		wantKey  string
		wantLine string
	}{
		{
			name:     "retired acceptance_samples_on_hard",
			body:     "verification:\n  rigor:\n    acceptance_samples_on_hard: 2\n",
			wantKey:  "verification.rigor.acceptance_samples_on_hard",
			wantLine: "line 3",
		},
		{
			name:     "retired extra_repair_attempts_on_hard",
			body:     "verification:\n  rigor:\n    extra_repair_attempts_on_hard: 1\n",
			wantKey:  "verification.rigor.extra_repair_attempts_on_hard",
			wantLine: "line 3",
		},
		{
			name:     "disabling stub_detection off",
			body:     "verification:\n  rigor:\n    stub_detection: off\n",
			wantKey:  "verification.rigor.stub_detection",
			wantLine: ":3:",
		},
		{
			name:     "disabling stub_detection never",
			body:     "verification:\n  rigor:\n    stub_detection: never\n",
			wantKey:  "verification.rigor.stub_detection",
			wantLine: ":3:",
		},
		{
			name:     "unsupported stub_detection hard",
			body:     "verification:\n  rigor:\n    stub_detection: hard\n",
			wantKey:  "verification.rigor.stub_detection",
			wantLine: ":3:",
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
				t.Fatalf("expected non-empty VerificationConfig.Err for %s", tc.name)
			}
			if !strings.Contains(cfg.Err, tc.wantKey) {
				t.Errorf("Err %q does not name key %q", cfg.Err, tc.wantKey)
			}
			if !strings.Contains(cfg.Err, tc.wantLine) {
				t.Errorf("Err %q does not name line %q", cfg.Err, tc.wantLine)
			}

			for _, mode := range []string{"enforce", "advisory"} {
				gaps, meta := Run(context.Background(), Input{
					GateMode:           mode,
					VerificationConfig: cfg,
				})
				mcp := ToMCP("TASK-RIGOR-CFG", gaps, meta)
				if mcp.Status != "blocked" || mcp.Passed {
					t.Fatalf("mode %q: status=%q passed=%v, want blocked/false", mode, mcp.Status, mcp.Passed)
				}
				found := false
				for _, g := range mcp.BlockingGaps {
					if g.GapType == VerificationConfigInvalid && g.Blocking {
						found = true
						break
					}
				}
				if !found {
					t.Fatalf("mode %q: missing blocking %s in %+v", mode, VerificationConfigInvalid, mcp.BlockingGaps)
				}
			}
		})
	}
}
