package devmap

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestDecodePRGateBundle_ValidFullAndIsolatedStageErrors(t *testing.T) {
	raw := []byte(`{
		"schema": "dc.prgate_bundle/v1",
		"generation_id": 7,
		"indexed_head": "abc123",
		"blast": {
			"change": "base..head",
			"complete": true,
			"changed_files": [{"path": "pkg/lib.py", "status": {"kind": "modified"}}],
			"seeds": [{"file_path": "pkg/lib.py", "qualified_name": "pkg.lib.compute", "start_line": 1, "end_line": 3}],
			"impacted": [],
			"tests": [],
			"unattributed": [],
			"unavailable": []
		},
		"blast_error": null,
		"diff_check": {
			"change": "base..head",
			"base_sha": "base",
			"head_sha": "head",
			"complete": true,
			"findings": [],
			"degraded": []
		},
		"diff_check_error": null,
		"breaking_check": {
			"schema": "dc.breaking_check/v1",
			"base_sha": "base",
			"head_sha": "head",
			"verdict": "pass",
			"findings": [],
			"degraded": [],
			"cache_stats": {"extractor_mode": "ast"}
		},
		"breaking_check_error": null,
		"diagnostics": {
			"schema_version": 1,
			"generation_id": 7,
			"resolution": {},
			"dead": {"total": 0, "items": []},
			"unwired": {"total": 0, "items": []},
			"clones": {"groups": {"total": 0, "items": []}},
			"graph_intel": {"cycles": 0}
		},
		"diagnostics_error": null,
		"previews": [
			{
				"path": "pkg/lib.py",
				"report": {
					"file_path": "pkg/lib.py",
					"parse_status": "ok",
					"delta_available": true,
					"file_is_indexed": true,
					"compared_against": "store",
					"symbols": [],
					"broken_callers": {"items": [], "shown": 0, "hidden": 0, "total": 0, "truncated": false}
				},
				"error": null,
				"skipped": false
			},
			{
				"path": "pkg/big.py",
				"report": null,
				"error": "git output exceeded 1048576 byte limit",
				"skipped": false
			}
		],
		"previews_error": null,
		"shape_check": null,
		"shape_check_error": "route scan unavailable",
		"access_provenance": {
			"probed": true,
			"available": true,
			"seeds_checked": 1,
			"seeds_omitted": 0,
			"mutating_seeds": 0,
			"readonly_seeds": 1,
			"unrecorded_sites": 0,
			"truncated_walks": 0
		},
		"access_provenance_error": null
	}`)

	b, err := DecodePRGateBundle(raw)
	if err != nil {
		t.Fatalf("DecodePRGateBundle failed: %v", err)
	}
	if b.Schema != PRGateBundleSchemaVersion {
		t.Fatalf("schema = %q, want %q", b.Schema, PRGateBundleSchemaVersion)
	}
	if b.GenerationID == nil || *b.GenerationID != 7 {
		t.Fatalf("generation_id = %v, want 7", b.GenerationID)
	}
	if b.Blast == nil || b.BlastErr != nil {
		t.Fatalf("unexpected blast=%v err=%v", b.Blast, b.BlastErr)
	}
	if b.DiffCheck == nil || b.DiffCheckErr != nil {
		t.Fatalf("unexpected diff_check=%v err=%v", b.DiffCheck, b.DiffCheckErr)
	}
	if b.BreakingCheck == nil || b.BreakingCheckErr != nil {
		t.Fatalf("unexpected breaking_check=%v err=%v", b.BreakingCheck, b.BreakingCheckErr)
	}
	if b.Diagnostics == nil || b.DiagnosticsErr != nil {
		t.Fatalf("unexpected diagnostics=%v err=%v", b.Diagnostics, b.DiagnosticsErr)
	}
	if len(b.Previews) != 2 {
		t.Fatalf("previews len = %d, want 2", len(b.Previews))
	}
	if b.Previews[0].Report == nil || b.Previews[0].Err != nil {
		t.Fatalf("previews[0] = %+v", b.Previews[0])
	}
	if b.Previews[1].Report != nil || b.Previews[1].Err == nil {
		t.Fatalf("previews[1] expected isolated error, got %+v", b.Previews[1])
	}
	if b.ShapeCheck != nil || b.ShapeCheckErr == nil || !strings.Contains(b.ShapeCheckErr.Error(), "route scan unavailable") {
		t.Fatalf("expected isolated shape_check error, got report=%v err=%v", b.ShapeCheck, b.ShapeCheckErr)
	}
	if b.AccessProvenance == nil || b.AccessProvenance.ReadOnlySeeds != 1 {
		t.Fatalf("unexpected access_provenance = %+v", b.AccessProvenance)
	}
}

func TestDecodePRGateBundle_RejectsBadSchemaAndMalformedStages(t *testing.T) {
	cases := []struct {
		name string
		raw  string
		want string
	}{
		{
			name: "wrong schema",
			raw:  `{"schema":"dc.prgate_bundle/v99"}`,
			want: "unexpected prgate-bundle schema",
		},
		{
			name: "missing blast required fields",
			raw:  `{"schema":"dc.prgate_bundle/v1","blast":{"change":"a..b"}}`,
			want: "prgate-bundle blast:",
		},
		{
			name: "bad diagnostics schema_version",
			raw:  `{"schema":"dc.prgate_bundle/v1","diagnostics":{"schema_version":2}}`,
			want: "unsupported schema_version 2",
		},
		{
			name: "traversal preview path",
			raw:  `{"schema":"dc.prgate_bundle/v1","previews":[{"path":"../etc/passwd","error":"x"}]}`,
			want: "prgate-bundle previews[0] path:",
		},
		{
			name: "incomplete access provenance",
			raw:  `{"schema":"dc.prgate_bundle/v1","access_provenance":{"probed":true}}`,
			want: "missing required field(s)",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := DecodePRGateBundle([]byte(tc.raw))
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("err = %v, want substring %q", err, tc.want)
			}
		})
	}
}

func TestClientPRGateBundle_UnsupportedFallbackDetection(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}
	dir := t.TempDir()
	fakeBin := filepath.Join(dir, "devmap")
	script := "#!/bin/sh\necho \"error: unrecognized subcommand 'prgate-bundle'\" >&2\nexit 2\n"
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}

	c := New(fakeBin, dir)
	c.Timeout = 5 * time.Second
	_, err := c.PRGateBundle(context.Background(), PRGateBundleOptions{
		Since: "HEAD~1",
	})
	if !errors.Is(err, ErrPRGateBundleUnsupported) {
		t.Fatalf("err = %v, want ErrPRGateBundleUnsupported", err)
	}
}
