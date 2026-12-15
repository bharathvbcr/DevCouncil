package devmap

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestDecodeSemanticConflicts(t *testing.T) {
	raw := []byte(`{
		"target_a": "aaaa",
		"target_b": "bbbb",
		"base_head_sha": "1111111111111111111111111111111111111111",
		"csr_graph_available": true,
		"csr_generation": 3,
		"degraded_reason": null,
		"has_conflicts": true,
		"relation": "caller_callee_1hop",
		"direct_dirty_node_overlap": 1,
		"caller_callee_linked_nodes": 1,
		"direct_symbols": [{"file_path": "pkg/a.go", "qualified_name": "pkg.Foo", "line": 12}],
		"caller_callee_links": [{
			"caller_file": "pkg/caller.go",
			"caller_symbol": "pkg.Run",
			"caller_line": 20,
			"callee_file": "pkg/callee.go",
			"callee_symbol": "pkg.Helper",
			"callee_line": 7
		}],
		"diagnostics_truncated": false,
		"truncated": false
	}`)

	rep, err := DecodeSemanticConflicts(raw)
	if err != nil {
		t.Fatalf("DecodeSemanticConflicts: %v", err)
	}
	if !rep.HasConflicts || !rep.CSRGraphAvailable || rep.Relation != "caller_callee_1hop" {
		t.Fatalf("unexpected decoded report: %+v", rep)
	}
	if len(rep.DirectSymbols) != 1 || rep.DirectSymbols[0].Line != 12 {
		t.Fatalf("unexpected direct_symbols: %+v", rep.DirectSymbols)
	}
	if len(rep.CallerCalleeLinks) != 1 || rep.CallerCalleeLinks[0].CallerLine != 20 || rep.CallerCalleeLinks[0].CalleeLine != 7 {
		t.Fatalf("unexpected caller_callee_links: %+v", rep.CallerCalleeLinks)
	}

	// Reject path traversal in caller_file.
	bad := []byte(`{
		"target_a": "a", "target_b": "b", "csr_graph_available": true,
		"has_conflicts": true, "direct_dirty_node_overlap": 0, "caller_callee_linked_nodes": 1,
		"caller_callee_links": [{"caller_file":"../etc/passwd","caller_symbol":"x","callee_file":"a.go","callee_symbol":"y"}]
	}`)
	if _, err := DecodeSemanticConflicts(bad); err == nil {
		t.Fatalf("expected error on path traversal in caller_file")
	}
}

func TestClientSemanticConflicts(t *testing.T) {
	dir := t.TempDir()
	bin := filepath.Join(dir, "fake-devmap.sh")
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  status)
    echo '{"db_path":"/tmp/devmap.sqlite","generation_id":2,"host_contract_version":2,"schema_relation":"current","reader_ready":true,"query_ready":true,"capabilities":{"semantic_conflicts":true}}'
    exit 0
    ;;
  semantic-conflicts)
    echo '{"target_a":"aaaa","target_b":"bbbb","base_head_sha":"1111","csr_graph_available":true,"csr_generation":2,"degraded_reason":null,"has_conflicts":true,"relation":"caller_callee_1hop","direct_dirty_node_overlap":0,"caller_callee_linked_nodes":1,"direct_symbols":[],"caller_callee_links":[{"caller_file":"caller.go","caller_symbol":"app.Run","caller_line":4,"callee_file":"callee.go","callee_symbol":"app.Helper","callee_line":3}],"diagnostics_truncated":false,"truncated":false}'
    exit 0
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 2
    ;;
esac
`
	if err := os.WriteFile(bin, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}

	c := New(bin, dir)
	c.Timeout = 10 * time.Second
	rep, err := c.SemanticConflicts(context.Background(), SemanticConflictsOptions{
		TargetA: "aaaa",
		TargetB: "bbbb",
		BaseRef: "1111",
		Limit:   16,
	})
	if err != nil {
		t.Fatalf("SemanticConflicts: %v", err)
	}
	if !rep.HasConflicts || len(rep.CallerCalleeLinks) != 1 {
		t.Fatalf("unexpected report: %+v", rep)
	}
	if rep.Index == nil || rep.Index.GenerationID != 2 {
		t.Fatalf("expected index status generation 2, got %+v", rep.Index)
	}

	// Reject flag-like target_a.
	if _, err := c.SemanticConflicts(context.Background(), SemanticConflictsOptions{
		TargetA: "--evil",
		TargetB: "bbbb",
	}); err == nil || !strings.Contains(err.Error(), "--target-a") {
		t.Fatalf("expected flag injection rejection, got %v", err)
	}
}
