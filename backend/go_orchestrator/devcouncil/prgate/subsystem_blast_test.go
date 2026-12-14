package prgate

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func TestQualifyBlastOutputsDeterministicSubsystemsAndLayers(t *testing.T) {
	dir := t.TempDir()
	graphPath := filepath.Join(dir, "code_graph.json")
	repoMapPath := filepath.Join(dir, "repo_map.json")
	if err := os.WriteFile(graphPath, []byte(`{
		"schema_version": 2,
		"nodes": [
			{"id": "f1", "kind": "file", "path": "backend/verify/a.go", "area": "backend/verify"},
			{"id": "f2", "kind": "file", "path": "backend/policy/b.go", "area": "backend/policy"}
		],
		"edges": []
	}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(repoMapPath, []byte(`{
		"subsystems": [
			{"area": "backend/verify", "layer": "verification"},
			{"area": "backend/policy", "layer": "policy"}
		]
	}`), 0o600); err != nil {
		t.Fatal(err)
	}
	m, err := repomap.Load(graphPath)
	if err != nil {
		t.Fatalf("repomap.Load: %v", err)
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
		Range: rng, Blast: cleanBlast(), Attestation: cleanAttestation(),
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
