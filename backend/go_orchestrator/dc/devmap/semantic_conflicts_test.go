package devmap

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func TestDecodeSemanticConflicts(t *testing.T) {
	raw := []byte(`{
		"index_state": "ready",
		"source_freshness": {"fresh": true, "generation_id": 5, "verified_age_ms": 0},
		"repository": {"root": "/tmp/repo", "store": "/tmp/repo/.devmap/devmap.sqlite", "resolved_from": "flag"},
		"target_a": "feat/a",
		"target_b": "feat/b",
		"base_head_sha": "abc123",
		"merge_base_a": "abc123",
		"merge_base_b": "abc123",
		"status": "conflicts",
		"verified": true,
		"csr_graph_available": true,
		"csr_generation": 5,
		"has_conflicts": true,
		"relation": "same_csr_node",
		"direct_dirty_node_overlap": 1,
		"caller_callee_linked_nodes": 0,
		"direct_symbols": [{"file_path": "pkg/a.go", "qualified_name": "pkg.Alpha"}],
		"caller_callee_links": [],
		"diagnostics_truncated": false,
		"truncated": false,
		"future_additive_field": "ignored"
	}`)
	rep, err := DecodeSemanticConflicts(raw)
	if err != nil {
		t.Fatalf("DecodeSemanticConflicts failed: %v", err)
	}
	if rep.IndexState != "ready" || rep.Status != "conflicts" || !rep.Verified {
		t.Fatalf("unexpected decoded report: %+v", rep)
	}
	if rep.SourceFreshness == nil || rep.SourceFreshness.Fresh == nil || !*rep.SourceFreshness.Fresh {
		t.Fatalf("SourceFreshness = %+v, want fresh=true", rep.SourceFreshness)
	}
	if rep.Repository == nil || rep.Repository.Root != "/tmp/repo" {
		t.Fatalf("Repository = %+v, want /tmp/repo", rep.Repository)
	}
	if rep.TargetA != "feat/a" || rep.TargetB != "feat/b" || len(rep.DirectSymbols) != 1 {
		t.Fatalf("unexpected targets/symbols: %+v", rep)
	}
}

func TestDecodeSemanticConflictsRejectsMissingEnvelopeFields(t *testing.T) {
	base := map[string]any{
		"index_state":                "ready",
		"source_freshness":           map[string]any{"fresh": true},
		"repository":                 map[string]any{"root": "/tmp/repo", "store": "/tmp/repo/.devmap/devmap.sqlite"},
		"target_a":                   "feat/a",
		"target_b":                   "feat/b",
		"status":                     "clean",
		"verified":                   true,
		"csr_graph_available":        true,
		"has_conflicts":              false,
		"direct_dirty_node_overlap":  0,
		"caller_callee_linked_nodes": 0,
		"direct_symbols":             []any{},
		"caller_callee_links":        []any{},
		"diagnostics_truncated":      false,
		"truncated":                  false,
	}

	cases := []struct {
		name   string
		mutate func(m map[string]any)
	}{
		{name: "unknown status", mutate: func(m map[string]any) { m["status"] = "bogus" }},
		{name: "missing target_a", mutate: func(m map[string]any) { delete(m, "target_a") }},
		{name: "missing target_b", mutate: func(m map[string]any) { delete(m, "target_b") }},
		{name: "missing index_state", mutate: func(m map[string]any) { delete(m, "index_state") }},
		{name: "invalid index_state", mutate: func(m map[string]any) { m["index_state"] = "corrupt" }},
		{name: "missing source_freshness", mutate: func(m map[string]any) { delete(m, "source_freshness") }},
		{name: "source_freshness missing fresh", mutate: func(m map[string]any) { m["source_freshness"] = map[string]any{"reason": "missing"} }},
		{name: "missing repository", mutate: func(m map[string]any) { delete(m, "repository") }},
		{name: "repository missing root", mutate: func(m map[string]any) { m["repository"] = map[string]any{"store": "/tmp/db.sqlite"} }},
		{name: "repository missing store", mutate: func(m map[string]any) { m["repository"] = map[string]any{"root": "/tmp/repo"} }},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			doc := make(map[string]any, len(base))
			for k, v := range base {
				doc[k] = v
			}
			tc.mutate(doc)
			raw, err := json.Marshal(doc)
			if err != nil {
				t.Fatalf("marshal: %v", err)
			}
			if _, err := DecodeSemanticConflicts(raw); err == nil {
				t.Fatalf("expected error for %s, got nil", tc.name)
			}
		})
	}
}

func TestClientSemanticConflictsInvokesCLIAndDecodesConflictsExitCode(t *testing.T) {
	script := `#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    --help)
      echo 'Usage: devmap manifest [OPTIONS]'
      echo '      --graph-output <PATH>'
      exit 0 ;;
    semantic-conflicts)
      printf '%s\n' '{"index_state":"ready","source_freshness":{"fresh":true,"generation_id":1,"verified_age_ms":0},"repository":{"root":"/tmp/repo","store":"/tmp/repo/.devmap/devmap.sqlite"},"target_a":"branch-a","target_b":"branch-b","status":"conflicts","verified":true,"csr_graph_available":true,"has_conflicts":true,"relation":"same_csr_node","direct_dirty_node_overlap":1,"caller_callee_linked_nodes":0,"direct_symbols":[{"file_path":"a.go","qualified_name":"Alpha"}],"caller_callee_links":[],"diagnostics_truncated":false,"truncated":false}'
      exit 1 ;;
  esac
done
exit 2
`
	bin := filepath.Join(t.TempDir(), "fake-devmap")
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	client := New(bin, t.TempDir())
	rep, err := client.SemanticConflicts(context.Background(), "branch-a", "branch-b", SemanticConflictsOptions{
		BaseRef: "main",
		Limit:   32,
	})
	if err != nil {
		t.Fatalf("SemanticConflicts failed: %v", err)
	}
	if rep.Status != "conflicts" || rep.IndexState != "ready" || rep.HasConflicts == nil || !*rep.HasConflicts {
		t.Fatalf("unexpected report: %+v", rep)
	}

	if _, err := client.SemanticConflicts(context.Background(), "-bad", "branch-b", SemanticConflictsOptions{}); err == nil {
		t.Fatal("expected error for flag-like target_a")
	}
	if _, err := client.SemanticConflicts(context.Background(), "branch-a", "", SemanticConflictsOptions{}); err == nil {
		t.Fatal("expected error for empty target_b")
	}
	if _, err := client.SemanticConflicts(context.Background(), "branch-a", "branch-b", SemanticConflictsOptions{BaseRef: "--bad"}); err == nil {
		t.Fatal("expected error for flag-like base_ref")
	}
}
