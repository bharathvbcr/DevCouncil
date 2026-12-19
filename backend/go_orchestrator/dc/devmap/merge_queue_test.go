package devmap

import (
	"encoding/json"
	"testing"
)

func TestDecodeMergeQueuePlan(t *testing.T) {
	raw := []byte(`{
		"index_state": "stale",
		"recovery_action": {
			"command": "devmap build .",
			"summary": "Rebuild the DevMap index to refresh stale symbols."
		},
		"source_freshness": {
			"fresh": false,
			"generation_id": 7,
			"reason": "working tree differs from indexed generation",
			"verified_age_ms": 12
		},
		"repository": {
			"root": "/tmp/example-repo",
			"store": "/tmp/example-repo/.devcouncil/codeintel/devmap.sqlite",
			"resolved_from": "root_flag"
		},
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
		]
	}`)
	rep, err := DecodeMergeQueuePlan(raw)
	if err != nil {
		t.Fatalf("DecodeMergeQueuePlan failed: %v", err)
	}
	if rep.Status != "conflicts" || !rep.Verified || len(rep.CompatibleBatches) != 2 {
		t.Fatalf("unexpected decoded report: %+v", rep)
	}
	if rep.IndexState != "stale" {
		t.Fatalf("IndexState = %q, want %q", rep.IndexState, "stale")
	}
	if rep.RecoveryAction == nil || rep.RecoveryAction.Command != "devmap build ." || rep.RecoveryAction.Summary == "" {
		t.Fatalf("unexpected RecoveryAction: %+v", rep.RecoveryAction)
	}
	if rep.SourceFreshness == nil || rep.SourceFreshness.Fresh == nil || *rep.SourceFreshness.Fresh {
		t.Fatalf("unexpected SourceFreshness.Fresh: %+v", rep.SourceFreshness)
	}
	if rep.SourceFreshness.GenerationID == nil || *rep.SourceFreshness.GenerationID != 7 {
		t.Fatalf("unexpected SourceFreshness.GenerationID: %+v", rep.SourceFreshness)
	}
	if rep.SourceFreshness.VerifiedAgeMS == nil || *rep.SourceFreshness.VerifiedAgeMS != 12 {
		t.Fatalf("unexpected SourceFreshness.VerifiedAgeMS: %+v", rep.SourceFreshness)
	}
	if rep.SourceFreshness.Reason != "working tree differs from indexed generation" {
		t.Fatalf("unexpected SourceFreshness.Reason: %q", rep.SourceFreshness.Reason)
	}
	if rep.Repository == nil || rep.Repository.Root != "/tmp/example-repo" || rep.Repository.Store == nil || *rep.Repository.Store != "/tmp/example-repo/.devcouncil/codeintel/devmap.sqlite" || rep.Repository.ResolvedFrom != "root_flag" {
		t.Fatalf("unexpected Repository: %+v", rep.Repository)
	}

	// Verify round-trip marshaling and re-decoding preserves envelope fields.
	roundTrippedBytes, err := json.Marshal(rep)
	if err != nil {
		t.Fatalf("json.Marshal failed: %v", err)
	}
	roundTripped, err := DecodeMergeQueuePlan(roundTrippedBytes)
	if err != nil {
		t.Fatalf("DecodeMergeQueuePlan round-trip failed: %v", err)
	}
	if roundTripped.IndexState != rep.IndexState ||
		roundTripped.RecoveryAction == nil || roundTripped.RecoveryAction.Command != rep.RecoveryAction.Command ||
		roundTripped.SourceFreshness == nil || roundTripped.SourceFreshness.Fresh == nil || *roundTripped.SourceFreshness.Fresh != *rep.SourceFreshness.Fresh ||
		roundTripped.Repository == nil || roundTripped.Repository.Root != rep.Repository.Root {
		t.Fatalf("round-trip lost envelope fields: %+v", roundTripped)
	}

	// Minimal synthetic degraded payloads without envelope fields still decode cleanly.
	synthetic, err := DecodeMergeQueuePlan([]byte(`{"status":"degraded","verified":false,"has_conflicts":null,"targets_requested":1}`))
	if err != nil {
		t.Fatalf("DecodeMergeQueuePlan synthetic degraded failed: %v", err)
	}
	if synthetic.IndexState != "" || synthetic.RecoveryAction != nil || synthetic.SourceFreshness != nil || synthetic.Repository != nil {
		t.Fatalf("expected optional envelope fields to stay nil/empty on synthetic degraded report: %+v", synthetic)
	}

	if _, err := DecodeMergeQueuePlan([]byte(`{"status":"bogus"}`)); err == nil {
		t.Fatal("expected error for unknown merge-queue-plan status")
	}
}
