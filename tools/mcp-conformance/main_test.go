package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// TestHelperProcess is invoked as a subprocess by tests to simulate an MCP
// stdio server with configurable behavior.
func TestHelperProcess(t *testing.T) {
	mode := os.Getenv("MCP_CONFORMANCE_HELPER_MODE")
	if mode == "" {
		return
	}
	defer os.Exit(0)

	switch mode {
	case "hang":
		time.Sleep(30 * time.Second)
		return
	}

	sc := bufio.NewScanner(os.Stdin)
	if !sc.Scan() {
		return
	}
	var req struct {
		ID     any            `json:"id"`
		Method string         `json:"method"`
		Params map[string]any `json:"params"`
	}
	if err := json.Unmarshal(sc.Bytes(), &req); err != nil {
		return
	}

	var resp map[string]any
	switch mode {
	case "ok":
		switch req.Method {
		case "initialize":
			resp = map[string]any{
				"jsonrpc": "2.0",
				"id":      req.ID,
				"result":  map[string]any{"protocolVersion": "2025-11-25"},
			}
		case "server/discover":
			resp = map[string]any{
				"jsonrpc": "2.0",
				"id":      req.ID,
				"result":  map[string]any{"supportedVersions": []string{"2026-07-28"}},
			}
		case "bad/method":
			resp = map[string]any{
				"jsonrpc": "2.0",
				"id":      req.ID,
				"error": map[string]any{
					"code":    -32601,
					"message": "method not found",
				},
			}
		default:
			resp = map[string]any{
				"jsonrpc": "2.0",
				"id":      req.ID,
				"result":  map[string]any{"resultType": "complete"},
			}
		}
	case "wrong-path":
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"result":  map[string]any{"supportedVersions": []string{"1999-01-01"}},
		}
	case "wrong-error-code":
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"error": map[string]any{
				"code":    -32602,
				"message": "wrong error code",
			},
		}
	case "pid":
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"result":  map[string]any{"pid": os.Getpid()},
		}
	}

	data, _ := json.Marshal(resp)
	_, _ = fmt.Fprintln(os.Stdout, string(data))
}

func TestAt(t *testing.T) {
	doc := map[string]any{
		"result": map[string]any{
			"supportedVersions": []any{"2026-07-28", "2025-11-25"},
			"nested":            map[string]any{"ok": true},
		},
	}

	if got, ok := at(doc, "result.supportedVersions.0"); !ok || got != "2026-07-28" {
		t.Fatalf("got (%v, %v), want (2026-07-28, true)", got, ok)
	}
	if got, ok := at(doc, "result.nested.ok"); !ok || got != true {
		t.Fatalf("got (%v, %v), want (true, true)", got, ok)
	}
	if _, ok := at(doc, "result.supportedVersions.9"); ok {
		t.Fatalf("out-of-bounds index should return false")
	}
	if _, ok := at(doc, "result.missing"); ok {
		t.Fatalf("missing key should return false")
	}
}

func writeTempTranscript(t *testing.T, tr transcript) string {
	t.Helper()
	data, err := json.Marshal(tr)
	if err != nil {
		t.Fatal(err)
	}
	p := filepath.Join(t.TempDir(), "transcript.json")
	if err := os.WriteFile(p, data, 0o600); err != nil {
		t.Fatal(err)
	}
	return p
}

func intPtr(v int) *int { return &v }

func TestRunCLIPasses(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "ok")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "initialize returns newest",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": map[string]any{}},
				Expect:  map[string]any{"result.protocolVersion": "2025-11-25"},
			},
			{
				Name:    "discover lists modern",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": map[string]any{}},
				Expect:  map[string]any{"result.supportedVersions.0": "2026-07-28"},
			},
			{
				Name:      "unknown method fails",
				Request:   map[string]any{"jsonrpc": "2.0", "id": 1, "method": "bad/method", "params": map[string]any{}},
				ErrorCode: intPtr(-32601),
			},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--timeout", "5s",
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("exit code = %d, want 0\nstdout:\n%s\nstderr:\n%s", code, stdout.String(), stderr.String())
	}
	if !strings.Contains(stdout.String(), "PASS: 3/3 cases passed") {
		t.Fatalf("unexpected stdout:\n%s", stdout.String())
	}
}

func TestRunCLIReportsFailingCaseAndPath(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "wrong-path")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "discover lists modern",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": map[string]any{}},
				Expect:  map[string]any{"result.supportedVersions.0": "2026-07-28"},
			},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code == 0 {
		t.Fatalf("expected non-zero exit code, got 0")
	}
	out := stdout.String()
	if !strings.Contains(out, "discover lists modern") || !strings.Contains(out, "result.supportedVersions.0") {
		t.Fatalf("failure output must report case name and JSON path, got:\n%s", out)
	}
}

func TestRunCLIReportsFailingErrorCode(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "wrong-error-code")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:      "modern initialize rejected",
				Request:   map[string]any{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": map[string]any{}},
				ErrorCode: intPtr(-32601),
			},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code == 0 {
		t.Fatalf("expected non-zero exit code, got 0")
	}
	out := stdout.String()
	if !strings.Contains(out, "modern initialize rejected") || !strings.Contains(out, "error.code") {
		t.Fatalf("failure output must report case name and error.code, got:\n%s", out)
	}
}

func TestRunCLIEnforcesPerCaseTimeout(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "hang")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "hung server times out",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": map[string]any{}},
				Expect:  map[string]any{"result.resultType": "complete"},
			},
		},
	})

	start := time.Now()
	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--timeout", "200ms",
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	elapsed := time.Since(start)
	if code == 0 {
		t.Fatalf("expected non-zero exit code on timeout, got 0")
	}
	if elapsed > 3*time.Second {
		t.Fatalf("timeout took %s, expected < 3s", elapsed)
	}
	if !strings.Contains(stdout.String(), "timeout") {
		t.Fatalf("expected timeout in output, got:\n%s", stdout.String())
	}
}

func TestEachCaseSpawnsFreshProcess(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "pid")
	req := map[string]any{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": map[string]any{}}

	ctx1, cancel1 := contextWithTestTimeout(t)
	defer cancel1()
	r1, _, err := exchangeStdio(ctx1, os.Args[0], []string{"-test.run=TestHelperProcess"}, req)
	if err != nil {
		t.Fatal(err)
	}

	ctx2, cancel2 := contextWithTestTimeout(t)
	defer cancel2()
	r2, _, err := exchangeStdio(ctx2, os.Args[0], []string{"-test.run=TestHelperProcess"}, req)
	if err != nil {
		t.Fatal(err)
	}

	pid1, _ := at(r1, "result.pid")
	pid2, _ := at(r2, "result.pid")
	if pid1 == nil || pid2 == nil || pid1 == pid2 {
		t.Fatalf("expected distinct PIDs per case, got pid1=%v pid2=%v", pid1, pid2)
	}
}

func contextWithTestTimeout(t *testing.T) (context.Context, context.CancelFunc) {
	t.Helper()
	return context.WithTimeout(context.Background(), 5*time.Second)
}
