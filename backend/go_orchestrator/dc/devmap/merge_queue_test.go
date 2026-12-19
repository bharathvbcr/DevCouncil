package devmap

import (
	"encoding/json"
	"testing"
)

func TestDecodeMergeQueuePlan(t *testing.T) {
	raw := []byte(`{
		"index_state": "ready",
		"source_freshness": {"fresh": true, "generation_id": 7, "verified_age_ms": 12},
		"repository": {"root": "/tmp/repo", "store": "/tmp/repo/.devmap/devmap.sqlite", "resolved_from": "flag"},
		"status": "conflicts",
		"verified": true,
		"csr_graph_available": true,
		"has_conflicts": true,
		"targets_requested": 3,
		"targets_analyzed": 3,
		"truncated": false,
		"targets": [
			{"target": "pr-1", "risk_score": 3, "risk_tier": "low", "blast_radius": 0, "conflict_degree": 0, "touched_symbols": 1, "hot_file_overlap": 0, "batch_index": 0, "rank": 1}
		],
		"recommended_order": ["pr-1", "pr-2", "pr-3"],
		"conflict_matrix": [
			{"target_a": "pr-2", "target_b": "pr-3", "relation": "same_csr_node", "direct_symbol_overlap": 1, "path_add_add_collisions": 0, "caller_callee_links": 0, "git_merge_tree_conflict": false}
		],
		"compatible_batches": [
			{"batch_index": 0, "targets": ["pr-1", "pr-2"], "max_risk_score": 28, "total_risk_score": 31},
			{"batch_index": 1, "targets": ["pr-3"], "max_risk_score": 28, "total_risk_score": 28}
		],
		"future_additive_field": {"ok": true}
	}`)
	rep, err := DecodeMergeQueuePlan(raw)
	if err != nil {
		t.Fatalf("DecodeMergeQueuePlan failed: %v", err)
	}
	if rep.Status != "conflicts" || !rep.Verified || len(rep.CompatibleBatches) != 2 {
		t.Fatalf("unexpected decoded report: %+v", rep)
	}
	if rep.IndexState != "ready" {
		t.Fatalf("IndexState = %q, want ready", rep.IndexState)
	}
	if rep.SourceFreshness == nil || rep.SourceFreshness.Fresh == nil || !*rep.SourceFreshness.Fresh {
		t.Fatalf("SourceFreshness = %+v, want fresh=true", rep.SourceFreshness)
	}
	if rep.SourceFreshness.GenerationID == nil || *rep.SourceFreshness.GenerationID != 7 {
		t.Fatalf("SourceFreshness.GenerationID = %v, want 7", rep.SourceFreshness.GenerationID)
	}
	if rep.Repository == nil || rep.Repository.Root != "/tmp/repo" || rep.Repository.Store == nil || *rep.Repository.Store != "/tmp/repo/.devmap/devmap.sqlite" {
		t.Fatalf("Repository = %+v, want populated root and store", rep.Repository)
	}
	if rep.RecoveryAction != nil {
		t.Fatalf("RecoveryAction = %+v, want nil on ready report", rep.RecoveryAction)
	}
}

func TestDecodeMergeQueuePlanWithRecoveryAction(t *testing.T) {
	raw := []byte(`{
		"index_state": "stale",
		"recovery_action": {"command": "devmap build --manifest", "summary": "Rebuild stale index."},
		"source_freshness": {"fresh": null, "reason": "stale base"},
		"repository": {"root": "/tmp/repo", "store": "/tmp/repo/.devmap/devmap.sqlite"},
		"status": "degraded",
		"verified": false,
		"csr_graph_available": false,
		"has_conflicts": null,
		"targets_requested": 1,
		"targets_analyzed": 0,
		"truncated": false
	}`)
	rep, err := DecodeMergeQueuePlan(raw)
	if err != nil {
		t.Fatalf("DecodeMergeQueuePlan failed: %v", err)
	}
	if rep.IndexState != "stale" {
		t.Fatalf("IndexState = %q, want stale", rep.IndexState)
	}
	if rep.RecoveryAction == nil || rep.RecoveryAction.Command != "devmap build --manifest" {
		t.Fatalf("RecoveryAction = %+v, want populated recovery command", rep.RecoveryAction)
	}
	if rep.SourceFreshness == nil || rep.SourceFreshness.Fresh != nil {
		t.Fatalf("SourceFreshness = %+v, want fresh=nil", rep.SourceFreshness)
	}
}

func TestDecodeMergeQueuePlanRejectsMissingEnvelopeFields(t *testing.T) {
	base := map[string]any{
		"index_state":         "ready",
		"source_freshness":    map[string]any{"fresh": true},
		"repository":          map[string]any{"root": "/tmp/repo", "store": "/tmp/repo/.devmap/devmap.sqlite"},
		"status":              "clean",
		"verified":            true,
		"csr_graph_available": true,
		"has_conflicts":       false,
		"targets_requested":   1,
		"targets_analyzed":    1,
		"truncated":           false,
	}

	cases := []struct {
		name   string
		mutate func(m map[string]any)
	}{
		{name: "unknown status", mutate: func(m map[string]any) { m["status"] = "bogus" }},
		{name: "missing index_state", mutate: func(m map[string]any) { delete(m, "index_state") }},
		{name: "invalid index_state", mutate: func(m map[string]any) { m["index_state"] = "unknown" }},
		{name: "missing source_freshness", mutate: func(m map[string]any) { delete(m, "source_freshness") }},
		{name: "null source_freshness", mutate: func(m map[string]any) { m["source_freshness"] = nil }},
		{name: "source_freshness missing fresh", mutate: func(m map[string]any) { m["source_freshness"] = map[string]any{"reason": "unverified"} }},
		{name: "missing repository", mutate: func(m map[string]any) { delete(m, "repository") }},
		{name: "null repository", mutate: func(m map[string]any) { m["repository"] = nil }},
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
			if _, err := DecodeMergeQueuePlan(raw); err == nil {
				t.Fatalf("expected error for %s, got nil", tc.name)
			}
		})
	}
}
