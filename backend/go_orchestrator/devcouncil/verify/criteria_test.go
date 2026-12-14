package verify_test

// A requirement's verification method used to be validated and then ignored:
// nothing in verify read it, so a criterion verified "by unit_test" was treated
// exactly like one with no method, and a task linked to criteria nobody could
// discharge verified clean. These drive verify.Run with the criteria a task
// links to and check that every method is either discharged by evidence verify
// actually produced, or reported as a blocking gap.

import (
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func criterionInput(method dc.VerificationMethod, required bool, commandExit int, commands ...string) verify.Input {
	return criterionInputWithTargets(method, required, []string{"go test ./..."}, commandExit, commands...)
}

func criterionInputWithTargets(method dc.VerificationMethod, required bool, targets []string, commandExit int, commands ...string) verify.Input {
	return verify.Input{
		Task: &store.Task{
			ID:                     "TASK-AC",
			RequirementIDs:         []string{"REQ-1"},
			AcceptanceCriterionIDs: []string{"AC-1"},
			PlannedFiles:           []dc.PlannedFile{{Path: "src/a.go", AllowedChange: dc.ChangeModify}},
		},
		GateMode:     "enforce",
		ChangedFiles: []string{"src/a.go"},
		DiffContent:  "diff --git a/src/a.go b/src/a.go\n",
		WorkPresent:  true,
		Commands:     commands,
		RunCommand: func(string) verify.CommandOutcome {
			return verify.CommandOutcome{ExitCode: commandExit}
		},
		Requirements: store.LinkedRequirements{Requirements: []dc.Requirement{{
			ID: "REQ-1", Priority: dc.PriorityHigh, Source: dc.SourceUser,
			AcceptanceCriteria: []dc.AcceptanceCriterion{
				{ID: "AC-1", Description: "adds", Method: method, Required: required, TestTargets: targets},
			},
		}}},
	}
}

func gapsOfType(gaps []verify.Gap, gapType string) []verify.Gap {
	var out []verify.Gap
	for _, g := range gaps {
		if g.GapType == gapType {
			out = append(out, g)
		}
	}
	return out
}

func TestEveryVerificationMethodIsDischargedOrBlocks(t *testing.T) {
	for _, method := range dc.VerificationMethods() {
		t.Run(string(method), func(t *testing.T) {
			gaps, meta := verify.Run(context.Background(), criterionInput(method, true, 0, "go test ./..."))
			unsupported := gapsOfType(gaps, "unsupported_verification_method")
			unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
			coarse := gapsOfType(gaps, "coarse_acceptance_proof")

			executor, ok := verify.CriterionExecutor(method)
			if ok && executor == "review_record" {
				// Discharged only by a recorded review: a passing command,
				// and no review, blocks.
				reviewGaps := gapsOfType(gaps, "llm_review_unproven")
				if len(reviewGaps) != 1 || !reviewGaps[0].Blocking || len(coarse) != 0 {
					t.Fatalf("a passing command discharged %s with no review: %+v", method, gaps)
				}
				if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
					t.Errorf("status = %s with no review", status)
				}
				return
			}
			if ok {
				// Discharged by mapped test targets in the attestation, setting
				// VerificationMode to mapped_attestation with no coarse gap.
				if len(unsupported)+len(unproven) != 0 {
					t.Fatalf("a passing mapped target did not discharge %s: %+v", method, gaps)
				}
				if len(coarse) != 0 {
					t.Fatalf("mapped attestation should not emit coarse_acceptance_proof, got %+v", coarse)
				}
				if res := verify.ToMCP("TASK-AC", gaps, meta); res.VerificationMode != "mapped_attestation" {
					t.Errorf("verification_mode = %q, want mapped_attestation", res.VerificationMode)
				}
				if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "verified" {
					t.Errorf("status = %s: %+v", status, gaps)
				}
				return
			}
			// No executor: a blocking gap that names the method, whatever
			// the commands said.
			if len(unsupported) != 1 || !unsupported[0].Blocking {
				t.Fatalf("method %s has no executor and produced no blocking unsupported gap: %+v", method, gaps)
			}
			g := unsupported[0]
			if g.AcceptanceCriterionID == nil || *g.AcceptanceCriterionID != "AC-1" ||
				g.ExpectedVerificationMethod == nil || *g.ExpectedVerificationMethod != string(method) ||
				g.RequirementID == nil || *g.RequirementID != "REQ-1" {
				t.Errorf("gap does not name the criterion, requirement and method: %+v", g)
			}
			for _, mode := range []string{"enforce", "advisory"} {
				if status, _ := verify.StatusFromGaps(gaps, mode); status != "blocked" {
					t.Errorf("%s: an undischargeable criterion verified as %s", mode, status)
				}
			}
		})
	}
}

// manual is the method with no executor today. Pinned by name so the table
// test above cannot pass vacuously by every method having one.
func TestManualHasNoExecutor(t *testing.T) {
	if _, ok := verify.CriterionExecutor(dc.VerifyManual); ok {
		t.Fatal("manual has an executor; update this test with what discharges it")
	}
}

func TestACommandMethodIsUnprovenWhenCommandsFailOrAreAbsent(t *testing.T) {
	for _, method := range []dc.VerificationMethod{dc.VerifyUnitTest, dc.VerifyIntegrationTest, dc.VerifyStaticCheck} {
		for name, in := range map[string]verify.Input{
			"failed":  criterionInput(method, true, 1, "go test ./..."),
			"no-cmds": criterionInput(method, true, 0),
		} {
			gaps, _ := verify.Run(context.Background(), in)
			unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
			if len(unproven) != 1 || !unproven[0].Blocking {
				t.Fatalf("%s/%s: want one blocking acceptance_criteria_unproven, got %+v", method, name, gaps)
			}
			if got := unproven[0].ExpectedVerificationMethod; got == nil || *got != string(method) {
				t.Errorf("%s/%s: expected_verification_method = %v", method, name, got)
			}
			if len(gapsOfType(gaps, "coarse_acceptance_proof")) != 0 {
				t.Errorf("%s/%s: an unproven criterion was also reported as proven", method, name)
			}
		}
	}
}

// required:false is DevCouncil's "nice to have". It is still reported, and it
// does not block.
func TestAnOptionalCriterionIsReportedButDoesNotBlock(t *testing.T) {
	for _, in := range []verify.Input{
		criterionInput(dc.VerifyManual, false, 0, "go test ./..."),
		criterionInput(dc.VerifyUnitTest, false, 1, "go test ./..."),
	} {
		gaps, _ := verify.Run(context.Background(), in)
		found := append(gapsOfType(gaps, "unsupported_verification_method"),
			gapsOfType(gaps, "acceptance_criteria_unproven")...)
		if len(found) != 1 || found[0].Blocking {
			t.Errorf("want one non-blocking criterion gap, got %+v", found)
		}
	}
}

func TestACriterionNoLinkedRequirementDefinesBlocks(t *testing.T) {
	in := criterionInput(dc.VerifyUnitTest, true, 0, "go test ./...")
	in.Task.AcceptanceCriterionIDs = []string{"AC-1", "AC-9"}
	in.Requirements.Missing = []string{"REQ-GONE"}
	gaps, _ := verify.Run(context.Background(), in)
	unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
	if len(unproven) != 1 || !unproven[0].Blocking ||
		unproven[0].AcceptanceCriterionID == nil || *unproven[0].AcceptanceCriterionID != "AC-9" {
		t.Fatalf("want one blocking gap for AC-9, got %+v", unproven)
	}
	if !strings.Contains(strings.Join(unproven[0].Evidence, " "), "REQ-GONE") {
		t.Errorf("evidence should name the linked requirement no row defines: %v", unproven[0].Evidence)
	}
}

func TestUnreadableRequirementsBlockEveryCriterion(t *testing.T) {
	in := criterionInput(dc.VerifyUnitTest, true, 0, "go test ./...")
	in.Requirements = store.LinkedRequirements{}
	in.RequirementsErr = errors.New("store: requirement REQ-1: bad method")
	gaps, _ := verify.Run(context.Background(), in)
	unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
	if len(unproven) != 1 || !unproven[0].Blocking {
		t.Fatalf("want one blocking gap, got %+v", gaps)
	}
	if !strings.Contains(strings.Join(unproven[0].Evidence, " "), "bad method") {
		t.Errorf("evidence should carry the read error: %v", unproven[0].Evidence)
	}
}

// A task that claims no criteria is unaffected: no gaps, and no store read.
func TestATaskWithNoCriteriaGetsNoCriterionGaps(t *testing.T) {
	in := criterionInput(dc.VerifyManual, true, 0, "go test ./...")
	in.Task.AcceptanceCriterionIDs = nil
	gaps, _ := verify.Run(context.Background(), in)
	for _, kind := range []string{"unsupported_verification_method", "acceptance_criteria_unproven", "coarse_acceptance_proof"} {
		if n := len(gapsOfType(gaps, kind)); n != 0 {
			t.Errorf("%d %s gaps for a task with no criteria", n, kind)
		}
	}
}

func TestEmptyTestTargetsBlocksInEnforceMode(t *testing.T) {
	for _, method := range []dc.VerificationMethod{dc.VerifyUnitTest, dc.VerifyIntegrationTest, dc.VerifyStaticCheck} {
		t.Run(string(method), func(t *testing.T) {
			in := criterionInputWithTargets(method, true, nil, 0, "go test ./...")
			gaps, meta := verify.Run(context.Background(), in)
			unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
			if len(unproven) != 1 || !unproven[0].Blocking {
				t.Fatalf("empty test_targets in enforce mode must block: %+v", gaps)
			}
			if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
				t.Errorf("status = %s, want blocked", status)
			}
			if res := verify.ToMCP("TASK-AC", gaps, meta); res.VerificationMode != "coarse" {
				t.Errorf("verification_mode = %q, want coarse", res.VerificationMode)
			}
		})
	}
}

func TestMappedTargetFailingOrUnexecutedBlocks(t *testing.T) {
	for _, method := range []dc.VerificationMethod{dc.VerifyUnitTest, dc.VerifyIntegrationTest, dc.VerifyStaticCheck} {
		t.Run(string(method)+"/unexecuted", func(t *testing.T) {
			in := criterionInputWithTargets(method, true, []string{"pkg/missing_test.go"}, 0, "go test ./pkg/other_test.go")
			gaps, meta := verify.Run(context.Background(), in)
			unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
			if len(unproven) != 1 || !unproven[0].Blocking {
				t.Fatalf("unexecuted mapped target must block: %+v", gaps)
			}
			if !strings.Contains(strings.Join(unproven[0].Evidence, " "), "did not run") {
				t.Errorf("evidence should report unexecuted target: %v", unproven[0].Evidence)
			}
			if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
				t.Errorf("status = %s, want blocked", status)
			}
		})

		t.Run(string(method)+"/failing", func(t *testing.T) {
			in := criterionInputWithTargets(method, true, []string{"TestTargetFail"}, 1, "go test -v ./pkg/a_test.go")
			in.RunCommand = func(string) verify.CommandOutcome {
				return verify.CommandOutcome{
					ExitCode: 1,
					Stdout:   "--- FAIL: TestTargetFail (0.00s)\nFAIL\n",
				}
			}
			gaps, meta := verify.Run(context.Background(), in)
			unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
			if len(unproven) != 1 || !unproven[0].Blocking {
				t.Fatalf("failing mapped target must block: %+v", gaps)
			}
			if !strings.Contains(strings.Join(unproven[0].Evidence, " "), "did not pass") {
				t.Errorf("evidence should report failing target: %v", unproven[0].Evidence)
			}
			if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
				t.Errorf("status = %s, want blocked", status)
			}
		})
	}
}

func TestMappedAttestationRejectsStaleSubjectHash(t *testing.T) {
	logSHA, _, _ := verify.HashTestLogs("PASS", "")
	in := criterionInputWithTargets(dc.VerifyUnitTest, true, []string{"pkg/a_test.go"}, 0, "go test ./pkg/a_test.go")
	in.SubjectHash = "tree-sha256:" + strings.Repeat("a", 64)
	in.TestAttestation = &verify.TestAttestation{
		SchemaVersion: verify.TestAttestationSchemaVersion,
		SubjectHash:   "tree-sha256:" + strings.Repeat("b", 64),
		Targets: []verify.TestTargetAttestation{
			{Target: "pkg/a_test.go", Status: verify.TestTargetPassed, ExitCode: 0, LogSHA256: logSHA},
		},
	}
	gaps, meta := verify.Run(context.Background(), in)
	unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
	if len(unproven) != 1 || !unproven[0].Blocking {
		t.Fatalf("stale subject_hash attestation must block: %+v", gaps)
	}
	if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
		t.Errorf("status = %s, want blocked", status)
	}
}

// A unit_test or integration_test criterion mapped to targets is proved only
// by a test runner. A command that merely names the target, or prints a
// runner's pass line, must not discharge it; static_check keeps accepting
// non-runner commands.
func TestMappedTestCriterionRequiresTestRunnerEvidence(t *testing.T) {
	cases := []struct {
		name    string
		targets []string
		command string
		stdout  string
	}{
		{"path_on_echo", []string{"pkg/x_test.go"}, "echo pkg/x_test.go", ""},
		{"echoed_pass_line", []string{"TestX"}, "echo hi", "--- PASS: TestX (0.00s)\n"},
		{"chained_echo", []string{"TestY"}, "go test -v ./pkg; echo hi", "--- PASS: TestY (0.00s)\n"},
		{"command_target_not_runner", []string{"echo ok"}, "echo ok", ""},
		{"path_before_runner", []string{"pkg/y_test.go"}, "echo pkg/y_test.go; go test ./pkg", ""},
	}
	for _, method := range []dc.VerificationMethod{dc.VerifyUnitTest, dc.VerifyIntegrationTest} {
		for _, tc := range cases {
			t.Run(string(method)+"/"+tc.name, func(t *testing.T) {
				in := criterionInputWithTargets(method, true, tc.targets, 0, tc.command)
				stdout := tc.stdout
				in.RunCommand = func(string) verify.CommandOutcome {
					return verify.CommandOutcome{ExitCode: 0, Stdout: stdout}
				}
				gaps, meta := verify.Run(context.Background(), in)
				unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
				if len(unproven) != 1 || !unproven[0].Blocking {
					t.Fatalf("%s discharged %s without a test runner: %+v", tc.command, method, gaps)
				}
				if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
					t.Errorf("status = %s, want blocked", status)
				}
			})
		}
	}
	t.Run("static_check/path_on_non_runner", func(t *testing.T) {
		in := criterionInputWithTargets(dc.VerifyStaticCheck, true, []string{"pkg/x.go"}, 0, "gofmt -l pkg/x.go")
		gaps, _ := verify.Run(context.Background(), in)
		if unproven := gapsOfType(gaps, "acceptance_criteria_unproven"); len(unproven) != 0 {
			t.Fatalf("static_check must still accept a passing non-runner command: %+v", unproven)
		}
	})
}

// A criterion mapped to a test file is not proved by a run that selected only
// some of that file's tests.
func TestMappedFileTargetNotProvedByFilteredRun(t *testing.T) {
	run := func(command, stdout string) []verify.Gap {
		in := criterionInputWithTargets(dc.VerifyUnitTest, true, []string{"tests/test_a.py"}, 0, command)
		in.RunCommand = func(string) verify.CommandOutcome {
			return verify.CommandOutcome{ExitCode: 0, Stdout: stdout, OutputCaptured: true}
		}
		gaps, _ := verify.Run(context.Background(), in)
		return gapsOfType(gaps, "acceptance_criteria_unproven")
	}
	if unproven := run("pytest -v tests/test_a.py", "tests/test_a.py::test_smoke PASSED\n==== 1 passed in 0.01s ====\n"); len(unproven) != 0 {
		t.Fatalf("an unfiltered passing run must prove the file: %+v", unproven)
	}
	unproven := run("pytest -v tests/test_a.py -k smoke", "tests/test_a.py::test_smoke PASSED\n==== 1 passed, 1 deselected in 0.01s ====\n")
	if len(unproven) != 1 || !unproven[0].Blocking {
		t.Fatalf("a -k filtered run proved the whole file: %+v", unproven)
	}
}

// A criterion mapped to a test file is not proved by a run in which every
// test of that file was skipped.
func TestMappedFileTargetNotProvedByAllSkippedFile(t *testing.T) {
	in := criterionInputWithTargets(dc.VerifyUnitTest, true, []string{"tests/test_b.py"}, 0, "pytest -v tests/test_a.py tests/test_b.py")
	in.RunCommand = func(string) verify.CommandOutcome {
		return verify.CommandOutcome{
			ExitCode:       0,
			Stdout:         "tests/test_a.py::test_one PASSED\ntests/test_b.py::test_two SKIPPED\n==== 1 passed, 1 skipped in 0.01s ====\n",
			OutputCaptured: true,
		}
	}
	gaps, _ := verify.Run(context.Background(), in)
	if unproven := gapsOfType(gaps, "acceptance_criteria_unproven"); len(unproven) != 1 || !unproven[0].Blocking {
		t.Fatalf("an all-skipped file proved its mapped criterion: %+v", gaps)
	}
}

// An attestation captured from this run's commands binds mapped test targets
// to the content those commands saw. When the content is named again after
// the commands and differs, could not be named, or was never named before
// them, mapped criteria are not discharged.
func TestMappedTargetsRequireUnchangedSubjectAfterCommands(t *testing.T) {
	before := "tree-sha256:" + strings.Repeat("a", 64)
	after := "tree-sha256:" + strings.Repeat("b", 64)
	run := func(subject string, recheck func() (string, error)) []verify.Gap {
		in := criterionInputWithTargets(dc.VerifyUnitTest, true, []string{"go test ./..."}, 0, "go test ./...")
		in.SubjectHash = subject
		in.SubjectRecheck = recheck
		gaps, _ := verify.Run(context.Background(), in)
		return gapsOfType(gaps, "acceptance_criteria_unproven")
	}
	if unproven := run(before, func() (string, error) { return before, nil }); len(unproven) != 0 {
		t.Fatalf("an unchanged subject must keep the mapped result: %+v", unproven)
	}
	for name, tc := range map[string]struct {
		subject string
		recheck func() (string, error)
		want    string
	}{
		"changed":     {before, func() (string, error) { return after, nil }, "changed"},
		"recheck_err": {before, func() (string, error) { return "", errors.New("index locked") }, "index locked"},
		"never_named": {"", func() (string, error) { return before, nil }, "could not be named"},
	} {
		t.Run(name, func(t *testing.T) {
			unproven := run(tc.subject, tc.recheck)
			if len(unproven) != 1 || !unproven[0].Blocking {
				t.Fatalf("mapped criterion discharged: %+v", unproven)
			}
			if ev := strings.Join(unproven[0].Evidence, " "); !strings.Contains(ev, tc.want) {
				t.Fatalf("evidence %q does not mention %q", ev, tc.want)
			}
		})
	}
}
