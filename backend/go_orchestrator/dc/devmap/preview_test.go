package devmap

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

const samplePreviewJSON = `{
  "file_path": "pkg/a.go",
  "parse_status": "Clean",
  "delta_available": true,
  "file_is_indexed": true,
  "compared_against": "disk",
  "degraded_reason": null,
  "symbols": [
    {
      "symbol_name": "Run",
      "qualified_name": "pkg/a.go::Run",
      "kind": "function",
      "change": "SignatureChanged",
      "was": "func Run() int",
      "now": "func Run(x int) int"
    }
  ],
  "bodies_not_compared": 1,
  "ambiguous_callers": 2,
  "broken_callers": {
    "items": [
      {
        "target_symbol": "pkg/a.go::Run",
        "caller_file": "cmd/main.go",
        "caller_symbol": "cmd/main.go::main",
        "confidence": 0.95
      }
    ],
    "shown": 1,
    "hidden": 0,
    "total": 1,
    "truncated": false
  }
}`

func TestDecodePreviewValidAndDeltaUnavailable(t *testing.T) {
	rep, err := DecodePreview([]byte(samplePreviewJSON))
	if err != nil {
		t.Fatalf("DecodePreview: %v", err)
	}
	if rep.FilePath != "pkg/a.go" || !rep.DeltaAvailable || !rep.FileIsIndexed || rep.ComparedAgainst != "disk" {
		t.Fatalf("unexpected header: %+v", rep)
	}
	if len(rep.Symbols) != 1 || rep.Symbols[0].Change != "SignatureChanged" || rep.Symbols[0].QualifiedName != "pkg/a.go::Run" {
		t.Fatalf("unexpected symbols: %+v", rep.Symbols)
	}
	if len(rep.BrokenCallers.Items) != 1 || rep.BrokenCallers.Items[0].CallerFile != "cmd/main.go" || rep.AmbiguousCallers != 2 || rep.BodiesNotCompared != 1 {
		t.Fatalf("unexpected broken_callers: %+v", rep)
	}

	unavail := `{
  "file_path": "pkg/a.go",
  "parse_status": "Failed",
  "delta_available": false,
  "file_is_indexed": true,
  "compared_against": "nothing",
  "degraded_reason": "the buffer was not parsed",
  "symbols": [],
  "broken_callers": {"items": [], "shown": 0, "hidden": 0, "total": 0, "truncated": false}
}`
	rep2, err := DecodePreview([]byte(unavail))
	if err != nil {
		t.Fatalf("DecodePreview(unavailable): %v", err)
	}
	if rep2.DeltaAvailable || rep2.DegradedReason == "" || len(rep2.BrokenCallers.Items) != 0 {
		t.Fatalf("unexpected unavailable preview: %+v", rep2)
	}
}

func TestDecodePreviewRefusesMissingFieldsAndInvalidPaths(t *testing.T) {
	for _, key := range []string{"file_path", "parse_status", "delta_available", "file_is_indexed", "compared_against", "symbols", "broken_callers"} {
		mutated := strings.Replace(samplePreviewJSON, `"`+key+`"`, `"x_`+key+`"`, 1)
		if _, err := DecodePreview([]byte(mutated)); err == nil {
			t.Errorf("preview missing %s unexpectedly decoded", key)
		}
	}
	for name, mutate := range map[string]func(string) string{
		"absolute file_path":   func(s string) string { return strings.Replace(s, `"pkg/a.go"`, `"/etc/passwd"`, 1) },
		"traversal caller":     func(s string) string { return strings.Replace(s, `"cmd/main.go"`, `"../escape.go"`, 1) },
		"not json":             func(string) string { return "not json" },
		"empty":                func(string) string { return "" },
		"array instead of obj": func(string) string { return "[]" },
	} {
		if _, err := DecodePreview([]byte(mutate(samplePreviewJSON))); err == nil {
			t.Errorf("%s unexpectedly decoded", name)
		}
	}
}

func TestClientPreviewValidatesArgsAndCallsCLI(t *testing.T) {
	c := fake(t, map[string]string{"preview": samplePreviewJSON})
	for _, badPath := range []string{"", "/abs/path.go", "../escape.go", "-flag.go", "a\\b.go", "a\nb.go"} {
		if _, err := c.Preview(context.Background(), badPath, "package a\n"); err == nil {
			t.Errorf("Preview(%q) unexpectedly succeeded", badPath)
		}
	}
	if _, err := c.Preview(context.Background(), "pkg/a.go", strings.Repeat("x", PreviewMaxSourceBytes+1)); err == nil {
		t.Error("Preview accepted oversized source")
	}

	rep, err := c.Preview(context.Background(), "pkg/a.go", "package a\nfunc Run() int { return 1 }\n")
	if err != nil {
		t.Fatalf("Preview CLI: %v", err)
	}
	if !rep.DeltaAvailable || len(rep.BrokenCallers.Items) != 1 {
		t.Fatalf("unexpected CLI preview report: %+v", rep)
	}
}

func TestPreviewWarmMCPHelperProcess(t *testing.T) {
	if os.Getenv("GO_WANT_PREVIEW_MCP_HELPER") != "1" {
		return
	}
	repoRoot := os.Getenv("PREVIEW_HELPER_ROOT")
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 64<<10), 4<<20)
	for scanner.Scan() {
		var req struct {
			ID     json.RawMessage `json:"id"`
			Method string          `json:"method"`
			Params json.RawMessage `json:"params"`
		}
		if err := json.Unmarshal(scanner.Bytes(), &req); err != nil {
			continue
		}
		if len(req.ID) == 0 {
			continue
		}
		var result any
		switch req.Method {
		case "initialize":
			result = map[string]any{"protocolVersion": "2025-11-25", "capabilities": map[string]any{}}
		case "tools/call":
			var p struct {
				Name      string         `json:"name"`
				Arguments map[string]any `json:"arguments"`
			}
			_ = json.Unmarshal(req.Params, &p)
			if p.Name != "devmap_preview" || p.Arguments["file"] != "pkg/a.go" {
				result = map[string]any{
					"isError": true,
					"content": []map[string]any{{"type": "text", "text": "unexpected tool " + p.Name}},
				}
			} else {
				var payload map[string]any
				_ = json.Unmarshal([]byte(samplePreviewJSON), &payload)
				payload["repository"] = map[string]any{"root": repoRoot, "store": filepath.Join(repoRoot, "db.sqlite")}
				result = map[string]any{"structuredContent": payload}
			}
		}
		resp, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": req.ID, "result": result})
		_, _ = fmt.Fprintf(os.Stdout, "%s\n", resp)
	}
	os.Exit(0)
}

func TestClientPreviewUsesWarmMCP(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell wrapper requires unix")
	}
	root := t.TempDir()
	wrapper := filepath.Join(t.TempDir(), "devmap")
	script := fmt.Sprintf("#!/bin/sh\nexport GO_WANT_PREVIEW_MCP_HELPER=1\nexport PREVIEW_HELPER_ROOT=%q\nexec %q -test.run=^TestPreviewWarmMCPHelperProcess$ -- \"$@\"\n", root, os.Args[0])
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	c := NewWarm(wrapper, root)
	defer func() { _ = c.Close() }()

	rep, err := c.Preview(context.Background(), "pkg/a.go", "package a\nfunc Run() int { return 1 }\n")
	if err != nil {
		t.Fatalf("Preview over warm MCP: %v", err)
	}
	if !rep.DeltaAvailable || len(rep.BrokenCallers.Items) != 1 || rep.BrokenCallers.Items[0].CallerFile != "cmd/main.go" {
		t.Fatalf("unexpected warm preview report: %+v", rep)
	}
}

// TestPreviewRealServerHelperProcess plays the shipped `devmap` binary more
// faithfully than TestPreviewWarmMCPHelperProcess: `mcp` serves the core tool
// set unless DEVMAP_MCP_TOOLS=all (or `--tools all`) asks for the full one, and
// it refuses a request frame over 1 MiB with an id-null error, as
// devmap-serve's read_frame does. `preview` answers from stdin like the CLI.
// Each answer is logged to PREVIEW_HELPER_LOG as "mcp" or "cli".
func TestPreviewRealServerHelperProcess(t *testing.T) {
	if os.Getenv("GO_WANT_PREVIEW_REAL_HELPER") != "1" {
		return
	}
	repoRoot := os.Getenv("PREVIEW_HELPER_ROOT")
	logPath := os.Getenv("PREVIEW_HELPER_LOG")
	record := func(path string) {
		f, err := os.OpenFile(logPath, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600)
		if err == nil {
			_, _ = fmt.Fprintln(f, path)
			_ = f.Close()
		}
	}
	var args []string
	for i, a := range os.Args {
		if a == "--" {
			args = os.Args[i+1:]
			break
		}
	}
	isMCP, isPreview, allTools := false, false, os.Getenv("DEVMAP_MCP_TOOLS") == "all"
	for i, a := range args {
		switch a {
		case "mcp":
			isMCP = true
		case "preview":
			isPreview = true
		case "--tools=all":
			allTools = true
		case "--tools":
			if i+1 < len(args) && args[i+1] == "all" {
				allTools = true
			}
		}
	}
	if isPreview && !isMCP {
		_, _ = io.Copy(io.Discard, os.Stdin)
		record("cli")
		_, _ = fmt.Fprint(os.Stdout, samplePreviewJSON)
		os.Exit(0)
	}
	if !isMCP {
		os.Exit(2)
	}
	const maxFrameBytes = 1 << 20
	reader := bufio.NewReaderSize(os.Stdin, 64<<10)
	for {
		line, err := reader.ReadBytes('\n')
		line = bytes.TrimSuffix(line, []byte("\n"))
		if len(line) > maxFrameBytes {
			refusal, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": nil, "error": map[string]any{
				"code": -32600, "message": "request frame exceeded the limit of 1048576 bytes",
			}})
			_, _ = fmt.Fprintf(os.Stdout, "%s\n", refusal)
		} else if len(line) > 0 {
			var req struct {
				ID     json.RawMessage `json:"id"`
				Method string          `json:"method"`
				Params json.RawMessage `json:"params"`
			}
			if json.Unmarshal(line, &req) == nil && len(req.ID) > 0 {
				var result any
				switch req.Method {
				case "initialize":
					result = map[string]any{"protocolVersion": "2025-11-25", "capabilities": map[string]any{}}
				case "tools/call":
					var p struct {
						Name string `json:"name"`
					}
					_ = json.Unmarshal(req.Params, &p)
					if p.Name == "devmap_preview" && !allTools {
						result = map[string]any{"isError": true, "content": []map[string]any{{"type": "text",
							"text": "tool 'devmap_preview' is not served by this server because it is running in core mode (DEVMAP_MCP_TOOLS=core)."}}}
					} else {
						var payload map[string]any
						_ = json.Unmarshal([]byte(samplePreviewJSON), &payload)
						payload["repository"] = map[string]any{"root": repoRoot, "store": filepath.Join(repoRoot, "db.sqlite")}
						result = map[string]any{"structuredContent": payload}
						record("mcp")
					}
				}
				resp, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": req.ID, "result": result})
				_, _ = fmt.Fprintf(os.Stdout, "%s\n", resp)
			}
		}
		if err != nil {
			os.Exit(0)
		}
	}
}

func realServerPreviewClient(t *testing.T) (*Client, string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell wrapper requires unix")
	}
	// The shipped default: an operator who exported nothing gets core mode.
	t.Setenv("DEVMAP_MCP_TOOLS", "core")
	root := t.TempDir()
	logPath := filepath.Join(t.TempDir(), "paths.log")
	wrapper := filepath.Join(t.TempDir(), "devmap")
	script := fmt.Sprintf("#!/bin/sh\nexport GO_WANT_PREVIEW_REAL_HELPER=1\nexport PREVIEW_HELPER_ROOT=%q\nexport PREVIEW_HELPER_LOG=%q\nexec %q -test.run=^TestPreviewRealServerHelperProcess$ -- \"$@\"\n", root, logPath, os.Args[0])
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	c := NewWarm(wrapper, root)
	t.Cleanup(func() { _ = c.Close() })
	return c, logPath
}

func previewPaths(t *testing.T, logPath string) string {
	t.Helper()
	raw, err := os.ReadFile(logPath)
	if err != nil && !os.IsNotExist(err) {
		t.Fatal(err)
	}
	return strings.Join(strings.Fields(string(raw)), ",")
}

// The warm session must ask for the full tool set: the shipped `devmap mcp`
// defaults to the core set, which does not serve devmap_preview.
func TestClientPreviewWarmServesPreviewUnderCoreDefault(t *testing.T) {
	c, logPath := realServerPreviewClient(t)
	rep, err := c.Preview(context.Background(), "pkg/a.go", "package a\nfunc Run() int { return 1 }\n")
	if err != nil {
		t.Fatalf("warm Preview against a core-default server: %v", err)
	}
	if !rep.DeltaAvailable || len(rep.BrokenCallers.Items) != 1 {
		t.Fatalf("unexpected warm preview report: %+v", rep)
	}
	if got := previewPaths(t, logPath); got != "mcp" {
		t.Fatalf("preview answered by %q, want the warm session (mcp)", got)
	}
}

// A preview whose encoded request frame does not fit the server's 1 MiB frame
// limit must go to the CLI instead of waiting out the timeout on a refusal the
// client cannot match to its request; one that fits stays warm.
func TestClientPreviewOverFrameLimitUsesCLI(t *testing.T) {
	c, logPath := realServerPreviewClient(t)
	c.Timeout = 5 * time.Second

	for _, tc := range []struct{ name, content string }{
		// A source at the accepted maximum: the envelope alone pushes it over.
		{"max-size source", strings.Repeat("a", PreviewMaxSourceBytes)},
		// Well under the source cap, but json.Marshal escapes '<' to 6 bytes.
		{"escape-heavy source", strings.Repeat("<", 200<<10)},
	} {
		start := time.Now()
		rep, err := c.Preview(context.Background(), "pkg/a.go", tc.content)
		if err != nil {
			t.Fatalf("%s: Preview: %v", tc.name, err)
		}
		if !rep.DeltaAvailable {
			t.Fatalf("%s: unexpected report: %+v", tc.name, rep)
		}
		if elapsed := time.Since(start); elapsed >= c.Timeout {
			t.Fatalf("%s: Preview took %s, the whole timeout", tc.name, elapsed)
		}
	}
	if _, err := c.Preview(context.Background(), "pkg/a.go", "package a\n"); err != nil {
		t.Fatalf("small Preview after oversized ones: %v", err)
	}
	if got := previewPaths(t, logPath); got != "cli,cli,mcp" {
		t.Fatalf("preview paths = %q, want cli,cli,mcp", got)
	}
}
