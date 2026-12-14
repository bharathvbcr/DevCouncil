package devmap

import (
	"context"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestDecodePreviewValidAndMissingFields(t *testing.T) {
	raw := []byte(`{
		"file_path": "pkg/a.go",
		"parse_status": "Clean",
		"delta_available": true,
		"file_is_indexed": true,
		"compared_against": "disk",
		"symbols": [
			{"symbol_name": "Foo", "qualified_name": "pkg/a.go::Foo", "kind": "function", "change": "Removed", "was": "func Foo()"}
		],
		"bodies_not_compared": 0,
		"ambiguous_callers": 0,
		"broken_callers": {
			"items": [{"target_symbol": "pkg/a.go::Foo", "caller_file": "pkg/b.go", "caller_symbol": "pkg/b.go::Bar", "confidence": 0.95}],
			"shown": 1,
			"hidden": 0,
			"total": 1,
			"truncated": false
		}
	}`)
	rep, err := DecodePreview(raw)
	if err != nil {
		t.Fatalf("DecodePreview valid: %v", err)
	}
	if rep.FilePath != "pkg/a.go" || !rep.DeltaAvailable || len(rep.Symbols) != 1 || rep.BrokenCallers.Total != 1 {
		t.Fatalf("unexpected report: %+v", rep)
	}

	// Missing required fields must be rejected.
	if _, err := DecodePreview([]byte(`{"file_path":"pkg/a.go"}`)); err == nil || !strings.Contains(err.Error(), "lacks required field") {
		t.Fatalf("expected missing-field error, got %v", err)
	}

	// Traversal path must be rejected.
	if _, err := DecodePreview([]byte(`{
		"file_path": "../escape.go",
		"parse_status": "Clean",
		"delta_available": true,
		"file_is_indexed": true,
		"compared_against": "disk",
		"symbols": [],
		"broken_callers": {"items": [], "shown": 0, "hidden": 0, "total": 0, "truncated": false}
	}`)); err == nil {
		t.Fatalf("expected traversal path error")
	}
}

func TestDecodeShapeCheckAndAPIImpact(t *testing.T) {
	shapeRaw := []byte(`{
		"checks": [{
			"route": "/api/items",
			"verb": "GET",
			"route_id": "GET /api/items",
			"handler_keys": ["id"],
			"handler_keys_available": true,
			"consumer_keys": ["id", "name"],
			"missing_in_handler": ["name"],
			"unused_by_consumers": [],
			"mismatch": true,
			"verdict": "mismatch",
			"consumer_count": 1
		}],
		"mismatch_count": 1,
		"mismatches": [{
			"route": "/api/items",
			"verb": "GET",
			"route_id": "GET /api/items",
			"missing_in_handler": ["name"],
			"mismatch": true,
			"verdict": "mismatch",
			"consumer_count": 1
		}],
		"scan": {"complete": true, "scanned_files": 4, "truncated": false}
	}`)
	sc, err := DecodeShapeCheck(shapeRaw)
	if err != nil {
		t.Fatalf("DecodeShapeCheck valid: %v", err)
	}
	if sc.MismatchCount != 1 || !sc.Scan.Complete || len(sc.Mismatches) != 1 {
		t.Fatalf("unexpected shape-check: %+v", sc)
	}
	if _, err := DecodeShapeCheck([]byte(`{"checks":[]}`)); err == nil {
		t.Fatalf("expected missing-field error for shape-check")
	}

	impactRaw := []byte(`{
		"route": "/api/items",
		"route_id": "GET /api/items",
		"verb": "GET",
		"found": true,
		"matched_routes": 1,
		"handler_keys": ["id"],
		"consumers": [{"path": "web/client.ts", "line": 12, "accessed_keys": ["id", "name"]}],
		"shape_mismatches": [],
		"risk": "medium",
		"risk_reason": "1 consumer matched",
		"scan": {"complete": true}
	}`)
	imp, err := DecodeAPIImpact(impactRaw)
	if err != nil {
		t.Fatalf("DecodeAPIImpact valid: %v", err)
	}
	if !imp.Found || imp.Risk != "medium" || len(imp.Consumers) != 1 {
		t.Fatalf("unexpected api-impact: %+v", imp)
	}
	if _, err := DecodeAPIImpact([]byte(`{"route":"/api/items"}`)); err == nil {
		t.Fatalf("expected missing-field error for api-impact")
	}
}

func TestClientPreviewShapeCheckAndAPIImpactSubprocess(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "devmap")
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then
  shift
fi
case "$1" in
  preview)
    cat >/dev/null
    echo '{"file_path":"pkg/a.go","parse_status":"Clean","delta_available":true,"file_is_indexed":true,"compared_against":"disk","symbols":[{"symbol_name":"Run","qualified_name":"pkg/a.go::Run","kind":"function","change":"SignatureChanged"}],"broken_callers":{"items":[{"target_symbol":"pkg/a.go::Run","caller_file":"pkg/b.go","caller_symbol":"pkg/b.go::Main","confidence":0.9}],"shown":1,"hidden":0,"total":1,"truncated":false}}'
    ;;
  shape-check)
    echo '{"checks":[],"mismatch_count":0,"mismatches":[],"scan":{"complete":true}}'
    ;;
  api-impact)
    echo '{"route":"/api/v1/users","found":true,"consumers":[],"shape_mismatches":[],"risk":"none_observed","risk_reason":"no consumers","scan":{"complete":true}}'
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 1
    ;;
esac
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	c := New(bin, dir)
	c.Timeout = 5 * time.Second

	if _, err := c.Preview(context.Background(), "-bad", nil); err == nil {
		t.Fatalf("expected Preview to reject flag-like path")
	}
	if _, err := c.ShapeCheck(context.Background(), "-bad"); err == nil {
		t.Fatalf("expected ShapeCheck to reject flag-like filter")
	}
	if _, err := c.APIImpact(context.Background(), "-bad"); err == nil {
		t.Fatalf("expected APIImpact to reject flag-like route")
	}

	prev, err := c.Preview(context.Background(), "pkg/a.go", []byte("package pkg\n"))
	if err != nil {
		t.Fatalf("Preview: %v", err)
	}
	if prev.FilePath != "pkg/a.go" || prev.BrokenCallers.Total != 1 {
		t.Fatalf("unexpected Preview: %+v", prev)
	}

	sc, err := c.ShapeCheck(context.Background(), "")
	if err != nil {
		t.Fatalf("ShapeCheck: %v", err)
	}
	if !sc.Scan.Complete || sc.MismatchCount != 0 {
		t.Fatalf("unexpected ShapeCheck: %+v", sc)
	}

	imp, err := c.APIImpact(context.Background(), "/api/v1/users")
	if err != nil {
		t.Fatalf("APIImpact: %v", err)
	}
	if !imp.Found || imp.Route != "/api/v1/users" {
		t.Fatalf("unexpected APIImpact: %+v", imp)
	}
}
