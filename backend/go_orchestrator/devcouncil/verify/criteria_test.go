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

func evidenceSchemaPtr(v int) *int { return &v }

func passedEvidenceFor(ids ...string) *dcverify.EvidenceCheckResponse {
	criteria := make([]dcverify.EvidenceCriterionResult, 0, len(ids))
	for _, id := range ids {
		criteria = append(criteria, dcverify.EvidenceCriterionResult{
			ID:       id,
			Required: true,
			Verdict:  dcverify.EvidenceVerdictPassed,
			Reason:   "matched",
		})
	}
	return &dcverify.EvidenceCheckResponse{
		OK:                    true,
		EvidenceSchemaVersion: evidenceSchemaPtr(dcverify.EvidenceSchemaVersion),
		Verdict:               dcverify.EvidenceVerdictPassed,
		ContractSHA256:        strings.Repeat("a", 64),
		BundleSHA256:          strings.Repeat("b", 64),
		RunID:                 "run-1",
		Criteria:              criteria,
	}
}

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
			if ok && executor == "evidence_bundle" {
				// Without an evidence bundle (and without explicit coarse fallback),
				// a passing command alone must NOT discharge automated criteria.
				if len(unproven) != 1 || !unproven[0].Blocking || len(coarse) != 0 {
					t.Fatalf("a passing command discharged %s without evidence: %+v", method, gaps)
				}
				if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
					t.Errorf("status = %s without evidence bundle", status)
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
	in.EvidenceReport = passedEvidenceFor("AC-1")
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

func TestEvidenceBundleDischargesAutomatedCriteriaAndSetsEvidenceMode(t *testing.T) {
	for _, method := range []dc.VerificationMethod{dc.VerifyUnitTest, dc.VerifyIntegrationTest, dc.VerifyStaticCheck} {
		t.Run(string(method), func(t *testing.T) {
			in := criterionInput(method, true, 0, "go test ./...")
			in.EvidenceReport = passedEvidenceFor("AC-1")

			gaps, meta := verify.Run(context.Background(), in)
			if status, passed := verify.StatusFromGaps(gaps, meta.GateMode); status != "verified" || !passed {
				t.Fatalf("status=%s passed=%v, want verified; gaps=%+v", status, passed, gaps)
			}
			if meta.VerificationMode != "evidence" {
				t.Errorf("VerificationMode = %q, want %q", meta.VerificationMode, "evidence")
			}
			if coarse := gapsOfType(gaps, "coarse_acceptance_proof"); len(coarse) != 0 {
				t.Errorf("expected no coarse_acceptance_proof when discharged by evidence, got %+v", coarse)
			}
			if unproven := gapsOfType(gaps, "acceptance_criteria_unproven"); len(unproven) != 0 {
				t.Errorf("expected no acceptance_criteria_unproven, got %+v", unproven)
			}
		})
	}
}

func TestEvidenceBundleFailedIncompleteOrMissingCriterionBlocks(t *testing.T) {
	cases := []struct {
		name   string
		report *dcverify.EvidenceCheckResponse
		err    error
	}{
		{
			name: "criterion_failed",
			report: &dcverify.EvidenceCheckResponse{
				OK: true, EvidenceSchemaVersion: evidenceSchemaPtr(1), Verdict: dcverify.EvidenceVerdictFailed,
				ContractSHA256: strings.Repeat("a", 64), BundleSHA256: strings.Repeat("b", 64), RunID: "run-1",
				Criteria: []dcverify.EvidenceCriterionResult{{ID: "AC-1", Required: true, Verdict: dcverify.EvidenceVerdictFailed, Reason: "predicate_failed"}},
			},
		},
		{
			name: "criterion_incomplete",
			report: &dcverify.EvidenceCheckResponse{
				OK: true, EvidenceSchemaVersion: evidenceSchemaPtr(1), Verdict: dcverify.EvidenceVerdictIncomplete,
				ContractSHA256: strings.Repeat("a", 64), BundleSHA256: strings.Repeat("b", 64), RunID: "run-1",
				Criteria: []dcverify.EvidenceCriterionResult{{ID: "AC-1", Required: true, Verdict: dcverify.EvidenceVerdictIncomplete, Reason: "missing_fact"}},
			},
		},
		{
			name: "criterion_missing_from_bundle",
			report: &dcverify.EvidenceCheckResponse{
				OK: true, EvidenceSchemaVersion: evidenceSchemaPtr(1), Verdict: dcverify.EvidenceVerdictPassed,
				ContractSHA256: strings.Repeat("a", 64), BundleSHA256: strings.Repeat("b", 64), RunID: "run-1",
				Criteria: []dcverify.EvidenceCriterionResult{{ID: "OTHER-AC", Required: true, Verdict: dcverify.EvidenceVerdictPassed}},
			},
		},
		{
			name: "bundle_incomplete_even_if_criterion_passed",
			report: &dcverify.EvidenceCheckResponse{
				OK: true, EvidenceSchemaVersion: evidenceSchemaPtr(1), Verdict: dcverify.EvidenceVerdictIncomplete,
				ContractSHA256: strings.Repeat("a", 64), BundleSHA256: strings.Repeat("b", 64), RunID: "run-1",
				Criteria: []dcverify.EvidenceCriterionResult{{ID: "AC-1", Required: true, Verdict: dcverify.EvidenceVerdictPassed}},
				Issues:   []dcverify.EvidenceIssue{{Code: "journal_incomplete", Verdict: dcverify.EvidenceVerdictIncomplete}},
			},
		},
		{
			name: "evidence_check_error",
			err:  errors.New("dcverify evidence-check exited 2"),
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			in := criterionInput(dc.VerifyUnitTest, true, 0, "go test ./...")
			in.EvidenceReport = tc.report
			in.EvidenceErr = tc.err

			gaps, meta := verify.Run(context.Background(), in)
			unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
			if len(unproven) != 1 || !unproven[0].Blocking {
				t.Fatalf("want one blocking acceptance_criteria_unproven, got %+v", gaps)
			}
			if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
				t.Errorf("status = %s, want blocked", status)
			}
			if meta.VerificationMode == "evidence" {
				t.Errorf("VerificationMode must not be evidence when criterion failed to discharge")
			}
		})
	}
}

func TestExplicitCoarseFallbackDischargesWithCoarseModeAndGap(t *testing.T) {
	in := criterionInput(dc.VerifyUnitTest, true, 0, "go test ./...")
	in.AllowCoarseFallback = true

	gaps, meta := verify.Run(context.Background(), in)
	if status, passed := verify.StatusFromGaps(gaps, meta.GateMode); status != "verified" || !passed {
		t.Fatalf("status=%s passed=%v, want verified; gaps=%+v", status, passed, gaps)
	}
	if meta.VerificationMode != "coarse" {
		t.Errorf("VerificationMode = %q, want coarse", meta.VerificationMode)
	}
	coarse := gapsOfType(gaps, "coarse_acceptance_proof")
	if len(coarse) != 1 || coarse[0].Blocking {
		t.Fatalf("want one non-blocking coarse_acceptance_proof, got %+v", coarse)
	}
}

func TestVerifyRunInvokesRealDCVerifyEvidenceCheck(t *testing.T) {
	dir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatalf("EvalSymlinks(TempDir): %v", err)
	}
	contractPath := filepath.Join(dir, "contract.json")
	bundlePath := filepath.Join(dir, "bundle.json")
	contractBytes := []byte(`{"schema_version":1,"id":"task-ac","criteria":[{"id":"AC-1","fact":"tests.unit","required":true,"predicate":{"op":"equals","value":"passed"}}]}`)
	if err := os.WriteFile(contractPath, contractBytes, 0o600); err != nil {
		t.Fatal(err)
	}
	contractSHA := dcverify.SHA256Hex(contractBytes)
	capSHA := strings.Repeat("2", 64)
	bundleBytes := []byte(`{"schema_version":1,"run_id":"run-ac-1","session_id":"sess-1","epoch":1,"contract_sha256":"` + contractSHA + `","capability_sha256":"` + capSHA + `","outcome":{"id":"ok","kind":"success"},"journal_complete":true,"degraded":[],"actions":[{"id":"act-1","sequence":1,"disposition":"succeeded"}],"observations":[{"sequence":2,"run_id":"run-ac-1","session_id":"sess-1","epoch":1,"after_action_id":"act-1","facts":{"tests.unit":"passed"},"artifact_ids":[]}],"artifacts":[],"interventions":[],"human_actions":[],"recoveries":[],"locator_hits":[]}`)
	if err := os.WriteFile(bundlePath, bundleBytes, 0o600); err != nil {
		t.Fatal(err)
	}

	in := criterionInput(dc.VerifyUnitTest, true, 0, "go test ./...")
	in.Rigor = dcverify.New(testsupport.DCVerify(t), dir)
	in.Evidence = &verify.EvidenceBundle{
		ContractPath:             contractPath,
		BundlePath:               bundlePath,
		ArtifactsRoot:            dir,
		ExpectedContractSHA256:   contractSHA,
		ExpectedCapabilitySHA256: capSHA,
		ExpectedRunID:            "run-ac-1",
		ExpectedSessionID:        "sess-1",
		ExpectedEpoch:            1,
	}

	gaps, meta := verify.Run(context.Background(), in)
	if status, passed := verify.StatusFromGaps(gaps, meta.GateMode); status != "verified" || !passed {
		t.Fatalf("status=%s passed=%v, want verified; gaps=%+v", status, passed, gaps)
	}
	if meta.VerificationMode != "evidence" {
		t.Errorf("VerificationMode = %q, want evidence", meta.VerificationMode)
	}
	if coarse := gapsOfType(gaps, "coarse_acceptance_proof"); len(coarse) != 0 {
		t.Errorf("expected no coarse_acceptance_proof, got %+v", coarse)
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
