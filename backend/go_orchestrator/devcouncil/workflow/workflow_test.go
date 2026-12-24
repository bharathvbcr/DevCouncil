package workflow

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestWorkflowLifecyclePauseAndResume(t *testing.T) {
	tmpDir := t.TempDir()

	workflowYAML := `
name: test-feature-pipeline
description: Pipeline for testing pause-at-gate and resumption
variables:
  msg: hello-world
steps:
  - id: step-one
    type: command
    command: "echo {{ msg }}"
  - id: gate-approval
    type: gate
    prompt: "Approve deployment to staging"
    allowed_decisions:
      - approve
      - reject
  - id: step-two
    type: command
    command: "echo Deployment completed"
`

	wfPath := filepath.Join(tmpDir, ".devcouncil", "workflows", "test-feature-pipeline.yaml")
	if err := os.MkdirAll(filepath.Dir(wfPath), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(wfPath, []byte(workflowYAML), 0644); err != nil {
		t.Fatal(err)
	}

	def, err := ParseWorkflow(wfPath)
	if err != nil {
		t.Fatalf("failed to parse workflow: %v", err)
	}
	if len(def.Steps) != 3 {
		t.Fatalf("expected 3 steps, got %d", len(def.Steps))
	}

	// 1. Start Workflow -> should run step-one and pause at gate-approval
	state, err := StartWorkflow(tmpDir, def, map[string]string{"msg": "resumable-engine"}, "001-test")
	if err != nil {
		t.Fatalf("start workflow failed: %v", err)
	}

	if state.Status != "paused_at_gate" {
		t.Fatalf("expected status 'paused_at_gate', got '%s'", state.Status)
	}
	if state.CurrentStep != "gate-approval" {
		t.Fatalf("expected current step 'gate-approval', got '%s'", state.CurrentStep)
	}

	// Check that state was persisted to disk
	loaded, err := LoadState(tmpDir, state.RunID)
	if err != nil {
		t.Fatalf("failed to load state from disk: %v", err)
	}
	if loaded.Status != "paused_at_gate" {
		t.Errorf("expected loaded state to be paused_at_gate, got %s", loaded.Status)
	}
	step1Res := loaded.StepResults["step-one"]
	if step1Res.Status != "completed" || step1Res.Output != "resumable-engine" {
		t.Errorf("step-one unexpected result: %+v", step1Res)
	}

	// 2. Resume Workflow with 'approve'
	resumed, err := ResumeWorkflow(tmpDir, state.RunID, "approve", map[string]string{"auditor": "worker_impl_m1"})
	if err != nil {
		t.Fatalf("resume workflow failed: %v", err)
	}

	if resumed.Status != "completed" {
		t.Fatalf("expected resumed status 'completed', got '%s'", resumed.Status)
	}

	// Verify gate step recorded decision
	gateRes := resumed.StepResults["gate-approval"]
	if gateRes.Status != "completed" || gateRes.Decision != "approve" {
		t.Errorf("unexpected gate result: %+v", gateRes)
	}

	// Verify step-two completed
	step2Res := resumed.StepResults["step-two"]
	if step2Res.Status != "completed" || step2Res.Output != "Deployment completed" {
		t.Errorf("unexpected step2 result: %+v", step2Res)
	}
}

func TestWorkflowRejectionAtGate(t *testing.T) {
	tmpDir := t.TempDir()

	workflowYAML := `
name: test-reject-pipeline
steps:
  - id: gate-check
    type: gate
    prompt: "Approve or reject"
    allowed_decisions:
      - approve
      - reject
  - id: never-reached
    type: command
    command: "exit 1"
`

	wfPath := filepath.Join(tmpDir, ".devcouncil", "workflows", "test-reject-pipeline.yaml")
	if err := os.MkdirAll(filepath.Dir(wfPath), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(wfPath, []byte(workflowYAML), 0644); err != nil {
		t.Fatal(err)
	}

	def, err := ParseWorkflow(wfPath)
	if err != nil {
		t.Fatal(err)
	}

	state, err := StartWorkflow(tmpDir, def, nil, "")
	if err != nil {
		t.Fatal(err)
	}

	_, resumeErr := ResumeWorkflow(tmpDir, state.RunID, "reject", nil)
	if resumeErr == nil {
		t.Fatalf("expected error on rejection, got nil")
	}

	finalState, err := LoadState(tmpDir, state.RunID)
	if err != nil {
		t.Fatal(err)
	}
	if finalState.Status != "failed" {
		t.Errorf("expected final status 'failed', got '%s'", finalState.Status)
	}
	if finalState.StepResults["gate-check"].Status != "rejected" {
		t.Errorf("expected gate-check status 'rejected', got '%s'", finalState.StepResults["gate-check"].Status)
	}
}

func TestDAGTopologicalSort(t *testing.T) {
	steps := []StepDefinition{
		{ID: "step-c", Type: StepTypeCommand, Command: "echo C", DependsOn: []string{"step-b"}},
		{ID: "step-a", Type: StepTypeCommand, Command: "echo A"},
		{ID: "step-b", Type: StepTypeCommand, Command: "echo B", DependsOn: []string{"step-a"}},
	}
	sorted, err := TopologicalSortSteps(steps)
	if err != nil {
		t.Fatalf("unexpected sort error: %v", err)
	}
	expected := []string{"step-a", "step-b", "step-c"}
	for i, s := range sorted {
		if s.ID != expected[i] {
			t.Errorf("at index %d: expected %s, got %s", i, expected[i], s.ID)
		}
	}
}

func TestWorkflowCycleRejection(t *testing.T) {
	steps := []StepDefinition{
		{ID: "step-1", Type: StepTypeCommand, Command: "echo 1", DependsOn: []string{"step-2"}},
		{ID: "step-2", Type: StepTypeCommand, Command: "echo 2", DependsOn: []string{"step-1"}},
	}
	_, err := TopologicalSortSteps(steps)
	if err == nil {
		t.Fatalf("expected cycle rejection error, got nil")
	}
	if !strings.Contains(err.Error(), "cycle") {
		t.Errorf("expected error mentioning cycle, got: %v", err)
	}
}

func TestValidateWorkflowAndParseWorkflowFailClosed(t *testing.T) {
	t.Run("nil and empty steps", func(t *testing.T) {
		if err := ValidateWorkflow(nil); err == nil {
			t.Fatal("expected error for nil workflow")
		}
		if err := ValidateWorkflow(&WorkflowDefinition{Name: "empty"}); err == nil {
			t.Fatal("expected error for empty steps")
		}
	})

	t.Run("empty and duplicate step IDs", func(t *testing.T) {
		if err := ValidateWorkflow(&WorkflowDefinition{
			Name:  "empty-id",
			Steps: []StepDefinition{{ID: "  ", Type: StepTypeCommand, Command: "echo hi"}},
		}); err == nil {
			t.Fatal("expected error for empty step id")
		}

		if err := ValidateWorkflow(&WorkflowDefinition{
			Name: "dup-id",
			Steps: []StepDefinition{
				{ID: "step-1", Type: StepTypeCommand, Command: "echo 1"},
				{ID: "step-1", Type: StepTypeCommand, Command: "echo 2"},
			},
		}); err == nil || !strings.Contains(err.Error(), "duplicate") {
			t.Fatalf("expected duplicate step id error, got: %v", err)
		}
	})

	unsupportedTypes := []StepType{
		StepTypePrompt,
		StepTypeSlot,
		StepTypeWhile,
		StepTypeFanOut,
		StepType("bogus"),
		StepType(""),
	}
	tmpDir := t.TempDir()
	for _, st := range unsupportedTypes {
		name := string(st)
		if name == "" {
			name = "empty"
		}
		t.Run("parse_yaml_rejects_"+name, func(t *testing.T) {
			wfYAML := "name: bad-" + name + "\nsteps:\n  - id: bad-step\n    type: " + string(st) + "\n"
			wfPath := filepath.Join(tmpDir, "bad-"+name+".yaml")
			if err := os.WriteFile(wfPath, []byte(wfYAML), 0644); err != nil {
				t.Fatal(err)
			}
			if _, err := ParseWorkflow(wfPath); err == nil {
				t.Fatalf("expected ParseWorkflow to reject step type %q", st)
			}
		})

		t.Run("start_workflow_rejects_"+name, func(t *testing.T) {
			def := &WorkflowDefinition{
				Name: "bad-" + name,
				Steps: []StepDefinition{
					{ID: "bad-step", Type: st},
				},
			}
			if _, err := StartWorkflow(tmpDir, def, nil, ""); err == nil {
				t.Fatalf("expected StartWorkflow to reject step type %q", st)
			}
		})
	}

	t.Run("parse_json_rejects_unsupported", func(t *testing.T) {
		wfJSON := `{"name":"bad-json","steps":[{"id":"s1","type":"prompt","prompt":"hello"}]}`
		wfPath := filepath.Join(tmpDir, "bad.json")
		if err := os.WriteFile(wfPath, []byte(wfJSON), 0644); err != nil {
			t.Fatal(err)
		}
		if _, err := ParseWorkflow(wfPath); err == nil {
			t.Fatal("expected ParseWorkflow to reject unsupported step type in JSON")
		}
	})
}

func TestExecuteLoopFailsClosedOnUnsupportedStepTypes(t *testing.T) {
	unsupportedTypes := []StepType{
		StepTypePrompt,
		StepTypeSlot,
		StepTypeWhile,
		StepTypeFanOut,
		StepType("unknown-type"),
	}

	for _, st := range unsupportedTypes {
		t.Run(string(st), func(t *testing.T) {
			tmpDir := t.TempDir()
			def := &WorkflowDefinition{
				Name: "direct-exec-" + string(st),
				Steps: []StepDefinition{
					{ID: "s1", Type: st, Prompt: "ignored"},
				},
			}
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
				t.Fatalf("expected ExecuteLoop error for step type %q, got nil", st)
			}
			if !strings.Contains(err.Error(), "s1") {
				t.Errorf("expected error to mention step ID 's1', got: %v", err)
			}
			if finalState.Status != "failed" {
				t.Errorf("expected run status 'failed', got %q", finalState.Status)
			}
			// main validates the whole definition before running any step, so the
			// unsupported step never starts: it must not be recorded as completed.
			if finalState.StepResults["s1"].Status == "completed" {
				t.Errorf("unsupported step %q must not complete", st)
			}

			loaded, loadErr := LoadState(tmpDir, state.RunID)
			if loadErr != nil {
				t.Fatalf("failed to load persisted failed state: %v", loadErr)
			}
			if loaded.Status != "failed" {
				t.Errorf("expected persisted status 'failed', got %q", loaded.Status)
			}
		})
	}
}

func TestEvalConditionAndBranchFailClosed(t *testing.T) {
	validCases := []struct {
		cond string
		want bool
	}{
		{"true", true},
		{"  true  ", true},
		{"false", false},
		{"prod == prod", true},
		{`"prod" == 'prod'`, true},
		{"staging == prod", false},
		{"staging != prod", true},
		{"prod != prod", false},
		{`"" == ""`, true},
		{`"" != "nonempty"`, true},
	}

	for _, tc := range validCases {
		got, err := evalCondition(tc.cond)
		if err != nil {
			t.Errorf("evalCondition(%q) unexpected error: %v", tc.cond, err)
			continue
		}
		if got != tc.want {
			t.Errorf("evalCondition(%q) = %v, want %v", tc.cond, got, tc.want)
		}
	}

	invalidCases := []string{
		"",
		"   ",
		"1 < 2",
		"2 > 1",
		"1 <= 2",
		"2 >= 1",
		"{{ missing }} == prod",
		"{{missing}} != prod",
		"unrecognized_expr",
		"== foo",
		"foo ==",
		"a == b == c",
	}

	for _, cond := range invalidCases {
		got, err := evalCondition(cond)
		if err == nil {
			t.Errorf("evalCondition(%q) = (%v, nil), expected error", cond, got)
		}
	}

	t.Run("execute_loop_fails_on_bad_condition", func(t *testing.T) {
		tmpDir := t.TempDir()
		def := &WorkflowDefinition{
			Name: "bad-cond-flow",
			Steps: []StepDefinition{
				{
					ID:        "check-env",
					Type:      StepTypeIf,
					Condition: "{{ missing_var }} == prod",
					ThenStep:  "done",
				},
				{
					ID:      "done",
					Type:    StepTypeCommand,
					Command: "echo should-not-run",
				},
			},
		}

		state, err := StartWorkflow(tmpDir, def, nil, "")
		if err == nil {
			t.Fatal("expected error on uninterpolated condition, got nil")
		}
		if state == nil || state.Status != "failed" {
			t.Fatalf("expected failed state, got: %+v", state)
		}
		if state.StepResults["check-env"].Status != "failed" {
			t.Errorf("expected check-env status 'failed', got %q", state.StepResults["check-env"].Status)
		}
		if _, ran := state.StepResults["done"]; ran {
			t.Errorf("expected 'done' step not to run after condition failure")
		}
	})

	t.Run("execute_loop_supports_not_equal", func(t *testing.T) {
		tmpDir := t.TempDir()
		def := &WorkflowDefinition{
			Name: "neq-cond-flow",
			Steps: []StepDefinition{
				{
					ID:        "check-env",
					Type:      StepTypeIf,
					Condition: "{{ env }} != prod",
					ThenStep:  "non-prod",
					ElseStep:  "prod-step",
				},
				{
					ID:      "non-prod",
					Type:    StepTypeCommand,
					Command: "echo non-prod-ok",
				},
				{
					ID:      "prod-step",
					Type:    StepTypeCommand,
					Command: "echo prod-ok",
				},
			},
		}

		state, err := StartWorkflow(tmpDir, def, map[string]string{"env": "staging"}, "")
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if state.Status != "completed" {
			t.Fatalf("expected completed, got %q", state.Status)
		}
		if state.StepResults["non-prod"].Output != "non-prod-ok" {
			t.Errorf("expected non-prod step output 'non-prod-ok', got %q", state.StepResults["non-prod"].Output)
		}
	})
}

func TestResumeWorkflowCustomPathTopoSortAndStrictDecisions(t *testing.T) {
	tmpDir := t.TempDir()
	customDir := filepath.Join(tmpDir, "custom-location")
	if err := os.MkdirAll(customDir, 0755); err != nil {
		t.Fatal(err)
	}

	// Deliberately list steps out of dependency order:
	// step-final depends on step-after-gate, which depends on gate-review, which depends on step-prep.
	// Steps run under sh on every platform, and sh reads `\` as an escape.
	orderFile := filepath.ToSlash(filepath.Join(tmpDir, "order.log"))
	wfYAML := `
name: custom-dag-pipeline
steps:
  - id: step-final
    type: command
    command: "echo final >> ` + orderFile + `"
    depends_on: [step-after-gate]
  - id: step-after-gate
    type: command
    command: "echo after-gate >> ` + orderFile + `"
    depends_on: [gate-review]
  - id: gate-review
    type: gate
    prompt: "Proceed with release?"
    allowed_decisions: [ship, reject]
    depends_on: [step-prep]
  - id: step-prep
    type: command
    command: "echo prep >> ` + orderFile + `"
`
	customPath := filepath.Join(customDir, "release-dag.yaml")
	if err := os.WriteFile(customPath, []byte(wfYAML), 0644); err != nil {
		t.Fatal(err)
	}

	def, err := ParseWorkflow(customPath)
	if err != nil {
		t.Fatalf("ParseWorkflow failed: %v", err)
	}

	state, err := StartWorkflow(tmpDir, def, nil, "")
	if err != nil {
		t.Fatalf("StartWorkflow failed: %v", err)
	}
	if state.Status != "paused_at_gate" || state.CurrentStep != "gate-review" {
		t.Fatalf("expected paused_at_gate at gate-review, got status=%q step=%q", state.Status, state.CurrentStep)
	}
	// Resume must not depend on the original definition file: the run's
	// definition snapshot (taken at start) is what resume reloads.
	if err := os.Remove(customPath); err != nil {
		t.Fatal(err)
	}

	// 1. Invalid decision must fail and leave persisted state at paused_at_gate.
	for _, badDecision := range []string{"approve", "maybe", "", "   "} {
		resState, resumeErr := ResumeWorkflow(tmpDir, state.RunID, badDecision, nil)
		if resumeErr == nil {
			t.Fatalf("expected error for disallowed decision %q, got nil", badDecision)
		}
		if resState == nil || resState.Status != "paused_at_gate" {
			t.Fatalf("expected returned status 'paused_at_gate' for %q, got: %+v", badDecision, resState)
		}
		persisted, loadErr := LoadState(tmpDir, state.RunID)
		if loadErr != nil {
			t.Fatalf("LoadState failed: %v", loadErr)
		}
		if persisted.Status != "paused_at_gate" {
			t.Fatalf("expected persisted status 'paused_at_gate' after %q, got %q", badDecision, persisted.Status)
		}
		if persisted.StepResults["gate-review"].Status != "waiting_decision" {
			t.Fatalf("expected gate-review to stay 'waiting_decision', got %q", persisted.StepResults["gate-review"].Status)
		}
	}

	// 2. Allowed custom decision must reload customPath, sort DAG, and run remaining steps in dependency order.
	resumed, err := ResumeWorkflow(tmpDir, state.RunID, "ship", nil)
	if err != nil {
		t.Fatalf("ResumeWorkflow with allowed decision 'ship' failed: %v", err)
	}
	if resumed.Status != "completed" {
		t.Fatalf("expected completed status, got %q", resumed.Status)
	}
	if resumed.StepResults["gate-review"].Decision != "ship" {
		t.Errorf("expected recorded decision 'ship', got %q", resumed.StepResults["gate-review"].Decision)
	}

	rawOrder, err := os.ReadFile(orderFile)
	if err != nil {
		t.Fatalf("failed to read execution order log: %v", err)
	}
	gotOrder := strings.TrimSpace(string(rawOrder))
	wantOrder := "prep\nafter-gate\nfinal"
	if gotOrder != wantOrder {
		t.Fatalf("steps executed in wrong dependency order:\ngot:\n%s\nwant:\n%s", gotOrder, wantOrder)
	}
}

func TestResumeWorkflowDefaultsAllowedDecisionsWhenEmpty(t *testing.T) {
	tmpDir := t.TempDir()
	wfYAML := `
name: default-gate-decisions
steps:
  - id: gate-default
    type: gate
    prompt: "Default gate"
  - id: finish
    type: command
    command: "echo ok"
`
	wfPath := filepath.Join(tmpDir, "default-gate.yaml")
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

	if _, err := ResumeWorkflow(tmpDir, state.RunID, "lgtm", nil); err == nil {
		t.Fatal("expected error for unrecognized decision 'lgtm' on default gate")
	}

	persisted, err := LoadState(tmpDir, state.RunID)
	if err != nil {
		t.Fatal(err)
	}
	if persisted.Status != "paused_at_gate" {
		t.Fatalf("expected paused_at_gate after invalid decision, got %q", persisted.Status)
	}

	resumed, err := ResumeWorkflow(tmpDir, state.RunID, "approve", nil)
	if err != nil {
		t.Fatalf("expected 'approve' to succeed on default gate, got: %v", err)
	}
	if resumed.Status != "completed" {
		t.Fatalf("expected completed, got %q", resumed.Status)
	}
}
