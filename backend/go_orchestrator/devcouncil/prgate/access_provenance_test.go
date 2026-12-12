package prgate

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

func TestQualifyBlastAccessProvenanceAndPrivacy(t *testing.T) {
	t.Run("distinguishes_mutating_readonly_and_unrecorded_with_zero_symbol_leak", func(t *testing.T) {
		b := cleanBlast()
		b.AccessProvenance = &devmap.BlastAccessProvenance{
			Supported:            true,
			MutatingSeedsCount:   2,
			ReadOnlySeedsCount:   1,
			UnrecordedSitesCount: 3,
			WalkTruncated:        true,
		}
		q := QualifyBlast(b, nil, testHead)
		if q.Error {
			t.Fatalf("unexpected blast error: %+v", q)
		}
		if !q.AccessProvenanceAvailable || q.MutatingSeedsCount != 2 || q.ReadOnlySeedsCount != 1 || q.UnrecordedSitesCount != 3 {
			t.Fatalf("unexpected access provenance counts: %+v", q)
		}
		var codes []string
		for _, d := range q.Degraded {
			codes = append(codes, d.Code)
		}
		if !strings.Contains(strings.Join(codes, ","), BlastDegUnrecordedWriteSites) ||
			!strings.Contains(strings.Join(codes, ","), BlastDegAccessWalkTruncated) {
			t.Fatalf("expected unrecorded and truncated degraded codes, got %+v", q.Degraded)
		}

		rep := Evaluate(EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: cleanRange(), Blast: b,
		})
		if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
			t.Fatalf("unrecorded/truncated access provenance must degrade outcome, got %s/%d", rep.Outcome, rep.ExitCode)
		}
		md := RenderMarkdown(rep)
		sarifBytes, err := RenderSARIF(rep)
		if err != nil {
			t.Fatalf("RenderSARIF: %v", err)
		}
		sarif := string(sarifBytes)
		for _, secret := range []string{"SECRET_SYMBOL_NAME_DO_NOT_LEAK", "IMPACTED_SYMBOL_DO_NOT_LEAK"} {
			if strings.Contains(md, secret) {
				t.Errorf("Markdown leaked raw symbol %q:\n%s", secret, md)
			}
			if strings.Contains(sarif, secret) {
				t.Errorf("SARIF leaked raw symbol %q:\n%s", secret, sarif)
			}
		}
		if !strings.Contains(md, "| Mutating seeds (DevMap) | 2 |") ||
			!strings.Contains(md, "| Read-only seeds (DevMap) | 1 |") ||
			!strings.Contains(md, "| Unrecorded access sites (DevMap) | 3 |") {
			t.Errorf("Markdown missing access provenance summary counts:\n%s", md)
		}
	})

	t.Run("older_binary_unsupported_continues_with_notice_and_never_marks_readonly", func(t *testing.T) {
		b := cleanBlast()
		b.AccessProvenance = &devmap.BlastAccessProvenance{
			Supported:          false,
			ReadOnlySeedsCount: 99, // must be ignored/zeroed when unsupported
		}
		q := QualifyBlast(b, nil, testHead)
		if q.Error || len(q.Degraded) != 0 {
			t.Fatalf("older binary fallback must not error or degrade blast: err=%t degraded=%+v", q.Error, q.Degraded)
		}
		if q.AccessProvenanceAvailable || q.ReadOnlySeedsCount != 0 || q.MutatingSeedsCount != 0 {
			t.Fatalf("unsupported binary must report unavailable and zero counts, got %+v", q)
		}
		if len(q.Notices) != 1 || q.Notices[0].Code != BlastNoticeAccessProvenanceUnavailable {
			t.Fatalf("expected unavailable notice, got %+v", q.Notices)
		}
		rep := Evaluate(EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: cleanRange(), Blast: b,
		})
		if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
			t.Fatalf("pr-gate should continue normally on older binary with notice, got %s/%d", rep.Outcome, rep.ExitCode)
		}
	})
}
