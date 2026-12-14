package main

import (
	"bytes"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func makeFakeWaylodeMCPForPRGate(t *testing.T, exitCode int, jsonReply string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	binDir := t.TempDir()
	bin := filepath.Join(binDir, "waylode-mcp")
	script := "#!/bin/sh\nprintf '%s\\n' '" + jsonReply + "'\nexit " + itoaExit(exitCode) + "\n"
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

func itoaExit(n int) string {
	switch n {
	case 0:
		return "0"
	case 1:
		return "1"
	case 3:
		return "3"
	default:
		return "2"
	}
}

func TestPRGateE2ERemoteCollisionBlocksAndPreservesPrivacy(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	waylodeBin := makeFakeWaylodeMCPForPRGate(t, 0, `{"remote_collisions":[{"path":"app.go","space_id":"sp_1","teammate_handle":"secret-teammate@corp.test","collision_kind":"shared_symbol","matched_symbols":["SuperSecretSymbol"]}]}`)

	outDir := t.TempDir()
	mdPath := filepath.Join(outDir, "pr-gate.md")
	sarifPath := filepath.Join(outDir, "pr-gate.sarif")

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--mode", "enforce",
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--waylode-mcp", waylodeBin,
		"--format", "json",
		"--markdown-out", mdPath,
		"--sarif-out", sarifPath,
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitFail {
		t.Fatalf("exit=%d want %d (ExitFail)\nstderr=%s\nstdout=%s", code, prgate.ExitFail, stderr.String(), stdout.String())
	}
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal report: %v\n%s", err, stdout.String())
	}
	if rep.Outcome != prgate.OutcomeFailure {
		t.Fatalf("outcome=%s want failure", rep.Outcome)
	}
	mdBytes, err := os.ReadFile(mdPath)
	if err != nil {
		t.Fatal(err)
	}
	sarifBytes, err := os.ReadFile(sarifPath)
	if err != nil {
		t.Fatal(err)
	}
	for name, body := range map[string]string{"markdown": string(mdBytes), "sarif": string(sarifBytes), "json": stdout.String()} {
		if strings.Contains(body, "SuperSecretSymbol") || strings.Contains(body, "secret-teammate@corp.test") {
			t.Fatalf("%s leaked private symbol or teammate handle:\n%s", name, body)
		}
	}
}

func TestPRGateE2ERemoteCollisionDegradedReturnsExitError(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	waylodePartial := makeFakeWaylodeMCPForPRGate(t, 3, `{"remote_collisions":[],"remote_blast":[],"remote_blast_error":"internal-secret-stacktrace-123"}`)

	outDir := t.TempDir()
	mdPath := filepath.Join(outDir, "pr-gate.md")

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--mode", "enforce",
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--waylode-mcp", waylodePartial,
		"--format", "json",
		"--markdown-out", mdPath,
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitError {
		t.Fatalf("exit=%d want %d (ExitError)\nstderr=%s\nstdout=%s", code, prgate.ExitError, stderr.String(), stdout.String())
	}
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal report: %v\n%s", err, stdout.String())
	}
	if rep.Outcome != prgate.OutcomeError {
		t.Fatalf("outcome=%s want error", rep.Outcome)
	}
	mdBytes, err := os.ReadFile(mdPath)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(mdBytes), "internal-secret-stacktrace-123") {
		t.Fatalf("markdown leaked raw remote_blast_error:\n%s", mdBytes)
	}

	// Missing waylode-mcp under --remote-collision=enforce also returns ExitError.
	// Keep git available on PATH so pr-gate reaches the remote collision check.
	gitPath, err := exec.LookPath("git")
	if err != nil {
		t.Fatalf("locate git: %v", err)
	}
	restrictedBin := t.TempDir()
	if err := os.Symlink(gitPath, filepath.Join(restrictedBin, "git")); err != nil {
		t.Fatalf("symlink git: %v", err)
	}
	t.Setenv("PATH", restrictedBin)
	t.Setenv("HOME", t.TempDir())
	t.Setenv("WAYLODE_MCP_BIN", "")
	stdout2, restoreOut2 := swapStdout(t)
	stderr2, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--mode", "enforce",
		"--remote-collision", "enforce",
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr2()
	restoreOut2()

	if code2 != prgate.ExitError {
		t.Fatalf("missing waylode-mcp under --remote-collision=enforce: exit=%d want %d\nstderr=%s\nstdout=%s", code2, prgate.ExitError, stderr2.String(), stdout2.String())
	}
	var rep2 prgate.Report
	if err := json.Unmarshal(stdout2.Bytes(), &rep2); err != nil {
		t.Fatalf("unmarshal missing-waylode report: %v\n%s", err, stdout2.String())
	}
	foundGate := false
	for _, g := range rep2.GatesRun {
		if g == "remote_collision" {
			foundGate = true
		}
	}
	if !foundGate {
		t.Fatalf("expected remote_collision in gates_run, got %v", rep2.GatesRun)
	}
	foundUnavailable := false
	for _, d := range rep2.Degraded {
		if d.Code == "remote_collision_checker_unavailable" {
			foundUnavailable = true
		}
	}
	if !foundUnavailable {
		t.Fatalf("expected remote_collision_checker_unavailable in degraded, got %+v", rep2.Degraded)
	}
}

func TestResolvePRGateWaylodeMCPRefusesRepoOwnedSymlink(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("symlinks require unix")
	}
	repo := t.TempDir()
	extDir := t.TempDir()
	extBin := filepath.Join(extDir, "waylode-real")
	if err := os.WriteFile(extBin, []byte("#!/bin/sh\nprintf '{}'\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	repoBinDir := filepath.Join(repo, "bin")
	if err := os.MkdirAll(repoBinDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(extBin, filepath.Join(repoBinDir, "waylode-mcp")); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", repoBinDir)
	t.Setenv("HOME", t.TempDir())
	t.Setenv("WAYLODE_MCP_BIN", "")

	if bin, _, err := resolvePRGateWaylodeMCP(repo, ""); err == nil {
		t.Fatalf("expected resolvePRGateWaylodeMCP to refuse repo-owned symlink, got %q", bin)
	}
}

func TestMCPRegistryAndPoolWireRemoteOwnershipTracker(t *testing.T) {
	root := t.TempDir()
	var buf bytes.Buffer
	reg := newMCPRegistry(root, nil, &buf)
	t.Cleanup(reg.Close)
	if reg.Lease == nil || reg.Lease.RemoteOwnership == nil || reg.DeltaBroker == nil {
		t.Fatalf("newMCPRegistry did not wire RemoteOwnershipTracker and DeltaBroker")
	}

	pool := newMCPRegistryPool(&buf, "test")
	t.Cleanup(pool.Close)
	pooled, err := pool.Get(root)
	if err != nil {
		t.Fatalf("pool.Get: %v", err)
	}
	if pooled.Lease == nil || pooled.Lease.RemoteOwnership == nil || pooled.DeltaBroker == nil {
		t.Fatalf("newMCPRegistryPool did not wire RemoteOwnershipTracker and DeltaBroker")
	}
}
