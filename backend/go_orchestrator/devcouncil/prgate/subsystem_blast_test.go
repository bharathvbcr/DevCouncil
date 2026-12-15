package prgate

import (
	"errors"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func TestQualifyBlastOutputsDeterministicSubsystemsAndLayers(t *testing.T) {
	m, err := repomap.FromArchitecture(&devmap.ArchitectureReport{
		GenerationID: 4,
		Subsystems: []devmap.ArchitectureSubsystem{
			{SubsystemID: "backend/verify", Layer: "verification", FileCount: 1},
			{SubsystemID: "backend/policy", Layer: "policy", FileCount: 1},
		},
	})
	if err != nil {
		t.Fatalf("repomap.FromArchitecture: %v", err)
	}

	b := &devmap.Blast{
		Change:   testBase + ".." + testHead,
		Complete: true,
		ChangedFiles: []devmap.BlastChangedFile{
			{Path: "backend/verify/a.go", Status: "modified"},
			{Path: "backend/policy/b.go", Status: "modified"},
		},
		Seeds: []devmap.BlastSeed{
			{FilePath: "backend/verify/a.go", QualifiedName: "SECRET_SEED_SYM", StartLine: 1, EndLine: 5},
		},
		Impacted: []devmap.BlastImpact{
			{Distance: 1, FilePath: "backend/policy/b.go", QualifiedName: "SECRET_IMPACTED_SYM"},
		},
		Tests:        []devmap.BlastTest{},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable:  []devmap.BlastUnavailable{},
	}

	q := QualifyBlastWithMap(b, nil, testHead, m)
	if q.Error || !q.Available {
		t.Fatalf("QualifyBlastWithMap failed: %+v", q)
	}
	if len(q.AffectedSubsystems) != 2 {
		t.Fatalf("AffectedSubsystems = %+v, want 2 entries", q.AffectedSubsystems)
	}
	if q.AffectedSubsystems[0].Subsystem != "backend/policy" || q.AffectedSubsystems[0].Layer != "policy" || q.AffectedSubsystems[0].Impacted != 1 {
		t.Fatalf("subsystem[0] = %+v, want backend/policy (policy, impacted=1)", q.AffectedSubsystems[0])
	}
	if q.AffectedSubsystems[1].Subsystem != "backend/verify" || q.AffectedSubsystems[1].Layer != "verification" || q.AffectedSubsystems[1].Seeds != 1 {
		t.Fatalf("subsystem[1] = %+v, want backend/verify (verification, seeds=1)", q.AffectedSubsystems[1])
	}
	if len(q.AffectedLayers) != 2 || q.AffectedLayers[0] != "policy" || q.AffectedLayers[1] != "verification" {
		t.Fatalf("AffectedLayers = %v, want [policy verification]", q.AffectedLayers)
	}

	rng := cleanRange()
	rng.ChangedFiles = []string{"backend/policy/b.go", "backend/verify/a.go"}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b, RepoMap: m,
	})
	md := RenderMarkdown(rep)
	if !strings.Contains(md, "#### Affected Subsystems") || !strings.Contains(md, "`backend/policy`") || !strings.Contains(md, "`verification`") {
		t.Fatalf("expected Affected Subsystems table in markdown:\n%s", md)
	}
	if strings.Contains(md, "SECRET_SEED_SYM") || strings.Contains(md, "SECRET_IMPACTED_SYM") {
		t.Fatalf("symbol name leaked into markdown:\n%s", md)
	}
}

func TestArchitectureDriftFixedPrivacySafeMessage(t *testing.T) {
	msg := FixedGapMessage("architecture_drift")
	if msg == "Verification finding detected." || !strings.Contains(strings.ToLower(msg), "cone") {
		t.Fatalf("FixedGapMessage(architecture_drift) = %q, want dedicated cone drift message", msg)
	}

	rng := cleanRange()
	file := "pkg/a.go"
	rng.Gaps = []verify.Gap{{
		ID:          "GAP-DRIFT-1",
		Severity:    "medium",
		GapType:     "architecture_drift",
		Description: "PRIVATE_SYMBOL_NAME_MUST_NOT_LEAK",
		File:        &file,
		Blocking:    false,
	}}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: cleanBlast(),
	})
	if rep.Outcome != OutcomeSuccess || rep.Summary.AdvisoryFindings != 1 {
		t.Fatalf("advisory drift report = outcome=%q advisory=%d", rep.Outcome, rep.Summary.AdvisoryFindings)
	}
	if rep.Findings[0].Message != msg {
		t.Fatalf("finding message = %q, want %q", rep.Findings[0].Message, msg)
	}

	md := RenderMarkdown(rep)
	sarifBytes, err := RenderSARIF(rep)
	if err != nil {
		t.Fatalf("RenderSARIF: %v", err)
	}
	sarif := string(sarifBytes)
	if !strings.Contains(md, msg) || !strings.Contains(sarif, msg) {
		t.Fatalf("expected fixed architecture_drift message in markdown and SARIF")
	}
	if strings.Contains(md, "PRIVATE_SYMBOL_NAME_MUST_NOT_LEAK") || strings.Contains(sarif, "PRIVATE_SYMBOL_NAME_MUST_NOT_LEAK") {
		t.Fatalf("raw gap description leaked into markdown or SARIF")
	}
}

func TestPRGateBlocksBoundaryViolationsAndDegradesWhenDevMapUnavailable(t *testing.T) {
	rng := cleanRange()
	rep := Evaluate(EvalInput{
		Mode:              "enforce",
		BaseSHA:           testBase,
		HeadSHA:           testHead,
		MergeBaseSHA:      testBase,
		Range:             rng,
		Blast:             cleanBlast(),
		EnforceBoundaries: true,
		ArchCheck: &devmap.ArchCheckReport{
			Available:            true,
			Passed:               false,
			SubsystemCyclesTotal: 2,
			BudgetExceeded:       true,
			BoundaryViolations: []devmap.BoundaryViolation{
				{
					RuleFrom: "policy/*",
					RuleTo:   "storage/*",
					Action:   "deny",
					Reason:   "PRIVATE_REASON_MUST_NOT_LEAK",
					Edge: devmap.SubsystemEdge{
						SourceSubsystem: "policy/core",
						TargetSubsystem: "storage/db",
						SourceFile:      "policy/core/gate.go",
						TargetFile:      "storage/db/conn.go",
						SourceSymbol:    "SECRET_SYM_A",
						TargetSymbol:    "SECRET_SYM_B",
						EdgeKind:        "calls",
					},
				},
			},
			BoundaryViolationsTotal: 1,
		},
	})
	if rep.Outcome != OutcomeFailure || rep.ExitCode != ExitFail {
		t.Fatalf("expected failure on boundary violation, got outcome=%q exit=%d", rep.Outcome, rep.ExitCode)
	}
	if rep.Summary.BlockingFindings != 2 {
		t.Fatalf("BlockingFindings = %d, want 2 (boundary violation + cycle budget)", rep.Summary.BlockingFindings)
	}
	md := RenderMarkdown(rep)
	if strings.Contains(md, "SECRET_SYM_A") || strings.Contains(md, "PRIVATE_REASON_MUST_NOT_LEAK") {
		t.Fatalf("private symbol or reason leaked into markdown:\n%s", md)
	}

	// Unavailable architecture or arch-check fails closed into OutcomeError.
	repDegraded := Evaluate(EvalInput{
		Mode:            "enforce",
		BaseSHA:         testBase,
		HeadSHA:         testHead,
		MergeBaseSHA:    testBase,
		Range:           rng,
		Blast:           cleanBlast(),
		ArchitectureErr: errors.New("devmap architecture unavailable"),
		ArchCheckErr:    errors.New("devmap arch-check unavailable"),
	})
	if repDegraded.Outcome != OutcomeError || repDegraded.ExitCode != ExitError {
		t.Fatalf("expected degraded error when devmap unavailable, got outcome=%q exit=%d", repDegraded.Outcome, repDegraded.ExitCode)
	}
	foundArchDeg := false
	foundCheckDeg := false
	for _, d := range repDegraded.Degraded {
		if d.Code == BlastDegArchitectureUnavailable {
			foundArchDeg = true
		}
		if d.Code == ArchCheckUnavailable {
			foundCheckDeg = true
		}
	}
	if !foundArchDeg || !foundCheckDeg {
		t.Fatalf("expected both %s and %s in Degraded, got %+v", BlastDegArchitectureUnavailable, ArchCheckUnavailable, repDegraded.Degraded)
	}
}
