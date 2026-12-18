//go:build !windows

package prgate

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

func TestWarmAccessHelperProcess(t *testing.T) {
	if os.Getenv("GO_WANT_WARM_ACCESS_HELPER") != "1" {
		return
	}
	mode := os.Getenv("WARM_ACCESS_MODE")
	root := os.Getenv("WARM_ACCESS_ROOT")
	logFile := os.Getenv("WARM_ACCESS_LOG")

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
		case "tools/list":
			record("mcp_tools_list")
			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"result": map[string]any{
					"tools": []map[string]any{
						{
							"name": "devmap_access",
							"inputSchema": map[string]any{
								"type": "object",
								"properties": map[string]any{
									"target":  map[string]any{"type": "string"},
									"targets": map[string]any{"type": "array"},
								},
							},
						},
					},
				},
			})
		case "tools/call":
			params, _ := req["params"].(map[string]any)
			name, _ := params["name"].(string)
			arguments, _ := params["arguments"].(map[string]any)
			record("mcp_call:" + name)
			if mode == "hang-access" {
				time.Sleep(time.Hour)
			}
			rawTargets, _ := arguments["targets"].([]any)
			record(fmt.Sprintf("batch_size:%d", len(rawTargets)))
			results := make([]map[string]any, 0, len(rawTargets))
			for i, raw := range rawTargets {
				sym, _ := raw.(string)
				switch i % 4 {
				case 0:
					results = append(results, map[string]any{
						"target": sym, "writes": []any{map[string]any{"file_path": "pkg/a.go"}},
						"reads": []any{}, "truncated": false, "unrecorded_sites": 0,
					})
				case 1:
					results = append(results, map[string]any{
						"target": sym, "writes": []any{},
						"reads": []any{map[string]any{"file_path": "pkg/a.go"}}, "truncated": false, "unrecorded_sites": 0,
					})
				case 2:
					results = append(results, map[string]any{
						"target": sym, "writes": []any{}, "reads": []any{}, "truncated": false, "unrecorded_sites": 2,
					})
				case 3:
					results = append(results, map[string]any{
						"target": sym, "writes": []any{}, "reads": []any{}, "truncated": true, "unrecorded_sites": 0,
					})
				}
			}
			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"result": map[string]any{
					"isError": false,
					"structuredContent": map[string]any{
						"repository":  map[string]any{"root": root, "store": filepath.Join(root, "db.sqlite")},
						"index_state": "ready",
						"targets":     rawTargets,
						"results":     results,
					},
				},
			})
		}
	}
	os.Exit(0)
}

func makeWarmAccessHelperBin(t *testing.T, mode, root, logFile string) string {
	t.Helper()
	testBin, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	wrapper := filepath.Join(dir, "devmap")
	script := fmt.Sprintf("#!/bin/sh\nexport GO_WANT_WARM_ACCESS_HELPER=1\nexport WARM_ACCESS_MODE=%q\nexport WARM_ACCESS_ROOT=%q\nexport WARM_ACCESS_LOG=%q\nexec %q -test.run=^TestWarmAccessHelperProcess$ -- \"$@\"\n",
		mode, root, logFile, testBin)
	if err := os.WriteFile(wrapper, []byte(script), 0o700); err != nil { // #nosec G306 -- test executable
		t.Fatal(err)
	}
	return wrapper
}

func TestCollectAccessProvenanceWarmMCPBatches32SeedsInOneCall(t *testing.T) {
	root := t.TempDir()
	logFile := filepath.Join(t.TempDir(), "access.log")
	bin := makeWarmAccessHelperBin(t, "ok", root, logFile)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	dm := devmap.New(bin, root)
	dm.EnableWarmMCPContext(ctx)
	defer dm.Close()

	seeds := make([]devmap.BlastSeed, 32)
	for i := range seeds {
		seeds[i] = devmap.BlastSeed{
			FilePath:      fmt.Sprintf("pkg/f%02d.go", 31-i),
			QualifiedName: fmt.Sprintf("pkg/f%02d.go::Sym%02d", 31-i, 31-i),
			StartLine:     1,
			EndLine:       5,
		}
	}

	summary := CollectAccessProvenance(ctx, dm, seeds, AccessProvenanceOptions{})
	if !summary.Probed || !summary.Available {
		t.Fatalf("summary = %+v, want Probed=true Available=true", summary)
	}
	if summary.SeedsChecked != 32 || summary.SeedsOmitted != 0 {
		t.Fatalf("unexpected seeds counts: %+v", summary)
	}
	// 32 seeds split evenly across the 4 cases: 8 mutating, 8 read-only, 8 unrecorded (16 sites), 8 truncated.
	if summary.MutatingSeeds != 8 || summary.ReadOnlySeeds != 8 || summary.UnrecordedSites != 16 || summary.TruncatedWalks != 8 {
		t.Fatalf("unexpected access counts: %+v", summary)
	}

	rawLog, err := os.ReadFile(logFile)
	if err != nil {
		t.Fatal(err)
	}
	logStr := string(rawLog)
	if strings.Contains(logStr, "cli:") {
		t.Fatalf("warm MCP should skip --help probe and CLI invocations, log:\n%s", logStr)
	}
	if strings.Count(logStr, "mcp_spawn:") != 1 {
		t.Fatalf("expected 1 warm MCP spawn, log:\n%s", logStr)
	}
	if strings.Count(logStr, "mcp_call:devmap_access") != 1 {
		t.Fatalf("expected 1 batched devmap_access call, log:\n%s", logStr)
	}
	if !strings.Contains(logStr, "batch_size:32") {
		t.Fatalf("expected batch_size:32, log:\n%s", logStr)
	}
}

func TestCollectAccessProvenanceOlderBinaryWithoutBatchFallback(t *testing.T) {
	// Older CLI binary supports `devmap access <single>` but rejects >1 target.
	bin := writeFakeAccessDevmap(t, `#!/bin/sh
if [ "$1" = "access" ] && [ "$2" = "--help" ]; then
  echo "Usage: devmap access <TARGET>"
  exit 0
fi
# Count targets after "--"
seen_sep=0
count=0
last=""
for arg in "$@"; do
  if [ "$seen_sep" = "1" ]; then
    count=$((count + 1))
    last="$arg"
  elif [ "$arg" = "--" ]; then
    seen_sep=1
  fi
done
if [ "$count" -gt 1 ]; then
  echo "error: unexpected argument" >&2
  exit 2
fi
case "$last" in
  pkg/a.go::Mutate)
    printf '{"writes":[{"file_path":"pkg/a.go"}],"reads":[],"truncated":false,"unrecorded_sites":0}\n'
    ;;
  pkg/b.go::ReadOnly)
    printf '{"writes":[],"reads":[{"file_path":"pkg/b.go"}],"truncated":false,"unrecorded_sites":0}\n'
    ;;
  *)
    exit 1
    ;;
esac
`)
	root := t.TempDir()
	seeds := []devmap.BlastSeed{
		{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::Mutate", StartLine: 1, EndLine: 5},
		{FilePath: "pkg/b.go", QualifiedName: "pkg/b.go::ReadOnly", StartLine: 1, EndLine: 5},
	}

	summary := CollectAccessProvenance(context.Background(), devmap.New(bin, root), seeds, AccessProvenanceOptions{})
	if !summary.Available || summary.SeedsChecked != 2 || summary.MutatingSeeds != 1 || summary.ReadOnlySeeds != 1 || summary.TruncatedWalks != 0 {
		t.Fatalf("unexpected fallback summary: %+v", summary)
	}
}

func TestCollectAccessProvenanceWarmMCPHungTimeoutKillsGroup(t *testing.T) {
	root := t.TempDir()
	logFile := filepath.Join(t.TempDir(), "hang.log")
	bin := makeWarmAccessHelperBin(t, "hang-access", root, logFile)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	dm := devmap.New(bin, root)
	dm.EnableWarmMCPContext(ctx)
	defer dm.Close()

	seeds := []devmap.BlastSeed{
		{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::SlowA", StartLine: 1, EndLine: 5},
		{FilePath: "pkg/b.go", QualifiedName: "pkg/b.go::SlowB", StartLine: 1, EndLine: 5},
	}

	start := time.Now()
	summary := CollectAccessProvenance(ctx, dm, seeds, AccessProvenanceOptions{
		Timeout: 250 * time.Millisecond,
	})
	elapsed := time.Since(start)
	if elapsed > 3*time.Second {
		t.Fatalf("hung warm MCP access took %s, expected prompt process-group kill", elapsed)
	}
	if !summary.Available || summary.TruncatedWalks == 0 || summary.ReadOnlySeeds != 0 {
		t.Fatalf("hung warm MCP run must mark truncated and never read-only: %+v", summary)
	}
}
