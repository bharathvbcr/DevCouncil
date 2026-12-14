package prgate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// TestEvaluateOutsideEverySymbolUnderFullSuiteProof pins that adding a
// completeness gap never turns a failing gate into a passing one. A
// full-suite run verified on the head commit resolves outside_every_symbol
// the same way it resolves impact_incomplete, so a lone outside_every_symbol
// under that proof passes, exactly as it does beside a second gap; the
// attestation requirement is unchanged, and --strict-unattributed keeps it
// Degraded regardless.
func TestEvaluateOutsideEverySymbolUnderFullSuiteProof(t *testing.T) {
	outsideOnly := func() *devmap.Blast {
		b := cleanBlast()
		b.Complete = false
		b.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
		b.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/a.go", Reason: "outside_every_symbol"}}
		return b
	}
	eval := func(b *devmap.Blast, proof, strict bool) Report {
		in := EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: cleanRange(), Blast: b, Attestation: cleanAttestation(),
			StrictUnattributed: strict,
		}
		if proof {
			in.FullSuiteVerifiedSHA = testHead
		}
		return Evaluate(in)
	}

	t.Run("lone gap with proof passes with the notice", func(t *testing.T) {
		rep := eval(outsideOnly(), true, false)
		if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
			t.Fatalf("want success, got outcome=%s exit=%d error_code=%s degraded=%+v", rep.Outcome, rep.ExitCode, rep.ErrorCode, rep.Degraded)
		}
		if rep.FullSuiteFallback != FullSuiteFallbackApplied || rep.Blast.FallbackResolved != 1 {
			t.Fatalf("want the fallback applied with 1 resolved gap, got fallback=%s resolved=%d", rep.FullSuiteFallback, rep.Blast.FallbackResolved)
		}
		if rep.Summary.Degraded != 0 || len(rep.Notices) == 0 {
			t.Fatalf("want no degraded items and the notice, got summary=%+v notices=%+v", rep.Summary, rep.Notices)
		}
		found := false
		for _, n := range rep.Notices {
			if n.Code == BlastNoticeOutsideEverySymbol && n.Path == "pkg/a.go" {
				found = true
			}
		}
		if !found {
			t.Fatalf("want a %s notice on pkg/a.go, got %+v", BlastNoticeOutsideEverySymbol, rep.Notices)
		}
	})

	t.Run("lone gap with proof still requires the attestation", func(t *testing.T) {
		in := EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: cleanRange(), Blast: outsideOnly(), FullSuiteVerifiedSHA: testHead,
		}
		rep := Evaluate(in)
		if rep.Outcome == OutcomeSuccess || rep.ExitCode == ExitPass {
			t.Fatalf("want a failure without the attestation, got outcome=%s exit=%d", rep.Outcome, rep.ExitCode)
		}
	})

	t.Run("lone gap with proof and strict-unattributed fails", func(t *testing.T) {
		rep := eval(outsideOnly(), true, true)
		if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
			t.Fatalf("want error, got outcome=%s exit=%d", rep.Outcome, rep.ExitCode)
		}
		if rep.Summary.Degraded != 1 || rep.Degraded[0].Code != BlastDegOutsideEverySymbol {
			t.Fatalf("want outside_every_symbol degraded, got %+v", rep.Degraded)
		}
		if rep.Blast.FallbackResolved != 0 {
			t.Fatalf("strict-unattributed must not count the gap as resolved, got %d", rep.Blast.FallbackResolved)
		}
	})

	t.Run("lone gap without proof or waiver fails", func(t *testing.T) {
		rep := eval(outsideOnly(), false, false)
		if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
			t.Fatalf("want error, got outcome=%s exit=%d", rep.Outcome, rep.ExitCode)
		}
		if rep.Summary.Degraded != 1 || rep.Degraded[0].Code != BlastDegOutsideEverySymbol {
			t.Fatalf("want outside_every_symbol degraded, got %+v", rep.Degraded)
		}
	})

	t.Run("two gaps with proof pass as before", func(t *testing.T) {
		depth, reached := 3, 250
		b := outsideOnly()
		b.Unavailable = append(b.Unavailable, devmap.BlastUnavailable{Kind: "impact_incomplete", Depth: &depth, Reached: &reached})
		rep := eval(b, true, false)
		if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
			t.Fatalf("want success, got outcome=%s exit=%d error_code=%s degraded=%+v", rep.Outcome, rep.ExitCode, rep.ErrorCode, rep.Degraded)
		}
		if rep.FullSuiteFallback != FullSuiteFallbackApplied || rep.Blast.FallbackResolved != 2 {
			t.Fatalf("want the fallback applied with 2 resolved gaps, got fallback=%s resolved=%d", rep.FullSuiteFallback, rep.Blast.FallbackResolved)
		}
	})
}
