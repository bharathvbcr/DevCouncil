package prgate

import (
	"fmt"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

// manyTestsBlast returns a clean blast naming n distinct affected tests,
// one more than the report's row cap when n == MaxMarkdownRows+1.
func manyTestsBlast(n int) (*devmap.Blast, []string) {
	b := cleanBlast()
	b.Tests = nil
	paths := make([]string, 0, n)
	for i := 0; i < n; i++ {
		p := fmt.Sprintf("pkg/t%03d_test.go", i)
		paths = append(paths, p)
		b.Tests = append(b.Tests, devmap.BlastTest{Distance: 1, Path: p})
	}
	return b, paths
}

func attestationFor(paths []string, failed map[string]bool) *verify.TestAttestation {
	logSHA, outSHA, errSHA := verify.HashTestLogs("PASS", "")
	att := &verify.TestAttestation{SchemaVersion: verify.TestAttestationSchemaVersion, HeadSHA: testHead}
	for _, p := range paths {
		st, code := verify.TestTargetPassed, 0
		if failed[p] {
			st, code = verify.TestTargetFailed, 1
		}
		att.Targets = append(att.Targets, verify.TestTargetAttestation{
			Target: p, Status: st, ExitCode: code, LogSHA256: logSHA, StdoutSHA256: outSHA, StderrSHA256: errSHA,
		})
	}
	return att
}

// Attestation coverage must be evaluated on every affected test, not on the
// display-capped list rendered in the report.
func TestAttestationCoverageIgnoresDisplayCap(t *testing.T) {
	n := MaxMarkdownRows + 1
	b, paths := manyTestsBlast(n)
	last := paths[n-1]

	// Attestation covers only the first MaxMarkdownRows tests.
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: b, Attestation: attestationFor(paths[:n-1], nil),
	})
	if rep.Outcome != OutcomeError || rep.ErrorCode != "attestation_affected_tests_missing" {
		t.Fatalf("uncovered test #%d: outcome=%s code=%s summary=%+v", n, rep.Outcome, rep.ErrorCode, rep.Summary)
	}
	if rep.Summary.AffectedTests != n || rep.Summary.AffectedTestsMissing != 1 {
		t.Fatalf("summary = %+v, want %d affected and 1 missing", rep.Summary, n)
	}

	// Attestation covers all tests but the last one failed.
	rep = Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: b, Attestation: attestationFor(paths, map[string]bool{last: true}),
	})
	if rep.Outcome != OutcomeFailure || rep.ExitCode != ExitFail {
		t.Fatalf("failed test #%d: outcome=%s code=%s summary=%+v", n, rep.Outcome, rep.ErrorCode, rep.Summary)
	}
	found := false
	for _, f := range rep.Findings {
		if f.GapType == "affected_test_failed" && f.Path == last && f.Blocking {
			found = true
		}
	}
	if !found {
		t.Fatalf("no blocking affected_test_failed finding for %s: %+v", last, rep.Findings)
	}

	// Full passing attestation passes, and the rendered list stays capped.
	rep = Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: b, Attestation: attestationFor(paths, nil),
	})
	if rep.Outcome != OutcomeSuccess {
		t.Fatalf("full attestation: outcome=%s code=%s", rep.Outcome, rep.ErrorCode)
	}
	if len(rep.Blast.AffectedTests) != MaxMarkdownRows {
		t.Fatalf("rendered affected tests = %d, want cap %d", len(rep.Blast.AffectedTests), MaxMarkdownRows)
	}
}

// A secret-spelled affected test path must be looked up by its raw path, so a
// passing attestation for it counts, while the report still withholds it.
func TestAttestationCoverageUsesRawTestPaths(t *testing.T) {
	b := cleanBlast()
	b.Tests = []devmap.BlastTest{{Distance: 1, Path: "pkg/a_test.go"}, {Distance: 1, Path: ".env.test"}}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: b, Attestation: attestationFor([]string{"pkg/a_test.go", ".env.test"}, nil),
	})
	if rep.Outcome != OutcomeSuccess {
		t.Fatalf("raw-path attestation: outcome=%s code=%s summary=%+v", rep.Outcome, rep.ErrorCode, rep.Summary)
	}
	for _, p := range rep.Blast.AffectedTests {
		if p == ".env.test" {
			t.Fatalf("report leaked secret test path: %v", rep.Blast.AffectedTests)
		}
	}
}
