//go:build unix

package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json/jsontext"
	json "encoding/json/v2"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// helperServerEnv gates TestHelperMCPServer: the test binary re-runs itself as
// the fake server, so the fake decodes frames instead of pattern-matching them.
const (
	helperServerEnv  = "DEVCOUNCIL_TEST_MCP_FAKE"
	helperToolsEnv   = "DEVCOUNCIL_TEST_MCP_FAKE_TOOLS"
	helperBuildIDEnv = "DEVCOUNCIL_TEST_MCP_FAKE_BUILD_ID"
)

// fakeServer returns a spec for a server that answers initialize and
// tools/list with the given tools, or never answers when tools is nil.
func fakeServer(t *testing.T, tools []string, want []string) mcpServerSpec {
	t.Helper()
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	env := []string{helperServerEnv + "=1"}
	if tools != nil {
		env = append(env, helperToolsEnv+"="+strings.Join(tools, ","))
	}
	return mcpServerSpec{name: "x", bin: self, args: []string{"-test.run=^TestHelperMCPServer$"}, env: env, want: want}
}

// TestHelperMCPServer is the fake server's process body, not a test: it is
// inert unless the spec's environment asks for it.
func TestHelperMCPServer(t *testing.T) {
	if os.Getenv(helperServerEnv) != "1" {
		t.Skip("runs only as the fake MCP server's process")
	}
	tools, answers := os.LookupEnv(helperToolsEnv)
	if !answers {
		_, _ = io.Copy(io.Discard, os.Stdin)
		os.Exit(0)
	}
	buildID := os.Getenv(helperBuildIDEnv)
	var list []string
	for _, name := range strings.Split(tools, ",") {
		if name != "" {
			list = append(list, `{"name":"`+name+`"}`)
		}
	}
	in := bufio.NewScanner(os.Stdin)
	in.Buffer(nil, 1<<20)
	out := os.Stdout
	for in.Scan() {
		var req struct {
			ID     jsontext.Value `json:"id"`
			Method string         `json:"method"`
		}
		if json.Unmarshal(in.Bytes(), &req) != nil {
			continue
		}
		switch req.Method {
		case "initialize":
			initResult := `{}`
			if buildID != "" {
				initResult = `{"serverInfo":{"name":"fake","version":"0.2.5","buildId":"` + buildID + `"}}`
			}
			fmt.Fprintf(out, "%s\n%s\n", `{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}`, `{"jsonrpc":"2.0","id":`+string(req.ID)+`,"result":`+initResult+`}`)
		case "tools/list":
			fmt.Fprintf(out, "%s\n", `{"jsonrpc":"2.0","id":`+string(req.ID)+`,"result":{"tools":[`+strings.Join(list, ",")+`]}}`)
		}
	}
	os.Exit(0)
}

// A server may receive a frame's members in any order (the probe now writes
// them deterministically, but other clients need not). The fake must answer
// from the decoded id, not from where the text sits; with a substring-matching fake the
// probe tests hung to their budget on a fraction of runs, loaded or not.
func TestFakeServerAnswersWhereverIDSitsInTheFrame(t *testing.T) {
	cases := []struct {
		frame, wantID string
	}{
		{`{"jsonrpc":"2.0","id":1,"method":"initialize"}`, "1"},
		{`{"jsonrpc":"2.0","method":"initialize","id":1}`, "1"},
		{`{"method":"initialize","id":1,"jsonrpc":"2.0"}`, "1"},
		{`{"jsonrpc":"2.0","id": 1,"method":"initialize"}`, "1"},
		{`{"jsonrpc":"2.0","method":"initialize","id" : 1 }`, "1"},
		{`{"jsonrpc":"2.0","id":2,"method":"tools/list"}`, "2"},
		{`{"jsonrpc":"2.0","method":"tools/list","id":2}`, "2"},
		{`{"id":2,"method":"tools/list","jsonrpc":"2.0"}`, "2"},
		{`{"jsonrpc":"2.0","id":12,"method":"tools/list"}`, "12"},
		{`{"jsonrpc":"2.0","method":"tools/list","id":12}`, "12"},
		{`{"jsonrpc":"2.0","method":"tools/list","params":{"id":2},"id":7}`, "7"},
		{`{"jsonrpc":"2.0","params":{"id":1},"id":9,"method":"initialize"}`, "9"},
	}
	for _, c := range cases {
		spec := fakeServer(t, []string{"a"}, nil)
		ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, spec.bin, spec.args...)
		cmd.WaitDelay = 2 * time.Second
		cmd.Env = append(os.Environ(), spec.env...)
		cmd.Stdin = strings.NewReader(c.frame + "\n")
		out, err := cmd.Output()
		if err != nil {
			t.Fatalf("frame %s: %v", c.frame, err)
		}
		var answered bool
		for _, line := range strings.Split(string(out), "\n") {
			var r struct {
				ID jsontext.Value `json:"id"`
			}
			if json.Unmarshal([]byte(line), &r) == nil && string(r.ID) == c.wantID {
				answered = true
			}
		}
		if !answered {
			t.Errorf("frame %s was not answered with id %s: %q", c.frame, c.wantID, out)
		}
	}
}

// sendFrame writes JSON-RPC frames built from maps. encoding/json/v2 emits a
// map's members in iteration order unless told otherwise, so the same frame
// reached a server with its members in a different order from one probe to the
// next: the id came last about one time in three, and a server that matches on
// the id as it reads the line never saw a request it could answer. The probe
// then waited out its whole budget and reported "no answer".
func TestSendFrameWritesTheSameBytesEveryTime(t *testing.T) {
	frames := map[string]map[string]any{
		"initialize": {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": map[string]any{
			"protocolVersion": mcpProbeProtocol, "capabilities": map[string]any{},
			"clientInfo": map[string]any{"name": "devcouncil-doctor", "version": "test"},
		}},
		"notification": {"jsonrpc": "2.0", "method": "notifications/initialized"},
		"tools/list":   {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
	}
	for name, frame := range frames {
		var first []byte
		for i := 0; i < 300; i++ {
			var buf bytes.Buffer
			if err := sendFrame(&buf, frame); err != nil {
				t.Fatalf("%s: %v", name, err)
			}
			if first == nil {
				first = buf.Bytes()
				if !jsontext.Value(first).IsValid() || !bytes.HasSuffix(first, []byte("\n")) {
					t.Fatalf("%s: not one JSON line: %q", name, first)
				}
				continue
			}
			if !bytes.Equal(first, buf.Bytes()) {
				t.Fatalf("%s: write %d differs from write 0:\n%s\n%s", name, i, first, buf.Bytes())
			}
		}
	}
}

func TestProbeReportsAServerThatAnswers(t *testing.T) {
	got := probeMCPServer(context.Background(), fakeServer(t, []string{"a", "b"}, []string{"a", "b"}), 10*time.Second)
	if got.Status != "ok" || got.Tools != 2 {
		t.Fatalf("probe = %+v", got)
	}
}

func TestProbeNamesToolsTheServerDoesNotServe(t *testing.T) {
	got := probeMCPServer(context.Background(), fakeServer(t, []string{"a", "c"}, []string{"a", "b"}), 10*time.Second)
	if got.Status != "failed" || strings.Join(got.MissingTools, ",") != "b" || strings.Join(got.ExtraTools, ",") != "c" {
		t.Fatalf("probe = %+v", got)
	}
}

func TestProbeOfAHungServerFailsWithinItsBudget(t *testing.T) {
	started := time.Now()
	got := probeMCPServer(context.Background(), fakeServer(t, nil, nil), 500*time.Millisecond)
	if got.Status != "failed" || !strings.Contains(got.Reason, "no answer within 500ms") {
		t.Fatalf("probe = %+v", got)
	}
	if elapsed := time.Since(started); elapsed > 10*time.Second {
		t.Fatalf("a hung server held the probe %s past a 500ms budget", elapsed)
	}
}

func TestProbeThatCouldNotStartIsNotRunNeverOK(t *testing.T) {
	for _, spec := range []mcpServerSpec{
		{name: "missing", notRun: "devmap binary not found"},
		{name: "unrunnable", bin: filepath.Join(t.TempDir(), "absent")},
	} {
		got := probeMCPServer(context.Background(), spec, time.Second)
		if got.Status != "not_run" || got.Reason == "" {
			t.Errorf("%s: probe = %+v", spec.name, got)
		}
	}
}

func TestProbeDetectsBuildIDSkewAndNamesConfig(t *testing.T) {
	spec := fakeServer(t, []string{"a", "b"}, []string{"a", "b"})
	spec.env = append(spec.env, helperBuildIDEnv+"=old-build-111")
	spec.expectedBuildID = "new-build-222"
	spec.configSources = []string{"claude_code: ~/.claude.json"}

	got := probeMCPServer(context.Background(), spec, 10*time.Second)
	if got.Status != "failed" {
		t.Fatalf("expected failed on build_id skew, got %+v", got)
	}
	if got.BuildID != "old-build-111" || got.ExpectedBuildID != "new-build-222" {
		t.Fatalf("unexpected build IDs in probe: %+v", got)
	}
	if !strings.Contains(got.Reason, "build_id skew") || !strings.Contains(got.Reason, "claude_code: ~/.claude.json") {
		t.Fatalf("reason should mention build_id skew and offending config, got %q", got.Reason)
	}

	// Matching build ID passes.
	spec.expectedBuildID = "old-build-111"
	ok := probeMCPServer(context.Background(), spec, 10*time.Second)
	if ok.Status != "ok" || ok.BuildID != "old-build-111" {
		t.Fatalf("expected ok when build IDs match, got %+v", ok)
	}
}

func TestMCPServersFromInventoryDeduplicatesAndFlagsMissing(t *testing.T) {
	inv := &devmapDoctorInventory{
		HostMCPServers: []hostMCPServerEntry{
			{
				Server:          "devcouncil",
				Host:            "claude_code",
				ConfigLabel:     "~/.claude.json",
				Command:         "/opt/old/devcouncil",
				ResolvedCommand: "/opt/old/devcouncil",
				Exists:          false,
			},
			{
				Server:          "devcouncil",
				Host:            "cursor",
				ConfigLabel:     "~/.cursor/mcp.json",
				Command:         "/opt/old/devcouncil",
				ResolvedCommand: "/opt/old/devcouncil",
				Exists:          false,
			},
		},
	}
	inv.Build.ID = "devmap-build-abc"

	specs := mcpServersFromInventory("/tmp/repo", "/usr/bin/devcouncil", nil, "/usr/bin/devmap", nil, inv)
	if len(specs) != 2 {
		t.Fatalf("expected 2 specs (1 deduplicated devcouncil + 1 fallback devmap), got %d: %+v", len(specs), specs)
	}
	dc := specs[0]
	if dc.name != "devcouncil" || dc.bin != "/opt/old/devcouncil" {
		t.Fatalf("unexpected devcouncil spec: %+v", dc)
	}
	if len(dc.configSources) != 2 {
		t.Fatalf("expected 2 merged config sources, got %+v", dc.configSources)
	}
	if !strings.Contains(dc.notRun, "claude_code: ~/.claude.json") || !strings.Contains(dc.notRun, "cursor: ~/.cursor/mcp.json") {
		t.Fatalf("expected notRun to name both offending configs, got %q", dc.notRun)
	}
	dm := specs[1]
	if dm.name != "devmap" || dm.bin != "/usr/bin/devmap" || dm.expectedBuildID != "devmap-build-abc" {
		t.Fatalf("unexpected fallback devmap spec: %+v", dm)
	}
}

func TestDevCouncilMCPSymlinkFlipRefusalAndLeaseLifecycle(t *testing.T) {
	dir := t.TempDir()
	binV1 := filepath.Join(dir, "devcouncil-v1")
	binV2 := filepath.Join(dir, "devcouncil-v2")
	linkPath := filepath.Join(dir, "devcouncil")
	runtimeDir := filepath.Join(dir, "runtime")
	if err := os.MkdirAll(runtimeDir, 0o700); err != nil {
		t.Fatal(err)
	}

	buildCmd := exec.Command("go", "build", "-o", binV1, ".")
	if out, err := buildCmd.CombinedOutput(); err != nil {
		t.Fatalf("go build devcouncil failed: %v\n%s", err, out)
	}
	data, err := os.ReadFile(binV1)
	if err != nil {
		t.Fatal(err)
	}
	// Make v2 slightly different size so both symlink target and size change.
	if err := os.WriteFile(binV2, append(data, '\n'), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(binV1, linkPath); err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, linkPath, "mcp")
	cmd.Env = append(os.Environ(),
		"XDG_RUNTIME_DIR="+runtimeDir,
		"DEVCOUNCIL_PROJECT_ROOT="+dir,
	)
	stdin, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatalf("start devcouncil mcp: %v", err)
	}
	defer func() {
		_ = stdin.Close()
		_ = cmd.Wait()
	}()

	reader := bufio.NewReaderSize(stdout, 64*1024)
	if err := sendFrame(stdin, map[string]any{
		"jsonrpc": "2.0",
		"id":      1,
		"method":  "initialize",
		"params": map[string]any{
			"protocolVersion": mcpProbeProtocol,
			"capabilities":    map[string]any{},
			"clientInfo":      map[string]any{"name": "test", "version": "0"},
		},
	}); err != nil {
		t.Fatal(err)
	}
	initRes, err := readReply(ctx, reader, 1, 10*time.Second)
	if err != nil {
		t.Fatalf("initialize failed: %v", err)
	}
	var initPayload struct {
		ServerInfo struct {
			BuildID string `json:"buildId"`
		} `json:"serverInfo"`
	}
	if err := json.Unmarshal(initRes, &initPayload); err != nil {
		t.Fatalf("unmarshal initialize result: %v", err)
	}
	if initPayload.ServerInfo.BuildID == "" {
		t.Fatalf("expected non-empty serverInfo.buildId in %s", initRes)
	}

	// Verify lease file exists while running.
	leasePath := filepath.Join(runtimeDir, "devcouncil", "leases", fmt.Sprintf("devcouncil-mcp-%d.json", cmd.Process.Pid))
	if _, err := os.Stat(leasePath); err != nil {
		t.Fatalf("expected lease file %s to exist: %v", leasePath, err)
	}

	// Flip symlink atomically to v2.
	tmpLink := filepath.Join(dir, "devcouncil.tmp")
	if err := os.Symlink(binV2, tmpLink); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(tmpLink, linkPath); err != nil {
		t.Fatal(err)
	}

	// Tool call after symlink flip must be refused with binary_replaced.
	if err := sendFrame(stdin, map[string]any{
		"jsonrpc": "2.0",
		"id":      2,
		"method":  "tools/call",
		"params": map[string]any{
			"name":      "devcouncil_health",
			"arguments": map[string]any{},
		},
	}); err != nil {
		t.Fatal(err)
	}
	callRes, err := readReply(ctx, reader, 2, 10*time.Second)
	if err != nil {
		t.Fatalf("tools/call failed: %v", err)
	}
	var toolResp struct {
		IsError bool `json:"isError"`
		Content []struct {
			Text string `json:"text"`
		} `json:"content"`
	}
	if err := json.Unmarshal(callRes, &toolResp); err != nil {
		t.Fatalf("unmarshal tools/call result: %v", err)
	}
	if !toolResp.IsError || len(toolResp.Content) == 0 || !strings.Contains(toolResp.Content[0].Text, "binary_replaced:") {
		t.Fatalf("expected binary_replaced error after symlink flip, got: %s", callRes)
	}

	// Close stdin and verify clean exit removes lease file.
	_ = stdin.Close()
	if err := cmd.Wait(); err != nil {
		t.Fatalf("devcouncil mcp clean exit failed: %v", err)
	}
	if _, err := os.Stat(leasePath); !os.IsNotExist(err) {
		t.Fatalf("expected lease file %s to be removed on clean exit, stat err=%v", leasePath, err)
	}
}
