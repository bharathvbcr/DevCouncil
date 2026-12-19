package main

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// TestResolvePRGateDCRedactFailsClosedWithoutOptIn verifies that
// resolvePRGateDCRedact fails closed when dcredact is absent from PATH and
// DCREDACT_BIN, and only allows pure-Go builtin fallback when explicitly opted in.
func TestResolvePRGateDCRedactFailsClosedWithoutOptIn(t *testing.T) {
	repo := t.TempDir()
	emptyHome := t.TempDir()
	t.Setenv("PATH", t.TempDir())
	t.Setenv("HOME", emptyHome)
	t.Setenv(redact.BinaryEnv, "")

	scrubber, err := resolvePRGateDCRedact(repo, "", false)
	if err == nil {
		t.Fatalf("expected resolvePRGateDCRedact(..., allowBuiltin=false) to fail closed when dcredact is absent, got scrubber=%+v", scrubber)
	}
	if !errors.Is(err, exec.ErrNotFound) {
		t.Fatalf("expected error wrapping exec.ErrNotFound, got: %v", err)
	}
	if !strings.Contains(err.Error(), "--allow-builtin-redaction") {
		t.Fatalf("expected remediation message mentioning --allow-builtin-redaction, got: %v", err)
	}

	fallback, err := resolvePRGateDCRedact(repo, "", true)
	if err != nil {
		t.Fatalf("expected resolvePRGateDCRedact(..., allowBuiltin=true) to allow builtin fallback, got err: %v", err)
	}
	if fallback == nil || fallback.Client != nil || fallback.RequireBinary {
		t.Fatalf("expected pure-Go fallback scrubber, got %+v", fallback)
	}
}

// TestRunPRGateActionFailsClosedWhenDCRedactMissing verifies that
// `devcouncil pr-gate action` requires an executable dcredact binary outside
// untrusted roots (via --bin-dir or --dcredact) and fails closed with ExitError
// when dcredact is absent.
func TestRunPRGateActionFailsClosedWhenDCRedactMissing(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	// Stage binDir with devmap and dcverify ONLY (no dcredact).
	binDir := t.TempDir()
	for _, pair := range [][2]string{
		{makeFakeDevmapForPRGate(t, base, head), filepath.Join(binDir, "devmap")},
		{makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify), filepath.Join(binDir, "dcverify")},
	} {
		data, err := os.ReadFile(pair[0])
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(pair[1], data, 0o755); err != nil {
			t.Fatal(err)
		}
	}

	t.Setenv("GITHUB_OUTPUT", "")
	t.Setenv("GITHUB_STEP_SUMMARY", "")
	_, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := runPRGateAction([]string{
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", binDir,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitError {
		t.Fatalf("expected runPRGateAction without dcredact to exit %d (ExitError), got %d\nstderr=%s", prgate.ExitError, code, stderr.String())
	}
	if !strings.Contains(stderr.String(), "dcredact") {
		t.Fatalf("expected workflow error mentioning dcredact, got: %s", stderr.String())
	}

	// Also verify --dcredact pointing inside the untrusted repo is refused.
	insideBin := filepath.Join(repo, "dcredact")
	if err := os.WriteFile(insideBin, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	_, restoreOut2 := swapStdout(t)
	stderr2, restoreErr2 := swapStderr(t)
	code2 := runPRGateAction([]string{
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", binDir,
		"--dcredact", insideBin,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr2()
	restoreOut2()

	if code2 != prgate.ExitError {
		t.Fatalf("expected runPRGateAction with repo-local dcredact to exit %d (ExitError), got %d\nstderr=%s", prgate.ExitError, code2, stderr2.String())
	}
}
