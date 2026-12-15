package devmap

import (
	"context"
	"strings"
	"testing"
)

func TestDecodeDiffCheckValidAndFailClosed(t *testing.T) {
	raw := []byte(`{
		"change": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa..bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		"head_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"complete": true,
		"cancelled": false,
		"files_total": 3,
		"files_checked": 2,
		"files_skipped_non_source": 1,
		"findings": [
			{
				"kind": "breaking_symbol_removed",
				"path": "src/lib.py",
				"line": 12,
				"symbol": "drop_me",
				"qualified_name": "src/lib.py::drop_me",
				"broken_callers": [
					{"target_symbol": "src/lib.py::drop_me", "caller_file": "src/caller.py", "caller_symbol": "src/caller.py::run", "confidence": 0.9}
				]
			}
		],
		"degraded": []
	}`)

	dc, err := DecodeDiffCheck(raw)
	if err != nil {
		t.Fatalf("DecodeDiffCheck failed: %v", err)
	}
	if !dc.Complete || dc.FilesChecked != 2 || len(dc.Findings) != 1 {
		t.Fatalf("unexpected decoded payload: %+v", dc)
	}
	if dc.Findings[0].Kind != "breaking_symbol_removed" || dc.Findings[0].Path != "src/lib.py" {
		t.Fatalf("unexpected finding: %+v", dc.Findings[0])
	}

	// Missing required fields must fail closed.
	if _, err := DecodeDiffCheck([]byte(`{"change":"a..b"}`)); err == nil || !strings.Contains(err.Error(), "lacks required field") {
		t.Fatalf("expected missing required fields error, got %v", err)
	}

	// Escaping path must fail closed.
	badPath := []byte(`{
		"change": "a..b",
		"base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		"head_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"complete": true,
		"findings": [{"kind": "breaking_symbol_removed", "path": "../escape.py"}],
		"degraded": []
	}`)
	if _, err := DecodeDiffCheck(badPath); err == nil {
		t.Fatal("expected escaping path to be rejected")
	}
}

func TestClientDiffCheckRejectsFlagInjection(t *testing.T) {
	c := New("/nonexistent/devmap", "/tmp")
	if _, err := c.DiffCheck(context.Background(), "--help"); err == nil {
		t.Fatal("expected leading '-' revision to be rejected")
	}
}
