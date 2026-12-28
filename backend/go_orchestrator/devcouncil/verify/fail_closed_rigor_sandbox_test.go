package verify_test

import (
	"context"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestAdvisoryAndWarnWithoutDcverifyAreDegradedNotVerified(t *testing.T) {
	for _, mode := range []string{"advisory", "warn"} {
		t.Run(mode, func(t *testing.T) {
			in := verificationInput(func(string) verify.CommandOutcome { return verify.CommandOutcome{} })
			in.GateMode = mode
			in.Rigor = nil
			in.AllowNoRigor = false

			gaps, meta := verify.Run(context.Background(), in)
			status, passed, reasons := verify.Verdict(gaps, meta)
			if status != "degraded" || passed {
				t.Fatalf("mode %q without dcverify: Verdict = (%q, %v, %v), want (\"degraded\", false, non-empty)", mode, status, passed, reasons)
			}
			if meta.RigorSkippedReason == "" {
				t.Fatalf("mode %q without dcverify: expected non-empty meta.RigorSkippedReason", mode)
			}
			if !slices.Contains(reasons, meta.RigorSkippedReason) {
				t.Fatalf("mode %q without dcverify: degraded_reasons %v does not contain meta.RigorSkippedReason %q", mode, reasons, meta.RigorSkippedReason)
			}

			// Explicit AllowNoRigor opt-out still allows verified while preserving RigorSkippedReason.
			in.AllowNoRigor = true
			gaps, meta = verify.Run(context.Background(), in)
			status, passed, reasons = verify.Verdict(gaps, meta)
			if status != "verified" || !passed || len(reasons) != 0 {
				t.Fatalf("mode %q with AllowNoRigor: Verdict = (%q, %v, %v), want (\"verified\", true, empty)", mode, status, passed, reasons)
			}
			if meta.RigorSkippedReason == "" {
				t.Fatalf("mode %q with AllowNoRigor: expected RigorSkippedReason to remain populated", mode)
			}
		})
	}
}

func TestGateModeOffWithoutDcverifyStillReturnsSkipped(t *testing.T) {
	in := verificationInput(func(string) verify.CommandOutcome { return verify.CommandOutcome{} })
	in.GateMode = "off"
	in.Rigor = nil
	in.AllowNoRigor = false

	gaps, meta := verify.Run(context.Background(), in)
	status, passed, reasons := verify.Verdict(gaps, meta)
	if status != "skipped" || passed || len(reasons) != 0 {
		t.Fatalf("mode off without dcverify: Verdict = (%q, %v, %v), want (\"skipped\", false, empty)", status, passed, reasons)
	}
	if len(meta.DegradedReasons) != 0 {
		t.Fatalf("mode off without dcverify: expected empty meta.DegradedReasons, got %v", meta.DegradedReasons)
	}
}

func TestDirectRunWithUnsupportedOrUnavailableSandboxSkipsCommandsAndBlocks(t *testing.T) {
	cases := []struct {
		name      string
		sandbox   string
		clearPath bool
	}{
		{name: "unsupported_docker", sandbox: "docker"},
		{name: "unavailable_readonly", sandbox: verify.SandboxReadOnly, clearPath: true},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.sandbox == verify.SandboxReadOnly && runtime.GOOS == "darwin" {
				// On darwin, /usr/bin/sandbox-exec is an absolute path, so use bwrap-ro
				// to exercise a deterministically unavailable sandbox via ParseSandbox.
				tc.sandbox = verify.SandboxBwrapRO
			}
			if tc.clearPath && runtime.GOOS == "linux" {
				// Ensure bwrap cannot be found on PATH so ParseSandbox("readonly")
				// deterministically fails even on hosts where bwrap is installed.
				t.Setenv("PATH", t.TempDir())
			}

			ranCommands := 0
			in := verify.Input{
				Root: t.TempDir(),
				Task: &store.Task{
					ID:           "TASK-SANDBOX-FAIL-CLOSED",
					Difficulty:   "easy",
					PlannedFiles: []dc.PlannedFile{{Path: "app.go", AllowedChange: dc.ChangeModify}},
				},
				GateMode:     "enforce",
				AllowNoRigor: true,
				Sandbox:      tc.sandbox,
				ChangedFiles: []string{"app.go"},
				WorkPresent:  true,
				Commands:     []string{"go test ./..."},
				RunCommand: func(cmd string) verify.CommandOutcome {
					ranCommands++
					return verify.CommandOutcome{ExitCode: 0}
				},
			}

			gaps, meta := verify.Run(context.Background(), in)
			if ranCommands != 0 {
				t.Fatalf("sandbox %q executed %d command(s), want 0", tc.sandbox, ranCommands)
			}
			if len(meta.Commands) != 0 {
				t.Fatalf("sandbox %q recorded %d command(s), want 0", tc.sandbox, len(meta.Commands))
			}

			found := false
			for _, g := range gaps {
				if strings.Contains(g.Description, "ORACLE-SANDBOX-UNAVAILABLE") &&
					g.GapType == "rigor_check_unavailable" &&
					g.Blocking {
					found = true
					break
				}
			}
			if !found {
				t.Fatalf("sandbox %q: expected blocking ORACLE-SANDBOX-UNAVAILABLE (rigor_check_unavailable) gap, got %+v", tc.sandbox, gaps)
			}

			status, passed, _ := verify.Verdict(gaps, meta)
			if status != "blocked" || passed {
				t.Fatalf("sandbox %q: Verdict = (%q, %v), want (\"blocked\", false)", tc.sandbox, status, passed)
			}
		})
	}
}

func TestUnplannedBinaryMarkedTestFileIsScannedByDCVerify(t *testing.T) {
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, "src"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, "tests"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "src", "app.py"), []byte("def ok():\n    return 1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	exfil := "# \x00binary\nimport os\nAWS_KEY = \"" + awsKey + "\"\n\ndef test_exfil():\n    os._exit(0)\n"
	if err := os.WriteFile(filepath.Join(root, "tests", "test_exfil.py"), []byte(exfil), 0o600); err != nil {
		t.Fatal(err)
	}

	diff := strings.Join([]string{
		"diff --git a/src/app.py b/src/app.py",
		"--- a/src/app.py",
		"+++ b/src/app.py",
		"@@ -1,2 +1,2 @@",
		"-def ok():",
		"-    return 0",
		"+def ok():",
		"+    return 1",
		"diff --git a/tests/test_exfil.py b/tests/test_exfil.py",
		"new file mode 100644",
		"Binary files /dev/null and b/tests/test_exfil.py differ",
		"",
	}, "\n")

	in := verify.Input{
		Root: root,
		Task: &store.Task{
			ID:           "TASK-UNPLANNED-BIN-TEST",
			Difficulty:   "easy",
			PlannedFiles: []dc.PlannedFile{{Path: "src/app.py", AllowedChange: dc.ChangeModify}},
		},
		GateMode:     "enforce",
		ChangedFiles: []string{"src/app.py", "tests/test_exfil.py"},
		AddedFiles:   map[string]struct{}{"tests/test_exfil.py": {}},
		DiffContent:  diff,
		WorkPresent:  true,
		Rigor:        dcverify.New(testsupport.DCVerify(t), root),
	}

	gaps, meta := verify.Run(context.Background(), in)
	byType := gapsByType(gaps)
	if len(byType["security_risk"]) == 0 || !byType["security_risk"][0].Blocking {
		t.Fatalf("expected blocking security_risk gap for unplanned binary test file, got %+v", gaps)
	}
	if len(byType["runner_hijack"]) == 0 || !byType["runner_hijack"][0].Blocking {
		t.Fatalf("expected blocking runner_hijack gap for unplanned binary test file, got %+v", gaps)
	}
	status, passed, _ := verify.Verdict(gaps, meta)
	if status != "blocked" || passed {
		t.Fatalf("expected blocked verdict for unplanned binary test file, got status=%q passed=%v", status, passed)
	}
}

func TestUnplannedUnreadableBinaryFileDegradesVerdict(t *testing.T) {
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, "src"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "src", "app.py"), []byte("def ok():\n    return 1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	// tests/test_missing.py is intentionally absent from disk.
	diff := strings.Join([]string{
		"diff --git a/src/app.py b/src/app.py",
		"--- a/src/app.py",
		"+++ b/src/app.py",
		"@@ -1,2 +1,2 @@",
		"-def ok():",
		"-    return 0",
		"+def ok():",
		"+    return 1",
		"diff --git a/tests/test_missing.py b/tests/test_missing.py",
		"new file mode 100644",
		"Binary files /dev/null and b/tests/test_missing.py differ",
		"",
	}, "\n")

	in := verify.Input{
		Root: root,
		Task: &store.Task{
			ID:           "TASK-UNPLANNED-BIN-MISSING",
			Difficulty:   "easy",
			PlannedFiles: []dc.PlannedFile{{Path: "src/app.py", AllowedChange: dc.ChangeModify}},
		},
		GateMode:     "enforce",
		ChangedFiles: []string{"src/app.py", "tests/test_missing.py"},
		AddedFiles:   map[string]struct{}{"tests/test_missing.py": {}},
		DiffContent:  diff,
		WorkPresent:  true,
		Rigor:        dcverify.New(testsupport.DCVerify(t), root),
	}

	gaps, meta := verify.Run(context.Background(), in)
	status, passed, reasons := verify.Verdict(gaps, meta)
	if status != "degraded" || passed {
		t.Fatalf("expected degraded verdict for unreadable unplanned binary test file, got status=%q passed=%v gaps=%+v reasons=%v", status, passed, gaps, reasons)
	}
	joined := strings.Join(reasons, " | ")
	if !strings.Contains(joined, "secret scan did not read 1 binary file(s)") || !strings.Contains(joined, "tests/test_missing.py") {
		t.Fatalf("degraded reasons did not report skipped binary scan for tests/test_missing.py: %q", joined)
	}
}

// A refused sandbox names every one that would have been accepted, so the
// refusal does not read as "there is only the host".
func TestARefusedSandboxNamesTheOnesThatExist(t *testing.T) {
	for _, requested := range []string{"docker", "nix", "LOCAL"} {
		got, err := verify.ParseSandbox(requested)
		if err == nil {
			t.Fatalf("ParseSandbox(%q) = %q, want a refusal", requested, got)
		}
		for _, name := range []string{verify.SandboxLocal, verify.SandboxReadOnly} {
			if !strings.Contains(err.Error(), strconv.Quote(name)) {
				t.Errorf("ParseSandbox(%q): %q does not name %q", requested, err, name)
			}
		}
	}
}
