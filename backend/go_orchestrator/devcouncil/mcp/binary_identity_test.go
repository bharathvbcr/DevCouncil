package mcp

import (
	"bufio"
	"bytes"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
)

func TestServerRefusesToolCallsAfterSymlinkFlipUpgrade(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX symlink test")
	}
	dir := t.TempDir()
	v1 := filepath.Join(dir, "devcouncil-v1")
	v2 := filepath.Join(dir, "devcouncil-v2")
	link := filepath.Join(dir, "devcouncil")
	if err := os.WriteFile(v1, []byte("v1-binary"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(v2, []byte("v2-binary-new"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(v1, link); err != nil {
		t.Fatal(err)
	}
	v1Real, err := filepath.EvalSymlinks(v1)
	if err != nil {
		t.Fatal(err)
	}

	pr, pw := io.Pipe()
	outR, outW := io.Pipe()
	reg := devcouncil.NewRegistry(t.TempDir(), nil, nil)
	srv := &Server{
		Registry:      reg,
		In:            pr,
		Out:           outW,
		Err:           io.Discard,
		startedBinary: captureBinaryIdentityForPaths(v1Real, link),
	}
	done := make(chan error, 1)
	go func() {
		err := srv.Serve()
		_ = outW.Close()
		done <- err
	}()

	reader := bufio.NewReader(outR)
	send := func(frame map[string]any) map[string]any {
		t.Helper()
		b, err := json.Marshal(frame)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := pw.Write(append(b, '\n')); err != nil {
			t.Fatal(err)
		}
		line, err := reader.ReadBytes('\n')
		if err != nil {
			t.Fatal(err)
		}
		var resp map[string]any
		if err := json.Unmarshal(line, &resp); err != nil {
			t.Fatalf("unmarshal %q: %v", line, err)
		}
		return resp
	}

	// 1. initialize reports version and buildId.
	initResp := send(map[string]any{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": map[string]any{}})
	result, _ := initResp["result"].(map[string]any)
	info, _ := result["serverInfo"].(map[string]any)
	if info["version"] != version.Version {
		t.Fatalf("serverInfo.version = %v, want %q", info["version"], version.Version)
	}
	if bid, _ := info["buildId"].(string); bid == "" {
		t.Fatalf("serverInfo.buildId must be non-empty, got %v", info)
	}

	// 2. Flip symlink to v2 while leaving v1 untouched on disk.
	tmpLink := filepath.Join(dir, "devcouncil.tmp")
	if err := os.Symlink(v2, tmpLink); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(tmpLink, link); err != nil {
		t.Fatal(err)
	}

	// 3. tools/call must be refused with binary_replaced and restart guidance.
	callResp := send(map[string]any{
		"jsonrpc": "2.0",
		"id":      2,
		"method":  "tools/call",
		"params":  map[string]any{"name": "devcouncil_next_task", "arguments": map[string]any{}},
	})
	callRes, _ := callResp["result"].(map[string]any)
	if isErr, _ := callRes["isError"].(bool); !isErr {
		t.Fatalf("expected isError=true after symlink flip, got %v", callResp)
	}
	content, _ := callRes["content"].([]any)
	if len(content) == 0 {
		t.Fatalf("missing refusal content: %v", callResp)
	}
	first, _ := content[0].(map[string]any)
	text, _ := first["text"].(string)
	if !strings.HasPrefix(text, "binary_replaced:") || !strings.Contains(text, "Restart the MCP host") {
		t.Fatalf("unexpected refusal text: %q", text)
	}

	// 4. ping still succeeds after binary replacement.
	pingResp := send(map[string]any{"jsonrpc": "2.0", "id": 3, "method": "ping"})
	if pingResp["error"] != nil {
		t.Fatalf("ping must still succeed after binary replacement: %v", pingResp)
	}

	_ = pw.Close()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("server did not stop after stdin closed")
	}
}

func TestLeaseWriteAndCleanupAndPlatformDirResolution(t *testing.T) {
	dir := t.TempDir()
	bin := filepath.Join(dir, "devcouncil")
	if err := os.WriteFile(bin, []byte("exe"), 0o755); err != nil {
		t.Fatal(err)
	}
	id := captureBinaryIdentityForPaths(bin, bin)
	leaseDir := filepath.Join(dir, "leases")
	guard, err := writeLeaseIn(leaseDir, RoleDevCouncilMCP, version.Version, "abc123def456", id)
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(guard.Path())
	if err != nil {
		t.Fatal(err)
	}
	var rec ServerLeaseRecord
	if err := json.Unmarshal(raw, &rec); err != nil {
		t.Fatal(err)
	}
	if rec.SchemaVersion != LeaseSchemaVersion || rec.Role != RoleDevCouncilMCP || rec.PID != os.Getpid() || rec.BuildID != "abc123def456" {
		t.Fatalf("unexpected lease record: %+v", rec)
	}
	if err := guard.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(guard.Path()); !os.IsNotExist(err) {
		t.Fatalf("lease file was not removed on Close(): %v", err)
	}

	envMap := func(m map[string]string) func(string) string {
		return func(k string) string { return m[k] }
	}
	if got, err := resolveLeaseDirWith("linux", envMap(map[string]string{"XDG_RUNTIME_DIR": "/run/user/1000"})); err != nil || got != "/run/user/1000/devcouncil/leases" {
		t.Fatalf("linux XDG_RUNTIME_DIR: got %q, %v", got, err)
	}
	if got, err := resolveLeaseDirWith("darwin", envMap(map[string]string{"HOME": "/Users/u"})); err != nil || got != "/Users/u/Library/Caches/DevCouncil/runtime/leases" {
		t.Fatalf("darwin HOME: got %q, %v", got, err)
	}
	if got, err := resolveLeaseDirWith("windows", envMap(map[string]string{"LOCALAPPDATA": `C:\Users\u\AppData\Local`})); err != nil || !strings.Contains(got, "DevCouncil") {
		t.Fatalf("windows LOCALAPPDATA: got %q, %v", got, err)
	}
	if _, err := resolveLeaseDirWith("linux", envMap(map[string]string{LeaseDirEnv: "relative/dir"})); err == nil {
		t.Fatal("expected error for relative DEVCOUNCIL_LEASE_DIR")
	}
	_ = bytes.Buffer{}
}
