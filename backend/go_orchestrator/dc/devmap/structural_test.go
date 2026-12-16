package devmap

import (
	"context"
	"errors"
	"path/filepath"
	"strings"
	"testing"
)

func TestDeadDecodesClustersAndExcludedPopulation(t *testing.T) {
	c := fake(t, map[string]string{
		"status": healthyStatus,
		"dead": `{
			"items": [
				{"file_path": "pkg/a.go", "symbol_name": "orphanFn", "confidence": 0.9, "is_exempt": false, "exemption_reason": null}
			],
			"hidden": 0,
			"note": "",
			"dead_clusters": [
				{"cluster_id": 7, "members": ["pkg/a.go::loopA", "pkg/a.go::loopB"], "size": 2, "confidence": 0.75, "reason": "unreferenced strongly connected component"}
			],
			"dead_clusters_truncated": 1,
			"dead_clusters_incomplete": "graph exceeded node cap",
			"excluded": {
				"not_examined": 12,
				"exempt": 4,
				"languages": [
					{"language": "go", "not_examined": 12, "exempt": 4, "by_reason": {"exported": 12, "test_file": 4}}
				]
			}
		}`,
	})

	res, err := c.Dead(context.Background())
	if err != nil {
		t.Fatalf("Dead failed: %v", err)
	}
	if len(res.Items) != 1 || res.Items[0].Name != "orphanFn" {
		t.Fatalf("unexpected items: %+v", res.Items)
	}
	if len(res.DeadClusters) != 1 || res.DeadClusters[0].ClusterID != 7 || res.DeadClusters[0].Size != 2 {
		t.Fatalf("dead_clusters not decoded: %+v", res.DeadClusters)
	}
	if res.DeadClustersTruncated != 1 {
		t.Fatalf("dead_clusters_truncated = %d, want 1", res.DeadClustersTruncated)
	}
	if res.DeadClustersIncomplete != "graph exceeded node cap" {
		t.Fatalf("dead_clusters_incomplete = %q", res.DeadClustersIncomplete)
	}
	if res.Excluded == nil || res.Excluded.NotExamined != 12 || res.Excluded.Exempt != 4 {
		t.Fatalf("excluded not decoded: %+v", res.Excluded)
	}
	if len(res.Excluded.Languages) != 1 || res.Excluded.Languages[0].ByReason["exported"] != 12 {
		t.Fatalf("excluded languages not decoded: %+v", res.Excluded.Languages)
	}
	if res.Index == nil || res.Index.GenerationID != 3 {
		t.Fatalf("Index status not attached: %+v", res.Index)
	}
	if res.Clean() {
		t.Fatalf("expected truncated/incomplete cluster scan to mark result degraded")
	}
	joined := strings.Join(res.Degraded, " | ")
	if !strings.Contains(joined, "dead cluster scan incomplete") || !strings.Contains(joined, "omitted by the cluster cap") {
		t.Fatalf("degraded reasons missing cluster warnings: %v", res.Degraded)
	}
}

func TestDeadPreservesNilVsEmptyDeadClusters(t *testing.T) {
	measuredEmpty := fake(t, map[string]string{
		"status": healthyStatus,
		"dead":   `{"items":[],"hidden":0,"dead_clusters":[]}`,
	})
	resEmpty, err := measuredEmpty.Dead(context.Background())
	if err != nil {
		t.Fatalf("Dead failed: %v", err)
	}
	if resEmpty.DeadClusters == nil || len(resEmpty.DeadClusters) != 0 {
		t.Fatalf("expected non-nil empty DeadClusters for measured empty, got %#v", resEmpty.DeadClusters)
	}

	unmeasured := fake(t, map[string]string{
		"status": healthyStatus,
		"dead":   `{"items":[],"hidden":0}`,
	})
	resNil, err := unmeasured.Dead(context.Background())
	if err != nil {
		t.Fatalf("Dead failed: %v", err)
	}
	if resNil.DeadClusters != nil {
		t.Fatalf("expected nil DeadClusters when omitted, got %#v", resNil.DeadClusters)
	}
}

func TestClonesDecodesGroupsAndDetectsGenerationDrift(t *testing.T) {
	c := fake(t, map[string]string{
		"status": healthyStatus,
		"clones": `{
			"groups": {
				"items": [
					{
						"kind": "Exact",
						"signature": 12345,
						"min_nodes": 48,
						"members": [
							{"file_path": "pkg/a.go", "symbol_name": "dupA", "qualified_name": "pkg/a.go::dupA", "span_start": 10, "span_end": 30},
							{"file_path": "pkg/b.go", "symbol_name": "dupB", "qualified_name": "pkg/b.go::dupB", "span_start": 20, "span_end": 40}
						],
						"members_omitted": 0
					}
				],
				"hidden": 0,
				"shown": 1,
				"total": 1,
				"truncated": false
			},
			"signed_symbols": 100,
			"unsigned_symbols": 10
		}`,
	})

	res, err := c.Clones(context.Background(), ClonesOptions{})
	if err != nil {
		t.Fatalf("Clones failed: %v", err)
	}
	if len(res.Groups) != 1 || res.Groups[0].Kind != "Exact" || len(res.Groups[0].Members) != 2 {
		t.Fatalf("unexpected clone groups: %+v", res.Groups)
	}
	if res.SignedSymbols != 100 || res.UnsignedSymbols != 10 || !res.Clean() {
		t.Fatalf("unexpected clone metadata: %+v", res)
	}

	// Drift test: status generation increments between before and after.
	dir := t.TempDir()
	counter := filepath.Join(dir, "count")
	script := `#!/bin/sh
for a in "$@"; do
  case "$a" in
    status)
      if [ -f "` + counter + `" ]; then
        echo '{"db_path":"x","generation_id":4,"node_count":100,"edge_count":50,"is_fresh":true}'
      else
        touch "` + counter + `"
        echo '{"db_path":"x","generation_id":3,"node_count":100,"edge_count":50,"is_fresh":true}'
      fi
      exit 0;;
    clones)
      echo '{"groups":{"items":[],"hidden":0,"shown":0,"total":0,"truncated":false},"signed_symbols":10,"unsigned_symbols":0}'
      exit 0;;
  esac
done
`
	bin := filepath.Join(dir, "devmap")
	writeFakeBinary(t, bin, script)
	drifting := New(bin, dir)
	if _, err := drifting.Clones(context.Background(), ClonesOptions{}); !errors.Is(err, ErrGenerationDrift) {
		t.Fatalf("expected ErrGenerationDrift on generation change, got %v", err)
	}
}

func TestStructuralManifestDecodesUnwiredAndGraphIntel(t *testing.T) {
	dir := t.TempDir()
	script := `#!/bin/sh
graph_out=""
map_out=""
cmd=""
prev=""
for a in "$@"; do
  case "$prev" in
    --output) map_out="$a"; prev=""; continue;;
    --graph-output) graph_out="$a"; prev=""; continue;;
  esac
  case "$a" in
    --output|--graph-output) prev="$a";;
    status|manifest) cmd="$a";;
  esac
done
if [ "$cmd" = "status" ]; then
  echo '{"db_path":"x","generation_id":5,"node_count":200,"edge_count":400,"is_fresh":true}'
  exit 0
fi
if [ "$cmd" = "manifest" ]; then
  echo '{}' > "$map_out"
  cat > "$graph_out" <<'JSON'
{
  "unwired_candidates": ["pkg/unused.go"],
  "unreachable_files": ["pkg/stranded.go"],
  "dead_clusters": [{"cluster_id": 1, "members": ["pkg/stranded.go::a"], "size": 1, "confidence": 0.8, "reason": "cycle"}],
  "dead_clusters_truncated": 0,
  "meta": {
    "god_nodes": [{"id": "pkg/big.go::Hub", "path": "pkg/big.go", "name": "Hub", "degree": 42, "fan_in": 30, "fan_out": 12}],
    "circular_imports": [{"nodes": ["pkg/a.go", "pkg/b.go"], "length": 2}],
    "hotspots": [{"path": "pkg/hot.go", "churn": 15, "fan_in": 10, "score": 150.0}],
    "devmap_rust": {"generation_id": 5, "analysis_status": "ok"}
  }
}
JSON
  echo '{"generation_id": 5}'
  exit 0
fi
`
	bin := filepath.Join(dir, "devmap")
	writeFakeBinary(t, bin, script)
	c := New(bin, dir)

	res, err := c.StructuralManifest(context.Background())
	if err != nil {
		t.Fatalf("StructuralManifest failed: %v", err)
	}
	if res.GenerationID != 5 {
		t.Fatalf("GenerationID = %d, want 5", res.GenerationID)
	}
	if len(res.UnwiredCandidates) != 1 || res.UnwiredCandidates[0] != "pkg/unused.go" {
		t.Fatalf("unwired_candidates = %+v", res.UnwiredCandidates)
	}
	if len(res.UnreachableFiles) != 1 || res.UnreachableFiles[0] != "pkg/stranded.go" {
		t.Fatalf("unreachable_files = %+v", res.UnreachableFiles)
	}
	if len(res.GraphIntel.GodNodes) != 1 || res.GraphIntel.GodNodes[0].Name != "Hub" {
		t.Fatalf("god_nodes = %+v", res.GraphIntel.GodNodes)
	}
	if len(res.GraphIntel.CircularImports) != 1 || res.GraphIntel.CircularImports[0].Length != 2 {
		t.Fatalf("circular_imports = %+v", res.GraphIntel.CircularImports)
	}
	if len(res.GraphIntel.Hotspots) != 1 || res.GraphIntel.Hotspots[0].Path != "pkg/hot.go" {
		t.Fatalf("hotspots = %+v", res.GraphIntel.Hotspots)
	}
	if len(res.Degraded) != 0 {
		t.Fatalf("unexpected degraded reasons: %v", res.Degraded)
	}
}

// manifestFakeWithGraph is a fake devmap whose manifest writes graphJSON as
// code_graph.json at generation 5.
func manifestFakeWithGraph(t *testing.T, graphJSON string) *Client {
	t.Helper()
	dir := t.TempDir()
	script := `#!/bin/sh
graph_out=""
map_out=""
cmd=""
prev=""
for a in "$@"; do
  case "$prev" in
    --output) map_out="$a"; prev=""; continue;;
    --graph-output) graph_out="$a"; prev=""; continue;;
  esac
  case "$a" in
    --output|--graph-output) prev="$a";;
    status|manifest) cmd="$a";;
  esac
done
if [ "$cmd" = "status" ]; then
  echo '{"db_path":"x","generation_id":5,"node_count":200,"edge_count":400,"is_fresh":true}'
  exit 0
fi
if [ "$cmd" = "manifest" ]; then
  echo '{}' > "$map_out"
  cat > "$graph_out" <<'JSON'
` + graphJSON + `
JSON
  echo '{"generation_id": 5}'
  exit 0
fi
`
	bin := filepath.Join(dir, "devmap")
	writeFakeBinary(t, bin, script)
	return New(bin, dir)
}

// A size-capped export is a stub whose lists are empty because they were not
// exported, not because nothing is unwired: it must not read as a clean result.
func TestStructuralManifestRefusesSizeCappedGraphStub(t *testing.T) {
	c := manifestFakeWithGraph(t, `{
  "dead_clusters": [], "dead_clusters_incomplete": null, "dead_clusters_truncated": 0,
  "edges": [], "nodes": [], "unreachable_files": [], "unwired_candidates": [],
  "meta": {
    "graph_export_incomplete_reason": "oversized: verbose code_graph.json would be 200 bytes, over the 100-byte export ceiling",
    "graph_export_stub": true,
    "graph_export_bytes": 200,
    "graph_export_limit_bytes": 100,
    "generation_id": 5
  }
}`)
	res, err := c.StructuralManifest(context.Background())
	if err == nil {
		t.Fatalf("StructuralManifest accepted a size-capped stub as complete: %+v", res)
	}
	if !strings.Contains(err.Error(), "oversized") {
		t.Fatalf("error does not carry the export's reason: %v", err)
	}
}

// A full export with nothing unwired stays a clean, empty answer.
func TestStructuralManifestAcceptsEmptyFullExport(t *testing.T) {
	c := manifestFakeWithGraph(t, `{
  "dead_clusters": [], "unreachable_files": [], "unwired_candidates": [],
  "meta": {"devmap_rust": {"generation_id": 5, "analysis_status": "ok"}}
}`)
	res, err := c.StructuralManifest(context.Background())
	if err != nil {
		t.Fatalf("StructuralManifest: %v", err)
	}
	if len(res.UnwiredCandidates) != 0 || len(res.UnreachableFiles) != 0 || len(res.Degraded) != 0 {
		t.Fatalf("unexpected result for an empty full export: %+v", res)
	}
}
