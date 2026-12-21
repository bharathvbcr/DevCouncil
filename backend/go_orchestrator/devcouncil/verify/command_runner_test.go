package verify_test

import (
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestBuildCommandRunnerEnforcesTimeoutAcrossSandboxes(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX sleep/printf timeout test runs on Unix")
	}

	ctx := context.Background()
	repo := t.TempDir()

	assertEnforcesTimeout := func(t *testing.T, sandbox string) {
		t.Helper()

		shortRunner := verify.BuildCommandRunner(ctx, repo, sandbox, verify.EnvPolicy{}, 250*time.Millisecond)
		start := time.Now()
		timedOut := shortRunner("sleep 2")
		elapsed := time.Since(start)
		if !timedOut.TimedOut || timedOut.ExitCode != -1 {
			t.Fatalf("%s: expected TimedOut=true ExitCode=-1 for 250ms timeout, got %+v", sandbox, timedOut)
		}
		if elapsed >= 1500*time.Millisecond {
			t.Fatalf("%s: expected 250ms timeout to stop 'sleep 2' under 1.5s, took %v", sandbox, elapsed)
		}

		defaultRunner := verify.BuildCommandRunner(ctx, repo, sandbox, verify.EnvPolicy{}, 0)
		okOut := defaultRunner("printf 'RUNNER_FALLBACK_OK'")
		if okOut.TimedOut || okOut.ExitCode != 0 || !strings.Contains(okOut.Stdout, "RUNNER_FALLBACK_OK") {
			t.Fatalf("%s: expected zero timeout to fall back to CommandTimeout and succeed, got %+v", sandbox, okOut)
		}
	}

	t.Run("local", func(t *testing.T) {
		assertEnforcesTimeout(t, verify.SandboxLocal)
	})

	t.Run("bwrap_ro", func(t *testing.T) {
		if runtime.GOOS != "linux" {
			t.Skip("bwrap PATH shim test runs only on linux")
		}
		installBwrapShim(t)
		assertEnforcesTimeout(t, verify.SandboxBwrapRO)
	})

	t.Run("seatbelt_ro", func(t *testing.T) {
		if runtime.GOOS == "darwin" {
			assertEnforcesTimeout(t, verify.SandboxSeatbeltRO)
			return
		}
		// On non-darwin hosts, SandboxSeatbeltRO must still route through the
		// sandboxed runner (not silently fall back to local) and enforce timeout
		// when bwrap is available or fail closed when unavailable.
		t.Setenv("PATH", t.TempDir())
		runner := verify.BuildCommandRunner(ctx, repo, verify.SandboxSeatbeltRO, verify.EnvPolicy{}, 250*time.Millisecond)
		out := runner("printf 'SHOULD_NOT_RUN_LOCAL'")
		if !out.Skipped || !out.SandboxUnavailable || out.ExitCode != -1 {
			t.Fatalf("seatbelt-ro without OS sandbox must fail closed, got %+v", out)
		}
	})
}

func TestRunForwardsConfiguredCommandTimeoutAcrossSandboxes(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX sleep timeout test runs on Unix")
	}

	cases := []struct {
		name      string
		sandbox   string
		linuxOnly bool
		shimBwrap bool
	}{
		{name: "local", sandbox: verify.SandboxLocal},
		{name: "bwrap_ro", sandbox: verify.SandboxBwrapRO, linuxOnly: true, shimBwrap: true},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.linuxOnly && runtime.GOOS != "linux" {
				t.Skip("bwrap PATH shim test runs only on linux")
			}
			if tc.shimBwrap {
				installBwrapShim(t)
			}

			ctx := context.Background()
			repo := t.TempDir()
			impl := filepath.Join(repo, "impl.go")
			if err := os.WriteFile(impl, []byte("package p\nfunc Add(a, b int) int { return a + b }\n"), 0o644); err != nil {
				t.Fatal(err)
			}

			task := &store.Task{
				ID:            "T-RUN-TIMEOUT-" + tc.name,
				Difficulty:    "medium",
				PlannedFiles:  []dc.PlannedFile{{Path: "impl.go", AllowedChange: dc.ChangeModify}},
				ExpectedTests: []string{"sleep 2"},
			}

			start := time.Now()
			gaps, _ := verify.Run(ctx, verify.Input{
				Root:         repo,
				Task:         task,
				GateMode:     "enforce",
				AllowNoRigor: true,
				WorkPresent:  true,
				ChangedFiles: []string{"impl.go"},
				Sandbox:      tc.sandbox,
				RunCommand:   nil,
				VerificationConfig: verify.VerificationConfig{
					Execution: verify.ExecutionConfig{
						CommandTimeoutSeconds: 1,
					},
				},
			})
			elapsed := time.Since(start)

			if elapsed >= 2*time.Second {
				t.Fatalf("%s: expected 1s command_timeout to stop 'sleep 2' under 2s, took %v (gaps=%+v)", tc.sandbox, elapsed, gaps)
			}
			foundTimeoutGap := false
			for _, g := range gaps {
				if g.GapType == "test_failed" && g.Blocking && strings.Contains(g.ID, "TIMEOUT") && strings.Contains(g.Description, "deadline of 1s reached") {
					foundTimeoutGap = true
					break
				}
			}
			if !foundTimeoutGap {
				t.Fatalf("%s: expected blocking test_failed timeout gap with 'deadline of 1s reached', got %+v", tc.sandbox, gaps)
			}
		})
	}
}

func TestVerifyTaskForwardsConfiguredCommandTimeoutAcrossSandboxes(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX sleep timeout test runs on Unix")
	}

	cases := []struct {
		name      string
		sandbox   string
		linuxOnly bool
		shimBwrap bool
	}{
		{name: "local", sandbox: verify.SandboxLocal},
		{name: "bwrap_ro", sandbox: verify.SandboxBwrapRO, linuxOnly: true, shimBwrap: true},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.linuxOnly && runtime.GOOS != "linux" {
				t.Skip("bwrap PATH shim test runs only on linux")
			}
			if tc.shimBwrap {
				installBwrapShim(t)
			}

			root := t.TempDir()
			runGit := func(args ...string) {
				t.Helper()
				cmd := exec.Command("git", args...)
				cmd.Dir = root
				cmd.Env = append(os.Environ(),
					"GIT_AUTHOR_NAME=test",
					"GIT_AUTHOR_EMAIL=test@example.com",
					"GIT_COMMITTER_NAME=test",
					"GIT_COMMITTER_EMAIL=test@example.com",
				)
				out, err := cmd.CombinedOutput()
				if err != nil {
					t.Fatalf("git %v: %v\n%s", args, err, out)
				}
			}
			runGit("init", "-b", "main")
			if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(
				filepath.Join(root, ".devcouncil", "config.yaml"),
				[]byte("execution:\n  command_timeout: 1\n"),
				0o644,
			); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(root, "impl.go"), []byte("package p\nfunc Add(a, b int) int { return a + b }\n"), 0o644); err != nil {
				t.Fatal(err)
			}
			runGit("add", ".")
			runGit("commit", "-m", "initial")

			// Modify impl.go so work is present.
			if err := os.WriteFile(filepath.Join(root, "impl.go"), []byte("package p\nfunc Add(a, b int) int { return a + b + 0 }\n"), 0o644); err != nil {
				t.Fatal(err)
			}

			client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
			t.Cleanup(client.Close)
			if _, err := client.ActiveLeases(context.Background()); err != nil {
				t.Fatal(err)
			}
			scope, err := json.Marshal(map[string]any{
				"planned_files":  []map[string]string{{"path": "impl.go", "allowed_change": string(dc.ChangeModify)}},
				"expected_tests": []string{"sleep 2"},
			})
			if err != nil {
				t.Fatal(err)
			}
			taskID := "TASK-VT-TIMEOUT-" + tc.name
			testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{
				ID:    taskID,
				Title: "VerifyTask timeout forwarding",
				Scope: string(scope),
			})

			start := time.Now()
			_, gaps, err := verify.VerifyTask(context.Background(), root, client, taskID, verify.GateState{Mode: "enforce"}, tc.sandbox, "")
			elapsed := time.Since(start)
			if err != nil {
				t.Fatalf("%s: VerifyTask returned error: %v", tc.sandbox, err)
			}
			if elapsed >= 2*time.Second {
				t.Fatalf("%s: VerifyTask expected 1s command_timeout to stop 'sleep 2' under 2s, took %v (gaps=%+v)", tc.sandbox, elapsed, gaps)
			}
			foundTimeoutGap := false
			for _, g := range gaps {
				if g.GapType == "test_failed" && g.Blocking && strings.Contains(g.ID, "TIMEOUT") && strings.Contains(g.Description, "deadline of 1s reached") {
					foundTimeoutGap = true
					break
				}
			}
			if !foundTimeoutGap {
				t.Fatalf("%s: VerifyTask expected blocking test_failed timeout gap with 'deadline of 1s reached', got %+v", tc.sandbox, gaps)
			}
		})
	}
}
