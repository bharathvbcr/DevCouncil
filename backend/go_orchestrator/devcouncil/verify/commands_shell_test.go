package verify

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"
	"time"
)

// The verification shell is chosen per GOOS. These run on every host because
// the choice is a pure function of the GOOS, the environment, and the bash
// lookup it is handed: a Windows-only or bash-less test would be read by a CI
// that never runs it as a pass.

func shellEnvOf(vars map[string]string) func(string) string {
	return func(name string) string { return vars[name] }
}

func bashLookupOf(path string, err error) func() (string, error) {
	return func() (string, error) { return path, err }
}

func TestHasUnquotedPipeline(t *testing.T) {
	cases := []struct {
		command string
		want    bool
	}{
		{"go test ./...", false},
		{`go test -run "TestA|TestB" ./...`, false},
		{`go test -run 'TestA|TestB' ./...`, false},
		{"go test ./... || true", false},
		{"echo a >| out.txt", false},
		{`echo a \| b`, false},
		{"go test ./... | tee test.log", true},
		{"cd backend && go test ./... | tee test.log", true},
		{"go test ./... |& tee test.log", true},
		{"(go test ./... | tee test.log)", true},
	}
	for _, tc := range cases {
		if got := hasUnquotedPipeline(tc.command); got != tc.want {
			t.Errorf("hasUnquotedPipeline(%q) = %v, want %v", tc.command, got, tc.want)
		}
	}
}

func TestVerifyShellIsPOSIXShOffWindows(t *testing.T) {
	noBash := bashLookupOf("", errors.New("no bash"))
	for _, goos := range []string{"linux", "darwin", "freebsd", "openbsd"} {
		for _, cmd := range []string{
			"go test ./...",
			`go test -run "TestA|TestB" ./...`,
		} {
			shell, args, err := verifyShell(goos, shellEnvOf(nil), noBash, cmd)
			if err != nil {
				t.Fatalf("%s (%q): verifyShell refused an ordinary command: %v", goos, cmd, err)
			}
			if shell != "/bin/sh" || !slices.Equal(args, []string{"-c", cmd}) {
				t.Fatalf("%s (%q): got %q %q, want /bin/sh -c <command>", goos, cmd, shell, args)
			}
		}
	}
}

func TestVerifyShellUsesBashPipefailForPipedCommandsOffWindows(t *testing.T) {
	cmd := "go test ./... | tee test.log"
	for _, goos := range []string{"linux", "darwin", "freebsd", "openbsd"} {
		shell, args, err := verifyShell(goos, shellEnvOf(nil), bashLookupOf("/bin/bash", nil), cmd)
		if err != nil {
			t.Fatalf("%s: verifyShell refused piped command when bash is available: %v", goos, err)
		}
		if shell != "/bin/bash" || !slices.Equal(args, []string{"-o", "pipefail", "-c", cmd}) {
			t.Fatalf("%s: got %q %q, want /bin/bash -o pipefail -c <command>", goos, shell, args)
		}
	}
}

func TestVerifyShellFailsClosedForPipedCommandsWithoutPipefailShell(t *testing.T) {
	cmd := "go test ./... | tee test.log"
	winEnv := shellEnvOf(map[string]string{"ComSpec": `C:\Windows\system32\cmd.exe`})

	cases := []struct {
		name       string
		goos       string
		env        func(string) string
		lookupBash func() (string, error)
		want       string
	}{
		{
			name:       "linux missing bash",
			goos:       "linux",
			env:        shellEnvOf(nil),
			lookupBash: bashLookupOf("", errors.New("bash not found")),
			want:       "pipefail",
		},
		{
			name:       "darwin nil bash lookup",
			goos:       "darwin",
			env:        shellEnvOf(nil),
			lookupBash: nil,
			want:       "pipefail",
		},
		{
			name:       "linux empty bash path",
			goos:       "linux",
			env:        shellEnvOf(nil),
			lookupBash: bashLookupOf("", nil),
			want:       "pipefail",
		},
		{
			name:       "linux bare relative bash",
			goos:       "linux",
			env:        shellEnvOf(nil),
			lookupBash: bashLookupOf("bash", nil),
			want:       "absolute bash path",
		},
		{
			name:       "linux dot-relative bash",
			goos:       "linux",
			env:        shellEnvOf(nil),
			lookupBash: bashLookupOf("./bash", nil),
			want:       "absolute bash path",
		},
		{
			name:       "linux uncleaned traversal bash",
			goos:       "linux",
			env:        shellEnvOf(nil),
			lookupBash: bashLookupOf("/bin/../tmp/bash", nil),
			want:       "absolute bash path",
		},
		{
			name:       "windows cmd.exe lacks pipefail",
			goos:       "windows",
			env:        winEnv,
			lookupBash: bashLookupOf("/bin/bash", nil),
			want:       "Windows",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, _, err := verifyShell(tc.goos, tc.env, tc.lookupBash, cmd)
			if err == nil {
				t.Fatalf("verifyShell accepted piped command, want fail-closed error")
			}
			if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %q, want it to mention %q", err, tc.want)
			}
			if !strings.Contains(err.Error(), "unpipe") {
				t.Fatalf("got %q, want it to instruct the user to unpipe the command", err)
			}
		})
	}
}

func TestRunCommandWithPolicyPropagatesPipedFailureWithBashPipefail(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("bash pipefail execution test is Unix-only")
	}
	if _, err := defaultLookupBash(); err != nil {
		t.Skipf("bash unavailable on host: %v", err)
	}

	dir := t.TempDir()
	cmd := `(echo "failing stage"; exit 7) | tee pipe.log`
	run := runCommandWithPolicy(context.Background(), dir, 10*time.Second, commandOutputLimit, EnvPolicy{})
	gaps := RunVerificationCommands("TASK-PIPEFAIL", []string{cmd}, run)
	if len(gaps) != 1 || gaps[0].GapType != "test_failed" || !gaps[0].Blocking {
		t.Fatalf("expected blocking test_failed gap for failing piped command, got %+v", gaps)
	}
	logged, err := os.ReadFile(filepath.Join(dir, "pipe.log"))
	if err != nil || !strings.Contains(string(logged), "failing stage") {
		t.Fatalf("expected tee to write pipe.log, got content=%q err=%v", string(logged), err)
	}
}

func TestRunVerificationCommandsDocumentsUnpipeFixOnPipedShellRefusal(t *testing.T) {
	cmd := "go test ./... | tee test.log"
	gaps := RunVerificationCommands("TASK-NO-BASH", []string{cmd}, func(string) CommandOutcome {
		return CommandOutcome{
			ExitCode: -1,
			Summary:  "Failed to run command: piped verification commands require bash with pipefail",
			Stderr:   "piped verification commands require bash with pipefail",
		}
	})
	if len(gaps) != 1 || gaps[0].GapType != "invalid_verification_command" || !gaps[0].Blocking {
		t.Fatalf("expected blocking invalid_verification_command gap, got %+v", gaps)
	}
	if !strings.Contains(gaps[0].RecommendedFix, "unpipe") {
		t.Fatalf("expected RecommendedFix to mention unpiping, got %q", gaps[0].RecommendedFix)
	}
}

func TestVerifyShellOnWindowsIsCmdFromComSpec(t *testing.T) {
	for _, comspec := range []string{
		`C:\Windows\system32\cmd.exe`,
		`c:/windows/system32/cmd.exe`,
		`C:\Program Files\Shell\cmd.exe`,
		`\\server\share\cmd.exe`,
	} {
		shell, args, err := verifyShell("windows", shellEnvOf(map[string]string{
			"ComSpec":    comspec,
			"SystemRoot": `D:\Elsewhere`,
		}), nil, "go test ./...")
		if err != nil {
			t.Fatalf("ComSpec %q: refused: %v", comspec, err)
		}
		if shell != comspec {
			t.Fatalf("ComSpec %q: shell = %q, want ComSpec itself", comspec, shell)
		}
		// /d skips the AutoRun registry hook, so what runs is the command and
		// nothing the host's registry adds; /s /c is the quoting rule the
		// command line below is built for.
		if !slices.Equal(args, []string{"/d", "/s", "/c", "go test ./..."}) {
			t.Fatalf("ComSpec %q: args = %q, want /d /s /c <command>", comspec, args)
		}
	}
}

func TestVerifyShellOnWindowsFallsBackToSystemRoot(t *testing.T) {
	shell, _, err := verifyShell("windows", shellEnvOf(map[string]string{
		"SystemRoot": `C:\Windows`,
	}), nil, "echo ok")
	if err != nil {
		t.Fatalf("refused with SystemRoot set: %v", err)
	}
	if shell != `C:\Windows\System32\cmd.exe` {
		t.Fatalf("shell = %q, want SystemRoot's cmd.exe", shell)
	}
}

// Each refusal fails closed with a reason that names it. A relative shell is
// the dangerous one: exec resolves a name with a separator against cmd.Dir,
// which is the repository under verification, so `.\cmd.exe` would run a file
// the repository supplied.
func TestVerifyShellOnWindowsRefusesWhatItCannotRunSafely(t *testing.T) {
	for _, tc := range []struct {
		name    string
		env     map[string]string
		command string
		want    string
	}{
		{"no ComSpec and no SystemRoot", nil, "echo ok", "neither ComSpec nor SystemRoot"},
		{"bare name", map[string]string{"ComSpec": "cmd.exe"}, "echo ok", "not an absolute path"},
		{"dot relative", map[string]string{"ComSpec": `.\cmd.exe`}, "echo ok", "not an absolute path"},
		{"drive relative", map[string]string{"ComSpec": `C:cmd.exe`}, "echo ok", "not an absolute path"},
		{"rooted without drive", map[string]string{"ComSpec": `\Windows\cmd.exe`}, "echo ok", "not an absolute path"},
		{"relative SystemRoot", map[string]string{"SystemRoot": `Windows`}, "echo ok", "not an absolute path"},
		{"quote in ComSpec", map[string]string{"ComSpec": `C:\a"b\cmd.exe`}, "echo ok", "quote"},
		{"newline in command", map[string]string{"ComSpec": `C:\Windows\system32\cmd.exe`}, "echo a\necho b", "line break"},
		{"carriage return in command", map[string]string{"ComSpec": `C:\Windows\system32\cmd.exe`}, "echo a\recho b", "line break"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			_, _, err := verifyShell("windows", shellEnvOf(tc.env), nil, tc.command)
			if err == nil {
				t.Fatalf("verifyShell accepted %v / %q, want a refusal", tc.env, tc.command)
			}
			if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %q, want it to mention %q", err, tc.want)
			}
		})
	}
}

// cmd.exe does not parse the backslash-escaping Go uses to build a Windows
// command line, so the line is written whole: with /s, cmd strips the first
// and last quote and runs everything between them as typed.
func TestWindowsShellCommandLineIsCmdSQuoting(t *testing.T) {
	got := windowsShellCommandLine(`C:\Program Files\cmd.exe`, `go test ./... && echo "done"`)
	want := `"C:\Program Files\cmd.exe" /d /s /c "go test ./... && echo "done""`
	if got != want {
		t.Fatalf("got  %s\nwant %s", got, want)
	}
}

func TestBuildLinuxBwrapReadOnlyArgsShellResolution(t *testing.T) {
	base := t.TempDir()
	repo := filepath.Join(base, "repo")
	scratch := filepath.Join(base, "scratch")
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(scratch, 0o700); err != nil {
		t.Fatal(err)
	}

	tailAfterDoubleDash := func(t *testing.T, args []string) []string {
		t.Helper()
		idx := slices.Index(args, "--")
		if idx < 0 {
			t.Fatalf("bwrap args missing '--' separator: %v", args)
		}
		return args[idx+1:]
	}

	t.Run("non-piped command uses /bin/sh -c even without bash", func(t *testing.T) {
		noBash := bashLookupOf("", errors.New("no bash"))
		for _, cmd := range []string{
			"go test ./...",
			`go test -run "TestA|TestB" ./...`,
		} {
			_, _, args, err := buildLinuxBwrapReadOnlyArgs(repo, scratch, cmd, noBash)
			if err != nil {
				t.Fatalf("command %q: unexpected error: %v", cmd, err)
			}
			gotTail := tailAfterDoubleDash(t, args)
			wantTail := []string{"/bin/sh", "-c", cmd}
			if !slices.Equal(gotTail, wantTail) {
				t.Fatalf("command %q: got tail %q, want %q", cmd, gotTail, wantTail)
			}
		}
	})

	t.Run("piped command uses trusted bash with -o pipefail -c", func(t *testing.T) {
		cmd := "go test ./... | tee test.log"
		_, _, args, err := buildLinuxBwrapReadOnlyArgs(repo, scratch, cmd, bashLookupOf("/usr/bin/bash", nil))
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		gotTail := tailAfterDoubleDash(t, args)
		wantTail := []string{"/usr/bin/bash", "-o", "pipefail", "-c", cmd}
		if !slices.Equal(gotTail, wantTail) {
			t.Fatalf("got tail %q, want %q", gotTail, wantTail)
		}
	})

	t.Run("piped command fails closed when bash is unavailable or untrusted", func(t *testing.T) {
		cmd := "go test ./... | tee test.log"
		cases := []struct {
			name       string
			lookupBash func() (string, error)
			want       string
		}{
			{"missing bash", bashLookupOf("", errors.New("bash not found")), "pipefail"},
			{"nil lookup", nil, "pipefail"},
			{"empty path", bashLookupOf("", nil), "pipefail"},
			{"relative path", bashLookupOf("./bash", nil), "absolute bash path"},
			{"uncleaned path", bashLookupOf("/bin/../tmp/bash", nil), "absolute bash path"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				_, _, _, err := buildLinuxBwrapReadOnlyArgs(repo, scratch, cmd, tc.lookupBash)
				if err == nil {
					t.Fatalf("expected fail-closed error for %s, got nil", tc.name)
				}
				if !strings.Contains(err.Error(), tc.want) {
					t.Fatalf("got error %q, want substring %q", err.Error(), tc.want)
				}
			})
		}
	})
}

func TestBuildDarwinSandboxExecArgsShellResolution(t *testing.T) {
	const profile = "(version 1)\n(allow default)\n(deny file-write* (subpath \"/repo\"))\n"

	t.Run("non-piped command uses /bin/sh -c even without bash", func(t *testing.T) {
		noBash := bashLookupOf("", errors.New("no bash"))
		for _, cmd := range []string{
			"go test ./...",
			`go test -run "TestA|TestB" ./...`,
		} {
			args, err := buildDarwinSandboxExecArgs(profile, cmd, noBash)
			if err != nil {
				t.Fatalf("command %q: unexpected error: %v", cmd, err)
			}
			want := []string{"-p", profile, "/bin/sh", "-c", cmd}
			if !slices.Equal(args, want) {
				t.Fatalf("command %q: got %q, want %q", cmd, args, want)
			}
		}
	})

	t.Run("piped command uses trusted bash with -o pipefail -c", func(t *testing.T) {
		cmd := "go test ./... | tee test.log"
		args, err := buildDarwinSandboxExecArgs(profile, cmd, bashLookupOf("/bin/bash", nil))
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		want := []string{"-p", profile, "/bin/bash", "-o", "pipefail", "-c", cmd}
		if !slices.Equal(args, want) {
			t.Fatalf("got %q, want %q", args, want)
		}
	})

	t.Run("piped command fails closed when bash is unavailable or untrusted", func(t *testing.T) {
		cmd := "go test ./... | tee test.log"
		cases := []struct {
			name       string
			lookupBash func() (string, error)
			want       string
		}{
			{"missing bash", bashLookupOf("", errors.New("bash not found")), "pipefail"},
			{"nil lookup", nil, "pipefail"},
			{"empty path", bashLookupOf("", nil), "pipefail"},
			{"relative path", bashLookupOf("./bash", nil), "absolute bash path"},
			{"uncleaned path", bashLookupOf("/bin/../tmp/bash", nil), "absolute bash path"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				_, err := buildDarwinSandboxExecArgs(profile, cmd, tc.lookupBash)
				if err == nil {
					t.Fatalf("expected fail-closed error for %s, got nil", tc.name)
				}
				if !strings.Contains(err.Error(), tc.want) {
					t.Fatalf("got error %q, want substring %q", err.Error(), tc.want)
				}
			})
		}
	})
}

func TestRunLinuxBwrapVerificationCommandWithBinPropagatesPipedFailure(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell-script mock bwrap is Unix-only")
	}
	if _, err := defaultLookupBash(); err != nil {
		t.Skipf("bash unavailable on host: %v", err)
	}

	base := t.TempDir()
	repo := filepath.Join(base, "repo")
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	mockBwrap := filepath.Join(base, "mock-bwrap.sh")
	mockScript := strings.Join([]string{
		"#!/bin/sh",
		"while [ \"$#\" -gt 0 ]; do",
		"  if [ \"$1\" = \"--\" ]; then",
		"    shift",
		"    exec \"$@\"",
		"  fi",
		"  shift",
		"done",
		"exit 2",
		"",
	}, "\n")
	if err := os.WriteFile(mockBwrap, []byte(mockScript), 0o755); err != nil {
		t.Fatal(err)
	}

	out := RunLinuxBwrapVerificationCommandWithBin(
		context.Background(),
		mockBwrap,
		repo,
		"false | cat",
		5*time.Second,
		EnvPolicy{},
	)
	if out.ExitCode == 0 {
		t.Fatalf("expected non-zero exit code for 'false | cat' under bwrap pipefail, got %+v", out)
	}
}
