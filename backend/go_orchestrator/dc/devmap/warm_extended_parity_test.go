//go:build !windows

package devmap

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
)

// TestWarmExtendedParityHelperProcess is a subprocess stand-in for `devmap`
// that speaks both cold CLI (`devmap --json <cmd>`) and warm MCP (`devmap mcp`)
// with identical canonical JSON payloads and full host-contract status fields
// (`host_contract_version: 3`, `db_path`, `generation_id`, `reader_ready`,
// `query_ready`).
func TestWarmExtendedParityHelperProcess(t *testing.T) {
	if os.Getenv("GO_WANT_WARM_EXT_PARITY_HELPER") != "1" {
		return
	}
	mode := os.Getenv("WARM_EXT_PARITY_MODE")
	root := os.Getenv("WARM_EXT_PARITY_ROOT")
	countFile := os.Getenv("WARM_EXT_PARITY_COUNT_FILE")

	var args []string
	for i, a := range os.Args {
		if a == "--" {
			args = os.Args[i+1:]
			break
		}
	}

	record := func(tag string) {
		if countFile == "" {
			return
		}
		f, err := os.OpenFile(countFile, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
		if err == nil {
			_, _ = fmt.Fprintf(f, "%s\n", tag)
			_ = f.Close()
		}
	}

	dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
	repoAttr := map[string]any{
		"root":  root,
		"store": dbPath,
	}

	payloadFor := func(kind string) map[string]any {
		switch kind {
		case "access":
			return map[string]any{
				"symbol":           "pkg/a.go::Counter",
				"reads":            []map[string]any{{"file_path": "pkg/r.go", "line": 12}},
				"writes":           []map[string]any{{"file_path": "pkg/w.go", "line": 24}},
				"truncated":        false,
				"walk_incomplete":  nil,
				"unrecorded_sites": 0,
				"repository":       repoAttr,
			}
		case "writers":
			return map[string]any{
				"symbol":           "pkg/a.go::Counter",
				"writers":          []map[string]any{{"file_path": "pkg/w.go", "line": 24}},
				"writer_count":     1,
				"total":            1,
				"shown":            1,
				"hidden":           0,
				"truncated":        false,
				"walk_incomplete":  nil,
				"unrecorded_sites": 0,
				"repository":       repoAttr,
			}
		case "clones":
			return map[string]any{
				"groups": map[string]any{
					"items":       []map[string]any{{"hash": "abc123", "members": []string{"pkg/a.go::Foo", "pkg/b.go::Bar"}}},
					"shown":       1,
					"total":       1,
					"hidden":      0,
					"truncated":   false,
					"tokens_used": 42,
					"resolution":  "Available",
				},
				"repository": repoAttr,
			}
		case "repo-map", "repo_map":
			return map[string]any{
				"entries":          []map[string]any{{"path": "pkg/a.go", "symbol": "Counter", "rank": 0.91}},
				"estimated_tokens": 64,
				"truncated":        false,
				"walk_incomplete":  nil,
				"repository":       repoAttr,
			}
		default:
			return map[string]any{"repository": repoAttr}
		}
	}

	statusObj := func(gen int) map[string]any {
		return map[string]any{
			"host_contract_version":   HostContractVersion,
			"schema_version":          31,
			"expected_schema_version": 31,
			"schema_relation":         "current",
			"reader_ready":            true,
			"query_ready":             true,
			"db_path":                 dbPath,
			"generation_id":           gen,
			"node_count":              42,
			"edge_count":              19,
			"is_fresh":                true,
			"repository":              repoAttr,
		}
	}

	isMCP := len(args) > 0 && args[len(args)-1] == "mcp"
	if !isMCP {
		// CLI: devmap --json <subcmd> ...
		sub := ""
		if len(args) >= 2 && args[0] == "--json" {
			sub = args[1]
		} else if len(args) >= 1 {
			sub = args[0]
		}
		if sub == "status" {
			record("cli_status")
			b, _ := json.Marshal(statusObj(7))
			_, _ = os.Stdout.Write(append(b, '\n'))
			os.Exit(0)
		}
		record("cli_query")
		b, _ := json.Marshal(payloadFor(sub))
		_, _ = os.Stdout.Write(append(b, '\n'))
		os.Exit(0)
	}

	record("mcp")
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 64<<10), 4<<20)
	var writeMu sync.Mutex
	writeJSON := func(v any) {
		b, _ := json.Marshal(v)
		b = append(b, '\n')
		writeMu.Lock()
		_, _ = os.Stdout.Write(b)
		writeMu.Unlock()
	}

	statusCalls := 0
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
					"serverInfo":      map[string]any{"name": "devmap", "version": "0.1.0"},
				},
			})
		case "tools/call":
			params, _ := req["params"].(map[string]any)
			toolName, _ := params["name"].(string)

			if mode == "unsupported-tools" && (toolName == "devmap_access" || toolName == "devmap_writers" || toolName == "devmap_clones" || toolName == "devmap_repo_map") {
				writeJSON(map[string]any{
					"jsonrpc": "2.0",
					"id":      id,
					"error": map[string]any{
						"code":    -32602,
						"message": fmt.Sprintf("unknown tool '%s'", toolName),
					},
				})
				continue
			}

			var structured map[string]any
			switch toolName {
			case "devmap_status":
				record("mcp_status")
				statusCalls++
				gen := 7
				if mode == "gen-drift" && statusCalls >= 2 {
					gen = 8
				}
				structured = statusObj(gen)
			case "devmap_access":
				record("mcp_query")
				structured = payloadFor("access")
			case "devmap_writers":
				record("mcp_query")
				structured = payloadFor("writers")
			case "devmap_clones":
				record("mcp_query")
				structured = payloadFor("clones")
			case "devmap_repo_map":
				record("mcp_query")
				structured = payloadFor("repo_map")
			default:
				writeJSON(map[string]any{
					"jsonrpc": "2.0",
					"id":      id,
					"error": map[string]any{
						"code":    -32602,
						"message": fmt.Sprintf("unknown tool '%s'", toolName),
					},
				})
				continue
			}

			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"result": map[string]any{
					"structuredContent": structured,
					"content": []map[string]any{
						{"type": "text", "text": "{}"},
					},
				},
			})
		}
	}
	os.Exit(0)
}

func writeWarmExtParityWrapper(t *testing.T, mode, root, countFile string) string {
	t.Helper()
	exe, err := os.Executable()
	if err != nil {
		t.Fatalf("os.Executable: %v", err)
	}
	wrapper := filepath.Join(t.TempDir(), "devmap")
	script := fmt.Sprintf(
		"#!/bin/sh\n"+
			"export GO_WANT_WARM_EXT_PARITY_HELPER=1\n"+
			"export WARM_EXT_PARITY_MODE=%q\n"+
			"export WARM_EXT_PARITY_ROOT=%q\n"+
			"export WARM_EXT_PARITY_COUNT_FILE=%q\n"+
			"exec %q -test.run=^TestWarmExtendedParityHelperProcess$ -- \"$@\"\n",
		mode, root, countFile, exe,
	)
	if err := os.WriteFile(wrapper, []byte(script), 0o700); err != nil {
		t.Fatalf("write wrapper: %v", err)
	}
	return wrapper
}

func readParitySpawnCounts(t *testing.T, countFile string) map[string]int {
	t.Helper()
	counts := map[string]int{}
	raw, err := os.ReadFile(countFile)
	if err != nil {
		return counts
	}
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if line != "" {
			counts[line]++
		}
	}
	return counts
}

func TestWarmMCPParityForAccessWritersClonesRepoMap(t *testing.T) {
	root := t.TempDir()
	warmCountFile := filepath.Join(t.TempDir(), "warm-spawns.log")
	cliCountFile := filepath.Join(t.TempDir(), "cli-spawns.log")

	warmBin := writeWarmExtParityWrapper(t, "ok", root, warmCountFile)
	cliBin := writeWarmExtParityWrapper(t, "ok", root, cliCountFile)

	warmClient := NewWarm(warmBin, root)
	defer warmClient.Close()
	cliClient := New(cliBin, root)

	queries := []AdvancedQuery{
		{Kind: QueryAccess, Query: "pkg/a.go::Counter", Depth: 2, Budget: 2000, Limit: 25},
		{Kind: QueryWriters, Query: "pkg/a.go::Counter", Depth: 1, Budget: 2000, Limit: 25},
		{Kind: QueryClones, File: "pkg/a.go", Budget: 1500},
		{Kind: QueryRepoMap, Targets: []string{"pkg/a.go"}, Budget: 2000, MinConfidence: 0.7},
	}

	ctx := context.Background()
	for _, q := range queries {
		t.Run(string(q.Kind), func(t *testing.T) {
			warmRes, err := warmClient.Advanced(ctx, q)
			if err != nil {
				t.Fatalf("warm Advanced(%s) failed: %v", q.Kind, err)
			}
			cliRes, err := cliClient.Advanced(ctx, q)
			if err != nil {
				t.Fatalf("cli Advanced(%s) failed: %v", q.Kind, err)
			}
			if !bytes.Equal(warmRes.Data, cliRes.Data) {
				t.Fatalf("%s warm vs CLI data mismatch:\nwarm: %s\ncli:  %s", q.Kind, warmRes.Data, cliRes.Data)
			}
			if !reflect.DeepEqual(warmRes.Index, cliRes.Index) {
				t.Fatalf("%s warm vs CLI Index mismatch:\nwarm: %+v\ncli:  %+v", q.Kind, warmRes.Index, cliRes.Index)
			}
		})
	}

	warmCounts := readParitySpawnCounts(t, warmCountFile)
	if warmCounts["mcp"] != 1 {
		t.Fatalf("warm mcp spawns = %d, want 1", warmCounts["mcp"])
	}
	if warmCounts["cli_status"] != 0 || warmCounts["cli_query"] != 0 {
		t.Fatalf("expected 0 cold CLI spawns on warm session, got %v", warmCounts)
	}
	if warmCounts["mcp_status"] != len(queries)*2 {
		t.Fatalf("expected %d warm mcp_status calls (before+after per query), got %v", len(queries)*2, warmCounts)
	}
	if warmCounts["mcp_query"] != len(queries) {
		t.Fatalf("expected %d warm mcp_query calls, got %v", len(queries), warmCounts)
	}

	cliCounts := readParitySpawnCounts(t, cliCountFile)
	if cliCounts["cli_status"] != len(queries)*2 || cliCounts["cli_query"] != len(queries) {
		t.Fatalf("expected %d CLI status + %d CLI query spawns on cold client, got %v", len(queries)*2, len(queries), cliCounts)
	}
}

func TestWarmMCPAtomicSnapshotQualificationDetectsGenerationDrift(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmExtParityWrapper(t, "gen-drift", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	_, err := c.Advanced(context.Background(), AdvancedQuery{
		Kind:   QueryWriters,
		Query:  "pkg/a.go::Counter",
		Depth:  1,
		Budget: 2000,
	})
	if err == nil || !strings.Contains(err.Error(), "devmap index changed during writers") {
		t.Fatalf("expected atomic snapshot drift error, got: %v", err)
	}
	counts := readParitySpawnCounts(t, countFile)
	if counts["cli_status"] != 0 || counts["cli_query"] != 0 {
		t.Fatalf("expected 0 cold CLI spawns during warm drift detection, got %v", counts)
	}
}

func TestWarmMCPFallsBackToCLIWhenExtendedToolsUnsupported(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmExtParityWrapper(t, "unsupported-tools", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	queries := []AdvancedQuery{
		{Kind: QueryAccess, Query: "pkg/a.go::Counter", Depth: 1, Budget: 2000},
		{Kind: QueryWriters, Query: "pkg/a.go::Counter", Depth: 1, Budget: 2000},
		{Kind: QueryClones, File: "pkg/a.go", Budget: 1500},
		{Kind: QueryRepoMap, Targets: []string{"pkg/a.go"}, Budget: 2000},
	}

	for _, q := range queries {
		res, err := c.Advanced(context.Background(), q)
		if err != nil {
			t.Fatalf("Advanced(%s) fallback failed: %v", q.Kind, err)
		}
		if len(res.Data) == 0 || res.Index == nil || res.Index.GenerationID != 7 {
			t.Fatalf("unexpected fallback result for %s: %+v", q.Kind, res)
		}
	}

	counts := readParitySpawnCounts(t, countFile)
	if counts["cli_query"] != len(queries) {
		t.Fatalf("expected %d CLI query fallbacks when MCP tools unsupported, got %v", len(queries), counts)
	}
	if counts["cli_status"] != 0 {
		t.Fatalf("expected 0 CLI status spawns when warm devmap_status qualifies, got %v", counts)
	}
}

func TestMapWarmToolArgsForAccessWritersClonesRepoMap(t *testing.T) {
	c := NewWarm("devmap", "/repo")
	ctx := withWarmStatus(context.Background())

	cases := []struct {
		name     string
		args     []string
		wantTool string
		wantArgs map[string]any
	}{
		{
			name:     "status",
			args:     []string{"status"},
			wantTool: "devmap_status",
			wantArgs: map[string]any{"repo_path": "/repo"},
		},
		{
			name:     "access_with_flags",
			args:     []string{"access", "--depth", "2", "--budget", "2000", "--limit", "50", "--", "pkg/a.go::Counter"},
			wantTool: "devmap_access",
			wantArgs: map[string]any{"repo_path": "/repo", "depth": 2, "budget": 2000, "limit": 50, "target": "pkg/a.go::Counter"},
		},
		{
			name:     "writers_with_flags",
			args:     []string{"writers", "--depth", "1", "--budget", "1500", "--limit", "25", "--", "pkg/a.go::Counter"},
			wantTool: "devmap_writers",
			wantArgs: map[string]any{"repo_path": "/repo", "depth": 1, "budget": 1500, "limit": 25, "target": "pkg/a.go::Counter"},
		},
		{
			name:     "clones_with_path",
			args:     []string{"clones", "--budget", "1500", "--path", "pkg/a.go"},
			wantTool: "devmap_clones",
			wantArgs: map[string]any{"repo_path": "/repo", "budget": 1500, "path": "pkg/a.go"},
		},
		{
			name:     "repo_map",
			args:     []string{"repo-map", "--budget", "2000", "--focus-path", "pkg/a.go", "--focus-path", "pkg/b.go", "--min-confidence", "0.7"},
			wantTool: "devmap_repo_map",
			wantArgs: map[string]any{"repo_path": "/repo", "budget": 2000, "focus_paths": []string{"pkg/a.go", "pkg/b.go"}, "min_confidence": 0.7},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			gotTool, gotArgs, ok := c.mapWarmToolArgs(ctx, nil, tc.args)
			if !ok {
				t.Fatalf("mapWarmToolArgs(%v) returned ok=false", tc.args)
			}
			if gotTool != tc.wantTool {
				t.Fatalf("tool = %q, want %q", gotTool, tc.wantTool)
			}
			if !reflect.DeepEqual(gotArgs, tc.wantArgs) {
				t.Fatalf("args = %#v, want %#v", gotArgs, tc.wantArgs)
			}
		})
	}

	if _, _, ok := c.mapWarmToolArgs(withCLIStatus(ctx), nil, []string{"status"}); ok {
		t.Fatal("mapWarmToolArgs(withCLIStatus, [status]) must return ok=false")
	}
}
