package mcp

import (
	"bufio"
	"bytes"
	"encoding/json"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
)

func TestShouldRefuseForNewBinary(t *testing.T) {
	now := time.Now().UTC().Truncate(time.Second)
	base := binaryIdentity{
		launchPath:   "/usr/local/bin/devcouncil",
		launchTarget: "/opt/devcouncil-v1/devcouncil",
		launchSize:   1000,
		launchMod:    now,
		launchOK:     true,
		exePath:      "/opt/devcouncil-v1/devcouncil",
		exeTarget:    "/opt/devcouncil-v1/devcouncil",
		exeSize:      1000,
		exeMod:       now,
		exeOK:        true,
		known:        true,
	}

	if shouldRefuseForNewBinary(base, base) {
		t.Fatal("unchanged binary identity must not refuse")
	}

	if shouldRefuseForNewBinary(binaryIdentity{}, binaryIdentity{}) {
		t.Fatal("undeterminable identities must never refuse")
	}

	symlinkFlipped := base
	symlinkFlipped.launchTarget = "/opt/devcouncil-v2/devcouncil"
	if !shouldRefuseForNewBinary(base, symlinkFlipped) {
		t.Fatal("symlink target change must refuse")
	}

	sizeChanged := base
	sizeChanged.exeSize = 2000
	if !shouldRefuseForNewBinary(base, sizeChanged) {
		t.Fatal("size change must refuse")
	}

	mtimeChanged := base
	mtimeChanged.exeMod = now.Add(5 * time.Second)
	if !shouldRefuseForNewBinary(base, mtimeChanged) {
		t.Fatal("mtime change must refuse")
	}

	deleted := base
	deleted.exeOK = false
	if !shouldRefuseForNewBinary(base, deleted) {
		t.Fatal("deleted executable must refuse")
	}
}

func TestServerRefusesToolCallsWhenBinaryReplaced(t *testing.T) {
	now := time.Now().UTC().Truncate(time.Second)
	beforeID := binaryIdentity{
		launchPath:   "/usr/local/bin/devcouncil",
		launchTarget: "/opt/v1/devcouncil",
		launchSize:   100,
		launchMod:    now,
		launchOK:     true,
		exePath:      "/opt/v1/devcouncil",
		exeTarget:    "/opt/v1/devcouncil",
		exeSize:      100,
		exeMod:       now,
		exeOK:        true,
		known:        true,
	}
	afterID := beforeID
	afterID.launchTarget = "/opt/v2/devcouncil"

	var replaced atomic.Bool
	pr, pw := io.Pipe()
	outR, outW := io.Pipe()

	reg := devcouncil.NewRegistry(t.TempDir(), nil, nil)
	srv := &Server{
		Registry: reg,
		In:       pr,
		Out:      outW,
		Err:      io.Discard,
		binaryIdentityFn: func() binaryIdentity {
			if replaced.Load() {
				return afterID
			}
			return beforeID
		},
	}
	done := make(chan error, 1)
	go func() {
		err := srv.Serve()
		_ = outW.Close()
		done <- err
	}()

	reader := bufio.NewScanner(outR)
	reader.Buffer(nil, 1<<20)
	ask := func(frame map[string]any) map[string]any {
		t.Helper()
		b, err := json.Marshal(frame)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := pw.Write(append(b, '\n')); err != nil {
			t.Fatal(err)
		}
		if !reader.Scan() {
			t.Fatalf("no reply for frame %s (err=%v)", b, reader.Err())
		}
		var resp map[string]any
		if err := json.Unmarshal(reader.Bytes(), &resp); err != nil {
			t.Fatal(err)
		}
		return resp
	}

	// initialize exposes buildId.
	initResp := ask(map[string]any{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": map[string]any{}})
	resMap, _ := initResp["result"].(map[string]any)
	infoMap, _ := resMap["serverInfo"].(map[string]any)
	if got, _ := infoMap["buildId"].(string); got != version.BuildID() {
		t.Fatalf("serverInfo.buildId = %q, want %q", got, version.BuildID())
	}

	// Before replacement, a tool call reaches the registry (no binary_replaced refusal).
	callReq := map[string]any{
		"jsonrpc": "2.0",
		"id":      2,
		"method":  "tools/call",
		"params":  map[string]any{"name": "devcouncil_nonexistent_probe", "arguments": map[string]any{}},
	}
	beforeResp := ask(callReq)
	if text := extractToolText(beforeResp); strings.HasPrefix(text, "binary_replaced:") {
		t.Fatalf("unexpected binary_replaced before replacement: %s", text)
	}

	// Flip the binary identity.
	replaced.Store(true)

	callReq["id"] = 3
	afterResp := ask(callReq)
	afterRes, _ := afterResp["result"].(map[string]any)
	if isErr, _ := afterRes["isError"].(bool); !isErr {
		t.Fatalf("expected isError=true after binary replacement, got %v", afterResp)
	}
	text := extractToolText(afterResp)
	if !strings.HasPrefix(text, "binary_replaced:") || !strings.Contains(text, "/usr/local/bin/devcouncil") {
		t.Fatalf("expected binary_replaced message naming executable, got %q", text)
	}

	// ping still answers.
	pingResp := ask(map[string]any{"jsonrpc": "2.0", "id": 4, "method": "ping"})
	if pingResp["error"] != nil {
		t.Fatalf("ping failed after binary replacement: %v", pingResp)
	}

	_ = pw.Close()
	if err := <-done; err != nil && err != io.EOF {
		t.Fatalf("Serve returned error: %v", err)
	}
}

func extractToolText(resp map[string]any) string {
	res, _ := resp["result"].(map[string]any)
	content, _ := res["content"].([]any)
	if len(content) == 0 {
		return ""
	}
	first, _ := content[0].(map[string]any)
	text, _ := first["text"].(string)
	return text
}

const symlinkHelperEnv = "DEVCOUNCIL_TEST_SYMLINK_MCP_SERVER"

// TestHelperSymlinkMCPServer runs a real mcp.Server over stdio when invoked by
// TestLinuxSymlinkFlipRefusesDevcouncilMCPCalls.
func TestHelperSymlinkMCPServer(t *testing.T) {
	if os.Getenv(symlinkHelperEnv) != "1" {
		t.Skip("helper process only")
	}
	reg := devcouncil.NewRegistry(t.TempDir(), nil, nil)
	srv := &Server{Registry: reg, In: os.Stdin, Out: os.Stdout, Err: os.Stderr}
	_ = srv.Serve()
	os.Exit(0)
}

func TestLinuxSymlinkFlipRefusesDevcouncilMCPCalls(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("symlink-flip test requires unix symlinks")
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	v1Dir := filepath.Join(dir, "v1")
	v2Dir := filepath.Join(dir, "v2")
	binDir := filepath.Join(dir, "bin")
	for _, d := range []string{v1Dir, v2Dir, binDir} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	v1Bin := filepath.Join(v1Dir, "devcouncil")
	v2Bin := filepath.Join(v2Dir, "devcouncil")
	copyFile(t, self, v1Bin)
	copyFile(t, self, v2Bin)

	link := filepath.Join(binDir, "devcouncil")
	if err := os.Symlink(v1Bin, link); err != nil {
		t.Fatal(err)
	}

	cmd := exec.Command(link, "-test.run=^TestHelperSymlinkMCPServer$")
	cmd.Env = append(os.Environ(), symlinkHelperEnv+"=1")
	stdin, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = stdin.Close()
		_ = cmd.Wait()
	})

	sc := bufio.NewScanner(stdout)
	sc.Buffer(nil, 1<<20)
	ask := func(frame map[string]any) map[string]any {
		t.Helper()
		b, err := json.Marshal(frame)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := stdin.Write(append(b, '\n')); err != nil {
			t.Fatal(err)
		}
		if !sc.Scan() {
			t.Fatalf("no reply (err=%v, stderr=%s)", sc.Err(), stderr.String())
		}
		var resp map[string]any
		if err := json.Unmarshal(sc.Bytes(), &resp); err != nil {
			t.Fatal(err)
		}
		return resp
	}

	// Before symlink flip: tool call is not refused as binary_replaced.
	before := ask(map[string]any{
		"jsonrpc": "2.0",
		"id":      1,
		"method":  "tools/call",
		"params":  map[string]any{"name": "devcouncil_nonexistent_probe", "arguments": map[string]any{}},
	})
	if text := extractToolText(before); strings.HasPrefix(text, "binary_replaced:") {
		t.Fatalf("unexpected refusal before symlink flip: %s", text)
	}

	// Atomically repoint symlink from v1 -> v2.
	tmpLink := link + ".new"
	if err := os.Symlink(v2Bin, tmpLink); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(tmpLink, link); err != nil {
		t.Fatal(err)
	}

	// After symlink flip: tool call MUST be refused with binary_replaced:.
	after := ask(map[string]any{
		"jsonrpc": "2.0",
		"id":      2,
		"method":  "tools/call",
		"params":  map[string]any{"name": "devcouncil_nonexistent_probe", "arguments": map[string]any{}},
	})
	res, _ := after["result"].(map[string]any)
	if isErr, _ := res["isError"].(bool); !isErr {
		t.Fatalf("expected isError=true after symlink flip, got %v", after)
	}
	if text := extractToolText(after); !strings.HasPrefix(text, "binary_replaced:") {
		t.Fatalf("expected binary_replaced refusal after symlink flip, got %q", text)
	}
}

func copyFile(t *testing.T, src, dst string) {
	t.Helper()
	in, err := os.Open(src)
	if err != nil {
		t.Fatal(err)
	}
	defer in.Close()
	out, err := os.OpenFile(dst, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o755)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := io.Copy(out, in); err != nil {
		_ = out.Close()
		t.Fatal(err)
	}
	if err := out.Close(); err != nil {
		t.Fatal(err)
	}
}
