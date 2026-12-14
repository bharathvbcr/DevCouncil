package prgate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// A blast whose only incompleteness causes are notice-only (a binary file with
// no post-image lines, unavailable ownership data) must not block the gate,
// while real coverage gaps and unexplained incompleteness still do.
func TestEvaluateNoticeOnlyBlastIncompletenessDoesNotBlock(t *testing.T) {
	eval := func(b *devmap.Blast) Report {
		rng := cleanRange()
		for _, f := range b.ChangedFiles {
			if f.Path != "pkg/a.go" {
				rng.ChangedFiles = append(rng.ChangedFiles, f.Path)
			}
		}
		return Evaluate(EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: rng, Blast: b, Attestation: cleanAttestation(),
		})
	}

	binary := cleanBlast()
	binary.Complete = false
	binary.ChangedFiles = append(binary.ChangedFiles, devmap.BlastChangedFile{Path: "assets/logo.png", Status: "modified"})
	binary.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	binary.Unattributed = []devmap.BlastUnattributed{{Path: "assets/logo.png", Reason: "no_post_image_lines", Status: "binary"}}
	if rep := eval(binary); rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
		t.Fatalf("binary-only incompleteness: outcome=%s code=%s degraded=%+v", rep.Outcome, rep.ErrorCode, rep.Degraded)
	}

	owners := cleanBlast()
	owners.Complete = false
	owners.Unavailable = []devmap.BlastUnavailable{{Kind: "owners_unavailable"}}
	if rep := eval(owners); rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
		t.Fatalf("owners_unavailable-only incompleteness: outcome=%s code=%s", rep.Outcome, rep.ErrorCode)
	}

	// Binary notice plus a real gap stays fail-closed.
	mixed := cleanBlast()
	mixed.Complete = false
	mixed.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}, {Kind: "impact_incomplete"}}
	mixed.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/a.go", Reason: "no_post_image_lines", Status: "binary"}}
	if rep := eval(mixed); rep.Outcome == OutcomeSuccess {
		t.Fatalf("binary plus impact_incomplete must not pass: %+v", rep)
	}

	// The same gap waived by AllowIncompleteBlast still reports the blast incomplete.
	mixed2 := cleanBlast()
	mixed2.Complete = false
	mixed2.Unavailable = []devmap.BlastUnavailable{{Kind: "owners_unavailable"}, {Kind: "affected_tests_incomplete"}}
	q := QualifyBlastWithMapOptions(mixed2, nil, testHead, nil, BlastOptions{AllowIncompleteBlast: true})
	if q.Complete {
		t.Fatal("waived affected_tests_incomplete must keep the blast incomplete")
	}
}
