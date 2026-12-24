package verify_test

// A requirement's verification method used to be validated and then ignored:
// nothing in verify read it, so a criterion verified "by unit_test" was treated
// exactly like one with no method, and a task linked to criteria nobody could
// discharge verified clean. These drive verify.Run with the criteria a task
// links to and check that every method is either discharged by evidence verify
// actually produced, or reported as a blocking gap.

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func criterionInput(method dc.VerificationMethod, required bool, commandExit int, commands ...string) verify.Input {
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
				{ID: "AC-1", Description: "adds", Method: method, Required: required},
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
				// Discharged by the passing command, and labelled as the
				// task-level proof it is.
				if len(unsupported)+len(unproven) != 0 {
					t.Fatalf("a passing command did not discharge %s: %+v", method, gaps)
				}
				if len(coarse) != 1 || coarse[0].Blocking {
					t.Fatalf("want one non-blocking coarse_acceptance_proof, got %+v", coarse)
				}
				if meta.VerificationMode != "coarse" {
					t.Errorf("verification_mode = %q with no bundle", meta.VerificationMode)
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

// automatedMethods are the methods an evidence bundle can prove.
var automatedMethods = []dc.VerificationMethod{dc.VerifyUnitTest, dc.VerifyIntegrationTest, dc.VerifyStaticCheck}

func evidenceReport(verdict string, criteria ...dcverify.EvidenceCriterionResult) *dcverify.EvidenceCheckResponse {
	version := dcverify.EvidenceSchemaVersion
	return &dcverify.EvidenceCheckResponse{
		OK: true, EvidenceSchemaVersion: &version, Verdict: verdict, RunID: "run-1", Criteria: criteria,
	}
}

func evidenceCriterion(id, verdict, reason string) dcverify.EvidenceCriterionResult {
	return dcverify.EvidenceCriterionResult{ID: id, Required: true, Verdict: verdict, Reason: reason}
}

func TestABundleProvesEachAutomatedCriterion(t *testing.T) {
	for _, method := range automatedMethods {
		t.Run(string(method), func(t *testing.T) {
			in := criterionInput(method, true, 0, "go test ./...")
			in.EvidenceReport = evidenceReport(dcverify.EvidenceVerdictPassed,
				evidenceCriterion("AC-1", dcverify.EvidenceVerdictPassed, "matched"))
			gaps, meta := verify.Run(context.Background(), in)
			if status, passed := verify.StatusFromGaps(gaps, meta.GateMode); status != "verified" || !passed {
				t.Fatalf("status=%s passed=%v: %+v", status, passed, gaps)
			}
			if meta.VerificationMode != "evidence" {
				t.Errorf("verification_mode = %q, want evidence", meta.VerificationMode)
			}
			if n := len(gapsOfType(gaps, "coarse_acceptance_proof")); n != 0 {
				t.Errorf("a criterion proved on its own was also reported as coarse: %+v", gaps)
			}
		})
	}
}

// The commands pass in every case, so each would be discharged without the
// bundle. Asking for the bundle means they no longer stand in for it.
func TestPassingCommandsDoNotStandInForABundleThatDoesNotProve(t *testing.T) {
	passed, failed, incomplete := dcverify.EvidenceVerdictPassed, dcverify.EvidenceVerdictFailed, dcverify.EvidenceVerdictIncomplete
	incompleteBundle := evidenceReport(incomplete, evidenceCriterion("AC-1", passed, "matched"))
	incompleteBundle.Issues = []dcverify.EvidenceIssue{{Code: "journal_incomplete", Verdict: incomplete}}
	for name, tc := range map[string]struct {
		report *dcverify.EvidenceCheckResponse
		bundle *verify.EvidenceBundle
		err    error
		want   string
	}{
		"criterion failed":     {report: evidenceReport(failed, evidenceCriterion("AC-1", failed, "predicate_failed")), want: "predicate_failed"},
		"criterion incomplete": {report: evidenceReport(incomplete, evidenceCriterion("AC-1", incomplete, "missing_fact")), want: "missing_fact"},
		// An optional contract criterion does not fail its bundle, but the
		// task's own criterion is still unproven.
		"criterion failed, bundle passed": {report: evidenceReport(passed, evidenceCriterion("AC-1", failed, "predicate_failed")), want: "criterion verdict: failed"},
		"criterion not in contract":       {report: evidenceReport(passed, evidenceCriterion("OTHER", passed, "matched")), want: "no criterion AC-1"},
		"bundle incomplete":               {report: incompleteBundle, want: "journal_incomplete"},
		"check failed":                    {err: errors.New("dcverify exited 2"), want: "dcverify exited 2"},
		// Rigor is nil: the check that was asked for has nothing to run it.
		"no dcverify": {bundle: &verify.EvidenceBundle{}, want: dcverify.ErrNoBinary.Error()},
	} {
		for _, method := range automatedMethods {
			t.Run(name+"/"+string(method), func(t *testing.T) {
				in := criterionInput(method, true, 0, "go test ./...")
				in.EvidenceReport, in.EvidenceErr, in.Evidence = tc.report, tc.err, tc.bundle
				gaps, meta := verify.Run(context.Background(), in)
				unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
				if len(unproven) != 1 || !unproven[0].Blocking {
					t.Fatalf("want one blocking acceptance_criteria_unproven, got %+v", gaps)
				}
				if got := strings.Join(unproven[0].Evidence, "\n"); !strings.Contains(got, tc.want) {
					t.Errorf("evidence %q does not say %q", got, tc.want)
				}
				if len(gapsOfType(gaps, "coarse_acceptance_proof")) != 0 {
					t.Errorf("the commands discharged the criterion: %+v", gaps)
				}
				if meta.VerificationMode != "coarse" {
					t.Errorf("verification_mode = %q for an unproven criterion", meta.VerificationMode)
				}
			})
		}
	}
}

// The bundle, its contract and every expected value come from whoever runs
// verify. A passing one must not discharge what the commands alone would not:
// without it both of these runs block, and with it they still do.
func TestAPassingBundleDoesNotStandInForTheCommands(t *testing.T) {
	passing := func() *dcverify.EvidenceCheckResponse {
		return evidenceReport(dcverify.EvidenceVerdictPassed,
			evidenceCriterion("AC-1", dcverify.EvidenceVerdictPassed, "matched"))
	}
	for name, tc := range map[string]struct {
		method   dc.VerificationMethod
		commands []string
		want     string
	}{
		"unit_test, only true":        {dc.VerifyUnitTest, []string{"true"}, "no attested test-runner command ran"},
		"integration_test, only true": {dc.VerifyIntegrationTest, []string{"true"}, "no attested test-runner command ran"},
		"unit_test, no commands":      {dc.VerifyUnitTest, nil, "no expected_tests or allowed_commands"},
		"static_check, no commands":   {dc.VerifyStaticCheck, nil, "no expected_tests or allowed_commands"},
	} {
		t.Run(name, func(t *testing.T) {
			without := criterionInput(tc.method, true, 0, tc.commands...)
			baseline, _ := verify.Run(context.Background(), without)
			if status, _ := verify.StatusFromGaps(baseline, "enforce"); status != "blocked" {
				t.Fatalf("without a bundle status=%s, want blocked: %+v", status, baseline)
			}

			in := criterionInput(tc.method, true, 0, tc.commands...)
			in.EvidenceReport = passing()
			gaps, meta := verify.Run(context.Background(), in)
			if status, passed := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" || passed {
				t.Fatalf("a passing bundle gave status=%s passed=%v: %+v", status, passed, gaps)
			}
			unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
			if len(unproven) != 1 || !unproven[0].Blocking {
				t.Fatalf("want one blocking acceptance_criteria_unproven, got %+v", gaps)
			}
			if got := strings.Join(unproven[0].Evidence, "\n"); !strings.Contains(got, tc.want) {
				t.Errorf("evidence %q does not say %q", got, tc.want)
			}
			if meta.VerificationMode != "coarse" {
				t.Errorf("verification_mode = %q for an unproven criterion", meta.VerificationMode)
			}
		})
	}
}

// A bundle the task has no criterion for proves nothing. The run says so
// rather than reading as one the bundle backed.
func TestABundleNothingConsumesDegradesTheRun(t *testing.T) {
	for name, claimed := range map[string][]string{"no criteria": nil, "only manual": {"AC-1"}} {
		t.Run(name, func(t *testing.T) {
			in := criterionInput(dc.VerifyManual, false, 0, "go test ./...")
			in.Task.AcceptanceCriterionIDs = claimed
			in.EvidenceErr = errors.New("dcverify exited 2")
			_, meta := verify.Run(context.Background(), in)
			found := false
			for _, r := range meta.DegradedReasons {
				if strings.Contains(r, "an evidence bundle was supplied") && strings.Contains(r, "dcverify exited 2") {
					found = true
				}
			}
			if !found {
				t.Errorf("degraded reasons do not name the unused bundle: %q", meta.DegradedReasons)
			}

			in = criterionInput(dc.VerifyManual, false, 0, "go test ./...")
			in.Task.AcceptanceCriterionIDs = claimed
			_, meta = verify.Run(context.Background(), in)
			for _, r := range meta.DegradedReasons {
				if strings.Contains(r, "evidence bundle") {
					t.Errorf("a run without a bundle names one: %q", r)
				}
			}
		})
	}
}

func TestABundleDoesNotHideAFailingCommand(t *testing.T) {
	in := criterionInput(dc.VerifyUnitTest, true, 1, "go test ./...")
	in.EvidenceReport = evidenceReport(dcverify.EvidenceVerdictPassed,
		evidenceCriterion("AC-1", dcverify.EvidenceVerdictPassed, "matched"))
	gaps, meta := verify.Run(context.Background(), in)
	if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
		t.Errorf("status = %s with a failing command: %+v", status, gaps)
	}
}

// A bundle proves what a run observed. It is not a review, and it is not a
// definition for a criterion no requirement has.
func TestABundleProvesOnlyAutomatedDefinedCriteria(t *testing.T) {
	report := evidenceReport(dcverify.EvidenceVerdictPassed,
		evidenceCriterion("AC-1", dcverify.EvidenceVerdictPassed, "matched"),
		evidenceCriterion("AC-9", dcverify.EvidenceVerdictPassed, "matched"))
	for method, gapType := range map[dc.VerificationMethod]string{
		dc.VerifyLLMReview: "llm_review_unproven",
		dc.VerifyManual:    "unsupported_verification_method",
	} {
		in := criterionInput(method, true, 0, "go test ./...")
		in.EvidenceReport = report
		gaps, meta := verify.Run(context.Background(), in)
		if got := gapsOfType(gaps, gapType); len(got) != 1 || !got[0].Blocking {
			t.Errorf("%s: want one blocking %s, got %+v", method, gapType, gaps)
		}
		if meta.VerificationMode != "coarse" {
			t.Errorf("%s: verification_mode = %q with nothing proved by the bundle", method, meta.VerificationMode)
		}
	}

	in := criterionInput(dc.VerifyUnitTest, true, 0, "go test ./...")
	in.Task.AcceptanceCriterionIDs = []string{"AC-1", "AC-9"}
	in.EvidenceReport = report
	gaps, meta := verify.Run(context.Background(), in)
	unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
	if len(unproven) != 1 || *unproven[0].AcceptanceCriterionID != "AC-9" || !unproven[0].Blocking {
		t.Fatalf("want one blocking gap for AC-9, got %+v", unproven)
	}
	if meta.VerificationMode != "coarse" {
		t.Errorf("verification_mode = %q with AC-9 unproven", meta.VerificationMode)
	}
}

func TestRunChecksTheBundleWithDCVerify(t *testing.T) {
	// dcverify refuses a symlinked path, and macOS temp directories are one.
	dir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	contract := []byte(`{"schema_version":1,"id":"task-ac","criteria":[{"id":"AC-1","fact":"tests.unit","required":true,"predicate":{"op":"equals","value":"passed"}}]}`)
	sum := sha256.Sum256(contract)
	contractSHA, capabilitySHA := hex.EncodeToString(sum[:]), strings.Repeat("2", 64)
	contractPath, bundlePath := filepath.Join(dir, "contract.json"), filepath.Join(dir, "bundle.json")
	write := func(path string, body []byte) {
		t.Helper()
		if err := os.WriteFile(path, body, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	write(contractPath, contract)
	client := dcverify.New(testsupport.DCVerify(t), dir)

	run := func(result, runID string) ([]verify.Gap, string) {
		t.Helper()
		write(bundlePath, []byte(`{"schema_version":1,"run_id":"run-1","session_id":"sess-1","epoch":1,"contract_sha256":"`+contractSHA+
			`","capability_sha256":"`+capabilitySHA+`","outcome":{"id":"ok","kind":"success"},"journal_complete":true,"degraded":[],`+
			`"actions":[{"id":"act-1","sequence":1,"disposition":"succeeded"}],`+
			`"observations":[{"sequence":2,"run_id":"run-1","session_id":"sess-1","epoch":1,"after_action_id":"act-1","facts":{"tests.unit":"`+result+`"},"artifact_ids":[]}],`+
			`"artifacts":[],"interventions":[],"human_actions":[],"recoveries":[],"locator_hits":[]}`))
		in := criterionInput(dc.VerifyUnitTest, true, 0, "go test ./...")
		in.Rigor = client
		in.Evidence = &verify.EvidenceBundle{
			ContractPath: contractPath, BundlePath: bundlePath, ArtifactsRoot: dir,
			ExpectedContractSHA256: contractSHA, ExpectedCapabilitySHA256: capabilitySHA,
			ExpectedRunID: runID, ExpectedSessionID: "sess-1", ExpectedEpoch: 1,
		}
		gaps, meta := verify.Run(context.Background(), in)
		return gapsOfType(gaps, "acceptance_criteria_unproven"), meta.VerificationMode
	}

	if unproven, mode := run("passed", "run-1"); len(unproven) != 0 || mode != "evidence" {
		t.Fatalf("mode=%s unproven=%+v", mode, unproven)
	}
	if unproven, mode := run("failed", "run-1"); len(unproven) != 1 || mode != "coarse" {
		t.Errorf("a failed fact: mode=%s unproven=%+v", mode, unproven)
	}
	if unproven, mode := run("passed", "run-2"); len(unproven) != 1 || mode != "coarse" {
		t.Errorf("a bundle from another run: mode=%s unproven=%+v", mode, unproven)
	}
}

// Criterion ids repeat across tasks, so one task's bundle must not be applied
// to every ready task. No ready task exits 1; this is refused before that read.
func TestABundleWithoutATaskIsAUsageError(t *testing.T) {
	code := verify.RunCLIWithOptions(context.Background(), t.TempDir(), emptyStore(t), "",
		verify.GateState{Mode: "enforce"}, "", "", true, verify.VerifyOptions{Evidence: &verify.EvidenceBundle{}})
	if code != 2 {
		t.Errorf("exit %d, want 2", code)
	}
}
