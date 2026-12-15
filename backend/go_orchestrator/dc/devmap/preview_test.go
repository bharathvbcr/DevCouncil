package devmap

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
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
		if _, err := c.Preview(context.Background(), badPath, []byte("package a\n")); err == nil {
			t.Errorf("Preview(%q) unexpectedly succeeded", badPath)
		}
	}
	if _, err := c.Preview(context.Background(), "pkg/a.go", []byte(strings.Repeat("x", PreviewMaxSourceBytes+1))); err == nil {
		t.Error("Preview accepted oversized source")
	}

	rep, err := c.Preview(context.Background(), "pkg/a.go", []byte("package a\nfunc Run() int { return 1 }\n"))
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

	rep, err := c.Preview(context.Background(), "pkg/a.go", []byte("package a\nfunc Run() int { return 1 }\n"))
	if err != nil {
		t.Fatalf("Preview over warm MCP: %v", err)
	}
	if !rep.DeltaAvailable || len(rep.BrokenCallers.Items) != 1 || rep.BrokenCallers.Items[0].CallerFile != "cmd/main.go" {
		t.Fatalf("unexpected warm preview report: %+v", rep)
	}
}
