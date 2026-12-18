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

func TestWorkflowRunGatePausePrintsDevcouncilResumeHint(t *testing.T) {
	root := t.TempDir()
	wfPath := filepath.Join(root, "custom", "gate-flow.yaml")
	if err := os.MkdirAll(filepath.Dir(wfPath), 0755); err != nil {
		t.Fatal(err)
	}
	wfYAML := `
name: cli-gate-flow
steps:
  - id: approve-step
    type: gate
    prompt: "Ship it?"
    allowed_decisions: [approve, reject]
  - id: after-step
    type: command
    command: "echo shipped"
`
	if err := os.WriteFile(wfPath, []byte(wfYAML), 0644); err != nil {
		t.Fatal(err)
	}

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := runWorkflowRun([]string{wfPath, "--project-root", root})
	restoreOut()
	restoreErr()

	if code != 0 {
		t.Fatalf("runWorkflowRun exit %d, stderr=%s", code, stderr.String())
	}
	out := stdout.String()
	if !strings.Contains(out, "To resume: devcouncil workflow resume ") {
		t.Fatalf("expected 'devcouncil workflow resume' hint in output, got:\n%s", out)
	}
	if strings.Contains(out, "To resume: dev workflow resume ") {
		t.Fatalf("unexpected legacy 'dev workflow resume' hint in output:\n%s", out)
	}

	// Extract run ID from output and verify strict resume & custom path reloading via CLI.
	var runID string
	for _, line := range strings.Split(out, "\n") {
		if idx := strings.Index(line, "devcouncil workflow resume "); idx >= 0 {
			rest := line[idx+len("devcouncil workflow resume "):]
			fields := strings.Fields(rest)
			if len(fields) > 0 {
				runID = fields[0]
			}
		}
	}
	if runID == "" {
		t.Fatalf("could not extract run ID from output:\n%s", out)
	}

	// Invalid decision via CLI must fail with exit 1 and leave run paused_at_gate.
	stdout, restoreOut = swapStdout(t)
	stderr, restoreErr = swapStderr(t)
	code = runWorkflowResume([]string{runID, "--decision", "bogus", "--project-root", root})
	restoreOut()
	restoreErr()
	if code != 1 {
		t.Fatalf("expected exit 1 for invalid decision, got %d (stdout=%s stderr=%s)", code, stdout.String(), stderr.String())
	}
	if !strings.Contains(stdout.String(), "Status: paused_at_gate") {
		t.Errorf("expected Status: paused_at_gate after invalid decision, got:\n%s", stdout.String())
	}

	// Valid decision via CLI must succeed and complete the workflow.
	stdout, restoreOut = swapStdout(t)
	stderr, restoreErr = swapStderr(t)
	code = runWorkflowResume([]string{runID, "--decision", "approve", "--project-root", root})
	restoreOut()
	restoreErr()
	if code != 0 {
		t.Fatalf("expected exit 0 for valid decision, got %d (stderr=%s)", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "status: completed") {
		t.Errorf("expected completed status in resume output, got:\n%s", stdout.String())
	}
}

func TestWorkflowStatusFormatsMultiDigitExitCode(t *testing.T) {
	root := t.TempDir()
	wfPath := filepath.Join(root, "fail-127.yaml")
	wfYAML := `
name: cli-exit-127
steps:
  - id: missing-cmd
    type: command
    command: "exit 127"
`
	if err := os.WriteFile(wfPath, []byte(wfYAML), 0644); err != nil {
		t.Fatal(err)
	}

	def, err := workflow.ParseWorkflow(wfPath)
	if err != nil {
		t.Fatalf("ParseWorkflow failed: %v", err)
	}
	state, err := workflow.StartWorkflow(root, def, nil, "")
	if err == nil {
		t.Fatal("expected command step exit 127 to fail")
	}
	if state == nil {
		t.Fatal("expected non-nil RunState on command failure")
	}

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := runWorkflowStatus([]string{state.RunID, "--project-root", root})
	restoreOut()
	restoreErr()

	if code != 0 {
		t.Fatalf("runWorkflowStatus exit %d, stderr=%s", code, stderr.String())
	}
	out := stdout.String()
	if !strings.Contains(out, "[exit: 127]") {
		t.Fatalf("expected '[exit: 127]' in status output, got:\n%s", out)
	}
}

func TestWorkflowRunRejectsUnsupportedStepType(t *testing.T) {
	root := t.TempDir()
	wfPath := filepath.Join(root, "unsupported.yaml")
	wfYAML := `
name: unsupported-step-flow
steps:
  - id: bad-prompt
    type: prompt
    prompt: "do something"
`
	if err := os.WriteFile(wfPath, []byte(wfYAML), 0644); err != nil {
		t.Fatal(err)
	}

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := runWorkflowRun([]string{wfPath, "--project-root", root})
	restoreOut()
	restoreErr()

	if code != 1 {
		t.Fatalf("expected exit 1 for unsupported step type, got %d (stdout=%s stderr=%s)", code, stdout.String(), stderr.String())
	}
	if !strings.Contains(stderr.String(), "step type \"prompt\"") {
		t.Errorf("expected error mentioning unsupported step type, got:\n%s", stderr.String())
	}
}
