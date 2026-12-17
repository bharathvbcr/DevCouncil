package devmap

import "testing"

func TestDecodeMergeQueuePlan(t *testing.T) {
	raw := []byte(`{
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

	if _, err := DecodeMergeQueuePlan([]byte(`{"status":"bogus"}`)); err == nil {
		t.Fatal("expected error for unknown merge-queue-plan status")
	}
}
