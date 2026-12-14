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
			buildID := os.Getenv(helperBuildIDEnv)
			initResult := `{}`
			if buildID != "" {
				initResult = `{"serverInfo":{"name":"x","version":"0.2.5","buildId":"` + buildID + `"}}`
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

func TestProbeFailsOnBuildIDSkew(t *testing.T) {
	spec := fakeServer(t, []string{"a", "b"}, []string{"a", "b"})
	spec.env = append(spec.env, helperBuildIDEnv+"=oldbuild1111")
	spec.wantBuildID = "newbuild2222"

	got := probeMCPServer(context.Background(), spec, 10*time.Second)
	if got.Status != "failed" || !strings.Contains(got.Reason, "build-ID skew") {
		t.Fatalf("expected build-ID skew failure, got %+v", got)
	}
	if got.BuildID != "oldbuild1111" {
		t.Fatalf("BuildID = %q, want %q", got.BuildID, "oldbuild1111")
	}

	// Matching build ID succeeds.
	spec.wantBuildID = "oldbuild1111"
	okProbe := probeMCPServer(context.Background(), spec, 10*time.Second)
	if okProbe.Status != "ok" {
		t.Fatalf("expected ok with matching build ID, got %+v", okProbe)
	}
}

func TestBuildMCPServerSpecsUsesHostInventoryAndFallsBack(t *testing.T) {
	root := t.TempDir()
	existingBin := filepath.Join(root, "real-bin")
	if err := os.WriteFile(existingBin, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	missingBin := filepath.Join(root, "deleted-bin")
	existsTrue := true
	existsFalse := false

	// 1. With host inventory containing unique & duplicate entries plus a deleted binary.
	inv := &devmapDoctorInventory{}
	inv.Build.ID = "abc123456789"
	inv.HostMCPBinaries.Devcouncil = []hostInventoryEntry{
		{Path: existingBin, Source: "~/.cursor/mcp.json", Exists: &existsTrue},
		{Path: existingBin, Source: "~/.claude.json", Exists: &existsTrue},
		{Path: missingBin, Source: ".mcp.json", Exists: &existsFalse},
	}
	inv.HostMCPBinaries.Devmap = []hostInventoryEntry{
		{Path: existingBin, Source: "~/.claude.json", Exists: &existsTrue},
	}

	specs := buildMCPServerSpecs(root, "/fallback/devcouncil", nil, "/fallback/devmap", nil, inv)
	if len(specs) != 3 {
		t.Fatalf("expected 3 deduplicated specs (2 devcouncil + 1 devmap), got %d: %+v", len(specs), specs)
	}
	if specs[0].name != "devcouncil" || specs[0].bin != existingBin || specs[0].notRun != "" {
		t.Fatalf("unexpected spec[0]: %+v", specs[0])
	}
	if specs[1].name != "devcouncil" || specs[1].bin != missingBin || !strings.Contains(specs[1].notRun, "missing") {
		t.Fatalf("expected deleted host-configured binary to be marked notRun, got %+v", specs[1])
	}
	if specs[2].name != "devmap" || specs[2].bin != existingBin || specs[2].wantBuildID != "abc123456789" {
		t.Fatalf("unexpected spec[2]: %+v", specs[2])
	}

	// 2. Without host inventory, falls back to selfBin and devmapBin.
	fallback := buildMCPServerSpecs(root, "/fallback/devcouncil", nil, "/fallback/devmap", nil, nil)
	if len(fallback) != 2 {
		t.Fatalf("expected 2 fallback specs, got %d: %+v", len(fallback), fallback)
	}
	if fallback[0].bin != "/fallback/devcouncil" || fallback[1].bin != "/fallback/devmap" {
		t.Fatalf("unexpected fallback specs: %+v", fallback)
	}
}
