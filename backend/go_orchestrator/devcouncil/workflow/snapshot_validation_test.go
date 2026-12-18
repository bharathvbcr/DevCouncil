package workflow

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestValidateWorkflowRejectsUnimplementedAndUnknownStepTypes(t *testing.T) {
	invalidTypes := []StepType{
		StepTypePrompt,
		StepTypeSlot,
		StepTypeWhile,
		StepTypeFanOut,
		StepType("custom-unknown"),
		StepType(""),
	}

	for _, st := range invalidTypes {
		t.Run("type_"+string(st), func(t *testing.T) {
			tmpDir := t.TempDir()

			// 1. ValidateWorkflow directly
			def := &WorkflowDefinition{
				Name: "invalid-wf",
				Steps: []StepDefinition{
					{ID: "s1", Type: st},
				},
			}
			if err := ValidateWorkflow(def); err == nil {
				t.Fatalf("ValidateWorkflow accepted invalid step type %q", st)
			}

			// 2. ParseWorkflow (YAML)
			yamlPath := filepath.Join(tmpDir, "wf.yaml")
			yamlContent := "name: invalid-yaml\nsteps:\n  - id: s1\n    type: " + string(st) + "\n"
			if err := os.WriteFile(yamlPath, []byte(yamlContent), 0644); err != nil {
				t.Fatal(err)
			}
			if _, err := ParseWorkflow(yamlPath); err == nil {
				t.Fatalf("ParseWorkflow (YAML) accepted invalid step type %q", st)
			}

			// 3. ParseWorkflow (JSON)
			jsonPath := filepath.Join(tmpDir, "wf.json")
			jsonBytes, err := json.Marshal(def)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(jsonPath, jsonBytes, 0644); err != nil {
				t.Fatal(err)
			}
			if _, err := ParseWorkflow(jsonPath); err == nil {
				t.Fatalf("ParseWorkflow (JSON) accepted invalid step type %q", st)
			}

			// 4. ExecuteLoop directly
			state := &RunState{
				RunID:        NewRunID(),
				WorkflowName: def.Name,
				Status:       "running",
				CurrentStep:  "s1",
				StartedAt:    nowISO(),
				UpdatedAt:    nowISO(),
				Variables:    make(map[string]string),
				StepResults:  make(map[string]StepResult),
			}
			finalState, err := ExecuteLoop(tmpDir, def, state)
			if err == nil {
				t.Fatalf("ExecuteLoop accepted invalid step type %q", st)
			}
			if finalState == nil || finalState.Status != "failed" {
				t.Fatalf("expected ExecuteLoop to mark status failed, got %+v", finalState)
			}
		})
	}
}

func TestStartWorkflowSnapshotsSortedDefinitionAndResumeSurvivesSourceDeletionOrEdit(t *testing.T) {
	tmpDir := t.TempDir()

	// Steps intentionally out of dependency order:
	// step-final depends on gate-approve; gate-approve depends on step-init.
	wfYAML := `
name: drift-proof-pipeline
steps:
  - id: step-final
    type: command
    command: "echo ORIGINAL-FINAL"
    depends_on: [gate-approve]
  - id: gate-approve
    type: gate
    prompt: "Proceed with release?"
    allowed_decisions: [ship, reject]
    depends_on: [step-init]
  - id: step-init
    type: command
    command: "echo ORIGINAL-INIT"
`
	// Place outside .devcouncil/workflows/ to also verify arbitrary source paths work on resume.
	wfPath := filepath.Join(tmpDir, "temp-branch-workflow.yaml")
	if err := os.WriteFile(wfPath, []byte(wfYAML), 0644); err != nil {
		t.Fatal(err)
	}

	def, err := ParseWorkflow(wfPath)
	if err != nil {
		t.Fatalf("ParseWorkflow failed: %v", err)
	}

	state, err := StartWorkflow(tmpDir, def, nil, "")
	if err != nil {
		t.Fatalf("StartWorkflow failed: %v", err)
	}
	if state.Status != "paused_at_gate" || state.CurrentStep != "gate-approve" {
		t.Fatalf("expected pause at gate-approve, got status=%s step=%s", state.Status, state.CurrentStep)
	}

	// Verify definition.json snapshot exists alongside state.json and is topologically sorted.
	snap, err := LoadDefinitionSnapshot(tmpDir, state.RunID)
	if err != nil {
		t.Fatalf("LoadDefinitionSnapshot failed: %v", err)
	}
	wantOrder := []string{"step-init", "gate-approve", "step-final"}
	if len(snap.Steps) != len(wantOrder) {
		t.Fatalf("expected %d snapshotted steps, got %d", len(wantOrder), len(snap.Steps))
	}
	for i, wantID := range wantOrder {
		if snap.Steps[i].ID != wantID {
			t.Errorf("snapshot step[%d] = %q, want %q", i, snap.Steps[i].ID, wantID)
		}
	}

	// Delete the original YAML file AND also write a conflicting modified YAML at .devcouncil/workflows/<name>.yaml
	if err := os.Remove(wfPath); err != nil {
		t.Fatal(err)
	}
	modifiedPath := filepath.Join(tmpDir, ".devcouncil", "workflows", "drift-proof-pipeline.yaml")
	if err := os.MkdirAll(filepath.Dir(modifiedPath), 0755); err != nil {
		t.Fatal(err)
	}
	modifiedYAML := `
name: drift-proof-pipeline
steps:
  - id: gate-approve
    type: gate
    allowed_decisions: [approve, reject]
  - id: step-final
    type: command
    command: "echo MODIFIED-DRIFTED-FINAL"
`
	if err := os.WriteFile(modifiedPath, []byte(modifiedYAML), 0644); err != nil {
		t.Fatal(err)
	}

	// "approve" is in the modified YAML, NOT in the snapshotted [ship, reject] -> must be rejected!
	if _, err := ResumeWorkflow(tmpDir, state.RunID, "approve", nil); err == nil {
		t.Fatalf("expected invalid decision 'approve' against snapshotted allowed_decisions [ship, reject]")
	}

	// Resuming with snapshotted decision "ship" must run the original command from definition.json.
	resumed, err := ResumeWorkflow(tmpDir, state.RunID, "ship", nil)
	if err != nil {
		t.Fatalf("ResumeWorkflow with 'ship' failed: %v", err)
	}
	if resumed.Status != "completed" {
		t.Fatalf("expected completed, got %s", resumed.Status)
	}
	if got := resumed.StepResults["step-final"].Output; got != "ORIGINAL-FINAL" {
		t.Fatalf("expected ORIGINAL-FINAL from snapshot, got %q", got)
	}
}

func TestResumeWorkflowLegacyFallbackSortsDependencies(t *testing.T) {
	tmpDir := t.TempDir()

	// Legacy YAML with out-of-order depends_on and NO definition.json snapshot.
	wfYAML := `
name: legacy-dag-flow
steps:
  - id: step-after
    type: command
    command: "echo AFTER"
    depends_on: [gate-mid]
  - id: gate-mid
    type: gate
    prompt: "Continue?"
    depends_on: [step-before]
  - id: step-before
    type: command
    command: "echo BEFORE"
`
	wfPath := filepath.Join(tmpDir, ".devcouncil", "workflows", "legacy-dag-flow.yaml")
	if err := os.MkdirAll(filepath.Dir(wfPath), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(wfPath, []byte(wfYAML), 0644); err != nil {
		t.Fatal(err)
	}

	runID := "wf-legacy-001"
	legacyState := &RunState{
		RunID:        runID,
		WorkflowName: "legacy-dag-flow",
		Status:       "paused_at_gate",
		CurrentStep:  "gate-mid",
		StartedAt:    nowISO(),
		UpdatedAt:    nowISO(),
		Variables:    make(map[string]string),
		StepResults: map[string]StepResult{
			"step-before": {Status: "completed", Output: "BEFORE", StartedAt: nowISO()},
			"gate-mid":    {Status: "waiting_decision", StartedAt: nowISO(), PausedAt: nowISO()},
		},
	}
	if err := SaveState(tmpDir, legacyState); err != nil {
		t.Fatal(err)
	}

	// Default AllowedDecisions when empty is ["approve", "reject"].
	if _, err := ResumeWorkflow(tmpDir, runID, "bogus", nil); err == nil {
		t.Fatalf("expected error for unrecognized decision on default allowed_decisions")
	}
	stillPaused, err := LoadState(tmpDir, runID)
	if err != nil {
		t.Fatal(err)
	}
	if stillPaused.Status != "paused_at_gate" {
		t.Fatalf("expected status to remain paused_at_gate after invalid decision, got %s", stillPaused.Status)
	}

	// Approving must run step-after (not step-before) because legacy fallback topologically sorts steps.
	resumed, err := ResumeWorkflow(tmpDir, runID, "approve", nil)
	if err != nil {
		t.Fatalf("ResumeWorkflow failed: %v", err)
	}
	if resumed.Status != "completed" {
		t.Fatalf("expected completed, got %s", resumed.Status)
	}
	if res := resumed.StepResults["step-after"]; res.Status != "completed" || res.Output != "AFTER" {
		t.Fatalf("expected step-after to complete, got %+v", res)
	}
}

func TestResumeWorkflowInvalidDecisionDoesNotMutateState(t *testing.T) {
	tmpDir := t.TempDir()

	def := &WorkflowDefinition{
		Name: "strict-gate-flow",
		Steps: []StepDefinition{
			{
				ID:               "approval-gate",
				Type:             StepTypeGate,
				Prompt:           "Approve?",
				AllowedDecisions: []string{"approve", "reject"},
			},
			{
				ID:      "after-gate",
				Type:    StepTypeCommand,
				Command: "echo done",
			},
		},
	}

	state, err := StartWorkflow(tmpDir, def, nil, "")
	if err != nil {
		t.Fatalf("StartWorkflow failed: %v", err)
	}

	_, err = ResumeWorkflow(tmpDir, state.RunID, "lgtm", nil)
	if err == nil {
		t.Fatalf("expected error for unrecognized decision 'lgtm', got nil")
	}
	if !strings.Contains(err.Error(), "invalid decision") {
		t.Errorf("expected 'invalid decision' error, got: %v", err)
	}

	persisted, err := LoadState(tmpDir, state.RunID)
	if err != nil {
		t.Fatal(err)
	}
	if persisted.Status != "paused_at_gate" {
		t.Fatalf("expected persisted status 'paused_at_gate', got %q", persisted.Status)
	}
	if persisted.CurrentStep != "approval-gate" {
		t.Fatalf("expected current step 'approval-gate', got %q", persisted.CurrentStep)
	}
	if persisted.StepResults["approval-gate"].Status != "waiting_decision" {
		t.Fatalf("expected gate status 'waiting_decision', got %q", persisted.StepResults["approval-gate"].Status)
	}
	if persisted.StepResults["approval-gate"].Decision != "" {
		t.Fatalf("expected empty decision on unmutated gate, got %q", persisted.StepResults["approval-gate"].Decision)
	}
}
