//go:build !windows

package devmap

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"
)

func TestWarmMCPHelperProcess(t *testing.T) {
	if os.Getenv("GO_WANT_WARM_MCP_HELPER") != "1" {
		return
	}
	mode := os.Getenv("WARM_HELPER_MODE")
	countFile := os.Getenv("WARM_HELPER_COUNT_FILE")
	repoRoot := os.Getenv("WARM_HELPER_ROOT")
	statusFixtureFile := os.Getenv("WARM_HELPER_STATUS_FILE")

	// Strip test flags: look at arguments after "--"
	var args []string
	for i, a := range os.Args {
		if a == "--" {
			args = os.Args[i+1:]
			break
		}
	}

	appendLine := func(tag string) int {
		if countFile == "" {
			return 1
		}
		f, err := os.OpenFile(countFile, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
		if err == nil {
			_, _ = fmt.Fprintf(f, "%s:%d\n", tag, os.Getpid())
			_ = f.Close()
		}
		raw, _ := os.ReadFile(countFile)
		n := 0
		for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
			if strings.HasPrefix(line, tag+":") {
				n++
			}
		}
		return n
	}

	if len(args) >= 2 && args[len(args)-2] == "manifest" && args[len(args)-1] == "--help" {
		appendLine("probe")
		_, _ = os.Stdout.WriteString("Usage: devmap manifest --output <FILE> --graph-output <FILE>\n")
		os.Exit(0)
	}

	isMCP := len(args) > 0 && args[len(args)-1] == "mcp"
	if !isMCP {
		appendLine("cli")
		if len(args) >= 2 && args[1] == "status" {
			appendLine("cli_status")
			if statusFixtureFile != "" {
				raw, err := os.ReadFile(statusFixtureFile)
				if err != nil {
					_, _ = fmt.Fprintf(os.Stderr, "read status fixture: %v\n", err)
					os.Exit(2)
				}
				_, _ = os.Stdout.Write(append(raw, '\n'))
				os.Exit(0)
			}
			if mode == "unbuilt" {
				_, _ = fmt.Fprintf(os.Stdout, `{"db_path":%q,"generation_id":0,"node_count":0,"edge_count":0,"is_fresh":false,"host_contract_version":%d,"binary_version":"0.2.5-test","schema_version":0,"expected_schema_version":19,"schema_relation":"missing","reader_ready":false,"query_ready":false,"capabilities":{"explore":true,"impact":true,"trace":true,"affected":true}}`+"\n", filepath.Join(repoRoot, ".devcouncil/codeintel/devmap.sqlite"), HostContractVersion)
				os.Exit(0)
			}
			_, _ = fmt.Fprintf(os.Stdout, `{"db_path":%q,"generation_id":3,"node_count":42,"edge_count":19,"is_fresh":true,"host_contract_version":%d,"binary_version":"0.2.5-test","schema_version":19,"expected_schema_version":19,"schema_relation":"current","reader_ready":true,"query_ready":true,"capabilities":{"explore":true,"impact":true,"trace":true,"affected":true}}`+"\n", filepath.Join(repoRoot, "db.sqlite"), HostContractVersion)
			os.Exit(0)
		}
		if len(args) >= 2 && args[1] == "search" {
			appendLine("cli_query")
			_, _ = os.Stdout.WriteString(`{"items":[{"file_path":"pkga/a.go","symbol_name":"Alpha","kind":"function","score":1.0,"source_span":"1..3"}],"hidden":0}` + "\n")
			os.Exit(0)
		}
		os.Exit(2)
	}

	mcpSpawnNum := appendLine("mcp")
	if mode == "no-mcp" {
		_, _ = os.Stderr.WriteString("error: unrecognized subcommand 'mcp'\n")
		os.Exit(2)
	}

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
			// Also emit an unsolicited notification to prove readLoop ignores non-id frames.
			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"method":  "notifications/tools/list_changed",
			})

		case "tools/call":
			if mode == "hang-first" && mcpSpawnNum == 1 {
				// Alive, reading nothing, answering nothing: a hung server.
				time.Sleep(time.Hour)
			}
			if mode == "die-on-call" {
				_, _ = os.Stderr.WriteString("boom\n")
				os.Exit(3)
			}
			if mode == "binary-replaced-once" && mcpSpawnNum == 1 {
				writeJSON(map[string]any{
					"jsonrpc": "2.0",
					"id":      id,
					"result": map[string]any{
						"isError": true,
						"content": []map[string]any{
							{"type": "text", "text": "binary_replaced: devmap executable changed on disk"},
						},
					},
				})
				continue
			}

			params, _ := req["params"].(map[string]any)
			toolName, _ := params["name"].(string)
			toolArgs, _ := params["arguments"].(map[string]any)

			reportedRoot := repoRoot
			if mode == "wrong-root" {
				reportedRoot = filepath.Join(filepath.Dir(repoRoot), "other-checkout")
			}
			repoAttr := map[string]any{
				"root":          reportedRoot,
				"store":         filepath.Join(reportedRoot, ".devcouncil/codeintel/devmap.sqlite"),
				"resolved_from": "repo_path",
			}

			var structured map[string]any
			switch toolName {
			case "devmap_status":
				if statusFixtureFile != "" {
					raw, err := os.ReadFile(statusFixtureFile)
					if err != nil {
						_, _ = fmt.Fprintf(os.Stderr, "read status fixture: %v\n", err)
						os.Exit(2)
					}
					if err := json.Unmarshal(raw, &structured); err != nil {
						_, _ = fmt.Fprintf(os.Stderr, "unmarshal status fixture: %v\n", err)
						os.Exit(2)
					}
					structured["repository"] = repoAttr
					break
				}
				writeJSON(map[string]any{
					"jsonrpc": "2.0",
					"id":      id,
					"result": map[string]any{
						"isError": true,
						"content": []map[string]any{
							{"type": "text", "text": "unexpected warm MCP devmap_status call: status must route through CLI"},
						},
					},
				})
				continue
			case "devmap_dependencies":
				target, _ := toolArgs["target"].(string)
				structured = map[string]any{
					"items": []map[string]any{
						{
							"source_file":   target,
							"source_symbol": "Caller",
							"target_file":   "pkga/a.go",
							"target_symbol": "Alpha",
							"edge_kind":     "calls",
							"confidence":    0.95,
						},
					},
					"shown":      1,
					"hidden":     0,
					"total":      1,
					"truncated":  false,
					"repository": repoAttr,
				}
			case "devmap_search":
				structured = map[string]any{
					"items": []map[string]any{
						{
							"file_path":   "pkga/a.go",
							"symbol_name": "Alpha",
							"kind":        "function",
							"score":       1.0,
							"source_span": "1..4",
						},
					},
					"shown":      1,
					"hidden":     0,
					"total":      1,
					"truncated":  false,
					"repository": repoAttr,
				}
			case "devmap_dead_symbols":
				structured = map[string]any{
					"items": []map[string]any{
						{
							"file_path":        "pkga/a.go",
							"symbol_name":      "NeverCalled",
							"confidence":       0.9,
							"is_exempt":        false,
							"exemption_reason": nil,
						},
					},
					"shown":      1,
					"hidden":     0,
					"total":      1,
					"truncated":  false,
					"repository": repoAttr,
				}
			case "devmap_explore":
				query, _ := toolArgs["query"].(string)
				structured = map[string]any{
					"query": query,
					"limit": 20,
					"definitions": map[string]any{
						"items": []map[string]any{
							{"symbol_name": query, "file_path": "pkga/a.go"},
						},
						"resolution":  "Available",
						"shown":       1,
						"total":       1,
						"hidden":      0,
						"truncated":   false,
						"tokens_used": 12,
					},
					"blast_radius": map[string]any{
						"layers": map[string]any{
							"items":       []any{},
							"resolution":  "Available",
							"shown":       0,
							"total":       0,
							"hidden":      0,
							"truncated":   false,
							"tokens_used": 0,
						},
					},
					"budget":     map[string]any{},
					"repository": repoAttr,
				}
			case "devmap_impact":
				target, _ := toolArgs["target"].(string)
				structured = map[string]any{
					"items": []map[string]any{
						{
							"source_file":   "pkgb/b.go",
							"source_symbol": "Caller",
							"target_file":   "pkga/a.go",
							"target_symbol": target,
							"edge_kind":     "calls",
							"confidence":    1.0,
						},
					},
					"resolution":  "Available",
					"shown":       1,
					"total":       1,
					"hidden":      0,
					"truncated":   false,
					"tokens_used": 10,
					"repository":  repoAttr,
				}
			case "devmap_trace":
				from, _ := toolArgs["from"].(string)
				to, _ := toolArgs["to"].(string)
				structured = map[string]any{
					"items": []map[string]any{
						{
							"source_file":   "pkgb/b.go",
							"source_symbol": from,
							"target_file":   "pkga/a.go",
							"target_symbol": to,
							"edge_kind":     "calls",
							"confidence":    1.0,
						},
					},
					"resolution":  "Available",
					"shown":       1,
					"total":       1,
					"hidden":      0,
					"truncated":   false,
					"tokens_used": 10,
					"repository":  repoAttr,
				}
			case "devmap_affected_tests":
				targets, _ := toolArgs["targets"].([]any)
				structured = map[string]any{
					"targets": targets,
					"tests": map[string]any{
						"items": []map[string]any{
							{"file_path": "pkga/a_test.go"},
						},
						"resolution":  "Available",
						"shown":       1,
						"total":       1,
						"hidden":      0,
						"truncated":   false,
						"tokens_used": 8,
					},
					"blast_radius": map[string]any{
						"layers": map[string]any{
							"items":       []any{},
							"resolution":  "Available",
							"shown":       0,
							"total":       0,
							"hidden":      0,
							"truncated":   false,
							"tokens_used": 0,
						},
					},
					"repository": repoAttr,
				}
			case "devmap_neighbors":
				targets, _ := toolArgs["targets"].([]any)
				first := "Alpha"
				if len(targets) > 0 {
					if s, ok := targets[0].(string); ok {
						first = s
					}
				}
				structured = map[string]any{
					"neighbors": []map[string]any{
						{
							"target": first,
							"callers": map[string]any{
								"items": []map[string]any{
									{
										"source_file":   "pkgb/b.go",
										"source_symbol": "Beta",
										"target_file":   "pkga/a.go",
										"target_symbol": first,
										"edge_kind":     "calls",
										"confidence":    1.0,
									},
								},
								"hidden": 0,
							},
							"callees": map[string]any{
								"items":  []any{},
								"hidden": 0,
							},
						},
					},
					"repository": repoAttr,
				}
			case "devmap_ask_evidence":
				structured = map[string]any{
					"files":       []any{},
					"resolution":  "Available",
					"shown":       0,
					"total":       0,
					"hidden":      0,
					"truncated":   false,
					"tokens_used": 0,
					"repository":  repoAttr,
				}
			case "devmap_blast", "devmap_suspects", "devmap_skeleton", "devmap_literals",
				"devmap_doc_drift", "devmap_routes", "devmap_api_impact", "devmap_cypher", "devmap_preview":
				structured = map[string]any{
					"tool":       toolName,
					"args":       toolArgs,
					"repository": repoAttr,
				}
			}

			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"result": map[string]any{
					"isError":           false,
					"content":           []map[string]any{{"type": "text", "text": "{}"}},
					"structuredContent": structured,
				},
			})
		}
	}
	os.Exit(0)
}

func writeWarmHelperWrapper(t *testing.T, mode, root, countFile string) string {
	t.Helper()
	wrapper := filepath.Join(t.TempDir(), "fake-devmap")
	script := fmt.Sprintf(
		"#!/bin/sh\nexport GO_WANT_WARM_MCP_HELPER=1\nexport WARM_HELPER_MODE=%q\nexport WARM_HELPER_ROOT=%q\nexport WARM_HELPER_COUNT_FILE=%q\nexec %q -test.run=^TestWarmMCPHelperProcess$ -- \"$@\"\n",
		mode, root, countFile, os.Args[0],
	)
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return wrapper
}

func countSpawns(t *testing.T, countFile string) map[string]int {
	t.Helper()
	raw, err := os.ReadFile(countFile)
	if err != nil {
		t.Fatal(err)
	}
	counts := map[string]int{}
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if line == "" {
			continue
		}
		tag, _, ok := strings.Cut(line, ":")
		if ok {
			counts[tag]++
		}
	}
	return counts
}

func TestWarmSessionSingleProcess25ConcurrentDeps(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "ok", root, countFile)

	base := New(bin, root)
	ctx := context.Background()
	if err := base.Probe(ctx); err != nil {
		t.Fatalf("probe: %v", err)
	}

	session := base.WarmSession()
	defer func() {
		if err := session.Close(); err != nil {
			t.Fatalf("close: %v", err)
		}
	}()

	callCtx := WithCall(ctx)
	st, err := session.Available(callCtx)
	if err != nil {
		t.Fatalf("available: %v", err)
	}
	if st.GenerationID != 3 || st.DBPath == "" || st.HostContractVersion != HostContractVersion || !st.ReaderReady || !st.QueryReady ||
		st.SchemaRelation != "current" || st.SchemaVersion <= 0 || st.ExpectedSchemaVersion <= 0 ||
		st.BinaryVersion == "" || st.Capabilities["explore"] != true {
		t.Fatalf("unexpected warm status: %+v", st)
	}

	const files = 25
	var wg sync.WaitGroup
	errs := make(chan error, files)
	for i := range files {
		wg.Add(1)
		go func(idx int) {
			defer wg.Done()
			target := fmt.Sprintf("pkg/file_%02d.go", idx)
			res, err := session.Deps(callCtx, target)
			if err != nil {
				errs <- err
				return
			}
			if len(res.Items) != 1 || res.Items[0].SourceFile != target {
				errs <- fmt.Errorf("unexpected deps for %s: %+v", target, res.Items)
			}
		}(i)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatal(err)
	}

	if found, err := session.Search(callCtx, "Alpha"); err != nil || len(found.Items) != 1 {
		t.Fatalf("warm search = %+v, err = %v", found, err)
	}
	if dead, err := session.Dead(callCtx); err != nil || len(dead.Items) != 1 {
		t.Fatalf("warm dead = %+v, err = %v", dead, err)
	}

	counts := countSpawns(t, countFile)
	if counts["probe"] != 1 {
		t.Fatalf("expected 1 probe process, got %v", counts)
	}
	if counts["mcp"] != 1 {
		t.Fatalf("expected 1 warm mcp process across 25 Deps + Search + Dead, got %v", counts)
	}
	if counts["cli_status"] != 1 || counts["cli"] != 1 || counts["cli_query"] != 0 {
		t.Fatalf("expected exactly 1 memoized CLI status spawn and 0 query CLI fallbacks, got %v", counts)
	}
}

func TestWarmMCPAttributionMismatchFailsClosed(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "wrong-root", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	_, err := c.Search(context.Background(), "Alpha")
	if err == nil || !strings.Contains(err.Error(), "repository.root mismatch") {
		t.Fatalf("expected fail-closed repository.root mismatch error, got %v", err)
	}
}

func TestWarmMCPBinaryReplacedRestartsOnceAndSucceeds(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "binary-replaced-once", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	found, err := c.Search(WithCall(context.Background()), "Alpha")
	if err != nil {
		t.Fatalf("expected transparent recovery after binary_replaced, got: %v", err)
	}
	if len(found.Items) != 1 || found.Items[0].Name != "Alpha" {
		t.Fatalf("unexpected search items after restart: %+v", found.Items)
	}
	counts := countSpawns(t, countFile)
	if counts["mcp"] != 2 {
		t.Fatalf("expected 2 mcp spawns (initial + 1 restart), got %v", counts)
	}
}

func TestWarmMCPFallsBackCleanlyWhenBinaryLacksMCP(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "no-mcp", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	found, err := c.Search(WithCall(context.Background()), "Alpha")
	if err != nil {
		t.Fatalf("expected fallback to CLI when mcp is unsupported, got: %v", err)
	}
	if len(found.Items) != 1 || found.Items[0].Name != "Alpha" {
		t.Fatalf("unexpected CLI fallback search result: %+v", found.Items)
	}
}

func TestWarmMCPLiveContractMatchesCLI(t *testing.T) {
	// The client needs tools outside the `core` set, whatever the caller's own
	// DEVMAP_MCP_TOOLS says.
	t.Setenv("DEVMAP_MCP_TOOLS", "core")
	bin := devmapBinary(t)
	root := fixtureRepo(t)

	ctx := context.Background()
	warm := NewWarm(bin, root)
	warm.Timeout = 60 * time.Second
	defer warm.Close()

	// Unbuilt repository: status goes directly to CLI and returns structured unbuilt JSON without error.
	unbuilt, err := warm.Status(ctx)
	if err != nil {
		t.Fatalf("warm status on unbuilt repo: %v", err)
	}
	if unbuilt.ReaderReady || unbuilt.QueryReady || unbuilt.SchemaRelation != "missing" {
		t.Fatalf("unexpected unbuilt status: %+v", unbuilt)
	}
	if unbuilt.HostContractVersion != HostContractVersion || unbuilt.ExpectedSchemaVersion <= 0 || unbuilt.BinaryVersion == "" {
		t.Fatalf("unbuilt status missing host contract metadata: %+v", unbuilt)
	}

	cold := New(bin, root)
	cold.Timeout = 60 * time.Second
	if _, err := cold.Build(ctx, 2*time.Minute); err != nil {
		t.Fatalf("build: %v", err)
	}

	coldStatus, err := cold.Status(ctx)
	if err != nil {
		t.Fatalf("cold status: %v", err)
	}

	callCtx := WithCall(ctx)
	st, err := warm.Available(callCtx)
	if err != nil {
		t.Fatalf("warm available: %v", err)
	}
	if st.GenerationID <= 0 || st.NodeCount <= 0 || st.DBPath == "" {
		t.Fatalf("unexpected warm status: %+v", st)
	}
	if st.HostContractVersion != HostContractVersion {
		t.Fatalf("HostContractVersion = %d, want %d", st.HostContractVersion, HostContractVersion)
	}
	if !st.ReaderReady || !st.QueryReady {
		t.Fatalf("expected ReaderReady && QueryReady, got reader_ready=%t query_ready=%t", st.ReaderReady, st.QueryReady)
	}
	if st.SchemaRelation != "current" {
		t.Fatalf("SchemaRelation = %q, want %q", st.SchemaRelation, "current")
	}
	if st.SchemaVersion <= 0 || st.SchemaVersion != coldStatus.SchemaVersion {
		t.Fatalf("SchemaVersion = %d, want %d (>0)", st.SchemaVersion, coldStatus.SchemaVersion)
	}
	if st.ExpectedSchemaVersion <= 0 || st.ExpectedSchemaVersion != coldStatus.ExpectedSchemaVersion {
		t.Fatalf("ExpectedSchemaVersion = %d, want %d (>0)", st.ExpectedSchemaVersion, coldStatus.ExpectedSchemaVersion)
	}
	if st.BinaryVersion == "" || st.BinaryVersion != coldStatus.BinaryVersion {
		t.Fatalf("BinaryVersion = %q, want %q (non-empty)", st.BinaryVersion, coldStatus.BinaryVersion)
	}
	if len(st.Capabilities) == 0 || st.Capabilities[string(QueryExplore)] != true {
		t.Fatalf("Capabilities missing explore=true: %+v", st.Capabilities)
	}

	// Advanced() inside the SAME WithCall scope must reuse the complete CLI status and succeed.
	adv, err := warm.Advanced(callCtx, AdvancedQuery{
		Kind:          QueryExplore,
		Query:         "Alpha",
		Depth:         2,
		MinConfidence: 0,
	})
	if err != nil {
		t.Fatalf("warm Advanced(explore) inside WithCall: %v", err)
	}
	if err := ValidateAdvancedResult(QueryExplore, adv); err != nil {
		t.Fatalf("ValidateAdvancedResult: %v", err)
	}

	coldSearch, err := cold.Search(WithCall(ctx), "Alpha")
	if err != nil {
		t.Fatalf("cold search: %v", err)
	}
	warmSearch, err := warm.Search(WithCall(ctx), "Alpha")
	if err != nil {
		t.Fatalf("warm search: %v", err)
	}
	if len(warmSearch.Items) != len(coldSearch.Items) || len(warmSearch.Items) == 0 {
		t.Fatalf("warm vs cold search mismatch: warm=%+v cold=%+v", warmSearch.Items, coldSearch.Items)
	}

	coldDeps, err := cold.Deps(WithCall(ctx), "pkgb/b.go")
	if err != nil {
		t.Fatalf("cold deps: %v", err)
	}
	warmDeps, err := warm.Deps(WithCall(ctx), "pkgb/b.go")
	if err != nil {
		t.Fatalf("warm deps: %v", err)
	}
	if len(warmDeps.Items) != len(coldDeps.Items) || len(warmDeps.Items) == 0 {
		t.Fatalf("warm vs cold deps mismatch: warm=%+v cold=%+v", warmDeps.Items, coldDeps.Items)
	}
}

// mcpPids lists the pids of the helper `mcp` processes in spawn order.
func mcpPids(t *testing.T, countFile string) []int {
	t.Helper()
	raw, err := os.ReadFile(countFile)
	if err != nil {
		t.Fatal(err)
	}
	var pids []int
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		tag, pid, ok := strings.Cut(line, ":")
		if !ok || tag != "mcp" {
			continue
		}
		var n int
		if _, err := fmt.Sscanf(pid, "%d", &n); err == nil {
			pids = append(pids, n)
		}
	}
	return pids
}

func waitPidGone(t *testing.T, pid int, within time.Duration) bool {
	t.Helper()
	deadline := time.Now().Add(within)
	for time.Now().Before(deadline) {
		if err := syscall.Kill(pid, 0); err == syscall.ESRCH {
			return true
		}
		time.Sleep(20 * time.Millisecond)
	}
	return syscall.Kill(pid, 0) == syscall.ESRCH
}

func TestWarmMCPHungServerIsRestarted(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "hang-first", root, countFile)

	c := NewWarm(bin, root)
	c.Timeout = 750 * time.Millisecond
	defer c.Close()

	_, err := c.Search(WithCall(context.Background()), "Alpha")
	if err == nil || !strings.Contains(err.Error(), "deadline exceeded") {
		t.Fatalf("call 1 must return a deadline error, got %v", err)
	}
	c.Timeout = 10 * time.Second
	found, err := c.Search(WithCall(context.Background()), "Alpha")
	if err != nil {
		t.Fatalf("call 2 must succeed on a fresh process, got %v", err)
	}
	if len(found.Items) != 1 {
		t.Fatalf("unexpected items: %+v", found.Items)
	}
	pids := mcpPids(t, countFile)
	if len(pids) != 2 {
		t.Fatalf("expected a second mcp process, got pids %v", pids)
	}
	if !waitPidGone(t, pids[0], 3*time.Second) {
		t.Fatalf("hung server pid %d is still alive", pids[0])
	}
}

func TestWarmMCPOwnerContextCancelKillsProcess(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "ok", root, countFile)

	owner, cancel := context.WithCancel(context.Background())
	defer cancel()
	c := New(bin, root)
	c.EnableWarmMCPContext(owner)
	defer c.Close()

	if _, err := c.Search(WithCall(context.Background()), "Alpha"); err != nil {
		t.Fatalf("search: %v", err)
	}
	pids := mcpPids(t, countFile)
	if len(pids) != 1 {
		t.Fatalf("expected one mcp process, got %v", pids)
	}
	cancel()
	if !waitPidGone(t, pids[0], 2*time.Second) {
		t.Fatalf("mcp pid %d survived cancellation of its owner context", pids[0])
	}
}

func TestWarmMCPSessionUsesClientEnv(t *testing.T) {
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "topsecret")
	root := t.TempDir()
	helper := writeWarmHelperWrapper(t, "ok", root, filepath.Join(t.TempDir(), "spawns.log"))
	envLog := filepath.Join(t.TempDir(), "env.log")
	bin := filepath.Join(t.TempDir(), "devmap")
	script := fmt.Sprintf("#!/bin/sh\necho \"${DEVCOUNCIL_WEBHOOK_SECRET:-unset} ${CLIENT_MARK:-unset} ${DEVMAP_MCP_TOOLS:-unset}\" >> %q\nexec %q \"$@\"\n", envLog, helper)
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name string
		env  []string
		want string
	}{
		{"inherited", nil, "topsecret unset all"},
		{"restricted", []string{"PATH=" + os.Getenv("PATH"), "CLIENT_MARK=mine", "DEVMAP_MCP_TOOLS=core"}, "unset mine all"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if err := os.WriteFile(envLog, nil, 0o600); err != nil {
				t.Fatal(err)
			}
			c := NewWarm(bin, root)
			c.Env = tc.env
			defer c.Close()
			if _, err := c.Search(WithCall(context.Background()), "Alpha"); err != nil {
				t.Fatalf("search: %v", err)
			}
			raw, err := os.ReadFile(envLog)
			if err != nil {
				t.Fatal(err)
			}
			if lines := strings.Split(strings.TrimSpace(string(raw)), "\n"); !slices.Contains(lines, tc.want) {
				t.Fatalf("no devmap process ran with %q, got %q", tc.want, lines)
			}
			if tc.env != nil && strings.Contains(string(raw), "topsecret") {
				t.Fatalf("the restricted client leaked the parent environment: %q", raw)
			}
		})
	}
}

func TestWarmMCPSessionDeathCarriesStderr(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "die-on-call", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	_, err := c.Search(WithCall(context.Background()), "Alpha")
	if err == nil {
		t.Fatal("expected an error from a server that exits mid-call")
	}
	if !strings.Contains(err.Error(), "boom") || !strings.Contains(err.Error(), "exit status 3") {
		t.Fatalf("error must carry the exit status and the stderr tail, got %v", err)
	}
}

func TestWarmMCPAdvancedQueriesUseWarmSession(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "ok", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	ctx := context.Background()
	for _, q := range []AdvancedQuery{
		{Kind: QueryExplore, Query: "Alpha", Depth: 2, Budget: 1500, MinConfidence: 0.25},
		{Kind: QueryImpact, Query: "Alpha", Depth: 3, Budget: 1500, MinRung: "high"},
		{Kind: QueryTrace, Query: "Beta", To: "Alpha", Depth: 3, Budget: 1500, MinRung: "deterministic"},
		{Kind: QueryAffected, Targets: []string{"pkga/a.go", "Alpha"}, Depth: 2, Budget: 1500, MinConfidence: 0.5},
	} {
		res, err := c.Advanced(ctx, q)
		if err != nil {
			t.Fatalf("warm Advanced(%s) failed: %v", q.Kind, err)
		}
		if err := ValidateAdvancedResult(q.Kind, res); err != nil {
			t.Fatalf("ValidateAdvancedResult(%s): %v", q.Kind, err)
		}
	}

	neighbors, err := c.Neighbors(WithCall(ctx), 2, "Alpha")
	if err != nil {
		t.Fatalf("warm Neighbors failed: %v", err)
	}
	if len(neighbors.Items) != 1 || neighbors.Items[0].Target != "Alpha" || len(neighbors.Items[0].Callers.Items) != 1 {
		t.Fatalf("unexpected warm Neighbors: %+v", neighbors.Items)
	}

	deps, err := c.Deps(WithCall(ctx), "pkgb/b.go")
	if err != nil || len(deps.Items) != 1 {
		t.Fatalf("warm Deps = %+v, err = %v", deps, err)
	}

	counts := countSpawns(t, countFile)
	if counts["mcp"] != 1 {
		t.Fatalf("expected exactly 1 warm mcp process across Explore+Impact+Trace+Affected+Neighbors+Deps, got %v", counts)
	}
	// Each Advanced() performs 2 CLI status checks (before & after snapshot qualification);
	// Neighbors + Deps under separate WithCall scopes each perform 1 CLI status check (10 total, 0 query fallbacks).
	if counts["cli"] != 10 || counts["cli_status"] != 10 || counts["cli_query"] != 0 {
		t.Fatalf("expected 10 CLI status spawns and 0 query CLI fallbacks, got %v", counts)
	}
}

func TestWarmMCPWithCallAvailableThenAdvancedSucceeds(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "ok", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	callCtx := WithCall(context.Background())
	st, err := c.Available(callCtx)
	if err != nil {
		t.Fatalf("Available(callCtx): %v", err)
	}
	if st.HostContractVersion != HostContractVersion || !st.ReaderReady || !st.QueryReady || st.SchemaRelation != "current" {
		t.Fatalf("incomplete status from Available: %+v", st)
	}

	res, err := c.Advanced(callCtx, AdvancedQuery{
		Kind:          QueryExplore,
		Query:         "Alpha",
		Depth:         2,
		Budget:        1500,
		MinConfidence: 0.25,
	})
	if err != nil {
		t.Fatalf("Advanced(callCtx) after Available(callCtx): %v", err)
	}
	if err := ValidateAdvancedResult(QueryExplore, res); err != nil {
		t.Fatalf("ValidateAdvancedResult: %v", err)
	}

	counts := countSpawns(t, countFile)
	if counts["cli_status"] != 1 || counts["cli_query"] != 0 {
		t.Fatalf("expected 1 shared CLI status spawn and 0 query CLI fallbacks, got %v", counts)
	}
	if counts["mcp"] != 1 {
		t.Fatalf("expected 1 warm mcp process for explore query, got %v", counts)
	}
}

func TestWarmMCPStatusOnUnbuiltRepoUsesCLI(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "unbuilt", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	st, err := c.Status(context.Background())
	if err != nil {
		t.Fatalf("Status on unbuilt repo failed: %v", err)
	}
	if st.ReaderReady || st.QueryReady || st.SchemaRelation != "missing" || st.HostContractVersion != HostContractVersion {
		t.Fatalf("unexpected unbuilt status: %+v", st)
	}

	counts := countSpawns(t, countFile)
	if counts["cli_status"] != 1 || counts["mcp"] != 0 {
		t.Fatalf("expected 1 CLI status spawn and 0 warm mcp spawns on unbuilt status, got %v", counts)
	}
}

func TestCallMemoIgnoresNonCLIStatus(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "ok", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	scope := WithCall(context.Background())
	m := scope.Value(callKey{}).(*callMemo)
	// Simulate an incomplete non-CLI status entry in callMemo.
	m.client = c
	m.status = &Status{GenerationID: 3, NodeCount: 42, IsFresh: true}
	m.statusIsCLI = false

	st, err := c.Status(withCLIStatus(scope))
	if err != nil {
		t.Fatalf("Status(withCLIStatus(scope)): %v", err)
	}
	if st.HostContractVersion != HostContractVersion || !st.ReaderReady || !st.QueryReady || st.SchemaRelation != "current" {
		t.Fatalf("expected complete CLI status bypassing non-CLI memo, got %+v", st)
	}
	if !m.statusIsCLI || m.status.HostContractVersion != HostContractVersion {
		t.Fatalf("expected callMemo to be upgraded with complete CLI status, got isCLI=%t status=%+v", m.statusIsCLI, m.status)
	}
}

func TestWarmMCPAll9ExtendedKindsAndAskEvidenceReuseWarmSession(t *testing.T) {
	root := t.TempDir()
	countFile := filepath.Join(t.TempDir(), "spawns.log")
	bin := writeWarmHelperWrapper(t, "ok", root, countFile)

	c := NewWarm(bin, root)
	defer c.Close()

	ctx := context.Background()
	cases := []struct {
		query    AdvancedQuery
		wantTool string
	}{
		{AdvancedQuery{Kind: QueryBlast, Since: "HEAD~1", Depth: 2}, "devmap_blast"},
		{AdvancedQuery{Kind: QueryBlast, At: "pkga/a.go:1-5"}, "devmap_blast"},
		{AdvancedQuery{Kind: QuerySuspects, Query: "Alpha", Since: "HEAD~2", Depth: 2}, "devmap_suspects"},
		{AdvancedQuery{Kind: QuerySkeleton, File: "pkga/a.go", Budget: 1500}, "devmap_skeleton"},
		{AdvancedQuery{Kind: QueryLiterals, Query: "--sky-time", Exact: true, Budget: 1500}, "devmap_literals"},
		{AdvancedQuery{Kind: QueryDocDrift, Targets: []string{"README.md"}, Budget: 1500}, "devmap_doc_drift"},
		{AdvancedQuery{Kind: QueryRoutes, Filter: "/api", Budget: 1500}, "devmap_routes"},
		{AdvancedQuery{Kind: QueryAPIImpact, Route: "GET /health"}, "devmap_api_impact"},
		{AdvancedQuery{Kind: QueryCypher, Query: "MATCH (a)-[:calls]->(b) RETURN a, b", Limit: 10}, "devmap_cypher"},
		{AdvancedQuery{Kind: QueryPreview, File: "pkga/a.go", Content: "package pkga\n", MinConfidence: 0.7, Budget: 1500}, "devmap_preview"},
	}

	for _, tc := range cases {
		t.Run(string(tc.query.Kind), func(t *testing.T) {
			res, err := c.Advanced(ctx, tc.query)
			if err != nil {
				t.Fatalf("warm Advanced(%s) failed: %v", tc.query.Kind, err)
			}
			var got struct {
				Tool string         `json:"tool"`
				Args map[string]any `json:"args"`
			}
			if err := json.Unmarshal(res.Data, &got); err != nil {
				t.Fatalf("unmarshal %s: %v", tc.query.Kind, err)
			}
			if got.Tool != tc.wantTool {
				t.Fatalf("got tool %q, want %q", got.Tool, tc.wantTool)
			}
			if tc.query.Kind == QueryPreview && got.Args["content"] != tc.query.Content {
				t.Fatalf("preview content = %v, want %q", got.Args["content"], tc.query.Content)
			}
		})
	}

	counts := countSpawns(t, countFile)
	if counts["mcp"] != 1 {
		t.Fatalf("expected 1 warm mcp process across all extended queries, got %v", counts)
	}
	// Each of the 10 Advanced calls runs 2 CLI-only status checks (20 total) and 0 query CLI fallbacks.
	if counts["cli"] != len(cases)*2 {
		t.Fatalf("expected %d CLI status spawns and 0 query CLI fallbacks, got %v", len(cases)*2, counts)
	}
}

func writeWarmHelperWrapperWithStatusFile(t *testing.T, mode, root, countFile, statusFile string) string {
	t.Helper()
	wrapper := filepath.Join(t.TempDir(), "fake-devmap")
	script := fmt.Sprintf(
		"#!/bin/sh\nexport GO_WANT_WARM_MCP_HELPER=1\nexport WARM_HELPER_MODE=%q\nexport WARM_HELPER_ROOT=%q\nexport WARM_HELPER_COUNT_FILE=%q\nexport WARM_HELPER_STATUS_FILE=%q\nexec %q -test.run=^TestWarmMCPHelperProcess$ -- \"$@\"\n",
		mode, root, countFile, statusFile, os.Args[0],
	)
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return wrapper
}

// The newest fixture stands for a host ahead of this one. It must not name a
// store older than the one this tree writes, or it stands for a mix nobody has.
func TestNewestStatusFixtureNamesTheStoreSchemaThisTreeWrites(t *testing.T) {
	raw, err := os.ReadFile("../../../../protocols/schema-versions/v1.json")
	if err != nil {
		t.Fatal(err)
	}
	var contract struct {
		DevmapStore struct {
			Current int `json:"current_schema_version"`
		} `json:"devmap_store"`
	}
	if err := json.Unmarshal(raw, &contract); err != nil {
		t.Fatal(err)
	}
	raw, err = os.ReadFile("testdata/status_v5.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Stored   int `json:"schema_version"`
		Expected int `json:"expected_schema_version"`
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatal(err)
	}
	want := contract.DevmapStore.Current
	if want == 0 || fixture.Stored != want || fixture.Expected != want {
		t.Fatalf("status_v5.json names store schema %d (expected %d), want %d", fixture.Stored, fixture.Expected, want)
	}
}

func TestHostContractGoldenStatusFixtures(t *testing.T) {
	cases := []struct {
		name          string
		fixture       string
		wantVersion   int
		wantSupported bool
	}{
		{name: "v2_unsupported_too_old", fixture: "testdata/status_v2.json", wantVersion: 2, wantSupported: false},
		{name: "v3_supported_min", fixture: "testdata/status_v3.json", wantVersion: 3, wantSupported: true},
		{name: "v4_supported_current", fixture: "testdata/status_v4.json", wantVersion: 4, wantSupported: true},
		{name: "v5_unsupported_too_new", fixture: "testdata/status_v5.json", wantVersion: 5, wantSupported: false},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			raw, err := os.ReadFile(tc.fixture)
			if err != nil {
				t.Fatalf("read fixture %s: %v", tc.fixture, err)
			}
			var st Status
			if err := json.Unmarshal(raw, &st); err != nil {
				t.Fatalf("unmarshal fixture %s: %v", tc.fixture, err)
			}
			if st.HostContractVersion != tc.wantVersion {
				t.Fatalf("fixture %s host_contract_version = %d, want %d", tc.fixture, st.HostContractVersion, tc.wantVersion)
			}
			if got := IsSupportedHostContractVersion(st.HostContractVersion); got != tc.wantSupported {
				t.Fatalf("IsSupportedHostContractVersion(%d) = %t, want %t", st.HostContractVersion, got, tc.wantSupported)
			}
			if got := QualifiesWarmStatus(&st); got != tc.wantSupported {
				t.Fatalf("QualifiesWarmStatus(%s) = %t, want %t", tc.fixture, got, tc.wantSupported)
			}
			if got := statusQualifiesWarm(&st); got != tc.wantSupported {
				t.Fatalf("statusQualifiesWarm(%s) = %t, want %t", tc.fixture, got, tc.wantSupported)
			}

			validateErr := ValidateHostContractStatus(&st)
			advErr := validateAdvancedStatus(&st, QueryExplore)
			if tc.wantSupported {
				if validateErr != nil {
					t.Fatalf("ValidateHostContractStatus(%s) unexpected error: %v", tc.fixture, validateErr)
				}
				if advErr != nil {
					t.Fatalf("validateAdvancedStatus(%s) unexpected error: %v", tc.fixture, advErr)
				}
			} else {
				if validateErr == nil || !strings.Contains(validateErr.Error(), "unsupported") {
					t.Fatalf("ValidateHostContractStatus(%s) = %v, want unsupported error", tc.fixture, validateErr)
				}
				if advErr == nil || !strings.Contains(advErr.Error(), "unsupported") {
					t.Fatalf("validateAdvancedStatus(%s) = %v, want unsupported error", tc.fixture, advErr)
				}
			}

			// Verify end-to-end warm MCP status qualification and cold CLI fallback.
			absFixture, err := filepath.Abs(tc.fixture)
			if err != nil {
				t.Fatalf("abs fixture: %v", err)
			}
			root := t.TempDir()
			countFile := filepath.Join(t.TempDir(), "spawns.log")
			bin := writeWarmHelperWrapperWithStatusFile(t, "ok", root, countFile, absFixture)

			warm := NewWarm(bin, root)
			defer warm.Close()

			ctx := context.Background()
			gotStatus, err := warm.Status(withWarmStatus(WithCall(ctx)))
			if err != nil {
				t.Fatalf("warm.Status(%s): %v", tc.fixture, err)
			}
			if gotStatus.HostContractVersion != tc.wantVersion {
				t.Fatalf("warm.Status(%s) host_contract_version = %d, want %d", tc.fixture, gotStatus.HostContractVersion, tc.wantVersion)
			}

			counts := countSpawns(t, countFile)
			if tc.wantSupported {
				if counts["cli_status"] != 0 {
					t.Fatalf("expected warm MCP status to qualify directly for %s without CLI fallback, got counts=%v", tc.fixture, counts)
				}
				if counts["mcp"] != 1 {
					t.Fatalf("expected 1 warm mcp spawn for %s, got counts=%v", tc.fixture, counts)
				}
			} else {
				if counts["cli_status"] == 0 {
					t.Fatalf("expected unsupported %s warm status to fall back to CLI status, got counts=%v", tc.fixture, counts)
				}
			}

			// Verify Advanced() accepts v3/v4 and fails closed on v2/v5.
			_, advCallErr := warm.Advanced(ctx, AdvancedQuery{
				Kind:   QueryExplore,
				Query:  "Alpha",
				Depth:  2,
				Budget: 1500,
			})
			if tc.wantSupported {
				if advCallErr != nil {
					t.Fatalf("warm.Advanced(%s) unexpected error: %v", tc.fixture, advCallErr)
				}
			} else {
				if advCallErr == nil || !strings.Contains(advCallErr.Error(), "unsupported") {
					t.Fatalf("warm.Advanced(%s) = %v, want unsupported host contract error", tc.fixture, advCallErr)
				}
			}
		})
	}
}

// The gates reach devmap through a warm session, and `devmap mcp` shortens its
// answers for a model by default. Losing callers that way would shrink a test
// cone without saying so, so the warm answer must list what the CLI lists.
func TestWarmMCPListsEveryCallerTheCLILists(t *testing.T) {
	t.Setenv("DEVMAP_MCP_ANSWERS", "compact")
	bin := devmapBinary(t)
	root := fixtureRepo(t)
	for i := range 60 {
		body := fmt.Sprintf("package pkgb\n\nimport \"example.com/m/pkga\"\n\nfunc Caller%02d() int { return pkga.Alpha() }\n", i)
		if err := os.WriteFile(filepath.Join(root, "pkgb", fmt.Sprintf("caller_number_%02d.go", i)), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	cold := New(bin, root)
	cold.Timeout = 60 * time.Second
	warm := NewWarm(bin, root)
	warm.Timeout = 60 * time.Second
	defer warm.Close()
	if _, err := cold.Build(context.Background(), 2*time.Minute); err != nil {
		t.Fatalf("build: %v", err)
	}
	callers := func(c *Client) int {
		t.Helper()
		found, err := c.Neighbors(WithCall(context.Background()), 1, "Alpha")
		if err != nil {
			t.Fatalf("neighbors: %v", err)
		}
		if len(found.Items) != 1 {
			t.Fatalf("neighbors named %d targets, want 1", len(found.Items))
		}
		return len(found.Items[0].Callers.Items)
	}
	want, got := callers(cold), callers(warm)
	if !warm.hasLiveWarmSession() {
		t.Fatal("the warm client answered from the CLI, so this compared nothing")
	}
	if want < 40 || got != want {
		t.Fatalf("warm neighbors listed %d callers, the CLI lists %d", got, want)
	}
}
