package prgate

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestPRGateEnforceCoverageFailClosed(t *testing.T) {
	root := t.TempDir()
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
	diff := `diff --git a/src/covered.go b/src/covered.go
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
	state := verify.RangeState{
		BaseSHA: "1111111111111111111111111111111111111111",
		HeadSHA: "2222222222222222222222222222222222222222",
		Changed: []string{"src/covered.go", "src/missing.go"},
		Diff:    diff,
	}
	blast := &devmap.Blast{
		Change:   state.BaseSHA + ".." + state.HeadSHA,
		Complete: true,
		ChangedFiles: []devmap.BlastChangedFile{
			{Path: "src/covered.go", Status: "modified"},
			{Path: "src/missing.go", Status: "modified"},
		},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable:  []devmap.BlastUnavailable{},
	}
	client := dcverify.New(testsupport.DCVerify(t), root)

	// 1. --enforce-coverage without --coverage => degraded => outcome "error", exit code 2.
	rangeMissing := verify.RunRange(context.Background(), verify.RangeInput{
		Root:            root,
		BaseSHA:         state.BaseSHA,
		HeadSHA:         state.HeadSHA,
		GateMode:        "enforce",
		State:           state,
		Rigor:           client,
		EnforceCoverage: true,
	})
	repMissing := Evaluate(EvalInput{
		Mode:    "enforce",
		BaseSHA: state.BaseSHA,
		HeadSHA: state.HeadSHA,
		Range:   rangeMissing,
		Blast:   blast,
	})
	if repMissing.Outcome != OutcomeError || repMissing.ExitCode != ExitError {
		t.Fatalf("expected outcome=error exit=2 when --coverage is missing, got outcome=%q exit=%d degraded=%+v",
			repMissing.Outcome, repMissing.ExitCode, repMissing.Degraded)
	}
	foundDegraded := false
	for _, d := range repMissing.Degraded {
		if d.Code == verify.DegradedCoverageNotMeasured {
			foundDegraded = true
		}
	}
	if !foundDegraded {
		t.Fatalf("expected degraded code %q, got %+v", verify.DegradedCoverageNotMeasured, repMissing.Degraded)
	}

	// 2. --enforce-coverage with --coverage omitting src/missing.go => blocked => outcome "failure", exit code 1.
	profPath := filepath.Join(root, "coverage.lcov")
	lcov := "SF:src/covered.go\nDA:2,1\nDA:3,1\nDA:4,1\nend_of_record\n"
	if err := os.WriteFile(profPath, []byte(lcov), 0o600); err != nil {
		t.Fatal(err)
	}
	rangeUnmeasured := verify.RunRange(context.Background(), verify.RangeInput{
		Root:            root,
		BaseSHA:         state.BaseSHA,
		HeadSHA:         state.HeadSHA,
		GateMode:        "enforce",
		State:           state,
		Rigor:           client,
		CoveragePath:    profPath,
		EnforceCoverage: true,
	})
	repUnmeasured := Evaluate(EvalInput{
		Mode:    "enforce",
		BaseSHA: state.BaseSHA,
		HeadSHA: state.HeadSHA,
		Range:   rangeUnmeasured,
		Blast:   blast,
	})
	if repUnmeasured.Outcome != OutcomeFailure || repUnmeasured.ExitCode != ExitFail {
		t.Fatalf("expected outcome=failure exit=1 when changed executable file is unmeasured, got outcome=%q exit=%d findings=%+v",
			repUnmeasured.Outcome, repUnmeasured.ExitCode, repUnmeasured.Findings)
	}

	// 3. Untrusted .devcouncil/config.yaml in PR tree must be ignored by RunRange.
	dcDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dcDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dcDir, "config.yaml"), []byte(
		"verification:\n  diff_coverage:\n    enforce: true\n    profile_path: coverage.lcov\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	rangeIgnored := verify.RunRange(context.Background(), verify.RangeInput{
		Root:            root,
		BaseSHA:         state.BaseSHA,
		HeadSHA:         state.HeadSHA,
		GateMode:        "enforce",
		State:           state,
		Rigor:           client,
		EnforceCoverage: false,
	})
	repIgnored := Evaluate(EvalInput{
		Mode:    "enforce",
		BaseSHA: state.BaseSHA,
		HeadSHA: state.HeadSHA,
		Range:   rangeIgnored,
		Blast:   blast,
	})
	if repIgnored.Outcome != OutcomeSuccess || repIgnored.ExitCode != ExitPass {
		t.Fatalf("RunRange must ignore .devcouncil/config.yaml in PR tree: outcome=%q exit=%d degraded=%+v findings=%+v",
			repIgnored.Outcome, repIgnored.ExitCode, repIgnored.Degraded, repIgnored.Findings)
	}
}
