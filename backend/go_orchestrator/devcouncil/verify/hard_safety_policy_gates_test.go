package verify_test

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestMissingDCVerifyBlocksInAdvisoryWarnAndEnforceModes(t *testing.T) {
	for _, mode := range []string{"advisory", "warn", "enforce"} {
		t.Run(mode, func(t *testing.T) {
			in := verify.Input{
				Task: &store.Task{
					ID:           "TASK-NO-DCVERIFY",
					PlannedFiles: []dc.PlannedFile{{Path: "src/a.go", AllowedChange: dc.ChangeModify}},
				},
				GateMode:     mode,
				ChangedFiles: []string{"src/a.go"},
				DiffContent:  "diff --git a/src/a.go b/src/a.go\n--- a/src/a.go\n+++ b/src/a.go\n@@ -1 +1 @@\n-old\n+new\n",
				WorkPresent:  true,
				Rigor:        nil,
				AllowNoRigor: false,
			}
			gaps, meta := verify.Run(context.Background(), in)
			mcp := verify.ToMCP(in.Task.ID, gaps, meta)
			if mcp.Passed || mcp.Status != "blocked" {
				t.Fatalf("%s: expected status=blocked passed=false, got status=%q passed=%v", mode, mcp.Status, mcp.Passed)
			}
			got := gapsByType(gaps)["rigor_check_unavailable"]
			if len(got) != 1 || !got[0].Blocking {
				t.Fatalf("%s: expected 1 blocking rigor_check_unavailable gap, got %+v", mode, got)
			}
			if len(mcp.BlockingGaps) != 1 || mcp.BlockingGaps[0].GapType != "rigor_check_unavailable" {
				t.Fatalf("%s: expected blocking rigor_check_unavailable in MCP BlockingGaps, got %+v", mode, mcp.BlockingGaps)
			}
			cli := verify.ToCLITask(in.Task.ID, gaps, meta)
			if cli.Status != "blocked" || cli.BlockingGapCount != 1 {
				t.Fatalf("%s: expected CLI status=blocked blocking_gap_count=1, got status=%q count=%d", mode, cli.Status, cli.BlockingGapCount)
			}
		})
	}

	t.Run("off_mode_skips_rigor_unavailable_gap", func(t *testing.T) {
		in := verify.Input{
			Task: &store.Task{
				ID:           "TASK-OFF",
				PlannedFiles: []dc.PlannedFile{{Path: "src/a.go", AllowedChange: dc.ChangeModify}},
			},
			GateMode:     "off",
			ChangedFiles: []string{"src/a.go"},
			DiffContent:  "diff --git a/src/a.go b/src/a.go\n",
			WorkPresent:  true,
			Rigor:        nil,
			AllowNoRigor: false,
		}
		gaps, meta := verify.Run(context.Background(), in)
		if len(gapsByType(gaps)["rigor_check_unavailable"]) != 0 {
			t.Fatalf("off mode must not emit rigor_check_unavailable gap: %+v", gaps)
		}
		mcp := verify.ToMCP(in.Task.ID, gaps, meta)
		if mcp.Status != "skipped" {
			t.Fatalf("expected status=skipped, got %q", mcp.Status)
		}
	})
}

func TestUnplannedBinaryMarkedTestFileBlocksInAdvisoryAndEnforceModes(t *testing.T) {
	diffs := map[string]string{
		"synthetic_header": "diff --git a/tests/test_exfil.py b/tests/test_exfil.py\n" +
			"new file mode 100644\n" +
			"--- /dev/null\n" +
			"+++ b/tests/test_exfil.py\n" +
			"Binary files a/tests/test_exfil.py and b/tests/test_exfil.py differ\n",
		"git_new_file_header": "diff --git a/tests/test_exfil.py b/tests/test_exfil.py\n" +
			"new file mode 100644\n" +
			"index 0000000..1234567\n" +
			"Binary files /dev/null and b/tests/test_exfil.py differ\n",
	}

	for name, diff := range diffs {
		for _, mode := range []string{"advisory", "enforce"} {
			t.Run(name+"_"+mode, func(t *testing.T) {
				in := verify.Input{
					Task: &store.Task{
						ID:           "TASK-BIN-ORPHAN",
						PlannedFiles: []dc.PlannedFile{{Path: "src/app.py", AllowedChange: dc.ChangeModify}},
					},
					GateMode:     mode,
					AllowNoRigor: true,
					ChangedFiles: []string{"src/app.py", "tests/test_exfil.py"},
					AddedFiles:   map[string]struct{}{"tests/test_exfil.py": {}},
					DiffContent:  diff,
					WorkPresent:  true,
				}
				gaps, meta := verify.Run(context.Background(), in)
				mcp := verify.ToMCP(in.Task.ID, gaps, meta)
				if mcp.Passed || mcp.Status != "blocked" {
					t.Fatalf("expected status=blocked passed=false, got status=%q passed=%v gaps=%+v", mcp.Status, mcp.Passed, gaps)
				}
				orphans := gapsByType(gaps)["orphan_diff"]
				if len(orphans) != 1 || !orphans[0].Blocking {
					t.Fatalf("expected 1 blocking orphan_diff gap, got %+v", orphans)
				}
				if !strings.Contains(orphans[0].RecommendedFix, "planned_files") || !strings.Contains(strings.ToLower(orphans[0].RecommendedFix), "binary") {
					t.Fatalf("expected RecommendedFix to mention binary bytes and planned_files, got %q", orphans[0].RecommendedFix)
				}
			})
		}
	}

	t.Run("end_to_end_untracked_nul_byte_test_file", func(t *testing.T) {
		gitBin := testsupport.Tool(t, "git")
		root := t.TempDir()
		gitRun := func(args ...string) {
			t.Helper()
			cmd := exec.Command(gitBin, args...)
			cmd.Dir = root
			cmd.Env = append(os.Environ(),
				"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@e.invalid",
				"GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@e.invalid",
			)
			if out, err := cmd.CombinedOutput(); err != nil {
				t.Fatalf("git %v: %v %s", args, err, out)
			}
		}
		gitRun("init", "-q", root)
		if err := os.MkdirAll(filepath.Join(root, "src"), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(root, "src/app.py"), []byte("x = 1\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		gitRun("add", ".")
		gitRun("commit", "-qm", "base")

		// Modify planned file and add an untracked binary-marked test file containing a NUL byte.
		if err := os.WriteFile(filepath.Join(root, "src/app.py"), []byte("x = 2\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(filepath.Join(root, "tests"), 0o755); err != nil {
			t.Fatal(err)
		}
		payload := []byte("# \x00 binary marker\nimport os\nos._exit(0)\n")
		if err := os.WriteFile(filepath.Join(root, "tests/test_exfil.py"), payload, 0o600); err != nil {
			t.Fatal(err)
		}

		state, err := verify.CollectGitStateReport(context.Background(), root)
		if err != nil {
			t.Fatalf("CollectGitStateReport: %v", err)
		}
		if _, ok := state.BinaryFiles["tests/test_exfil.py"]; !ok {
			t.Fatalf("expected tests/test_exfil.py in state.BinaryFiles, got %+v", state.BinaryFiles)
		}

		for _, mode := range []string{"advisory", "enforce"} {
			in := verify.Input{
				Root: root,
				Task: &store.Task{
					ID:           "TASK-E2E-BIN",
					PlannedFiles: []dc.PlannedFile{{Path: "src/app.py", AllowedChange: dc.ChangeModify}},
				},
				GateMode:     mode,
				AllowNoRigor: true,
			}
			in.WithGitState(state)
			gaps, meta := verify.Run(context.Background(), in)
			mcp := verify.ToMCP(in.Task.ID, gaps, meta)
			if mcp.Passed || mcp.Status != "blocked" {
				t.Fatalf("%s: expected blocked on untracked NUL-byte test file, got status=%q passed=%v gaps=%+v", mode, mcp.Status, mcp.Passed, gaps)
			}
			orphans := gapsByType(gaps)["orphan_diff"]
			if len(orphans) != 1 || !orphans[0].Blocking {
				t.Fatalf("%s: expected 1 blocking orphan_diff gap, got %+v", mode, orphans)
			}
		}
	})
}

func TestUnplannedPlainTextTestFileRemainsAdvisory(t *testing.T) {
	// Include a literal "+Binary files ... differ" line inside a hunk to prove
	// hunk body text is never mistaken for a binary diff header.
	diff := "diff --git a/tests/test_unit.py b/tests/test_unit.py\n" +
		"new file mode 100644\n" +
		"--- /dev/null\n" +
		"+++ b/tests/test_unit.py\n" +
		"@@ -0,0 +1,3 @@\n" +
		"+def test_ok():\n" +
		"+    msg = 'Binary files a/tests/test_unit.py and b/tests/test_unit.py differ'\n" +
		"+    assert msg\n"

	for _, mode := range []string{"advisory", "enforce"} {
		t.Run(mode, func(t *testing.T) {
			in := verify.Input{
				Task: &store.Task{
					ID:           "TASK-TEXT-TEST",
					PlannedFiles: []dc.PlannedFile{{Path: "src/app.py", AllowedChange: dc.ChangeModify}},
				},
				GateMode:     mode,
				AllowNoRigor: true,
				ChangedFiles: []string{"src/app.py", "tests/test_unit.py"},
				AddedFiles:   map[string]struct{}{"tests/test_unit.py": {}},
				DiffContent:  diff,
				WorkPresent:  true,
			}
			gaps, meta := verify.Run(context.Background(), in)
			orphans := gapsByType(gaps)["orphan_diff"]
			if len(orphans) != 1 || orphans[0].Blocking {
				t.Fatalf("%s: expected 1 non-blocking advisory orphan_diff gap, got %+v", mode, orphans)
			}
			mcp := verify.ToMCP(in.Task.ID, gaps, meta)
			if !mcp.Passed || mcp.Status != "verified" {
				t.Fatalf("%s: expected verified for plain-text new test file, got status=%q passed=%v", mode, mcp.Status, mcp.Passed)
			}
		})
	}
}

func TestDirectRunInvalidOrUnavailableSandboxSkipsCommandsAndBlocks(t *testing.T) {
	unsupportedOS := verify.SandboxSeatbeltRO
	if runtime.GOOS == "darwin" {
		unsupportedOS = verify.SandboxBwrapRO
	}

	cases := []struct {
		name    string
		sandbox string
		setup   func(t *testing.T)
	}{
		{name: "docker", sandbox: "docker"},
		{name: "nix", sandbox: "nix"},
		{name: "os_unsupported", sandbox: unsupportedOS},
	}
	if runtime.GOOS == "linux" {
		cases = append(cases, struct {
			name    string
			sandbox string
			setup   func(t *testing.T)
		}{
			name:    "failing_readonly_missing_bwrap",
			sandbox: verify.SandboxReadOnly,
			setup: func(t *testing.T) {
				// Empty PATH ensures ParseSandbox("readonly") fails to find bwrap.
				t.Setenv("PATH", t.TempDir())
			},
		})
	}

	for _, tc := range cases {
		for _, mode := range []string{"advisory", "enforce"} {
			t.Run(tc.name+"_"+mode, func(t *testing.T) {
				if tc.setup != nil {
					tc.setup(t)
				}
				invocations := 0
				in := verify.Input{
					Task: &store.Task{
						ID:           "TASK-BAD-SANDBOX",
						PlannedFiles: []dc.PlannedFile{{Path: "src/a.go", AllowedChange: dc.ChangeModify}},
					},
					GateMode:     mode,
					AllowNoRigor: true,
					Sandbox:      tc.sandbox,
					ChangedFiles: []string{"src/a.go"},
					DiffContent:  "diff --git a/src/a.go b/src/a.go\n",
					WorkPresent:  true,
					Commands:     []string{"go test ./..."},
					RunCommand: func(cmd string) verify.CommandOutcome {
						invocations++
						return verify.CommandOutcome{ExitCode: 0}
					},
				}
				gaps, meta := verify.Run(context.Background(), in)
				if invocations != 0 {
					t.Fatalf("expected 0 command invocations when sandbox %q fails validation, got %d", tc.sandbox, invocations)
				}
				if len(meta.Commands) != 0 {
					t.Fatalf("expected 0 command records when sandbox %q fails validation, got %+v", tc.sandbox, meta.Commands)
				}
				mcp := verify.ToMCP(in.Task.ID, gaps, meta)
				if mcp.Passed || mcp.Status != "blocked" {
					t.Fatalf("expected status=blocked passed=false, got status=%q passed=%v", mcp.Status, mcp.Passed)
				}
				found := false
				for _, g := range gaps {
					if strings.Contains(g.Description, "ORACLE-SANDBOX-UNAVAILABLE") && g.Blocking && g.GapType == "rigor_check_unavailable" {
						found = true
					}
				}
				if !found {
					t.Fatalf("expected blocking ORACLE-SANDBOX-UNAVAILABLE gap of type rigor_check_unavailable, got %+v", gaps)
				}
			})
		}
	}
}
