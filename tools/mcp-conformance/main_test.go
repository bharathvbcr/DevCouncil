package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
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
	exitCode := 0
	defer func() { os.Exit(exitCode) }()

	switch mode {
	case "hang":
		time.Sleep(30 * time.Second)
		return
	case "hang-with-descendant":
		// Spawn a descendant that inherits stderr and sleeps, simulating a
		// leaked child holding stderr open.
		child := exec.Command("sleep", "30")
		child.Stderr = os.Stderr
		_ = child.Start()
		time.Sleep(30 * time.Second)
		return
	case "persistent-ok", "persistent-slow", "persistent-tool-error", "persistent-notification":
		runPersistentHelper(mode)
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
	dec := json.NewDecoder(bytes.NewReader(sc.Bytes()))
	dec.UseNumber()
	if err := dec.Decode(&req); err != nil {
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
	case "nonzero-exit":
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"result":  map[string]any{"resultType": "complete"},
		}
		exitCode = 2
	case "hang-after-response":
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"result":  map[string]any{"resultType": "complete"},
		}
		data, _ := json.Marshal(resp)
		_, _ = fmt.Fprintln(os.Stdout, string(data))
		_ = os.Stdout.Close()
		time.Sleep(30 * time.Second)
		return
	case "notification-then-ok":
		notif, _ := json.Marshal(map[string]any{
			"jsonrpc": "2.0",
			"method":  "notifications/message",
			"params":  map[string]any{"level": "info", "data": "starting"},
		})
		_, _ = fmt.Fprintln(os.Stdout, string(notif))
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"result":  map[string]any{"resultType": "complete"},
		}
	case "extra-response":
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"result":  map[string]any{"resultType": "complete"},
		}
		data, _ := json.Marshal(resp)
		_, _ = fmt.Fprintln(os.Stdout, string(data))
		_, _ = fmt.Fprintln(os.Stdout, string(data))
		return
	case "error-null":
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"result":  map[string]any{"resultType": "complete"},
			"error":   nil,
		}
	case "wrong-id":
		resp = map[string]any{
			"jsonrpc": "2.0",
			"id":      999,
			"result":  map[string]any{"resultType": "complete"},
		}
	case "bad-jsonrpc":
		resp = map[string]any{
			"jsonrpc": "1.0",
			"id":      req.ID,
			"result":  map[string]any{"resultType": "complete"},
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

func TestRunCLIKillsDescendantsHoldingStderr(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("unix process group test")
	}
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "hang-with-descendant")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "hung server with descendant times out",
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
		t.Fatalf("timeout with descendant took %s, expected < 3s", elapsed)
	}
}

func TestRunCLIFailsOnNonZeroExitAfterResponse(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "nonzero-exit")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "nonzero exit fails",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": map[string]any{}},
				Expect:  map[string]any{"result.resultType": "complete"},
			},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code == 0 {
		t.Fatalf("expected non-zero exit code when server exits nonzero, got 0")
	}
	if !strings.Contains(stdout.String(), "server shutdown") {
		t.Fatalf("expected server shutdown error in output, got:\n%s", stdout.String())
	}
}

func TestRunCLIFailsOnHangAfterResponse(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "hang-after-response")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "hang after response fails",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": map[string]any{}},
				Expect:  map[string]any{"result.resultType": "complete"},
			},
		},
	})

	start := time.Now()
	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--timeout", "3s",
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	elapsed := time.Since(start)
	if code == 0 {
		t.Fatalf("expected non-zero exit code when server fails to exit, got 0")
	}
	if elapsed > 3*time.Second {
		t.Fatalf("expected grace timeout kill < 3s, took %s", elapsed)
	}
	if !strings.Contains(stdout.String(), "did not exit") {
		t.Fatalf("expected shutdown grace error, got:\n%s", stdout.String())
	}
}

func TestRunCLISkipsNotificationsBeforeResponse(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "notification-then-ok")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "notification before response passes",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": map[string]any{}},
				Expect:  map[string]any{"result.resultType": "complete"},
			},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0 when server emits notification before response, got %d\nstdout:\n%s\nstderr:\n%s", code, stdout.String(), stderr.String())
	}
}

func TestRunCLIRejectsExtraResponseFrame(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "extra-response")
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "extra response fails",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": map[string]any{}},
				Expect:  map[string]any{"result.resultType": "complete"},
			},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code == 0 {
		t.Fatalf("expected non-zero exit code on extra response frame, got 0")
	}
	if !strings.Contains(stdout.String(), "unexpected extra response frame") {
		t.Fatalf("expected extra response error, got:\n%s", stdout.String())
	}
}

func TestRunCLIRejectsMalformedEnvelopesAndErrorNull(t *testing.T) {
	cases := []struct {
		mode string
		want string
	}{
		{mode: "error-null", want: "path error"},
		{mode: "wrong-id", want: "path id"},
		{mode: "bad-jsonrpc", want: "path jsonrpc"},
	}

	for _, tc := range cases {
		t.Run(tc.mode, func(t *testing.T) {
			t.Setenv("MCP_CONFORMANCE_HELPER_MODE", tc.mode)
			p := writeTempTranscript(t, transcript{
				Contract: "test/v1",
				Cases: []transcriptCase{
					{
						Name:    tc.mode,
						Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": map[string]any{}},
						Expect:  map[string]any{"result.resultType": "complete"},
					},
				},
			})

			var stdout, stderr bytes.Buffer
			code := runCLI([]string{
				"--transcript", p,
				"--", os.Args[0], "-test.run=TestHelperProcess",
			}, &stdout, &stderr)
			if code == 0 {
				t.Fatalf("mode %s: expected non-zero exit code, got 0", tc.mode)
			}
			if !strings.Contains(stdout.String(), tc.want) {
				t.Fatalf("mode %s: expected %q in output, got:\n%s", tc.mode, tc.want, stdout.String())
			}
		})
	}
}

func TestLoadTranscriptRejectsAssertionlessCase(t *testing.T) {
	p := writeTempTranscript(t, transcript{
		Contract: "test/v1",
		Cases: []transcriptCase{
			{
				Name:    "vacuous case",
				Request: map[string]any{"jsonrpc": "2.0", "id": 1, "method": "ping"},
			},
		},
	})
	if _, err := loadTranscript(p); err == nil {
		t.Fatalf("expected error for assertionless transcript case, got nil")
	}
}

func TestRunCLIPreservesLargeIntegerRequestIDs(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "ok")
	raw := `{"contract":"test/v1","cases":[{"name":"large id","request":{"jsonrpc":"2.0","id":9007199254740993,"method":"ping","params":{}},"expect":{"result.resultType":"complete","id":9007199254740993}}]}`
	p := filepath.Join(t.TempDir(), "large-id.json")
	if err := os.WriteFile(p, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", p,
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0 for large integer ID, got %d\nstdout:\n%s\nstderr:\n%s", code, stdout.String(), stderr.String())
	}
}

func runPersistentHelper(mode string) {
	sc := bufio.NewScanner(os.Stdin)
	pid := os.Getpid()
	for sc.Scan() {
		line := bytes.TrimSpace(sc.Bytes())
		if len(line) == 0 {
			continue
		}
		var req struct {
			ID     any            `json:"id"`
			Method string         `json:"method"`
			Params map[string]any `json:"params"`
		}
		dec := json.NewDecoder(bytes.NewReader(line))
		dec.UseNumber()
		if err := dec.Decode(&req); err != nil {
			return
		}
		if req.ID == nil {
			// Notification (e.g. notifications/initialized): no response.
			continue
		}
		if mode == "persistent-notification" && req.Method == "tools/call" {
			notif, _ := json.Marshal(map[string]any{
				"jsonrpc": "2.0",
				"method":  "notifications/progress",
				"params":  map[string]any{"progress": 1},
			})
			_, _ = fmt.Fprintln(os.Stdout, string(notif))
		}
		if mode == "persistent-slow" && req.Method == "tools/call" {
			time.Sleep(25 * time.Millisecond)
		}
		var resp map[string]any
		switch req.Method {
		case "initialize":
			resp = map[string]any{
				"jsonrpc": "2.0",
				"id":      req.ID,
				"result": map[string]any{
					"protocolVersion": "2025-11-25",
					"serverInfo":      map[string]any{"name": "helper", "pid": pid},
				},
			}
		case "tools/call":
			toolName, _ := req.Params["name"].(string)
			if mode == "persistent-tool-error" && toolName == "devmap_impact" {
				resp = map[string]any{
					"jsonrpc": "2.0",
					"id":      req.ID,
					"result": map[string]any{
						"isError": true,
						"content": []any{map[string]any{"type": "text", "text": "boom"}},
					},
				}
			} else {
				resp = map[string]any{
					"jsonrpc": "2.0",
					"id":      req.ID,
					"result": map[string]any{
						"isError": false,
						"content": []any{map[string]any{"type": "text", "text": "ok"}},
						"structuredContent": map[string]any{
							"tool": toolName,
							"pid":  pid,
						},
					},
				}
			}
		default:
			resp = map[string]any{
				"jsonrpc": "2.0",
				"id":      req.ID,
				"error": map[string]any{
					"code":    -32601,
					"message": "method not found",
				},
			}
		}
		data, _ := json.Marshal(resp)
		_, _ = fmt.Fprintln(os.Stdout, string(data))
	}
}

func writeTempLatencyTranscript(t *testing.T, tr latencyTranscript) string {
	t.Helper()
	data, err := json.Marshal(tr)
	if err != nil {
		t.Fatal(err)
	}
	p := filepath.Join(t.TempDir(), "latency.json")
	if err := os.WriteFile(p, data, 0o600); err != nil {
		t.Fatal(err)
	}
	return p
}

func TestComputeLatencyStats(t *testing.T) {
	odd, err := computeLatencyStats([]time.Duration{
		50 * time.Millisecond,
		10 * time.Millisecond,
		30 * time.Millisecond,
		20 * time.Millisecond,
		40 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	if odd.Min != 10*time.Millisecond || odd.Median != 30*time.Millisecond || odd.Max != 50*time.Millisecond {
		t.Fatalf("odd stats = %+v, want min=10ms median=30ms max=50ms", odd)
	}

	even, err := computeLatencyStats([]time.Duration{
		40 * time.Millisecond,
		10 * time.Millisecond,
		30 * time.Millisecond,
		20 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	if even.Min != 10*time.Millisecond || even.Median != 25*time.Millisecond || even.Max != 40*time.Millisecond {
		t.Fatalf("even stats = %+v, want min=10ms median=25ms max=40ms", even)
	}

	if _, err := computeLatencyStats(nil); err == nil {
		t.Fatalf("expected error for empty samples")
	}
}

func TestPersistentSessionReusesSingleProcessAndSkipsNotifications(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "persistent-notification")
	sess, err := startPersistentSession(os.Args[0], []string{"-test.run=TestHelperProcess"})
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = sess.close(true) }()

	ctx1, cancel1 := contextWithTestTimeout(t)
	defer cancel1()
	initResp, _, err := sess.call(ctx1, map[string]any{
		"jsonrpc": "2.0",
		"id":      1,
		"method":  "initialize",
		"params":  map[string]any{"protocolVersion": "2025-11-25", "capabilities": map[string]any{}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := sess.notify(map[string]any{"jsonrpc": "2.0", "method": "notifications/initialized"}); err != nil {
		t.Fatal(err)
	}

	ctx2, cancel2 := contextWithTestTimeout(t)
	defer cancel2()
	callResp, _, err := sess.call(ctx2, buildToolCallRequest(2, latencyProbe{
		Name:      "devmap_search",
		Arguments: map[string]any{"query": "helper"},
	}))
	if err != nil {
		t.Fatal(err)
	}
	if err := checkToolCallResponse("devmap_search", callResp); err != nil {
		t.Fatal(err)
	}

	pid1, ok1 := at(initResp, "result.serverInfo.pid")
	pid2, ok2 := at(callResp, "result.structuredContent.pid")
	if !ok1 || !ok2 || !jsonValuesEqual(pid1, pid2) {
		t.Fatalf("expected single persistent process PID, got init=%v call=%v", pid1, pid2)
	}
	if err := sess.close(false); err != nil {
		t.Fatalf("clean close failed: %v", err)
	}
}

func TestRunCLILatencyTranscriptPasses(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "persistent-ok")
	p := writeTempLatencyTranscript(t, latencyTranscript{
		Contract: "mcp-latency/v1",
		Initialize: map[string]any{
			"jsonrpc": "2.0",
			"id":      1,
			"method":  "initialize",
			"params":  map[string]any{"protocolVersion": "2025-11-25", "capabilities": map[string]any{}},
		},
		Warmup: &latencyProbe{
			Name:      "devmap_search",
			Arguments: map[string]any{"query": "helper"},
		},
		Repeats: 5,
		Probes: []latencyProbe{
			{Name: "devmap_search", Arguments: map[string]any{"query": "helper"}, BudgetMS: 500},
			{Name: "devmap_impact", Arguments: map[string]any{"target": "helper"}, BudgetMS: 500},
			{Name: "devmap_neighbors", Arguments: map[string]any{"targets": []string{"helper"}}, BudgetMS: 500},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--latency-transcript", p,
		"--timeout", "5s",
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("exit code = %d, want 0\nstdout:\n%s\nstderr:\n%s", code, stdout.String(), stderr.String())
	}
	out := stdout.String()
	for _, want := range []string{"PASS: devmap_search", "PASS: devmap_impact", "PASS: devmap_neighbors", "PASS: 3/3 latency probes passed"} {
		if !strings.Contains(out, want) {
			t.Fatalf("expected %q in stdout, got:\n%s", want, out)
		}
	}
}

func TestRunCLILatencyTranscriptFailsOnBudgetExceeded(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "persistent-slow")
	p := writeTempLatencyTranscript(t, latencyTranscript{
		Contract: "mcp-latency/v1",
		Initialize: map[string]any{
			"jsonrpc": "2.0",
			"id":      1,
			"method":  "initialize",
			"params":  map[string]any{"protocolVersion": "2025-11-25", "capabilities": map[string]any{}},
		},
		Repeats: 3,
		Probes: []latencyProbe{
			{Name: "devmap_search", Arguments: map[string]any{"query": "helper"}, BudgetMS: 5},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--latency-transcript", p,
		"--timeout", "5s",
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code == 0 {
		t.Fatalf("expected non-zero exit when min latency exceeds budget, got 0\nstdout:\n%s", stdout.String())
	}
	out := stdout.String()
	if !strings.Contains(out, "FAIL: devmap_search") || !strings.Contains(out, "FAIL: 1/1 latency probes failed") {
		t.Fatalf("expected budget failure report in stdout, got:\n%s", out)
	}
}

func TestRunCLILatencyTranscriptFailsOnToolError(t *testing.T) {
	t.Setenv("MCP_CONFORMANCE_HELPER_MODE", "persistent-tool-error")
	p := writeTempLatencyTranscript(t, latencyTranscript{
		Contract: "mcp-latency/v1",
		Initialize: map[string]any{
			"jsonrpc": "2.0",
			"id":      1,
			"method":  "initialize",
			"params":  map[string]any{"protocolVersion": "2025-11-25", "capabilities": map[string]any{}},
		},
		Repeats: 2,
		Probes: []latencyProbe{
			{Name: "devmap_search", Arguments: map[string]any{"query": "helper"}, BudgetMS: 500},
			{Name: "devmap_impact", Arguments: map[string]any{"target": "helper"}, BudgetMS: 500},
		},
	})

	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--latency-transcript", p,
		"--timeout", "5s",
		"--", os.Args[0], "-test.run=TestHelperProcess",
	}, &stdout, &stderr)
	if code == 0 {
		t.Fatalf("expected non-zero exit when tool returns isError=true, got 0\nstdout:\n%s", stdout.String())
	}
	if !strings.Contains(stdout.String(), "isError=true") {
		t.Fatalf("expected isError=true in stdout, got:\n%s", stdout.String())
	}
}

func TestRunCLIRejectsBothTranscriptFlags(t *testing.T) {
	var stdout, stderr bytes.Buffer
	code := runCLI([]string{
		"--transcript", "a.json",
		"--latency-transcript", "b.json",
		"--", "echo",
	}, &stdout, &stderr)
	if code != 2 {
		t.Fatalf("exit code = %d, want 2\nstderr:\n%s", code, stderr.String())
	}
}
