//go:build !windows

package devmap

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

func TestMapWarmToolArgsPRGateSubcommands(t *testing.T) {
	c := New("/fake/devmap", "/repo")

	t.Run("diff-check valid and invalid", func(t *testing.T) {
		tool, args, ok := c.mapWarmToolArgs(context.Background(), nil, []string{"diff-check", "--since=abc123"})
		if !ok || tool != "devmap_diff_check" {
			t.Fatalf("got (%q, %v, %v), want devmap_diff_check", tool, args, ok)
		}
		if args["since"] != "abc123" || args["repo_path"] != "/repo" {
			t.Fatalf("unexpected args: %v", args)
		}

		tool, args, ok = c.mapWarmToolArgs(context.Background(), nil, []string{"diff-check", "--since", "abc123", "--head", "def456"})
		if !ok || tool != "devmap_diff_check" || args["head"] != "def456" {
			t.Fatalf("got (%q, %v, %v), want head=def456", tool, args, ok)
		}

		for _, bad := range [][]string{
			{"diff-check"},
			{"diff-check", "--since="},
			{"diff-check", "--since=-bad"},
			{"diff-check", "--since=ok", "--unknown=1"},
		} {
			if _, _, ok := c.mapWarmToolArgs(context.Background(), nil, bad); ok {
				t.Errorf("expected invalid diff-check args %v to fail mapping", bad)
			}
		}
	})

	t.Run("breaking-check valid and invalid", func(t *testing.T) {
		tool, args, ok := c.mapWarmToolArgs(context.Background(), nil, []string{"breaking-check", "--base=abc123", "--head=def456"})
		if !ok || tool != "devmap_breaking_check" {
			t.Fatalf("got (%q, %v, %v), want devmap_breaking_check", tool, args, ok)
		}
		if args["base"] != "abc123" || args["head"] != "def456" || args["repo_path"] != "/repo" {
			t.Fatalf("unexpected args: %v", args)
		}

		for _, bad := range [][]string{
			{"breaking-check", "--base=abc123"},
			{"breaking-check", "--head=def456"},
			{"breaking-check", "--base=-bad", "--head=def456"},
		} {
			if _, _, ok := c.mapWarmToolArgs(context.Background(), nil, bad); ok {
				t.Errorf("expected invalid breaking-check args %v to fail mapping", bad)
			}
		}
	})

	t.Run("diagnostics snapshot valid and invalid", func(t *testing.T) {
		tool, args, ok := c.mapWarmToolArgs(context.Background(), nil, []string{
			"diagnostics", "--budget", "4000", "--path", "pkg/a.go", "--path", "pkg/b.go", "--no-churn",
		})
		if !ok || tool != "devmap_diagnostics" {
			t.Fatalf("got (%q, %v, %v), want devmap_diagnostics", tool, args, ok)
		}
		if args["check"] != "snapshot" || args["budget"] != 4000 || args["no_churn"] != true {
			t.Fatalf("unexpected diagnostics args: %v", args)
		}
		wantPaths := []string{"pkg/a.go", "pkg/b.go"}
		if !reflect.DeepEqual(args["paths"], wantPaths) {
			t.Fatalf("paths = %v, want %v", args["paths"], wantPaths)
		}

		for _, bad := range [][]string{
			{"diagnostics"},
			{"diagnostics", "--budget", "0"},
			{"diagnostics", "--budget", "4000", "--path"},
			{"diagnostics", "--budget", "4000", "--bogus"},
		} {
			if _, _, ok := c.mapWarmToolArgs(context.Background(), nil, bad); ok {
				t.Errorf("expected invalid diagnostics args %v to fail mapping", bad)
			}
		}
	})

	t.Run("shape-check valid and invalid", func(t *testing.T) {
		tool, args, ok := c.mapWarmToolArgs(context.Background(), nil, []string{"shape-check", "."})
		if !ok || tool != "devmap_shape_check" || args["repo_path"] != "/repo" {
			t.Fatalf("got (%q, %v, %v), want devmap_shape_check", tool, args, ok)
		}
		if _, hasFilter := args["filter"]; hasFilter {
			t.Fatalf("expected no filter key, got %v", args)
		}

		tool, args, ok = c.mapWarmToolArgs(context.Background(), nil, []string{"shape-check", ".", "--filter=/api/users"})
		if !ok || tool != "devmap_shape_check" || args["filter"] != "/api/users" {
			t.Fatalf("got (%q, %v, %v), want filter=/api/users", tool, args, ok)
		}

		for _, bad := range [][]string{
			{"shape-check", ".", "--filter=-evil"},
			{"shape-check", ".", "--unknown"},
		} {
			if _, _, ok := c.mapWarmToolArgs(context.Background(), nil, bad); ok {
				t.Errorf("expected invalid shape-check args %v to fail mapping", bad)
			}
		}
	})

	t.Run("access single and batched valid and invalid", func(t *testing.T) {
		tool, args, ok := c.mapWarmToolArgs(context.Background(), nil, []string{"access", "--", "pkg/a.go::Foo"})
		if !ok || tool != "devmap_access" || args["target"] != "pkg/a.go::Foo" {
			t.Fatalf("single access got (%q, %v, %v)", tool, args, ok)
		}
		if _, hasTargets := args["targets"]; hasTargets {
			t.Fatalf("single access should set target, not targets: %v", args)
		}

		batchArgs := []string{"access", "--"}
		wantTargets := make([]string, 32)
		for i := range wantTargets {
			sym := fmt.Sprintf("pkg/f%02d.go::Sym%02d", i, i)
			wantTargets[i] = sym
			batchArgs = append(batchArgs, sym)
		}
		tool, args, ok = c.mapWarmToolArgs(context.Background(), nil, batchArgs)
		if !ok || tool != "devmap_access" {
			t.Fatalf("32-target batch access failed: (%q, %v, %v)", tool, args, ok)
		}
		if !reflect.DeepEqual(args["targets"], wantTargets) {
			t.Fatalf("targets mismatch: got %v", args["targets"])
		}

		// 33 targets must be rejected.
		tooMany := append(append([]string(nil), batchArgs...), "pkg/extra.go::Overflow")
		if _, _, ok := c.mapWarmToolArgs(context.Background(), nil, tooMany); ok {
			t.Fatalf("expected 33-target access batch to be rejected")
		}
		// Flag-like target must be rejected.
		if _, _, ok := c.mapWarmToolArgs(context.Background(), nil, []string{"access", "--", "--flag"}); ok {
			t.Fatalf("expected flag-like target to be rejected")
		}
	})
}

func TestWarmPRGateHelperProcess(t *testing.T) {
	if os.Getenv("GO_WANT_WARM_PRGATE_HELPER") != "1" {
		return
	}
	mode := os.Getenv("WARM_PRGATE_MODE")
	root := os.Getenv("WARM_PRGATE_ROOT")
	logFile := os.Getenv("WARM_PRGATE_LOG")

	var args []string
	for i, a := range os.Args {
		if a == "--" {
			args = os.Args[i+1:]
			break
		}
	}
	record := func(line string) {
		if logFile == "" {
			return
		}
		f, err := os.OpenFile(logFile, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
		if err == nil {
			_, _ = fmt.Fprintln(f, line)
			_ = f.Close()
		}
	}

	isMCP := len(args) > 0 && args[len(args)-1] == "mcp"
	if !isMCP {
		record("cli:" + strings.Join(args, " "))
		for _, a := range args {
			if a == "diff-check" {
				_, _ = os.Stdout.WriteString(`{"change":"abc..def","base_sha":"abc","head_sha":"def","complete":true,"findings":[],"degraded":[]}` + "\n")
				os.Exit(0)
			}
			if mode == "cut-blast" && a == "blast" {
				_, _ = os.Stdout.WriteString(`{"change":"abc..def","complete":true,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]}` + "\n")
				os.Exit(0)
			}
		}
		os.Exit(2)
	}

	record(fmt.Sprintf("mcp_spawn:%d", os.Getpid()))
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 64<<10), 4<<20)
	writeJSON := func(v any) {
		b, _ := json.Marshal(v)
		b = append(b, '\n')
		_, _ = os.Stdout.Write(b)
	}
	for scanner.Scan() {
		var req map[string]any
		if err := json.Unmarshal(scanner.Bytes(), &req); err != nil {
			continue
		}
		method, _ := req["method"].(string)
		id, hasID := req["id"]
		if !hasID {
			continue
		}
		switch method {
		case "initialize":
			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"result": map[string]any{
					"protocolVersion": "2025-11-25",
					"capabilities":    map[string]any{"tools": map[string]any{}},
					"serverInfo":      map[string]any{"name": "devmap", "version": "0.2.5"},
				},
			})
		case "tools/call":
			params, _ := req["params"].(map[string]any)
			name, _ := params["name"].(string)
			record("mcp_call:" + name)
			if mode == "unsupported-diff-check" && name == "devmap_diff_check" {
				writeJSON(map[string]any{
					"jsonrpc": "2.0",
					"id":      id,
					"error": map[string]any{
						"code":    -32602,
						"message": "unknown tool 'devmap_diff_check'",
					},
				})
				continue
			}
			if mode == "hang-access" && name == "devmap_access" {
				time.Sleep(time.Hour)
			}
			if name == "devmap_blast" {
				content := map[string]any{
					"repository":    map[string]any{"root": root, "store": filepath.Join(root, "db.sqlite")},
					"change":        "abc..def",
					"complete":      true,
					"changed_files": []any{},
					"seeds":         []any{},
					"impacted":      []any{},
					"tests":         []any{},
					"unattributed":  []any{},
					"unavailable":   []any{},
				}
				if mode == "cut-blast" {
					content["truncated"] = true
					content["result_truncation"] = map[string]any{
						"arrays":       []any{map[string]any{"pointer": "/seeds", "kept": 0, "total": 9}},
						"budget_bytes": 65536, "original_bytes": 90000, "arrays_total": 1,
					}
				}
				writeJSON(map[string]any{
					"jsonrpc": "2.0",
					"id":      id,
					"result":  map[string]any{"isError": false, "structuredContent": content},
				})
				continue
			}
		}
	}
	os.Exit(0)
}

func makeWarmPRGateHelperBin(t *testing.T, mode, root, logFile string) string {
	t.Helper()
	testBin, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	wrapper := filepath.Join(dir, "devmap")
	script := fmt.Sprintf("#!/bin/sh\nexport GO_WANT_WARM_PRGATE_HELPER=1\nexport WARM_PRGATE_MODE=%q\nexport WARM_PRGATE_ROOT=%q\nexport WARM_PRGATE_LOG=%q\nexec %q -test.run=^TestWarmPRGateHelperProcess$ -- \"$@\"\n",
		mode, root, logFile, testBin)
	if err := os.WriteFile(wrapper, []byte(script), 0o700); err != nil { // #nosec G306 -- test executable
		t.Fatal(err)
	}
	return wrapper
}

func TestWarmMCPFallbackWhenNewToolUnsupported(t *testing.T) {
	root := t.TempDir()
	logFile := filepath.Join(t.TempDir(), "calls.log")
	bin := makeWarmPRGateHelperBin(t, "unsupported-diff-check", root, logFile)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	c := New(bin, root)
	c.EnableWarmMCPContext(ctx)
	defer c.Close()

	// Blast runs over warm MCP.
	if _, err := c.Blast(ctx, "HEAD~1"); err != nil {
		t.Fatalf("Blast failed: %v", err)
	}
	// DiffCheck hits unknown tool on older MCP server and falls back cleanly to CLI.
	dc, err := c.DiffCheck(ctx, "HEAD~1")
	if err != nil {
		t.Fatalf("DiffCheck fallback failed: %v", err)
	}
	if !dc.Complete || dc.BaseSHA != "abc" {
		t.Fatalf("unexpected DiffCheck result: %+v", dc)
	}
	// Warm session remains alive for subsequent Blast without spawning a second MCP server.
	if _, err := c.Blast(ctx, "HEAD~1"); err != nil {
		t.Fatalf("second Blast failed: %v", err)
	}

	rawLog, err := os.ReadFile(logFile)
	if err != nil {
		t.Fatal(err)
	}
	logStr := string(rawLog)
	if strings.Count(logStr, "mcp_spawn:") != 1 {
		t.Fatalf("expected 1 warm MCP spawn, log:\n%s", logStr)
	}
	if !strings.Contains(logStr, "cli:--json diff-check --since=HEAD~1") {
		t.Fatalf("expected CLI fallback for diff-check, log:\n%s", logStr)
	}
}
