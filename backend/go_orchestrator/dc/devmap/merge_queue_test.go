package devmap

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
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

// A target left out of every batch carries batch_index == len(compatible_batches),
// which is not a batch: dropping why it was left out made it read as one.
func TestDecodeMergeQueuePlanKeepsWhyATargetIsExcluded(t *testing.T) {
	raw := []byte(`{
		"status": "degraded", "verified": false, "has_conflicts": null,
		"targets_requested": 3, "targets_analyzed": 3,
		"targets": [
			{"target": "ok", "batch_index": 0, "rank": 1},
			{"target": "stale", "batch_index": 1, "rank": 2, "conflicts_with_base": true, "base_conflict_paths": ["Cargo.toml"]},
			{"target": "/wt", "batch_index": 1, "rank": 3, "merge_unverified": true}
		],
		"base_conflicts": [{"target": "stale", "paths": ["Cargo.toml"]}],
		"unverified_targets": [{"target": "/wt", "reason": "worktree snapshot timed out"}],
		"compatible_batches": [{"batch_index": 0, "targets": ["ok"]}]
	}`)
	rep, err := DecodeMergeQueuePlan(raw)
	if err != nil {
		t.Fatal(err)
	}
	out, err := json.Marshal(rep)
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{
		`"conflicts_with_base":true,"base_conflict_paths":["Cargo.toml"]`,
		`"merge_unverified":true`,
		`"base_conflicts":[{"target":"stale","paths":["Cargo.toml"]}]`,
		`"unverified_targets":[{"target":"/wt"}]`,
	} {
		if !strings.Contains(string(out), want) {
			t.Errorf("decoding dropped %s:\n%s", want, out)
		}
	}
}

func TestMergeQueuePlanExternalConflictsTempFileAndCleanup(t *testing.T) {
	repoDir := t.TempDir()
	binDir := t.TempDir()
	captureFile := filepath.Join(binDir, "captured.json")
	capturePathFile := filepath.Join(binDir, "captured_path.txt")

	// Fake devmap binary: passes capability probe, captures --external-conflicts-file path and content.
	fakeDevmap := filepath.Join(binDir, "devmap")
	script := `#!/bin/sh
set -eu
ext_file=""
should_fail="${FAKE_DEVMAP_FAIL:-0}"
for arg in "$@"; do
  case "$arg" in
    --external-conflicts-file=*) ext_file="${arg#--external-conflicts-file=}" ;;
  esac
done
if [ -n "$ext_file" ]; then
  printf '%s' "$ext_file" > "` + capturePathFile + `"
  cp "$ext_file" "` + captureFile + `"
fi
if [ "$should_fail" = "1" ]; then
  echo "simulated failure" >&2
  exit 2
fi
cat <<'EOF'
{"status":"conflicts","verified":true,"csr_graph_available":true,"has_conflicts":true,"targets_requested":2,"targets_analyzed":2,"truncated":false,"conflict_matrix":[{"target_a":"pr-a","target_b":"pr-b","relation":"git_merge_tree","direct_symbol_overlap":0,"path_add_add_collisions":0,"caller_callee_links":0,"git_merge_tree_conflict":true,"merge_tree_paths":["NOTES.txt"]}],"compatible_batches":[{"batch_index":0,"targets":["pr-a"],"max_risk_score":1,"total_risk_score":1},{"batch_index":1,"targets":["pr-b"],"max_risk_score":1,"total_risk_score":1}]}
EOF
`
	writeFakeBinary(t, fakeDevmap, script)

	client := New(fakeDevmap, repoDir)
	pairs := []ExternalConflictPair{
		{
			TargetA: "pr-a",
			TargetB: "pr-b",
			Source:  "git_merge_tree",
			Paths:   []string{"NOTES.txt"},
		},
	}

	// 1. Success path: file is written, passed via --external-conflicts-file, decoded, and removed.
	rep, err := client.MergeQueuePlan(context.Background(), []string{"pr-a", "pr-b"}, MergeQueuePlanOptions{
		ExternalConflicts: pairs,
	})
	if err != nil {
		t.Fatalf("MergeQueuePlan failed: %v", err)
	}
	if rep.Status != "conflicts" || len(rep.ConflictMatrix) != 1 || !rep.ConflictMatrix[0].GitMergeTreeConflict {
		t.Fatalf("unexpected report: %+v", rep)
	}
	extPathBytes, err := os.ReadFile(capturePathFile)
	if err != nil {
		t.Fatalf("expected --external-conflicts-file to be passed: %v", err)
	}
	extPath := strings.TrimSpace(string(extPathBytes))
	if _, statErr := os.Stat(extPath); !os.IsNotExist(statErr) {
		t.Fatalf("expected temp file %q to be removed on success, stat err=%v", extPath, statErr)
	}
	capturedBytes, err := os.ReadFile(captureFile)
	if err != nil {
		t.Fatalf("read captured payload: %v", err)
	}
	var decodedPairs []ExternalConflictPair
	if err := json.Unmarshal(capturedBytes, &decodedPairs); err != nil {
		t.Fatalf("unmarshal captured payload: %v", err)
	}
	if len(decodedPairs) != 1 || decodedPairs[0].TargetA != "pr-a" || decodedPairs[0].TargetB != "pr-b" {
		t.Fatalf("unexpected captured pairs: %+v", decodedPairs)
	}

	// 2. Error path: temp file must still be removed when devmap fails.
	_ = os.Remove(capturePathFile)
	client.Env = append(os.Environ(), "FAKE_DEVMAP_FAIL=1")
	if _, err := client.MergeQueuePlan(context.Background(), []string{"pr-a", "pr-b"}, MergeQueuePlanOptions{
		ExternalConflicts: pairs,
	}); err == nil {
		t.Fatalf("expected error on failing devmap invocation")
	}
	extPathBytes2, err := os.ReadFile(capturePathFile)
	if err != nil {
		t.Fatalf("expected --external-conflicts-file to be passed before failure: %v", err)
	}
	extPath2 := strings.TrimSpace(string(extPathBytes2))
	if _, statErr := os.Stat(extPath2); !os.IsNotExist(statErr) {
		t.Fatalf("expected temp file %q to be removed on error, stat err=%v", extPath2, statErr)
	}

	// 3. Reject temp file inside repo checkout (simulated via TMPDIR inside repoDir).
	t.Setenv("TMPDIR", repoDir)
	if _, err := writeExternalConflictsTempFile(repoDir, pairs); err == nil {
		t.Fatalf("expected error when TMPDIR resolves inside repo checkout")
	}

	// 4. Reject invalid target_a/target_b.
	if _, err := writeExternalConflictsTempFile(repoDir, []ExternalConflictPair{{TargetA: "--bad", TargetB: "pr-b"}}); err == nil {
		t.Fatalf("expected error for option-like target_a")
	}
}
