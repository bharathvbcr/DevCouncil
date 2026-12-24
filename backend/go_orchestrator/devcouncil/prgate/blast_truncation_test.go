package prgate

import (
	"fmt"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

// truncatedBlast is the original failure in miniature: git's range holds every
// file, devmap cut changed_files (and seeds) to fit its JSON byte budget, and
// what survived is a correct prefix of the real lists.
func truncatedBlast(t *testing.T, files int) (*devmap.Blast, verify.RangeResult) {
	t.Helper()
	rng := cleanRange()
	rng.ChangedFiles = nil
	for i := 0; i < files; i++ {
		rng.ChangedFiles = append(rng.ChangedFiles, fmt.Sprintf("pkg/f%03d.go", i))
	}
	b := cleanBlast()
	b.ChangedFiles = []devmap.BlastChangedFile{{Path: rng.ChangedFiles[0], Status: "modified"}}
	b.Seeds[0].FilePath = rng.ChangedFiles[0]
	b.Truncation = &devmap.BlastTruncation{
		BudgetBytes: 262144, OriginalBytes: 443705, ArraysTotal: 2,
		Arrays: []devmap.BlastTruncatedArray{
			{Pointer: "/changed_files", Kept: 1, Total: files},
			{Pointer: "/seeds", Kept: 206, Total: 256},
		},
	}
	return b, rng
}

func hasDegraded(items []DegradedItem, code string) (DegradedItem, bool) {
	for _, d := range items {
		if d.Code == code {
			return d, true
		}
	}
	return DegradedItem{}, false
}

func TestATruncatedBlastIsDegradedNotAChangedFilesMismatch(t *testing.T) {
	b, rng := truncatedBlast(t, 526)
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b,
	})
	if rep.ErrorCode == "blast_changed_files_mismatch" {
		t.Fatal("a cut changed_files list was compared with git's range as if complete")
	}
	if rep.Outcome == OutcomeSuccess || rep.ExitCode == ExitPass {
		t.Fatalf("a truncated blast passed: %+v", rep)
	}
	if rep.Outcome != OutcomeError || rep.ErrorCode != "degraded" || rep.StatusState != "error" {
		t.Fatalf("outcome=%s code=%s state=%s", rep.Outcome, rep.ErrorCode, rep.StatusState)
	}
	d, ok := hasDegraded(rep.Degraded, BlastDegResultTruncated)
	if !ok {
		t.Fatalf("degraded %+v lacks %s", rep.Degraded, BlastDegResultTruncated)
	}
	for _, want := range []string{"262144", "443705", "changed_files kept 1 of 526", "seeds kept 206 of 256", "lower bound"} {
		if !strings.Contains(d.Message, want) {
			t.Errorf("message %q lacks %q", d.Message, want)
		}
	}
	if rep.Blast.Complete {
		t.Error("a truncated blast was reported complete")
	}
}

// The mismatch branch ran before blocking findings and hid them; a truncated
// blast must leave a blocking finding visible as the failure it is.
func TestATruncatedBlastDoesNotHideBlockingFindings(t *testing.T) {
	b, rng := truncatedBlast(t, 526)
	file := "pkg/f000.go"
	line := 3
	rng.Gaps = []verify.Gap{{ID: "G1", GapType: "stub_detected", Severity: "high", Blocking: true, File: &file, Line: &line}}
	rng.Passed = false
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b,
	})
	if rep.Outcome != OutcomeFailure || rep.ExitCode != ExitFail {
		t.Fatalf("outcome=%s code=%s, want failure on the blocking finding", rep.Outcome, rep.ErrorCode)
	}
	if _, ok := hasDegraded(rep.Degraded, BlastDegResultTruncated); !ok {
		t.Fatalf("degraded %+v lacks %s", rep.Degraded, BlastDegResultTruncated)
	}
}

// Full-suite fallback proof (which replaced the incomplete-blast waiver) resolves
// a walk that stopped at its depth, not an answer cut in transit.
func TestFullSuiteFallbackDoesNotResolveATruncatedAnswer(t *testing.T) {
	b, rng := truncatedBlast(t, 526)
	b.Complete = false
	b.Unavailable = []devmap.BlastUnavailable{{Kind: "impact_incomplete"}}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b, FullSuiteVerifiedSHA: testHead,
	})
	if rep.Outcome == OutcomeSuccess || rep.ExitCode == ExitPass {
		t.Fatalf("a truncated blast passed on full-suite proof: %+v", rep)
	}
	if _, ok := hasDegraded(rep.Degraded, BlastDegResultTruncated); !ok {
		t.Fatalf("degraded %+v lacks %s", rep.Degraded, BlastDegResultTruncated)
	}
}

// A cut list is still a prefix of the real one: a path git never changed is
// still a disagreement, and is still reported as one.
func TestATruncatedBlastStillRefusesAForeignChangedFile(t *testing.T) {
	b, rng := truncatedBlast(t, 4)
	b.ChangedFiles = []devmap.BlastChangedFile{{Path: "pkg/not_in_range.go", Status: "modified"}}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b,
	})
	if rep.ErrorCode != "blast_changed_files_mismatch" {
		t.Fatalf("code=%s, want blast_changed_files_mismatch for a path outside git's range", rep.ErrorCode)
	}
}

// A cut that leaves changed_files whole keeps the exact comparison, and still
// degrades the gate because seeds (and so impact) were cut.
func TestASeedsOnlyCutKeepsTheExactChangedFilesCheck(t *testing.T) {
	b := cleanBlast()
	b.Truncation = &devmap.BlastTruncation{
		BudgetBytes: 100, OriginalBytes: 200, ArraysTotal: 1,
		Arrays: []devmap.BlastTruncatedArray{{Pointer: "/seeds", Kept: 1, Total: 9}},
	}
	rng := cleanRange()
	rng.ChangedFiles = append(rng.ChangedFiles, "pkg/missing_from_blast.go")
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b,
	})
	if rep.ErrorCode != "blast_changed_files_mismatch" {
		t.Fatalf("code=%s: a whole changed_files list must still be compared exactly", rep.ErrorCode)
	}

	rep = Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: b,
	})
	if rep.Outcome == OutcomeSuccess {
		t.Fatalf("a blast with cut seeds passed: %+v", rep)
	}
	if d, ok := hasDegraded(rep.Degraded, BlastDegResultTruncated); !ok || !strings.Contains(d.Message, "seeds kept 1 of 9") {
		t.Fatalf("degraded %+v", rep.Degraded)
	}
}

// Cut unattributed entries must not turn into an integrity error, which would
// name the wrong cause and rank above the blocking findings.
func TestACutUnattributedListIsNotAnIntegrityMismatch(t *testing.T) {
	b := cleanBlast()
	b.Complete = false
	b.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	b.Truncation = &devmap.BlastTruncation{
		BudgetBytes: 100, OriginalBytes: 200, ArraysTotal: 1,
		Arrays: []devmap.BlastTruncatedArray{{Pointer: "/unattributed", Kept: 0, Total: 9}},
	}
	q := QualifyBlast(b, nil, testHead)
	if q.Error || q.Complete || len(q.Degraded) != 1 || q.Degraded[0].Code != BlastDegResultTruncated {
		t.Fatalf("qualification %+v", q)
	}
}
