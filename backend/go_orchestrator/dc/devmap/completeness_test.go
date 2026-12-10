package devmap

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func TestCompletenessEnvelopeMatchesSchemaContract(t *testing.T) {
	_, thisFile, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("runtime.Caller failed")
	}
	schemaPath := filepath.Join(filepath.Dir(thisFile), "..", "..", "..", "contracts", "completeness.schema.json")
	raw, err := os.ReadFile(schemaPath)
	if err != nil {
		t.Fatalf("read completeness.schema.json: %v", err)
	}

	var schema struct {
		Required   []string                   `json:"required"`
		Properties map[string]json.RawMessage `json:"properties"`
	}
	if err := json.Unmarshal(raw, &schema); err != nil {
		t.Fatalf("parse completeness.schema.json: %v", err)
	}

	fresh := true
	gen := 7
	hidden := 3
	truncated := true
	env := CleanCompleteness()
	env.Staleness.Fresh = &fresh
	env.Staleness.GenerationID = &gen
	env.CapTruncation.Truncated = true
	env.CapTruncation.Hidden = &hidden
	env.PushCoverageGap("analysis_status_gap")
	env.PushCallBlindFile(CallBlindFile{Path: "scripts/deploy.sh", Language: "shell"})
	env.PushUnmatchedTarget("missing.fn")
	env.UnresolvedNamesakes = UnresolvedNamesakesSummary{
		Present:   true,
		Count:     2,
		Truncated: &truncated,
	}

	encoded, err := json.Marshal(env)
	if err != nil {
		t.Fatalf("marshal CompletenessEnvelope: %v", err)
	}

	var decoded map[string]json.RawMessage
	if err := json.Unmarshal(encoded, &decoded); err != nil {
		t.Fatalf("unmarshal encoded envelope: %v", err)
	}

	for _, req := range schema.Required {
		if _, exists := decoded[req]; !exists {
			t.Errorf("encoded CompletenessEnvelope missing required schema property %q", req)
		}
	}
	for k := range decoded {
		if _, allowed := schema.Properties[k]; !allowed {
			t.Errorf("encoded CompletenessEnvelope has property %q not declared in completeness.schema.json", k)
		}
	}

	var roundTrip CompletenessEnvelope
	if err := json.Unmarshal(encoded, &roundTrip); err != nil {
		t.Fatalf("round-trip unmarshal: %v", err)
	}
	if !roundTrip.HasGraphGaps() || !roundTrip.CapTruncation.Truncated || !roundTrip.UnresolvedNamesakes.Present {
		t.Fatalf("round-trip lost completeness signals: %+v", roundTrip)
	}
}

func TestNeighborsAndStatusCoverageGapsPropagation(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script stub")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "fake-devmap")
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  neighbors)
    cat <<'EOF'
{
  "neighbors": [
    {
      "target": "pkg/a.go",
      "callers": {
        "items": [{"source_file": "pkg/b.go", "source_symbol": "B", "target_file": "pkg/a.go", "target_symbol": "A", "edge_kind": "calls", "confidence": 0.9}],
        "hidden": 0,
        "note": "caller note",
        "walk_incomplete": "call-blind caller file",
        "completeness": {
          "staleness": {"fresh": true},
          "cap_truncation": {"truncated": false},
          "graph_coverage_gaps": ["call-blind caller file"],
          "call_blind_files": [{"path": "scripts/run.sh", "language": "shell"}],
          "unmatched_targets": [],
          "unresolved_namesakes": {"present": false, "count": 0},
          "resolution": {"status": "available"}
        }
      },
      "callees": {
        "items": [],
        "hidden": 2,
        "note": "callee note",
        "completeness": {
          "staleness": {"fresh": true},
          "cap_truncation": {"truncated": true, "hidden": 2},
          "graph_coverage_gaps": [],
          "call_blind_files": [],
          "unmatched_targets": [],
          "unresolved_namesakes": {"present": false, "count": 0},
          "resolution": {"status": "available"}
        }
      }
    }
  ]
}
EOF
    ;;
  status)
    cat <<'EOF'
{
  "db_path": "/tmp/fake.sqlite",
  "generation_id": 5,
  "node_count": 10,
  "edge_count": 4,
  "pending_count": 0,
  "quarantined_count": 0,
  "is_fresh": true,
  "degraded_reason": null,
  "schema_version": 32,
  "expected_schema_version": 32,
  "host_contract_version": 2,
  "binary_version": "0.2.5",
  "schema_relation": "current",
  "reader_ready": true,
  "query_ready": true,
  "coverage_gaps": {
    "parse_failed": {"total": 2, "shown": 0, "truncated": false, "paths": []}
  }
}
EOF
    ;;
  *)
    echo "unexpected command: $*" >&2
    exit 2
    ;;
esac
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}

	client := New(bin, dir)
	res, err := client.Neighbors(context.Background(), 1, "pkg/a.go")
	if err != nil {
		t.Fatalf("Neighbors failed: %v", err)
	}
	if !strings.Contains(res.Note, "caller note") || !strings.Contains(res.Note, "callee note") {
		t.Errorf("expected both caller and callee notes propagated, got %q", res.Note)
	}
	if len(res.Completeness.CallBlindFiles) != 1 || res.Completeness.CallBlindFiles[0].Path != "scripts/run.sh" {
		t.Errorf("expected call-blind file propagated from callers, got %+v", res.Completeness.CallBlindFiles)
	}
	if !res.Completeness.CapTruncation.Truncated {
		t.Errorf("expected cap truncation propagated from callees, got %+v", res.Completeness.CapTruncation)
	}
	foundStatusGap := false
	for _, gap := range res.Completeness.GraphCoverageGaps {
		if strings.Contains(gap, "parse_failed: 2 file(s)") {
			foundStatusGap = true
		}
	}
	if !foundStatusGap {
		t.Errorf("expected Status.CoverageGaps merged into Completeness.GraphCoverageGaps, got %+v", res.Completeness.GraphCoverageGaps)
	}
	foundDegradedGap := false
	for _, d := range res.Degraded {
		if strings.Contains(d, "parse_failed: 2 file(s)") {
			foundDegradedGap = true
		}
	}
	if !foundDegradedGap {
		t.Errorf("expected Status.CoverageGaps surfaced in Result.Degraded, got %+v", res.Degraded)
	}
}
