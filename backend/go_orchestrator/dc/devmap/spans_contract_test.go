package devmap

import (
	"encoding/json"
	"testing"
)

func TestDevMapSpansAndScopedGapsJSONContract(t *testing.T) {
	rawDiag := `{
		"schema_version": 1,
		"generation_id": 4,
		"resolution": "Available",
		"scoped_paths": ["src/a.rs"],
		"dead": {
			"items": [
				{
					"file_path": "src/a.rs",
					"symbol_name": "unused_fn",
					"confidence": 0.9,
					"is_exempt": false,
					"exemption_reason": null,
					"span_start": 12,
					"span_end": 18
				}
			],
			"shown": 1,
			"hidden": 0,
			"total": 1,
			"truncated": false,
			"tokens_used": 20,
			"resolution": "Available",
			"walk_incomplete": "10 unresolved calls",
			"repo_coverage_gap": "10 unresolved calls",
			"dead_clusters": [
				{
					"cluster_id": 1,
					"members": ["src/a.rs::cyc_a"],
					"member_spans": [
						{
							"id": "src/a.rs::cyc_a",
							"file_path": "src/a.rs",
							"symbol_name": "cyc_a",
							"span_start": 25,
							"span_end": 29
						}
					],
					"size": 2,
					"confidence": 0.5,
					"reason": "unreferenced"
				}
			]
		},
		"clones": {
			"groups": {
				"items": [
					{
						"kind": "Exact",
						"signature": 42,
						"min_nodes": 10,
						"members": [
							{
								"file_path": "src/a.rs",
								"symbol_name": "dup_fn",
								"qualified_name": "src/a.rs::dup_fn",
								"span_start": 300,
								"span_end": 420,
								"start_line": 40,
								"end_line": 48
							}
						]
					}
				],
				"shown": 1,
				"hidden": 0,
				"total": 1,
				"truncated": false,
				"tokens_used": 15,
				"resolution": "Available"
			},
			"signed_symbols": 5,
			"unsigned_symbols": 0
		},
		"graph_intel": {
			"god_nodes": [
				{
					"id": "src/a.rs::Hub",
					"path": "src/a.rs",
					"name": "Hub",
					"degree": 25,
					"fan_in": 10,
					"fan_out": 15,
					"span_start": 60,
					"span_end": 95
				}
			],
			"god_nodes_total": 1,
			"god_nodes_truncated": false,
			"hotspots_computed": false,
			"hotspots_status": "not_run",
			"display_truncated": true
		}
	}`

	var diag Diagnostics
	if err := json.Unmarshal([]byte(rawDiag), &diag); err != nil {
		t.Fatalf("unmarshal Diagnostics: %v", err)
	}
	if diag.Dead.RepoCoverageGap != "10 unresolved calls" || diag.Dead.ScopeCoverageGap != "" {
		t.Fatalf("unexpected coverage gaps: repo=%q scope=%q", diag.Dead.RepoCoverageGap, diag.Dead.ScopeCoverageGap)
	}
	if diag.Dead.Items[0].SpanStart != 12 || diag.Dead.Items[0].SpanEnd != 18 {
		t.Fatalf("unexpected dead symbol span: %+v", diag.Dead.Items[0])
	}
	if len(diag.Dead.DeadClusters[0].MemberSpans) != 1 || diag.Dead.DeadClusters[0].MemberSpans[0].SpanStart != 25 {
		t.Fatalf("unexpected dead cluster member_spans: %+v", diag.Dead.DeadClusters[0])
	}
	if diag.Clones.Groups.Items[0].Members[0].StartLine != 40 || diag.Clones.Groups.Items[0].Members[0].EndLine != 48 {
		t.Fatalf("unexpected clone member lines: %+v", diag.Clones.Groups.Items[0].Members[0])
	}
	if diag.GraphIntel.GodNodes[0].SpanStart != 60 || diag.GraphIntel.HotspotsStatus != "not_run" || !diag.GraphIntel.DisplayTruncated {
		t.Fatalf("unexpected graph_intel fields: %+v", diag.GraphIntel)
	}

	rawPreview := `{"symbol_name":"Foo","qualified_name":"src/a.rs::Foo","kind":"Function","change":"Removed","span_start":15,"span_end":21}`
	var ps PreviewSymbol
	if err := json.Unmarshal([]byte(rawPreview), &ps); err != nil {
		t.Fatalf("unmarshal PreviewSymbol: %v", err)
	}
	if ps.SpanStart != 15 || ps.SpanEnd != 21 {
		t.Fatalf("unexpected PreviewSymbol span: %+v", ps)
	}

	rawShape := `{"route":"/api/v1/x","verb":"GET","route_id":"GET /api/v1/x","file":"src/routes.rs","span_start":77,"span_end":85,"mismatch":true}`
	var sc ShapeCheckItem
	if err := json.Unmarshal([]byte(rawShape), &sc); err != nil {
		t.Fatalf("unmarshal ShapeCheckItem: %v", err)
	}
	if sc.File != "src/routes.rs" || sc.SpanStart != 77 || sc.SpanEnd != 85 {
		t.Fatalf("unexpected ShapeCheckItem span: %+v", sc)
	}
}
