package devmap

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"testing"
	"time"
)

func writeFakeDevmapScript(t *testing.T, body string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell fake script test requires unix sh")
	}
	dir := t.TempDir()
	script := filepath.Join(dir, "devmap")
	if err := os.WriteFile(script, []byte("#!/bin/sh\n"+body+"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	return script
}

func TestDeadDecodesClustersAndExclusions(t *testing.T) {
	payload := `{
  "resolution": "Resolved",
  "items": [
    {
      "symbol_name": "UnusedHelper",
      "file_path": "pkg/a.go",
      "confidence": 0.9,
      "is_exempt": false,
      "evidence": {"first_line": 12}
    }
  ],
  "shown": 1,
  "hidden": 0,
  "total": 1,
  "truncated": false,
  "dead_clusters": [
    {
      "cluster_id": 1,
      "size": 2,
      "members": ["pkg/a.go::CycleA", "pkg/a.go::CycleB"],
      "confidence": 0.85,
      "reason": "closed cycle with zero external callers"
    }
  ],
  "dead_clusters_truncated": 1,
  "dead_clusters_incomplete": "cluster cap reached",
  "excluded": {
    "not_examined": 4,
    "exempt": 2,
    "languages": [{"language": "ruby", "not_examined": 3, "exempt": 0, "by_reason": {}}]
  }
}`
	statusPayload := `{"is_fresh":true,"generation_id":7,"pending_count":0,"quarantined":0}`
	script := `case "$2" in
  status) cat <<'EOF'
` + statusPayload + `
EOF
  ;;
  *) cat <<'EOF'
` + payload + `
EOF
  ;;
esac`
	bin := writeFakeDevmapScript(t, script)
	c := New(bin, t.TempDir())

	res, err := c.Dead(context.Background())
	if err != nil {
		t.Fatalf("Dead failed: %v", err)
	}
	if len(res.Degraded) == 0 {
		t.Fatalf("expected non-empty Degraded when dead_clusters_incomplete and dead_clusters_truncated are set")
	}
	if len(res.Items) != 1 || res.Items[0].Name != "UnusedHelper" {
		t.Fatalf("unexpected dead items: %+v", res.Items)
	}
	if res.Items[0].Evidence == nil || res.Items[0].Evidence.FirstLine == nil || *res.Items[0].Evidence.FirstLine != 12 {
		t.Fatalf("expected first_line=12 in dead symbol evidence, got %+v", res.Items[0].Evidence)
	}
	if len(res.DeadClusters) != 1 || res.DeadClusters[0].Size != 2 || res.DeadClusters[0].ClusterID != 1 {
		t.Fatalf("unexpected dead_clusters: %+v", res.DeadClusters)
	}
	if res.DeadClustersTruncated != 1 {
		t.Fatalf("expected dead_clusters_truncated=1, got %d", res.DeadClustersTruncated)
	}
	if res.DeadClustersIncomplete != "cluster cap reached" {
		t.Fatalf("unexpected dead_clusters_incomplete: %q", res.DeadClustersIncomplete)
	}
	if res.Excluded == nil || res.Excluded.NotExamined != 4 || res.Excluded.Exempt != 2 || len(res.Excluded.Languages) != 1 {
		t.Fatalf("unexpected excluded population: %+v", res.Excluded)
	}
}

func TestDiagnosticsDecodesUnifiedEnvelope(t *testing.T) {
	payload := `{
  "schema_version": 1,
  "resolution": "Resolved",
  "generation_id": 12,
  "scoped_paths": ["pkg/a.go"],
  "dead": {
    "resolution": "Resolved",
    "items": [
      {"symbol_name": "OrphanFn", "file_path": "pkg/a.go", "confidence": 0.9, "is_exempt": false}
    ],
    "shown": 1,
    "hidden": 0,
    "total": 1,
    "truncated": false,
    "dead_clusters": [
      {"cluster_id": 3, "size": 2, "members": ["pkg/a.go::A", "pkg/a.go::B"], "confidence": 0.8, "reason": "cycle"}
    ],
    "dead_clusters_truncated": 0,
    "excluded": {"not_examined": 1, "exempt": 1, "languages": []}
  },
  "unwired": {
    "paths": ["pkg/a.go"],
    "total": 1
  },
  "clones": {
    "groups": {
      "resolution": "Resolved",
      "items": [
        {
          "kind": "exact",
          "signature": 12345,
          "min_nodes": 10,
          "members": [
            {"symbol_name": "Dup1", "qualified_name": "pkg/a.go::Dup1", "file_path": "pkg/a.go", "span_start": 10, "span_end": 25},
            {"symbol_name": "Dup2", "qualified_name": "pkg/b.go::Dup2", "file_path": "pkg/b.go", "span_start": 5, "span_end": 20}
          ]
        }
      ],
      "shown": 1,
      "total": 1,
      "hidden": 0,
      "truncated": false
    },
    "signed_symbols": 2,
    "unsigned_symbols": 0
  },
  "graph_intel": {
    "god_nodes": [
      {"id": "n1", "name": "MegaRouter", "path": "pkg/a.go", "fan_in": 30, "fan_out": 25, "degree": 55}
    ],
    "circular_imports": [
      {"nodes": ["pkg/a.go", "pkg/b.go"], "length": 2}
    ],
    "hotspots": [
      {"path": "pkg/a.go", "churn": 14, "fan_in": 12, "score": 168.0}
    ],
    "hotspots_computed": true
  }
}`
	bin := writeFakeDevmapScript(t, "cat <<'EOF'\n"+payload+"\nEOF")
	c := New(bin, t.TempDir())

	diag, err := c.Diagnostics(context.Background(), DiagnosticsOptions{
		Paths:  []string{"pkg/a.go"},
		Budget: 4000,
	})
	if err != nil {
		t.Fatalf("Diagnostics failed: %v", err)
	}
	if diag.SchemaVersion != 1 || diag.GenerationID == nil || *diag.GenerationID != 12 {
		t.Fatalf("unexpected header: schema=%d gen=%v", diag.SchemaVersion, diag.GenerationID)
	}
	if len(diag.Dead.Items) != 1 || len(diag.Dead.DeadClusters) != 1 {
		t.Fatalf("unexpected dead section: %+v", diag.Dead)
	}
	if len(diag.Unwired.Paths) != 1 || diag.Unwired.Paths[0] != "pkg/a.go" {
		t.Fatalf("unexpected unwired section: %+v", diag.Unwired)
	}
	if len(diag.Clones.Groups.Items) != 1 || diag.Clones.Groups.Items[0].Signature != 12345 {
		t.Fatalf("unexpected clones section: %+v", diag.Clones)
	}
	if !diag.GraphIntel.HotspotsComputed || len(diag.GraphIntel.GodNodes) != 1 || len(diag.GraphIntel.CircularImports) != 1 || len(diag.GraphIntel.Hotspots) != 1 {
		t.Fatalf("unexpected graph_intel section: %+v", diag.GraphIntel)
	}

	if err := ValidateAdvancedQuery(AdvancedQuery{Kind: QueryDiagnostics, Targets: []string{"pkg/a.go"}}); err != nil {
		t.Fatalf("ValidateAdvancedQuery rejected valid diagnostics query: %v", err)
	}
	raw, err := json.Marshal(diag)
	if err != nil {
		t.Fatal(err)
	}
	if err := validateAdvancedEnvelope(QueryDiagnostics, raw); err != nil {
		t.Fatalf("validateAdvancedEnvelope rejected valid diagnostics payload: %v", err)
	}
}

func TestDiagnosticsLiveContract(t *testing.T) {
	bin := devmapBinaryForDiagnostics(t)
	repo := fixtureRepo(t)
	c := New(bin, repo)

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	if _, err := c.Build(ctx, 30*time.Second); err != nil {
		t.Fatalf("Build failed: %v", err)
	}

	deadRes, err := c.Dead(ctx)
	if err != nil {
		t.Fatalf("live Dead failed: %v", err)
	}
	if deadRes.Excluded == nil {
		t.Fatalf("live Dead should populate excluded metadata")
	}

	diag, err := c.Diagnostics(ctx, DiagnosticsOptions{
		Paths:   []string{"pkga/a.go"},
		NoChurn: true,
	})
	if err != nil {
		t.Fatalf("live Diagnostics failed: %v", err)
	}
	if diag.SchemaVersion != 1 {
		t.Fatalf("expected schema_version=1, got %d", diag.SchemaVersion)
	}
	if diag.GenerationID == nil || *diag.GenerationID == 0 {
		t.Fatalf("expected non-zero generation_id, got %v", diag.GenerationID)
	}
	if len(diag.ScopedPaths) != 1 || diag.ScopedPaths[0] != "pkga/a.go" {
		t.Fatalf("unexpected scoped_paths: %+v", diag.ScopedPaths)
	}
	if diag.GraphIntel.HotspotsComputed {
		t.Fatalf("expected hotspots_computed=false when NoChurn=true")
	}
}

func devmapBinaryForDiagnostics(t *testing.T) string {
	t.Helper()
	if p := os.Getenv("MANVI_MAP_BINARY"); p != "" {
		if _, err := os.Stat(p); err == nil {
			return p
		}
	}
	if local := filepath.Join("..", "..", "..", "..", "rust", "target", "debug", "devmap"); local != "" {
		if abs, err := filepath.Abs(local); err == nil {
			if _, err := os.Stat(abs); err == nil {
				return abs
			}
		}
	}
	return devmapBinary(t)
}
