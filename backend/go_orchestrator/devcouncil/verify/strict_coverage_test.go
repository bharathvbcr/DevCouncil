package verify

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

const sampleStrictDiff = `diff --git a/src/covered.go b/src/covered.go
--- a/src/covered.go
+++ b/src/covered.go
@@ -1,1 +1,4 @@
 package src
+func covered() int {
+	return 1
+}
diff --git a/src/missing.go b/src/missing.go
--- a/src/missing.go
+++ b/src/missing.go
@@ -1,1 +1,4 @@
 package src
+func missing() int {
+	return 2
+}
`

func writeSampleStrictFiles(t *testing.T, root string) {
	t.Helper()
	srcDir := filepath.Join(root, "src")
	if err := os.MkdirAll(srcDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(srcDir, "covered.go"), []byte("package src\nfunc covered() int {\n\treturn 1\n}\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(srcDir, "missing.go"), []byte("package src\nfunc missing() int {\n\treturn 2\n}\n"), 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestEnforcedCoverageWithoutProfileDegrades(t *testing.T) {
	root := t.TempDir()
	writeSampleStrictFiles(t, root)
	client := dcverify.New(testsupport.DCVerify(t), root)
	task := &store.Task{
		ID:            "COV-DEGRADE",
		ExpectedTests: []string{"true"},
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/covered.go", AllowedChange: dc.ChangeModify},
			{Path: "src/missing.go", AllowedChange: dc.ChangeModify},
		},
	}
	passCmd := func(string) CommandOutcome { return CommandOutcome{ExitCode: 0} }

	gaps, meta := Run(context.Background(), Input{
		Root:         root,
		Task:         task,
		GateMode:     "enforce",
		ChangedFiles: []string{"src/covered.go", "src/missing.go"},
		DiffContent:  sampleStrictDiff,
		Rigor:        client,
		RunCommand:   passCmd,
		VerificationConfig: VerificationConfig{
			DiffCoverage: DiffCoverageConfig{
				Enforce:    true,
				Measure:    true,
				MeasureSet: true,
			},
		},
	})
	status, passed, reasons := Verdict(gaps, meta)
	if status != "degraded" || passed {
		t.Fatalf("enforced coverage without profile must degrade: status=%q passed=%v reasons=%v gaps=%+v", status, passed, reasons, gaps)
	}
	if len(reasons) == 0 || !strings.Contains(strings.Join(reasons, " "), "coverage") {
		t.Fatalf("expected coverage degraded reason, got %v", reasons)
	}

	// Verify EnforceCoverageOnHard degrades on hard tasks but not on easy tasks.
	gapsHard, metaHard := Run(context.Background(), Input{
		Root:         root,
		Task:         task,
		Difficulty:   "hard",
		GateMode:     "enforce",
		ChangedFiles: []string{"src/covered.go", "src/missing.go"},
		DiffContent:  sampleStrictDiff,
		Rigor:        client,
		RunCommand:   passCmd,
		VerificationConfig: VerificationConfig{
			DiffCoverage: DiffCoverageConfig{Measure: true, MeasureSet: true},
			Rigor:        RigorConfig{Enabled: true, EnabledSet: true, EnforceCoverageOnHard: true},
		},
	})
	statusHard, passedHard, _ := Verdict(gapsHard, metaHard)
	if statusHard != "degraded" || passedHard {
		t.Fatalf("hard task with enforce_coverage_on_hard and no profile must degrade: status=%q passed=%v", statusHard, passedHard)
	}

	gapsEasy, metaEasy := Run(context.Background(), Input{
		Root:         root,
		Task:         task,
		Difficulty:   "easy",
		GateMode:     "enforce",
		ChangedFiles: []string{"src/covered.go", "src/missing.go"},
		DiffContent:  sampleStrictDiff,
		Rigor:        client,
		RunCommand:   passCmd,
		VerificationConfig: VerificationConfig{
			DiffCoverage: DiffCoverageConfig{Measure: true, MeasureSet: true},
			Rigor:        RigorConfig{Enabled: true, EnabledSet: true, EnforceCoverageOnHard: true},
		},
	})
	statusEasy, passedEasy, _ := Verdict(gapsEasy, metaEasy)
	if statusEasy != "verified" || !passedEasy {
		t.Fatalf("easy task with enforce_coverage_on_hard must remain verified: status=%q passed=%v", statusEasy, passedEasy)
	}
}

func TestEnforcedCoverageWithUnmeasuredExecutableFileBlocks(t *testing.T) {
	root := t.TempDir()
	writeSampleStrictFiles(t, root)
	profilePath := filepath.Join(root, "coverage.lcov")
	lcov := "SF:src/covered.go\nDA:2,1\nDA:3,1\nDA:4,1\nend_of_record\n"
	if err := os.WriteFile(profilePath, []byte(lcov), 0o600); err != nil {
		t.Fatal(err)
	}

	client := dcverify.New(testsupport.DCVerify(t), root)
	task := &store.Task{
		ID:            "COV-STRICT-BLOCK",
		ExpectedTests: []string{"true"},
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/covered.go", AllowedChange: dc.ChangeModify},
			{Path: "src/missing.go", AllowedChange: dc.ChangeModify},
		},
	}
	passCmd := func(string) CommandOutcome { return CommandOutcome{ExitCode: 0} }

	// Enforced run: unmeasured executable file must block.
	gaps, meta := Run(context.Background(), Input{
		Root:         root,
		Task:         task,
		GateMode:     "enforce",
		ChangedFiles: []string{"src/covered.go", "src/missing.go"},
		DiffContent:  sampleStrictDiff,
		Rigor:        client,
		RunCommand:   passCmd,
		CoveragePath: profilePath,
		VerificationConfig: VerificationConfig{
			DiffCoverage: DiffCoverageConfig{
				Enforce:    true,
				Measure:    true,
				MeasureSet: true,
			},
		},
	})
	status, passed, _ := Verdict(gaps, meta)
	if status != "blocked" || passed {
		t.Fatalf("enforced run with unmeasured executable file must block: status=%q passed=%v gaps=%+v", status, passed, gaps)
	}
	foundBlocking := false
	for _, g := range gaps {
		if g.GapType == "diff_not_exercised" && g.Blocking && g.File != nil && *g.File == "src/missing.go" {
			foundBlocking = true
		}
	}
	if !foundBlocking {
		t.Fatalf("expected blocking diff_not_exercised gap for src/missing.go, got %+v", gaps)
	}

	// Non-enforced run: preserves existing behavior (no blocking gap).
	gapsNonEnforced, metaNonEnforced := Run(context.Background(), Input{
		Root:         root,
		Task:         task,
		GateMode:     "enforce",
		ChangedFiles: []string{"src/covered.go", "src/missing.go"},
		DiffContent:  sampleStrictDiff,
		Rigor:        client,
		RunCommand:   passCmd,
		CoveragePath: profilePath,
		VerificationConfig: VerificationConfig{
			DiffCoverage: DiffCoverageConfig{
				Enforce:    false,
				Measure:    true,
				MeasureSet: true,
			},
		},
	})
	statusNonEnforced, passedNonEnforced, _ := Verdict(gapsNonEnforced, metaNonEnforced)
	if statusNonEnforced != "verified" || !passedNonEnforced {
		t.Fatalf("non-enforced run must remain verified: status=%q passed=%v gaps=%+v", statusNonEnforced, passedNonEnforced, gapsNonEnforced)
	}
}

func TestEnforcedCoverageSurfacesGoModWarnings(t *testing.T) {
	root := t.TempDir()
	writeSampleStrictFiles(t, root)
	// Malformed go.mod with no module directive.
	if err := os.WriteFile(filepath.Join(root, "go.mod"), []byte("go 1.22\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	profilePath := filepath.Join(root, "coverage.out")
	profile := "mode: set\ngithub.com/acme/repo/src/missing.go:2.1,4.2 1 1\n"
	if err := os.WriteFile(profilePath, []byte(profile), 0o600); err != nil {
		t.Fatal(err)
	}

	client := dcverify.New(testsupport.DCVerify(t), root)
	task := &store.Task{
		ID:            "COV-GOMOD-WARN",
		ExpectedTests: []string{"true"},
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/missing.go", AllowedChange: dc.ChangeModify},
		},
	}
	diff := `diff --git a/src/missing.go b/src/missing.go
--- a/src/missing.go
+++ b/src/missing.go
@@ -1,1 +1,4 @@
 package src
+func missing() int {
+	return 2
+}
`
	gaps, meta := Run(context.Background(), Input{
		Root:         root,
		Task:         task,
		GateMode:     "enforce",
		ChangedFiles: []string{"src/missing.go"},
		DiffContent:  diff,
		Rigor:        client,
		RunCommand:   func(string) CommandOutcome { return CommandOutcome{ExitCode: 0} },
		CoveragePath: profilePath,
		VerificationConfig: VerificationConfig{
			DiffCoverage: DiffCoverageConfig{
				Enforce:    true,
				Measure:    true,
				MeasureSet: true,
			},
		},
	})
	status, passed, _ := Verdict(gaps, meta)
	if status != "blocked" || passed {
		t.Fatalf("expected blocked verdict with malformed go.mod, got status=%q passed=%v", status, passed)
	}
	if !strings.Contains(meta.CoverageSkippedReason, "go.mod") {
		t.Fatalf("expected go.mod warning in CoverageSkippedReason, got %q", meta.CoverageSkippedReason)
	}
	foundWarningInEvidence := false
	for _, g := range gaps {
		if g.GapType == "diff_not_exercised" {
			for _, ev := range g.Evidence {
				if strings.Contains(ev, "go.mod") {
					foundWarningInEvidence = true
				}
			}
		}
	}
	if !foundWarningInEvidence {
		t.Fatalf("expected go.mod warning in diff_not_exercised evidence, got %+v", gaps)
	}
}

func TestProfilePathConfigValidationAndStaleness(t *testing.T) {
	// Valid repo-relative path.
	root := t.TempDir()
	dcDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dcDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dcDir, "config.yaml"), []byte(
		"verification:\n  diff_coverage:\n    enforce: true\n    profile_path: coverage/diff.lcov\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	cfg := LoadVerificationConfig(root)
	if cfg.Err != "" {
		t.Fatalf("expected valid config, got err=%q", cfg.Err)
	}
	if cfg.DiffCoverage.ProfilePath != "coverage/diff.lcov" {
		t.Fatalf("unexpected ProfilePath=%q", cfg.DiffCoverage.ProfilePath)
	}

	// Reject escaping or absolute profile_path.
	for _, bad := range []string{"../outside.lcov", "/tmp/outside.lcov", ""} {
		if err := os.WriteFile(filepath.Join(dcDir, "config.yaml"), []byte(
			"verification:\n  diff_coverage:\n    profile_path: "+bad+"\n",
		), 0o600); err != nil {
			t.Fatal(err)
		}
		badCfg := LoadVerificationConfig(root)
		if badCfg.Err == "" {
			t.Fatalf("expected error for invalid profile_path %q", bad)
		}
	}

	// Reject stale configured profile older than a changed working-tree file.
	srcDir := filepath.Join(root, "src")
	if err := os.MkdirAll(srcDir, 0o755); err != nil {
		t.Fatal(err)
	}
	srcFile := filepath.Join(srcDir, "covered.go")
	if err := os.WriteFile(srcFile, []byte("package src\nfunc covered() int {\n\treturn 1\n}\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	profDir := filepath.Join(root, "coverage")
	if err := os.MkdirAll(profDir, 0o755); err != nil {
		t.Fatal(err)
	}
	profFile := filepath.Join(profDir, "diff.lcov")
	if err := os.WriteFile(profFile, []byte("SF:src/covered.go\nDA:2,1\nDA:3,1\nDA:4,1\nend_of_record\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	oldTime := time.Now().Add(-10 * time.Second)
	if err := os.Chtimes(profFile, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}

	client := dcverify.New(testsupport.DCVerify(t), root)
	task := &store.Task{
		ID:            "COV-STALE",
		ExpectedTests: []string{"true"},
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/covered.go", AllowedChange: dc.ChangeModify},
		},
	}
	diff := `diff --git a/src/covered.go b/src/covered.go
--- a/src/covered.go
+++ b/src/covered.go
@@ -1,1 +1,4 @@
 package src
+func covered() int {
+	return 1
+}
`
	gaps, meta := Run(context.Background(), Input{
		Root:         root,
		Task:         task,
		GateMode:     "enforce",
		ChangedFiles: []string{"src/covered.go"},
		DiffContent:  diff,
		Rigor:        client,
		RunCommand:   func(string) CommandOutcome { return CommandOutcome{ExitCode: 0} },
		CoveragePath: profFile,
		VerificationConfig: VerificationConfig{
			DiffCoverage: DiffCoverageConfig{
				Enforce:     true,
				Measure:     true,
				MeasureSet:  true,
				ProfilePath: "coverage/diff.lcov",
			},
		},
	})
	status, passed, reasons := Verdict(gaps, meta)
	if status != "degraded" || passed {
		t.Fatalf("stale configured profile must degrade: status=%q passed=%v reasons=%v", status, passed, reasons)
	}
	if !strings.Contains(meta.CoverageSkippedReason, "stale") {
		t.Fatalf("expected stale reason, got %q", meta.CoverageSkippedReason)
	}
}

func TestConfiguredProfilePathUsedWhenCoveragePathEmpty(t *testing.T) {
	setupRepo := func(t *testing.T, lcov string, stale bool) (string, *dcverify.Client, *store.Task, string) {
		t.Helper()
		root := t.TempDir()
		srcDir := filepath.Join(root, "src")
		if err := os.MkdirAll(srcDir, 0o755); err != nil {
			t.Fatal(err)
		}
		srcFile := filepath.Join(srcDir, "covered.go")
		if err := os.WriteFile(srcFile, []byte("package src\nfunc covered() int {\n\treturn 1\n}\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		profDir := filepath.Join(root, "coverage")
		if err := os.MkdirAll(profDir, 0o755); err != nil {
			t.Fatal(err)
		}
		profFile := filepath.Join(profDir, "diff.lcov")
		if err := os.WriteFile(profFile, []byte(lcov), 0o600); err != nil {
			t.Fatal(err)
		}
		now := time.Now()
		if stale {
			oldTime := now.Add(-10 * time.Second)
			if err := os.Chtimes(profFile, oldTime, oldTime); err != nil {
				t.Fatal(err)
			}
		} else {
			srcTime := now.Add(-5 * time.Second)
			if err := os.Chtimes(srcFile, srcTime, srcTime); err != nil {
				t.Fatal(err)
			}
			if err := os.Chtimes(profFile, now, now); err != nil {
				t.Fatal(err)
			}
		}
		client := dcverify.New(testsupport.DCVerify(t), root)
		task := &store.Task{
			ID:            "COV-CONFIGURED",
			ExpectedTests: []string{"true"},
			PlannedFiles: []dc.PlannedFile{
				{Path: "src/covered.go", AllowedChange: dc.ChangeModify},
			},
		}
		diff := `diff --git a/src/covered.go b/src/covered.go
--- a/src/covered.go
+++ b/src/covered.go
@@ -1,1 +1,4 @@
 package src
+func covered() int {
+	return 1
+}
`
		return root, client, task, diff
	}

	t.Run("enforce false measures fresh 0% profile and reports non-blocking gap", func(t *testing.T) {
		root, client, task, diff := setupRepo(t, "SF:src/covered.go\nDA:2,0\nDA:3,0\nDA:4,0\nend_of_record\n", false)
		gaps, meta := Run(context.Background(), Input{
			Root:         root,
			Task:         task,
			GateMode:     "enforce",
			ChangedFiles: []string{"src/covered.go"},
			DiffContent:  diff,
			Rigor:        client,
			RunCommand:   func(string) CommandOutcome { return CommandOutcome{ExitCode: 0} },
			VerificationConfig: VerificationConfig{
				DiffCoverage: DiffCoverageConfig{
					Enforce:     false,
					Measure:     true,
					MeasureSet:  true,
					ProfilePath: "coverage/diff.lcov",
				},
			},
		})
		if !meta.CoverageMeasured {
			t.Fatalf("expected CoverageMeasured=true, got false (skippedReason=%q)", meta.CoverageSkippedReason)
		}
		status, passed, reasons := Verdict(gaps, meta)
		if status != "verified" || !passed {
			t.Fatalf("expected verified verdict with enforce=false, got status=%q passed=%v reasons=%v gaps=%+v", status, passed, reasons, gaps)
		}
		foundNonBlocking := false
		for _, g := range gaps {
			if g.GapType == "diff_not_exercised" && !g.Blocking && g.File != nil && *g.File == "src/covered.go" {
				foundNonBlocking = true
			}
		}
		if !foundNonBlocking {
			t.Fatalf("expected non-blocking diff_not_exercised gap for src/covered.go, got %+v", gaps)
		}
	})

	t.Run("enforce true verifies fresh 100% profile", func(t *testing.T) {
		root, client, task, diff := setupRepo(t, "SF:src/covered.go\nDA:2,1\nDA:3,1\nDA:4,1\nend_of_record\n", false)
		gaps, meta := Run(context.Background(), Input{
			Root:         root,
			Task:         task,
			GateMode:     "enforce",
			ChangedFiles: []string{"src/covered.go"},
			DiffContent:  diff,
			Rigor:        client,
			RunCommand:   func(string) CommandOutcome { return CommandOutcome{ExitCode: 0} },
			VerificationConfig: VerificationConfig{
				DiffCoverage: DiffCoverageConfig{
					Enforce:     true,
					Measure:     true,
					MeasureSet:  true,
					ProfilePath: "coverage/diff.lcov",
				},
			},
		})
		status, passed, reasons := Verdict(gaps, meta)
		if status != "verified" || !passed {
			t.Fatalf("expected verified verdict with fresh 100%% configured profile, got status=%q passed=%v reasons=%v gaps=%+v", status, passed, reasons, gaps)
		}
		if !meta.CoverageMeasured {
			t.Fatalf("expected CoverageMeasured=true, got false (skippedReason=%q)", meta.CoverageSkippedReason)
		}
	})

	t.Run("enforce true degrades on stale configured profile", func(t *testing.T) {
		root, client, task, diff := setupRepo(t, "SF:src/covered.go\nDA:2,1\nDA:3,1\nDA:4,1\nend_of_record\n", true)
		gaps, meta := Run(context.Background(), Input{
			Root:         root,
			Task:         task,
			GateMode:     "enforce",
			ChangedFiles: []string{"src/covered.go"},
			DiffContent:  diff,
			Rigor:        client,
			RunCommand:   func(string) CommandOutcome { return CommandOutcome{ExitCode: 0} },
			VerificationConfig: VerificationConfig{
				DiffCoverage: DiffCoverageConfig{
					Enforce:     true,
					Measure:     true,
					MeasureSet:  true,
					ProfilePath: "coverage/diff.lcov",
				},
			},
		})
		status, passed, reasons := Verdict(gaps, meta)
		if status != "degraded" || passed {
			t.Fatalf("stale configured profile must degrade: status=%q passed=%v reasons=%v", status, passed, reasons)
		}
		if meta.CoverageMeasured {
			t.Fatalf("expected CoverageMeasured=false for stale configured profile")
		}
		if !strings.Contains(meta.CoverageSkippedReason, "stale") {
			t.Fatalf("expected stale reason, got %q", meta.CoverageSkippedReason)
		}
	})
}
