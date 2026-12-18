package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/workflow"
)

func TestWorkflowRunGatePausePrintsDevcouncilResumeCommand(t *testing.T) {
	root := t.TempDir()
	wfYAML := `
name: cli-gate-test
steps:
  - id: approve-step
    type: gate
    prompt: "Ship release?"
    allowed_decisions: [approve, reject]
`
	wfPath := filepath.Join(root, "cli-gate-test.yaml")
	if err := os.WriteFile(wfPath, []byte(wfYAML), 0644); err != nil {
		t.Fatal(err)
	}

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{"workflow", "run", wfPath, "--project-root", root})
	restoreOut()
	restoreErr()

	if code != 0 {
		t.Fatalf("workflow run exit %d, want 0 (stderr=%s)", code, stderr.String())
	}
	out := stdout.String()
	if !strings.Contains(out, "To resume: devcouncil workflow resume ") {
		t.Errorf("expected 'To resume: devcouncil workflow resume ' in stdout, got:\n%s", out)
	}
	if strings.Contains(out, "To resume: dev workflow resume ") {
		t.Errorf("unexpected legacy 'dev workflow resume' hint in stdout:\n%s", out)
	}
}

func TestWorkflowStatusFormatsMultiDigitExitCodes(t *testing.T) {
	root := t.TempDir()
	runID := "wf-exit-code-127"
	state := &workflow.RunState{
		RunID:        runID,
		WorkflowName: "exit-code-flow",
		Status:       "failed",
		CurrentStep:  "missing-cmd",
		StartedAt:    "2026-12-17T00:00:00Z",
		UpdatedAt:    "2026-12-17T00:00:01Z",
		Variables:    map[string]string{},
		StepResults: map[string]workflow.StepResult{
			"missing-cmd": {
				Status:   "failed",
				ExitCode: 127,
			},
			"other-cmd": {
				Status:   "failed",
				ExitCode: 42,
			},
		},
	}
	if err := workflow.SaveState(root, state); err != nil {
		t.Fatal(err)
	}

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{"workflow", "status", runID, "--project-root", root})
	restoreOut()
	restoreErr()

	if code != 0 {
		t.Fatalf("workflow status exit %d, want 0 (stderr=%s)", code, stderr.String())
	}
	out := stdout.String()
	if !strings.Contains(out, "[exit: 127]") {
		t.Errorf("expected '[exit: 127]' in status output, got:\n%s", out)
	}
	if !strings.Contains(out, "[exit: 42]") {
		t.Errorf("expected '[exit: 42]' in status output, got:\n%s", out)
	}
}
